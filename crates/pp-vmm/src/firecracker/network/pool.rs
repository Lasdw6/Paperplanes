use super::Network;
use pp_profile::{Egress, EgressMode};
use std::{
    collections::VecDeque,
    io,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use uuid::Uuid;

const REFILL_INTERVAL: Duration = Duration::from_millis(250);

pub(in crate::firecracker) struct NetworkPool {
    state: Arc<PoolState>,
    worker: Option<JoinHandle<()>>,
}

struct PoolState {
    slots: Mutex<Slots>,
    uid_base: u32,
    stopping: AtomicBool,
}

struct Slots {
    free: Vec<u16>,
    ready: Vec<(u16, Network)>,
    cleaning: VecDeque<(u16, Network)>,
    building: usize,
    last_claim: Option<Instant>,
}

impl NetworkPool {
    pub(in crate::firecracker) fn new(max_slots: u16, uid_base: u32) -> Self {
        Self {
            state: Arc::new(PoolState {
                slots: Mutex::new(Slots {
                    free: (0..max_slots).rev().collect(),
                    ready: Vec::new(),
                    cleaning: VecDeque::new(),
                    building: 0,
                    last_claim: None,
                }),
                uid_base,
                stopping: AtomicBool::new(false),
            }),
            worker: None,
        }
    }

    pub(in crate::firecracker) fn start(
        &mut self,
        target: usize,
        concurrency: usize,
    ) -> io::Result<()> {
        if target == 0 {
            return Ok(());
        }
        // Let iproute2 set up the namespace mount before creating stacks in parallel.
        if self.state.refill_one(target, false) {
            thread::scope(|scope| {
                for _ in 0..concurrency.min(target - 1) {
                    scope.spawn(|| while self.state.refill_one(target, false) {});
                }
            });
        }
        tracing::info!(
            target,
            ready = self.state.slots().ready.len(),
            "network pool prepared"
        );
        let state = Arc::clone(&self.state);
        self.worker = Some(
            thread::Builder::new()
                .name("paperplanes-network-pool".into())
                .spawn(move || {
                    while !state.stopping.load(Ordering::Acquire) {
                        if !state.retry_cleanup() || !state.refill_one(target, true) {
                            thread::park_timeout(REFILL_INTERVAL);
                        }
                    }
                })?,
        );
        Ok(())
    }

    pub(in crate::firecracker) fn claim(&self, id: Uuid) -> Option<(u16, Network, bool)> {
        let mut slots = self.state.slots();
        slots.last_claim = Some(Instant::now());
        if let Some((slot, network)) = slots.ready.pop() {
            return Some((slot, network, true));
        }
        let slot = slots.free.pop()?;
        Some((slot, Network::new(id, slot), false))
    }

    // Only a stack that has never been assigned to a VM can return to ready.
    pub(in crate::firecracker) fn abandon(&self, slot: u16, network: Network, prepared: bool) {
        let mut slots = self.state.slots();
        if prepared {
            slots.ready.push((slot, network));
        } else {
            slots.free.push(slot);
        }
    }

    pub(in crate::firecracker) fn release(&self, slot: u16) {
        self.state.slots().free.push(slot);
    }
}

impl Drop for NetworkPool {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            self.state.stopping.store(true, Ordering::Release);
            worker.thread().unpark();
            if worker.join().is_err() {
                tracing::error!("network refill worker panicked");
            }
        }
        let mut slots = self.state.slots();
        let ready = std::mem::take(&mut slots.ready);
        let cleaning = std::mem::take(&mut slots.cleaning);
        drop(slots);
        for (slot, network) in ready.into_iter().chain(cleaning) {
            if let Err(error) = network.remove() {
                tracing::warn!(slot, %error, "network stack will be cleaned up on restart");
            }
        }
    }
}

impl PoolState {
    fn slots(&self) -> MutexGuard<'_, Slots> {
        self.slots.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn reserve_build(&self, target: usize, background: bool) -> Option<u16> {
        let mut slots = self.slots();
        if slots.ready.len() + slots.building >= target || !slots.cleaning.is_empty() {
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

    fn refill_one(&self, target: usize, background: bool) -> bool {
        let Some(slot) = self.reserve_build(target, background) else {
            return false;
        };
        let network = Network::new(Uuid::new_v4(), slot);
        let egress = Egress {
            mode: EgressMode::DenyByDefault,
            allowlist: Vec::new(),
        };
        if let Err(error) = network.create(self.uid_base + u32::from(slot), &egress) {
            tracing::warn!(slot, %error, "could not prepare network stack");
            let cleanup = network.remove();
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
        if network.remove().is_ok() {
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
    use crate::firecracker::network::output;
    use pp_profile::EgressRule;
    use std::{collections::HashSet, path::Path, process::Command};

    #[test]
    fn ready_building_and_claimed_stacks_share_one_slot_budget() {
        let pool = NetworkPool::new(3, 200_000);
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
        pool.abandon(slot, claimed, prepared);
        let (slot, _, prepared) = pool.claim(Uuid::new_v4()).unwrap();
        assert!(prepared && slot == ready);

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
        let pool = NetworkPool::new(2, 200_000);
        assert!(pool.state.reserve_build(2, true).is_some());
        assert!(pool.state.reserve_build(2, true).is_none());
        assert!(pool.claim(Uuid::new_v4()).is_some());
    }

    #[test]
    #[ignore = "requires root in a dedicated Linux mount and network namespace"]
    fn isolates_egress_between_claims_and_cleans_up_networks() {
        assert_eq!(std::env::var("PP_NETWORK_POOL_TEST").as_deref(), Ok("1"));
        let mut pool = NetworkPool::new(2, 200_000);
        pool.start(1, 1).unwrap();
        let (slot, first, prepared) = pool.claim(Uuid::new_v4()).unwrap();
        assert!(prepared && first.matches_slot(slot));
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
        let seed_conntrack = |network: &Network| {
            output(Command::new("conntrack").args([
                "-I",
                "-p",
                "udp",
                "--orig-src",
                &network.namespace_ip.to_string(),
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
        };
        let conntrack = |network: &Network| {
            output(Command::new("conntrack").args([
                "-L",
                "-f",
                "ipv4",
                "--orig-src",
                &network.namespace_ip.to_string(),
            ]))
            .unwrap()
        };
        let assert_removed = |network: &Network| {
            assert!(!network.path().exists());
            assert!(!Path::new("/sys/class/net").join(&network.host_dev).exists());
            let host_tables = output(Command::new("nft").args(["list", "tables"])).unwrap();
            assert!(
                !String::from_utf8(host_tables)
                    .unwrap()
                    .contains(&network.table)
            );
            assert!(conntrack(network).is_empty());
        };

        assert!(!rules(&first).contains("accept"));
        first.apply_egress(&egress("192.0.2.10")).unwrap();
        assert!(rules(&first).contains("192.0.2.10"));
        first
            .ns(&["ip", "link", "add", "tenant-dummy", "type", "dummy"])
            .unwrap();
        seed_conntrack(&first);
        assert!(!conntrack(&first).is_empty());
        first.remove().unwrap();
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
            next.ns(&["ip", "link", "show", "dev", "tenant-dummy"])
                .is_err()
        );
        assert!(!rules(&next).contains("accept"));
        next.apply_egress(&egress("192.0.2.20")).unwrap();
        assert!(rules(&next).contains("192.0.2.20"));
        assert!(!rules(&next).contains("192.0.2.10"));
        seed_conntrack(&next);

        // The claimed stack is outside the idle pool. The startup sweep also
        // removes stacks without a surviving machine record after a crash.
        drop(pool);
        assert!(next.path().exists());
        Network::remove_orphans().unwrap();
        assert_removed(&next);

        let mut pool = NetworkPool::new(128, 200_000);
        pool.start(100, 32).unwrap();
        let slots = pool.state.slots();
        assert_eq!(slots.ready.len(), 100);
        let addresses: HashSet<_> = slots
            .ready
            .iter()
            .map(|(_, net)| net.namespace_ip)
            .collect();
        assert_eq!(addresses.len(), 100);
        let idle = slots.ready[0].1.clone();
        drop(slots);
        drop(pool);
        assert_removed(&idle);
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
    }
}
