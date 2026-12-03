mod pool;

pub(super) use pool::NetworkPool;

use pp_profile::Egress;
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    fs,
    io::{self, Write},
    net::Ipv4Addr,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Mutex, PoisonError, mpsc},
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
        let [high, low] = (slot * 4).to_be_bytes();
        Self {
            namespace: format!("pp-{short}"),
            host_dev: format!("ppv{slot:03x}{}", &short[..8]),
            tap: default_tap(),
            table: format!("pp_{short}"),
            host_ip: Ipv4Addr::new(198, 18, high, low + 1),
            namespace_ip: namespace_ip(slot),
        }
    }

    pub fn path(&self) -> PathBuf {
        Path::new("/run/netns").join(&self.namespace)
    }

    pub fn matches_slot(&self, slot: u16) -> bool {
        self.namespace
            .strip_prefix("pp-")
            .and_then(|name| Uuid::parse_str(name).ok())
            .is_some_and(|id| *self == Self::new(id, slot))
    }

    pub fn tap(&self) -> &str {
        &self.tap
    }

    pub fn boot_arg() -> String {
        format!("ip={GUEST_IP}::{GATEWAY}:255.255.255.252:paperplanes:eth0:off")
    }

    pub fn create(&self, uid: u32, egress: &Egress) -> io::Result<()> {
        let policy = namespace_policy(egress)?;
        // A crash can leave host conntrack entries without a surviving link.
        Self::clear_conntrack(self.namespace_ip)?;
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
        // Ready stacks have never run a VM and have an empty egress chain.
        if egress.allowlist.is_empty() {
            return Ok(());
        }
        let rules = egress_rules(egress)?;
        let mut batch = String::new();
        for rule in rules.lines() {
            use std::fmt::Write as _;
            writeln!(batch, "add rule inet paperplanes egress {rule}")
                .expect("writing to a string succeeds");
        }
        self.install_policy(&batch)
    }

    fn install_policy(&self, policy: &str) -> io::Result<()> {
        let mut command = Command::new("ip");
        command.args(["netns", "exec", &self.namespace, "nft"]);
        nft(&mut command, policy)
    }

    fn clear_conntrack(address: Ipv4Addr) -> io::Result<()> {
        let address = address.to_string();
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
                    "could not clear conntrack for {address}: {stderr}"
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
        error.map_or_else(|| Self::clear_conntrack(self.namespace_ip), Err)
    }

    pub fn remove_orphans() -> io::Result<()> {
        for entry in fs::read_dir("/sys/class/net")? {
            let entry = entry?;
            let name = entry.file_name();
            if let Some(name) = name.to_str()
                && let Some(suffix) = name.strip_prefix("ppv")
                && suffix.len() == 11
                && suffix.bytes().all(|byte| byte.is_ascii_hexdigit())
            {
                let slot = u16::from_str_radix(&suffix[..3], 16).expect("verified hex slot");
                ip(&["link", "del", name])?;
                Self::clear_conntrack(namespace_ip(slot))?;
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

fn namespace_ip(slot: u16) -> Ipv4Addr {
    let [high, low] = (slot * 4).to_be_bytes();
    Ipv4Addr::new(198, 18, high, low + 2)
}

fn default_tap() -> String {
    TAP.into()
}

fn runtime_name(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix)
        .is_some_and(|suffix| suffix.len() == 32 && Uuid::parse_str(suffix).is_ok())
}

fn egress_rules(egress: &Egress) -> io::Result<String> {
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
        writeln!(rules, r#"iifname "{TAP}" oifname "{UPLINK}" ip saddr {GUEST_IP} ip daddr {address}/{prefix} tcp dport {} ct state {{ new, established }} accept"#, rule.port)
            .expect("writing to a string succeeds");
    }
    Ok(rules)
}

fn namespace_policy(egress: &Egress) -> io::Result<String> {
    let rules = egress_rules(egress)?;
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
        jump egress
        iifname "{UPLINK}" oifname "{TAP}" ip daddr {GUEST_IP} ct state {{ established, related }} accept
    }}
    chain egress {{
{rules}    }}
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
