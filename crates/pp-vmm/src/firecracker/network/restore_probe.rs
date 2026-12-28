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

impl Network {
    pub(in crate::firecracker) fn verify_restored_egress(
        &self,
        host: &HostNetwork,
        egress: &Egress,
    ) -> io::Result<()> {
        if egress.mode != EgressMode::Internet {
            return Ok(());
        }
        if link_is_up(&self.host_dev)? {
            return Err(io::Error::other(
                "sandbox uplink is not fenced for the restore probe",
            ));
        }
        // Start with the gateway address when resolving the guest. The ARP
        // request also replaces any gateway MAC saved by an older runtime.
        let addr = format!("{PROBE_IP}/32");
        self.ns(host, &["ip", "addr", "add", &addr, "dev", "lo"])?;
        let result = self.probe_restored_egress(host);
        let cleanup = self.ns(host, &["ip", "addr", "del", &addr, "dev", "lo"]);
        result.and(cleanup)
    }

    fn probe_restored_egress(&self, host: &HostNetwork) -> io::Result<()> {
        self.ns(
            host,
            &["ip", "neigh", "flush", "to", GUEST_IP, "dev", self.tap()],
        )?;
        let namespace = File::open(self.path())?;
        let tap = self.tap().to_owned();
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
        let tap = self.tap();
        self.install_policy(host, &format!(
            "table inet {TABLE} {{
                counter observed {{}}
                chain observe {{
                    type filter hook prerouting priority -310; policy accept;
                    iifname \"{tap}\" ip saddr {GUEST_IP} ip daddr {PROBE_IP} icmp type echo-reply icmp id {id} icmp sequence {sequence} @th,64,64 0x{content:016x} counter name observed
                }}
            }}"
        ))?;
        let result = (|| {
            let mut request = [0; 16];
            request[0] = 8; // ICMP echo request. Linux fills the identifier and checksum.
            request[6..8].copy_from_slice(&sequence.to_be_bytes());
            request[8..].copy_from_slice(&content.to_be_bytes());
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                socket.send(&request)?;
                let wait = deadline.saturating_duration_since(Instant::now());
                thread::sleep(wait.min(Duration::from_millis(150)));
                let reply = output(host.command("ip").args([
                    "netns",
                    "exec",
                    &self.namespace,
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
                    return Ok(());
                }
                if Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "restored guest did not reply over the fenced TAP",
                    ));
                }
            }
        })();
        let cleanup = self.install_policy(host, &format!("destroy table inet {TABLE}"));
        result.and(cleanup)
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
