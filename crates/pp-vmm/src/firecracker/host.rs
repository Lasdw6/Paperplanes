use super::MAX_SLOTS;
use crate::VmmError;
use pp_profile::Resources;
use serde::{Deserialize, Serialize};
use std::{
    ffi::CString,
    fs, io,
    mem::MaybeUninit,
    num::{NonZeroU16, NonZeroU32},
    os::{fd::AsRawFd, unix::ffi::OsStrExt},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;

pub const MIB: u64 = 1024 * 1024;
pub const CGROUP_PARENT: &str = "paperplanes-vms";
const CGROUP_MOUNT: &str = "/sys/fs/cgroup";
const CPU_PERIOD_US: u64 = 100_000;
const VMM_CPU_HEADROOM_US: u64 = CPU_PERIOD_US / 4;
const MEMORY_HARD_HEADROOM_MIB: u64 = 128;

pub struct DiskBudget {
    pub bandwidth_mib_per_sec: NonZeroU32,
    pub ops_per_sec: Option<NonZeroU32>,
    pub active_sandboxes: NonZeroU32,
    pub max_weight_vcpus: NonZeroU16,
}

impl DiskBudget {
    pub(super) fn rate_limit(
        &self,
        resources: &Resources,
        max_per_node: Option<NonZeroU32>,
        drives: u64,
    ) -> DiskRateLimit {
        let mut density = self.active_sandboxes.get().min(u32::from(MAX_SLOTS));
        if self.max_weight_vcpus == NonZeroU16::MIN
            && let Some(profile_limit) = max_per_node
        {
            density = density.min(profile_limit.get());
        }
        // Reserve the maximum weight for every expected active sandbox, even
        // when their profiles have different individual admission limits.
        let weight = u128::from(resources.vcpu.min(self.max_weight_vcpus).get());
        let shares = u128::from(density) * u128::from(self.max_weight_vcpus.get());
        let sandbox_share = |budget: u64| (u128::from(budget) * weight, shares);
        let overrides = resources.disk_io.unwrap_or_default();
        let bytes = overrides.bandwidth_mib_per_sec.map_or_else(
            || sandbox_share(u64::from(self.bandwidth_mib_per_sec.get()) * MIB),
            |mib| (u128::from(mib.get()) * u128::from(MIB), 1),
        );
        // A profile with an explicit burst keeps the previous fallback rate.
        let node_ops = self
            .ops_per_sec
            .map(NonZeroU32::get)
            .or_else(|| overrides.burst_ops.map(|_| 6_000));
        let ops = overrides
            .ops_per_sec
            .map(|ops| (u128::from(ops.get()), 1))
            .or_else(|| node_ops.map(|ops| sandbox_share(u64::from(ops))));
        let burst_bytes = overrides.burst_mib.map_or(
            (bytes.0 / bytes.1).min(u128::from(64 * MIB)) as u64,
            |mib| u64::from(mib) * MIB,
        );
        DiskRateLimit {
            bandwidth: TokenBucket::for_drive(bytes, drives, 4 * MIB, 100, burst_bytes),
            ops: ops.map(|ops| {
                let burst = overrides
                    .burst_ops
                    .map_or((ops.0 / ops.1) as u64, u64::from);
                TokenBucket::for_drive(ops, drives, 1, 1_000, burst)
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

pub(super) fn configure_drive(
    id: &str,
    file: &str,
    is_root_device: bool,
    is_read_only: bool,
    rate_limiter: DiskRateLimit,
    prefer_async: bool,
    mut put: impl FnMut(serde_json::Value) -> io::Result<()>,
) -> io::Result<&'static str> {
    let config = |engine| {
        serde_json::json!({
            "drive_id": id,
            "path_on_host": format!("/{file}"),
            "is_root_device": is_root_device,
            "is_read_only": is_read_only,
            "cache_type": "Writeback",
            "io_engine": engine,
            "rate_limiter": rate_limiter,
        })
    };
    if prefer_async && !is_read_only {
        match put(config("Async")) {
            Ok(()) => return Ok("Async"),
            // The pinned API reports kernel-version, policy, and ring setup errors
            // in this chain. Other API errors may need to fail the create.
            Err(error) if error.to_string().contains("Async error: IoUring:") => {
                tracing::debug!(target: "pp_exec_stats", drive = id, %error, "using Sync block I/O");
            }
            Err(error) => return Err(error),
        }
    }
    put(config("Sync"))?;
    Ok("Sync")
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
struct TokenBucket {
    size: u64,
    one_time_burst: u64,
    refill_time: u64,
}

impl TokenBucket {
    fn for_drive(
        (units, shares): (u128, u128),
        drives: u64,
        min_size: u64,
        min_refill_ms: u64,
        burst: u64,
    ) -> Self {
        // Preserve a fractional rate when one drive's share is below a token
        // per second. A zero-sized Firecracker bucket would disable limiting.
        let denominator = shares * u128::from(drives) * 1_000;
        let refill_time = (u128::from(min_size) * denominator)
            .div_ceil(units)
            .max(u128::from(min_refill_ms));
        Self {
            size: (units * refill_time / denominator) as u64,
            one_time_burst: burst / drives,
            refill_time: refill_time as u64,
        }
    }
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
    // Fixed monitor costs plus guest-size-dependent host page tables and metadata.
    let monitor = 128 + guest.div_ceil(16);
    // The cgroup also holds buffered drive pages. Allow larger guests to write
    // back while their full RAM is resident, and bound this allowance per VM.
    let drive_cache = guest.div_ceil(4).clamp(512, 4096);
    guest + monitor + drive_cache
}

pub fn cgroup_limits(resources: &Resources) -> [String; 4] {
    let memory = memory_mib(resources) * MIB;
    // cpu.max charges the device/API threads alongside every guest vCPU.
    let quota = u64::from(resources.vcpu.get()) * CPU_PERIOD_US + VMM_CPU_HEADROOM_US;
    [
        format!("memory.max={memory}"),
        format!("memory.high={}", memory - MEMORY_HARD_HEADROOM_MIB * MIB),
        "memory.swap.max=0".into(),
        format!("cpu.max={quota} {CPU_PERIOD_US}"),
    ]
}

pub fn cgroup_root() -> PathBuf {
    Path::new(CGROUP_MOUNT).join(CGROUP_PARENT)
}

pub(super) struct ExecCounters {
    cpu_usage_us: Option<u64>,
    vcpu_usage_us: Option<u64>,
    cpu_throttled_us: Option<u64>,
    cpu_throttled_periods: Option<u64>,
    memory_high_events: Option<u64>,
    memory_max_events: Option<u64>,
    memory_pgscan_direct: Option<u64>,
    memory_current_bytes: Option<u64>,
    memory_peak_bytes: Option<u64>,
    memory_anon_bytes: Option<u64>,
    memory_kernel_bytes: Option<u64>,
    memory_file_bytes: Option<u64>,
    memory_file_dirty_bytes: Option<u64>,
    memory_file_writeback_bytes: Option<u64>,
    io_stall_us: Option<u64>,
}

impl ExecCounters {
    pub fn sample(id: Uuid) -> Self {
        let group = cgroup_root().join(id.to_string());
        let cpu = fs::read_to_string(group.join("cpu.stat")).unwrap_or_default();
        let memory = fs::read_to_string(group.join("memory.events")).unwrap_or_default();
        let memory_stat = fs::read_to_string(group.join("memory.stat")).unwrap_or_default();
        let memory_value = |name| {
            fs::read_to_string(group.join(name))
                .ok()?
                .trim()
                .parse()
                .ok()
        };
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
            vcpu_usage_us: vcpu_usage_us(&group),
            cpu_throttled_us: cgroup_counter(&cpu, "throttled_usec"),
            cpu_throttled_periods: cgroup_counter(&cpu, "nr_throttled"),
            memory_high_events: cgroup_counter(&memory, "high"),
            memory_max_events: cgroup_counter(&memory, "max"),
            memory_pgscan_direct: cgroup_counter(&memory_stat, "pgscan_direct"),
            memory_current_bytes: memory_value("memory.current"),
            memory_peak_bytes: memory_value("memory.peak"),
            memory_anon_bytes: cgroup_counter(&memory_stat, "anon"),
            memory_kernel_bytes: cgroup_counter(&memory_stat, "kernel"),
            memory_file_bytes: cgroup_counter(&memory_stat, "file"),
            memory_file_dirty_bytes: cgroup_counter(&memory_stat, "file_dirty"),
            memory_file_writeback_bytes: cgroup_counter(&memory_stat, "file_writeback"),
            io_stall_us,
        }
    }

    pub fn log_delta(self, end: Self, id: Uuid) {
        let delta = |before: Option<u64>, after: Option<u64>| after?.checked_sub(before?);
        tracing::debug!(
            target: "pp_exec_stats", sandbox = %id,
            cpu_usage_us = ?delta(self.cpu_usage_us, end.cpu_usage_us),
            vcpu_usage_us = ?delta(self.vcpu_usage_us, end.vcpu_usage_us),
            cpu_throttled_us = ?delta(self.cpu_throttled_us, end.cpu_throttled_us),
            cpu_throttled_periods = ?delta(self.cpu_throttled_periods, end.cpu_throttled_periods),
            memory_high_events = ?delta(self.memory_high_events, end.memory_high_events),
            memory_max_events = ?delta(self.memory_max_events, end.memory_max_events),
            memory_pgscan_direct = ?delta(self.memory_pgscan_direct, end.memory_pgscan_direct),
            memory_current_bytes = ?end.memory_current_bytes,
            memory_peak_bytes = ?end.memory_peak_bytes,
            memory_anon_bytes = ?end.memory_anon_bytes,
            memory_kernel_bytes = ?end.memory_kernel_bytes,
            memory_file_bytes = ?end.memory_file_bytes,
            memory_file_dirty_bytes = ?end.memory_file_dirty_bytes,
            memory_file_writeback_bytes = ?end.memory_file_writeback_bytes,
            io_stall_us = ?delta(self.io_stall_us, end.io_stall_us),
            "sandbox exec cgroup counters"
        );
    }
}

fn vcpu_usage_us(group: &Path) -> Option<u64> {
    let pids = fs::read_to_string(group.join("cgroup.procs")).ok()?;
    let mut runtime_ns = None;
    for pid in pids.split_whitespace() {
        let pid = pid.parse::<u32>().ok()?;
        for task in fs::read_dir(format!("/proc/{pid}/task")).ok()? {
            let task = task.ok()?.path();
            let name = fs::read_to_string(task.join("comm")).ok()?;
            if name.starts_with("fc_vcpu ") {
                let schedstat = fs::read_to_string(task.join("schedstat")).ok()?;
                let ns = schedstat.split_whitespace().next()?.parse::<u64>().ok()?;
                runtime_ns = Some(runtime_ns.unwrap_or(0) + ns);
            }
        }
    }
    Some(runtime_ns? / 1_000)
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

pub(super) fn vm_fd_capacity() -> io::Result<usize> {
    let mut limit = MaybeUninit::<libc::rlimit>::uninit();
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, limit.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let soft = unsafe { limit.assume_init() }.rlim_cur;
    let open = fs::read_dir("/proc/self/fd")?.count() as u64;
    Ok(fd_capacity(soft, open))
}

pub(super) fn host_fd_headroom(vcpus: u16) -> io::Result<bool> {
    let usage = fs::read_to_string("/proc/sys/fs/file-nr")?;
    let counts = || {
        let mut fields = usage.split_ascii_whitespace().map(str::parse::<u64>);
        Some((
            fields.next()?.ok()?,
            fields.next()?.ok()?,
            fields.next()?.ok()?,
        ))
    };
    let (allocated, unused, limit) =
        counts().ok_or_else(|| io::Error::other("invalid Linux file table accounting"))?;
    let available = limit.saturating_sub(allocated.saturating_sub(unused));
    // Reserve space for the VMM's KVM, device and thread descriptors, and
    // keep room for other services and cleanup under system-wide pressure.
    Ok(available >= 1_024 + 64 + 8 * u64::from(vcpus))
}

fn fd_capacity(soft: u64, open: u64) -> usize {
    // In addition to one persistent pidfd per VM, leave room for parallel
    // staging, socket calls and child processes, and keep a cleanup reserve.
    const FD_PER_VM: u64 = 8;
    const FD_RESERVE: u64 = 64;
    (soft.saturating_sub(open).saturating_sub(FD_RESERVE) / FD_PER_VM)
        .try_into()
        .unwrap_or(usize::MAX)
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
    #[test]
    fn fd_budget_preserves_cleanup_and_parallel_work_headroom() {
        assert_eq!(super::fd_capacity(64, 4), 0);
        assert_eq!(super::fd_capacity(128, 8), 7);
        assert_eq!(super::fd_capacity(1024, 8), 119);
    }

    use super::*;

    #[test]
    fn disk_buckets_use_the_node_budget_profile_density_and_drive_count() {
        let mut profile = pp_profile::built_in_profiles().unwrap().remove(0);
        let mut budget = DiskBudget {
            bandwidth_mib_per_sec: NonZeroU32::new(500).unwrap(),
            ops_per_sec: None,
            active_sandboxes: NonZeroU32::new(4).unwrap(),
            max_weight_vcpus: NonZeroU16::MIN,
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
    fn larger_sandboxes_get_more_disk_bandwidth_and_configured_ops() {
        let mut resources = pp_profile::built_in_profiles().unwrap().remove(0).resources;
        let budget = DiskBudget {
            bandwidth_mib_per_sec: NonZeroU32::new(500).unwrap(),
            ops_per_sec: NonZeroU32::new(6_000),
            active_sandboxes: NonZeroU32::new(4).unwrap(),
            max_weight_vcpus: NonZeroU16::new(8).unwrap(),
        };
        resources.vcpu = 2.try_into().unwrap();
        let doubled = budget.rate_limit(&resources, None, 1);
        assert_eq!(doubled.bandwidth.size, 4 * MIB);
        assert_eq!(doubled.bandwidth.refill_time, 128);
        assert_eq!(doubled.ops.unwrap().size, 375);

        resources.vcpu = 8.try_into().unwrap();
        let large = budget.rate_limit(&resources, None, 1);
        assert_eq!(large.bandwidth.size, 125 * MIB / 10);
        assert_eq!(large.bandwidth.one_time_burst, 64 * MIB);
        assert_eq!(large.ops.unwrap().size, 1_500);

        let two_drives = budget.rate_limit(&resources, None, 2);
        assert_eq!(two_drives.bandwidth.size, large.bandwidth.size / 2);
        assert_eq!(two_drives.bandwidth.one_time_burst, 32 * MIB);
        assert_eq!(two_drives.ops.unwrap().size, large.ops.unwrap().size / 2);
        assert_eq!(two_drives.ops.unwrap().one_time_burst, 750);

        resources.vcpu = NonZeroU16::MAX;
        let capped = budget.rate_limit(&resources, Some(NonZeroU32::MIN), 1);
        assert_eq!(capped, large);

        resources.disk_io = Some(pp_profile::DiskIo {
            bandwidth_mib_per_sec: NonZeroU32::new(125),
            ops_per_sec: NonZeroU32::new(1_500),
            ..pp_profile::DiskIo::default()
        });
        let overridden = budget.rate_limit(&resources, None, 1);
        assert_eq!(overridden.bandwidth.size, 125 * MIB / 10);
        assert_eq!(overridden.ops.unwrap().size, 1_500);
    }

    #[test]
    fn maximally_weighted_sandboxes_fit_the_sustained_budget_at_full_density() {
        let mut resources = pp_profile::built_in_profiles().unwrap().remove(0).resources;
        resources.vcpu = NonZeroU16::MAX;
        for density in [4, u32::from(MAX_SLOTS), u32::MAX] {
            let budget = DiskBudget {
                bandwidth_mib_per_sec: NonZeroU32::MAX,
                ops_per_sec: Some(NonZeroU32::MAX),
                active_sandboxes: NonZeroU32::new(density).unwrap(),
                max_weight_vcpus: NonZeroU16::MAX,
            };
            let count = u128::from(density.min(u32::from(MAX_SLOTS)));
            for drives in [1, 2] {
                let limit = budget.rate_limit(&resources, Some(NonZeroU32::MIN), drives);
                let aggregate_units = |bucket: TokenBucket| {
                    u128::from(bucket.size) * count * u128::from(drives) * 1_000
                };
                assert!(
                    aggregate_units(limit.bandwidth)
                        <= u128::from(budget.bandwidth_mib_per_sec.get())
                            * u128::from(MIB)
                            * u128::from(limit.bandwidth.refill_time)
                );
                let ops = limit.ops.unwrap();
                assert!(aggregate_units(ops) <= u128::from(u32::MAX) * u128::from(ops.refill_time));
            }
        }
    }

    #[test]
    fn extreme_fractional_rates_keep_both_firecracker_buckets_enabled() {
        let resources = pp_profile::built_in_profiles().unwrap().remove(0).resources;
        let budget = DiskBudget {
            bandwidth_mib_per_sec: NonZeroU32::MIN,
            ops_per_sec: Some(NonZeroU32::MIN),
            active_sandboxes: NonZeroU32::MAX,
            max_weight_vcpus: NonZeroU16::MAX,
        };
        let limit = budget.rate_limit(&resources, None, 2);
        for bucket in [limit.bandwidth, limit.ops.unwrap()] {
            assert!(bucket.size > 0);
            assert!(bucket.refill_time.checked_mul(1_000_000).is_some());
        }
        assert_eq!(
            limit.ops.unwrap().refill_time,
            u64::from(MAX_SLOTS) * u64::from(u16::MAX) * 2_000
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
    fn drive_config_keeps_writeback_and_limits_on_io_uring_fallback() {
        let mut requests = Vec::new();
        let selected = configure_drive(
            "upper",
            "upper.ext4",
            false,
            false,
            DiskRateLimit::LEGACY,
            true,
            |config| {
                let asynchronous = config["io_engine"] == "Async";
                requests.push(config);
                if asynchronous {
                    return Err(io::Error::other(
                        "File engine error: Async error: IoUring: Operation not permitted",
                    ));
                }
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(selected, "Sync");
        assert_eq!(requests.len(), 2);
        let mut expected = serde_json::json!({
            "drive_id": "upper",
            "path_on_host": "/upper.ext4",
            "is_root_device": false,
            "is_read_only": false,
            "cache_type": "Writeback",
            "io_engine": "Async",
            "rate_limiter": DiskRateLimit::LEGACY,
        });
        assert_eq!(requests[0], expected);
        expected["io_engine"] = serde_json::json!("Sync");
        assert_eq!(requests[1], expected);
    }

    #[test]
    fn drive_config_respects_mode_and_propagates_unrelated_errors() {
        for (prefer_async, read_only, expected) in [
            (false, false, "Sync"),
            (true, true, "Sync"),
            (true, false, "Async"),
        ] {
            let mut calls = 0;
            let selected = configure_drive(
                "rootfs",
                "rootfs.ext4",
                true,
                read_only,
                DiskRateLimit::LEGACY,
                prefer_async,
                |config| {
                    calls += 1;
                    assert_eq!(config["is_root_device"], true);
                    assert_eq!(config["is_read_only"], read_only);
                    assert_eq!(config["io_engine"], expected);
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(selected, expected);
            assert_eq!(calls, 1);
        }

        let mut calls = 0;
        let error = configure_drive(
            "rootfs",
            "rootfs.ext4",
            true,
            false,
            DiskRateLimit::LEGACY,
            true,
            |_| {
                calls += 1;
                Err(io::Error::other("Cannot open backing file"))
            },
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "Cannot open backing file");
        assert_eq!(calls, 1);
    }

    #[test]
    fn jailer_has_hard_limits_and_admission_includes_overhead() {
        let profile = pp_profile::built_in_profiles().unwrap().remove(0);
        let resources = profile.resources;
        let memory = 1024 + 128 + 64 + 512;
        assert_eq!(memory_mib(&resources), memory);
        assert_eq!(
            cgroup_limits(&resources),
            [
                format!("memory.max={}", memory * MIB),
                format!("memory.high={}", (memory - 128) * MIB),
                "memory.swap.max=0".into(),
                "cpu.max=125000 100000".into()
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
    fn large_guests_have_writeback_headroom_with_their_full_ram_resident() {
        let mut resources = pp_profile::built_in_profiles().unwrap().remove(0).resources;
        resources.memory_mb = NonZeroU32::new(16_384).unwrap();
        resources.vcpu = std::num::NonZeroU16::new(8).unwrap();

        let high = 16_384 + 128 + 1_024 + 4_096 - 128;
        let hard = high + 128;
        assert_eq!(memory_mib(&resources), hard);
        assert_eq!(
            cgroup_limits(&resources),
            [
                format!("memory.max={}", hard * MIB),
                format!("memory.high={}", high * MIB),
                "memory.swap.max=0".into(),
                "cpu.max=825000 100000".into(),
            ]
        );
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
