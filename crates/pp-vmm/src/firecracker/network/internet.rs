use std::{
    collections::BTreeSet,
    fs, io,
    sync::{Mutex, OnceLock},
};

// Use the same explicit SNAT range for TCP and UDP on each layer. Budget as
// if every flow uses the same public destination and transport protocol.
const NAT_PORT_START: u32 = 1024;
const NAT_PORT_END: u32 = 65535;
const NAT_PORTS: u32 = NAT_PORT_END - NAT_PORT_START + 1;
const MIN_CONNECTIONS: u32 = 512;
const MAX_CONNECTIONS: u32 = 4096;

#[derive(Debug, thiserror::Error)]
pub(super) enum InternetCapacity {
    #[error(
        "internet egress needs at least {MIN_CONNECTIONS} connections per sandbox; the host budget provides {share} for {max_sandboxes} sandboxes"
    )]
    Share { share: u32, max_sandboxes: u32 },
    #[error("all {limit} host internet sandbox slots are reserved")]
    Slots { limit: u32 },
}

impl InternetCapacity {
    fn into_io(self) -> io::Error {
        io::Error::other(self)
    }

    pub(super) fn admission_error(error: &io::Error) -> Option<crate::VmmError> {
        let capacity = error.get_ref()?.downcast_ref::<Self>()?;
        let (limit, current) = match capacity {
            Self::Share { .. } => (0, 0),
            Self::Slots { limit } => (*limit, *limit),
        };
        Some(crate::VmmError::HostCapacity {
            resource: "internet_sandboxes",
            limit,
            current,
        })
    }
}

#[cfg(test)]
thread_local! {
    pub(in crate::firecracker) static LOW_INTERNET_CAPACITY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(super) struct InternetBudget {
    max_sandboxes: u32,
    connections: OnceLock<u32>,
    active_devices: Mutex<BTreeSet<String>>,
}

impl InternetBudget {
    pub(super) fn new(max_sandboxes: u32) -> Self {
        Self {
            max_sandboxes,
            connections: OnceLock::new(),
            active_devices: Mutex::new(BTreeSet::new()),
        }
    }

    pub(super) fn connections(&self) -> io::Result<u32> {
        #[cfg(test)]
        if LOW_INTERNET_CAPACITY.with(std::cell::Cell::get) {
            return Ok(MIN_CONNECTIONS - 1);
        }
        if let Some(connections) = self.connections.get() {
            return Ok(*connections);
        }
        let capacity = fs::read_to_string("/proc/sys/net/netfilter/nf_conntrack_max")?
            .trim()
            .parse::<u32>()
            .map_err(io::Error::other)?;
        // Concurrent readers must use the same cap, even if a sysctl changes.
        Ok(*self
            .connections
            .get_or_init(|| connection_cap(capacity, self.max_sandboxes)))
    }

    pub(super) fn usable_connections(&self) -> io::Result<u32> {
        let share = self.connections()?;
        if share < MIN_CONNECTIONS {
            return Err(InternetCapacity::Share {
                share,
                max_sandboxes: self.max_sandboxes,
            }
            .into_io());
        }
        Ok(share)
    }

    pub(super) fn check_available(&self) -> io::Result<()> {
        self.usable_connections()?;
        let active = self
            .active_devices
            .lock()
            .map_err(|_| io::Error::other("internet sandbox quota lock poisoned"))?;
        self.check_slots(active.len())
    }

    fn check_slots(&self, count: usize) -> io::Result<()> {
        if count >= self.max_sandboxes as usize {
            return Err(InternetCapacity::Slots {
                limit: self.max_sandboxes,
            }
            .into_io());
        }
        Ok(())
    }

    pub(super) fn reserve(&self, device: &str) -> io::Result<()> {
        self.usable_connections()?;
        let mut active = self
            .active_devices
            .lock()
            .map_err(|_| io::Error::other("internet sandbox quota lock poisoned"))?;
        if !active.contains(device) {
            self.check_slots(active.len())?;
            active.insert(device.to_owned());
        }
        Ok(())
    }

    pub(super) fn release(&self, device: &str) -> io::Result<()> {
        self.active_devices
            .lock()
            .map_err(|_| io::Error::other("internet sandbox quota lock poisoned"))?
            .remove(device);
        Ok(())
    }
}

fn connection_cap(conntrack: u32, max_sandboxes: u32) -> u32 {
    let capacity = conntrack.min(NAT_PORTS);
    // Round the reserve up. Never round an unsafe share up to the floor.
    let guest_capacity = capacity - capacity.div_ceil(5);
    (guest_capacity / max_sandboxes).min(MAX_CONNECTIONS)
}

pub(super) fn tracking_policy(
    table: &str,
    device: &str,
    source: impl std::fmt::Display,
    forward: &str,
) -> String {
    // DNS-only timeout avoids changing streaming UDP or host-process DNS.
    // Install explicit SNAT ahead of the ordinary shared masquerade rule.
    format!(
        r#"table inet {table} {{
    ct timeout dns {{
        protocol udp
        l3proto ip
        policy = {{ unreplied : 5s, replied : 5s }}
    }}
{forward}    chain dns {{
        type filter hook forward priority -30; policy accept;
        iifname "{device}" ip saddr {source} udp dport 53 ct state new ct timeout set "dns"
    }}
    chain nat {{
        type nat hook postrouting priority 99; policy accept;
        iifname "{device}" ip saddr {source} meta l4proto {{ tcp, udp }} masquerade to :{NAT_PORT_START}-{NAT_PORT_END}
    }}
}}
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budgets_for_the_smaller_of_nat_and_conntrack_with_headroom() {
        assert_eq!(connection_cap(262_144, 8), 4096);
        assert_eq!(connection_cap(262_144, 16), 3225);
        assert_eq!(connection_cap(262_144, 64), 806);
        assert_eq!(connection_cap(262_144, 96), 537);
        assert_eq!(connection_cap(32_768, 16), 1638);
        assert!(connection_cap(32_768, 96) < MIN_CONNECTIONS);
        assert!(connection_cap(262_144, 128) < MIN_CONNECTIONS);
        assert!(connection_cap(262_144, 96) * 96 <= NAT_PORTS - NAT_PORTS.div_ceil(5));
    }

    #[test]
    fn reserves_once_per_network_and_never_oversubscribes() {
        let budget = InternetBudget::new(2);
        budget.connections.set(512).unwrap();
        budget.reserve("first").unwrap();
        budget.reserve("first").unwrap();
        budget.reserve("second").unwrap();
        assert!(budget.reserve("third").is_err());
        budget.release("first").unwrap();
        budget.reserve("third").unwrap();

        let too_small = InternetBudget::new(1);
        too_small.connections.set(511).unwrap();
        assert!(too_small.reserve("first").is_err());
    }
}
