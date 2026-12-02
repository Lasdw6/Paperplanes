use pp_profile::{Egress, EgressMode};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashSet, VecDeque},
    fs,
    io::{self, Write},
    net::Ipv4Addr,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex, PoisonError, mpsc},
    thread,
    time::Duration,
};
use uuid::Uuid;

pub const TAP: &str = "tap0";
pub const GUEST_IP: &str = "172.30.0.2";
const GATEWAY: &str = "172.30.0.1";
const UPLINK: &str = "uplink";
const TRANSIT_RANGE: &str = "198.18.0.0/15";

/// Hands off namespace setup permits in arrival order without waking other waiters.
pub(super) struct NetworkSetups {
    queue: Mutex<NetworkSetupQueue>,
}

struct NetworkSetupQueue {
    available: usize,
    waiting: VecDeque<mpsc::Sender<()>>,
}

impl NetworkSetups {
    pub(super) fn new(limit: NonZeroUsize) -> Self {
        Self {
            queue: Mutex::new(NetworkSetupQueue {
                available: limit.get(),
                waiting: VecDeque::new(),
            }),
        }
    }

    pub(super) fn acquire(&self) -> NetworkSetup<'_> {
        let mut queue = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
        if queue.available > 0 {
            queue.available -= 1;
        } else {
            let (notify, granted) = mpsc::channel();
            queue.waiting.push_back(notify);
            drop(queue);
            granted
                .recv()
                .expect("queued permit is owned by the active semaphore");
        }
        NetworkSetup(self)
    }
}

pub(super) struct NetworkSetup<'a>(&'a NetworkSetups);

impl Drop for NetworkSetup<'_> {
    fn drop(&mut self) {
        let mut queue = self.0.queue.lock().unwrap_or_else(PoisonError::into_inner);
        while let Some(next) = queue.waiting.pop_front() {
            if next.send(()).is_ok() {
                return;
            }
        }
        queue.available += 1;
    }
}

/// Slots cover both ready stacks and machines, so two live links never share a
/// transit address or TAP owner. Used stacks are destroyed before freeing a slot.
pub(super) struct NetworkPool {
    target: usize,
    max_slots: u16,
    uid_base: u32,
    slots: Mutex<NetworkSlots>,
}

#[derive(Default)]
struct NetworkSlots {
    occupied: HashSet<u16>,
    ready: Vec<(u16, Network)>,
    building: usize,
}

impl NetworkPool {
    pub(super) fn new(target: usize, max_slots: u16, uid_base: u32) -> Self {
        Self {
            target,
            max_slots,
            uid_base,
            slots: Mutex::new(NetworkSlots::default()),
        }
    }

    pub(super) fn start(
        self: &Arc<Self>,
        setups: &Arc<NetworkSetups>,
        concurrency: usize,
    ) -> io::Result<()> {
        if self.target == 0 {
            return Ok(());
        }
        thread::scope(|scope| {
            for _ in 0..concurrency.min(self.target) {
                scope.spawn(|| while self.refill_one(setups) {});
            }
        });
        let pool = Arc::downgrade(self);
        let setups = Arc::clone(setups);
        thread::Builder::new()
            .name("paperplanes-network-pool".into())
            .spawn(move || {
                while let Some(pool) = pool.upgrade() {
                    if !pool.refill_one(&setups) {
                        drop(pool);
                        thread::sleep(Duration::from_millis(250));
                    }
                }
            })?;
        Ok(())
    }

    pub(super) fn claim(&self, id: Uuid) -> Option<(u16, Network, bool)> {
        let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((slot, network)) = slots.ready.pop() {
            return Some((slot, network, true));
        }
        let slot = self.reserve(&mut slots)?;
        Some((slot, Network::new(id, slot), false))
    }

    pub(super) fn abandon(&self, slot: u16, network: Network, prepared: bool) {
        if prepared {
            self.slots
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .ready
                .push((slot, network));
        } else {
            self.release(slot);
        }
    }

    pub(super) fn release(&self, slot: u16) {
        self.slots
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .occupied
            .remove(&slot);
    }

    fn reserve(&self, slots: &mut NetworkSlots) -> Option<u16> {
        let slot = (0..self.max_slots).find(|slot| !slots.occupied.contains(slot))?;
        slots.occupied.insert(slot);
        Some(slot)
    }

    fn refill_one(&self, setups: &NetworkSetups) -> bool {
        let slot = {
            let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
            if slots.ready.len() + slots.building >= self.target {
                return false;
            }
            let Some(slot) = self.reserve(&mut slots) else {
                return false;
            };
            slots.building += 1;
            slot
        };
        let _permit = setups.acquire();
        let network = Network::new(Uuid::new_v4(), slot);
        let result = network.create(
            self.uid_base + u32::from(slot),
            &Egress {
                mode: EgressMode::DenyByDefault,
                allowlist: Vec::new(),
            },
        );
        let reusable = match &result {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(%error, "could not prepare network stack");
                match network.remove() {
                    Ok(()) => true,
                    Err(cleanup) => {
                        tracing::error!(%cleanup, slot, "quarantining network slot");
                        false
                    }
                }
            }
        };
        let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
        slots.building -= 1;
        if result.is_ok() {
            slots.ready.push((slot, network));
            true
        } else {
            if reusable {
                slots.occupied.remove(&slot);
            }
            false
        }
    }
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
pub struct Network {
    namespace: String,
    host_dev: String,
    #[serde(default = "default_tap")]
    tap: String,
    table: String,
    host_ip: Ipv4Addr,
    namespace_ip: Ipv4Addr,
}

impl Network {
    pub fn new(id: Uuid, slot: u16) -> Self {
        let short = id.simple().to_string();
        let offset = slot * 4;
        let [high, low] = offset.to_be_bytes();
        Self {
            namespace: format!("pp-{short}"),
            host_dev: format!("ppv{slot:03x}{}", &short[..8]),
            tap: default_tap(),
            table: format!("pp_{short}"),
            host_ip: Ipv4Addr::new(198, 18, high, low + 1),
            namespace_ip: Ipv4Addr::new(198, 18, high, low + 2),
        }
    }

    pub fn matches_slot(&self, slot: u16) -> bool {
        self.namespace
            .strip_prefix("pp-")
            .and_then(|name| Uuid::parse_str(name).ok())
            .is_some_and(|id| *self == Self::new(id, slot))
    }

    pub fn path(&self) -> PathBuf {
        Path::new("/run/netns").join(&self.namespace)
    }

    pub fn tap(&self) -> &str {
        &self.tap
    }

    pub fn boot_arg() -> String {
        format!("ip={GUEST_IP}::{GATEWAY}:255.255.255.252:paperplanes:eth0:off")
    }

    pub fn create(&self, uid: u32, egress: &Egress) -> io::Result<()> {
        let policy = namespace_policy(egress)?;
        self.clear_conntrack()?;
        ip(&["netns", "add", &self.namespace])?;
        ip(&[
            "link",
            "add",
            &self.host_dev,
            "type",
            "veth",
            "peer",
            "name",
            UPLINK,
            "netns",
            &self.namespace,
        ])?;
        self.ns_batch(&format!(
            "tuntap add dev {} mode tap user {uid}\naddr add {GATEWAY}/30 dev {}\naddr add {}/30 dev {UPLINK}\n",
            self.tap(), self.tap(), self.namespace_ip,
        ))?;
        ip(&[
            "addr",
            "add",
            &format!("{}/30", self.host_ip),
            "dev",
            &self.host_dev,
        ])?;
        let dev = &self.host_dev;
        let table = &self.table;
        let addr = self.namespace_ip;
        let root_policy = format!(
            r#"
table inet {table} {{
    chain input {{
        type filter hook input priority -10; policy accept;
        iifname "{dev}" drop
    }}
    chain forward {{
        type filter hook forward priority -10; policy accept;
        iifname "{dev}" oifname "ppv*" drop
        iifname "{dev}" ip daddr 169.254.0.0/16 drop
        iifname "{dev}" ip daddr {TRANSIT_RANGE} drop
        iifname "{dev}" ip saddr {addr} ct state {{ new, established }} accept
        iifname "{dev}" drop
        oifname "{dev}" ip daddr {addr} ct state {{ established, related }} accept
        oifname "{dev}" drop
    }}
}}
table ip {table} {{
    chain nat {{
        type nat hook postrouting priority srcnat; policy accept;
        iifname "{dev}" ip saddr {addr} masquerade
    }}
}}
"#
        );
        nft(&mut Command::new("nft"), &root_policy)?;
        self.install_policy(&policy)?;
        self.ns_batch(&format!(
            "link set dev lo up\nlink set dev {} up\nlink set dev {UPLINK} up\nroute add default via {}\n",
            self.tap(), self.host_ip,
        ))?;
        ip(&["link", "set", "dev", &self.host_dev, "up"])?;
        self.ns(&["sysctl", "-qw", "net.ipv4.ip_forward=1"])
    }

    pub fn apply_egress(&self, egress: &Egress) -> io::Result<()> {
        if egress.allowlist.is_empty() {
            return Ok(());
        }
        let policy = namespace_policy(egress)?;
        self.install_policy(&format!(
            "delete table inet paperplanes\ndelete table ip paperplanes\n{policy}"
        ))
    }

    fn install_policy(&self, policy: &str) -> io::Result<()> {
        let mut command = Command::new("ip");
        command.args(["netns", "exec", &self.namespace, "nft"]);
        nft(&mut command, policy)
    }

    fn clear_conntrack(&self) -> io::Result<()> {
        let address = self.namespace_ip.to_string();
        for direction in ["--orig-src", "--orig-dst"] {
            let reply = Command::new("conntrack")
                .env("LC_ALL", "C")
                .args(["-D", "-f", "ipv4", direction, &address])
                .output()?;
            let stderr = String::from_utf8_lossy(&reply.stderr);
            let no_entries = reply.status.code() == Some(1)
                && stderr.lines().count() == 1
                && stderr
                    .trim_end()
                    .ends_with(": 0 flow entries have been deleted.");
            if !reply.status.success() && !no_entries {
                return Err(io::Error::other(format!(
                    "could not clear conntrack: {stderr}"
                )));
            }
        }
        Ok(())
    }

    pub fn remove(&self) -> io::Result<()> {
        // A missing link or namespace also occurs when the node restarts after host boot.
        let mut error = None;
        if Path::new("/sys/class/net").join(&self.host_dev).exists() {
            error = ip(&["link", "del", &self.host_dev]).err();
        }
        if self.path().exists()
            && let Err(failure) = ip(&["netns", "del", &self.namespace])
        {
            error.get_or_insert(failure);
        }
        match output(Command::new("nft").args(["list", "tables"])) {
            Ok(tables) => {
                let tables = String::from_utf8_lossy(&tables);
                for family in ["inet", "ip"] {
                    if tables
                        .lines()
                        .any(|line| line == format!("table {family} {}", self.table))
                        && let Err(failure) = output(Command::new("nft").args([
                            "delete",
                            "table",
                            family,
                            &self.table,
                        ]))
                    {
                        error.get_or_insert(failure);
                    }
                }
            }
            Err(failure) => {
                error.get_or_insert(failure);
            }
        }
        error.map_or_else(|| self.clear_conntrack(), Err)
    }

    pub fn remove_orphans() -> io::Result<()> {
        for entry in fs::read_dir("/sys/class/net")? {
            let entry = entry?;
            let name = entry.file_name();
            if let Some(name) = name.to_str()
                && name.strip_prefix("ppv").is_some_and(|suffix| {
                    suffix.len() == 11 && suffix.bytes().all(|byte| byte.is_ascii_hexdigit())
                })
            {
                ip(&["link", "del", name])?;
            }
        }
        if Path::new("/run/netns").exists() {
            for entry in fs::read_dir("/run/netns")? {
                let entry = entry?;
                if let Some(name) = entry.file_name().to_str()
                    && runtime_name(name, "pp-")
                {
                    ip(&["netns", "del", name])?;
                }
            }
        }
        let tables = output(Command::new("nft").args(["list", "tables"]))?;
        for line in std::str::from_utf8(&tables)
            .map_err(io::Error::other)?
            .lines()
        {
            let mut fields = line.split_whitespace();
            if let (Some("table"), Some(family @ ("inet" | "ip")), Some(name), None) =
                (fields.next(), fields.next(), fields.next(), fields.next())
                && runtime_name(name, "pp_")
            {
                output(Command::new("nft").args(["delete", "table", family, name]))?;
            }
        }
        Ok(())
    }

    pub fn host_forwarding() -> io::Result<()> {
        if fs::read_to_string("/proc/sys/net/ipv4/ip_forward")?.trim() != "1" {
            return Err(io::Error::other(
                "enable host net.ipv4.ip_forward before running the node",
            ));
        }
        Ok(())
    }

    fn ns(&self, args: &[&str]) -> io::Result<()> {
        output(
            Command::new("ip")
                .args(["netns", "exec", &self.namespace])
                .args(args),
        )
        .map(drop)
    }

    fn ns_batch(&self, commands: &str) -> io::Result<()> {
        let mut command = Command::new("ip");
        command.args(["netns", "exec", &self.namespace, "ip", "-batch", "-"]);
        feed(&mut command, commands)
    }
}

fn default_tap() -> String {
    TAP.into()
}

fn runtime_name(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix)
        .is_some_and(|suffix| suffix.len() == 32 && Uuid::parse_str(suffix).is_ok())
}

fn namespace_policy(egress: &Egress) -> io::Result<String> {
    use std::fmt::Write as _;
    let mut rules = String::new();
    for rule in &egress.allowlist {
        let (address, prefix) = match rule.host.split_once('/') {
            Some((ip, prefix)) => (ip, prefix.parse::<u8>().ok().filter(|prefix| *prefix <= 32)),
            None => (rule.host.as_str(), Some(32)),
        };
        let (Ok(address), Some(prefix)) = (address.parse::<Ipv4Addr>(), prefix) else {
            return Err(io::Error::other(
                "Firecracker egress rules require an IPv4 address or CIDR",
            ));
        };
        writeln!(rules, r#"        iifname "{TAP}" oifname "{UPLINK}" ip saddr {GUEST_IP} ip daddr {address}/{prefix} tcp dport {} ct state {{ new, established }} accept"#, rule.port)
            .expect("writing to a string succeeds");
    }
    Ok(format!(
        r#"
table inet paperplanes {{
    chain input {{
        type filter hook input priority filter; policy drop;
    }}
    chain forward {{
        type filter hook forward priority filter; policy drop;
        iifname "{TAP}" ip daddr 169.254.0.0/16 drop
        iifname "{TAP}" ip daddr {TRANSIT_RANGE} drop
{rules}
        iifname "{UPLINK}" oifname "{TAP}" ip daddr {GUEST_IP} ct state {{ established, related }} accept
    }}
}}
table ip paperplanes {{
    chain nat {{
        type nat hook postrouting priority srcnat; policy accept;
        oifname "{UPLINK}" ip saddr {GUEST_IP} masquerade
    }}
}}
"#
    ))
}

fn ip(args: &[&str]) -> io::Result<()> {
    output(Command::new("ip").args(args)).map(drop)
}

fn nft(command: &mut Command, rules: &str) -> io::Result<()> {
    feed(command.args(["-f", "-"]), rules)
}

fn feed(command: &mut Command, input: &str) -> io::Result<()> {
    let mut child = command
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let result = child
        .stdin
        .take()
        .expect("command stdin is piped")
        .write_all(input.as_bytes());
    let output = child.wait_with_output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "{command:?}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    result
}

pub fn output(command: &mut Command) -> io::Result<Vec<u8>> {
    let output = command.output()?;
    if output.status.success() {
        return Ok(output.stdout);
    }
    Err(io::Error::other(format!(
        "{command:?}: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::{
            Barrier,
            atomic::{AtomicUsize, Ordering},
        },
        thread,
    };

    #[test]
    #[ignore = "requires a dedicated Linux network namespace and root privileges"]
    fn recreates_a_stack_without_tenant_rules_links_or_conntrack() {
        assert_eq!(std::env::var("PP_NETWORK_POOL_TEST").as_deref(), Ok("1"));
        let setups = NetworkSetups::new(NonZeroUsize::MIN);
        let pool = NetworkPool::new(1, 1, 200_000);
        assert!(pool.refill_one(&setups));
        let (slot, first, prepared) = pool.claim(Uuid::new_v4()).unwrap();
        assert!(prepared);
        assert!(pool.claim(Uuid::new_v4()).is_none());

        let addr = first.namespace_ip.to_string();
        let namespace_rules = |network: &Network| {
            output(Command::new("ip").args([
                "netns",
                "exec",
                &network.namespace,
                "nft",
                "list",
                "tables",
            ]))
            .unwrap()
        };
        first
            .ns(&["nft", "add", "table", "inet", "tenant_marker"])
            .unwrap();
        first
            .ns(&["ip", "link", "add", "tenant-dummy", "type", "dummy"])
            .unwrap();
        output(Command::new("conntrack").args([
            "-I",
            "-p",
            "udp",
            "--orig-src",
            &addr,
            "--orig-dst",
            "192.0.2.1",
            "--sport",
            "4242",
            "--dport",
            "4343",
            "--timeout",
            "60",
        ]))
        .unwrap();
        let conntrack = || {
            output(Command::new("conntrack").args(["-L", "-f", "ipv4", "--orig-src", &addr]))
                .unwrap()
        };
        assert!(!conntrack().is_empty());

        first.remove().unwrap();
        assert!(!first.path().exists());
        assert!(!Path::new("/sys/class/net").join(&first.host_dev).exists());
        assert!(conntrack().is_empty());
        let host_tables = output(Command::new("nft").args(["list", "tables"])).unwrap();
        assert!(
            !String::from_utf8(host_tables)
                .unwrap()
                .contains(&first.table)
        );
        pool.release(slot);

        assert!(pool.refill_one(&setups));
        let (next_slot, next, prepared) = pool.claim(Uuid::new_v4()).unwrap();
        assert_eq!(slot, next_slot);
        assert!(prepared);
        assert_ne!(first.namespace, next.namespace);
        assert_eq!(first.namespace_ip, next.namespace_ip);
        assert!(
            !String::from_utf8(namespace_rules(&next))
                .unwrap()
                .contains("tenant_marker")
        );
        assert!(
            next.ns(&["ip", "link", "show", "dev", "tenant-dummy"])
                .is_err()
        );
        assert!(conntrack().is_empty());
        next.remove().unwrap();
        pool.release(next_slot);
    }

    #[test]
    fn bounds_concurrent_network_setups_and_returns_all_permits() {
        let limit = NonZeroUsize::new(3).unwrap();
        let setups = NetworkSetups::new(limit);
        let workers = 16;
        let start = Barrier::new(workers);
        let in_progress = AtomicUsize::new(0);
        thread::scope(|scope| {
            for _ in 0..workers {
                scope.spawn(|| {
                    start.wait();
                    let _permit = setups.acquire();
                    assert!(in_progress.fetch_add(1, Ordering::Relaxed) < limit.get());
                    thread::yield_now();
                    in_progress.fetch_sub(1, Ordering::Relaxed);
                });
            }
        });
        assert_eq!(setups.queue.lock().unwrap().available, limit.get());
    }

    #[test]
    fn hands_released_permits_to_the_oldest_waiter() {
        let setups = NetworkSetups::new(NonZeroUsize::MIN);
        let permit = setups.acquire();
        let (first, first_ready) = mpsc::channel();
        let (second, second_ready) = mpsc::channel();
        setups.queue.lock().unwrap().waiting.extend([first, second]);

        drop(permit);
        first_ready.try_recv().unwrap();
        assert_eq!(second_ready.try_recv(), Err(mpsc::TryRecvError::Empty));
        assert_eq!(setups.queue.lock().unwrap().available, 0);

        drop(NetworkSetup(&setups));
        second_ready.try_recv().unwrap();
    }
}
