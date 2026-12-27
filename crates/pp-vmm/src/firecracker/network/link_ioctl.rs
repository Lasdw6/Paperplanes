//! Kernel fallback independent of ip's link dump and JSON.
use super::{
    device_slot, fence_startup_devices, fenced_link_alias, managed_names, namespace_ip,
    runtime_device, runtime_link_alias,
};
use std::{
    collections::BTreeSet,
    ffi::CStr,
    fs, io,
    net::Ipv4Addr,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    path::Path,
    sync::mpsc,
    thread,
    time::Duration,
};

const SIOCETHTOOL: libc::c_ulong = 0x8946;
const ETHTOOL_GDRVINFO: u32 = 0x0000_0003;

pub(super) fn fence_links_without_dump() -> io::Result<()> {
    let sysfs = Path::new("/sys/class/net");
    // A service can have a private network namespace and an older sysfs
    // mount. Include the kernel's names for the current namespace as well.
    let mut devices = managed_names(sysfs, runtime_device).unwrap_or_default();
    match startup_interface_names() {
        Ok(names) => devices.extend(names),
        Err(error) if devices.is_empty() => return Err(error),
        Err(error) => {
            eprintln!("kernel interface enumeration failed; checking sysfs candidates: {error}")
        }
    }
    let sock = control_socket()?;
    devices.retain(|device| {
        let Ok(slot) = device_slot(device) else {
            return false;
        };
        if device.bytes().any(|b| b.is_ascii_uppercase()) || !is_veth(&sock, device) {
            return false;
        }
        let path = sysfs.join(device);
        let mut index = request(device);
        let alias_matches = control(&sock, libc::SIOCGIFINDEX, &mut index).is_ok()
            && fs::read_to_string(path.join("ifindex"))
                .ok()
                .and_then(|value| value.trim().parse::<i32>().ok())
                == Some(unsafe { index.ifr_ifru.ifru_ifindex })
            && fs::read_to_string(path.join("ifalias")).is_ok_and(|alias| {
                alias.trim() == runtime_link_alias(device)
                    || alias.trim() == fenced_link_alias(device)
            });
        let mut address = namespace_ip(slot).octets();
        address[3] -= 1;
        (alias_matches
            || (ipv4(&sock, device, libc::SIOCGIFADDR) == Some(Ipv4Addr::from(address))
                && ipv4(&sock, device, libc::SIOCGIFNETMASK)
                    == Some(Ipv4Addr::new(255, 255, 255, 252))))
            && link_is_up(device).unwrap_or(true)
    });
    fence_startup_devices(&devices)
}

pub(super) fn startup_interface_names() -> io::Result<BTreeSet<String>> {
    let (send, receive) = mpsc::sync_channel(1);
    let enumerate = thread::Builder::new()
        .name("startup-interface-inventory".into())
        .spawn(move || {
            let _ = send.send(interface_names());
        });
    enumerate.and_then(|_| {
        receive
            .recv_timeout(Duration::from_millis(500))
            .map_err(|error| {
                io::Error::other(format!(
                    "kernel interface enumeration did not finish: {error}"
                ))
            })?
    })
}

fn interface_names() -> io::Result<BTreeSet<String>> {
    let names = unsafe { libc::if_nameindex() };
    if names.is_null() {
        return Err(io::Error::last_os_error());
    }
    let mut entries = BTreeSet::new();
    unsafe {
        let mut entry = names;
        while (*entry).if_index != 0 && !(*entry).if_name.is_null() {
            if let Ok(name) = CStr::from_ptr((*entry).if_name).to_str()
                && runtime_device(name)
            {
                entries.insert(name.to_owned());
            }
            entry = entry.add(1);
        }
        libc::if_freenameindex(names);
    }
    Ok(entries)
}

pub(super) fn link_is_up(device: &str) -> io::Result<bool> {
    let sock = control_socket()?;
    let mut req = request(device);
    control(&sock, libc::SIOCGIFFLAGS, &mut req)?;
    Ok(unsafe { req.ifr_ifru.ifru_flags } & libc::IFF_UP as i16 != 0)
}

pub(super) fn lower_link(device: &str) -> io::Result<()> {
    let sock = control_socket()?;
    let mut req = request(device);
    match control(&sock, libc::SIOCGIFFLAGS, &mut req) {
        Err(error) if error.raw_os_error() == Some(libc::ENODEV) => return Ok(()),
        result => result?,
    }
    let flags = unsafe { req.ifr_ifru.ifru_flags };
    if flags & libc::IFF_UP as i16 != 0 {
        req.ifr_ifru.ifru_flags = flags & !(libc::IFF_UP as i16);
        control(&sock, libc::SIOCSIFFLAGS, &mut req)?;
        eprintln!(
            "disabled managed link {device} with the kernel fallback without an alias marker"
        );
    }
    Ok(())
}

fn ipv4(sock: &OwnedFd, device: &str, operation: libc::c_ulong) -> Option<Ipv4Addr> {
    let mut req = request(device);
    control(sock, operation, &mut req).ok()?;
    let address = unsafe { req.ifr_ifru.ifru_addr };
    (i32::from(address.sa_family) == libc::AF_INET).then(|| {
        Ipv4Addr::new(
            address.sa_data[2] as u8,
            address.sa_data[3] as u8,
            address.sa_data[4] as u8,
            address.sa_data[5] as u8,
        )
    })
}

fn is_veth(sock: &OwnedFd, device: &str) -> bool {
    // Linux UAPI ethtool_drvinfo. The kernel writes the driver name and
    // embeds no pointers in this response.
    #[repr(C)]
    struct DriverInfo {
        command: u32,
        driver: [u8; 32],
        versions_and_bus: [u8; 128],
        reserved: [u8; 12],
        counters: [u32; 5],
    }
    let mut info = DriverInfo {
        command: ETHTOOL_GDRVINFO,
        driver: [0; 32],
        versions_and_bus: [0; 128],
        reserved: [0; 12],
        counters: [0; 5],
    };
    let mut req = request(device);
    req.ifr_ifru.ifru_data = (&raw mut info).cast();
    control(sock, SIOCETHTOOL, &mut req).is_ok() && info.driver.starts_with(b"veth\0")
}

fn control_socket() -> io::Result<OwnedFd> {
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn request(device: &str) -> libc::ifreq {
    let mut req: libc::ifreq = unsafe { std::mem::zeroed() };
    for (slot, byte) in req.ifr_name.iter_mut().zip(device.bytes()) {
        *slot = byte as libc::c_char;
    }
    req
}

fn control(sock: &OwnedFd, operation: libc::c_ulong, req: &mut libc::ifreq) -> io::Result<()> {
    #[cfg(target_env = "musl")]
    let operation = operation as libc::c_int;
    if unsafe { libc::ioctl(sock.as_raw_fd(), operation, req) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
