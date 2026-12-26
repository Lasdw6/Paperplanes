use super::{HostNetwork, Network};
use pp_profile::{Egress, EgressMode};
use std::{
    collections::VecDeque,
    io,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use uuid::Uuid;

const REFILL_INTERVAL: Duration = Duration::from_millis(250);

pub(in crate::firecracker) struct NetworkPool {
    state: Arc<PoolState>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

struct PoolState {
    host: Arc<HostNetwork>,
    slots: Mutex<Slots>,
    uid_base: u32,
    slot_limit: usize,
    admission_ceiling: AtomicUsize,
    stopping: AtomicBool,
}

struct Slots {
    free: Vec<u16>,
    ready: Vec<(u16, Network)>,
    cleaning: VecDeque<(u16, Network)>,
    building: usize,
    uncommitted: usize,
    last_claim: Option<Instant>,
}

impl NetworkPool {
    pub(in crate::firecracker) fn new(
        host: Arc<HostNetwork>,
        max_slots: u16,
        uid_base: u32,
    ) -> Self {
        Self {
            state: Arc::new(PoolState {
                host,
                slots: Mutex::new(Slots {
                    free: (0..max_slots).rev().collect(),
                    ready: Vec::new(),
                    cleaning: VecDeque::new(),
                    building: 0,
                    uncommitted: 0,
                    last_claim: None,
                }),
                uid_base,
                slot_limit: usize::from(max_slots),
                admission_ceiling: AtomicUsize::new(usize::from(max_slots)),
                stopping: AtomicBool::new(false),
            }),
            worker: Mutex::new(None),
        }
    }

    pub(in crate::firecracker) fn start(
        &mut self,
        target: usize,
        admission_ceiling: usize,
        refill_allowed: impl Fn() -> bool + Send + Sync + 'static,
        host_has_headroom: impl Fn() -> bool + Send + Sync + 'static,
    ) -> io::Result<()> {
        let worker = self
            .worker
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        if worker.is_some() {
            return Err(io::Error::other("network pool is already running"));
        }
        if target == 0 {
            return Ok(());
        }
        self.state
            .admission_ceiling
            .store(admission_ceiling, Ordering::Release);
        tracing::info!(target, "network pool refill scheduled");
        let state = Arc::clone(&self.state);
        *worker = Some(
            thread::Builder::new()
                .name("paperplanes-network-pool".into())
                .spawn(move || {
                    while !state.stopping.load(Ordering::Acquire) {
                        if !refill_allowed()
                            || !state.retry_cleanup()
                            || !host_has_headroom()
                            || !state.refill_one(target)
                        {
                            thread::park_timeout(REFILL_INTERVAL);
                        }
                    }
                })?,
        );
        Ok(())
    }

    pub(in crate::firecracker) fn available(&self) -> usize {
        let slots = self.state.slots();
        slots.free.len() + slots.ready.len()
    }

    pub(in crate::firecracker) fn claim(&self, id: Uuid) -> Option<(u16, Network, bool)> {
        let mut slots = self.state.slots();
        slots.last_claim = Some(Instant::now());
        if let Some((slot, network)) = slots.ready.pop() {
            slots.uncommitted += 1;
            return Some((slot, network, true));
        }
        let slot = slots.free.pop()?;
        Some((slot, Network::new(id, slot), false))
    }

    // Only a stack that has never been assigned to a VM can return to ready.
    pub(in crate::firecracker) fn abandon(&self, slot: u16, network: Network, prepared: bool) {
        let mut slots = self.state.slots();
        if prepared {
            slots.uncommitted -= 1;
            slots.ready.push((slot, network));
        } else {
            slots.free.push(slot);
        }
    }

    pub(in crate::firecracker) fn commit(&self, prepared: bool) {
        if prepared {
            self.state.slots().uncommitted -= 1;
        }
    }

    pub(in crate::firecracker) fn release(&self, slot: u16) {
        self.state.slots().free.push(slot);
    }

    pub(in crate::firecracker) fn reserve_survivor(&self, slot: u16) {
        self.state
            .slots()
            .free
            .retain(|candidate| *candidate != slot);
    }

    pub(in crate::firecracker) fn prepared_networks(&self) -> Vec<crate::NetworkIdentity> {
        self.state
            .slots()
            .ready
            .iter()
            .map(|(_, network)| network.identity())
            .collect()
    }
    pub(in crate::firecracker) fn shutdown(&self) -> io::Result<()> {
        let mut worker = self.worker.lock().unwrap_or_else(PoisonError::into_inner);
        let mut result = Ok(());
        if let Some(worker) = worker.take() {
            self.state.stopping.store(true, Ordering::Release);
            worker.thread().unpark();
            if worker.join().is_err() {
                result = Err(io::Error::other("network refill worker panicked"));
            }
        }
        let mut slots = self.state.slots();
        let ready = std::mem::take(&mut slots.ready);
        let cleaning = std::mem::take(&mut slots.cleaning);
        drop(slots);
        for (slot, network) in ready.into_iter().chain(cleaning) {
            if let Err(error) = network.remove(&self.state.host) {
                tracing::warn!(slot, %error, "could not remove idle network stack");
                self.state.slots().cleaning.push_back((slot, network));
                result = result.and(Err(error));
            }
        }
        result
    }
}

impl Drop for NetworkPool {
    fn drop(&mut self) {
        if let Err(error) = self.shutdown() {
            tracing::warn!(%error, "network pool cleanup incomplete");
        }
    }
}

impl PoolState {
    fn slots(&self) -> MutexGuard<'_, Slots> {
        self.slots.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn reserve_build(&self, target: usize, background: bool) -> Option<u16> {
        let mut slots = self.slots();
        if slots.ready.len() + slots.building + slots.uncommitted >= target
            || self.slot_limit - slots.free.len() >= self.admission_ceiling.load(Ordering::Acquire)
            || !slots.cleaning.is_empty()
        {
            return None;
        }
        // Refill one stack at a time after a burst, using no foreground setup
        // permits. Keep a cold slot available near the namespace limit.
        if background
            && (slots.free.len() <= 1
                || slots
                    .last_claim
                    .is_some_and(|claim| claim.elapsed() < REFILL_INTERVAL))
        {
            return None;
        }
        let slot = slots.free.pop()?;
        slots.building += 1;
        Some(slot)
    }

    fn refill_one(&self, target: usize) -> bool {
        let Some(slot) = self.reserve_build(target, true) else {
            return false;
        };
        let network = Network::new(Uuid::new_v4(), slot);
        let egress = Egress {
            mode: EgressMode::DenyByDefault,
            allowlist: Vec::new(),
        };
        if let Err(error) = network.create(&self.host, self.uid_base + u32::from(slot), &egress) {
            tracing::warn!(slot, %error, "could not prepare network stack");
            let cleanup = network.remove(&self.host);
            let mut slots = self.slots();
            slots.building -= 1;
            if let Err(error) = cleanup {
                tracing::warn!(slot, %error, "will retry network cleanup before reusing slot");
                slots.cleaning.push_back((slot, network));
            } else {
                slots.free.push(slot);
            }
            return false;
        }
        let mut slots = self.slots();
        slots.building -= 1;
        slots.ready.push((slot, network));
        true
    }

    fn retry_cleanup(&self) -> bool {
        let pending = self.slots().cleaning.pop_front();
        let Some((slot, network)) = pending else {
            return true;
        };
        if network.remove(&self.host).is_ok() {
            self.slots().free.push(slot);
            true
        } else {
            self.slots().cleaning.push_back((slot, network));
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::firecracker::network::{HOST_TABLE, output};
    use pp_profile::EgressRule;
    use std::{
        collections::HashSet,
        io::{BufRead, BufReader},
        path::Path,
        process::{Command, Stdio},
    };

    fn wait_ready(pool: &NetworkPool, expected: usize) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while pool.state.slots().ready.len() != expected {
            assert!(Instant::now() < deadline, "network pool did not refill");
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn start_returns_before_background_refill_and_allows_a_cold_claim() {
        use std::sync::mpsc;

        let host = Arc::new(HostNetwork::new(tempfile::tempfile().unwrap(), 64));
        let mut pool = NetworkPool::new(host, 2, 200_000);
        let (started, worker_entered) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let wait = Mutex::new(Some(wait));
        let finished = Arc::new(AtomicBool::new(false));
        let worker_finished = Arc::clone(&finished);
        pool.start(
            1,
            2,
            || true,
            move || {
                if let Some(wait) = wait.lock().unwrap().take() {
                    let _ = started.send(());
                    let _ = wait.recv_timeout(Duration::from_secs(5));
                    worker_finished.store(true, Ordering::Release);
                }
                false
            },
        )
        .unwrap();
        worker_entered.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(!finished.load(Ordering::Acquire));
        assert!(!pool.claim(Uuid::new_v4()).unwrap().2);
        release.send(()).unwrap();
    }

    #[test]
    fn ready_building_and_claimed_stacks_share_one_slot_budget() {
        let host = Arc::new(HostNetwork::new(tempfile::tempfile().unwrap(), 64));
        let pool = NetworkPool::new(host, 3, 200_000);
        let ready = pool.state.reserve_build(1, false).unwrap();
        assert!(pool.state.reserve_build(1, false).is_none());
        let network = Network::new(Uuid::new_v4(), ready);
        {
            let mut slots = pool.state.slots();
            slots.building -= 1;
            slots.ready.push((ready, network.clone()));
        }
        let (slot, claimed, prepared) = pool.claim(Uuid::new_v4()).unwrap();
        assert!(prepared && slot == ready && claimed == network);
        assert!(pool.state.reserve_build(1, false).is_none());
        pool.abandon(slot, claimed, prepared);
        let (slot, _, prepared) = pool.claim(Uuid::new_v4()).unwrap();
        assert!(prepared && slot == ready);
        pool.commit(prepared);

        let building = pool.state.reserve_build(1, false).unwrap();
        let (cold, cold_network, prepared) = pool.claim(Uuid::new_v4()).unwrap();
        assert!(!prepared);
        assert_eq!(HashSet::from([ready, building, cold]).len(), 3);
        assert!(pool.claim(Uuid::new_v4()).is_none());
        pool.abandon(cold, cold_network, false);
        assert_eq!(pool.claim(Uuid::new_v4()).unwrap().0, cold);
        pool.release(cold);
        pool.release(ready);
        assert!(pool.state.reserve_build(1, true).is_none());
    }

    #[test]
    fn background_refill_leaves_capacity_for_cold_claims() {
        let host = Arc::new(HostNetwork::new(tempfile::tempfile().unwrap(), 64));
        let pool = NetworkPool::new(host, 2, 200_000);
        assert!(pool.state.reserve_build(2, true).is_some());
        assert!(pool.state.reserve_build(2, true).is_none());
        assert!(pool.claim(Uuid::new_v4()).is_some());
    }

    #[test]
    fn occupied_slots_reduce_the_admission_budget_for_prewarm() {
        let host = Arc::new(HostNetwork::new(tempfile::tempfile().unwrap(), 64));
        let pool = NetworkPool::new(host, 4, 200_000);
        pool.state.admission_ceiling.store(1, Ordering::Release);
        let (slot, _, _) = pool.claim(Uuid::new_v4()).unwrap();
        assert!(pool.state.reserve_build(4, false).is_none());
        pool.release(slot);
        assert!(pool.state.reserve_build(4, false).is_some());
        assert!(pool.state.reserve_build(4, false).is_none());
    }

    #[test]
    #[ignore = "requires root in a dedicated Linux mount and network namespace"]
    fn isolates_egress_between_claims_and_cleans_up_networks() {
        assert_eq!(std::env::var("PP_NETWORK_POOL_TEST").as_deref(), Ok("1"));
        let host = Arc::new(HostNetwork::lock(96).unwrap());
        assert!(HostNetwork::lock(96).is_err());
        host.remove_orphans().unwrap();
        host.install().unwrap();
        let mut pool = NetworkPool::new(Arc::clone(&host), 2, 200_000);
        pool.start(1, 2, || true, || true).unwrap();
        wait_ready(&pool, 1);
        let (slot, first, prepared) = pool.claim(Uuid::new_v4()).unwrap();
        assert!(prepared && first.matches_slot(slot));
        pool.commit(prepared);
        let (cold, cold_network, prepared) = pool.claim(Uuid::new_v4()).unwrap();
        assert!(!prepared);
        assert_ne!(first.namespace_ip, cold_network.namespace_ip);
        assert!(pool.claim(Uuid::new_v4()).is_none());
        pool.abandon(cold, cold_network, prepared);

        let egress = |address: &str| Egress {
            mode: EgressMode::DenyByDefault,
            allowlist: vec![EgressRule {
                host: address.into(),
                port: 443_u16.try_into().unwrap(),
            }],
        };
        let rules = |network: &Network| {
            String::from_utf8(
                output(Command::new("ip").args([
                    "netns",
                    "exec",
                    &network.namespace,
                    "nft",
                    "list",
                    "chain",
                    "inet",
                    "paperplanes",
                    "egress",
                ]))
                .unwrap(),
            )
            .unwrap()
        };
        let seed_conntrack = |original: &str, reply: &str| {
            output(Command::new("conntrack").args([
                "-I",
                "-p",
                "udp",
                "--orig-src",
                original,
                "--orig-dst",
                "192.0.2.1",
                "--reply-src",
                reply,
                "--reply-dst",
                original,
                "--sport",
                "4242",
                "--dport",
                "4343",
                "--reply-port-src",
                "4343",
                "--reply-port-dst",
                "4242",
                "--timeout",
                "60",
            ]))
            .unwrap();
        };
        let conntrack = |field: &str, network: &Network| {
            output(Command::new("conntrack").args([
                "-L",
                "-f",
                "ipv4",
                field,
                &network.namespace_ip.to_string(),
            ]))
            .unwrap()
        };
        let assert_removed = |network: &Network| {
            assert!(!network.path().exists());
            assert!(!Path::new("/sys/class/net").join(&network.host_dev).exists());
            let host_rules = output(Command::new("nft").args(["list", "ruleset"])).unwrap();
            assert!(
                !String::from_utf8(host_rules)
                    .unwrap()
                    .contains(&network.host_dev)
            );
            assert!(conntrack("--orig-src", network).is_empty());
            assert!(conntrack("--reply-src", network).is_empty());
        };

        assert!(!rules(&first).contains("accept"));
        // A rejected allowlist must leave even its valid first entry uninstalled.
        let mut rejected = egress("192.0.2.10");
        rejected.allowlist.extend(egress("invalid IPv4").allowlist);
        assert!(first.apply_egress(&host, &rejected).is_err());
        assert!(!rules(&first).contains("accept"));
        check_tcp_egress(&host, &first, &egress("93.184.216.250"));
        assert!(rules(&first).contains("93.184.216.250"));
        first
            .ns(
                &host,
                &["ip", "link", "add", "tenant-dummy", "type", "dummy"],
            )
            .unwrap();
        first
            .ns_batch(&host, "route add blackhole 203.0.113.0/24\nneigh replace 198.18.0.1 lladdr 02:00:00:00:12:34 nud permanent dev uplink\n")
            .unwrap();
        seed_conntrack(&first.namespace_ip.to_string(), "192.0.2.1");
        seed_conntrack("192.0.2.2", &first.namespace_ip.to_string());
        assert!(!conntrack("--orig-src", &first).is_empty());
        assert!(!conntrack("--reply-src", &first).is_empty());
        first.remove(&host).unwrap();
        assert_removed(&first);
        pool.release(slot);

        let deadline = Instant::now() + Duration::from_secs(10);
        while pool.state.slots().ready.is_empty() {
            assert!(
                Instant::now() < deadline,
                "the background worker did not refill"
            );
            thread::sleep(Duration::from_millis(10));
        }
        let (next_slot, next, prepared) = pool.claim(Uuid::new_v4()).unwrap();
        assert!(prepared && next_slot == slot);
        assert_ne!(first.namespace, next.namespace);
        assert_eq!(first.namespace_ip, next.namespace_ip);
        assert!(
            next.ns(&host, &["ip", "link", "show", "dev", "tenant-dummy"])
                .is_err()
        );
        assert!(
            output(host.command("ip").args([
                "-n",
                &next.namespace,
                "route",
                "show",
                "203.0.113.0/24",
            ]))
            .unwrap()
            .is_empty()
        );
        assert!(
            output(host.command("ip").args([
                "-n",
                &next.namespace,
                "neigh",
                "show",
                "nud",
                "permanent",
            ]))
            .unwrap()
            .is_empty()
        );
        assert!(!rules(&next).contains("accept"));
        next.apply_egress(&host, &egress("192.0.2.20")).unwrap();
        assert!(rules(&next).contains("192.0.2.20"));
        assert!(!rules(&next).contains("93.184.216.250"));
        seed_conntrack("192.0.2.2", &next.namespace_ip.to_string());

        // The claimed stack is outside the idle pool. The startup sweep also
        // removes stacks without a surviving machine record after a crash.
        drop(pool);
        assert!(next.path().exists());
        // Also exercise a crash after the veth was removed but before conntrack was flushed.
        host.ip(&["link", "del", &next.host_dev]).unwrap();
        assert!(!conntrack("--reply-src", &next).is_empty());
        host.remove_orphans().unwrap();
        host.install().unwrap();
        assert_removed(&next);

        // A broken host firewall leaves a partial setup. Its IP stays reserved
        // until an idempotent cleanup succeeds.
        host.nft(&format!(
            "delete table inet {HOST_TABLE}\ntable inet {HOST_TABLE} {{\n    set sandbox_devices {{ type inet_service; }}\n}}\n"
        ))
        .unwrap();
        let pool = NetworkPool::new(Arc::clone(&host), 2, 200_000);
        assert!(!pool.state.refill_one(1));
        assert_eq!(pool.state.slots().cleaning.len(), 1);
        let (other, _, _) = pool.claim(Uuid::new_v4()).unwrap();
        assert_eq!(other, 1);
        assert!(pool.claim(Uuid::new_v4()).is_none());
        host.remove_orphans().unwrap();
        host.install().unwrap();
        assert!(pool.state.retry_cleanup());
        assert_eq!(pool.claim(Uuid::new_v4()).unwrap().0, 0);
        drop(pool);

        let mut pool = NetworkPool::new(Arc::clone(&host), 128, 200_000);
        pool.start(100, 128, || true, || true).unwrap();
        wait_ready(&pool, 100);
        let slots = pool.state.slots();
        assert_eq!(slots.ready.len(), 100);
        let addresses: HashSet<_> = slots
            .ready
            .iter()
            .map(|(_, net)| net.namespace_ip)
            .collect();
        assert_eq!(addresses.len(), 100);
        assert_eq!(
            output(Command::new("nft").args(["list", "tables"])).unwrap(),
            format!("table inet {HOST_TABLE}\n").as_bytes(),
        );
        let idle = slots.ready[0].1.clone();
        drop(slots);
        pool.shutdown().unwrap();
        assert!(pool.prepared_networks().is_empty());
        assert_removed(&idle);
        assert!(std::fs::read_dir("/run/netns").unwrap().next().is_none());
        drop(pool);
        assert_removed(&idle);
        host.remove_orphans().unwrap();
        assert!(
            !std::fs::read_dir("/run/netns")
                .unwrap()
                .any(|entry| entry.is_ok())
        );
        assert!(
            output(Command::new("nft").args(["list", "tables"]))
                .unwrap()
                .is_empty()
        );

        let mut helper = host.command("sleep").arg("60").spawn().unwrap();
        drop(host);
        assert!(HostNetwork::lock(96).is_err());
        helper.kill().unwrap();
        helper.wait().unwrap();
        assert!(HostNetwork::lock(96).is_ok());
    }

    #[test]
    #[ignore = "requires root in a dedicated Linux mount and network namespace"]
    fn internet_packets_are_public_only_and_recycled_networks_start_closed() {
        assert_eq!(std::env::var("PP_NETWORK_POOL_TEST").as_deref(), Ok("1"));
        let host = HostNetwork::lock(96).unwrap();
        host.install().unwrap();
        host.ip(&["netns", "add", "peer"]).unwrap();
        host.ip(&[
            "link", "add", "test-ext", "type", "veth", "peer", "name", "eth0", "netns", "peer",
        ])
        .unwrap();
        host.ip(&["addr", "add", "192.0.2.1/30", "dev", "test-ext"])
            .unwrap();
        host.ip(&["link", "set", "test-ext", "up"]).unwrap();
        host.ip(&["-n", "peer", "addr", "add", "192.0.2.2/30", "dev", "eth0"])
            .unwrap();
        host.ip(&["-n", "peer", "link", "set", "eth0", "up"])
            .unwrap();
        host.ip(&["route", "add", "default", "via", "192.0.2.2"])
            .unwrap();
        output(
            host.command("sysctl")
                .args(["-qw", "net.ipv4.ip_forward=1"]),
        )
        .unwrap();

        let off = Egress {
            mode: EgressMode::DenyByDefault,
            allowlist: Vec::new(),
        };
        let on = Egress {
            mode: EgressMode::Internet,
            allowlist: Vec::new(),
        };
        let configure_guest = |network: &Network, guest: &str| {
            host.ip(&["netns", "add", guest]).unwrap();
            network.ns_batch(&host, &format!("link del tap0\nlink add tap0 type veth peer name eth0 netns {guest}\naddr add 172.30.0.1/30 dev tap0\nlink set tap0 up\n")).unwrap();
            host.ip(&["-n", guest, "addr", "add", "172.30.0.2/30", "dev", "eth0"])
                .unwrap();
            host.ip(&["-n", guest, "link", "set", "eth0", "up"])
                .unwrap();
            host.ip(&["-n", guest, "route", "add", "default", "via", "172.30.0.1"])
                .unwrap();
        };
        let script = include_str!("internet_packets.py");
        let mut peer = host
            .command("ip")
            .args(["netns", "exec", "peer", "python3", "-c", script, "peer"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut ready = String::new();
        BufReader::new(peer.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        assert_eq!(ready.trim(), "ready");
        let resolver = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(resolver.path(), pp_guest::INTERNET_RESOLV_CONF).unwrap();
        let run_guest = |guest, mode, arg| {
            output(host.command("ip").args([
                "netns",
                "exec",
                guest,
                "unshare",
                "--mount",
                "--propagation",
                "private",
                "sh",
                "-ec",
                r#"mount --bind "$1" /etc/resolv.conf; exec python3 -c "$2" "$3" "$4""#,
                "packet-test",
                resolver.path().to_str().unwrap(),
                script,
                mode,
                arg,
            ]))
            .unwrap()
        };

        let first = Network::new(Uuid::new_v4(), 0);
        first.create(&host, 0, &off).unwrap();
        configure_guest(&first, "guest");
        run_guest("guest", "off", "");
        // The network pool and the initialized clone use this transition.
        first.apply_egress(&host, &on).unwrap();
        run_guest("guest", "on", "");
        first.remove(&host).unwrap();
        assert!(
            output(host.command("nft").args([
                "list",
                "table",
                "inet",
                &super::super::internet_guard_table(&first.host_dev)
            ]))
            .is_err()
        );
        host.ip(&["netns", "del", "guest"]).unwrap();

        // Build with the same transit IP and a fresh network identity.
        let reused = Network::new(Uuid::new_v4(), 0);
        assert_eq!(first.namespace_ip, reused.namespace_ip);
        reused.create(&host, 0, &off).unwrap();
        configure_guest(&reused, "guest");
        run_guest("guest", "off", "");
        reused.remove(&host).unwrap();
        host.ip(&["netns", "del", "guest"]).unwrap();
        let cap = host.internet.connections().unwrap();
        eprintln!("production limit for 96 sandboxes: {cap} tracked connections per sandbox");
        assert_eq!(cap, 537);
        let conntrack = |network: &Network, sandbox: bool, protocol: &str, port: &str| {
            let mut command = if sandbox {
                let mut command = host.command("ip");
                command.args(["netns", "exec", &network.namespace, "conntrack", "-L"]);
                command
            } else {
                let mut command = host.command("conntrack");
                command.args(["-L", "--orig-src", &network.namespace_ip.to_string()]);
                command
            };
            String::from_utf8(output(command.args(["-p", protocol, "--dport", port])).unwrap())
                .unwrap()
        };
        for mode in ["dns-200", "tcp-64", "tcp-500", "dns-sequential"] {
            let network = Network::new(Uuid::new_v4(), 0);
            network.create(&host, 0, &on).unwrap();
            configure_guest(&network, "guest");
            let report = String::from_utf8(run_guest("guest", mode, "")).unwrap();
            eprintln!("{mode}: {}", report.trim());
            let completed = report
                .split_whitespace()
                .find(|word| word.contains('/'))
                .unwrap();
            let (ok, total) = completed.split_once('/').unwrap();
            assert_eq!(ok, total);
            if mode == "dns-200" || mode == "tcp-64" {
                for (layer, sandbox) in [("host", false), ("sandbox", true)] {
                    let (protocol, port) = if mode == "dns-200" {
                        ("udp", "53")
                    } else {
                        ("tcp", "443")
                    };
                    let entries = conntrack(&network, sandbox, protocol, port);
                    let timeout = entries
                        .lines()
                        .map(|line| {
                            line.split_whitespace()
                                .nth(2)
                                .unwrap()
                                .parse::<u32>()
                                .unwrap()
                        })
                        .max()
                        .unwrap();
                    eprintln!(
                        "{layer} {mode}: {} tracked after closing sockets, longest expires in {timeout}s",
                        entries.lines().count()
                    );
                    if mode == "dns-200" {
                        assert!(timeout <= 5);
                    }
                }
            }
            network.remove(&host).unwrap();
            host.ip(&["netns", "del", "guest"]).unwrap();
        }

        let first = Network::new(Uuid::new_v4(), 0);
        let second = Network::new(Uuid::new_v4(), 1);
        for (network, guest) in [(&first, "guest"), (&second, "second")] {
            network.create(&host, 0, &on).unwrap();
            configure_guest(network, guest);
        }
        let cap_arg = cap.to_string();
        let report = run_guest("guest", "cap", &cap_arg);
        eprintln!("{}", String::from_utf8(report).unwrap().trim());
        let count_first = || conntrack(&first, false, "udp", "8443").lines().count();
        assert_eq!(count_first(), cap as usize);
        run_guest("second", "udp", "");
        assert_eq!(count_first(), cap as usize);
        eprintln!("second sandbox received public UDP with the first at its cap");
        thread::sleep(Duration::from_secs(6));
        assert_eq!(count_first(), cap as usize, "non-DNS UDP expired early");
        for (network, guest) in [(&first, "guest"), (&second, "second")] {
            network.remove(&host).unwrap();
            host.ip(&["netns", "del", guest]).unwrap();
        }

        peer.kill().unwrap();
        peer.wait().unwrap();
        host.ip(&["netns", "del", "peer"]).unwrap();
    }

    fn check_tcp_egress(host: &HostNetwork, network: &Network, policy: &Egress) {
        let guest = "test-guest";
        let peer = "test-peer";
        host.ip(&["netns", "add", guest]).unwrap();
        host.ip(&["netns", "add", peer]).unwrap();
        output(
            host.command("sysctl")
                .args(["-qw", "net.ipv4.ip_forward=1"]),
        )
        .unwrap();

        // Substitute a veth for the TAP to exercise the real packet path without KVM.
        network.ns_batch(host, "link del tap0\nlink add tap0 type veth peer name eth0 netns test-guest\naddr add 172.30.0.1/30 dev tap0\nlink set tap0 up\n").unwrap();
        host.ip(&["-n", guest, "addr", "add", "172.30.0.2/30", "dev", "eth0"])
            .unwrap();
        host.ip(&["-n", guest, "link", "set", "eth0", "up"])
            .unwrap();
        host.ip(&["-n", guest, "route", "add", "default", "via", "172.30.0.1"])
            .unwrap();
        host.ip(&[
            "link", "add", "test-ext", "type", "veth", "peer", "name", "eth0", "netns", peer,
        ])
        .unwrap();
        host.ip(&["addr", "add", "93.184.216.249/30", "dev", "test-ext"])
            .unwrap();
        host.ip(&["link", "set", "test-ext", "up"]).unwrap();
        host.ip(&[
            "-n",
            peer,
            "addr",
            "add",
            "93.184.216.250/30",
            "dev",
            "eth0",
        ])
        .unwrap();
        host.ip(&["-n", peer, "link", "set", "eth0", "up"]).unwrap();

        let mut server = host
            .command("ip")
            .args([
                "netns",
                "exec",
                peer,
                "python3",
                "-c",
                r#"
import socket
with socket.socket() as listener:
    listener.bind(('93.184.216.250', 443))
    listener.listen()
    listener.settimeout(15)
    print('ready', flush=True)
    connection, address = listener.accept()
    with connection:
        assert address[0] == '93.184.216.249'
        connection.sendall(b'ok')
"#,
            ])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut ready = String::new();
        BufReader::new(server.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        assert_eq!(ready.trim_end(), "ready");

        let connect = || {
            output(host.command("ip").args([
                "netns",
                "exec",
                guest,
                "python3",
                "-c",
                r#"
import socket
with socket.create_connection(('93.184.216.250', 443), timeout=1) as conn:
    assert conn.makefile('rb').read(2) == b'ok'
"#,
            ]))
        };
        assert!(connect().is_err());
        network
            .install_policy(host, "rename chain inet paperplanes egress egress_disabled")
            .unwrap();
        assert!(network.apply_egress(host, policy).is_err());
        assert!(connect().is_err());
        network
            .install_policy(host, "rename chain inet paperplanes egress_disabled egress")
            .unwrap();
        network.apply_egress(host, policy).unwrap();
        connect().unwrap();
        assert!(server.wait().unwrap().success());

        host.ip(&["netns", "del", guest]).unwrap();
        host.ip(&["netns", "del", peer]).unwrap();
    }
    #[test]
    fn refill_waits_for_the_live_upgrade_fence_to_be_removed() {
        let host = Arc::new(HostNetwork::new(tempfile::tempfile().unwrap(), 64));
        let fence_dir = tempfile::tempdir().unwrap();
        let fence = fence_dir.path().join(".paperplanes-upgrade");
        std::fs::write(&fence, "").unwrap();
        let worker_fence = fence.clone();
        let mut pool = NetworkPool::new(host, 2, 200_000);
        let (attempted, attempts) = std::sync::mpsc::channel();
        pool.start(
            1,
            2,
            move || crate::firecracker::upgrade_handoff::refill_allowed(&worker_fence),
            move || {
                let _ = attempted.send(());
                false
            },
        )
        .unwrap();
        assert!(matches!(
            attempts.recv_timeout(Duration::from_millis(350)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));
        std::fs::remove_file(fence).unwrap();
        attempts.recv_timeout(Duration::from_secs(3)).unwrap();
    }
}
