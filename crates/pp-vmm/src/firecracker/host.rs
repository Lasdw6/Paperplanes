use crate::VmmError;
use pp_profile::Resources;
use serde::{Deserialize, Serialize};
use std::{
    ffi::CString,
    fs, io,
    mem::MaybeUninit,
    num::NonZeroU32,
    os::{fd::AsRawFd, unix::ffi::OsStrExt},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;

pub const MIB: u64 = 1024 * 1024;
pub const CGROUP_PARENT: &str = "paperplanes-vms";
const CGROUP_MOUNT: &str = "/sys/fs/cgroup";

pub struct DiskBudget {
    pub bandwidth_mib_per_sec: NonZeroU32,
    pub ops_per_sec: Option<NonZeroU32>,
    pub active_sandboxes: NonZeroU32,
}

impl DiskBudget {
    pub(super) fn rate_limit(
        &self,
        resources: &Resources,
        max_per_node: Option<NonZeroU32>,
        drives: u64,
    ) -> DiskRateLimit {
        let density =
            max_per_node.map_or(self.active_sandboxes, |max| max.min(self.active_sandboxes));
        let density = u64::from(density.get());
        let overrides = resources.disk_io.unwrap_or_default();
        let bytes = overrides.bandwidth_mib_per_sec.map_or_else(
            || u64::from(self.bandwidth_mib_per_sec.get()) * MIB / density,
            |mib| u64::from(mib.get()) * MIB,
        );
        // A profile with an explicit burst keeps the previous fallback rate.
        let node_ops = self
            .ops_per_sec
            .map(NonZeroU32::get)
            .or_else(|| overrides.burst_ops.map(|_| 6_000));
        let ops = overrides
            .ops_per_sec
            .map(|ops| u64::from(ops.get()))
            .or_else(|| node_ops.map(|ops| u64::from(ops) / density));
        let burst_bytes = overrides
            .burst_mib
            .map_or(bytes.min(64 * MIB), |mib| u64::from(mib) * MIB);
        let bytes_per_sec = (bytes / drives).max(1);
        // Keep the previous 4 MiB capacity even for very low rates, so normal
        // virtio requests fit in a bucket. Extend the interval to match.
        let refill_time = (4 * MIB * 1_000).div_ceil(bytes_per_sec).max(100);
        DiskRateLimit {
            bandwidth: TokenBucket {
                size: bytes_per_sec * refill_time / 1_000,
                one_time_burst: burst_bytes / drives,
                refill_time,
            },
            ops: ops.map(|ops| TokenBucket {
                size: (ops / drives).max(1),
                one_time_burst: overrides.burst_ops.map_or(ops, u64::from) / drives,
                refill_time: 1_000,
            }),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(super) struct DiskRateLimit {
    bandwidth: TokenBucket,
    #[serde(skip_serializing_if = "Option::is_none")]
    ops: Option<TokenBucket>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
struct TokenBucket {
    size: u64,
    one_time_burst: u64,
    refill_time: u64,
}

impl DiskRateLimit {
    pub const LEGACY: Self = Self {
        bandwidth: TokenBucket {
            size: 4 * MIB,
            one_time_burst: 0,
            refill_time: 100,
        },
        ops: None,
    };

    pub fn plausible_bytes(self, elapsed: Duration, drives: u64) -> u128 {
        let refill_us = u128::from(self.bandwidth.refill_time) * 1_000;
        // Allow the starting bucket, one in-flight request/refill, and the initial burst.
        let buckets = elapsed.as_micros().div_ceil(refill_us) + 2;
        let bytes =
            buckets * u128::from(self.bandwidth.size) + u128::from(self.bandwidth.one_time_burst);
        bytes * u128::from(drives)
    }
}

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

pub(super) struct ExecCounters {
    cpu_usage_us: Option<u64>,
    cpu_throttled_us: Option<u64>,
    cpu_throttled_periods: Option<u64>,
    memory_high_events: Option<u64>,
    io_stall_us: Option<u64>,
}

impl ExecCounters {
    pub fn sample(id: Uuid) -> Self {
        let group = cgroup_root().join(id.to_string());
        let cpu = fs::read_to_string(group.join("cpu.stat")).unwrap_or_default();
        let memory = fs::read_to_string(group.join("memory.events")).unwrap_or_default();
        let io = fs::read_to_string(group.join("io.pressure")).unwrap_or_default();
        let io_stall_us = io
            .lines()
            .find_map(|line| line.strip_prefix("some "))
            .and_then(|line| {
                line.split_whitespace()
                    .find_map(|field| field.strip_prefix("total="))
            })
            .and_then(|value| value.parse().ok());
        Self {
            cpu_usage_us: cgroup_counter(&cpu, "usage_usec"),
            cpu_throttled_us: cgroup_counter(&cpu, "throttled_usec"),
            cpu_throttled_periods: cgroup_counter(&cpu, "nr_throttled"),
            memory_high_events: cgroup_counter(&memory, "high"),
            io_stall_us,
        }
    }

    pub fn log_delta(self, end: Self, id: Uuid) {
        let delta = |before: Option<u64>, after: Option<u64>| after?.checked_sub(before?);
        tracing::debug!(
            target: "pp_exec_stats", sandbox = %id,
            cpu_usage_us = ?delta(self.cpu_usage_us, end.cpu_usage_us),
            cpu_throttled_us = ?delta(self.cpu_throttled_us, end.cpu_throttled_us),
            cpu_throttled_periods = ?delta(self.cpu_throttled_periods, end.cpu_throttled_periods),
            memory_high_events = ?delta(self.memory_high_events, end.memory_high_events),
            io_stall_us = ?delta(self.io_stall_us, end.io_stall_us),
            "sandbox exec cgroup counters"
        );
    }
}

fn cgroup_counter(contents: &str, key: &str) -> Option<u64> {
    contents.lines().find_map(|line| {
        let (name, value) = line.split_once(' ')?;
        if key == name {
            value.trim().parse().ok()
        } else {
            None
        }
    })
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
    fn disk_buckets_use_the_node_budget_profile_density_and_drive_count() {
        let mut profile = pp_profile::built_in_profiles().unwrap().remove(0);
        let mut budget = DiskBudget {
            bandwidth_mib_per_sec: NonZeroU32::new(500).unwrap(),
            ops_per_sec: None,
            active_sandboxes: NonZeroU32::new(4).unwrap(),
        };
        let limiter =
            budget.rate_limit(&profile.resources, Some(profile.admission.max_per_node), 1);
        assert_eq!(limiter.bandwidth.size, 125 * MIB / 10);
        assert_eq!(limiter.bandwidth.refill_time, 100);
        assert_eq!(limiter.bandwidth.one_time_burst, 64 * MIB);
        assert_eq!(limiter.ops, None);
        assert_eq!(
            limiter.plausible_bytes(Duration::ZERO, 1),
            89 * u128::from(MIB)
        );

        budget.ops_per_sec = NonZeroU32::new(6_000);
        let limiter =
            budget.rate_limit(&profile.resources, Some(profile.admission.max_per_node), 1);
        assert_eq!(limiter.ops.unwrap().size, 1_500);

        let limiter = budget.rate_limit(&profile.resources, Some(NonZeroU32::MIN), 2);
        assert_eq!(limiter.bandwidth.size, 25 * MIB);
        assert_eq!(limiter.bandwidth.one_time_burst, 32 * MIB);
        assert_eq!(limiter.ops.unwrap().size, 3_000);

        budget.ops_per_sec = None;
        profile.resources.disk_io = Some(pp_profile::DiskIo {
            burst_ops: Some(10),
            ..pp_profile::DiskIo::default()
        });
        let limiter = budget.rate_limit(&profile.resources, None, 1);
        let ops = limiter.ops.unwrap();
        assert_eq!(ops.size, 1_500);
        assert_eq!(ops.one_time_burst, 10);

        profile.resources.disk_io = Some(pp_profile::DiskIo {
            bandwidth_mib_per_sec: Some(NonZeroU32::MIN),
            ops_per_sec: NonZeroU32::new(700),
            burst_mib: Some(0),
            burst_ops: Some(10),
        });
        let limiter = budget.rate_limit(&profile.resources, None, 2);
        assert_eq!(
            serde_json::to_value(limiter).unwrap(),
            serde_json::json!({
                "bandwidth": {"size": 4 * MIB, "one_time_burst": 0, "refill_time": 8_000},
                "ops": {"size": 350, "one_time_burst": 5, "refill_time": 1_000}
            })
        );
    }

    #[test]
    fn cpu_and_memory_counters_allow_missing_fields() {
        let stats = "usage_usec 567\nuser_usec 200\nnr_throttled 7\nthrottled_usec 70\n";
        assert_eq!(cgroup_counter(stats, "usage_usec"), Some(567));
        assert_eq!(cgroup_counter(stats, "nr_throttled"), Some(7));
        assert_eq!(cgroup_counter(stats, "high"), None);
        assert_eq!(cgroup_counter("low 0\nhigh 4\nmax 0\n", "high"), Some(4));
    }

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
