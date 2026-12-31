use super::MAX_SLOTS;
use crate::{LaunchCreditDiagnostics, VmmError};
use pp_profile::Resources;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    ffi::CString,
    fs, io,
    mem::MaybeUninit,
    num::{NonZeroU16, NonZeroU32},
    os::{
        fd::AsRawFd,
        unix::{ffi::OsStrExt, fs::MetadataExt},
    },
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
const MIN_DRIVE_BUCKET: u64 = 4 * MIB;
// Firecracker converts the refill interval from milliseconds to u64 nanoseconds.
const MAX_REFILL_MS: u128 = (u64::MAX / 1_000_000) as u128;

pub struct DiskBudget {
    pub bandwidth_mib_per_sec: NonZeroU32,
    pub read_mib_per_sec: Option<NonZeroU32>,
    pub write_mib_per_sec: Option<NonZeroU32>,
    pub read_iops: Option<u32>,
    pub write_iops: Option<u32>,
    pub burst_credit_mib: u32,
    pub peak_mib_per_sec: Option<NonZeroU32>,
    pub ops_per_sec: Option<NonZeroU32>,
    pub active_sandboxes: NonZeroU32,
    pub max_weight_vcpus: NonZeroU16,
}

impl DiskBudget {
    // What one sandbox may read or write per second, also while it is saved.
    pub(super) fn sandbox_peak(&self, resources: &Resources) -> Option<NonZeroU32> {
        resources
            .disk_io
            .and_then(|io| io.peak_mib_per_sec)
            .into_iter()
            .chain(self.peak_mib_per_sec)
            .min()
    }

    /// How fast one sandbox's memory can be saved. Without a configured limit, as
    /// fast as a default AWS gp3 volume writes.
    pub(super) fn save_limit(&self, resources: &Resources) -> NonZeroU32 {
        let limit = self
            .write_mib_per_sec
            .unwrap_or(const { NonZeroU32::new(125).unwrap() });
        self.sandbox_peak(resources)
            .map_or(limit, |peak| peak.min(limit))
    }

    pub(super) fn rate_limit(
        &self,
        resources: &Resources,
        max_per_node: Option<NonZeroU32>,
        drives: u64,
        credit_ceiling_mib: u32,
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
        // Existing profiles with an explicit one-time burst keep that policy
        // until they opt into refillable credits explicitly.
        let credits = self.requested_credits(resources).min(credit_ceiling_mib);
        let burst_bytes = u64::from(overrides.burst_mib.unwrap_or_default()) * MIB;
        let bandwidth = |minimum| TokenBucket::for_drive(bytes, drives, minimum, 100, burst_bytes);
        DiskRateLimit {
            bandwidth: bandwidth((u64::from(credits) * MIB).max(MIN_DRIVE_BUCKET)),
            // The shared base is read-only. Keep its sustained share, and put
            // the sandbox's refillable allowance on the writable drive.
            read_only_bandwidth: (drives > 1 && credits > 0).then(|| bandwidth(MIN_DRIVE_BUCKET)),
            refillable_credit_mib: credits,
            ops: ops.map(|ops| {
                let burst = overrides
                    .burst_ops
                    .map_or((ops.0 / ops.1) as u64, u64::from);
                TokenBucket::for_drive(ops, drives, 1, 1_000, burst)
            }),
        }
    }

    pub(super) fn requested_credits(&self, resources: &Resources) -> u32 {
        let overrides = resources.disk_io.unwrap_or_default();
        overrides
            .burst_credit_mib
            .unwrap_or(if overrides.burst_mib.is_some() {
                0
            } else {
                self.burst_credit_mib
            })
    }
}

/// Initial credits are charged at launch. Deleting a VM never refunds them.
pub(super) struct LaunchCredits {
    available: u128,
    capacity: u128,
    bandwidth_mib_per_sec: u128,
    slots: u128,
    granted_mib: u64,
    updated: Instant,
}

impl LaunchCredits {
    // Keep fractional MiB so frequent launches cannot discard accrued credit.
    const NANOS_PER_SEC: u128 = 1_000_000_000;

    pub fn new(budget: &DiskBudget, now: Instant) -> Self {
        let slots = u128::from(budget.active_sandboxes.get().min(u32::from(MAX_SLOTS)));
        let capacity = u128::from(budget.burst_credit_mib) * slots * Self::NANOS_PER_SEC * slots;
        Self {
            available: capacity,
            capacity,
            bandwidth_mib_per_sec: u128::from(budget.bandwidth_mib_per_sec.get()),
            slots,
            granted_mib: 0,
            updated: now,
        }
    }

    fn available_at(&self, now: Instant) -> u128 {
        let elapsed = now.duration_since(self.updated).as_nanos();
        self.available
            .saturating_add(elapsed.saturating_mul(self.bandwidth_mib_per_sec))
            .min(self.capacity)
    }

    pub(super) fn diagnostics(&self, now: Instant) -> LaunchCreditDiagnostics {
        let units_per_mib = Self::NANOS_PER_SEC * self.slots;
        LaunchCreditDiagnostics {
            available_mib: (self.available_at(now) / units_per_mib) as u64,
            capacity_mib: (self.capacity / units_per_mib) as u64,
            granted_mib: self.granted_mib,
            refill_mib_per_second: self.bandwidth_mib_per_sec as f64 / self.slots as f64,
        }
    }

    pub fn grant(&mut self, requested_mib: u32, exact: bool, now: Instant) -> u32 {
        self.available = self.available_at(now);
        self.updated = now;
        let units_per_mib = Self::NANOS_PER_SEC * self.slots;
        let requested = u128::from(requested_mib) * units_per_mib;
        if exact && self.available < requested {
            return 0;
        }
        let granted = (self.available.min(requested) / units_per_mib) as u32;
        self.available -= u128::from(granted) * units_per_mib;
        self.granted_mib = self.granted_mib.saturating_add(u64::from(granted));
        granted
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(super) struct DiskRateLimit {
    bandwidth: TokenBucket,
    #[serde(skip_serializing_if = "Option::is_none")]
    ops: Option<TokenBucket>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    read_only_bandwidth: Option<TokenBucket>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub refillable_credit_mib: u32,
}

fn is_zero(value: &u32) -> bool {
    *value == 0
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
            "rate_limiter": rate_limiter.for_device(is_read_only),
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
            .clamp(u128::from(min_refill_ms), MAX_REFILL_MS);
        let size_at_rate = units * refill_time / denominator;
        // Keep the requested capacity when it fits, rounding the refill time
        // up so that rounding never increases the sustained allocation.
        let size = if refill_time == u128::from(min_refill_ms) {
            size_at_rate
        } else {
            size_at_rate.min(u128::from(min_size))
        };
        Self {
            size: size as u64,
            one_time_burst: burst / drives,
            refill_time: refill_time as u64,
        }
    }

    fn plausible_bytes(self, elapsed: Duration) -> u128 {
        let refill_us = u128::from(self.refill_time) * 1_000;
        let elapsed_us = elapsed.as_micros();
        let size = u128::from(self.size);
        let refill = (elapsed_us / refill_us)
            .saturating_mul(size)
            .saturating_add(((elapsed_us % refill_us) * size).div_ceil(refill_us));
        refill
            .saturating_add(size)
            .saturating_add(u128::from(self.one_time_burst) + u128::from(MIN_DRIVE_BUCKET))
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
        read_only_bandwidth: None,
        refillable_credit_mib: 0,
    };

    // The private template may read the runtime executable before any sandbox
    // exists. Restore the workload's limits before capturing the template.
    pub const TEMPLATE: Self = Self {
        bandwidth: TokenBucket {
            size: 64 * MIB,
            one_time_burst: 0,
            refill_time: 100,
        },
        ..Self::LEGACY
    };

    pub(super) fn for_device(mut self, read_only: bool) -> Self {
        if read_only {
            self.bandwidth = self.read_only_bandwidth.unwrap_or(self.bandwidth);
        }
        self.read_only_bandwidth = None;
        self.refillable_credit_mib = 0;
        self
    }

    pub(super) fn for_snapshot_pacing(mut self, captured: Self) -> Self {
        self.bandwidth.one_time_burst = 0;
        self.ops = captured.ops;
        self
    }

    pub fn plausible_bytes(self, elapsed: Duration, drives: u64) -> u128 {
        self.bandwidth.plausible_bytes(elapsed).saturating_add(
            self.read_only_bandwidth
                .unwrap_or(self.bandwidth)
                .plausible_bytes(elapsed)
                .saturating_mul(u128::from(drives - 1)),
        )
    }
}

pub fn memory_mib(resources: &Resources) -> u64 {
    crate::hosted_memory_mib(resources)
}

pub fn cgroup_limits(resources: &Resources, swap_mib: u64) -> [String; 4] {
    let memory = memory_mib(resources) * MIB;
    // cpu.max charges the device/API threads alongside every guest vCPU.
    let quota = u64::from(resources.vcpu.get()) * CPU_PERIOD_US + VMM_CPU_HEADROOM_US;
    [
        format!("memory.max={memory}"),
        format!("memory.high={}", memory - MEMORY_HARD_HEADROOM_MIB * MIB),
        format!("memory.swap.max={}", swap_mib * MIB),
        format!("cpu.max={quota} {CPU_PERIOD_US}"),
    ]
}

pub fn cgroup_root() -> PathBuf {
    Path::new(CGROUP_MOUNT).join(CGROUP_PARENT)
}

pub(super) fn resident_anonymous_memory(id: Uuid) -> HashMap<u32, u64> {
    let stat = cgroup_root().join(id.to_string()).join("memory.numa_stat");
    fs::read_to_string(stat).map_or_else(|_| HashMap::new(), |text| anonymous_memory(&text))
}

pub(super) fn anonymous_memory(text: &str) -> HashMap<u32, u64> {
    // MemAvailable already credits reclaimable page cache. A stopped VM
    // releases resident anonymous pages; exclude file cache, swap and kernel allocations.
    text.lines()
        .find_map(|line| line.strip_prefix("anon "))
        .into_iter()
        .flat_map(str::split_ascii_whitespace)
        .filter_map(|field| {
            let (node, bytes) = field.strip_prefix('N')?.split_once('=')?;
            Some((node.parse().ok()?, bytes.parse().ok()?))
        })
        .collect()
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

pub(super) fn cgroup_counter(contents: &str, key: &str) -> Option<u64> {
    contents.lines().find_map(|line| {
        let (name, value) = line.split_once(' ')?;
        if key == name {
            value.trim().parse().ok()
        } else {
            None
        }
    })
}

pub(super) struct VolumeIo {
    device: String,
    read_mib_per_sec: NonZeroU32,
    write_mib_per_sec: NonZeroU32,
    read_iops: Option<u32>,
    write_iops: Option<u32>,
}

impl VolumeIo {
    #[cfg(test)]
    pub(super) fn for_test() -> Self {
        Self {
            device: "0:0".into(),
            read_mib_per_sec: NonZeroU32::MIN,
            write_mib_per_sec: NonZeroU32::MIN,
            read_iops: None,
            write_iops: None,
        }
    }

    pub fn prepare(sandbox_dir: &Path, budget: &DiskBudget) -> io::Result<Self> {
        if ![budget.read_iops, budget.write_iops]
            .into_iter()
            .flatten()
            .all(|iops| (2..u32::MAX).contains(&iops))
        {
            return Err(io::Error::other(
                "physical IOPS ceilings must be between 2 and 4294967294",
            ));
        }
        let volume = Self {
            device: volume_device(sandbox_dir)?,
            read_mib_per_sec: budget
                .read_mib_per_sec
                .unwrap_or(budget.bandwidth_mib_per_sec),
            write_mib_per_sec: budget
                .write_mib_per_sec
                .unwrap_or(budget.bandwidth_mib_per_sec),
            read_iops: budget.read_iops,
            write_iops: budget.write_iops,
        };
        let mount = Path::new(CGROUP_MOUNT);
        let controllers = fs::read_to_string(mount.join("cgroup.controllers"))?;
        if !["cpu", "memory", "io"]
            .into_iter()
            .all(|name| controllers.split_whitespace().any(|value| value == name))
        {
            return Err(io::Error::other(
                "the node requires cgroup v2 with CPU, memory and I/O controllers",
            ));
        }
        let parent = cgroup_root();
        fs::write(mount.join("cgroup.subtree_control"), "+io")?;
        fs::create_dir_all(&parent)?;
        fs::write(parent.join("cgroup.subtree_control"), "+io")?;
        volume.set_bandwidth(&parent, None)?;
        Ok(volume)
    }

    pub fn set_peak(&self, id: Uuid, resources: &Resources, budget: &DiskBudget) -> io::Result<()> {
        if let Some(peak) = budget.sandbox_peak(resources) {
            self.set_bandwidth(&cgroup_root().join(id.to_string()), Some(peak))?;
        }
        Ok(())
    }

    fn set_bandwidth(&self, group: &Path, peak: Option<NonZeroU32>) -> io::Result<()> {
        let bytes =
            |rate: NonZeroU32| u64::from(peak.map_or(rate, |limit| limit.min(rate)).get()) * MIB;
        let read = bytes(self.read_mib_per_sec);
        let write = bytes(self.write_mib_per_sec);
        let iops = |limit: Option<u32>| limit.map_or_else(|| "max".into(), |iops| iops.to_string());
        let limits = format!(
            "{} rbps={read} wbps={write} riops={} wiops={}",
            self.device,
            iops(self.read_iops),
            iops(self.write_iops)
        );
        // Update both directions explicitly so dropping a setting clears the
        // previous ceiling, including when the node reuses its cgroup.
        fs::write(group.join("io.max"), &limits).map_err(|error| {
            io::Error::other(format!(
                "could not set {}/io.max for sandbox device {}: {error}",
                group.display(),
                self.device,
            ))
        })?;
        let configured = fs::read_to_string(group.join("io.max"))?;
        if !configured.lines().any(|line| {
            let mut fields = line.split_ascii_whitespace();
            fields.next() == Some(self.device.as_str())
                && limits
                    .split_ascii_whitespace()
                    .skip(1)
                    .all(|key| fields.clone().any(|field| field == key))
        }) {
            return Err(io::Error::other(format!(
                "{}/io.max did not retain {limits}",
                group.display()
            )));
        }
        Ok(())
    }
}

fn volume_device(directory: &Path) -> io::Result<String> {
    let path = CString::new(directory.as_os_str().as_bytes())?;
    let mut info = MaybeUninit::<libc::statfs>::uninit();
    if unsafe { libc::statfs(path.as_ptr(), info.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // statfs uses signed f_type on glibc and unsigned f_type on musl.
    let fs_type = i128::from(unsafe { info.assume_init() }.f_type);
    if ![libc::XFS_SUPER_MAGIC, libc::EXT4_SUPER_MAGIC]
        .map(i128::from)
        .contains(&fs_type)
    {
        return Err(io::Error::other("sandbox I/O limits require XFS or ext4"));
    }
    let dev = directory.metadata()?.dev();
    let number = format!("{}:{}", libc::major(dev), libc::minor(dev));
    resolve_volume_device(Path::new("/sys/dev/block"), &number).map_err(|error| {
        io::Error::other(format!(
            "cannot enforce sandbox I/O limits for {} ({number}): {error}",
            directory.display(),
        ))
    })
}

const STACKED_BLOCK_DEVICE: &str = "stacked block devices are unsupported";

fn resolve_volume_device(sysfs: &Path, number: &str) -> io::Result<String> {
    let path = sysfs.join(number).canonicalize()?;
    // io.max is keyed to the whole disk, including for partition mounts.
    let disk = if path.join("partition").try_exists()? {
        path.parent()
            .ok_or_else(|| io::Error::other("missing parent block device"))?
    } else {
        &path
    };
    // A cap on an upper device does not account for amplification or metadata
    // I/O lower in the stack. Require direct storage until it can be bounded.
    if fs::read_dir(disk.join("slaves"))?
        .next()
        .transpose()?
        .is_some()
        || disk.join("dm").try_exists()?
        || disk.join("loop").try_exists()?
    {
        return Err(io::Error::other(STACKED_BLOCK_DEVICE));
    }
    Ok(fs::read_to_string(disk.join("dev"))?.trim().to_owned())
}

pub fn remove_cgroup(id: Uuid) -> io::Result<()> {
    remove_cgroup_at(&cgroup_root().join(id.to_string()))
}

pub(super) fn remove_cgroup_at(dir: &Path) -> io::Result<()> {
    match fs::write(dir.join("cgroup.kill"), b"1") {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound && !dir.exists() => return Ok(()),
        Err(error) => return Err(error),
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match fs::remove_dir(dir) {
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

fn nofile_limit() -> io::Result<libc::rlimit> {
    let mut limit = MaybeUninit::<libc::rlimit>::uninit();
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, limit.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { limit.assume_init() })
}

pub(super) fn vm_fd_capacity() -> io::Result<usize> {
    let inherited = nofile_limit()?;
    if inherited.rlim_cur < inherited.rlim_max {
        let raised = libc::rlimit {
            rlim_cur: inherited.rlim_max,
            rlim_max: inherited.rlim_max,
        };
        if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raised) } != 0 {
            tracing::warn!(error = %io::Error::last_os_error(), "could not raise node file descriptor soft limit");
        }
    }
    let limit = nofile_limit()?;
    let open = fs::read_dir("/proc/self/fd")?.count() as u64;
    let ceiling = fd_capacity(limit.rlim_cur, open);
    tracing::info!(
        nofile_soft = limit.rlim_cur,
        nofile_hard = limit.rlim_max,
        startup_open_fds = open,
        reserved_fds = FD_RESERVE,
        fds_per_vm = FD_PER_VM,
        vm_ceiling = ceiling,
        "node file descriptor budget"
    );
    if ceiling < usize::from(super::MAX_SLOTS) {
        tracing::warn!(
            nofile_hard = limit.rlim_max,
            startup_open_fds = open,
            vm_ceiling = ceiling,
            network_slots = super::MAX_SLOTS,
            "node file descriptor budget is below the network slot ceiling"
        );
    }
    Ok(ceiling)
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

// Each VM keeps a pidfd for exit monitoring, and the image it woke from after a
// sleep. Concurrent boots also hold staging
// file descriptors, child-process descriptors and Firecracker API and vsock sockets.
const FD_PER_VM: u64 = 8;
// Keep cleanup headroom outside the per-VM budget.
const FD_RESERVE: u64 = 64;

fn fd_capacity(soft: u64, open: u64) -> usize {
    (soft.saturating_sub(open).saturating_sub(FD_RESERVE) / FD_PER_VM)
        .try_into()
        .unwrap_or(usize::MAX)
}

pub fn available_disk_mib(path: &Path, reserve: u64, staging: u64) -> io::Result<u64> {
    Ok(disk_budget_mib(path, reserve)?.1.saturating_sub(staging))
}

pub(super) fn disk_budget_mib(path: &Path, reserve: u64) -> io::Result<(u64, u64)> {
    let path = CString::new(path.as_os_str().as_bytes())?;
    let mut info = MaybeUninit::<libc::statvfs>::uninit();
    // statvfs initializes the structure on success.
    if unsafe { libc::statvfs(path.as_ptr(), info.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let info = unsafe { info.assume_init() };
    let reserved = info.f_bfree.saturating_sub(info.f_bavail);
    let usable = |blocks: u64| (blocks.saturating_mul(info.f_frsize) / MIB).saturating_sub(reserve);
    Ok((
        usable(info.f_blocks.saturating_sub(reserved)),
        usable(info.f_bavail),
    ))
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

#[cfg(test)]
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
    fn fd_budget_preserves_cleanup_and_parallel_work_headroom() {
        assert_eq!(fd_capacity(64, 4), 0);
        assert_eq!(fd_capacity(128, 8), 7);
        assert_eq!(fd_capacity(1024, 8), 119);
    }

    #[test]
    fn installed_fd_budget_covers_node_slots() {
        let unit = include_str!("../../../../install/paperplanes-node.service");
        let limit = unit
            .lines()
            .find_map(|line| line.strip_prefix("LimitNOFILE="))
            .expect("the installed unit sets the node descriptor limit")
            .parse()
            .unwrap();
        // Of the resource ceilings, there can never be more guests than
        // network slots. Cover all of them even when CPU and memory allow it.
        assert!(fd_capacity(limit, 16) >= usize::from(super::super::MAX_SLOTS));
    }

    #[test]
    fn node_fd_startup_uses_inherited_hard_limit() {
        const CHILD: &str = "PAPERPLANES_TEST_NODE_FD_LIMIT_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let hard = nofile_limit().unwrap().rlim_max;
            let inherited = libc::rlimit {
                rlim_cur: 1024.min(hard.saturating_sub(1)),
                rlim_max: hard,
            };
            assert_eq!(
                unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &inherited) },
                0
            );
            let open = fs::read_dir("/proc/self/fd").unwrap().count() as u64;
            let capacity = vm_fd_capacity().unwrap();
            assert_eq!(nofile_limit().unwrap().rlim_cur, hard);
            assert_eq!(capacity, fd_capacity(hard, open));
            return;
        }

        // Keep the test runner's process-wide descriptor limits intact.
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "firecracker::host::tests::node_fd_startup_uses_inherited_hard_limit",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn disk_budget() -> DiskBudget {
        DiskBudget {
            bandwidth_mib_per_sec: NonZeroU32::new(500).unwrap(),
            read_mib_per_sec: None,
            write_mib_per_sec: None,
            read_iops: None,
            write_iops: None,
            burst_credit_mib: 3_072,
            peak_mib_per_sec: None,
            ops_per_sec: None,
            active_sandboxes: NonZeroU32::new(4).unwrap(),
            max_weight_vcpus: NonZeroU16::MIN,
        }
    }

    #[test]
    fn a_large_template_has_enough_time_on_a_server_without_disk_limits() {
        let mut resources = pp_profile::built_in_profiles().unwrap()[0]
            .resources
            .clone();
        resources.memory_mb = NonZeroU32::new(4096).unwrap();
        let mut budget = disk_budget();
        // The 500 MiB/s that such a server assumes for its budget say nothing about its disk.
        for peak in [None, NonZeroU32::new(500)] {
            budget.peak_mib_per_sec = peak;
            let speed = budget.save_limit(&resources);
            assert_eq!(speed.get(), 125);
            // 33 seconds at that speed, twice, and ten more.
            let limit = super::super::snapshot_timeout(4096, speed);
            assert_eq!(limit, Duration::from_secs(76));
        }
    }

    #[test]
    fn launch_credit_grants_share_a_single_budget_and_replenish_slowly() {
        let budget = disk_budget();
        let now = Instant::now();
        let mut credits = LaunchCredits::new(&budget, now);
        for _ in 0..4 {
            assert_eq!(credits.grant(3_072, false, now), 3_072);
        }
        assert_eq!(credits.grant(3_072, false, now), 0);
        let second = now + Duration::from_secs(1);
        // Replaying a snapshot requires its entire possible credit balance.
        assert_eq!(credits.grant(3_072, true, second), 0);
        assert_eq!(credits.grant(3_072, false, second), 125);
        assert_eq!(credits.grant(3_072, false, second), 0);
        let later = second + Duration::from_millis(24_576);
        assert_eq!(credits.grant(3_072, true, later), 3_072);
    }

    #[test]
    fn simultaneous_launches_charge_each_credit_once() {
        use std::sync::{Barrier, Mutex};

        let now = Instant::now();
        let credits = Mutex::new(LaunchCredits::new(&disk_budget(), now));
        let start = Barrier::new(100);
        let grants = thread::scope(|scope| {
            let launches: Vec<_> = (0..100)
                .map(|index| {
                    let start = &start;
                    let credits = &credits;
                    scope.spawn(move || {
                        start.wait();
                        credits.lock().unwrap().grant(128, index % 2 == 0, now)
                    })
                })
                .collect();
            launches
                .into_iter()
                .map(|launch| launch.join().unwrap())
                .sum::<u32>()
        });
        assert_eq!(grants, 4 * 3_072);
        let mut credits = credits.into_inner().unwrap();
        assert_eq!(credits.grant(3_072, false, now), 0);
        assert_eq!(
            credits.grant(3_072, false, now + Duration::from_millis(100)),
            12
        );
    }

    #[test]
    fn volume_resolution_uses_the_disk_and_rejects_unknown_or_stacked_devices() {
        use std::os::unix::fs::symlink;

        let fixture = tempfile::tempdir().unwrap();
        let sysfs = fixture.path();
        let disk = sysfs.join("disk");
        let partition = disk.join("partition1");
        fs::create_dir_all(&partition).unwrap();
        fs::create_dir(disk.join("slaves")).unwrap();
        fs::write(disk.join("dev"), "8:0\n").unwrap();
        fs::write(partition.join("partition"), "1\n").unwrap();
        symlink(&disk, sysfs.join("8:0")).unwrap();
        symlink(&partition, sysfs.join("8:1")).unwrap();
        assert_eq!(resolve_volume_device(sysfs, "8:0").unwrap(), "8:0");
        assert_eq!(resolve_volume_device(sysfs, "8:1").unwrap(), "8:0");
        assert!(resolve_volume_device(sysfs, "0:0").is_err());
        symlink(&partition, disk.join("slaves/member")).unwrap();
        assert_eq!(
            resolve_volume_device(sysfs, "8:1").unwrap_err().to_string(),
            STACKED_BLOCK_DEVICE
        );
    }

    #[test]
    fn physical_iops_limits_can_be_set_and_cleared_independently() {
        let directory = tempfile::tempdir().unwrap();
        let rate = disk_budget().bandwidth_mib_per_sec;
        let mut volume = VolumeIo {
            device: "8:0".into(),
            read_mib_per_sec: rate,
            write_mib_per_sec: rate,
            read_iops: Some(4_000),
            write_iops: Some(2_000),
        };
        let limits = || fs::read_to_string(directory.path().join("io.max")).unwrap();
        volume.set_bandwidth(directory.path(), None).unwrap();
        assert_eq!(
            limits(),
            "8:0 rbps=524288000 wbps=524288000 riops=4000 wiops=2000"
        );
        volume.read_iops = None;
        volume.set_bandwidth(directory.path(), None).unwrap();
        assert_eq!(
            limits(),
            "8:0 rbps=524288000 wbps=524288000 riops=max wiops=2000"
        );
        volume.write_iops = None;
        volume.set_bandwidth(directory.path(), None).unwrap();
        assert_eq!(
            limits(),
            "8:0 rbps=524288000 wbps=524288000 riops=max wiops=max"
        );
    }

    #[test]
    #[ignore = "requires root and a writable cgroup v2 hierarchy"]
    fn physical_iops_limit_is_shared_by_siblings_in_each_direction() {
        use std::process::Command;

        let data = tempfile::tempdir_in("/var/tmp").unwrap();
        let device = match volume_device(data.path()) {
            Ok(device) => device,
            Err(error) if error.to_string().contains(STACKED_BLOCK_DEVICE) => {
                eprintln!("skipping physical IOPS test: {error}");
                return;
            }
            Err(error) => panic!("{error}"),
        };
        let cgroups = Path::new(CGROUP_MOUNT);
        let parent = cgroups.join(format!("paperplanes-io-test-{}", Uuid::new_v4()));
        let budget = disk_budget();
        fs::write(cgroups.join("cgroup.subtree_control"), "+io").unwrap();
        fs::create_dir(&parent).unwrap();
        let result = std::panic::catch_unwind(|| {
            let mut volume = VolumeIo {
                device,
                read_mib_per_sec: budget.bandwidth_mib_per_sec,
                write_mib_per_sec: budget.bandwidth_mib_per_sec,
                read_iops: Some(200),
                write_iops: Some(200),
            };
            fs::write(parent.join("cgroup.subtree_control"), "+io").unwrap();
            volume.set_bandwidth(&parent, None).unwrap();
            // Reapplying the same policy on restart must preserve all four ceilings.
            volume.set_bandwidth(&parent, None).unwrap();
            volume.set_bandwidth(&parent, NonZeroU32::new(100)).unwrap();
            let modes = ["read", "write", "read", "write"];
            let fixtures: Vec<_> = modes
                .into_iter()
                .enumerate()
                .map(|(index, mode)| {
                    let group = parent.join(index.to_string());
                    fs::create_dir(&group).unwrap();
                    let file = data.path().join(index.to_string());
                    // Write the extent in advance so a file made up of holes cannot bypass read I/O.
                    fs::write(&file, vec![42; 400 * 4096]).unwrap();
                    fs::File::open(&file).unwrap().sync_all().unwrap();
                    (group, file, mode)
                })
                .collect();
            let ready = Instant::now();
            let durations: Vec<_> = thread::scope(|scope| {
                let workers: Vec<_> = fixtures.into_iter().map(|(group, file, mode)| scope.spawn(move || {
                let command = r#"
                    echo "$$" > "$1/cgroup.procs"
                    if [ "$3" = read ]; then
                        exec dd if="$2" of=/dev/null iflag=direct,fullblock bs=4096 count=400 status=none
                    fi
                    exec dd if=/dev/zero of="$2" oflag=direct conv=notrunc bs=4096 count=400 status=none
                "#;
                let status = Command::new("sh")
                    .args(["-ec", command, "sh"])
                    .arg(&group)
                    .arg(&file)
                    .arg(mode)
                    .status().unwrap();
                (mode, status, ready.elapsed())
                })).collect();
                workers
                    .into_iter()
                    .map(|worker| worker.join().unwrap())
                    .collect()
            });
            for (mode, status, _) in &durations {
                assert!(status.success(), "{mode} failed");
            }
            for mode in modes {
                let mut times = durations
                    .iter()
                    .filter(|(kind, _, _)| *kind == mode)
                    .map(|(_, _, elapsed)| *elapsed);
                let first = times.next().unwrap();
                let second = times.next().unwrap();
                assert!(
                    first.max(second) >= Duration::from_millis(3_500),
                    "{mode} IOPS cap did not apply: {first:?}, {second:?}"
                );
                assert!(
                    first.min(second) >= Duration::from_secs(3),
                    "{mode} IOPS cap was not shared: {first:?}, {second:?}"
                );
            }
            volume.read_iops = None;
            volume.write_iops = None;
            // On the same live cgroup, removing the settings must clear both
            // operation caps while retaining a bandwidth ceiling.
            volume.set_bandwidth(&parent, NonZeroU32::new(100)).unwrap();
        });
        for index in 0..4 {
            let group = parent.join(index.to_string());
            if group.exists() {
                fs::write(group.join("cgroup.kill"), "1").unwrap();
                fs::remove_dir(group).unwrap();
            }
        }
        fs::remove_dir(parent).unwrap();
        result.unwrap();
    }

    #[test]
    fn disk_buckets_use_the_node_budget_profile_density_and_drive_count() {
        let mut profile = pp_profile::built_in_profiles().unwrap().remove(0);
        let mut budget = disk_budget();
        let limiter = budget.rate_limit(
            &profile.resources,
            Some(profile.admission.max_per_node),
            1,
            u32::MAX,
        );
        assert_eq!(limiter.bandwidth.size, 3_072 * MIB);
        assert_eq!(limiter.bandwidth.refill_time, 24_576);
        assert_eq!(limiter.bandwidth.one_time_burst, 0);
        assert_eq!(limiter.ops, None);
        assert_eq!(
            limiter.plausible_bytes(Duration::ZERO, 1),
            3_076 * u128::from(MIB)
        );

        budget.ops_per_sec = NonZeroU32::new(6_000);
        let limiter = budget.rate_limit(
            &profile.resources,
            Some(profile.admission.max_per_node),
            1,
            u32::MAX,
        );
        assert_eq!(limiter.ops.unwrap().size, 1_500);

        let limiter = budget.rate_limit(&profile.resources, Some(NonZeroU32::MIN), 2, u32::MAX);
        assert_eq!(limiter.bandwidth.size, 3_072 * MIB);
        assert_eq!(limiter.bandwidth.refill_time, 12_288);
        assert_eq!(limiter.for_device(true).bandwidth.size, 25 * MIB);
        assert_eq!(limiter.ops.unwrap().size, 3_000);

        budget.ops_per_sec = None;
        profile.resources.disk_io = Some(pp_profile::DiskIo {
            burst_ops: Some(10),
            ..pp_profile::DiskIo::default()
        });
        let limiter = budget.rate_limit(&profile.resources, None, 1, u32::MAX);
        let ops = limiter.ops.unwrap();
        assert_eq!(ops.size, 1_500);
        assert_eq!(ops.one_time_burst, 10);

        profile.resources.disk_io = Some(pp_profile::DiskIo {
            bandwidth_mib_per_sec: Some(NonZeroU32::MIN),
            ops_per_sec: NonZeroU32::new(700),
            burst_mib: Some(0),
            burst_ops: Some(10),
            ..pp_profile::DiskIo::default()
        });
        let limiter = budget.rate_limit(&profile.resources, None, 2, u32::MAX);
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
            ops_per_sec: NonZeroU32::new(6_000),
            max_weight_vcpus: NonZeroU16::new(8).unwrap(),
            ..disk_budget()
        };
        resources.vcpu = 2.try_into().unwrap();
        let doubled = budget.rate_limit(&resources, None, 1, u32::MAX);
        assert_eq!(doubled.bandwidth.size, 3_072 * MIB);
        assert_eq!(doubled.bandwidth.refill_time, 98_304);
        assert_eq!(doubled.ops.unwrap().size, 375);

        resources.vcpu = 8.try_into().unwrap();
        let large = budget.rate_limit(&resources, None, 1, u32::MAX);
        assert_eq!(large.bandwidth.size, 3_072 * MIB);
        assert_eq!(large.bandwidth.refill_time, 24_576);
        assert_eq!(large.ops.unwrap().size, 1_500);

        let two_drives = budget.rate_limit(&resources, None, 2, u32::MAX);
        assert_eq!(two_drives.bandwidth.size, large.bandwidth.size);
        assert_eq!(
            two_drives.bandwidth.refill_time,
            large.bandwidth.refill_time * 2
        );
        assert_eq!(two_drives.for_device(true).bandwidth.size, 125 * MIB / 20);
        assert_eq!(two_drives.ops.unwrap().size, large.ops.unwrap().size / 2);
        assert_eq!(two_drives.ops.unwrap().one_time_burst, 750);

        resources.vcpu = NonZeroU16::MAX;
        let capped = budget.rate_limit(&resources, Some(NonZeroU32::MIN), 1, u32::MAX);
        assert_eq!(capped, large);

        resources.disk_io = Some(pp_profile::DiskIo {
            bandwidth_mib_per_sec: NonZeroU32::new(125),
            ops_per_sec: NonZeroU32::new(1_500),
            burst_credit_mib: Some(512),
            ..pp_profile::DiskIo::default()
        });
        let overridden = budget.rate_limit(&resources, None, 1, u32::MAX);
        assert_eq!(overridden.bandwidth.size, 512 * MIB);
        assert_eq!(overridden.bandwidth.refill_time, 4_096);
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
                ..disk_budget()
            };
            let count = u128::from(density.min(u32::from(MAX_SLOTS)));
            for drives in [1, 2] {
                let limit = budget.rate_limit(&resources, Some(NonZeroU32::MIN), drives, u32::MAX);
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
            burst_credit_mib: u32::MAX,
            ..disk_budget()
        };
        let limit = budget.rate_limit(&resources, None, 2, u32::MAX);
        for bucket in [limit.bandwidth, limit.ops.unwrap()] {
            assert!(bucket.size > 0);
            assert!(bucket.refill_time.checked_mul(1_000_000).is_some());
        }
        assert_eq!(
            limit.ops.unwrap().refill_time,
            u64::from(MAX_SLOTS) * u64::from(u16::MAX) * 2_000
        );
        assert_eq!(u128::from(limit.bandwidth.refill_time), MAX_REFILL_MS);
        assert!(limit.bandwidth.size < u64::from(u32::MAX) * MIB);
        assert!(limit.plausible_bytes(Duration::MAX, 2) > u128::from(limit.bandwidth.size));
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
            cgroup_limits(&resources, 0),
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
            cgroup_limits(&resources, 0),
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
