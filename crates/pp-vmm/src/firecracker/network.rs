mod firewall;
mod internet;
#[cfg(test)]
pub(super) use internet::LOW_INTERNET_CAPACITY;
mod link_ioctl;
mod pool;
pub(super) mod restore_probe;

pub(super) use pool::NetworkPool;

use firewall::Ruleset;
use internet::{InternetBudget, InternetCapacity, tracking_policy};
use link_ioctl::{fence_links_without_dump, link_is_up, lower_link, startup_interface_names};
use pp_profile::{Egress, EgressMode};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    ffi::CString,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, BufRead, BufReader, Write},
    net::Ipv4Addr,
    num::NonZeroUsize,
    os::{
        fd::AsRawFd,
        unix::{
            ffi::OsStrExt,
            fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::{Arc, Mutex, OnceLock, PoisonError, mpsc},
    time::Duration,
};
use uuid::Uuid;

pub const TAP: &str = "tap0";
pub const GUEST_IP: &str = "172.30.0.2";
const GATEWAY: &str = "172.30.0.1";
// Each sandbox has its own L2 segment. This address survives a rebuilt TAP.
const GATEWAY_MAC: &str = "02:00:00:00:00:01";
pub(super) const GUEST_MAC: &str = "02:00:00:00:00:02";
const UPLINK: &str = "uplink";
// Block special-use addresses as well as the runtime's transit subnet. Apply
// before conntrack, and check again on the host after any destination NAT.
const BLOCKED_IPV4: &str = "0.0.0.0/8, 10.0.0.0/8, 100.64.0.0/10, 127.0.0.0/8, 169.254.0.0/16, 172.16.0.0/12, 192.0.0.0/24, 192.0.2.0/24, 192.88.99.0/24, 192.168.0.0/16, 198.18.0.0/15, 198.51.100.0/24, 203.0.113.0/24, 224.0.0.0/3";
const PREVIOUS_INTERNET_CONNECTIONS: u32 = 256;
const NAMESPACE_INTERNET_TABLE: &str = "paperplanes_internet";
const INTERNET_BURST_PACKETS: u32 = 1024;
const SLOT_NETWORK: Ipv4Addr = Ipv4Addr::new(198, 18, 0, 0);
const SLOT_PREFIX: u8 = 18;
const HOST_TABLE: &str = "paperplanes_host";
const HOST_LOCK_DIR: &str = "/run/paperplanes-host";

/// Runs before startup touches sandbox storage or waits for any VM.
pub(super) fn fence_unverified_startup_links(
    max_sandboxes: u32,
    verify_sandboxes: impl FnOnce(BTreeMap<String, (u64, bool)>) -> BTreeSet<String>,
) -> io::Result<()> {
    let links = match dump_startup_links() {
        Ok(links) => links,
        Err(error) => return Err(fence_after_failed_dump(error)),
    };
    let devices: BTreeMap<_, _> = links
        .iter()
        .filter_map(|link| {
            Some((
                open_runtime_link(link)?.to_owned(),
                link["ifindex"].as_u64()?,
            ))
        })
        .collect();
    if devices.is_empty() {
        return Ok(());
    }
    let cap = InternetBudget::new(max_sandboxes).usable_connections().ok();
    let mut unverified: BTreeSet<_> = devices.keys().cloned().collect();
    let policies =
        retry_startup_check(|| Ruleset::read(&mut startup_command("nft"), &["list", "ruleset"]))
            .and_then(|actual| {
                let expected = Ruleset::render(&shared_firewall_rules(&format!(
                    "{SLOT_NETWORK}/{SLOT_PREFIX}"
                )))?;
                Ok((actual, expected))
            });
    if let Err(error) = &policies {
        eprintln!("cannot verify startup firewall state; fencing managed links: {error}");
    }
    if let Ok((mut actual, mut expected)) = policies
        && let Some(shared) = verified_shared_members(&mut actual, &mut expected)
    {
        let mut guards = Ruleset::default();
        if let Some(cap) = cap {
            let rules: Vec<_> = devices
                .keys()
                .filter(|device| shared.covers(device))
                .filter(|device| actual.has_table("inet", &internet_guard_table(device)))
                .map(|device| {
                    let address = namespace_ip(device_slot(device).expect("managed device slot"));
                    internet_guard_rules(device, address, cap)
                })
                .collect();
            // Bound nft's work per invocation. A failed batch cannot authorize
            // any guard in that batch or invalidate previously rendered guards.
            for batch in rules.chunks(24) {
                match Ruleset::render(&batch.concat()) {
                    Ok(batch) => guards.extend(batch),
                    Err(error) => {
                        eprintln!("cannot verify a batch of startup Internet guards: {error}")
                    }
                }
            }
        }
        let candidates = devices
            .into_iter()
            .filter_map(|(device, index)| {
                if !shared.covers(&device) {
                    return None;
                }
                let guarded = actual.table_matches(&guards, "inet", &internet_guard_table(&device));
                Some((device, (index, guarded)))
            })
            .collect();
        for verified in verify_sandboxes(candidates) {
            unverified.remove(&verified);
        }
    }
    fence_startup_devices(&unverified)
}

fn fence_startup_devices(devices: &BTreeSet<String>) -> io::Result<()> {
    if devices.is_empty() {
        return Ok(());
    }
    // Force batch processing so a failing link operation does not skip later
    // links. If the command fails, independently lower any remaining links.
    let batch: String = devices
        .iter()
        .map(|device| {
            format!(
                "link set dev {device} alias {} down\n",
                fenced_link_alias(device)
            )
        })
        .collect();
    if let Err(error) = feed(
        startup_command("ip").args(["-force", "-batch", "-"]),
        &batch,
    ) {
        eprintln!("could not mark and disable every unverified managed link: {error}");
        fence_inventory_devices(devices.iter().map(String::as_str), lower_link)?;
    }
    Ok(())
}

pub(super) fn host_lock_held() -> io::Error {
    io::Error::new(
        io::ErrorKind::WouldBlock,
        "another node holds the host network lock, or a command left over from the \
         previous start still does. The service tries again by itself",
    )
}

const STARTUP_COMMAND_TIMEOUT: &str = "2s";

fn startup_command(program: &str) -> Command {
    let mut cmd = Command::new("timeout");
    cmd.args([
        "--verbose",
        "--signal=KILL",
        STARTUP_COMMAND_TIMEOUT,
        program,
    ])
    .env("LC_ALL", "C");
    cmd
}

fn retry_startup_check<T>(mut check: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    for _ in 0..2 {
        match check() {
            Err(error) if error.kind() == io::ErrorKind::TimedOut => {}
            result => return result,
        }
    }
    check()
}

fn startup_link_output(ip: &mut Command) -> io::Result<Vec<u8>> {
    output(ip.args(["-j", "-d", "address", "show", "type", "veth"]))
}

fn dump_startup_links() -> io::Result<Vec<serde_json::Value>> {
    let output = retry_startup_check(|| startup_link_output(&mut startup_command("ip")))?;
    startup_links(&output)
}

fn startup_links(output: &[u8]) -> io::Result<Vec<serde_json::Value>> {
    let links = parse_startup_links(output)?;
    // Check the current network namespace independently of ip's type filter.
    // A private network namespace may still have a sysfs mount from the host.
    verify_startup_link_names(&links, &startup_interface_names(Duration::from_secs(2))?)?;
    Ok(links)
}

fn fence_after_failed_dump(error: io::Error) -> io::Error {
    match fence_links_without_dump() {
        Ok(()) => error,
        Err(fence) => io::Error::other(format!("{error}; fallback fencing failed: {fence}")),
    }
}

fn parse_startup_links(output: &[u8]) -> io::Result<Vec<serde_json::Value>> {
    let mut links: Vec<serde_json::Value> =
        serde_json::from_slice(output).map_err(io::Error::other)?;
    // iproute2 6.1 writes an empty object for each link excluded by the type filter.
    links.retain(|link| !link.as_object().is_some_and(serde_json::Map::is_empty));
    if links.iter().any(|link| {
        link["ifname"].as_str().is_none()
            || link["flags"].as_array().is_none()
            || link["ifindex"].as_u64().is_none()
            || link["linkinfo"]["info_kind"] != "veth"
    }) {
        return Err(io::Error::other("invalid startup veth inventory"));
    }
    Ok(links)
}

fn verify_startup_link_names(
    links: &[serde_json::Value],
    names: &BTreeSet<String>,
) -> io::Result<()> {
    let reported: BTreeSet<_> = links
        .iter()
        .filter_map(|link| link["ifname"].as_str())
        .collect();
    if let Some(missing) = names.iter().find(|name| {
        !name.bytes().any(|byte| byte.is_ascii_uppercase()) && !reported.contains(name.as_str())
    }) {
        return Err(io::Error::other(format!(
            "startup veth inventory is missing managed interface {missing}"
        )));
    }
    Ok(())
}

struct SharedPolicy {
    devices: BTreeSet<String>,
    links: BTreeSet<String>,
}

impl SharedPolicy {
    fn covers(&self, device: &str) -> bool {
        self.devices.contains(device) && self.links.contains(device)
    }
}

fn verified_shared_members(actual: &mut Ruleset, expected: &mut Ruleset) -> Option<SharedPolicy> {
    let expected = expected.remove_table("inet", HOST_TABLE)?;
    let mut actual = actual.remove_table("inet", HOST_TABLE)?;
    let mut devices = BTreeSet::new();
    let mut links = BTreeSet::new();
    for object in &mut actual {
        if object.kind != "set" {
            continue;
        }
        let name = object.fields.get("name")?.as_str()?;
        match name {
            "sandbox_devices" => {
                if let Some(elements) = object.fields.remove("elem") {
                    for element in elements.as_array()? {
                        let name = element.as_str()?;
                        if !runtime_device(name) || !devices.insert(name.to_owned()) {
                            return None;
                        }
                    }
                }
            }
            "sandbox_links" => {
                if let Some(elements) = object.fields.remove("elem") {
                    for element in elements.as_array()? {
                        let [name, address] = element["concat"].as_array()?.as_slice() else {
                            return None;
                        };
                        let name = name.as_str()?;
                        if element.as_object()?.len() != 1
                            || address.as_str()?.parse::<Ipv4Addr>().ok()?
                                != namespace_ip(device_slot(name).ok()?)
                            || !links.insert(name.to_owned())
                        {
                            return None;
                        }
                    }
                }
            }
            _ => (),
        }
    }
    (actual == expected).then_some(SharedPolicy { devices, links })
}

/// Owns the host network and cgroups even when nodes use different state paths.
pub(super) struct HostNetwork {
    lock: File,
    namespace_initialized: Mutex<bool>,
    internet: InternetBudget,
}

impl HostNetwork {
    fn new(lock: File, max_sandboxes: u32) -> Self {
        Self {
            lock,
            namespace_initialized: Mutex::new(false),
            internet: InternetBudget::new(max_sandboxes),
        }
    }

    pub(super) fn lock(max_sandboxes: u32) -> io::Result<Self> {
        let directory = Self::startup_lock()?.ok_or_else(host_lock_held)?;
        fs::create_dir_all("/run/netns")?;
        Ok(Self::new(directory, max_sandboxes))
    }

    /// Hold the same exclusive lock across preflight. A distinct lock would
    /// let a manual invocation race a running node's network helpers.
    pub(super) fn startup_lock() -> io::Result<Option<File>> {
        DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(HOST_LOCK_DIR)?;
        let directory = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
            .open(HOST_LOCK_DIR)?;
        let metadata = directory.metadata()?;
        if metadata.uid() != 0 || metadata.mode() & 0o077 != 0 {
            return Err(io::Error::other(format!(
                "{HOST_LOCK_DIR} must be accessible only to root"
            )));
        }
        match directory.try_lock() {
            Ok(()) => Ok(Some(directory)),
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(fs::TryLockError::Error(error)) => Err(error),
        }
    }

    #[cfg(test)]
    pub(super) fn for_test() -> Self {
        Self::new(tempfile::tempfile().unwrap(), 1)
    }

    #[cfg(test)]
    pub(super) fn with_test_sandbox_limit(&self, max_sandboxes: u32) -> Self {
        Self::new(self.lock.try_clone().unwrap(), max_sandboxes)
    }

    pub(super) fn check_egress_capacity(&self, egress: &Egress) -> io::Result<()> {
        if egress.mode == EgressMode::Internet {
            self.internet.check_available()?;
        }
        Ok(())
    }

    fn command(&self, program: &str) -> Command {
        let mut command = Command::new(program);
        let fd = self.lock.as_raw_fd();
        // A helper can still be in a privileged syscall when the node dies.
        // Keep the same flock alive until that helper exits. Only network
        // helpers inherit it, so surviving jailers cannot prevent recovery.
        unsafe {
            command.pre_exec(move || {
                if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        command
    }

    fn ip(&self, args: &[&str]) -> io::Result<()> {
        output(self.command("ip").args(args)).map(drop)
    }

    pub(super) fn remove_host_device(&self, name: &str) -> io::Result<()> {
        match self.ip(&["link", "del", name]) {
            Err(_) if !host_device_exists(name)? => Ok(()),
            result => result,
        }
    }

    pub(super) fn fence_inventory_links(&self) -> io::Result<()> {
        let links = startup_link_output(&mut self.command("ip"))
            .and_then(|output| startup_links(&output))
            .map_err(fence_after_failed_dump)?;
        fence_inventory_devices(
            links.iter().filter_map(open_runtime_link),
            |device| match self.ip(&[
                "link",
                "set",
                "dev",
                device,
                "alias",
                &fenced_link_alias(device),
                "down",
            ]) {
                Ok(()) => Ok(()),
                Err(down) => self.remove_host_device(device).map_err(|remove| {
                    io::Error::other(format!(
                        "link down failed: {down}; link removal failed: {remove}"
                    ))
                }),
            },
        )
    }

    pub(super) fn has_firewall(&self) -> io::Result<bool> {
        let tables = Ruleset::read(&mut self.command("nft"), &["list", "tables"])?;
        Ok(tables
            .table_names()
            .any(|table| table == ("inet", HOST_TABLE)))
    }

    fn add_namespace(&self, name: &str) -> io::Result<()> {
        let mut initialized = self
            .namespace_initialized
            .lock()
            .map_err(|_| io::Error::other("network namespace initialization lock poisoned"))?;
        if !*initialized {
            // The first ip netns add initializes the shared mount in /run/netns.
            self.ip(&["netns", "add", name])?;
            *initialized = true;
            return Ok(());
        }
        drop(initialized);
        self.ip(&["netns", "add", name])
    }

    fn remove_namespace(&self, name: &str) -> io::Result<()> {
        let path = Path::new("/run/netns").join(name);
        match named_namespace(&path)? {
            Some((_, true)) => self.ip(&["netns", "del", name]),
            // No namespace mount is visible here. Remove the backing file only.
            Some((_, false)) => fs::remove_file(path),
            None => Ok(()),
        }
    }

    pub(super) fn nft(&self, rules: &str) -> io::Result<()> {
        nft(&mut self.command("nft"), rules)
    }

    pub(super) fn verify_survivor_networks(
        &self,
        networks: &[&Network],
        departed: &[Network],
        reclaim: bool,
    ) -> io::Result<OrphanNetworks> {
        let mut actual = Ruleset::read(
            &mut self.command("nft"),
            &["list", "table", "inet", HOST_TABLE],
        )?;
        let mut expected = Ruleset::render(&shared_firewall_rules(&format!(
            "{SLOT_NETWORK}/{SLOT_PREFIX}"
        )))?;
        let shared = verified_shared_members(&mut actual, &mut expected)
            .ok_or_else(|| io::Error::other("invalid live-upgrade shared host firewall"))?;
        let expected: BTreeSet<_> = networks
            .iter()
            .map(|network| network.host_dev.as_str())
            .collect();
        if !expected.iter().all(|device| shared.covers(device)) {
            return Err(io::Error::other(
                "shared firewall is missing a live-upgrade survivor",
            ));
        }
        let mut orphan_devices: BTreeSet<_> = shared
            .devices
            .union(&shared.links)
            .filter(|device| !expected.contains(device.as_str()))
            .cloned()
            .collect();
        let devices = managed_names(Path::new("/sys/class/net"), runtime_device)?;
        let netns = Path::new("/run/netns");
        let namespaces = managed_names(netns, |name| runtime_name(name, "pp-"))?;
        let mut orphan_namespaces = namespaces;
        let mut protected_devices = BTreeSet::new();
        let mut protected_namespaces = BTreeSet::new();
        let mut protected_slots = BTreeSet::new();
        for network in networks {
            if !orphan_namespaces.remove(&network.namespace) {
                return Err(io::Error::other("missing survivor network namespace"));
            }
            if !devices.contains(&network.host_dev) {
                tracing::warn!(interface = %network.host_dev, "survivor host veth is absent; preserving its network and slot");
            }
            protected_devices.insert(network.host_dev.clone());
            let metadata = fs::metadata(network.path())?;
            if !protected_namespaces.insert((metadata.dev(), metadata.ino())) {
                return Err(io::Error::other(
                    "multiple survivors share a network namespace",
                ));
            }
            protected_slots.insert(device_slot(&network.host_dev)?);
            self.ip(&[
                "-n",
                &network.namespace,
                "link",
                "show",
                "dev",
                network.tap(),
            ])?;
        }
        orphan_devices.extend(devices.difference(&protected_devices).cloned());
        let departed_devices: BTreeSet<_> =
            departed.iter().map(|network| &network.host_dev).collect();
        let departed_namespaces: BTreeSet<_> =
            departed.iter().map(|network| &network.namespace).collect();
        if networks.iter().any(|live| {
            departed_devices.contains(&live.host_dev)
                || departed_namespaces.contains(&live.namespace)
        }) {
            return Err(io::Error::other(
                "departed network overlaps a live survivor",
            ));
        }
        if !reclaim
            && (orphan_devices
                .iter()
                .any(|device| !departed_devices.contains(device))
                || orphan_namespaces
                    .iter()
                    .any(|ns| !departed_namespaces.contains(ns)))
        {
            return Err(io::Error::other(
                "live-upgrade network inventory does not match the host",
            ));
        }
        let mut slots = BTreeSet::new();
        for network in departed {
            let slot = device_slot(&network.host_dev)?;
            if !protected_slots.contains(&slot) {
                slots.insert(slot);
            }
        }
        for device in &orphan_devices {
            let slot = device_slot(device)?;
            if protected_slots.contains(&slot) {
                return Err(io::Error::other(
                    "unaccounted device shares a live-upgrade survivor slot",
                ));
            }
            slots.insert(slot);
        }
        for namespace in &orphan_namespaces {
            let metadata = fs::metadata(netns.join(namespace))?;
            if protected_namespaces.contains(&(metadata.dev(), metadata.ino())) {
                return Err(io::Error::other(
                    "unaccounted namespace aliases a live-upgrade survivor",
                ));
            }
        }
        Ok(OrphanNetworks {
            devices: orphan_devices,
            namespaces: orphan_namespaces,
            slots,
        })
    }

    pub(super) fn install(&self) -> io::Result<()> {
        // External replies arrive addressed to the host's NAT IP. Reject
        // direct transit traffic before it can recreate a freed slot's tuples.
        let slot_range = format!("{SLOT_NETWORK}/{SLOT_PREFIX}");
        self.nft(&shared_firewall_rules(&slot_range))?;
        self.clear_recovered_conntrack(&slot_range)
    }

    pub(super) fn remove_orphans(&self) -> io::Result<()> {
        for entry in fs::read_dir("/sys/class/net")? {
            let name = entry?.file_name();
            if let Some(name) = name.to_str()
                && runtime_device(name)
            {
                self.remove_host_device(name)?;
            }
        }
        for entry in fs::read_dir("/run/netns")? {
            if let Some(name) = entry?.file_name().to_str()
                && runtime_name(name, "pp-")
            {
                self.remove_namespace(name)?;
            }
        }
        let tables = Ruleset::read(&mut self.command("nft"), &["list", "tables"])?;
        for (family, name) in tables.table_names() {
            if matches!(family, "inet" | "ip")
                && (runtime_name(name, "pp_")
                    || (family == "inet"
                        && (name == HOST_TABLE
                            || name
                                .strip_prefix("paperplanes_")
                                .is_some_and(runtime_device))))
            {
                output(self.command("nft").args(["delete", "table", family, name]))?;
            }
        }
        Ok(())
    }

    fn clear_recovered_conntrack(&self, slot_range: &str) -> io::Result<()> {
        // A crash can leave conntrack state with no interface to identify its
        // slot. Only the original direction supports CIDR filters. Flush it
        // first, then collect any remaining transit IPs from the table dump.
        for field in ["--orig-src", "--orig-dst"] {
            self.delete_conntrack(field, slot_range)?;
        }
        let mut child = self
            .command("conntrack")
            .env("LC_ALL", "C")
            .args(["-L", "-f", "ipv4"])
            .stdout(Stdio::piped())
            .spawn()?;
        let stdout = child.stdout.take().expect("conntrack stdout is piped");
        let addresses = remaining_transit_addresses(BufReader::new(stdout));
        if !child.wait()?.success() {
            return Err(io::Error::other("could not list host conntrack entries"));
        }
        for address in addresses? {
            self.clear_conntrack(address)?;
        }
        Ok(())
    }

    fn clear_conntrack(&self, address: Ipv4Addr) -> io::Result<()> {
        let address = address.to_string();
        for field in ["--orig-src", "--orig-dst", "--reply-src", "--reply-dst"] {
            self.delete_conntrack(field, &address)?;
        }
        Ok(())
    }

    fn delete_conntrack(&self, field: &str, address: &str) -> io::Result<()> {
        let reply = self
            .command("conntrack")
            .env("LC_ALL", "C")
            .args(["-D", "-f", "ipv4", field, address])
            .output()?;
        if conntrack_delete_cleared(&reply, || {
            output(
                self.command("conntrack")
                    .args(["-L", "-f", "ipv4", field, address]),
            )
        })? {
            return Ok(());
        }
        Err(io::Error::other(format!(
            "could not clear conntrack for {address}: {}",
            String::from_utf8_lossy(&reply.stderr).trim_end()
        )))
    }
}

fn conntrack_delete_cleared(
    reply: &Output,
    list: impl FnOnce() -> io::Result<Vec<u8>>,
) -> io::Result<bool> {
    if reply.status.success() {
        return Ok(true);
    }
    if reply.status.code() != Some(1) {
        return Ok(false);
    }
    let stderr = String::from_utf8_lossy(&reply.stderr);
    if stderr.lines().count() == 1
        && stderr
            .trim_end()
            .ends_with(": 0 flow entries have been deleted.")
    {
        return Ok(true);
    }
    // Other exit-1 responses need a successful, empty listing of the same selector.
    Ok(list()?.iter().all(u8::is_ascii_whitespace))
}

fn remaining_transit_addresses(reader: impl BufRead) -> io::Result<BTreeSet<Ipv4Addr>> {
    let mut addresses = BTreeSet::new();
    let mask = u32::MAX << (32 - SLOT_PREFIX);
    for line in reader.lines() {
        let line = line?;
        let fields = line.split_whitespace().filter_map(|field| {
            field
                .strip_prefix("src=")
                .or_else(|| field.strip_prefix("dst="))
        });
        let mut count = 0;
        for field in fields {
            let address = field.parse::<Ipv4Addr>().map_err(io::Error::other)?;
            if u32::from(address) & mask == u32::from(SLOT_NETWORK) {
                addresses.insert(address);
            }
            count += 1;
        }
        if count != 4 {
            return Err(io::Error::other("incomplete host conntrack tuple"));
        }
    }
    Ok(addresses)
}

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
    pub(super) fn identity(&self) -> crate::NetworkIdentity {
        crate::NetworkIdentity {
            namespace: self.namespace.clone(),
            host_dev: self.host_dev.clone(),
        }
    }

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

    pub(super) fn restore_namespace(&self, namespace: &File) -> io::Result<()> {
        let identity = namespace.metadata()?;
        let host = fs::metadata("/proc/self/ns/net")?;
        if !is_namespace_mount(namespace)? || same_inode(&identity, &host) {
            return Err(io::Error::other(
                "survivor has no distinct network namespace",
            ));
        }
        let path = self.path();
        match named_namespace(&path)? {
            Some((existing, true)) if same_inode(&existing.metadata()?, &identity) => return Ok(()),
            Some((_, true)) => {
                return Err(io::Error::other(
                    "survivor name refers to a different namespace",
                ));
            }
            Some((_, false)) => {}
            None => {
                OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o000)
                    .open(&path)?;
            }
        }
        // systemd's filesystem isolation keeps the previous node's bind mounts
        // private. The Firecracker process still owns the original network.
        let source = CString::new(format!("/proc/self/fd/{}", namespace.as_raw_fd()))
            .map_err(io::Error::other)?;
        let target = CString::new(path.as_os_str().as_bytes()).map_err(io::Error::other)?;
        let result = unsafe {
            libc::mount(
                source.as_ptr(),
                target.as_ptr(),
                std::ptr::null(),
                libc::MS_BIND,
                std::ptr::null(),
            )
        };
        if result == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn matches_slot(&self, slot: u16) -> bool {
        self.namespace
            .strip_prefix("pp-")
            .and_then(|name| Uuid::parse_str(name).ok())
            .is_some_and(|id| *self == Self::new(id, slot))
    }

    pub const API_PATH: &str = "/network-interfaces/eth0";

    pub fn tap(&self) -> &str {
        &self.tap
    }

    pub fn boot_arg() -> String {
        format!("ip={GUEST_IP}::{GATEWAY}:255.255.255.252:paperplanes:eth0:off")
    }

    pub fn create(&self, host: &HostNetwork, uid: u32, egress: &Egress) -> io::Result<()> {
        let connections = internet_connections(host, egress)?;
        let mut policy = namespace_policy(egress, connections)?;
        if egress.mode == EgressMode::Internet {
            policy.push_str(&self.namespace_internet_policy());
        }
        host.add_namespace(&self.namespace)?;
        host.ip(&[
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
        let tap = self.tap();
        self.ns_batch(host, &format!(
            "tuntap add dev {tap} mode tap user {uid}\nlink set dev {tap} address {GATEWAY_MAC}\naddr add {GATEWAY}/30 dev {tap}\naddr add {}/30 dev {UPLINK}\n",
            self.namespace_ip,
        ))?;
        host.ip(&[
            "addr",
            "add",
            &format!("{}/30", self.host_ip),
            "dev",
            &self.host_dev,
        ])?;
        self.update_host_firewall(host, "add")?;
        self.guard_internet(host, egress, connections)?;
        self.install_policy(host, &policy)?;
        self.ns_batch(host, &format!(
            "link set dev lo up\nlink set dev {} up\nlink set dev {UPLINK} up\nroute add default via {}\n",
            self.tap(), self.host_ip,
        ))?;
        self.ns(host, &["sysctl", "-qw", "net.ipv4.ip_forward=1"])?;
        host.ip(&[
            "link",
            "set",
            "dev",
            &self.host_dev,
            "alias",
            &runtime_link_alias(&self.host_dev),
            "up",
        ])?;
        let host_gro = output(
            host.command("ethtool")
                .args(["-K", &self.host_dev, "gro", "on"]),
        );
        let namespace_gro = self.ns(host, &["ethtool", "-K", UPLINK, "gro", "on"]);
        // Firecracker configures the TAP offloads when it activates virtio-net.
        // Software GRO on the veth peer stays on the normal routed nftables path.
        tracing::debug!(
            target: "pp_exec_stats", namespace = %self.namespace, host_dev = %self.host_dev,
            host_gro = ?host_gro.map(drop), namespace_gro = ?namespace_gro,
            "sandbox veth GRO configuration"
        );
        Ok(())
    }

    pub(super) fn apply_claimed_egress(
        &self,
        host: &HostNetwork,
        egress: &Egress,
    ) -> io::Result<()> {
        if !link_is_up(&self.host_dev)? {
            return Err(io::Error::other("warm sandbox host link is down"));
        }
        self.apply_egress(host, egress)
    }

    pub fn apply_egress(&self, host: &HostNetwork, egress: &Egress) -> io::Result<()> {
        let connections = internet_connections(host, egress)?;
        let rules = egress_rules(egress, connections)?;
        self.guard_internet(host, egress, connections)?;
        // Replace the policy atomically, including when the incoming policy is empty.
        let mut batch = format!(
            "destroy table inet {NAMESPACE_INTERNET_TABLE}\nflush chain inet paperplanes egress\n"
        );
        if egress.mode == EgressMode::Internet {
            batch.push_str(&self.namespace_internet_policy());
        }
        for rule in rules.lines() {
            use std::fmt::Write as _;
            writeln!(batch, "add rule inet paperplanes egress {rule}")
                .expect("writing to a string succeeds");
        }
        self.install_policy(host, &batch)
    }

    pub(super) fn internet_guard_matches(&self, host: &HostNetwork) -> bool {
        let Ok(connections) = host.internet.connections() else {
            return false;
        };
        let table = internet_guard_table(&self.host_dev);
        rules_match(
            &mut host.command("nft"),
            &["list", "table", "inet", &table],
            &self.internet_guard_policy(connections),
        ) && host.internet.reserve(&self.host_dev).is_ok()
    }

    pub(super) fn internet_namespace_matches(&self, host: &HostNetwork) -> bool {
        let Ok(connections) = host.internet.connections() else {
            return false;
        };
        rules_match(
            host.command("ip")
                .args(["netns", "exec", &self.namespace, "nft"]),
            &["list", "table", "inet", NAMESPACE_INTERNET_TABLE],
            &self.namespace_internet_policy(),
        ) && self.internet_egress_matches(host, connections)
    }

    pub(super) fn legacy_clone_egress_open(&self, host: &HostNetwork) -> bool {
        // Before durable clone initialization markers, the old runtime could
        // only install the 256-connection chain after initialization and warmup.
        self.internet_egress_matches(host, PREVIOUS_INTERNET_CONNECTIONS)
            || host
                .internet
                .connections()
                .is_ok_and(|connections| self.internet_egress_matches(host, connections))
    }

    fn internet_egress_matches(&self, host: &HostNetwork, connections: u32) -> bool {
        let rules = internet_egress_rules(connections);
        let expected = format!("table inet paperplanes {{\nchain egress {{\n{rules}}}\n}}\n");
        rules_match(
            host.command("ip")
                .args(["netns", "exec", &self.namespace, "nft"]),
            &["list", "chain", "inet", "paperplanes", "egress"],
            &expected,
        )
    }

    pub(super) fn set_host_link_up(&self, host: &HostNetwork, up: bool) -> io::Result<()> {
        host.ip(&[
            "link",
            "set",
            "dev",
            &self.host_dev,
            if up { "up" } else { "down" },
        ])
    }

    pub(super) fn fence_host_link(
        &self,
        host: &HostNetwork,
        stop_sandbox: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<bool> {
        let dev = &self.host_dev;
        fence_link(
            || {
                if link_is_up(dev).unwrap_or(false) {
                    host.ip(&[
                        "link",
                        "set",
                        "dev",
                        dev,
                        "alias",
                        &fenced_link_alias(dev),
                        "down",
                    ])
                } else {
                    host.ip(&["link", "set", "dev", dev, "down"])
                }
            },
            || host.remove_host_device(dev),
            stop_sandbox,
        )
    }

    pub(super) fn check_namespace_firewall(&self, host: &HostNetwork) -> io::Result<()> {
        self.ns(host, &["nft", "list", "table", "inet", "paperplanes"])
    }

    pub(super) fn closed_policy_matches(
        &self,
        host: &HostNetwork,
        egress: &Egress,
        cache: &OffPolicyCache,
    ) -> bool {
        let Ok(Some(index)) = host_device_index(&self.host_dev) else {
            return false;
        };
        let Ok(expected) = closed_policy(egress) else {
            return false;
        };
        verify_off_rules(
            read_off_rules(host.command("ip").args(["netns", "exec", &self.namespace])),
            u64::from(index),
            &expected,
            cache,
        )
    }

    pub(super) fn recover_closed_policy(
        &self,
        host: &HostNetwork,
        egress: &Egress,
        idle_clone: bool,
        reopen_link: bool,
        cache: &OffPolicyCache,
        fence: impl FnOnce() -> io::Result<bool>,
    ) -> io::Result<()> {
        let Some(index) = host_device_index(&self.host_dev)? else {
            return Ok(());
        };
        let expected = closed_policy(egress);
        let rules_match_expected = |expected: &str| {
            verify_off_rules(
                read_off_rules(host.command("ip").args(["netns", "exec", &self.namespace])),
                u64::from(index),
                expected,
                cache,
            )
        };
        if !expected
            .as_ref()
            .is_ok_and(|policy| rules_match_expected(policy))
        {
            if !fence()? {
                return Ok(());
            }
            let expected = expected?;
            // Replace our tables atomically, then verify what the kernel
            // installed before a fence may be lifted.
            self.install_policy(host, &format!(
                "destroy table inet {NAMESPACE_INTERNET_TABLE}\ndestroy table inet paperplanes\ndestroy table ip paperplanes\n{expected}"
            ))?;
            self.ns(host, &["conntrack", "-F"])?;
            host.clear_conntrack(self.namespace_ip)?;
            if !rules_match_expected(&expected) {
                return Err(io::Error::other("could not verify restored Off firewall"));
            }
        }
        if !reopen_link {
            return Ok(());
        }
        let reopen = if idle_clone {
            // An idle clone is host-owned and will be handed to a customer.
            // Restore verified links even if ioctl fencing left no marker.
            !link_is_up(&self.host_dev)?
        } else {
            let link = output(host.command("ip").args([
                "-j",
                "-d",
                "link",
                "show",
                "dev",
                &self.host_dev,
            ]))?;
            let link: Vec<serde_json::Value> =
                serde_json::from_slice(&link).map_err(io::Error::other)?;
            link.first()
                .is_some_and(|link| link["ifalias"] == fenced_link_alias(&self.host_dev))
        };
        if reopen {
            host.ip(&[
                "link",
                "set",
                "dev",
                &self.host_dev,
                "alias",
                &runtime_link_alias(&self.host_dev),
                "up",
            ])?;
        }
        Ok(())
    }

    pub(super) fn recover_internet_guard(
        &self,
        host: &HostNetwork,
        egress: &Egress,
        repair: bool,
        reopen_link: bool,
        configure_interface: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        let dev = &self.host_dev;
        if !host_device_exists(dev)? {
            return Ok(());
        }
        if repair {
            self.apply_egress(host, egress)?;
            // A replaced ct count expression cannot count entries made under
            // the old expression. Discard them at both layers before reopening.
            self.ns(host, &["conntrack", "-F"])?;
            host.clear_conntrack(self.namespace_ip)?;
        }
        configure_interface()?;
        if reopen_link {
            self.open_verified_link(host)?;
        }
        Ok(())
    }

    pub(super) fn open_verified_link(&self, host: &HostNetwork) -> io::Result<()> {
        host.ip(&[
            "link",
            "set",
            "dev",
            &self.host_dev,
            "alias",
            &runtime_link_alias(&self.host_dev),
            "up",
        ])
    }

    // Namespace NAT and host NAT use independent conntrack tables. Each
    // needs its own limit since their entries can expire at different times.
    fn guard_internet(
        &self,
        host: &HostNetwork,
        egress: &Egress,
        connections: u32,
    ) -> io::Result<()> {
        if egress.mode != EgressMode::Internet {
            return Ok(());
        }
        host.internet.reserve(&self.host_dev)?;
        let table = internet_guard_table(&self.host_dev);
        host.nft(&format!(
            "destroy table inet {table}\n{}",
            self.internet_guard_policy(connections)
        ))
    }

    fn internet_guard_policy(&self, connections: u32) -> String {
        internet_guard_rules(&self.host_dev, self.namespace_ip, connections)
    }

    fn namespace_internet_policy(&self) -> String {
        tracking_policy(NAMESPACE_INTERNET_TABLE, self.tap(), GUEST_IP, "")
    }

    #[cfg(test)]
    pub(super) fn install_previous_internet_policy(&self, host: &HostNetwork) -> io::Result<()> {
        use std::fmt::Write as _;
        let table = internet_guard_table(&self.host_dev);
        let forward = internet_guard_forward(&self.host_dev, PREVIOUS_INTERNET_CONNECTIONS);
        host.nft(&format!(
            "destroy table inet {table}\ntable inet {table} {{\n{forward}}}"
        ))?;
        let mut batch = format!(
            "destroy table inet {NAMESPACE_INTERNET_TABLE}\nflush chain inet paperplanes egress\n"
        );
        for rule in internet_egress_rules(PREVIOUS_INTERNET_CONNECTIONS).lines() {
            writeln!(batch, "add rule inet paperplanes egress {rule}").unwrap();
        }
        self.install_policy(host, &batch)
    }

    fn install_policy(&self, host: &HostNetwork, policy: &str) -> io::Result<()> {
        let mut command = host.command("ip");
        command.args(["netns", "exec", &self.namespace, "nft"]);
        nft(&mut command, policy)
    }

    pub fn remove(&self, host: &HostNetwork) -> io::Result<()> {
        // Disconnect the peer before flushing. A failed cleanup keeps the
        // slot reserved, and retries can start after any of these steps.
        host.remove_host_device(&self.host_dev)?;
        host.remove_namespace(&self.namespace)?;
        self.update_host_firewall(host, "destroy")?;
        host.nft(&format!(
            "destroy table inet {}",
            internet_guard_table(&self.host_dev)
        ))?;
        host.clear_conntrack(self.namespace_ip)?;
        host.internet.release(&self.host_dev)
    }

    fn update_host_firewall(&self, host: &HostNetwork, operation: &str) -> io::Result<()> {
        let dev = &self.host_dev;
        let addr = self.namespace_ip;
        host.nft(&format!(
            r#"{operation} element inet {HOST_TABLE} sandbox_devices {{ "{dev}" }}
{operation} element inet {HOST_TABLE} sandbox_links {{ "{dev}" . {addr} }}
"#,
        ))
    }

    pub fn host_forwarding() -> io::Result<()> {
        if fs::read_to_string("/proc/sys/net/ipv4/ip_forward")?.trim() != "1" {
            return Err(io::Error::other(
                "enable host net.ipv4.ip_forward before running the node",
            ));
        }
        Ok(())
    }

    fn ns(&self, host: &HostNetwork, args: &[&str]) -> io::Result<()> {
        output(
            host.command("ip")
                .args(["netns", "exec", &self.namespace])
                .args(args),
        )
        .map(drop)
    }

    fn ns_batch(&self, host: &HostNetwork, commands: &str) -> io::Result<()> {
        let mut command = host.command("ip");
        command.args(["netns", "exec", &self.namespace, "ip", "-batch", "-"]);
        feed(&mut command, commands)
    }
}

fn same_inode(first: &fs::Metadata, second: &fs::Metadata) -> bool {
    (first.dev(), first.ino()) == (second.dev(), second.ino())
}

fn is_namespace_mount(file: &File) -> io::Result<bool> {
    let mut stat = std::mem::MaybeUninit::<libc::statfs>::uninit();
    if unsafe { libc::fstatfs(file.as_raw_fd(), stat.as_mut_ptr()) } == -1 {
        return Err(io::Error::last_os_error());
    }
    let filesystem_type = unsafe { stat.assume_init() }.f_type;
    Ok(i128::from(filesystem_type) == i128::from(libc::NSFS_MAGIC))
}

fn named_namespace(path: &Path) -> io::Result<Option<(File, bool)>> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_PATH)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mounted = is_namespace_mount(&file)?;
    let metadata = file.metadata()?;
    if !mounted
        && !(metadata.is_file()
            && metadata.uid() == 0
            && metadata.len() == 0
            && metadata.nlink() == 1)
    {
        return Err(io::Error::other("invalid network namespace backing file"));
    }
    Ok(Some((file, mounted)))
}

fn namespace_ip(slot: u16) -> Ipv4Addr {
    let [high, low] = (slot * 4).to_be_bytes();
    Ipv4Addr::new(198, 18, high, low + 2)
}

fn shared_firewall_rules(slot_range: &str) -> String {
    format!(
        r#"
table inet {HOST_TABLE} {{
    set sandbox_devices {{
        type ifname
    }}
    set sandbox_links {{
        type ifname . ipv4_addr
    }}
    chain prerouting {{
        type filter hook prerouting priority -300; policy accept;
        ip daddr {slot_range} drop
        iifname . ip saddr @sandbox_links accept
        ip saddr {slot_range} drop
    }}
    chain output {{
        type filter hook output priority -300; policy accept;
        ip daddr {slot_range} ip protocol != icmp drop
        ip saddr {slot_range} ip protocol != icmp drop
    }}
    chain input {{
        type filter hook input priority -10; policy accept;
        iifname @sandbox_devices drop
    }}
    chain forward {{
        type filter hook forward priority -10; policy accept;
        iifname @sandbox_devices oifname @sandbox_devices drop
        iifname @sandbox_devices ip daddr {{ {BLOCKED_IPV4} }} drop
        iifname @sandbox_devices tcp flags & (fin | syn | rst | ack) != syn ct state new drop
        iifname . ip saddr @sandbox_links ct direction original ct state {{ established, new }} accept
        iifname @sandbox_devices drop
        oifname . ip daddr @sandbox_links ct direction reply ct state {{ established, related }} accept
        oifname @sandbox_devices drop
    }}
    chain nat {{
        type nat hook postrouting priority 100; policy accept;
        iifname . ip saddr @sandbox_links masquerade
    }}
}}
"#
    )
}

fn default_tap() -> String {
    TAP.into()
}

fn runtime_device(name: &str) -> bool {
    name.strip_prefix("ppv").is_some_and(|suffix| {
        suffix.len() == 11 && suffix.bytes().all(|byte| byte.is_ascii_hexdigit())
    })
}

fn open_runtime_link(link: &serde_json::Value) -> Option<&str> {
    let device = link["ifname"].as_str()?;
    let slot = device_slot(device).ok()?;
    let up = link["flags"].as_array()?.iter().any(|flag| flag == "UP");
    if !up
        || link["linkinfo"]["info_kind"] != "veth"
        || device.bytes().any(|byte| byte.is_ascii_uppercase())
    {
        return None;
    }
    if link["ifalias"] == runtime_link_alias(device) || link["ifalias"] == fenced_link_alias(device)
    {
        return Some(device);
    }
    // Links created by older versions carry the slot's reserved address
    // before being brought up. A matching name alone does not identify them.
    let mut host_ip = namespace_ip(slot).octets();
    host_ip[3] -= 1;
    let address = Ipv4Addr::from(host_ip).to_string();
    link["addr_info"]
        .as_array()?
        .iter()
        .any(|info| info["family"] == "inet" && info["prefixlen"] == 30 && info["local"] == address)
        .then_some(device)
}

fn runtime_link_alias(device: &str) -> String {
    format!("paperplanes:{device}")
}

fn fenced_link_alias(device: &str) -> String {
    format!("paperplanes:fenced:{device}")
}

fn fence_inventory_devices<'a>(
    devices: impl IntoIterator<Item = &'a str>,
    mut fence: impl FnMut(&str) -> io::Result<()>,
) -> io::Result<()> {
    let mut failure = None;
    for device in devices {
        if let Err(error) = fence(device) {
            tracing::error!(interface = %device, %error, "could not fence managed link after startup inventory failed");
            failure.get_or_insert_with(|| io::Error::other(format!("{device}: {error}")));
        }
    }
    failure.map_or(Ok(()), Err)
}

fn managed_names(directory: &Path, matches: impl Fn(&str) -> bool) -> io::Result<BTreeSet<String>> {
    let mut names = BTreeSet::new();
    for entry in fs::read_dir(directory)? {
        let name = entry?.file_name();
        if let Some(name) = name.to_str().filter(|name| matches(name)) {
            names.insert(name.to_owned());
        }
    }
    Ok(names)
}

fn host_device_exists(name: &str) -> io::Result<bool> {
    host_device_index(name).map(|index| index.is_some())
}

fn host_device_index(name: &str) -> io::Result<Option<u32>> {
    let name = CString::new(name).map_err(io::Error::other)?;
    let index = unsafe { libc::if_nametoindex(name.as_ptr()) };
    if index != 0 {
        return Ok(Some(index));
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ENODEV | libc::ENXIO) => Ok(None),
        _ => Err(error),
    }
}

pub(super) struct OrphanNetworks {
    devices: BTreeSet<String>,
    namespaces: BTreeSet<String>,
    slots: BTreeSet<u16>,
}

impl OrphanNetworks {
    pub fn remove(self, host: &HostNetwork) -> io::Result<()> {
        for device in &self.devices {
            host.remove_host_device(device)?;
            let address = namespace_ip(device_slot(device)?);
            let table = internet_guard_table(device);
            host.nft(&format!(
                r#"destroy table inet {table}
destroy element inet {HOST_TABLE} sandbox_devices {{ "{device}" }}
destroy element inet {HOST_TABLE} sandbox_links {{ "{device}" . {address} }}
"#
            ))?;
        }
        for namespace in self.namespaces {
            host.remove_namespace(&namespace)?;
        }
        for slot in self.slots {
            host.clear_conntrack(namespace_ip(slot))?;
        }
        for device in self.devices {
            host.internet.release(&device)?;
        }
        Ok(())
    }
}

fn device_slot(device: &str) -> io::Result<u16> {
    if !runtime_device(device) {
        return Err(io::Error::other("invalid managed network device"));
    }
    u16::from_str_radix(&device[3..6], 16).map_err(io::Error::other)
}

fn runtime_name(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix)
        .is_some_and(|suffix| suffix.len() == 32 && Uuid::parse_str(suffix).is_ok())
}

fn fence_link(
    down: impl FnOnce() -> io::Result<()>,
    remove: impl FnOnce() -> io::Result<()>,
    stop_sandbox: impl FnOnce() -> io::Result<()>,
) -> io::Result<bool> {
    if down().is_ok() {
        return Ok(true);
    }
    if remove().is_ok() {
        return Ok(false);
    }
    stop_sandbox()?;
    Err(io::Error::other(
        "stopped sandbox after failing to disconnect its host link",
    ))
}

#[test]
fn failed_link_down_removes_the_link_or_stops_the_sandbox() {
    let fail = || Err(io::Error::other("test link failure"));
    assert!(!fence_link(fail, || Ok(()), || panic!("link already removed")).unwrap());
    let stopped = std::cell::Cell::new(false);
    assert!(
        fence_link(fail, fail, || {
            stopped.set(true);
            Ok(())
        })
        .is_err()
    );
    assert!(stopped.get());
}

fn internet_guard_rules(device: &str, address: Ipv4Addr, connections: u32) -> String {
    tracking_policy(
        &internet_guard_table(device),
        device,
        address,
        &internet_guard_forward(device, connections),
    )
}

fn internet_guard_forward(dev: &str, connections: u32) -> String {
    format!(
        r#"    chain forward {{
        type filter hook forward priority -20; policy accept;
        iifname "{dev}" meta nfproto != ipv4 drop
        iifname "{dev}" ip daddr {{ {BLOCKED_IPV4} }} drop
        iifname "{dev}" meta l4proto {{ tcp, udp }} th dport 25 drop
        iifname "{dev}" ct state new limit rate over 1024/second burst {INTERNET_BURST_PACKETS} packets drop
        iifname "{dev}" ct state new ct count over {connections} drop
    }}
"#
    )
}

pub(super) fn internet_guard_table(device: &str) -> String {
    format!("paperplanes_{device}")
}

pub(super) fn check_internet_image(egress: &Egress, protocol: u32) -> io::Result<()> {
    if egress.mode == EgressMode::Internet && protocol < pp_guest::INTERNET_DNS_PROTOCOL {
        return Err(io::Error::other(
            "internet egress requires a guest image with internet DNS support",
        ));
    }
    Ok(())
}

pub(super) fn internet_admission_error(error: &io::Error) -> Option<crate::VmmError> {
    InternetCapacity::admission_error(error)
}

fn internet_connections(host: &HostNetwork, egress: &Egress) -> io::Result<u32> {
    if egress.mode == EgressMode::Internet {
        return host.internet.connections();
    }
    Ok(0)
}

fn rules_match(command: &mut Command, args: &[&str], expected: &str) -> bool {
    Ruleset::read(command, args).is_ok_and(|actual| {
        Ruleset::render_list(expected, args).is_ok_and(|expected| actual.matches(&expected))
    })
}

fn closed_policy(egress: &Egress) -> io::Result<String> {
    if egress.mode == EgressMode::Internet {
        return Err(io::Error::other("expected an Off egress policy"));
    }
    namespace_policy(egress, 0)
}

pub(super) fn startup_off_rules_match(
    namespace: &File,
    host_index: u64,
    egress: &Egress,
    cache: &OffPolicyCache,
) -> bool {
    let Ok(expected) = closed_policy(egress) else {
        return false;
    };
    // Pin the namespace across both queries. The uplink must belong to the
    // exact host veth inspected earlier, not merely an Off-configured VM.
    let path = format!(
        "--net=/proc/{}/fd/{}",
        std::process::id(),
        namespace.as_raw_fd()
    );
    let result =
        retry_startup_check(|| read_off_rules(startup_command("nsenter").args([&path, "--"])));
    if let Err(error) = &result {
        eprintln!("cannot verify startup namespace firewall: {error}");
    }
    verify_off_rules(result, host_index, &expected, cache)
}

// A verification pass can share references across workers. Per-policy cells
// avoid duplicate renders without serializing renders of different policies.
#[derive(Default)]
pub(super) struct OffPolicyCache {
    policies: Mutex<BTreeMap<String, Arc<OnceLock<io::Result<Ruleset>>>>>,
}

impl OffPolicyCache {
    fn matches(&self, actual: &Ruleset, policy: &str) -> bool {
        let reference = {
            let mut policies = self.policies.lock().unwrap_or_else(PoisonError::into_inner);
            Arc::clone(policies.entry(policy.to_owned()).or_default())
        };
        reference
            .get_or_init(|| Ruleset::render(policy))
            .as_ref()
            .is_ok_and(|expected| actual.matches(expected))
    }
}

fn read_off_rules(command: &mut Command) -> io::Result<Vec<u8>> {
    output(command.args([
        "sh",
        "-ec",
        "ip -j -d link show dev uplink; exec nft --json --stateless --numeric-priority list ruleset",
    ]))
}

fn verify_off_rules(
    result: io::Result<Vec<u8>>,
    host_index: u64,
    expected: &str,
    cache: &OffPolicyCache,
) -> bool {
    result.is_ok_and(|result| {
        let Ok(result) = std::str::from_utf8(&result) else {
            return false;
        };
        let Some((link, rules)) = result.split_once('\n') else {
            return false;
        };
        let Ok(links) = serde_json::from_str::<Vec<serde_json::Value>>(link) else {
            return false;
        };
        matches!(links.as_slice(), [link]
            if link["ifname"] == UPLINK
                && link["linkinfo"]["info_kind"] == "veth"
                && link["link_index"].as_u64() == Some(host_index)
        ) && Ruleset::parse(rules.as_bytes()).is_ok_and(|actual| cache.matches(&actual, expected))
    })
}

fn internet_egress_rules(connections: u32) -> String {
    format!(
        r#"iifname "{TAP}" oifname "{UPLINK}" ip saddr {GUEST_IP} ct state new ct count over {connections} drop
iifname "{TAP}" oifname "{UPLINK}" ip saddr {GUEST_IP} meta l4proto {{ tcp, udp }} ct state {{ new, established }} accept
"#
    )
}

fn egress_rules(egress: &Egress, connections: u32) -> io::Result<String> {
    use std::fmt::Write as _;
    if egress.mode == EgressMode::Internet {
        if !egress.allowlist.is_empty() {
            return Err(io::Error::other(
                "internet egress requires an empty allowlist",
            ));
        }
        return Ok(internet_egress_rules(connections));
    }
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
        let mask = u32::MAX.checked_shl(u32::from(32 - prefix)).unwrap_or(0);
        let network = Ipv4Addr::from(u32::from(address) & mask);
        let destination = if prefix == 32 {
            network.to_string()
        } else {
            format!("{network}/{prefix}")
        };
        writeln!(rules, r#"iifname "{TAP}" oifname "{UPLINK}" ip saddr {GUEST_IP} ip daddr {destination} tcp dport {} ct state {{ established, new }} accept"#, rule.port)
            .expect("writing to a string succeeds");
    }
    Ok(rules)
}

fn namespace_policy(egress: &Egress, connections: u32) -> io::Result<String> {
    let rules = egress_rules(egress, connections)?;
    Ok(format!(
        r#"
table inet paperplanes {{
    chain prerouting {{
        type filter hook prerouting priority -300; policy accept;
        iifname "{TAP}" meta nfproto != ipv4 drop
        iifname "{TAP}" ip saddr != {GUEST_IP} drop
        iifname "{TAP}" ip daddr {{ {BLOCKED_IPV4} }} drop
        iifname "{TAP}" meta l4proto {{ tcp, udp }} th dport {{ 0, 25 }} drop
    }}
    chain input {{
        type filter hook input priority 0; policy drop;
    }}
    chain forward {{
        type filter hook forward priority 0; policy drop;
        iifname "{TAP}" tcp flags & (fin | syn | rst | ack) != syn ct state new drop
        iifname "{TAP}" ct direction original jump egress
        iifname "{UPLINK}" oifname "{TAP}" ip daddr {GUEST_IP} ct direction reply ct state {{ established, related }} accept
    }}
    chain egress {{
{rules}    }}
}}
table ip paperplanes {{
    chain nat {{
        type nat hook postrouting priority 100; policy accept;
        oifname "{UPLINK}" ip saddr {GUEST_IP} masquerade
    }}
}}
"#
    ))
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
        return Err(command_failure(command, &output));
    }
    result
}

fn command_failure(command: &Command, output: &Output) -> io::Error {
    let stderr = String::from_utf8_lossy(&output.stderr);
    // GNU timeout and its child can both be killed by KILL. The verbose
    // diagnostic distinguishes the deadline from a child killed separately.
    if command.get_program() == "timeout"
        && stderr
            .lines()
            .any(|line| line.starts_with("timeout: sending signal KILL to command "))
    {
        return io::Error::new(
            io::ErrorKind::TimedOut,
            format!("{command:?} timed out after {STARTUP_COMMAND_TIMEOUT}"),
        );
    }
    if stderr.trim().is_empty() {
        return io::Error::other(format!("{command:?} failed with {}", output.status));
    }
    io::Error::other(format!("{command:?}: {}", stderr.trim()))
}

pub fn output(command: &mut Command) -> io::Result<Vec<u8>> {
    let output = command.output()?;
    if output.status.success() {
        return Ok(output.stdout);
    }
    Err(command_failure(command, &output))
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
    fn startup_timeout_reports_the_deadline_and_retries_only_read_checks() {
        let mut attempts = 0;
        let result = retry_startup_check(|| {
            attempts += 1;
            if attempts < 3 {
                output(startup_command("sleep").arg("30"))
            } else {
                output(startup_command("printf").arg("recovered"))
            }
        });
        assert_eq!(result.unwrap(), b"recovered");
        assert_eq!(attempts, 3);

        let error = output(startup_command("sleep").arg("30")).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(error.to_string().contains("timed out after 2s"));
    }

    #[test]
    fn startup_check_retries_are_bounded_and_skip_ordinary_errors() {
        let mut attempts = 0;
        let result = retry_startup_check(|| {
            attempts += 1;
            Err::<(), _>(io::Error::from(io::ErrorKind::TimedOut))
        });
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert_eq!(attempts, 3);

        let mut attempts = 0;
        let result = retry_startup_check(|| {
            attempts += 1;
            output(startup_command("sh").args(["-c", "exit 19"]))
        });
        assert_eq!(attempts, 1);
        assert!(result.unwrap_err().to_string().contains("exit status: 19"));
    }

    #[test]
    fn startup_inventory_ignores_only_empty_filter_placeholders() {
        assert!(parse_startup_links(b"[{},{}]").unwrap().is_empty());
        let links = parse_startup_links(
            br#"[{},{"ifname":"ppv001aabbccdd","flags":["UP"],"ifindex":3,
                  "linkinfo":{"info_kind":"veth"},"ifalias":"paperplanes:ppv001aabbccdd"},{}]"#,
        )
        .unwrap();
        assert_eq!(links.len(), 1);
        assert_eq!(open_runtime_link(&links[0]), Some("ppv001aabbccdd"));
        let names = BTreeSet::from(["ppv001aabbccdd".to_owned()]);
        verify_startup_link_names(&links, &names).unwrap();
        assert!(verify_startup_link_names(&[], &names).is_err());

        for malformed in [
            "[{},null]",
            "[{},[]]",
            r#"[{},{"unexpected":null}]"#,
            r#"[{},{"ifname":"ppv001aabbccdd","flags":[],"linkinfo":{"info_kind":"veth"}}]"#,
            r#"[{},{"ifname":"ppv001aabbccdd","flags":[],"ifindex":3,"linkinfo":{"info_kind":"dummy"}}]"#,
        ] {
            assert!(
                parse_startup_links(malformed.as_bytes()).is_err(),
                "{malformed}"
            );
        }
    }

    #[test]
    fn inventory_fences_only_up_runtime_veths() {
        let mut link = serde_json::json!({
            "ifname": "ppv001aabbccdd",
            "flags": ["UP"],
            "linkinfo": {"info_kind": "veth"},
            "addr_info": [{"family": "inet", "local": "198.18.0.5", "prefixlen": 30}]
        });
        assert_eq!(open_runtime_link(&link), Some("ppv001aabbccdd"));
        for (pointer, unrelated) in [
            ("/ifname", serde_json::json!("ppv001aabbccDD")),
            ("/linkinfo/info_kind", serde_json::json!("dummy")),
            ("/addr_info/0/local", serde_json::json!("198.18.0.1")),
            ("/flags", serde_json::json!(["LOWER_UP"])),
        ] {
            let field = link.pointer_mut(pointer).unwrap();
            let original = std::mem::replace(field, unrelated);
            assert!(open_runtime_link(&link).is_none());
            *link.pointer_mut(pointer).unwrap() = original;
        }
        link["addr_info"] = serde_json::json!([]);
        assert!(open_runtime_link(&link).is_none());
        link["ifalias"] = serde_json::json!("paperplanes:ppv001aabbccdd");
        assert_eq!(open_runtime_link(&link), Some("ppv001aabbccdd"));
    }

    #[test]
    fn a_failed_inventory_fence_does_not_skip_later_devices() {
        let mut attempted = Vec::new();
        let result = fence_inventory_devices(["one", "two", "three"], |device| {
            attempted.push(device.to_owned());
            if device == "two" {
                return Err(io::Error::other("test link failure"));
            }
            Ok(())
        });
        assert_eq!(attempted, ["one", "two", "three"]);
        assert_eq!(result.unwrap_err().to_string(), "two: test link failure");
    }

    #[test]
    fn finds_recovered_transit_addresses_in_both_directions() {
        let entries = b"udp 17 10 src=192.0.2.1 dst=192.0.2.2 sport=42 dport=43 src=198.18.0.2 dst=192.0.2.1\n\
                        tcp 6 10 src=198.18.63.254 dst=192.0.2.2 sport=42 dport=43 src=192.0.2.2 dst=198.18.64.2\n";
        let actual = remaining_transit_addresses(&entries[..]).unwrap();
        assert_eq!(
            actual,
            BTreeSet::from([
                "198.18.0.2".parse().unwrap(),
                "198.18.63.254".parse().unwrap()
            ])
        );
        assert!(remaining_transit_addresses(&b"src=192.0.2.1\n"[..]).is_err());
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

#[cfg(test)]
mod startup_review_tests {
    use super::*;
    use serde_json::json;
    use std::os::unix::process::ExitStatusExt;

    #[test]
    fn shared_policy_checks_rules_and_set_member_shape() {
        let expected = json!({"nftables": [
            {"set": {"family": "inet", "table": HOST_TABLE, "name": "sandbox_devices", "type": "ifname"}},
            {"set": {"family": "inet", "table": HOST_TABLE, "name": "sandbox_links", "type": ["ifname", "ipv4_addr"]}},
            {"rule": {"family": "inet", "table": HOST_TABLE, "chain": "forward", "expr": [{"drop": null}]}}
        ]});
        let parse = |value: &serde_json::Value| {
            Ruleset::parse(&serde_json::to_vec(value).unwrap()).unwrap()
        };
        let mut live = expected.clone();
        let device = "ppv00012345678";
        live["nftables"][0]["set"]["elem"] = json!([device]);
        live["nftables"][1]["set"]["elem"] = json!([{"concat": [device, "198.18.0.2"]}]);
        assert!(
            verified_shared_members(&mut parse(&live), &mut parse(&expected))
                .unwrap()
                .covers(device)
        );

        for (pointer, tampering) in [
            ("/nftables/2/rule/expr", json!([{"accept": null}])),
            ("/nftables/0/set/elem", json!([device, device])),
            (
                "/nftables/0/set/elem",
                json!([{"elem": {"val": device, "comment": "unexpected"}}]),
            ),
            (
                "/nftables/1/set/elem",
                json!([{"concat": [device, "198.18.0.3"]}]),
            ),
            (
                "/nftables/1/set/elem",
                json!([{"concat": [device, "198.18.0.2"], "comment": "unexpected"}]),
            ),
        ] {
            let mut altered = live.clone();
            *altered.pointer_mut(pointer).unwrap() = tampering;
            assert!(
                verified_shared_members(&mut parse(&altered), &mut parse(&expected)).is_none(),
                "{pointer}"
            );
        }
    }

    #[test]
    fn conntrack_verifies_unknown_exit_one_without_scanning_known_empty_deletes() {
        let mut reply = Output {
            status: std::process::ExitStatus::from_raw(1 << 8),
            stdout: Vec::new(),
            stderr: b"conntrack v1.4.8 (conntrack-tools): 0 flow entries have been deleted.\n"
                .to_vec(),
        };
        assert!(conntrack_delete_cleared(&reply, || panic!("unexpected table scan")).unwrap());
        reply.stderr.extend_from_slice(b"unexpected error\n");
        assert!(conntrack_delete_cleared(&reply, || Ok(b" \n".to_vec())).unwrap());
        assert!(!conntrack_delete_cleared(&reply, || Ok(b"entry".to_vec())).unwrap());
        assert!(conntrack_delete_cleared(&reply, || Err(io::Error::other("list failed"))).is_err());
        reply.status = std::process::ExitStatus::from_raw(2 << 8);
        assert!(!conntrack_delete_cleared(&reply, || panic!("unexpected table scan")).unwrap());
    }
}
