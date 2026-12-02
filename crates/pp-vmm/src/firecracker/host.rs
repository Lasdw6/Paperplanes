use crate::VmmError;
use pp_profile::Resources;
use std::{
    ffi::CString,
    fs, io,
    mem::MaybeUninit,
    os::{fd::AsRawFd, unix::ffi::OsStrExt},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;

pub const MIB: u64 = 1024 * 1024;
pub const CGROUP_PARENT: &str = "paperplanes-vms";
pub const DISK_BYTES_PER_REFILL: u64 = 4 * MIB;
pub const DISK_REFILL_MS: u64 = 100;
// Even if consumed entirely by writes, this fits inside the writeback budget.
pub const DISK_BOOT_BURST_BYTES: u64 = 32 * MIB;
const CGROUP_MOUNT: &str = "/sys/fs/cgroup";

pub fn memory_mib(resources: &Resources) -> u64 {
    let guest = u64::from(resources.memory_mb.get());
    // Reserve separate room for dirty host pages from Firecracker's disk writes.
    guest + 128 + guest.div_ceil(16) + 512
}

pub fn cgroup_limits(resources: &Resources) -> [String; 4] {
    let memory = memory_mib(resources) * MIB;
    let period = 100_000_u64;
    let quota = u64::from(resources.vcpu.get()) * period;
    [
        format!("memory.max={memory}"),
        format!("memory.high={}", memory - 128 * MIB),
        "memory.swap.max=0".into(),
        format!("cpu.max={quota} {period}"),
    ]
}

pub fn cgroup_root() -> PathBuf {
    Path::new(CGROUP_MOUNT).join(CGROUP_PARENT)
}

pub fn prepare_cgroups() -> io::Result<()> {
    let controllers = fs::read_to_string(Path::new(CGROUP_MOUNT).join("cgroup.controllers"))?;
    if !["cpu", "memory"]
        .into_iter()
        .all(|name| controllers.split_whitespace().any(|value| value == name))
    {
        return Err(io::Error::other(
            "the node requires cgroup v2 with CPU and memory controllers",
        ));
    }
    fs::create_dir_all(cgroup_root())
}

pub fn remove_cgroup(id: Uuid) -> io::Result<()> {
    let dir = cgroup_root().join(id.to_string());
    match fs::write(dir.join("cgroup.kill"), b"1") {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound && !dir.exists() => return Ok(()),
        Err(error) => return Err(error),
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match fs::remove_dir(&dir) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error)
                if error.raw_os_error() == Some(libc::EBUSY) && Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(20));
            }
            Err(error) => return Err(error),
        }
    }
}

pub fn available_memory_mib(reserve: u64, reserved: u64) -> io::Result<u64> {
    let contents = fs::read_to_string("/proc/meminfo")?;
    let value = |name: &str| -> io::Result<u64> {
        contents
            .lines()
            .find_map(|line| {
                let (key, value) = line.split_once(':')?;
                (key == name)
                    .then(|| value.split_whitespace().next()?.parse::<u64>().ok())
                    .flatten()
            })
            .map(|kib| kib / 1024)
            .ok_or_else(|| io::Error::other(format!("missing {name} in /proc/meminfo")))
    };
    let available = value("MemTotal")?
        .saturating_sub(reserved)
        .min(value("MemAvailable")?);
    Ok(available.saturating_sub(reserve))
}

pub fn available_disk_mib(path: &Path, reserve: u64, staging: u64) -> io::Result<u64> {
    let path = CString::new(path.as_os_str().as_bytes())?;
    let mut info = MaybeUninit::<libc::statvfs>::uninit();
    // statvfs initializes the structure on success.
    if unsafe { libc::statvfs(path.as_ptr(), info.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let info = unsafe { info.assume_init() };
    let bytes = info.f_bavail.saturating_mul(info.f_frsize);
    Ok((bytes / MIB)
        .saturating_sub(reserve)
        .saturating_sub(staging))
}

pub fn check_capacity(
    resource: &'static str,
    available: u64,
    reserved: u64,
    requested: u64,
) -> Result<(), VmmError> {
    if requested > available {
        return Err(VmmError::HostCapacity {
            resource,
            limit: available
                .saturating_add(reserved)
                .try_into()
                .unwrap_or(u32::MAX),
            current: reserved.try_into().unwrap_or(u32::MAX),
        });
    }
    Ok(())
}

pub fn allocate_disk(file: &fs::File, bytes: u64) -> io::Result<()> {
    let len = i64::try_from(bytes).map_err(io::Error::other)?;
    let result = unsafe { libc::posix_fallocate(file.as_raw_fd(), 0, len) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(result))
    }
}

/// Share the source's extents when the mounted filesystem supports reflink.
pub fn reflink(source: &fs::File, destination: &fs::File) -> io::Result<bool> {
    let result = unsafe { libc::ioctl(destination.as_raw_fd(), libc::FICLONE, source.as_raw_fd()) };
    if result == 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::EOPNOTSUPP | libc::ENOTTY | libc::EXDEV | libc::EINVAL) => Ok(false),
        _ => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jailer_has_hard_limits_and_admission_includes_overhead() {
        let profile = pp_profile::built_in_profiles().unwrap().remove(0);
        let resources = profile.resources;
        let memory = memory_mib(&resources);
        assert!(memory > u64::from(resources.memory_mb.get()));
        assert_eq!(
            cgroup_limits(&resources),
            [
                format!("memory.max={}", memory * MIB),
                format!("memory.high={}", (memory - 128) * MIB),
                "memory.swap.max=0".into(),
                format!(
                    "cpu.max={} 100000",
                    u64::from(resources.vcpu.get()) * 100_000
                )
            ]
        );
        assert!(check_capacity("memory", memory, 20, memory).is_ok());
        assert!(matches!(
            check_capacity("memory", memory - 1, 20, memory),
            Err(VmmError::HostCapacity {
                resource: "memory",
                current: 20,
                ..
            })
        ));
    }

    #[test]
    fn disk_is_physically_reserved_and_headroom_is_enforced() {
        use std::os::unix::fs::MetadataExt;

        let directory = tempfile::tempdir().unwrap();
        let image = fs::File::create(directory.path().join("disk")).unwrap();
        allocate_disk(&image, 4 * MIB).unwrap();
        let meta = image.metadata().unwrap();
        assert_eq!(meta.len(), 4 * MIB);
        assert!(meta.blocks() * 512 >= 4 * MIB);
        let available = available_disk_mib(directory.path(), 0, 0).unwrap();
        assert_eq!(
            available_disk_mib(directory.path(), available + 4, 0).unwrap(),
            0
        );
        assert!(matches!(
            check_capacity("disk", 0, 0, 1),
            Err(VmmError::HostCapacity {
                resource: "disk",
                ..
            })
        ));
    }
}
