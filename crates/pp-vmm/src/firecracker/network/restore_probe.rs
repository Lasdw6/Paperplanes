use super::{Egress, EgressMode, GUEST_IP, HostNetwork, Network, link_is_up, output};
use socket2::{Domain, Protocol, Socket, Type};
use std::{
    fs::File,
    io,
    net::{Ipv4Addr, SocketAddrV4},
    os::fd::AsRawFd,
    thread,
    time::{Duration, Instant},
};

const PROBE_IP: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);
const TABLE: &str = "paperplanes_restore_probe";

pub(in crate::firecracker) struct RestoreProbe<'a> {
    resources: ProbeResources<'a>,
    socket: Socket,
    sequence: u16,
    content: u64,
}

struct ProbeResources<'a> {
    network: &'a Network,
    host: &'a HostNetwork,
    address: String,
    counter_installed: bool,
}

impl Drop for ProbeResources<'_> {
    fn drop(&mut self) {
        if self.counter_installed
            && let Err(error) = self
                .network
                .install_policy(self.host, &format!("destroy table inet {TABLE}"))
        {
            tracing::warn!(%error, "could not remove wake probe counter");
        }
        if let Err(error) = self.network.ns(
            self.host,
            &["ip", "addr", "del", &self.address, "dev", "lo"],
        ) {
            tracing::warn!(%error, "could not remove wake probe address");
        }
    }
}

impl Network {
    pub(in crate::firecracker) fn clear_interrupted_restore_probe(
        &self,
        host: &HostNetwork,
    ) -> io::Result<()> {
        self.install_policy(host, &format!("destroy table inet {TABLE}"))?;
        let address = format!("{PROBE_IP}/32");
        self.ns(host, &["ip", "addr", "flush", "dev", "lo", "to", &address])
    }

    pub(in crate::firecracker) fn prepare_restore_probe<'a>(
        &'a self,
        host: &'a HostNetwork,
        egress: &Egress,
    ) -> io::Result<Option<RestoreProbe<'a>>> {
        if egress.mode != EgressMode::Internet && egress.allowlist.is_empty() {
            return Ok(None);
        }
        if link_is_up(&self.host_dev)? {
            return Err(io::Error::other(
                "sandbox uplink is not fenced for the restore probe",
            ));
        }
        let address = format!("{PROBE_IP}/32");
        self.ns(host, &["ip", "addr", "replace", &address, "dev", "lo"])?;
        let mut probe = ProbeResources {
            network: self,
            host,
            address,
            counter_installed: false,
        };
        let namespace = File::open(probe.network.path())?;
        let tap = probe.network.tap().to_owned();
        // Keep the node worker in the host namespace. The socket stays in
        // the network namespace where it was created.
        let socket = thread::Builder::new()
            .name("restore-network-probe".into())
            .spawn(move || probe_socket(namespace, &tap))?
            .join()
            .map_err(|_| io::Error::other("restore network probe panicked"))??;

        let id = socket
            .local_addr()?
            .as_socket_ipv4()
            .ok_or(io::ErrorKind::InvalidData)?
            .port();
        let tag = uuid::Uuid::new_v4();
        let bytes = tag.as_bytes();
        let sequence = u16::from_be_bytes([bytes[0], bytes[1]]);
        let content = u64::from_be_bytes(bytes[2..10].try_into().expect("eight nonce bytes"));
        // Observe the reply before the regular firewall discards it. This
        // counter neither accepts traffic nor changes the egress policy.
        let tap = probe.network.tap();
        probe.network.install_policy(probe.host, &format!(
            "destroy table inet {TABLE}
            table inet {TABLE} {{
                counter observed {{}}
                chain observe {{
                    type filter hook prerouting priority -310; policy accept;
                    iifname \"{tap}\" ip saddr {GUEST_IP} ip daddr {PROBE_IP} icmp type echo-reply icmp id {id} icmp sequence {sequence} @th,64,64 0x{content:016x} counter name observed
                }}
            }}"
        ))?;
        probe.counter_installed = true;
        Ok(Some(RestoreProbe {
            resources: probe,
            socket,
            sequence,
            content,
        }))
    }
}

impl RestoreProbe<'_> {
    pub(in crate::firecracker) fn observe(&self) -> io::Result<bool> {
        // The first packet resolves the guest on the fresh TAP. Its ARP
        // request advertises the replacement gateway MAC to legacy guests.
        let mut request = [0; 16];
        request[0] = 8; // Linux fills in the ICMP identifier and checksum.
        request[6..8].copy_from_slice(&self.sequence.to_be_bytes());
        request[8..].copy_from_slice(&self.content.to_be_bytes());

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut send_at = Instant::now();
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Ok(false);
            }
            if now >= send_at {
                self.socket.send(&request)?;
                send_at = now + Duration::from_millis(150);
            }
            let reply = output(self.resources.host.command("ip").args([
                "netns",
                "exec",
                &self.resources.network.namespace,
                "nft",
                "-j",
                "list",
                "counter",
                "inet",
                TABLE,
                "observed",
            ]))?;
            let reply: serde_json::Value = serde_json::from_slice(&reply)?;
            if reply["nftables"].as_array().is_some_and(|items| {
                items.iter().any(|item| {
                    item["counter"]["packets"]
                        .as_u64()
                        .is_some_and(|value| value > 0)
                })
            }) {
                return Ok(true);
            }
            thread::sleep(
                deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(15)),
            );
        }
    }
}

fn probe_socket(namespace: File, tap: &str) -> io::Result<Socket> {
    if unsafe { libc::setns(namespace.as_raw_fd(), libc::CLONE_NEWNET) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // The node's group may use Linux ping sockets without raw packet access.
    let gid = unsafe { libc::getegid() };
    let range = "/proc/sys/net/ipv4/ping_group_range";
    let previous_range = std::fs::read_to_string(range)?;
    std::fs::write(range, format!("{gid} {gid}"))?;
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::ICMPV4));
    let restored = std::fs::write(range, previous_range);
    let socket = socket?;
    restored?;
    std::fs::write(format!("/proc/sys/net/ipv4/conf/{tap}/arp_announce"), "2")?;
    socket.bind(&SocketAddrV4::new(PROBE_IP, 0).into())?;
    let guest = GUEST_IP.parse().expect("guest IPv4");
    socket.connect(&SocketAddrV4::new(guest, 0).into())?;
    Ok(socket)
}
