//! Durable single-use checkpoints for VMs that keep their writable drive and identity.
use super::*;
use pp_api::power::{IdleSleepRefusal, SandboxActivity, SandboxPower, SleepState};
use pp_guest::{ACTIVITY_SAMPLE_MS, ActivityUsage};
use std::{collections::VecDeque, io::Read, num::NonZeroU32};

pub(super) mod away;
mod changed;
pub(super) mod copy;
pub(super) mod cutover;
mod extents;
mod image;
mod on_wake;
mod speed;

pub(super) use on_wake::OnWakeState;

const DENSE_CHECKPOINT_FORMAT: u32 = 1;

const JOURNAL: &str = "sleep.json";
pub(super) const SLEEP_MEMORY: &str = "sleep-memory";
pub(super) const SLEEP_VMSTATE: &str = "sleep-vmstate";
pub(super) const BLOCK_GUESTS: usize = usize::MAX;
const CAPTURING: u8 = 1;
const REQUESTED: u8 = 2;
const COMMITTING: u8 = 3;
const VERIFYING: u8 = 4;
const STATE_BUDGET_MIB: u64 = 16;
const PROBE_TIMEOUT: Duration = Duration::from_secs(30);
const IDLE_PROBE_FRESHNESS: Duration = Duration::from_secs(1);
// An explicit sleep asks a busy guest again for this long.
const BUSY_GUEST_WAIT: Duration = Duration::from_secs(5);
const BUSY_GUEST_PAUSE: Duration = Duration::from_millis(500);
// The least time a further attempt gives the guest to answer.
const BUSY_GUEST_PROBE: Duration = Duration::from_secs(1);
/// Most CPU time a guest may use and still sleep, in percent of one CPU.
pub const SLEEP_CPU_PERCENT: u8 = 20;
// Disk use of a guest that is only tidying up: one journal commit or the
// delayed write of a few files. Both happen at once, not all the time.
const IDLE_DISK_KIB: u32 = 1024;
const IDLE_ABORT_LIMIT: Duration = Duration::from_secs(20);
const IDLE_RESUME_ALLOWANCE: Duration = Duration::from_secs(4);
const INITIAL_SAVE_MIB_PER_SEC: u64 = 125;
const SAVE_RATE_MAX_AGE: Duration = Duration::from_secs(15 * 60);
// Short checkpoints often finish while the disk is still using burst credits.
const MIN_SAVE_SAMPLE_MIB: u64 = 512;
// The most of the disk's limit that a copy by the node uses.
const COPY_SHARE: f64 = 0.75;
// Saving the state and the last sync come on top of the pace of a copy.
const COPY_PACE_TOLERANCE: f64 = 1.1;
const SMALL_SAVE_FIXED_COST: Duration = Duration::from_secs(1);
const SAVE_RATE_SAMPLES: usize = 8;
const DISK_SPEED_MAX_AGE: Duration = Duration::from_secs(60 * 60);
pub(super) const SLEEP_OPERATION_WAIT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug)]
struct SaveRate {
    at: Instant,
    mib_per_sec: u64,
    image_mib: u64,
}

impl SaveRate {
    fn is_recent(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.at) <= SAVE_RATE_MAX_AGE
    }
}

#[derive(Clone, Default)]
pub(super) struct SaveRates {
    recent: VecDeque<SaveRate>,
    // Kept apart, so that small saves never push out a slow large one.
    large: VecDeque<SaveRate>,
    failure: Option<SaveRate>,
    // Measured in MiB/s without a save, because the assumed speed refused one.
    measured: Option<(Instant, u64)>,
    measuring_since: Option<Instant>,
}

impl SaveRates {
    // `sequential` is the part of the time that the same bytes would have taken
    // as one sequential write.
    fn speed(mib: u64, elapsed: Duration, sequential: f64) -> u64 {
        // Fixed sync costs dominate a small save and say little about disk
        // throughput. A slow disk still shows in the remaining time.
        let writing = if mib < MIN_SAVE_SAMPLE_MIB {
            elapsed.saturating_sub(SMALL_SAVE_FIXED_COST)
        } else {
            elapsed
        };
        let millis = writing.mul_f64(sequential).as_millis().max(1);
        (u128::from(mib) * 1000 / millis).clamp(1, u128::from(u64::MAX)) as u64
    }

    fn record(&mut self, mib: u64, elapsed: Duration, sequential: f64, at: Instant) {
        let rate = Self::speed(mib, elapsed, sequential);
        let known = self.rate(mib, at).min(INITIAL_SAVE_MIB_PER_SEC);
        if mib == 0 || (mib < MIN_SAVE_SAMPLE_MIB && rate >= known) {
            return;
        }
        let sample = SaveRate {
            at,
            mib_per_sec: rate,
            image_mib: mib,
        };
        let large = (mib >= MIN_SAVE_SAMPLE_MIB).then_some(&mut self.large);
        for samples in std::iter::once(&mut self.recent).chain(large) {
            if samples.len() == SAVE_RATE_SAMPLES {
                samples.pop_front();
            }
            samples.push_back(sample);
        }
    }

    // A sandbox that may write less than the volume allows usually shows its own
    // limit, which says nothing about saves of the others. A speed well below that
    // limit does show a slow volume.
    fn shows_volume(own_limit: u32, volume_limit: u32, speed: Option<u64>) -> bool {
        own_limit >= volume_limit || speed.is_some_and(|speed| speed < u64::from(own_limit) * 3 / 4)
    }

    pub(super) fn saved(
        &mut self,
        own_limit: u32,
        volume_limit: u32,
        mib: u64,
        elapsed: Duration,
        sequential: f64,
        at: Instant,
    ) {
        let speed = Self::speed(mib, elapsed, sequential);
        if !Self::shows_volume(own_limit, volume_limit, Some(speed)) {
            return;
        }
        self.record(mib, elapsed, sequential, at);
        self.end_slow_time(mib, speed, volume_limit);
    }

    // A copy that kept close to its pace held itself back, so count the share it left
    // to others, as its plan does. Otherwise the disk or others slowed it down, and
    // only what it reached counts. With a lower limit of its own it cannot show a
    // normal speed.
    fn copied(
        &mut self,
        own: DiskLimit,
        volume_limit: u32,
        work: copy::CopyWork,
        elapsed: Duration,
    ) {
        let kept_pace = elapsed <= own.copy_time(work, (0, 0)).mul_f64(COPY_PACE_TOLERANCE);
        let share = if kept_pace { COPY_SHARE } else { 1.0 };
        let mib = work.bytes / MIB;
        let speed = Self::speed(mib, elapsed, share).min(own.mib_per_sec.into());
        if u64::from(own.mib_per_sec) >= Self::normal(volume_limit) {
            self.end_slow_time(mib, speed, volume_limit);
        }
    }

    fn normal(volume_limit: u32) -> u64 {
        u64::from(volume_limit).min(INITIAL_SAVE_MIB_PER_SEC)
    }

    // A large save at a normal speed ends a slow time. Saves by copy only look at
    // the failure, so it keeps the speed that the volume has shown.
    fn end_slow_time(&mut self, mib: u64, speed: u64, volume_limit: u32) {
        if mib >= MIN_SAVE_SAMPLE_MIB
            && speed >= Self::normal(volume_limit) * 3 / 4
            && let Some(failure) = &mut self.failure
        {
            failure.mib_per_sec = failure.mib_per_sec.max(speed);
        }
    }

    // What to expect once recent slow saves are forgotten. None if there are none.
    fn after_slow_time(&self, now: Instant) -> Option<Self> {
        let keep = |sample: &SaveRate| {
            sample.mib_per_sec >= INITIAL_SAVE_MIB_PER_SEC || !sample.is_recent(now)
        };
        if self.recent.iter().chain(&self.failure).all(keep) {
            return None;
        }
        let mut later = self.clone();
        later.recent.retain(keep);
        later.failure = later.failure.filter(keep);
        Some(later)
    }

    fn ran_out_of_time(
        &mut self,
        own_limit: u32,
        volume_limit: u32,
        image_mib: u64,
        reached: Option<u64>,
        now: Instant,
    ) {
        if Self::shows_volume(own_limit, volume_limit, reached) {
            self.failed(image_mib, reached, now);
        }
    }

    fn measured(&self, now: Instant) -> Option<u64> {
        self.measured
            .filter(|(at, _)| now.saturating_duration_since(*at) <= DISK_SPEED_MAX_AGE)
            .map(|(_, speed)| speed)
    }

    // The slowest of the last large saves, however long ago. A save that ran out
    // of time counts only while it is recent, or until a later large one succeeds.
    fn slowest_large(&self, now: Instant) -> u64 {
        let last = self.large.back().map(|sample| sample.at);
        let failure = self.failure.iter();
        self.large
            .iter()
            .chain(failure.filter(|sample| sample.is_recent(now) && last < Some(sample.at)))
            .map(|sample| sample.mib_per_sec)
            .min()
            .unwrap_or(u64::MAX)
    }

    // The speed to expect of a save unlike any recent one. The measurement only
    // ever raises it, and never above what a real save has shown.
    fn unknown_rate(&self, now: Instant) -> u64 {
        self.measured(now)
            .map_or(0, |speed| speed.min(self.slowest_large(now)))
            .max(INITIAL_SAVE_MIB_PER_SEC)
    }

    // Whether a measurement could show that a refused save fits after all. A
    // disk that was slow in a large save, or may not go faster, needs none. Short
    // writes cannot find a limit that allows bursts, so without a configured one
    // the measurement would prove nothing.
    fn worth_measuring(&self, limit: Option<NonZeroU32>, image_mib: u64, now: Instant) -> bool {
        limit.is_some_and(|limit| u64::from(limit.get()) > INITIAL_SAVE_MIB_PER_SEC)
            && self.slowest_large(now) > INITIAL_SAVE_MIB_PER_SEC
            && self.rate(image_mib, now) >= INITIAL_SAVE_MIB_PER_SEC
            && self
                .measuring_since
                .is_none_or(|at| now.saturating_duration_since(at) > DISK_SPEED_MAX_AGE)
    }

    pub(super) fn rate(&self, image_mib: u64, now: Instant) -> u64 {
        let fresh = |sample: &&SaveRate| sample.is_recent(now);
        let recent = self.recent.iter().filter(fresh);
        let largest = recent
            .clone()
            .map(|sample| sample.image_mib)
            .max()
            .unwrap_or(0);
        let mut rate = recent
            .map(|sample| sample.mib_per_sec)
            .min()
            .unwrap_or_else(|| self.unknown_rate(now));
        // Use faster rates only for sizes within 25% of a measured save.
        // Slower observations and failed saves always lower the estimate.
        if image_mib > largest.saturating_add(largest / 4) {
            rate = rate.min(self.unknown_rate(now));
        }
        if let Some(sample) = self.failure.as_ref().filter(fresh) {
            rate = rate.min(sample.mib_per_sec);
        }
        rate
    }

    // A copy that ran out of time shows that the disk is slower than its limit.
    fn slowed(&self, limit: u32, now: Instant) -> u32 {
        self.failure
            .as_ref()
            .filter(|sample| sample.is_recent(now))
            .map_or(limit, |sample| {
                limit.min(sample.mib_per_sec.try_into().unwrap_or(u32::MAX))
            })
    }

    // How many times slower than its limits the disk was in recent saves. When
    // its operations are only assumed, they depend on the speed the bytes of
    // this save are expected to have, also before the first measurement.
    fn slowdown(&self, write: DiskLimit, image_mib: u64, now: Instant) -> f64 {
        let limit = f64::from(write.mib_per_sec);
        if write.assumed_iops {
            let bytes = limit / self.rate(image_mib, now) as f64;
            let assumed = DiskLimit::new(INITIAL_SAVE_MIB_PER_SEC as u32, None).iops;
            // The measurement found more bandwidth, not more operations.
            let operations = self
                .measured(now)
                .map_or(1.0, |_| f64::from(write.iops) / f64::from(assumed));
            return bytes.max(operations).max(1.0);
        }
        self.recent
            .iter()
            .chain(&self.failure)
            .filter(|sample| sample.is_recent(now))
            .map(|sample| limit / sample.mib_per_sec as f64)
            .fold(1.0, f64::max)
    }

    #[cfg(test)]
    pub(super) fn is_measured(&self) -> bool {
        self.measured.is_some()
    }

    #[cfg(test)]
    pub(super) fn slowest_save_mib_per_sec(&self) -> Option<u64> {
        self.recent.iter().map(|sample| sample.mib_per_sec).min()
    }

    #[cfg(test)]
    pub(super) fn largest_save_mib(&self) -> u64 {
        self.recent
            .iter()
            .map(|sample| sample.image_mib)
            .max()
            .unwrap_or(0)
    }

    // `reached` is the speed at which a save wrote until it ran out of time.
    pub(super) fn failed(&mut self, image_mib: u64, reached: Option<u64>, now: Instant) {
        let rate = self.rate(image_mib, now).min(INITIAL_SAVE_MIB_PER_SEC) / 2;
        let rate = reached.map_or(rate, |reached| reached.min(rate)).max(1);
        self.failure = Some(SaveRate {
            at: now,
            mib_per_sec: rate,
            image_mib,
        });
    }
}

// The bytes and operations a cgroup wrote to disk. Stacked devices each report
// the same writes, so take the largest.
fn disk_writes(cgroup: &Path) -> io::Result<(u64, u64)> {
    let [bytes, operations, ..] = disk_use(cgroup)?;
    Ok((bytes, operations))
}

// The same, followed by the bytes and operations it read.
fn disk_use(cgroup: &Path) -> io::Result<[u64; 4]> {
    let stat = fs::read_to_string(cgroup.join("io.stat"))?;
    let largest = |key: &str| {
        stat.split_whitespace()
            .filter_map(|field| field.strip_prefix(key)?.parse::<u64>().ok())
            .max()
            .unwrap_or(0)
    };
    Ok(["wbytes=", "wios=", "rbytes=", "rios="].map(largest))
}

// A save that ran out of time still shows how fast the disk was. In less than
// this, much of what it wrote can still be in memory.
const MIN_FAILED_SAMPLE: Duration = Duration::from_secs(10);

fn reached_rate(
    write: DiskLimit,
    before: (u64, u64),
    after: (u64, u64),
    elapsed: Duration,
) -> Option<u64> {
    if elapsed < MIN_FAILED_SAMPLE {
        return None;
    }
    let mib = after.0.saturating_sub(before.0) / MIB;
    let share = write.sequential_share(mib, after.1.saturating_sub(before.1));
    Some((mib as f64 / (elapsed.as_secs_f64() * share)) as u64)
}

// Before 1.14.2, Firecracker wrote a Diff image at the wrong offsets when the last
// pages of one memory slot were untouched and another slot followed (#5705). x86
// guests get a second slot above 3 GiB. Lifting this needs its own tests.
const MAX_DIFF_MEMORY_MIB: u32 = 3072;

// How a capture saves guest memory.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Capture {
    Full,
    // Guest RAM started as anonymous memory in this process. Skipped pages
    // were never touched and read as zero.
    Fresh,
    // Guest RAM is a private mapping of the image this process woke from.
    // Skipped pages are unchanged and already in a copy of that image.
    OnBase,
    // The node copies guest memory itself, so a request can stop it at any point.
    Copy,
}

// What a capture on a base writes: pages the guest changed, pages it only read,
// and at most every stored block of the base that is still in the page cache.
fn on_base_write(anon: u64, file: u64, base_stored: u64) -> u64 {
    anon.saturating_add(file).saturating_add(base_stored)
}

// Whether a partial save can account for every guest page it skips. With no
// swap in use and none allowed, a page that was written is resident.
fn written_memory_is_resident(memory_mib: u32, cgroup: &Path) -> bool {
    let is_zero =
        |name| fs::read_to_string(cgroup.join(name)).is_ok_and(|value| value.trim() == "0");
    memory_mib <= MAX_DIFF_MEMORY_MIB
        && is_zero("memory.swap.max")
        && is_zero("memory.swap.current")
}

// What a save of this sandbox may write per second: its own limit also holds
// for the Firecracker process that saves it.
fn sandbox_write_limit(write_limit: u32, peak: Option<NonZeroU32>) -> u32 {
    peak.map_or(write_limit, |peak| peak.get().min(write_limit))
}

// The save time a request must wait for. The resume allowance also covers the
// fixed cost of syncing the disk and saving the device state.
fn idle_abort_budget(
    image_mib: u64,
    write_limit: u32,
    rates: &SaveRates,
    now: Instant,
) -> Duration {
    let rate = rates.rate(image_mib, now).min(u64::from(write_limit));
    Duration::from_secs(image_mib.div_ceil(rate)) + IDLE_RESUME_ALLOWANCE
}

pub(super) fn sleep_lock_before<'a, T>(
    lock: &'a Mutex<T>,
    deadline: Instant,
    check: impl Fn() -> Result<(), VmmError>,
) -> Result<MutexGuard<'a, T>, VmmError> {
    sleep_lock_in_turn(lock, deadline, || true, check)
}

fn sleep_lock_in_turn<'a, T>(
    lock: &'a Mutex<T>,
    deadline: Instant,
    my_turn: impl Fn() -> bool,
    check: impl Fn() -> Result<(), VmmError>,
) -> Result<MutexGuard<'a, T>, VmmError> {
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(VmmError::SleepBusy);
        }
        check()?;
        if !my_turn() {
            thread::sleep(remaining.min(Duration::from_millis(25)));
            continue;
        }
        match lock.try_lock() {
            Ok(guard) => return Ok(guard),
            Err(TryLockError::Poisoned(error)) => return Err(lock_error(error)),
            Err(TryLockError::WouldBlock) => {
                thread::sleep(remaining.min(Duration::from_millis(25)))
            }
        }
    }
}

const MAX_CAPTURE_PAUSE: Duration = Duration::from_secs(120);
// A sandbox that sleeps without its memory is paused only to record that.
const DISK_ONLY_PAUSE: Duration = Duration::from_secs(5);
// A checkpoint that stays unreadable for this long is treated as lost.
const MAX_UNREADABLE_MS: u64 = 20_000;
// A check that starts this long after the last failure belongs to a separate
// outage. An owner may take minutes to come back and accept the loss.
const MAX_UNREADABLE_GAP_MS: u64 = 300_000;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Unreadable {
    since_ms: u64,
    last_ms: u64,
    lost: bool,
}

impl Unreadable {
    // A lost image stays lost, so a caller can come back later to accept that.
    fn after_failure(previous: Option<Self>, started_ms: u64, now_ms: u64) -> Self {
        match previous {
            Some(seen)
                if seen.lost
                    || started_ms.saturating_sub(seen.last_ms) <= MAX_UNREADABLE_GAP_MS =>
            {
                Self {
                    last_ms: now_ms,
                    lost: seen.lost || now_ms.saturating_sub(seen.since_ms) >= MAX_UNREADABLE_MS,
                    ..seen
                }
            }
            _ => Self {
                since_ms: now_ms,
                last_ms: now_ms,
                lost: false,
            },
        }
    }
}

#[test]
fn only_one_continuous_outage_discards_saved_memory() {
    let fail = |seen, now| Some(Unreadable::after_failure(seen, now, now));
    let lost = |seen: Option<Unreadable>| seen.unwrap().lost;
    let first = fail(None, 1_000);
    assert!(!lost(first));
    assert!(!lost(fail(first, 20_999)));
    let gone = fail(first, 21_000);
    assert!(lost(gone));
    assert!(lost(fail(gone, 3_600_000)));
    // An error an hour later starts a new clock.
    let later = fail(first, 3_600_000);
    assert!(!lost(later));
    assert!(!lost(fail(later, 3_610_000)));
    assert!(lost(fail(later, 3_620_000)));
    // An owner who returns every two minutes, or a check that takes longer
    // than the allowed gap, does not start the clock again.
    assert!(lost(fail(first, 121_000)));
    assert!(lost(Some(Unreadable::after_failure(first, 6_000, 900_000))));
}

const CAPTURE_HEADROOM: Duration = Duration::from_secs(10);

fn capture_pause_budget(image_mib: u64, write_mib_per_sec: u32, read_mib_per_sec: u32) -> Duration {
    // Snapshot write and sync, then one full verification read, with fixed RPC headroom.
    Duration::from_secs(image_mib.div_ceil(u64::from(write_mib_per_sec)))
        + verify_time(image_mib, read_mib_per_sec)
        + CAPTURE_HEADROOM
}

// The longest pause of a capture that leaves out memory the guest never touched.
// In the worst case each touched page is written and read on its own. When that is
// longer than a full save, the estimate for a full save counts, as for a guest that
// touched all its memory.
fn fresh_pause(full: Duration, save_mib: u64, write: DiskLimit, read: DiskLimit) -> Duration {
    let pages = save_mib * (MIB / 4096);
    full.min(write.time(save_mib, pages) + read.time(save_mib, pages) + CAPTURE_HEADROOM)
}

// How long a rollback waits for a save that cannot be stopped.
const ABORT_TIMEOUT: Duration = Duration::from_secs(60);
// Firecracker answers nothing while it saves.
pub(super) const SAVING_PROBE: Duration = Duration::from_millis(250);

// The disk space that a save of all guest memory can use.
pub(super) fn full_image_mib(resources: &pp_profile::Resources) -> u64 {
    u64::from(resources.memory_mb.get()) + STATE_BUDGET_MIB
}

// Lets the next probes of a saving Firecracker fail, on any thread.
#[cfg(test)]
pub(super) static FAIL_SAVE_PROBES: AtomicUsize = AtomicUsize::new(0);

pub(super) fn injected_probe_failure() -> io::Result<()> {
    #[cfg(test)]
    if FAIL_SAVE_PROBES
        .try_update(Ordering::AcqRel, Ordering::Acquire, |left| {
            left.checked_sub(1)
        })
        .is_ok()
    {
        return Err(io::Error::from_raw_os_error(libc::EMFILE));
    }
    Ok(())
}

fn still_saving(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
    )
}

const LEASE_MARGIN: Duration = Duration::from_secs(15);

// How long a guest may stay paused, given the lease time left at the pause.
fn pause_limit(lease: Option<Duration>) -> Duration {
    lease.map_or(MAX_CAPTURE_PAUSE, |left| {
        left.saturating_sub(LEASE_MARGIN).min(MAX_CAPTURE_PAUSE)
    })
}

fn verify_time(image_mib: u64, read_mib_per_sec: u32) -> Duration {
    Duration::from_secs(image_mib.div_ceil(u64::from(read_mib_per_sec)))
}

// A reflink copies one record per piece and cannot be interrupted. Test systems
// needed up to 25 us for each, so this leaves room for a slower disk.
fn reflink_time(pieces: u64) -> Duration {
    Duration::from_micros(100).saturating_mul(pieces.try_into().unwrap_or(u32::MAX))
}

// Devices that take guest memory away or add it. Pages without a device read
// as zero, not as the image.
fn has_memory_device(config: &serde_json::Value) -> bool {
    !config["machine-config"].is_object()
        || !config["balloon"].is_null()
        || !config["memory-hotplug"].is_null()
}

// What a disk allows. Bytes and operations are limited at the same time.
#[derive(Clone, Copy)]
struct DiskLimit {
    mib_per_sec: u32,
    iops: u32,
    assumed_iops: bool,
}

impl DiskLimit {
    // Without a configured limit, assume as many operations for the bandwidth
    // as a default AWS gp3 volume has: 3,000 for 125 MiB/s.
    fn new(mib_per_sec: u32, iops: Option<u32>) -> Self {
        Self {
            mib_per_sec,
            iops: iops.unwrap_or(mib_per_sec.saturating_mul(24)),
            assumed_iops: iops.is_none(),
        }
    }

    // Large transfers take four operations for each MiB.
    fn time(self, mib: u64, small: u64) -> Duration {
        let bytes = mib * 1000 / u64::from(self.mib_per_sec);
        Duration::from_millis(bytes).max(self.operations(mib, small))
    }

    // The least time that a copy may have taken once it has written this much. It
    // runs outside the disk limits of the sandboxes, so what they read and wrote
    // meanwhile counts too. It leaves them a quarter, and takes one at least.
    fn copy_time(self, own: copy::CopyWork, others: (u64, u64)) -> Duration {
        let time = |bytes: u64, operations: f64| {
            let bytes = bytes as f64 / (f64::from(self.mib_per_sec) * MIB as f64);
            bytes.max(operations / f64::from(self.iops))
        };
        let operations = own.runs as f64 + 4.0 * own.bytes as f64 / MIB as f64;
        let alone = time(own.bytes, operations);
        let shared = time(own.bytes + others.0, operations + others.1 as f64);
        Duration::from_secs_f64(shared.clamp(alone / COPY_SHARE, alone * 4.0))
    }

    fn operations(self, mib: u64, small: u64) -> Duration {
        Duration::from_millis((small + 4 * mib) * 1000 / u64::from(self.iops))
    }

    // The part of this save's time that one sequential write would have taken.
    // Without it, scattered writes make the disk look slow. A disk that is
    // slower than its limits still does.
    fn sequential_share(self, mib: u64, pieces: u64) -> f64 {
        let expected = self.time(mib, pieces).as_secs_f64();
        if expected == 0.0 {
            return 1.0;
        }
        self.time(mib, 0).as_secs_f64() / expected
    }
}

// What a repeat sleep has to do, counted while the guest still runs.
#[derive(Clone, Copy, Debug, Default)]
struct RepeatWork {
    save_mib: u64,
    changed_runs: u64,
    changed_blocks: u64,
    stored_mib: u64,
    pieces: u64,
    reflink: Duration,
}

impl RepeatWork {
    // The whole pause, if the page cache holds nothing of the old image.
    fn pause(self, write: DiskLimit, read: DiskLimit) -> Duration {
        let rewritten_mib = (self.changed_blocks * extents::PIECE).div_ceil(MIB);
        self.reflink
            + write.time(self.save_mib, self.changed_runs)
            // Look for zeroes in the whole image. Each change splits a piece.
            + read.time(self.stored_mib, self.pieces + 2 * self.changed_runs)
            // Join the pieces, then compare them with the old image.
            + write.time(rewritten_mib, self.changed_blocks)
            + read.time(rewritten_mib, self.changed_blocks)
            + CAPTURE_HEADROOM
    }

    // How long a request may wait, if writing the bytes takes `save`. A disk
    // that recently was slower than its limits is also slower for operations.
    fn abort(self, save: Duration, write: DiskLimit, slowdown: f64) -> Duration {
        let operations = write
            .operations(self.save_mib, self.changed_runs)
            .mul_f64(slowdown);
        self.reflink + save.max(operations + IDLE_RESUME_ALLOWANCE)
    }
}

#[derive(Clone, Copy, Debug)]
struct CapturePlan {
    capture: Capture,
    save_mib: u64,
    // How long a request may wait for a capture that cannot be interrupted.
    abort: Duration,
    pause: Duration,
}

// The captures to consider, best first. A full capture also puts an image back
// together, so it goes first when the old one has too many pieces.
fn order_plans(
    repeat: CapturePlan,
    full: CapturePlan,
    too_many_pieces: bool,
    recently_too_slow: bool,
) -> Vec<CapturePlan> {
    if recently_too_slow {
        vec![full]
    } else if too_many_pieces || repeat.pause > full.pause {
        vec![full, repeat]
    } else {
        vec![repeat, full]
    }
}

// The first capture that can finish in time. Otherwise, the reason that can change
// comes first: a pause that is too long only counts if nothing else is in the way.
fn choose_plan(
    plans: Vec<CapturePlan>,
    automatic: bool,
    check_lease: impl Fn(Duration) -> Result<(), VmmError>,
) -> Result<CapturePlan, VmmError> {
    let mut refusal = VmmError::SleepUnavailable;
    for plan in plans {
        let fits = check_lease(plan.pause).and_then(|()| {
            if plan.pause > MAX_CAPTURE_PAUSE {
                Err(VmmError::SleepTooSlow { mib: plan.save_mib })
            } else if automatic && plan.abort > IDLE_ABORT_LIMIT {
                Err(VmmError::IdleSleepRefused(IdleSleepRefusal::AbortTooSlow))
            } else {
                Ok(())
            }
        });
        match fits {
            Ok(()) => return Ok(plan),
            Err(error) => {
                if matches!(refusal, VmmError::SleepUnavailable)
                    || !matches!(error, VmmError::SleepTooSlow { .. })
                {
                    refusal = error;
                }
            }
        }
    }
    Err(refusal)
}

// Removing zero blocks only saves space, so it may use at most the time left
// after setting aside a full verification read and half of the headroom. A disk
// that saved slower than its configured limit is expected to read as slowly.
fn zero_scan_deadline(pause_limit: Duration, verify: Duration, save: Duration) -> Duration {
    pause_limit.saturating_sub(verify.max(save) + CAPTURE_HEADROOM / 2)
}

#[cfg(test)]
pub(super) fn checkpoint_test_fault(point: &str) {
    if std::env::var("PP_SLEEP_TEST_FAULT").as_deref() == Ok(point) {
        std::process::exit(72);
    }
}

// Points that only a repeat sleep reaches, after the test's first sleep and wake.
#[cfg(test)]
fn on_base_test_fault(point: &str) {
    if LAST_CAPTURE.with(std::cell::Cell::get) == Some(Capture::OnBase) {
        checkpoint_test_fault(point);
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Capturing,
    AbortingCapture,
    Asleep,
    Loading,
    Waking,
    Failed,
    Awake,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct Journal {
    pub(super) id: Uuid,
    phase: Phase,
    compatibility: Compatibility,
    memory_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stored_memory_bytes: Option<u64>,
    #[serde(default)]
    pause_ms: u64,
    #[serde(default)]
    mapped_mib: u64,
    #[serde(default)]
    original_disk_mib: Option<u64>,
    state_bytes: u64,
    boot: u64,
    asleep_until_ms: u64,
    #[serde(default)]
    parked_at_ms: Option<u64>,
    #[serde(default)]
    digests: Option<[String; 2]>,
    lease: Option<SleepLease>,
    #[serde(default)]
    cold_attempts: u8,
    #[serde(default)]
    retry_cold_at_ms: u64,
    // The authenticated paused loader may be resumed after a node restart.
    // Older Waking journals retain their conservative recovery behavior.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    resume_checkpoint: bool,
    #[serde(default, skip_serializing_if = "guest_wake_attempts_zero")]
    guest_wake_attempts: u8,
    #[serde(default)]
    cold_boot: Option<u64>,
    #[serde(
        default,
        deserialize_with = "on_wake::read_saved",
        skip_serializing_if = "Option::is_none"
    )]
    on_wake: Option<on_wake::SavedCommand>,
    // The sandbox sleeps without its memory by choice, so nobody has to accept
    // the loss again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    memory_dropped: bool,
    // While this is set, the files here do not count and no VM may start from them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    away: Option<crate::SleepAway>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
struct SleepLease {
    lease: VmLease,
    window: leases::LeaseWindow,
    boot_ms: u64,
}

impl SleepLease {
    fn can_pause(self, pause: Duration) -> bool {
        !self.due(Uuid::nil(), Uuid::nil()) && self.remaining() > pause.saturating_add(LEASE_MARGIN)
    }

    fn remaining(self) -> Duration {
        let boot = leases::boot_millis().unwrap_or(u64::MAX);
        let wall = crate::unix_millis().unwrap_or(u64::MAX);
        Duration::from_millis(
            self.boot_ms
                .saturating_sub(boot)
                .min(self.lease.expires_at_ms.saturating_sub(wall)),
        )
    }

    fn due(self, boot: Uuid, captured_boot: Uuid) -> bool {
        let now = crate::unix_millis().unwrap_or(u64::MAX);
        now < self.window.wall_ms
            || now >= self.lease.expires_at_ms
            || (boot == captured_boot && leases::boot_millis().unwrap_or(u64::MAX) >= self.boot_ms)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct Compatibility {
    boot_id: Uuid,
    host_kernel: String,
    vmm: SnapshotMetadata,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    executable: Option<FileStamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    checkpoint_format: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    guest_protocol: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cpu_signature: Option<String>,
    firecracker: FileStamp,
    guest_kernel: FileStamp,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct FileStamp {
    dev: u64,
    inode: u64,
    size: u64,
    changed: (i64, i64),
}

impl Compatibility {
    fn current(
        boot_id: Uuid,
        metadata: &SnapshotMetadata,
        firecracker: &Path,
        root: &Path,
        checkpoint_format: Option<u32>,
        guest_protocol: u32,
    ) -> io::Result<Self> {
        Ok(Self {
            boot_id,
            host_kernel: fs::read_to_string("/proc/sys/kernel/osrelease")?
                .trim()
                .into(),
            vmm: metadata.clone(),
            executable: checkpoint_format
                .is_none()
                .then(|| FileStamp::read(Path::new("/proc/self/exe")))
                .transpose()?,
            checkpoint_format,
            guest_protocol: checkpoint_format.map(|_| guest_protocol),
            cpu_signature: checkpoint_format.map(|_| cpu_signature()).transpose()?,
            firecracker: FileStamp::read(firecracker)?,
            guest_kernel: FileStamp::read(&root.join(KERNEL))?,
        })
    }
}

// For a sandbox without saved memory. Nothing of it has to match at the next wake.
pub(super) fn disk_compatibility(
    boot_id: Uuid,
    metadata: &SnapshotMetadata,
    firecracker: &Path,
    record: &MachineRecord,
) -> io::Result<Compatibility> {
    Compatibility::current(
        boot_id,
        metadata,
        firecracker,
        &record.root,
        Some(DENSE_CHECKPOINT_FORMAT),
        record.config.image.agent_protocol,
    )
}

fn require_wake_format(compatibility: &Compatibility, guest_protocol: u32) -> Result<(), VmmError> {
    if compatibility.checkpoint_format.is_some_and(|format| {
        !matches!(
            format,
            DENSE_CHECKPOINT_FORMAT | super::SLEEP_CHECKPOINT_FORMAT
        )
    }) || compatibility
        .guest_protocol
        .is_some_and(|protocol| protocol != guest_protocol)
    {
        return Err(VmmError::SleepCheckpointIncompatible);
    }
    Ok(())
}

fn cpu_signature() -> io::Result<String> {
    use sha2::{Digest, Sha256};
    let info = fs::read_to_string("/proc/cpuinfo")?;
    let mut hasher = Sha256::new();
    for (key, value) in info.lines().filter_map(|line| line.split_once(':')) {
        let key = key.trim();
        if matches!(
            key,
            "vendor_id" | "cpu family" | "model" | "stepping" | "microcode" | "flags"
        ) {
            hasher.update(key);
            hasher.update(b":");
            hasher.update(value.trim());
            hasher.update(b"\n");
        }
    }
    Ok(format!("{:x}", hasher.finalize()))
}

impl FileStamp {
    fn read(path: &Path) -> io::Result<Self> {
        let stat = fs::metadata(path)?;
        Ok(Self {
            dev: stat.dev(),
            inode: stat.ino(),
            size: stat.len(),
            changed: (stat.mtime(), stat.mtime_nsec()),
        })
    }
}

// Identifies a set-aside jail whose other records are damaged.
pub(super) fn journal_sandbox(directory: &Path) -> Option<Uuid> {
    read_journal(directory)
        .ok()
        .flatten()
        .map(|journal| journal.id)
        .filter(|id| !id.is_nil())
}

pub(super) fn sleep_journal_readable(directory: &Path) -> bool {
    matches!(read_journal(directory), Ok(Some(_)))
}

// Tests can run without root.
fn journal_owner() -> u32 {
    if cfg!(test) {
        unsafe { libc::geteuid() }
    } else {
        0
    }
}

// The node does not start while a sandbox's records cannot be read, because it
// could otherwise stop a healthy guest or remove its disk. Whoever has to repair
// that needs to know which folder it is.
fn unreadable(directory: &Path, error: io::Error) -> io::Error {
    io::Error::new(
        error.kind(),
        format!(
            "could not recover the sandbox in {}, which keeps its disk: {error}",
            directory.display()
        ),
    )
}

fn startup_journal(directory: &Path) -> io::Result<Option<Journal>> {
    read_journal(directory).map_err(|error| unreadable(&directory.join(JOURNAL), error))
}

fn read_journal(directory: &Path) -> io::Result<Option<Journal>> {
    let path = directory.join(JOURNAL);
    match fs::symlink_metadata(&path) {
        Ok(stat) if stat.is_file() && stat.uid() == journal_owner() && stat.mode() & 0o077 == 0 => {
            decode_journal(fs::read(path))
        }
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid sleep journal permissions",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn decode_journal(bytes: io::Result<Vec<u8>>) -> io::Result<Option<Journal>> {
    serde_json::from_slice(&bytes?)
        .map(Some)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

pub(super) fn reattaches_wake(directory: &Path) -> io::Result<bool> {
    Ok(startup_journal(directory)?
        .is_some_and(|journal| journal.resumes_checkpoint() && journal.lease.is_none()))
}

pub(super) fn has_marker(directory: &Path) -> io::Result<bool> {
    Ok(read_journal(directory)?
        .is_some_and(|journal| !matches!(journal.phase, Phase::Awake | Phase::AbortingCapture)))
}

pub(super) fn save_interrupted(directory: &Path) -> io::Result<bool> {
    Ok(startup_journal(directory)?.is_some_and(|journal| journal.save_interrupted()))
}

// Such a sandbox sleeps, wakes or was being saved. Without a process, startup
// parks it. Its folder holds the only copy of its disk, so only a delete or an
// expiry may remove it, whatever could not be read or written.
pub(super) fn keeps_jail(directory: &Path) -> io::Result<bool> {
    Ok(startup_journal(directory)?.is_some_and(|journal| journal.phase != Phase::Awake))
}

// Whether the guest comes back at startup, if its process still runs.
pub(super) fn returns_at_startup(directory: &Path) -> io::Result<bool> {
    Ok(save_interrupted(directory)? || reattaches_wake(directory)?)
}

// A capture without a lease whose process still runs is not parked: the guest
// comes back, even if a full disk kept its journal as it was.
pub(super) fn parked_at_startup(directory: &Path) -> io::Result<bool> {
    Ok(has_marker(directory)? && !save_interrupted(directory)?)
}

pub(super) fn require_awake_jail(directory: &Path) -> io::Result<()> {
    if has_marker(directory)? {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "VM is fenced by its sleep journal",
        ));
    }
    Ok(())
}

enum CheckpointCall {
    Pause,
    Save { timeout: Duration, partial: bool },
    SaveState(Duration),
    AbortCapture(Duration),
    LoadPaused,
    ResumeConsumed,
    BootDisk,
}

#[cfg(test)]
pub(super) struct SaveTestGate {
    pub(super) entered: std::sync::mpsc::Sender<()>,
    pub(super) release: std::sync::mpsc::Receiver<()>,
}

#[cfg(test)]
type StartupHook = Box<dyn FnOnce(&Firecracker)>;

#[cfg(test)]
type RecoveryHook = Box<dyn FnOnce()>;

#[cfg(test)]
thread_local! {
    pub(super) static PAUSE_SAVE_TEST: std::cell::RefCell<Option<SaveTestGate>> = const { std::cell::RefCell::new(None) };
    pub(super) static PAUSE_COMMIT_TEST: std::cell::RefCell<Option<SaveTestGate>> = const { std::cell::RefCell::new(None) };
    pub(super) static FAIL_IDLE_DIGEST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(super) static STALE_IDLE_REPORT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(super) static FAIL_RECOVERY_WRITE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(super) static FAIL_SLEEP_ABORT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(super) static FAIL_SLEEP_VERIFY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(super) static SLOW_SLEEP_VERIFY: std::cell::Cell<Duration> = const { std::cell::Cell::new(Duration::ZERO) };
    pub(super) static FAIL_SLEEP_SAVE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    // Keeps Firecracker in a save for as long as a disk that cannot keep up.
    pub(super) static FIRECRACKER_SYNCS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(super) static LOSE_SLEEP_SAVE_REPLY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(super) static LAST_CAPTURE: std::cell::Cell<Option<Capture>> = const { std::cell::Cell::new(None) };
    pub(super) static LAST_SAVE_TIMEOUT: std::cell::Cell<Duration> = const { std::cell::Cell::new(Duration::ZERO) };
    pub(super) static SLOW_REFLINK: std::cell::Cell<Option<Duration>> = const { std::cell::Cell::new(None) };
    pub(super) static FILL_REFLINK_DISK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(super) static ADD_BALLOON: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(super) static BEFORE_MARKER_TEST: std::cell::RefCell<Option<SaveTestGate>> = const { std::cell::RefCell::new(None) };
    pub(super) static AFTER_MARKER_TEST: std::cell::RefCell<Option<SaveTestGate>> = const { std::cell::RefCell::new(None) };
    pub(super) static BEFORE_PAUSE_TEST: std::cell::RefCell<Option<SaveTestGate>> = const { std::cell::RefCell::new(None) };
    pub(super) static PAUSE_REFLINK_TEST: std::cell::RefCell<Option<SaveTestGate>> = const { std::cell::RefCell::new(None) };
    pub(super) static CAPTURE_TIME_USED: std::cell::Cell<Duration> = const { std::cell::Cell::new(Duration::ZERO) };
    pub(super) static CHANGE_LOADED_IMAGE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(super) static FILL_SLEEP_DISK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(super) static FAIL_COLD_WAKE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(super) static HOLD_SAVED_SOURCE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(super) static FAIL_WAKE_COMMIT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(super) static EXIT_BEFORE_WAKE_CONSUME: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(super) static FAIL_SLEEP_TEARDOWN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(super) static FAIL_WAKE_NETWORK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(super) static FAIL_WAKE_RESUME: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(super) static EXIT_DURING_WAKE_PROBE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(super) static FAIL_WAKE_FINISH: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(super) static FAIL_WAKE_UPLINK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(super) static BEFORE_ENDING_SAVES: std::cell::RefCell<Option<StartupHook>> = const { std::cell::RefCell::new(None) };
    pub(super) static AFTER_RECOVER: std::cell::RefCell<Option<RecoveryHook>> = const { std::cell::RefCell::new(None) };
    pub(super) static DROP_WAKE_ACK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn reply_interrupted(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset | io::ErrorKind::BrokenPipe
    )
}

// Repeat idempotent state and guest checks after an interrupted response.
// Pause and save requests may have acted and must go through capture rollback.
fn retry_sleep_check<T>(
    timeout: Duration,
    check: impl Fn(Duration) -> io::Result<T>,
) -> io::Result<T> {
    let deadline = Instant::now() + timeout;
    let result = check(timeout);
    let remaining = deadline.saturating_duration_since(Instant::now());
    if result.as_ref().is_err_and(reply_interrupted) && !remaining.is_zero() {
        return check(remaining);
    }
    result
}

fn probe_error(error: io::Error) -> VmmError {
    if reply_interrupted(&error)
        || matches!(
            error.kind(),
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
        )
    {
        VmmError::SleepBusy
    } else {
        driver_error(error)
    }
}

const MAX_GUEST_WAKE_ATTEMPTS: u8 = 3;

fn guest_wake_attempts_zero(attempts: &u8) -> bool {
    *attempts == 0
}

impl Journal {
    fn count_disk_start(&mut self, now: u64) {
        self.cold_attempts = self.cold_attempts.saturating_add(1);
        self.rest_after_disk_start(now);
    }

    fn rest_after_disk_start(&mut self, now: u64) {
        let pause = pause_after_disk_starts(self.cold_attempts).as_millis() as u64;
        self.retry_cold_at_ms = now.saturating_add(pause);
    }

    fn resumes_checkpoint(&self) -> bool {
        self.phase == Phase::Waking && self.resume_checkpoint && self.memory_bytes != 0
    }

    fn save_interrupted(&self) -> bool {
        match self.phase {
            Phase::AbortingCapture => true,
            Phase::Capturing => self.lease.is_none(),
            _ => false,
        }
    }

    // Without a memory image nothing depends on its format, so an older
    // runtime can still start this sandbox from its disk after a rollback.
    fn forget_memory(&mut self) {
        self.memory_bytes = 0;
        self.state_bytes = 0;
        if let Some(format) = &mut self.compatibility.checkpoint_format {
            *format = DENSE_CHECKPOINT_FORMAT;
        }
    }

    fn files_removed(&self) -> bool {
        let away = self.away.as_ref();
        away.is_some_and(|away| away.stage == crate::AwayStage::Removed)
    }

    // Asleep with only its disk. The next wake starts from it.
    fn disk_only(&self) -> bool {
        self.phase == Phase::Asleep && self.memory_bytes == 0 && self.state_bytes == 0
    }

    fn invalidate_backup_epoch(&mut self, now: u64) {
        self.parked_at_ms = Some(now.max(self.parked_at_ms.unwrap_or_default().saturating_add(1)));
    }

    fn cold_boot(&self) -> Option<u64> {
        self.cold_boot.or_else(|| {
            (self.phase == Phase::Awake && self.boot > 1 && self.memory_bytes == 0)
                .then_some(self.boot)
        })
    }

    fn save(&self, directory: &Path) -> io::Result<()> {
        write_json(&directory.join(JOURNAL), self)
    }

    fn refresh_lease(&mut self, directory: &Path) -> io::Result<()> {
        if let Some(current) = &mut self.lease
            && let Some((lease, boot_ms)) =
                retained::saved_lease(directory, self.compatibility.boot_id)?
            && lease.revision > current.lease.revision
        {
            current.lease = lease;
            current.boot_ms = boot_ms;
        }
        Ok(())
    }

    fn memory_storage_bytes(&self) -> u64 {
        if self.memory_bytes == 0 {
            return 0;
        }
        self.stored_memory_bytes.unwrap_or(self.memory_bytes)
    }

    fn storage_mib(&self) -> u64 {
        if self.files_removed() {
            return 0;
        }
        self.memory_storage_bytes().div_ceil(MIB) + self.state_bytes.div_ceil(MIB)
    }
}

#[derive(Clone, Copy)]
enum RemoveCheckpoint {
    // Recovery cleanup. Refused while the journal still offers the checkpoint.
    Incomplete,
    // A committed restore removes the names before the guest can run.
    Consume,
    // Delete, lease or checkpoint expiry, consented loss, or a damaged journal.
    Authorized,
}

fn checkpoint_names_present(root: &Path) -> io::Result<bool> {
    Ok(root.join(SLEEP_MEMORY).try_exists()? && root.join(SLEEP_VMSTATE).try_exists()?)
}

fn discard_files(root: &Path, reason: RemoveCheckpoint) -> io::Result<()> {
    let directory = root.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let permitted = match reason {
        RemoveCheckpoint::Authorized => true,
        RemoveCheckpoint::Consume => {
            read_journal(directory)?.is_some_and(|journal| journal.resumes_checkpoint())
        }
        RemoveCheckpoint::Incomplete if checkpoint_names_present(root)? => {
            match read_journal(directory) {
                Ok(Some(journal)) => {
                    !matches!(journal.phase, Phase::Asleep | Phase::Loading)
                        && !journal.resumes_checkpoint()
                }
                Ok(None) => false,
                Err(error) if error.kind() == io::ErrorKind::InvalidData => false,
                Err(error) => return Err(error),
            }
        }
        RemoveCheckpoint::Incomplete => true,
    };
    if !permitted {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "an intact sleep checkpoint must be preserved",
        ));
    }
    unlink(&root.join(SLEEP_MEMORY))?;
    unlink(&root.join(SLEEP_VMSTATE))?;
    File::open(root)?.sync_all()
}

pub(super) fn awake_disk_reservation(directory: &Path, fallback: u64) -> io::Result<(u64, u64)> {
    Ok(read_journal(directory)?
        .filter(|journal| journal.phase == Phase::Awake || journal.save_interrupted())
        .map_or((fallback, 0), |journal| {
            (
                journal.original_disk_mib.unwrap_or(fallback),
                journal.mapped_mib.max(journal.storage_mib()),
            )
        }))
}

pub(super) fn recover(
    instances: &Path,
    cgroups: &Path,
    boot_id: Uuid,
    excluded_jails: &HashSet<Uuid>,
) -> io::Result<Vec<(MachineRecord, Journal)>> {
    let held = crate::retained_cutover_held();
    let mut cohort = if held {
        cutover::held_cohort()?
    } else {
        restore_quarantines(instances)?;
        HashMap::new()
    };
    let mut parked = Vec::new();
    for (physical, directory) in vm_entries(instances)? {
        if excluded_jails.contains(&physical) {
            continue;
        }
        if held {
            let expected = cohort.remove(&physical);
            match (expected, read_journal(&directory)?) {
                (Some(id), Some(journal))
                    if journal.id == id
                        && journal.phase == Phase::Asleep
                        && !survivor_populated(cgroups, physical)? =>
                {
                    let record = read_json::<MachineRecord>(&directory.join("vm.json"))?;
                    validate_machine_record(&directory, physical, &record)?;
                    if record.owner != Some(MachineOwner::Sandbox(id))
                        || retained::hosted_lease_sandbox(&directory)? != Some(id)
                    {
                        return Err(io::Error::other(format!("held sleeper {id} changed owner")));
                    }
                    parked.push((record, journal));
                }
                (None, None) => {}
                (None, Some(journal)) if journal.phase == Phase::Awake => {}
                _ => {
                    return Err(io::Error::other(format!(
                        "sleep jail {physical} differs from the held cohort"
                    )));
                }
            }
            continue;
        }
        match recover_one(&directory, cgroups, physical, boot_id) {
            Ok(Some(sleeper)) => parked.push(sleeper),
            Ok(None) => {}
            Err(error) if damaged_record(&error) => {
                // Only a proven invalid record can change the recovery path. An
                // I/O error leaves the jail in place for the next startup.
                if survivor_populated(cgroups, physical)? {
                    host::remove_cgroup_at(&cgroups.join(physical.to_string()))?;
                }
                let trusted = discard_jailed_checkpoint(&directory)?;
                if trusted && holds_hosted_disk(&directory)? {
                    // Startup inventories this as an ordinary departed jail.
                    // retain.json remains authoritative for its identity and lease.
                    unlink(&directory.join(JOURNAL))?;
                    File::open(&directory)?.sync_all()?;
                    tracing::warn!(%physical, %error, "retaining hosted disk with invalid sleep journal");
                    continue;
                }
                let quarantine =
                    instances.join(format!("{physical}.quarantined-{}", Uuid::new_v4()));
                fs::rename(&directory, &quarantine)?;
                File::open(instances)?.sync_all()?;
                tracing::error!(%physical, path = %quarantine.display(), %error, "quarantined invalid sleep jail");
            }
            Err(error) => return Err(unreadable(&directory, error)),
        }
    }
    if !cohort.is_empty() {
        return Err(io::Error::other("held sleep jail is missing"));
    }
    Ok(parked)
}

// A guest can die after `recover` found it alive. It parks as well: the API takes
// a sandbox that the node does not list for a deleted one and removes its disk.
/// Keeps the hosted sandboxes that were awake when the machine went down. Their
/// memory is gone and their folders still hold their disks, so each one is
/// recorded as asleep without memory. It keeps its ID, and once its owner may use
/// it here its next request starts it from disk. Nothing starts now.
///
/// Everything else stays in `departed`, which archives it: a lease that ended, a
/// launch that did not finish or was fenced, and a record that does not add up.
pub(super) fn park_after_reboot(
    instances: &Path,
    state: &Path,
    boot_id: Uuid,
    mut taken: HashSet<u16>,
    departed: &mut Vec<Uuid>,
    compatibility: impl Fn(&MachineRecord) -> io::Result<Compatibility>,
) {
    if crate::retained_cutover_held() {
        return;
    }
    departed.retain(|&physical| {
        let directory = instances.join(physical.to_string());
        let parked = (|| {
            let Some((id, earlier, lease, started_ms)) =
                retained::lease_from_earlier_boot(&directory, boot_id)?
            else {
                return Ok(false);
            };
            let record: MachineRecord = read_json(&directory.join("vm.json"))?;
            validate_machine_record(&directory, physical, &record)?;
            if record.owner != Some(MachineOwner::Sandbox(id))
                || !super::placement::launch_stands(state, id)?
                || !taken.insert(record.slot)
            {
                return Ok(false);
            }
            let previous = read_journal(&directory)?.filter(|journal| journal.id == id);
            let window = leases::LeaseWindow::before_reboot(started_ms, lease)?;
            let mut journal = Journal {
                id,
                phase: Phase::Asleep,
                compatibility: compatibility(&record)?,
                memory_bytes: 0,
                stored_memory_bytes: None,
                pause_ms: 0,
                mapped_mib: 0,
                original_disk_mib: Some(
                    previous
                        .as_ref()
                        .and_then(|journal| journal.original_disk_mib)
                        .map_or_else(|| super::adopted_disk_mib(&record), Ok)?,
                ),
                state_bytes: 0,
                boot: previous.as_ref().map_or(1, |journal| journal.boot),
                asleep_until_ms: u64::MAX,
                digests: None,
                parked_at_ms: previous.as_ref().and_then(|journal| journal.parked_at_ms),
                lease: Some(SleepLease {
                    lease,
                    window,
                    boot_ms: 0,
                }),
                cold_attempts: 0,
                retry_cold_at_ms: 0,
                resume_checkpoint: false,
                guest_wake_attempts: 0,
                cold_boot: previous.as_ref().and_then(Journal::cold_boot),
                // The owner sends the current command when it confirms.
                on_wake: None,
                memory_dropped: false,
                away: None,
            };
            // Nobody may start it before the owner is known to still want it here.
            journal.compatibility.boot_id = earlier;
            journal.invalidate_backup_epoch(crate::unix_millis().map_err(io::Error::other)?);
            journal.save(&directory)?;
            tracing::info!(sandbox = %id, "sandbox was awake before the reboot and can start from disk");
            Ok::<_, io::Error>(true)
        })();
        !parked.unwrap_or_else(|error| {
            tracing::warn!(instance = %physical, %error, "could not keep a sandbox ready after the reboot; its disk is archived");
            false
        })
    });
}

pub(super) fn recover_departed(
    instances: &Path,
    cgroups: &Path,
    boot_id: Uuid,
    known: &HashSet<Uuid>,
) -> io::Result<Vec<(MachineRecord, Journal)>> {
    let mut parked = Vec::new();
    if crate::retained_cutover_held() {
        return Ok(parked);
    }
    for (physical, directory) in vm_entries(instances)? {
        if known.contains(&physical) || !keeps_jail(&directory)? {
            continue;
        }
        let sleeper = recover_one(&directory, cgroups, physical, boot_id)?;
        parked.push(sleeper.ok_or_else(|| {
            io::Error::other(format!("sleeping VM {physical} changed during startup"))
        })?);
    }
    Ok(parked)
}

fn discard_jailed_checkpoint(directory: &Path) -> io::Result<bool> {
    let jail = fs::symlink_metadata(directory)?;
    if !jail.is_dir() || jail.uid() != 0 || jail.mode() & 0o022 != 0 {
        return Ok(false);
    }
    let root = directory.join("root");
    match fs::symlink_metadata(&root) {
        // Without a valid journal the image can be neither verified nor loaded.
        Ok(stat) if stat.is_dir() => discard_files(&root, RemoveCheckpoint::Authorized)?,
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    Ok(true)
}

// serde and validation errors carry no OS error code. Filesystem errors do.
fn damaged_record(error: &io::Error) -> bool {
    error.raw_os_error().is_none()
        && matches!(
            error.kind(),
            io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof | io::ErrorKind::Other
        )
}

fn holds_hosted_disk(directory: &Path) -> io::Result<bool> {
    match retained::hosted_lease_sandbox(directory) {
        Ok(owner) => Ok(owner.is_some()),
        Err(error) if damaged_record(&error) => Ok(false),
        Err(error) => Err(error),
    }
}

fn restore_quarantines(instances: &Path) -> io::Result<()> {
    for entry in fs::read_dir(instances)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some((id, suffix)) = name
            .to_str()
            .and_then(|name| name.split_once(".quarantined-"))
        else {
            continue;
        };
        if Uuid::parse_str(id).is_err() || Uuid::parse_str(suffix).is_err() {
            continue;
        }
        // A folder that was already set aside must never stop the node.
        if let Err(error) = restore_quarantine(instances, &entry.path(), &instances.join(id)) {
            tracing::error!(path = %entry.path().display(), %error, "quarantined jail needs recovery");
        }
    }
    Ok(())
}

fn restore_quarantine(instances: &Path, directory: &Path, original: &Path) -> io::Result<()> {
    if !discard_jailed_checkpoint(directory)? || !holds_hosted_disk(directory)? {
        return Ok(());
    }
    if original.try_exists()? {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "quarantined disk conflicts with an existing jail",
        ));
    }
    unlink(&directory.join(JOURNAL))?;
    File::open(directory)?.sync_all()?;
    fs::rename(directory, original)?;
    File::open(instances)?.sync_all()
}

impl Phase {
    // A failed sleep or disk start needs a new backup of the writable disk.
    // Loading and Asleep still hold the disk that was backed up.
    fn guest_may_have_written(self) -> bool {
        matches!(
            self,
            Self::Capturing | Self::AbortingCapture | Self::Waking | Self::Awake
        )
    }
}

fn checkpoint_phase_after_departure(phase: Phase) -> Option<Phase> {
    match phase {
        Phase::Awake => None,
        Phase::Asleep | Phase::Loading => Some(Phase::Asleep),
        // Waking has already consumed the checkpoint before the VM can run.
        Phase::Capturing | Phase::AbortingCapture | Phase::Waking | Phase::Failed => {
            Some(Phase::Failed)
        }
    }
}

fn recover_one(
    directory: &Path,
    cgroups: &Path,
    physical: Uuid,
    boot_id: Uuid,
) -> io::Result<Option<(MachineRecord, Journal)>> {
    let Some(mut journal) = read_journal(directory)? else {
        return Ok(None);
    };
    if checkpoint_phase_after_departure(journal.phase).is_none() {
        // The live lease and any later renewal already reside in retain.json.
        return Ok(None);
    }
    let record: MachineRecord = read_json(&directory.join("vm.json")).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            io::Error::new(io::ErrorKind::InvalidData, "sleep jail is missing vm.json")
        } else {
            error
        }
    })?;
    validate_machine_record(directory, physical, &record)?;
    if record.owner != Some(MachineOwner::Sandbox(journal.id))
        || journal.id.is_nil()
        || retained::hosted_lease_sandbox(directory)? != journal.lease.map(|_| journal.id)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "sleep journal does not match VM ownership",
        ));
    }
    let live = survivor_populated(cgroups, physical)?;
    if live
        && journal.resumes_checkpoint()
        && journal.lease.is_none()
        && journal.compatibility.boot_id == boot_id
    {
        // Startup still verifies process identity, network and firewall before
        // it can finish waking. Hosted compute has a separate owner watchdog.
        return Ok(None);
    }
    if live
        && matches!(journal.phase, Phase::Capturing | Phase::AbortingCapture)
        && journal.lease.is_none()
        && journal.compatibility.boot_id == boot_id
        && let Ok(peer) = probe_saving_survivor(&record, cgroups)
        && matches!(peer.state.as_str(), "Running" | "Paused" | socket::BUSY)
    {
        // Let startup prove the recovered network before admitting or resuming
        // the peer. While it still saves, its files stay: removing one waits for
        // the write. Otherwise their space comes back first, since on a full disk
        // nothing can be written. The guest's memory is in its process, and
        // neither phase ever offers these files as a checkpoint.
        let saved = (|| {
            if peer.state != socket::BUSY {
                discard_files(&record.root, RemoveCheckpoint::Incomplete)?;
                #[cfg(test)]
                checkpoint_test_fault("recovery_freed");
            }
            journal.phase = Phase::AbortingCapture;
            journal.forget_memory();
            journal.save(directory)
        })();
        // The next step tries again. One sandbox must not stop the others.
        if let Err(error) = saved {
            tracing::warn!(%physical, %error, "could not record an interrupted sleep yet");
        }
        return Ok(None);
    }
    if live {
        host::remove_cgroup_at(&cgroups.join(physical.to_string()))?;
    }
    let mut candidate = journal.clone();
    match normalize_departed_journal(directory, &record.root, &mut candidate) {
        Ok(()) => Ok(Some((record, candidate))),
        Err(error) => {
            // The original marker still fences both the disk and any spent
            // image. Admit the stopped jail and retry recovery before waking it.
            tracing::warn!(%physical, %error, "sleep journal recovery will retry");
            Ok(Some((record, journal)))
        }
    }
}

fn normalize_departed_journal(
    directory: &Path,
    root: &Path,
    journal: &mut Journal,
) -> io::Result<()> {
    match checkpoint_phase_after_departure(journal.phase) {
        Some(Phase::Asleep) if journal.phase == Phase::Loading => {
            journal.phase = Phase::Asleep;
        }
        Some(Phase::Failed) if journal.resumes_checkpoint() && checkpoint_names_present(root)? => {
            // A loader cannot run with either checkpoint name present.
            journal.phase = Phase::Asleep;
            journal.resume_checkpoint = false;
            journal.guest_wake_attempts = 0;
        }
        Some(Phase::Failed) if journal.phase != Phase::Failed => {
            discard_files(root, RemoveCheckpoint::Incomplete)?;
            if journal.phase.guest_may_have_written() {
                journal.invalidate_backup_epoch(crate::unix_millis().map_err(io::Error::other)?);
            }
            journal.phase = Phase::Failed;
            journal.resume_checkpoint = false;
            journal.forget_memory();
        }
        _ => return Ok(()),
    }
    #[cfg(test)]
    if FAIL_RECOVERY_WRITE.with(std::cell::Cell::get) {
        return Err(io::Error::from_raw_os_error(libc::ENOSPC));
    }
    journal.save(directory)
}

impl Machine {
    fn saving_state(&self, timeout: Duration) -> io::Result<String> {
        injected_probe_failure()?;
        self.state(CreateCheck::default(), timeout)
    }

    pub(super) fn require_unparked(&self) -> io::Result<()> {
        if self.sleep_state().is_some() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "VM is changing power state or sleeping",
            ));
        }
        require_awake_jail(&self.directory)
    }

    fn checkpoint_api(&self, call: CheckpointCall, check: CreateCheck<'_>) -> io::Result<()> {
        let timeout = match call {
            CheckpointCall::Save { timeout, .. }
            | CheckpointCall::SaveState(timeout)
            | CheckpointCall::AbortCapture(timeout) => timeout,
            _ => Duration::from_secs(30),
        };
        let journal = read_journal(&self.directory)?.ok_or(io::ErrorKind::InvalidData)?;
        let state_only = matches!(call, CheckpointCall::SaveState(_));
        let sync = false;
        #[cfg(test)]
        let sync = sync || FIRECRACKER_SYNCS.with(std::cell::Cell::get);
        let (method, path, body) = match (call, journal.phase) {
            (CheckpointCall::Pause, Phase::Capturing) => {
                ("PATCH", "/vm", json!({"state":"Paused"}))
            }
            (CheckpointCall::Save { partial, .. }, Phase::Capturing) => (
                "PUT",
                "/snapshot/create",
                json!({
                    "snapshot_type":if partial { "Diff" } else { "Full" },
                    "snapshot_path":format!("/{SLEEP_VMSTATE}"),
                    "mem_file_path":format!("/{SLEEP_MEMORY}"),
                    // Firecracker would hand all memory to the disk in one piece.
                    "sync_snapshot_files":sync,
                }),
            ),
            // Firecracker writes and syncs the state before it opens the memory
            // file. A directory makes it stop there.
            (CheckpointCall::SaveState(_), Phase::Capturing) => (
                "PUT",
                "/snapshot/create",
                json!({
                    "snapshot_type":"Full",
                    "snapshot_path":format!("/{SLEEP_VMSTATE}"),
                    "mem_file_path":"/",
                }),
            ),
            (CheckpointCall::AbortCapture(_), Phase::Capturing) => {
                ("PATCH", "/vm", json!({"state":"Resumed"}))
            }
            (CheckpointCall::LoadPaused, Phase::Loading) => (
                "PUT",
                "/snapshot/load",
                json!({
                    "snapshot_path":format!("/{SLEEP_VMSTATE}"),
                    "mem_backend":{"backend_type":"File","backend_path":format!("/{SLEEP_MEMORY}")},
                    "resume_vm":false,
                }),
            ),
            (CheckpointCall::ResumeConsumed, Phase::Waking) => {
                for name in [SLEEP_MEMORY, SLEEP_VMSTATE] {
                    match fs::symlink_metadata(self.root().join(name)) {
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                        Err(error) => return Err(error),
                        Ok(_) => {
                            return Err(io::Error::other("sleep checkpoint name still exists"));
                        }
                    }
                }
                ("PATCH", "/vm", json!({"state":"Resumed"}))
            }
            (CheckpointCall::BootDisk, Phase::Waking)
                if journal.memory_bytes == 0 && journal.state_bytes == 0 =>
            {
                ("PUT", "/actions", json!({"action_type":"InstanceStart"}))
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "invalid sleep checkpoint transition",
                ));
            }
        };
        let result = self.raw_api_with_timeout(method, path, body, check, timeout);
        #[cfg(test)]
        let result =
            if path == "/snapshot/create" && LOSE_SLEEP_SAVE_REPLY.with(std::cell::Cell::get) {
                result.and_then(|_| {
                    Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "injected truncated Firecracker socket response",
                    ))
                })
            } else {
                result
            };
        let result = if state_only {
            only_state_saved(result)
        } else {
            result
        };
        result
            .inspect_err(|error| {
                tracing::warn!(sandbox = %journal.id, phase = ?journal.phase, method, path,
                kind = ?error.kind(), %error, "Firecracker checkpoint request failed");
            })
            .map(drop)
    }

    #[cfg(test)]
    pub(super) fn resume_consumed_checkpoint(&self) -> io::Result<()> {
        self.checkpoint_api(CheckpointCall::ResumeConsumed, CreateCheck::default())
    }

    pub(super) fn sleep_capture_cancelled(&self) -> bool {
        self.sleep_demand.load(Ordering::Acquire) == REQUESTED
    }

    pub(super) fn sleep_capture_committed(&self) -> io::Result<bool> {
        Ok(self.sleep_demand.load(Ordering::Acquire) == COMMITTING
            && read_journal(&self.directory)?.is_some_and(|journal| journal.phase == Phase::Asleep))
    }

    pub(super) fn sleep_verifying(&self) -> bool {
        self.sleep_demand.load(Ordering::Acquire) == VERIFYING
    }

    pub(super) fn sleep_state(&self) -> Option<SleepState> {
        match self.sleep_phase.load(Ordering::Acquire) {
            1 => Some(SleepState::Sleeping),
            2 => Some(SleepState::Asleep),
            3 => Some(SleepState::Waking),
            4 => Some(SleepState::Failed),
            _ => None,
        }
    }

    pub(super) fn set_sleep_state(&self, state: Option<SleepState>) {
        let value = match state {
            None | Some(SleepState::Awake) => 0,
            Some(SleepState::Sleeping) => 1,
            Some(SleepState::Asleep) => 2,
            Some(SleepState::Waking) => 3,
            Some(SleepState::Failed) => 4,
        };
        self.sleep_phase.store(value, Ordering::Release);
    }

    pub(super) fn signal_sleep_demand(&self) {
        let _ = self.sleep_demand.compare_exchange(
            CAPTURING,
            REQUESTED,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }

    // Saving a snapshot queues a vsock transport reset. The guest handles it
    // after it resumes and drops every connection opened before then, so a
    // command sent too early could be lost. Health checks are safe to repeat.
    fn settle_guest_connections(&self) {
        const REPLIES: u32 = 3;
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut replies = 0;
        while replies < REPLIES {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                tracing::warn!(instance = %self.record.id, "guest was slow to answer after its capture was rolled back");
                return;
            }
            let healthy = self.guest(Request::Health, remaining.min(Duration::from_secs(1)), None);
            replies = if healthy.is_ok() { replies + 1 } else { 0 };
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    // Only lifts the sleep block. A request may already have been counted since
    // an earlier call, and clearing it would leave the count negative.
    pub(super) fn admit_guests(&self) {
        let _ = self.guest_operations.compare_exchange(
            BLOCK_GUESTS,
            0,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }

    fn sleep_image_lost(&self, started_ms: u64, now_ms: u64) -> bool {
        let mut unreadable = self
            .sleep_unreadable
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let current = Unreadable::after_failure(*unreadable, started_ms, now_ms);
        *unreadable = Some(current);
        current.lost
    }

    // The next failure belongs to a different image or a different outage.
    fn sleep_image_readable(&self) {
        *self
            .sleep_unreadable
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
    }

    pub(super) fn releases_compute(&self) -> bool {
        matches!(
            self.sleep_state(),
            Some(SleepState::Asleep | SleepState::Failed)
        )
    }

    // The only sender of SleepActivity. A VM reaches Wake only after this
    // succeeds, so a guest that does not advertise sleep receives neither.
    fn sleep_probe(
        &self,
        sync_disks: bool,
        timeout: Duration,
    ) -> io::Result<(SandboxActivity, Option<ActivityUsage>)> {
        let deadline = Instant::now() + timeout;
        let health: pp_guest::HealthReply =
            retry_sleep_check(timeout.min(Duration::from_secs(5)), |remaining| {
                guest(
                    &self.root().join("run/guest.sock"),
                    self.uid(),
                    Request::Health,
                    remaining,
                    None,
                )
                .inspect_err(|error| {
                    tracing::warn!(instance = %self.record.id, phase = "guest_health", %error,
                        "sleep guest check failed");
                })
            })?;
        if !health.supports_sleep() {
            return Err(io::ErrorKind::Unsupported.into());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let reply = retry_sleep_check(remaining, |remaining| {
            self.guest(Request::SleepActivity { sync_disks }, remaining, None)
                .inspect_err(|error| {
                    tracing::warn!(instance = %self.record.id, phase = "guest_activity",
                        sync_disks, %error, "sleep guest check failed");
                })
        })?;
        match reply {
            Reply::SleepActivity {
                background_processes,
                network_may_be_active,
                vmgenid,
                cpu_busy_percent,
                usage,
            } => Ok((
                SandboxActivity {
                    guest_operations: 0,
                    background_processes,
                    network_may_be_active,
                    vmgenid,
                    cpu_busy_percent,
                    changing_state: false,
                },
                usage,
            )),
            _ => Err(io::Error::other("guest sleep activity is unavailable")),
        }
    }

    pub(super) fn mark_anonymous_sleep_memory(&self) {
        // This process started with anonymous RAM and the jailer set
        // memory.swap.max before exec. Every nonresident page must read as
        // zero, and each capture checks the swap limit and use again. Warm
        // clones and reattached processes use Full, because their nonresident
        // pages can contain data. A VM restored from sleep has its base.
        self.anonymous_sleep_memory
            .store(self.record.swap_mib == 0, Ordering::Release);
    }

    pub(super) fn forget_sleep_base(&self) {
        *self
            .sleep_base
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
    }

    fn sleep_base(&self) -> Option<Arc<File>> {
        self.sleep_base
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    // Keep the verified image that the paused loader maps, so the next sleep
    // can start from a copy. Without it the next sleep saves all memory.
    fn keep_sleep_base(&self, verified: &ImageStamp, check: CreateCheck<'_>) {
        let memory_mib = self.record.config.resources.memory_mb.get();
        if memory_mib > MAX_DIFF_MEMORY_MIB || self.record.swap_mib != 0 {
            return;
        }
        let open = || -> io::Result<File> {
            let base = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(self.root().join(SLEEP_MEMORY))?;
            let metadata = base.metadata()?;
            if ImageStamp::of(&metadata) != *verified {
                return Err(io::Error::other("the sleep image was replaced"));
            }
            self.guest_memory(&base)?;
            // Neither device can be added to a running VM.
            let config = self.raw_api("GET", "/vm/config", serde_json::Value::Null, check)?;
            if has_memory_device(&config) {
                return Err(io::Error::other("the guest has a memory device"));
            }
            Ok(base)
        };
        match open() {
            Ok(base) => {
                *self
                    .sleep_base
                    .lock()
                    .unwrap_or_else(|error| error.into_inner()) = Some(Arc::new(base));
            }
            Err(error) => {
                tracing::warn!(instance = %self.record.id, %error, "the next sleep will save all memory");
            }
        }
    }

    // The process cannot be reaped, or its ID reused, while its lock is held.
    fn guest_memory(&self, base: &File) -> io::Result<changed::GuestMemory> {
        let process = self.process.lock().map_err(lock_io_error)?;
        let child = process.as_ref().and_then(|process| process.child.as_ref());
        changed::GuestMemory::open(child.ok_or(io::ErrorKind::NotFound)?.id(), base)
    }

    // Start the new image as a copy of the base. The base itself never changes.
    fn reflink_sleep_base(&self, image: &File) -> io::Result<bool> {
        if let Err(error) = extents::copy_single_blocks(image) {
            tracing::debug!(instance = %self.record.id, %error, "the sleep image can use extra disk space");
        }
        let result = self
            .sleep_base()
            .map_or(Ok(false), |base| host::reflink(&base, image));
        #[cfg(test)]
        let result = if FILL_REFLINK_DISK.with(std::cell::Cell::take) {
            Err(io::Error::from_raw_os_error(libc::ENOSPC))
        } else {
            result
        };
        let full = result.as_ref().is_err_and(|error| {
            matches!(
                error.kind(),
                io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
            )
        });
        if !matches!(result, Ok(true)) && !full {
            self.forget_sleep_base();
        }
        result
    }

    // Every page the guest changed must be in the new image, and nothing else in
    // it may differ from the base. Firecracker chose what to save, so this check
    // uses the kernel's page flags instead. Firecracker handles no device events
    // while paused, so guest memory stays still.
    fn check_changed_pages(
        &self,
        check: &impl Fn() -> Result<(), VmmError>,
    ) -> Result<(), VmmError> {
        let open = || -> io::Result<_> {
            let base = self.sleep_base().ok_or(io::ErrorKind::NotFound)?;
            let image = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(self.root().join(SLEEP_MEMORY))?;
            Ok((self.guest_memory(&base)?, base, image))
        };
        let started = Instant::now();
        let compared = match open() {
            Ok((memory, base, image)) => memory.compare(&base, &image, check)?,
            Err(error) => Err(error),
        };
        match compared {
            Ok(changed::Comparison {
                changed_pages,
                mismatch: None,
            }) => {
                tracing::debug!(instance = %self.record.id, changed_pages,
                    elapsed_ms = started.elapsed().as_millis() as u64, "sleep image holds every changed page");
                return Ok(());
            }
            Ok(changed::Comparison {
                mismatch: Some(offset),
                ..
            }) => tracing::error!(instance = %self.record.id, offset,
                "sleep image has a wrong page; keeping the guest awake and saving all memory from now on"),
            Err(error) if self.exits_soon() => {
                tracing::warn!(instance = %self.record.id, %error,
                    "Firecracker exited before its sleep image was checked; discarding the image");
                return Err(VmmError::SleepBusy);
            }
            Err(error) => tracing::error!(instance = %self.record.id, %error,
                "could not check the sleep image; keeping the guest awake and saving all memory from now on"),
        }
        self.sleep_saves_all_memory.store(true, Ordering::Release);
        Err(VmmError::SleepBusy)
    }

    // A dying process loses its memory shortly before its exit can be seen.
    fn exits_soon(&self) -> bool {
        self.process.lock().is_ok_and(|process| {
            process
                .as_ref()
                .is_none_or(|process| process.wait_exit(1000).unwrap_or(false))
        })
    }

    fn repeat_work(&self, save_mib: u64) -> RepeatWork {
        let Some(base) = self.sleep_base() else {
            return RepeatWork::default();
        };
        // The later comparison refuses a capture whose memory cannot be read.
        let (changed_runs, changed_blocks) = self
            .guest_memory(&base)
            .and_then(|memory| memory.changed_runs())
            .unwrap_or_default();
        // An unknown count is taken as the most pieces a base should have.
        let pieces = extents::pieces(&base).unwrap_or(self.max_sleep_pieces());
        let reflink = reflink_time(pieces);
        #[cfg(test)]
        let reflink = SLOW_REFLINK.with(std::cell::Cell::get).unwrap_or(reflink);
        RepeatWork {
            save_mib,
            changed_runs,
            changed_blocks,
            stored_mib: base
                .metadata()
                .map_or(save_mib, |stat| (stat.blocks() * 512).div_ceil(MIB)),
            pieces,
            reflink,
        }
    }

    fn max_sleep_pieces(&self) -> u64 {
        u64::from(self.record.config.resources.memory_mb.get()) * MIB / extents::PIECE
    }

    fn repeat_was_too_slow(&self) -> bool {
        self.slow_repeat_sleep
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .is_some_and(|at| at.elapsed() < SAVE_RATE_MAX_AGE)
    }

    fn set_repeat_too_slow(&self, at: Option<Instant>) {
        *self
            .slow_repeat_sleep
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = at;
    }

    // How this capture saves memory, and how much it writes.
    fn capture_plan(&self) -> (Capture, u64) {
        let memory_mib = self.record.config.resources.memory_mb.get();
        let cgroup = host::cgroup_root().join(self.record.id.to_string());
        let base = self.sleep_base();
        let capture = if self.sleep_saves_all_memory.load(Ordering::Acquire)
            || !written_memory_is_resident(memory_mib, &cgroup)
        {
            Capture::Full
        } else if self.anonymous_sleep_memory.load(Ordering::Acquire) {
            Capture::Fresh
        } else if base.is_some() {
            Capture::OnBase
        } else {
            Capture::Full
        };
        let write_bytes = || {
            let stat = fs::read_to_string(cgroup.join("memory.stat")).ok()?;
            let anon = host::cgroup_counter(&stat, "anon")?;
            match capture {
                Capture::Full | Capture::Copy => None,
                Capture::Fresh => Some(anon),
                Capture::OnBase => Some(on_base_write(
                    anon,
                    host::cgroup_counter(&stat, "file")?,
                    base.as_ref()?.metadata().ok()?.blocks() * 512,
                )),
            }
        };
        let write_mib = write_bytes().map_or(u64::from(memory_mib), |bytes| {
            bytes.div_ceil(MIB).min(memory_mib.into())
        });
        (capture, write_mib + STATE_BUDGET_MIB)
    }

    // The guest may still run. A reattached process is not a child, but the only
    // one in its cgroup.
    fn memory_to_copy(&self) -> io::Result<copy::PausedMemory> {
        let process = self.process.lock().map_err(lock_io_error)?;
        let process = process.as_ref().ok_or(io::ErrorKind::NotFound)?;
        let pid = match &process.child {
            Some(child) => child.id(),
            None => {
                let cgroup = host::cgroup_root().join(self.record.id.to_string());
                fs::read_to_string(cgroup.join("cgroup.procs"))?
                    .trim()
                    .parse()
                    .map_err(|_| io::Error::other("the sandbox has no single process"))?
            }
        };
        let memory_mib = u64::from(self.record.config.resources.memory_mb.get());
        copy::PausedMemory::open(pid, memory_mib * MIB)
    }

    fn create_sleep_files(&self) -> io::Result<[File; 2]> {
        let root = self.root();
        Ok([
            snapshot_file(&root.join(SLEEP_MEMORY), self.uid())?,
            snapshot_file(&root.join(SLEEP_VMSTATE), self.uid())?,
        ])
    }

    fn save_sleep_files(
        &self,
        [memory, state]: &[File; 2],
        timeout: Duration,
        capture: Capture,
    ) -> io::Result<(u64, u64)> {
        let root = self.root();
        #[cfg(test)]
        if FILL_SLEEP_DISK.with(std::cell::Cell::get) {
            use std::io::Write;
            {
                let mut memory = memory;
                memory.write_all(b"partial memory image")?;
            }
            return Err(io::Error::from_raw_os_error(libc::ENOSPC));
        }
        #[cfg(test)]
        let timeout = if FAIL_SLEEP_SAVE.with(std::cell::Cell::get) {
            timeout.min(Duration::from_millis(1))
        } else {
            timeout
        };
        // The copy has already saved both.
        if capture != Capture::Copy {
            let started = Instant::now();
            let save = || {
                self.checkpoint_api(
                    CheckpointCall::Save {
                        timeout,
                        partial: capture != Capture::Full,
                    },
                    CreateCheck::default(),
                )
            };
            if capture == Capture::OnBase {
                write_out::without_flush_on_close(memory, save)?;
            } else {
                save()?;
            }
            write_out::write_out(memory, || {
                if started.elapsed() > timeout {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                Ok(())
            })?;
        }
        #[cfg(test)]
        if let Some(barrier) = PAUSE_SAVE_TEST.with(|slot| slot.borrow_mut().take()) {
            barrier.entered.send(()).unwrap();
            barrier
                .release
                .recv_timeout(Duration::from_secs(20))
                .unwrap();
        }
        #[cfg(test)]
        if FAIL_SLEEP_SAVE.with(std::cell::Cell::get) {
            return Err(io::ErrorKind::TimedOut.into());
        }
        // Reopen after the API call so we verify the same files that restore will open.
        let memory = seal_snapshot(&root.join(SLEEP_MEMORY), memory, self.uid())?;
        let state = seal_snapshot(&root.join(SLEEP_VMSTATE), state, self.uid())?;
        if memory != u64::from(self.record.config.resources.memory_mb.get()) * MIB
            || state == 0
            || state > STATE_BUDGET_MIB * MIB
        {
            return Err(io::Error::other("invalid sleep snapshot size"));
        }
        let disk = if self.record.config.image.rootfs_sha256.is_some() {
            rootfs::UPPER
        } else {
            rootfs::LEGACY_ROOT
        };
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(root.join(disk))?
            .sync_all()?;
        File::open(root)?.sync_all()?;
        Ok((memory, state))
    }
}

// Only this one answer means that the state file is complete.
fn only_state_saved(answer: io::Result<serde_json::Value>) -> io::Result<serde_json::Value> {
    const EXPECTED: &str = "Cannot perform open on the memory backing file: Is a directory";
    match answer {
        Err(error) if error.to_string().contains(EXPECTED) => Ok(serde_json::Value::Null),
        Err(error) => Err(error),
        Ok(_) => Err(io::Error::other(
            "Firecracker saved memory that it was not given a file for",
        )),
    }
}

const ROLLBACK_PREFIX: &str = ".sleep-rollback-";

// Removes what a save left behind when its node process died. The caller holds the
// lifecycle lock, so no other save uses one. They are small, so a failure can wait.
fn discard_rollbacks(directory: &Path) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name.to_string_lossy().starts_with(ROLLBACK_PREFIX)
            && let Err(error) = fs::remove_file(entry.path())
        {
            tracing::warn!(%error, "could not remove a leftover of an interrupted sleep");
        }
    }
}

fn snapshot_file(path: &Path, uid: u32) -> io::Result<File> {
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    fchown(&file, Some(uid), Some(uid))?;
    Ok(file)
}

fn seal_snapshot(path: &Path, created: &File, uid: u32) -> io::Result<u64> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let actual = file.metadata()?;
    let original = created.metadata()?;
    if !actual.is_file() || actual.dev() != original.dev() || actual.ino() != original.ino() {
        return Err(io::Error::other(
            "Firecracker replaced the sleep snapshot file",
        ));
    }
    if actual.uid() != uid || actual.gid() != uid || actual.mode() & 0o777 != 0o600 {
        return Err(io::Error::other("invalid sleep snapshot permissions"));
    }
    file.sync_all()?;
    Ok(actual.len())
}

#[cfg(test)]
const TEST_LIMIT: GuestLimit = GuestLimit {
    vcpus: 2,
    cpu_percent: SLEEP_CPU_PERCENT,
};

#[cfg(test)]
fn idle_for_sleep(activity: &SandboxActivity, policy: pp_profile::SleepPolicy) -> bool {
    policy.enabled && activity_refusal(activity, None, policy, TEST_LIMIT).is_none()
}

fn idle_attempt_cancelled(attempt: u64, epoch: u64, cancelled: u64) -> bool {
    attempt < epoch || attempt <= cancelled
}

fn idle_report_is_fresh(sampled: Instant, now: Instant) -> bool {
    now.checked_duration_since(sampled)
        .is_some_and(|age| age <= IDLE_PROBE_FRESHNESS)
}

#[derive(Clone, Copy)]
struct GuestLimit {
    vcpus: u16,
    cpu_percent: u8,
}

// Numbers that no real sample can have say nothing about the guest.
fn plausible(usage: &ActivityUsage) -> bool {
    ACTIVITY_SAMPLE_MS.contains(&usage.sample_ms)
        && usage.parts > 0
        && usage.disk_parts <= usage.parts
}

impl GuestLimit {
    fn exceeded(self, busy_percent: u8, usage: Option<ActivityUsage>) -> bool {
        let limit = u64::from(self.cpu_percent);
        if let Some(usage) = usage.filter(plausible) {
            return usage.always_runnable
                || u64::from(usage.cpu_ms) * 100 > limit * u64::from(usage.sample_ms)
                || usage.disk_kib > IDLE_DISK_KIB
                || u16::from(usage.disk_parts) * 2 > u16::from(usage.parts);
        }
        // An older guest reports a share of all its vCPUs, rounded up: 100 if it
        // used a disk at all, and 6 also for work that never gets a CPU. Large
        // guests keep the 5% they were always allowed.
        busy_percent == 100
            || busy_percent == 6
            || (busy_percent > 5 && u64::from(busy_percent) * u64::from(self.vcpus) > limit)
    }
}

// Asks a guest that is only busy for now again. Nothing is held between two
// attempts, so requests reach the guest, and a wake or delete ends the sleep.
// Further attempts get the end of the wait, so a guest that stops answering
// cannot hold up a delete or shutdown for much longer.
fn retry_busy_guest(
    wait: Duration,
    pause: Duration,
    least: Duration,
    mut attempt: impl FnMut(Option<Instant>) -> Result<(), VmmError>,
) -> Result<(), VmmError> {
    let deadline = Instant::now() + wait;
    let mut until = None;
    loop {
        match attempt(until) {
            Err(VmmError::IdleSleepRefused(IdleSleepRefusal::CpuBusy)) => {
                if Instant::now() + pause + least > deadline {
                    return Err(VmmError::IdleSleepRefused(IdleSleepRefusal::CpuBusy));
                }
                thread::sleep(pause);
                until = Some(deadline);
            }
            result => return result,
        }
    }
}

fn probe_timeout(automatic: bool, until: Option<Instant>) -> Duration {
    match until {
        Some(until) => until
            .saturating_duration_since(Instant::now())
            .max(BUSY_GUEST_PROBE),
        None if automatic => Duration::from_secs(5),
        None => PROBE_TIMEOUT,
    }
}

fn activity_refusal(
    activity: &SandboxActivity,
    usage: Option<ActivityUsage>,
    policy: pp_profile::SleepPolicy,
    limit: GuestLimit,
) -> Option<IdleSleepRefusal> {
    use IdleSleepRefusal::*;
    match (
        activity.cpu_busy_percent,
        activity.background_processes,
        activity.network_may_be_active,
    ) {
        _ if activity.guest_operations != 0 || activity.changing_state => Some(Busy),
        (None, _, _) | (_, None, _) | (_, _, None) => Some(ActivityUnknown),
        (Some(cpu), _, _) if limit.exceeded(cpu, usage) => Some(CpuBusy),
        (_, Some(count), _) if count > 0 && !policy.allow_background => Some(Background),
        (_, _, Some(true)) if !policy.allow_connections => Some(Connections),
        _ => None,
    }
}

#[cfg(test)]
pub(super) fn image_pieces_for_test(image: &File) -> u64 {
    extents::pieces(image).unwrap()
}

/// Offers the file at the sleep image's path to an awake VM as its base.
#[cfg(test)]
pub(super) fn keep_sleep_base_for_test(vm: &Machine) {
    let stamp = ImageStamp::read(&vm.root().join(SLEEP_MEMORY)).unwrap();
    vm.keep_sleep_base(&stamp, CreateCheck::default());
}

/// Bytes this image shares with no other file, and all bytes of its data.
#[cfg(test)]
pub(super) fn image_bytes_for_test(image: &File) -> (u64, u64) {
    let (unshared, _) = extents::unshared_bytes(image).unwrap().unwrap();
    let digest = extents::digest(image, &|| Ok(()), &std::convert::identity);
    (unshared, digest.unwrap().1)
}

#[cfg(test)]
pub(super) fn write_format_one_for_test(vm: &Machine) {
    let mut journal = read_journal(&vm.directory).unwrap().unwrap();
    assert_eq!(
        journal.compatibility.checkpoint_format,
        Some(super::SLEEP_CHECKPOINT_FORMAT)
    );
    journal.compatibility.checkpoint_format = Some(DENSE_CHECKPOINT_FORMAT);
    journal.stored_memory_bytes = None;
    journal.digests = Some(snapshot_digests(vm.root(), false).unwrap());
    journal.save(&vm.directory).unwrap();
}

#[cfg(test)]
fn snapshot_digests(root: &Path, sparse: bool) -> io::Result<[String; 2]> {
    snapshot_digests_checked(root, sparse, || Ok(()), std::convert::identity)
        .map(|(digests, _)| digests)
}

fn snapshot_digests_checked<E>(
    root: &Path,
    sparse: bool,
    check: impl Fn() -> Result<(), E>,
    map_error: impl Fn(io::Error) -> E,
) -> Result<([String; 2], u64), E> {
    use sha2::{Digest, Sha256};
    let mut buffer = vec![0; extents::BUFFER];
    let mut hash = |name, sparse| -> Result<(String, u64), E> {
        let mut file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(root.join(name))
            .map_err(&map_error)?;
        if sparse {
            return extents::digest(&file, &check, &map_error);
        }
        let mut digest = Sha256::new();
        let mut bytes_read = 0;
        loop {
            check()?;
            let bytes = file.read(&mut buffer).map_err(&map_error)?;
            if bytes == 0 {
                break;
            }
            digest.update(&buffer[..bytes]);
            bytes_read += bytes as u64;
        }
        Ok((format!("{:x}", digest.finalize()), bytes_read))
    };
    let (memory, bytes_read) = hash(SLEEP_MEMORY, sparse)?;
    Ok(([memory, hash(SLEEP_VMSTATE, false)?.0], bytes_read))
}

#[derive(PartialEq, Eq)]
struct ImageStamp {
    metadata: FileStamp,
    ctime: (i64, i64),
}

impl ImageStamp {
    fn pair(root: &Path) -> io::Result<[Self; 2]> {
        Ok([
            Self::read(&root.join(SLEEP_MEMORY))?,
            Self::read(&root.join(SLEEP_VMSTATE))?,
        ])
    }

    fn read(path: &Path) -> io::Result<Self> {
        Ok(Self::of(&fs::symlink_metadata(path)?))
    }

    fn of(stat: &fs::Metadata) -> Self {
        Self {
            metadata: FileStamp {
                dev: stat.dev(),
                inode: stat.ino(),
                size: stat.len(),
                changed: (stat.mtime(), stat.mtime_nsec()),
            },
            ctime: (stat.ctime(), stat.ctime_nsec()),
        }
    }
}

pub(super) struct VerifiedImage {
    stamps: [ImageStamp; 2],
    digests: [String; 2],
    sparse: bool,
    valid: bool,
}

fn verified_snapshot(
    root: &Path,
    cache: &Mutex<Option<VerifiedImage>>,
    digests: Option<&[String; 2]>,
    sparse: bool,
) -> io::Result<bool> {
    let Some(digests) = digests else {
        return Ok(false);
    };
    let stamps = ImageStamp::pair(root)?;
    let mut cached = cache.lock().map_err(lock_io_error)?;
    if let Some(cached) = cached.as_ref()
        && cached.stamps == stamps
        && &cached.digests == digests
        && cached.sparse == sparse
    {
        return Ok(cached.valid);
    }
    let (actual, bytes_read) =
        snapshot_digests_checked(root, sparse, || Ok(()), std::convert::identity)?;
    let valid = &actual == digests;
    tracing::debug!(
        memory_verify_bytes = bytes_read,
        valid,
        "verified sleep image"
    );
    if stamps != ImageStamp::pair(root)? {
        return Ok(false);
    }
    *cached = Some(VerifiedImage {
        stamps,
        digests: digests.clone(),
        sparse,
        valid,
    });
    Ok(valid)
}

/// After this many quick tries the pauses get long.
const QUICK_DISK_STARTS: u8 = 3;

/// How long a hosted sandbox rests after `attempts` failed starts from disk. It is
/// never given up: a busy server can be too slow for a while.
fn pause_after_disk_starts(attempts: u8) -> Duration {
    Duration::from_secs(match attempts {
        0 => 0,
        1 => 1,
        2 => 2,
        3 => 60,
        4 => 2 * 60,
        5 => 5 * 60,
        _ => 15 * 60,
    })
}

/// Whether a wake from disk starts the count again, or an error while the sandbox rests.
fn reset_cold_retry(
    attempts: u8,
    retry_at: u64,
    now: u64,
    management: bool,
) -> Result<bool, VmmError> {
    let resting = attempts >= QUICK_DISK_STARTS;
    if resting && management {
        return Ok(true);
    }
    // A pause cannot be longer than the last one that was set. If it is, the clock
    // was set back.
    let left = Duration::from_millis(retry_at.saturating_sub(now));
    if left.is_zero() || left > pause_after_disk_starts(attempts) {
        return Ok(false);
    }
    Err(if resting {
        VmmError::DiskStartResting { left }
    } else {
        VmmError::SleepBusy
    })
}

/// Hands out the wake slots in the order in which sandboxes first asked.
/// Callers ask again until they get one, so nothing waits here with a lock held.
#[derive(Default)]
pub(super) struct WakeQueue {
    pub(super) active: usize,
    pub(super) waiting: VecDeque<(Uuid, Instant)>,
}

impl WakeQueue {
    const SLOTS: usize = 2;
    // A caller that stopped asking does not hold up the others.
    const STILL_ASKING: Duration = Duration::from_millis(500);
    // It keeps its place for a while, in case its next try is on the way.
    const KEEP_PLACE: Duration = Duration::from_secs(5);

    fn claim(&mut self, id: Uuid, now: Instant) -> bool {
        self.waiting
            .retain(|(_, asked)| now.saturating_duration_since(*asked) < Self::KEEP_PLACE);
        let ahead = self
            .waiting
            .iter()
            .take_while(|(waiting, _)| *waiting != id)
            .filter(|(_, asked)| Self::asking(*asked, now))
            .count();
        if ahead < Self::SLOTS.saturating_sub(self.active) {
            self.waiting.retain(|(waiting, _)| *waiting != id);
            self.active += 1;
            return true;
        }
        match self.waiting.iter_mut().find(|(waiting, _)| *waiting == id) {
            Some((_, asked)) => *asked = now,
            None => self.waiting.push_back((id, now)),
        }
        false
    }

    fn asking(asked: Instant, now: Instant) -> bool {
        now.saturating_duration_since(asked) < Self::STILL_ASKING
    }

    fn busy(&self, now: Instant) -> bool {
        self.active > 0
            || self
                .waiting
                .iter()
                .any(|(_, asked)| Self::asking(*asked, now))
    }
}

struct WakeSlot<'a>(&'a Mutex<WakeQueue>);

impl<'a> WakeSlot<'a> {
    fn claim(queue: &'a Mutex<WakeQueue>, id: Uuid) -> Option<Self> {
        let claimed = queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .claim(id, Instant::now());
        // Dropping a slot locks the queue, so one exists only after a claim.
        claimed.then(|| Self(queue))
    }
}

impl Drop for WakeSlot<'_> {
    fn drop(&mut self) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active -= 1;
    }
}

/// Requested sleeps waiting to save, oldest first. One image is written at a time.
#[derive(Default)]
pub(super) struct SaveQueue(Mutex<VecDeque<Uuid>>);

impl SaveQueue {
    fn join(&self, instance: Uuid) -> SaveTurn<'_> {
        self.entries().push_back(instance);
        SaveTurn {
            queue: self,
            instance,
        }
    }

    fn is_empty(&self) -> bool {
        self.entries().is_empty()
    }

    fn entries(&self) -> MutexGuard<'_, VecDeque<Uuid>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

struct SaveTurn<'a> {
    queue: &'a SaveQueue,
    instance: Uuid,
}

impl SaveTurn<'_> {
    fn is_next(&self) -> bool {
        self.queue.entries().front() == Some(&self.instance)
    }
}

impl Drop for SaveTurn<'_> {
    fn drop(&mut self) {
        self.queue
            .entries()
            .retain(|instance| *instance != self.instance);
    }
}

fn usable_snapshot(
    vm: &Machine,
    journal: &Journal,
    compatibility: &Compatibility,
) -> io::Result<bool> {
    #[cfg(test)]
    std::thread::sleep(SLOW_SLEEP_VERIFY.with(std::cell::Cell::get));
    #[cfg(test)]
    if FAIL_SLEEP_VERIFY.with(std::cell::Cell::get) {
        return Err(io::ErrorKind::Interrupted.into());
    }
    if journal.phase != Phase::Asleep || &journal.compatibility != compatibility {
        return Ok(false);
    }
    check_snapshot_files(vm.root(), vm.uid(), journal, &vm.verified_sleep_image)
}

fn check_snapshot_files(
    root: &Path,
    uid: u32,
    journal: &Journal,
    cache: &Mutex<Option<VerifiedImage>>,
) -> io::Result<bool> {
    for (name, bytes) in [
        (SLEEP_MEMORY, journal.memory_bytes),
        (SLEEP_VMSTATE, journal.state_bytes),
    ] {
        let stat = match fs::symlink_metadata(root.join(name)) {
            Ok(stat) => stat,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        if bytes == 0
            || !stat.is_file()
            || stat.uid() != uid
            || stat.gid() != uid
            || stat.mode() & 0o777 != 0o600
            || stat.len() != bytes
        {
            return Ok(false);
        }
    }
    verified_snapshot(
        root,
        cache,
        journal.digests.as_ref(),
        journal.compatibility.checkpoint_format == Some(super::SLEEP_CHECKPOINT_FORMAT),
    )
}

impl Firecracker {
    pub(super) fn resume_interrupted_sleeps(&self) -> Result<(), VmmError> {
        #[cfg(test)]
        if let Some(hook) = BEFORE_ENDING_SAVES.with(std::cell::RefCell::take) {
            hook(self);
        }
        if crate::retained_cutover_held() {
            return Ok(());
        }
        let machines = self
            .machines()?
            .iter()
            .map(|(id, vm)| (*id, Arc::clone(vm)))
            .collect::<Vec<_>>();
        for (id, vm) in machines {
            // The guest may be healthy, so an error stops the start, not the guest.
            // The next start sets a damaged journal aside.
            let Some(journal) = startup_journal(&vm.directory).map_err(driver_error)? else {
                continue;
            };
            // A jail without a process was already parked.
            if !journal.save_interrupted() || vm.sleep_state().is_some() {
                continue;
            }
            vm.guest_operations.store(BLOCK_GUESTS, Ordering::Release);
            vm.set_sleep_state(Some(SleepState::Sleeping));
            vm.finishing_save.store(true, Ordering::Release);
            // Firecracker cannot stop the save the last node process began. The
            // guest comes back when it ends, without holding up startup. Any
            // other problem gets another try as well.
            let state = vm.saving_state(SAVING_PROBE);
            if let Err(error) = self.end_interrupted_save(id, &vm, state, false) {
                tracing::error!(sandbox = %id, %error, "could not finish interrupted sleep");
            }
        }
        Ok(())
    }

    // Waits for each save that outlived the last node process on its own thread.
    pub(super) fn finish_saves(self: &Arc<Self>) -> io::Result<()> {
        let saving: Vec<_> = self
            .machines()
            .map_err(io::Error::other)?
            .iter()
            .filter(|(_, vm)| vm.finishing_save.load(Ordering::Acquire))
            .map(|(id, vm)| (*id, Arc::clone(vm)))
            .collect();
        for (id, vm) in saving {
            let node = Arc::downgrade(self);
            thread::Builder::new()
                .name("pp-vmm-save".into())
                .spawn(move || {
                    // As long as the node itself would have waited for it.
                    let deadline = Instant::now() + MAX_CAPTURE_PAUSE + ABORT_TIMEOUT;
                    loop {
                        let state = vm.saving_state(Duration::from_secs(1));
                        let Some(node) = node.upgrade() else { return };
                        let last = Instant::now() >= deadline;
                        let pause = if state.as_ref().is_err_and(still_saving) {
                            Duration::from_millis(100)
                        } else {
                            Duration::from_secs(1)
                        };
                        match node.end_interrupted_save(id, &vm, state, last) {
                            Ok(true) => return,
                            Ok(false) => {}
                            Err(error) => {
                                tracing::error!(sandbox = %id, %error, "could not finish interrupted sleep");
                                return;
                            }
                        }
                        drop(node);
                        thread::sleep(pause);
                    }
                })?;
        }
        Ok(())
    }

    // `state` is what Firecracker answered. Returns whether nothing is left to do.
    // Until the `last` try, a guest whose process lives keeps its memory: the save
    // may go on, the disk may be full, or the node may be short of descriptors.
    pub(super) fn end_interrupted_save(
        &self,
        id: Uuid,
        vm: &Machine,
        state: io::Result<String>,
        last: bool,
    ) -> Result<bool, VmmError> {
        let _lifecycle = vm.lifecycle.lock().map_err(lock_error)?;
        // A delete that came first ended the save, or left the rest to the reaper.
        if !vm.finishing_save.load(Ordering::Acquire) || vm.removing.load(Ordering::Acquire) {
            vm.finishing_save.store(false, Ordering::Release);
            return Ok(true);
        }
        let retry = !last && vm.alive().unwrap_or(true);
        if retry && state.as_ref().is_err_and(still_saving) {
            return Ok(false);
        }
        let mut journal = match read_journal(&vm.directory) {
            Ok(Some(journal)) => journal,
            _ if retry => return Ok(false),
            other => {
                vm.finishing_save.store(false, Ordering::Release);
                other.map_err(driver_error)?;
                return Err(VmmError::Driver("missing sleep journal".into()));
            }
        };
        let result = (|| -> Result<(), VmmError> {
            let running = state.map_err(driver_error)? == "Running";
            // Startup could not set this limit while Firecracker was saving.
            vm.update_internet_rate_limit(self.logical_cpus, CreateCheck::default())
                .map_err(driver_error)?;
            // On a full disk, only the space of these files allows a new journal.
            discard_files(vm.root(), RemoveCheckpoint::Incomplete).map_err(driver_error)?;
            if !running {
                if journal.phase != Phase::AbortingCapture {
                    journal.phase = Phase::AbortingCapture;
                    journal.save(&vm.directory).map_err(driver_error)?;
                }
                vm.resume_locked()?;
                vm.settle_guest_connections();
            }
            journal.phase = Phase::Awake;
            journal.forget_memory();
            journal.save(&vm.directory).map_err(driver_error)?;
            discard_rollbacks(&vm.directory);
            Ok(())
        })();
        if let Err(error) = &result
            && retry
        {
            tracing::warn!(sandbox = %id, %error, "could not resume interrupted sleep yet");
            return Ok(false);
        }
        // From here on the reaper may reclaim a VM that could not resume.
        vm.finishing_save.store(false, Ordering::Release);
        if let Err(error) = result {
            tracing::error!(sandbox = %id, %error, "could not resume interrupted sleep");
            // The journal is awake only once the guest runs. If just syncing its
            // folder failed, stopping that guest would lose its memory, and its
            // disk at the next start.
            if let Ok(Some(saved)) = read_journal(&vm.directory)
                && saved.phase == Phase::Awake
                && vm.alive().unwrap_or(false)
            {
                journal = saved;
            } else if let Err(error) = self.give_up_save(vm, &mut journal) {
                tracing::error!(sandbox = %id, %error, "could not reclaim interrupted sleep");
                return Ok(true);
            } else {
                return Ok(true);
            }
        }
        vm.sleep_image_mib.store(
            journal.mapped_mib.max(journal.storage_mib()),
            Ordering::Release,
        );
        vm.set_sleep_state(None);
        vm.admit_guests();
        tracing::info!(sandbox = %id, "resumed after its interrupted sleep");
        Ok(true)
    }

    pub fn set_sleep_options(&mut self, enabled: bool, reserve_slots: u32) {
        self.sleep_enabled = enabled;
        self.wake_reserve_slots = reserve_slots.min(self.limits.max_sandboxes.get());
    }

    /// Lets automatic sleep copy guest memory itself where a save by Firecracker
    /// would keep a request waiting for too long.
    pub fn set_sleep_copies_memory(&mut self, enabled: bool) {
        self.sleep_copies_memory = enabled;
    }

    pub fn set_sleep_cpu_percent(&mut self, percent: u8) {
        self.sleep_cpu_percent = percent;
    }

    fn sleep_compatibility(
        &self,
        vm: &Machine,
        checkpoint_format: Option<u32>,
    ) -> io::Result<Compatibility> {
        Compatibility::current(
            self.boot_id,
            &self.metadata,
            &self.binary,
            vm.root(),
            checkpoint_format,
            vm.record.config.image.agent_protocol,
        )
    }

    pub(super) fn power(&self, id: Uuid) -> Result<SandboxPower, VmmError> {
        let vm = self.machine(id)?;
        let journal = read_journal(&vm.directory).map_err(driver_error)?;
        Ok(SandboxPower {
            cannot_sleep: None,
            generation: 1,
            boot: journal.as_ref().map_or(1, |journal| journal.boot),
            power: vm.sleep_state().unwrap_or(SleepState::Awake),
            wake_reason: journal.as_ref().and_then(|journal| {
                (journal.cold_boot() == Some(journal.boot)).then(|| {
                    if journal.memory_dropped {
                        "memory_not_kept"
                    } else {
                        "memory_checkpoint_unavailable"
                    }
                    .into()
                })
            }),
            pause_ms: journal.as_ref().map_or(0, |journal| journal.pause_ms),
            snapshot_bytes: journal
                .as_ref()
                .filter(|_| vm.releases_compute())
                .map_or(0, |journal| {
                    journal.memory_storage_bytes() + journal.state_bytes
                }),
            parked_at_ms: journal
                .as_ref()
                .filter(|journal| {
                    vm.releases_compute() && matches!(journal.phase, Phase::Asleep | Phase::Failed)
                })
                .and_then(|journal| journal.parked_at_ms),
            on_wake: journal
                .as_ref()
                .and_then(|journal| vm.on_wake_report(journal)),
            waiting_for_boot_confirmation: journal.is_some_and(|journal| {
                vm.sleep_state().is_some() && journal.compatibility.boot_id != self.boot_id
            }),
        })
    }

    fn check_sleep_enabled(&self, vm: &Machine) -> Result<(), VmmError> {
        if !self.sleep_enabled
            || !cfg!(target_arch = "x86_64")
            || vm.record.config.image.agent_protocol == 0
        {
            return Err(VmmError::SleepUnavailable);
        }
        Ok(())
    }

    fn check_sleep_upgrade(&self, id: Uuid) -> Result<(), VmmError> {
        if crate::retained_cutover_held() {
            return Err(VmmError::SleepBusy);
        }
        self.require_resource_admission(id)?;
        if !self.refill_allowed() {
            return Err(VmmError::InvalidState {
                id,
                operation: "sleep or wake during a runtime upgrade",
            });
        }
        Ok(())
    }

    pub(super) fn get_sleep_activity(&self, id: Uuid) -> Result<SandboxActivity, VmmError> {
        let vm = self.machine(id)?;
        self.check_sleep_enabled(&vm)?;
        let count = vm.guest_operations.load(Ordering::Acquire);
        let lifecycle = vm.lifecycle.try_lock();
        let changing_state = lifecycle.is_err() || vm.sleep_state().is_some();
        let mut result = if count == 0 && !changing_state {
            match vm.sleep_probe(false, PROBE_TIMEOUT) {
                Ok((activity, _)) => activity,
                Err(error) if error.kind() == io::ErrorKind::Unsupported => {
                    return Err(VmmError::SleepUnavailable);
                }
                Err(_) => SandboxActivity {
                    guest_operations: 0,
                    background_processes: None,
                    network_may_be_active: None,
                    vmgenid: false,
                    cpu_busy_percent: None,
                    changing_state,
                },
            }
        } else {
            SandboxActivity {
                guest_operations: 0,
                background_processes: None,
                network_may_be_active: None,
                vmgenid: false,
                cpu_busy_percent: None,
                changing_state,
            }
        };
        let count = vm.guest_operations.load(Ordering::Acquire).max(count);
        result.guest_operations = if count == BLOCK_GUESTS { 0 } else { count };
        Ok(result)
    }

    fn reserve_sleep_disk(&self, vm: &Machine) -> Result<SnapshotSpace, VmmError> {
        let mib = u64::from(vm.record.config.resources.memory_mb.get()) + STATE_BUDGET_MIB;
        let machines = self.machines()?;
        self.check_disk(&machines, mib)?;
        self.snapshot_disk_mib.fetch_add(mib, Ordering::AcqRel);
        Ok(SnapshotSpace {
            reserved: Arc::clone(&self.snapshot_disk_mib),
            mib,
        })
    }

    // Learns the speed of a disk that nothing has measured yet, so that the next
    // attempt can use it. No guest is paused, and the refusal does not wait.
    fn measure_disk(&self, rates: &mut SaveRates, image_mib: u64, peak: Option<NonZeroU32>) {
        let now = Instant::now();
        let limit = self.limits.disk_budget.write_mib_per_sec;
        // A faster disk does not help a sandbox with a lower limit of its own.
        let useful = limit.map(|limit| peak.map_or(limit, |peak| peak.min(limit)));
        if !rates.worth_measuring(useful, image_mib, now) {
            return;
        }
        let limit = limit.map_or(0, |limit| u64::from(limit.get()));
        let space = self.machines().and_then(|machines| {
            self.check_disk(&machines, speed::FILE_MIB)?;
            self.snapshot_disk_mib
                .fetch_add(speed::FILE_MIB, Ordering::AcqRel);
            Ok(SnapshotSpace {
                reserved: Arc::clone(&self.snapshot_disk_mib),
                mib: speed::FILE_MIB,
            })
        });
        let Ok(space) = space else { return };
        rates.measuring_since = Some(now);
        let directory = self.instances();
        let rates = Arc::clone(&self.sleep_writer);
        let measuring = thread::Builder::new()
            .name("pp-vmm-disk-speed".into())
            .spawn(move || {
                let _space = space;
                match speed::measure(&directory) {
                    Ok(measured) => {
                        let speed = measured.min(limit);
                        tracing::info!(measured, limit, "measured the sandbox disk in MiB/s");
                        if let Ok(mut rates) = rates.lock() {
                            rates.measured = Some((Instant::now(), speed));
                        }
                    }
                    Err(error) => tracing::warn!(%error, "could not measure the sandbox disk"),
                }
            });
        if let Err(error) = measuring {
            tracing::warn!(%error, "could not measure the sandbox disk");
        }
    }

    pub(super) fn sleep_now(
        &self,
        id: Uuid,
        policy: pp_profile::SleepPolicy,
    ) -> Result<(), VmmError> {
        // A wake or delete that arrives between two attempts must end the sleep.
        let started = crate::create_clock_us();
        retry_busy_guest(
            BUSY_GUEST_WAIT,
            BUSY_GUEST_PAUSE,
            BUSY_GUEST_PROBE,
            |until| self.park(id, policy, None, started, until),
        )
    }

    pub(super) fn park(
        &self,
        id: Uuid,
        policy: pp_profile::SleepPolicy,
        automatic: Option<crate::IdleSleepAttempt>,
        started: u64,
        until: Option<Instant>,
    ) -> Result<(), VmmError> {
        let vm = self.machine(id)?;
        self.check_sleep_enabled(&vm)?;
        self.check_sleep_upgrade(id)?;
        self.check_idle_capture(&vm, automatic, true)?;
        let _lifecycle = vm.lifecycle.try_lock().map_err(|_| {
            tracing::debug!(name: "sleep_refused", sandbox = %id, reason = "lifecycle_lock", "sleep refused");
            VmmError::SleepBusy
        })?;
        self.check_idle_capture(&vm, automatic, true)?;
        if automatic.is_some() && vm.releases_compute() {
            return Err(VmmError::IdleSleepRefused(IdleSleepRefusal::AlreadyParked));
        }
        if vm.sleep_state() == Some(SleepState::Asleep) {
            return Ok(());
        }
        if !policy.enabled {
            return Err(if automatic.is_some() {
                VmmError::SleepUnavailable
            } else {
                VmmError::SleepBusy
            });
        }
        if vm.sleep_state().is_some()
            || vm.internal.load(Ordering::Acquire)
            || vm.clone_pending.load(Ordering::Acquire)
            || vm.removing.load(Ordering::Acquire)
            || vm.lease_expired.load(Ordering::Acquire)
            || vm.reattached_paused.load(Ordering::Acquire)
            || !vm.alive().map_err(driver_error)?
        {
            return Err(VmmError::InvalidState {
                id,
                operation: "sleep",
            });
        }
        if vm.on_wake_due() {
            tracing::debug!(name: "sleep_refused", sandbox = %id, reason = "on_wake", "sleep refused");
            return Err(VmmError::SleepBusy);
        }
        {
            // Arm the request flag while holding the cancellation watermark
            // so a wait RPC cannot lose its signal before capture starts.
            let cancelled = vm.idle_sleep_cancelled.lock().map_err(lock_error)?;
            if automatic.is_none() && *cancelled >= started {
                tracing::debug!(name: "sleep_refused", sandbox = %id, reason = "request_race", "sleep refused");
                return Err(VmmError::SleepBusy);
            }
            vm.sleep_demand.store(CAPTURING, Ordering::Release);
        }
        if let Err(active) = vm.guest_operations.compare_exchange(
            0,
            BLOCK_GUESTS,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            tracing::debug!(name: "sleep_refused", sandbox = %id, reason = "guest_operation", guest_operations = active, "sleep refused");
            vm.sleep_demand.store(0, Ordering::Release);
            return Err(VmmError::IdleSleepRefused(IdleSleepRefusal::Busy));
        }
        vm.set_sleep_state(Some(SleepState::Sleeping));
        let result = self.park_quiesced(id, &vm, policy, automatic, until);
        let _updates = vm.sleep_lease_updates.lock().map_err(lock_error)?;
        vm.sleep_demand.store(0, Ordering::Release);
        if vm.sleep_state() == Some(SleepState::Sleeping)
            && read_journal(&vm.directory)
                .map_err(driver_error)?
                .is_none_or(|journal| journal.phase == Phase::Awake)
        {
            vm.set_sleep_state(None);
        }
        if vm.sleep_state().is_none() {
            vm.admit_guests();
        }
        result
    }

    fn check_capture_cancelled(
        &self,
        vm: &Machine,
        automatic: Option<crate::IdleSleepAttempt>,
    ) -> Result<(), VmmError> {
        if let Some(attempt) = automatic {
            let epoch = *self.idle_sleep_epoch.lock().map_err(lock_error)?;
            let cancelled = *vm.idle_sleep_cancelled.lock().map_err(lock_error)?;
            if idle_attempt_cancelled(attempt.number, epoch, cancelled)
                || vm.sleep_capture_cancelled()
            {
                return Err(VmmError::IdleSleepRefused(IdleSleepRefusal::Request));
            }
        } else if vm.sleep_capture_cancelled() {
            tracing::debug!(name: "sleep_refused", instance = %vm.record.id, reason = "request_race", "sleep refused");
            return Err(VmmError::SleepBusy);
        }
        Ok(())
    }

    fn wakes_are_due(&self) -> bool {
        self.wake_queue
            .lock()
            .map_or(true, |queue| queue.busy(Instant::now()))
    }

    // Requested sleeps go before automatic ones.
    fn idle_writer(&self) -> Result<MutexGuard<'_, SaveRates>, VmmError> {
        if !self.save_queue.is_empty() {
            return Err(VmmError::SleepBusy);
        }
        self.sleep_writer
            .try_lock()
            .map_err(|_| VmmError::SleepBusy)
    }

    fn check_idle_capture(
        &self,
        vm: &Machine,
        automatic: Option<crate::IdleSleepAttempt>,
        before_pause: bool,
    ) -> Result<(), VmmError> {
        self.check_capture_cancelled(vm, automatic)?;
        if automatic.is_some()
            && ((before_pause && self.wakes_are_due())
                || check_spot_drain().is_err()
                || crate::retained_cutover_held())
        {
            return Err(VmmError::SleepBusy);
        }
        Ok(())
    }

    fn park_quiesced(
        &self,
        id: Uuid,
        vm: &Machine,
        policy: pp_profile::SleepPolicy,
        automatic: Option<crate::IdleSleepAttempt>,
        until: Option<Instant>,
    ) -> Result<(), VmmError> {
        let budget = &self.limits.disk_budget;
        let bandwidth = budget.bandwidth_mib_per_sec.get();
        let image_mib = u64::from(vm.record.config.resources.memory_mb.get()) + STATE_BUDGET_MIB;
        let write_limit = budget
            .write_mib_per_sec
            .map_or(bandwidth, |limit| limit.get());
        let read_limit = budget
            .read_mib_per_sec
            .map_or(bandwidth, |limit| limit.get());
        let peak = budget.sandbox_peak(&vm.record.config.resources);
        let save_limit = sandbox_write_limit(write_limit, peak);
        let full_pause = capture_pause_budget(image_mib, save_limit, read_limit);
        let keep_memory = !vm.sleep_drops_memory.load(Ordering::Acquire);
        if keep_memory && full_pause > MAX_CAPTURE_PAUSE && vm.capture_plan().0 == Capture::Full {
            tracing::debug!(name: "sleep_refused", sandbox = %id, reason = "save_too_slow", image_mib, save_limit, read_limit, "sleep refused");
            return Err(VmmError::SleepTooSlow { mib: image_mib });
        }
        let check_lease = |lease: Option<SleepLease>, pause_budget: Duration| {
            if vm.hosted.load(Ordering::Acquire) != lease.is_some()
                || lease.is_some_and(|lease| !lease.can_pause(pause_budget))
                || automatic
                    .and_then(|attempt| attempt.lease_cutoff_ms)
                    .is_some_and(|cutoff| {
                        crate::unix_millis().map_or(true, |now| {
                            cutoff.saturating_sub(now) <= (pause_budget.as_secs() + 15) * 1000
                        })
                    })
            {
                return Err(if automatic.is_some() {
                    VmmError::IdleSleepRefused(IdleSleepRefusal::Lease)
                } else {
                    VmmError::InvalidState {
                        id,
                        operation: "sleep without a current lease",
                    }
                });
            }
            Ok(())
        };
        let current_lease = || {
            Ok::<_, VmmError>(self.leases.sleep_window(id).map_err(driver_error)?.map(
                |(lease, window, boot_ms)| SleepLease {
                    lease,
                    window,
                    boot_ms,
                },
            ))
        };
        let space_error = |error| match error {
            VmmError::HostCapacity {
                resource: "disk", ..
            } if automatic.is_some() => VmmError::IdleSleepRefused(IdleSleepRefusal::DiskSpace),
            error => error,
        };
        let capture_error = |error: io::Error| match error.kind() {
            io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => {
                let current = self.machines().map_or(0, |machines| {
                    disk_commitment_mib(&machines, &self.snapshot_disk_mib, &self.retained_disk_mib)
                        .try_into()
                        .unwrap_or(u32::MAX)
                });
                space_error(VmmError::HostCapacity {
                    resource: "disk",
                    limit: current,
                    current,
                })
            }
            _ => probe_error(error),
        };
        let storage_error = |error: io::Error| match error.kind() {
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => VmmError::SleepStorageBusy,
            _ => capture_error(error),
        };
        let write = DiskLimit::new(write_limit, budget.write_iops);
        let read = DiskLimit::new(read_limit, budget.read_iops);
        let save = DiskLimit::new(save_limit, budget.write_iops);
        // The abort, lease and pause checks all use the numbers of this plan.
        let plan_capture = |rates: &SaveRates| {
            let lease = current_lease()?;
            let plan = |capture, save_mib| CapturePlan {
                capture,
                save_mib,
                abort: idle_abort_budget(save_mib, save_limit, rates, Instant::now()),
                pause: match capture {
                    Capture::Fresh => fresh_pause(full_pause, save_mib, save, read),
                    _ => full_pause,
                },
            };
            let (capture, save_mib) = vm.capture_plan();
            let mut plans = vec![plan(capture, save_mib)];
            if capture == Capture::OnBase {
                let work = vm.repeat_work(save_mib);
                let bytes = plan(capture, save_mib);
                let repeat = CapturePlan {
                    abort: work.abort(
                        bytes.abort,
                        save,
                        rates.slowdown(save, save_mib, Instant::now()),
                    ),
                    pause: work.pause(save, read),
                    ..bytes
                };
                let full = plan(Capture::Full, image_mib);
                tracing::debug!(instance = %vm.record.id, ?work, ?repeat, ?full, "compared captures");
                plans = order_plans(
                    repeat,
                    full,
                    work.pieces > vm.max_sleep_pieces(),
                    vm.repeat_was_too_slow(),
                );
            }
            choose_plan(plans, automatic.is_some(), |pause| {
                check_lease(lease, pause)
            })
        };
        // As for other saves, only a configured limit counts as the disk's speed.
        let copy_limit = DiskLimit {
            mib_per_sec: budget.write_mib_per_sec.map_or_else(
                || save.mib_per_sec.min(INITIAL_SAVE_MIB_PER_SEC as u32),
                |_| save.mib_per_sec,
            ),
            ..save
        };
        // Firecracker would keep a request waiting for too long, so let the node
        // copy the memory. It can stop at once.
        let plan_copy = |rates: &SaveRates| {
            let (work, from_file) = vm
                .memory_to_copy()
                .and_then(|memory| Ok((memory.work()?, memory.is_from_a_file())))
                .inspect_err(|error| {
                    tracing::warn!(sandbox = %id, %error, "guest memory cannot be copied");
                })
                .ok()?;
            let limit = DiskLimit {
                mib_per_sec: rates.slowed(copy_limit.mib_per_sec, Instant::now()),
                ..copy_limit
            };
            // The comparison reads the image, which is then cached for the digest. Guest
            // memory is only read from the disk if it came from a file. A copy that takes
            // longer all the same stops when its time is up.
            let save_mib = work.bytes.div_ceil(MIB) + STATE_BUDGET_MIB;
            let reads = verify_time(save_mib, read_limit) * if from_file { 2 } else { 1 };
            Some(CapturePlan {
                capture: Capture::Copy,
                save_mib,
                abort: IDLE_RESUME_ALLOWANCE,
                pause: limit.copy_time(work, (0, 0)) + reads + CAPTURE_HEADROOM,
            })
        };
        let too_slow = |error: &VmmError| {
            matches!(
                error,
                VmmError::IdleSleepRefused(IdleSleepRefusal::AbortTooSlow)
            )
        };
        let plan_capture = |rates: &SaveRates| {
            plan_capture(rates).or_else(|error| {
                if too_slow(&error)
                    && self.sleep_copies_memory
                    && let Some(copy) = plan_copy(rates)
                {
                    let lease = current_lease()?;
                    return choose_plan(vec![copy], true, |pause| check_lease(lease, pause));
                }
                Err(error)
            })
        };
        let plan_capture = |rates: &mut SaveRates| {
            plan_capture(rates).map_err(|error| {
                if automatic.is_some()
                    && let Some(later) = rates.after_slow_time(Instant::now())
                    && plan_capture(&later).is_ok()
                {
                    return VmmError::IdleSleepRefused(IdleSleepRefusal::DiskSlow);
                }
                if too_slow(&error) {
                    self.measure_disk(rates, image_mib, peak);
                }
                error
            })
        };
        if automatic.is_some() && keep_memory {
            self.check_idle_capture(vm, automatic, true)?;
            let mut writer = self.idle_writer()?;
            plan_capture(&mut writer)?;
            // Sleep frees memory for other sandboxes, which also need a disk.
            // Leave room for one more of this size.
            let room = image_mib + disk_mib(&vm.record.config.resources);
            self.check_disk(&*self.machines()?, room)
                .map_err(space_error)?;
        }
        let timeout = || probe_timeout(automatic.is_some(), until);
        if retry_sleep_check(timeout().min(Duration::from_secs(3)), |remaining| {
            vm.state(CreateCheck::default(), remaining)
                .inspect_err(|error| {
                    tracing::warn!(sandbox = %id, phase = "preflight", method = "GET", path = "/",
                        %error, "Firecracker checkpoint request failed");
                })
        })
        .map_err(probe_error)?
            != "Running"
        {
            return Err(VmmError::InvalidState {
                id,
                operation: "sleep",
            });
        }
        let probe = |sync, timeout| {
            vm.sleep_probe(sync, timeout).map_err(|error| {
                if error.kind() == io::ErrorKind::Unsupported {
                    VmmError::SleepUnavailable
                } else if automatic.is_some() {
                    VmmError::IdleSleepRefused(IdleSleepRefusal::ActivityUnknown)
                } else {
                    probe_error(error)
                }
            })
        };
        let limit = GuestLimit {
            vcpus: vm.record.config.resources.vcpu.get(),
            cpu_percent: self.sleep_cpu_percent,
        };
        let check_activity = |sync_disks, timeout| {
            let (activity, usage) = probe(sync_disks, timeout)?;
            if let Some(reason) = activity_refusal(&activity, usage, policy, limit) {
                tracing::debug!(name: "sleep_refused", sandbox = %id, ?reason, sync_disks,
                    cpu_busy_percent = ?activity.cpu_busy_percent, ?usage, background_processes = ?activity.background_processes,
                    connections = ?activity.network_may_be_active, "sleep refused");
                if automatic.is_none() {
                    tracing::info!(sandbox = %id, reason = reason.as_str(),
                        cpu_busy_percent = ?activity.cpu_busy_percent, ?usage,
                        "a requested sleep found the sandbox in use");
                }
                // An explicit sleep tries again after `CpuBusy`.
                return Err(VmmError::IdleSleepRefused(reason));
            }
            Ok(())
        };
        check_activity(false, timeout())?;
        // Flush before taking the host-wide writer so a slow probe can be bypassed.
        self.check_idle_capture(vm, automatic, true)?;
        check_activity(true, timeout())?;
        let mut sampled = Instant::now();
        #[cfg(test)]
        if STALE_IDLE_REPORT.with(std::cell::Cell::get) {
            sampled -= 2 * IDLE_PROBE_FRESHNESS;
        }
        self.check_idle_capture(vm, automatic, true)?;
        // Without an image to write, there is nothing to wait for.
        let mut writer = if !keep_memory {
            None
        } else if automatic.is_some() {
            Some(self.idle_writer()?)
        } else {
            let turn = self.save_queue.join(vm.record.id);
            let deadline = Instant::now() + SLEEP_OPERATION_WAIT;
            let writer = sleep_lock_in_turn(
                &self.sleep_writer,
                deadline,
                || turn.is_next(),
                || self.check_idle_capture(vm, automatic, true),
            )
            .map_err(|error| match error {
                // Other sandboxes are still saving. This one is not in use.
                VmmError::SleepBusy if Instant::now() >= deadline => VmmError::SleepStorageBusy,
                error => error,
            })?;
            Some(writer)
        };
        let CapturePlan {
            capture: planned,
            save_mib,
            pause: pause_budget,
            ..
        } = match &mut writer {
            Some(writer) => plan_capture(writer)?,
            None => CapturePlan {
                capture: Capture::Fresh,
                save_mib: 0,
                abort: Duration::ZERO,
                pause: DISK_ONLY_PAUSE,
            },
        };
        let _disk = keep_memory
            .then(|| self.reserve_sleep_disk(vm).map_err(space_error))
            .transpose()?;
        let compatibility = self
            .sleep_compatibility(vm, Some(DENSE_CHECKPOINT_FORMAT))
            .map_err(driver_error)?;
        let lease = current_lease()?;
        check_lease(lease, pause_budget)?;
        let previous = read_journal(&vm.directory).map_err(driver_error)?;
        let boot = previous.as_ref().map_or(1, |journal| journal.boot);
        let mapped_mib = previous
            .as_ref()
            .map_or(0, |journal| journal.mapped_mib.max(journal.storage_mib()));
        #[cfg(test)]
        if let Some(gate) = BEFORE_MARKER_TEST.with(|slot| slot.borrow_mut().take()) {
            gate.entered.send(()).unwrap();
            gate.release.recv_timeout(Duration::from_secs(20)).unwrap();
        }
        // Waiting for the writer can take long, so an order looks again. This is the last
        // refusal that may say the sandbox is in use: nothing has been written yet.
        if automatic.is_none() {
            check_activity(true, Duration::from_secs(5))?;
            sampled = Instant::now();
        }
        let now = crate::unix_millis()?;
        let mut journal = Journal {
            id,
            phase: Phase::Capturing,
            compatibility,
            memory_bytes: 0,
            stored_memory_bytes: None,
            pause_ms: 0,
            mapped_mib,
            original_disk_mib: Some(vm.reserved_disk_mib.load(Ordering::Acquire)),
            state_bytes: 0,
            boot,
            // Only saved memory expires.
            asleep_until_ms: if keep_memory {
                now.saturating_add(u64::from(policy.max_sleep_seconds.get()) * 1000)
            } else {
                u64::MAX
            },
            digests: None,
            parked_at_ms: previous.as_ref().and_then(|journal| journal.parked_at_ms),
            lease,
            cold_attempts: 0,
            retry_cold_at_ms: 0,
            resume_checkpoint: false,
            guest_wake_attempts: 0,
            cold_boot: previous.as_ref().and_then(Journal::cold_boot),
            on_wake: vm.command_for_sleep(previous.as_ref())?,
            memory_dropped: !keep_memory,
            away: None,
        };
        // Reserve a synced awake record before pausing. Replacing the marker
        // during rollback must not require writing a new file on a full volume.
        let mut awake = journal.clone();
        awake.phase = Phase::Awake;
        awake.memory_dropped = false;
        discard_rollbacks(&vm.directory);
        let rollback = tempfile::Builder::new()
            .prefix(ROLLBACK_PREFIX)
            .tempfile_in(&vm.directory)
            .map_err(capture_error)?;
        serde_json::to_writer(rollback.as_file(), &awake)
            .map_err(io::Error::from)
            .map_err(capture_error)?;
        rollback.as_file().sync_all().map_err(capture_error)?;
        journal.save(&vm.directory).map_err(capture_error)?;
        let mut paused_since = None;
        let mut committed_lease = None;
        let capture = (|| {
            #[cfg(test)]
            if let Some(gate) = AFTER_MARKER_TEST.with(|slot| slot.borrow_mut().take()) {
                gate.entered.send(()).unwrap();
                gate.release.recv_timeout(Duration::from_secs(20)).unwrap();
            }
            // Automatic capture keeps all guest calls outside the writer. If
            // journal I/O delayed us, discard the report rather than pausing.
            if !idle_report_is_fresh(sampled, Instant::now()) {
                if automatic.is_some() {
                    return Err(VmmError::IdleSleepRefused(
                        IdleSleepRefusal::ActivityUnknown,
                    ));
                }
                check_activity(true, Duration::from_secs(5)).map_err(|error| match error {
                    // The save has begun, so this is no longer a plain refusal.
                    VmmError::IdleSleepRefused(_) => VmmError::SleepBusy,
                    error => error,
                })?;
            }
            self.check_idle_capture(vm, automatic, true)?;
            self.check_sleep_upgrade(id)?;
            check_lease(lease, pause_budget)?;
            let cutoff = automatic
                .and_then(|attempt| attempt.lease_cutoff_ms)
                .map(|cutoff| {
                    let now = crate::unix_millis().unwrap_or(u64::MAX);
                    Duration::from_millis(cutoff.saturating_sub(now))
                });
            let lease_left = lease
                .map(|lease| lease.remaining())
                .into_iter()
                .chain(cutoff)
                .min();
            // The budget decides whether to start. A slower disk may then use
            // more time, up to what the lease leaves.
            let pause_limit = pause_limit(lease_left);
            #[cfg(test)]
            if let Some(gate) = BEFORE_PAUSE_TEST.with(|slot| slot.borrow_mut().take()) {
                gate.entered.send(()).unwrap();
                gate.release.recv_timeout(Duration::from_secs(20)).unwrap();
            }
            paused_since = Some(Instant::now());
            vm.checkpoint_api(CheckpointCall::Pause, CreateCheck::default())
                .map_err(capture_error)?;
            #[cfg(test)]
            checkpoint_test_fault("paused");
            discard_files(vm.root(), RemoveCheckpoint::Incomplete).map_err(capture_error)?;
            let paused_for = || {
                let elapsed = paused_since.map_or(Duration::ZERO, |start| start.elapsed());
                #[cfg(test)]
                let elapsed = elapsed + CAPTURE_TIME_USED.with(std::cell::Cell::get);
                elapsed
            };
            let check_pause = || {
                if paused_for() > pause_limit {
                    return Err(VmmError::SleepStorageBusy);
                }
                Ok(())
            };
            if let Some(writer) = &mut writer {
                // The plan can also be a full capture where a smaller one is possible.
                let (possible, now_mib) = vm.capture_plan();
                let mut capture = if possible == planned || planned == Capture::Copy {
                    planned
                } else {
                    Capture::Full
                };
                let files = vm.create_sleep_files().map_err(storage_error)?;
                if capture == Capture::OnBase
                    && !vm.reflink_sleep_base(&files[0]).map_err(storage_error)?
                {
                    capture = Capture::Full;
                }
                if automatic.is_some() && capture != planned {
                    // The abort budget did not allow for a full save.
                    return Err(VmmError::SleepBusy);
                }
                // The guest ran on after the plan was made. Let it go on if what must
                // be saved by now can no longer finish in time.
                let pause = match capture {
                    Capture::Full => full_pause,
                    Capture::Fresh => fresh_pause(full_pause, now_mib, save, read),
                    Capture::OnBase => vm.repeat_work(now_mib).pause(save, read),
                    // It stops by itself when its time is up.
                    Capture::Copy => pause_budget,
                };
                if pause > pause_budget.max(pause_limit) {
                    return Err(VmmError::SleepBusy);
                }
                #[cfg(test)]
                LAST_CAPTURE.with(|value| value.set(Some(capture)));
                #[cfg(test)]
                on_base_test_fault("reflinked");
                #[cfg(test)]
                if let Some(gate) = PAUSE_REFLINK_TEST.with(|slot| slot.borrow_mut().take()) {
                    gate.entered.send(()).unwrap();
                    gate.release.recv_timeout(Duration::from_secs(20)).unwrap();
                }
                let check = || {
                    check_pause()?;
                    self.check_capture_cancelled(vm, automatic)
                };
                if capture == Capture::Copy {
                    let mut written = copy::CopyWork::default();
                    let started = Instant::now();
                    vm.checkpoint_api(
                        CheckpointCall::SaveState(ABORT_TIMEOUT.min(pause_limit)),
                        CreateCheck::default(),
                    )
                    .map_err(storage_error)?;
                    #[cfg(test)]
                    checkpoint_test_fault("state_saved");
                    check()?;
                    let memory = vm.memory_to_copy().map_err(storage_error)?;
                    let used = || disk_use(&host::cgroup_root()).unwrap_or_default();
                    let before = used();
                    let others = std::cell::Cell::new((Instant::now(), (0, 0)));
                    let pace = |work| {
                        let (at, mut known) = others.get();
                        if at.elapsed() > Duration::from_millis(100) {
                            let now = used();
                            let since = |index: usize| now[index].saturating_sub(before[index]);
                            known = (since(0) + since(2), since(1) + since(3));
                            others.set((Instant::now(), known));
                        }
                        copy_limit.copy_time(work, known)
                    };
                    memory
                        .copy(
                            &files[0],
                            (image_mib - STATE_BUDGET_MIB) * MIB,
                            &mut written,
                            &pace,
                            &check,
                            &storage_error,
                        )
                        .inspect_err(|error| {
                            if matches!(error, VmmError::SleepStorageBusy) {
                                let mib = written.bytes / MIB;
                                let reached = mib as f64 / started.elapsed().as_secs_f64().max(1.0);
                                writer.failed(save_mib, Some(reached as u64), Instant::now());
                            }
                        })?;
                    writer.copied(copy_limit, write_limit, written, started.elapsed());
                    #[cfg(test)]
                    checkpoint_test_fault("copied");
                }
                // Copying the base says nothing about the speed of the disk.
                let saving = Instant::now();
                let cgroup = host::cgroup_root().join(vm.record.id.to_string());
                let written_before = disk_writes(&cgroup);
                let paused = paused_since.map_or(Duration::ZERO, |start| saving - start);
                // Firecracker finishes a save that times out, and the guest stays
                // paused until then. So a slow disk may use all the time there is.
                let timeout = pause_limit.saturating_sub(paused);
                #[cfg(test)]
                LAST_SAVE_TIMEOUT.with(|value| value.set(timeout));
                (journal.memory_bytes, journal.state_bytes) = vm
                    .save_sleep_files(&files, timeout, capture)
                    .inspect_err(|error| {
                        if !matches!(
                            error.kind(),
                            io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
                        ) {
                            let mib = if capture == Capture::Full {
                                image_mib
                            } else {
                                save_mib
                            };
                            let reached = written_before
                                .ok()
                                .filter(|_| still_saving(error))
                                .zip(disk_writes(&cgroup).ok())
                                .and_then(|(before, after)| {
                                    reached_rate(write, before, after, saving.elapsed())
                                });
                            writer.ran_out_of_time(
                                save_limit,
                                write_limit,
                                mib,
                                reached,
                                Instant::now(),
                            );
                        }
                    })
                    .map_err(storage_error)?;
                let saved = Instant::now();
                #[cfg(test)]
                on_base_test_fault("diffed");
                let memory = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(vm.root().join(SLEEP_MEMORY))
                    .map_err(storage_error)?;
                // Blocks shared with the base were not written by this save.
                let written = match capture {
                    Capture::Full => Some((journal.memory_bytes, 0)),
                    Capture::Fresh => {
                        Some((memory.metadata().map_err(storage_error)?.blocks() * 512, 0))
                    }
                    Capture::OnBase => extents::unshared_bytes(&memory).map_err(storage_error)?,
                    // It kept to a limit of its own, and was counted above.
                    Capture::Copy => None,
                };
                // A save that a request interrupts still measured the disk.
                if let Some((written, pieces)) = written {
                    let mib = (written + journal.state_bytes).div_ceil(MIB);
                    let elapsed = saved.duration_since(saving);
                    writer.saved(
                        save_limit,
                        write_limit,
                        mib,
                        elapsed,
                        write.sequential_share(mib, pieces),
                        saved,
                    );
                }
                // Pages moved to swap during the save would be missing from it.
                if matches!(capture, Capture::Fresh | Capture::OnBase)
                    && vm.capture_plan().0 != capture
                {
                    return Err(VmmError::SleepBusy);
                }
                self.check_idle_capture(vm, automatic, false)?;
                #[cfg(test)]
                if FAIL_IDLE_DIGEST.with(std::cell::Cell::get) {
                    return Err(VmmError::Driver(
                        "digest must not start after cancellation".into(),
                    ));
                }
                let scan_deadline = zero_scan_deadline(
                    pause_limit,
                    verify_time(image_mib, read_limit),
                    saved.duration_since(saving),
                );
                // The copy has left out zeroes already.
                let out_of_time = || capture == Capture::Copy || paused_for() >= scan_deadline;
                // The next sleep can copy this image, and would add to its pieces.
                // Short holes in a copy would do the same.
                let shortest_hole = if capture == Capture::OnBase {
                    extents::PIECE
                } else {
                    1
                };
                let scanning = Instant::now();
                let capture_bytes = extents::remove_zero_blocks(
                    &memory,
                    journal.memory_bytes,
                    shortest_hole,
                    &out_of_time,
                    &check,
                    &storage_error,
                )?;
                if capture == Capture::Copy {
                    let guest = vm.memory_to_copy().map_err(storage_error)?;
                    if let Some(offset) = guest.difference(&memory, &check, &storage_error)? {
                        tracing::error!(sandbox = %id, offset,
                            "sleep image has a wrong page; keeping the guest awake");
                        return Err(VmmError::SleepBusy);
                    }
                    #[cfg(test)]
                    checkpoint_test_fault("copy_compared");
                }
                let mut joined_bytes = 0;
                if capture == Capture::OnBase {
                    // Leave time to compare what is rewritten, and for the digest. It
                    // reads the image again, which can take as long as the scan did.
                    let deadline = zero_scan_deadline(
                        pause_limit,
                        verify_time(image_mib, read_limit),
                        scanning.elapsed(),
                    );
                    let out_of_time = |written: u64| {
                        paused_for() + verify_time(written.div_ceil(MIB), read_limit) >= deadline
                    };
                    joined_bytes = extents::join_pieces(
                        &memory,
                        journal.memory_bytes,
                        &out_of_time,
                        &check,
                        &storage_error,
                    )?;
                    #[cfg(test)]
                    on_base_test_fault("joined");
                    vm.check_changed_pages(&check)?;
                    #[cfg(test)]
                    on_base_test_fault("compared");
                }
                let sparse = capture_bytes.is_some();
                let allocated_bytes = memory.metadata().map_err(storage_error)?.blocks() * 512;
                if sparse {
                    journal.stored_memory_bytes = Some(allocated_bytes);
                    journal.compatibility.checkpoint_format = Some(super::SLEEP_CHECKPOINT_FORMAT);
                }
                let capture_bytes = match capture {
                    Capture::Full => journal.memory_bytes,
                    Capture::Fresh | Capture::Copy => capture_bytes.unwrap_or(allocated_bytes),
                    Capture::OnBase => written.map_or(allocated_bytes, |(bytes, _)| bytes),
                };
                let (digests, bytes_read) =
                    snapshot_digests_checked(vm.root(), sparse, check, storage_error)?;
                journal.digests = Some(digests);
                tracing::debug!(
                    ?capture,
                    memory_capture_bytes = capture_bytes,
                    memory_joined_bytes = joined_bytes,
                    memory_storage_bytes = journal.memory_storage_bytes(),
                    memory_verify_bytes = bytes_read,
                    "captured sleep image"
                );
                #[cfg(test)]
                checkpoint_test_fault("sparsified");
                #[cfg(test)]
                on_base_test_fault("base_sparsified");
            }
            check_pause()?;
            self.check_idle_capture(vm, automatic, false)?;
            self.check_sleep_upgrade(id)?;
            if vm.lease_expired.load(Ordering::Acquire) {
                return Err(VmmError::InvalidState {
                    id,
                    operation: "sleep after lease expiry",
                });
            }
            journal.invalidate_backup_epoch(crate::unix_millis()?);
            #[cfg(test)]
            if let Some(barrier) = PAUSE_COMMIT_TEST.with(|slot| slot.borrow_mut().take()) {
                // Long enough to compare a few GiB of memory with a file on a slow disk.
                barrier.entered.send(()).unwrap();
                barrier
                    .release
                    .recv_timeout(Duration::from_secs(120))
                    .unwrap();
            }
            let lease_guard = vm.sleep_lease_updates.lock().map_err(lock_error)?;
            // Serialize cancellation with the commit decision. This also covers
            // requests whose cancellation RPC arrived before the capture RPC.
            let idle_fence = if let Some(attempt) = automatic {
                let epoch = self.idle_sleep_epoch.lock().map_err(lock_error)?;
                let cancelled = vm.idle_sleep_cancelled.lock().map_err(lock_error)?;
                if idle_attempt_cancelled(attempt.number, *epoch, *cancelled) {
                    return Err(VmmError::IdleSleepRefused(IdleSleepRefusal::Request));
                }
                Some((epoch, cancelled))
            } else {
                None
            };
            vm.sleep_demand
                .compare_exchange(CAPTURING, COMMITTING, Ordering::AcqRel, Ordering::Acquire)
                .map_err(|state| {
                    if automatic.is_some() && state == REQUESTED {
                        VmmError::IdleSleepRefused(IdleSleepRefusal::Request)
                    } else {
                        VmmError::SleepBusy
                    }
                })?;
            drop(idle_fence);
            committed_lease = Some(lease_guard);
            Ok(())
        })();
        let capture_failed = |error: VmmError| {
            if automatic.is_some() {
                tracing::warn!(sandbox = %id, %error, "automatic sleep failed after pausing");
                VmmError::IdleSleepRefused(IdleSleepRefusal::CaptureFailed)
            } else {
                error
            }
        };
        if let Err(error) = capture {
            // Repeating the same capture would only pause the guest again.
            if planned == Capture::OnBase && matches!(error, VmmError::SleepStorageBusy) {
                vm.set_repeat_too_slow(Some(Instant::now()));
            }
            self.abort_sleep_capture(vm, &mut journal, paused_since.is_some(), rollback)
                .map_err(|error| capture_failed(driver_error(error)))?;
            return Err(
                if paused_since.is_some()
                    && !matches!(
                        error,
                        VmmError::IdleSleepRefused(
                            IdleSleepRefusal::Request | IdleSleepRefusal::DiskSpace
                        )
                    )
                {
                    capture_failed(error)
                } else {
                    error
                },
            );
        }
        // Commit the complete, synced checkpoint before terminating its source.
        journal.phase = Phase::Asleep;
        journal.pause_ms = paused_since
            .expect("complete capture paused the VM")
            .elapsed()
            .as_millis() as u64;
        let saved = journal.save(&vm.directory);
        #[cfg(test)]
        let saved = if std::env::var("PP_SLEEP_TEST_FAULT").as_deref() == Ok("commit_abort") {
            // The journal was renamed, but syncing its directory failed.
            saved.and(Err(io::ErrorKind::Other.into()))
        } else {
            saved
        };
        drop(committed_lease);
        if let Err(error) = saved {
            self.abort_sleep_capture(vm, &mut journal, true, rollback)
                .map_err(|error| capture_failed(driver_error(error)))?;
            let error = capture_error(error);
            return Err(
                if matches!(
                    error,
                    VmmError::IdleSleepRefused(IdleSleepRefusal::DiskSpace)
                ) {
                    error
                } else {
                    capture_failed(error)
                },
            );
        }
        #[cfg(test)]
        checkpoint_test_fault("saved");
        #[cfg(test)]
        on_base_test_fault("base_committed");
        vm.sleep_image_readable();
        vm.set_repeat_too_slow(None);
        // Until the source exits, it can still pin the previous unlinked
        // image in addition to the newly committed one.
        vm.sleep_image_mib.store(
            journal.storage_mib().saturating_add(journal.mapped_mib),
            Ordering::Release,
        );
        #[cfg(test)]
        if HOLD_SAVED_SOURCE.with(std::cell::Cell::get) {
            return Err(capture_failed(VmmError::Driver(
                "injected sleep teardown failure".into(),
            )));
        }
        self.release_sleep_compute(vm)
            .map_err(|error| capture_failed(driver_error(error)))?;
        vm.sleep_image_mib
            .store(journal.storage_mib(), Ordering::Release);
        self.leases.remove(id);
        vm.set_sleep_state(Some(SleepState::Asleep));
        Ok(())
    }

    fn abort_sleep_capture(
        &self,
        vm: &Machine,
        journal: &mut Journal,
        pause_sent: bool,
        rollback: tempfile::NamedTempFile,
    ) -> io::Result<()> {
        if journal.phase != Phase::Capturing {
            journal.phase = Phase::Capturing;
            // As in the first capture marker, an older runtime can still start
            // this sandbox from its disk.
            journal.compatibility.checkpoint_format = Some(DENSE_CHECKPOINT_FORMAT);
            // A failed commit write usually left the old capture marker in place.
            if !read_journal(&vm.directory)?.is_some_and(|saved| saved.phase == Phase::Capturing) {
                journal.save(&vm.directory)?;
                #[cfg(test)]
                checkpoint_test_fault("commit_abort");
            }
        }
        if pause_sent {
            // Firecracker serializes VMM actions. The first resume waits behind
            // an outstanding save, but cannot hold the lifecycle lock indefinitely.
            #[cfg(test)]
            if FAIL_SLEEP_ABORT.with(std::cell::Cell::get) {
                self.fail_sleep(vm, journal, RemoveCheckpoint::Incomplete)?;
                return Err(io::ErrorKind::TimedOut.into());
            }
            // Giving up loses the guest's memory, so a slow disk gets a minute more.
            let timeout = ABORT_TIMEOUT;
            let deadline = Instant::now() + timeout;
            let result = vm.checkpoint_api(
                CheckpointCall::AbortCapture(timeout),
                CreateCheck::default(),
            );
            if let Err(error) = result {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero()
                    || !retry_sleep_check(remaining.min(Duration::from_secs(3)), |remaining| {
                        vm.state(CreateCheck::default(), remaining)
                            .inspect_err(|error| {
                                tracing::warn!(sandbox = %journal.id, phase = "abort_capture",
                                    method = "GET", path = "/", %error,
                                    "Firecracker checkpoint request failed");
                            })
                    })
                    .as_deref()
                    .is_ok_and(|state| state == "Running")
                {
                    self.fail_sleep(vm, journal, RemoveCheckpoint::Incomplete)?;
                    return Err(error);
                }
            }
        }
        discard_files(vm.root(), RemoveCheckpoint::Incomplete)?;
        let marker = vm.directory.join(JOURNAL);
        unlink(&marker.with_extension("tmp"))?;
        rollback.persist(marker).map_err(|error| error.error)?;
        File::open(&vm.directory)?.sync_all()?;
        if pause_sent {
            vm.settle_guest_connections();
        }
        vm.set_sleep_state(None);
        vm.admit_guests();
        Ok(())
    }

    fn release_sleep_compute(&self, vm: &Machine) -> io::Result<()> {
        vm.terminate()?;
        #[cfg(test)]
        if FAIL_SLEEP_TEARDOWN.with(std::cell::Cell::get) {
            return Err(io::Error::other("injected sandbox network removal failure"));
        }
        if vm.network_started.load(Ordering::Acquire) {
            vm.record.network.remove(&self.host_network)?;
            vm.network_started.store(false, Ordering::Release);
        }
        vm.network_prepared.store(false, Ordering::Release);
        Ok(())
    }

    fn settle_departed_wake(&self, vm: &Machine, journal: &mut Journal) -> io::Result<()> {
        self.release_sleep_compute(vm)?;
        self.leases.remove(journal.id);
        normalize_departed_journal(&vm.directory, vm.root(), journal)?;
        vm.sleep_image_mib
            .store(journal.storage_mib(), Ordering::Release);
        vm.wake_ready.store(false, Ordering::Release);
        vm.set_sleep_state(vm.sleep_state_before_wake(journal));
        Ok(())
    }

    fn fail_sleep(
        &self,
        vm: &Machine,
        journal: &mut Journal,
        reason: RemoveCheckpoint,
    ) -> io::Result<()> {
        let _updates = vm.sleep_lease_updates.lock().map_err(lock_io_error)?;
        self.release_sleep_compute(vm)?;
        self.leases.remove(journal.id);
        discard_files(vm.root(), reason)?;
        if journal.phase.guest_may_have_written() {
            journal.invalidate_backup_epoch(crate::unix_millis().map_err(io::Error::other)?);
        }
        journal.phase = Phase::Failed;
        journal.resume_checkpoint = false;
        journal.forget_memory();
        #[cfg(test)]
        if FAIL_RECOVERY_WRITE.with(std::cell::Cell::get) {
            return Err(io::Error::from_raw_os_error(libc::ENOSPC));
        }
        journal.save(&vm.directory)?;
        vm.sleep_image_mib.store(0, Ordering::Release);
        vm.set_sleep_state(Some(SleepState::Failed));
        Ok(())
    }

    // Parks a sandbox whose save cannot be finished. Without its process only the
    // disk is left, so if just the journal cannot be written, the sandbox counts as
    // failed all the same: its owner can delete it, and the reaper writes it later.
    fn give_up_save(&self, vm: &Machine, journal: &mut Journal) -> io::Result<()> {
        let Err(error) = self.fail_sleep(vm, journal, RemoveCheckpoint::Incomplete) else {
            return Ok(());
        };
        if vm.alive().unwrap_or(true) || journal.phase != Phase::Failed {
            return Err(error);
        }
        tracing::warn!(sandbox = %journal.id, %error, "could not record a failed sleep yet");
        vm.sleep_image_mib.store(0, Ordering::Release);
        vm.set_sleep_state(Some(SleepState::Failed));
        Ok(())
    }

    pub(super) fn unpark(
        &self,
        id: Uuid,
        allow_memory_loss: bool,
        reset_cold_attempts: bool,
    ) -> Result<bool, VmmError> {
        let vm = self.machine(id)?;
        vm.signal_sleep_demand();
        if self.sleep_enabled {
            let mut cancelled = vm.idle_sleep_cancelled.lock().map_err(lock_error)?;
            *cancelled = (*cancelled).max(crate::create_clock_us());
        }
        self.check_sleep_upgrade(id)?;
        let lifecycle = vm.lifecycle.try_lock().map_err(|_| VmmError::SleepBusy)?;
        if vm.sleep_state().is_none() && vm.alive().map_err(driver_error)? {
            return Ok(read_journal(&vm.directory)
                .map_err(driver_error)?
                .is_some_and(|journal| {
                    journal.phase == Phase::Awake && journal.memory_bytes != 0
                }));
        }
        if vm.sleep_state() == Some(SleepState::Waking) && vm.alive().map_err(driver_error)? {
            let mut journal = read_journal(&vm.directory)
                .map_err(driver_error)?
                .ok_or_else(|| VmmError::Driver("missing sleep journal".into()))?;
            return self.continue_wake(&vm, &mut journal, allow_memory_loss);
        }
        if vm.sleep_state() == Some(SleepState::Waking) {
            let mut journal = read_journal(&vm.directory)
                .map_err(driver_error)?
                .ok_or_else(|| VmmError::Driver("missing sleep journal".into()))?;
            self.settle_departed_wake(&vm, &mut journal)
                .map_err(driver_error)?;
        }
        vm.wake_ready.store(false, Ordering::Release);
        if vm.sleep_state() == Some(SleepState::Sleeping) {
            return Err(VmmError::SleepBusy);
        }
        if !vm.releases_compute()
            || vm.removing.load(Ordering::Acquire)
            || vm.alive().map_err(driver_error)?
        {
            return Err(VmmError::InvalidState {
                id,
                operation: "wake",
            });
        }
        let mut journal = read_journal(&vm.directory)
            .map_err(driver_error)?
            .ok_or_else(|| VmmError::Driver("missing sleep journal".into()))?;
        if journal.id != id {
            return Err(VmmError::Driver(
                "sleep journal belongs to a different sandbox".into(),
            ));
        }
        require_wake_format(
            &journal.compatibility,
            vm.record.config.image.agent_protocol,
        )?;
        journal.refresh_lease(&vm.directory).map_err(driver_error)?;
        normalize_departed_journal(&vm.directory, vm.root(), &mut journal).map_err(driver_error)?;
        if journal
            .lease
            .is_some_and(|lease| lease.due(self.boot_id, journal.compatibility.boot_id))
        {
            return Err(VmmError::NotFound(id));
        }
        if journal.away.is_some() {
            return Err(VmmError::SleepBusy);
        }
        let allow_memory_loss = allow_memory_loss || journal.memory_dropped;
        // Only a hosted sandbox can have moved to another server while this one
        // was down. A standalone owner confirms by accepting the memory loss.
        if journal.compatibility.boot_id != self.boot_id {
            if journal.lease.is_some() {
                return Err(VmmError::BootConfirmationRequired);
            }
            if !allow_memory_loss {
                return Err(VmmError::WakeMemoryLossRequired);
            }
        }
        let compatibility = self
            .sleep_compatibility(&vm, journal.compatibility.checkpoint_format)
            .map_err(driver_error)?;
        let now = crate::unix_millis()?;
        let hosted = journal.lease.is_some();
        if hosted
            && journal.phase == Phase::Failed
            && reset_cold_retry(
                journal.cold_attempts,
                journal.retry_cold_at_ms,
                now,
                reset_cold_attempts,
            )?
        {
            journal.cold_attempts = 0;
            journal.retry_cold_at_ms = 0;
        }
        let _wake_slot = WakeSlot::claim(&self.wake_queue, id).ok_or(VmmError::SleepBusy)?;
        let prior = vm.sleep_state_before_wake(&journal);
        self.warm.prioritize(
            self,
            CreateCheck::default(),
            super::warm::CapacityRequest::Wake(&vm),
            |_, _| self.reserve_wake(&vm),
        )?;
        #[cfg(test)]
        checkpoint_test_fault("wake_requested");
        let memory_restored = if now >= journal.asleep_until_ms {
            false
        } else {
            vm.sleep_demand.store(VERIFYING, Ordering::Release);
            let started_ms = leases::boot_millis().map_err(driver_error)?;
            let usable = usable_snapshot(&vm, &journal, &compatibility);
            {
                // Renewals run while the image is verified. Take the latest
                // lease before anything else is written or started.
                let _updates = vm.sleep_lease_updates.lock().map_err(lock_error)?;
                vm.sleep_demand.store(0, Ordering::Release);
                if let Err(error) = journal.refresh_lease(&vm.directory) {
                    vm.set_sleep_state(prior);
                    return Err(driver_error(error));
                }
            }
            if journal
                .lease
                .is_some_and(|lease| lease.due(self.boot_id, journal.compatibility.boot_id))
            {
                vm.set_sleep_state(prior);
                return Err(VmmError::NotFound(id));
            }
            match usable {
                Ok(usable) => {
                    vm.sleep_image_readable();
                    usable
                }
                Err(error)
                    if leases::boot_millis()
                        .is_ok_and(|now| vm.sleep_image_lost(started_ms, now)) =>
                {
                    tracing::error!(sandbox = %id, %error, "saved memory stayed unreadable; using the disk");
                    false
                }
                Err(error) => {
                    vm.set_sleep_state(prior);
                    tracing::debug!(sandbox = %id, %error, "checkpoint verification will retry");
                    return Err(VmmError::SleepBusy);
                }
            }
        };
        if !memory_restored && !allow_memory_loss {
            vm.set_sleep_state(prior);
            return Err(VmmError::WakeMemoryLossRequired);
        }
        journal.phase = if memory_restored {
            Phase::Loading
        } else {
            if hosted {
                // Saved before the start, so a node that dies here counts it too.
                journal.count_disk_start(now);
            }
            // A partially started disk boot may change the writable drive.
            journal.invalidate_backup_epoch(now);
            // The cold VM belongs to this boot, not to the one that saved it.
            journal.compatibility = self
                .sleep_compatibility(&vm, Some(DENSE_CHECKPOINT_FORMAT))
                .map_err(driver_error)?;
            Phase::Waking
        };
        // A crash during load can return to Asleep after killing the paused loader.
        // A cold start or resume requires the durable consumed marker first.
        if let Err(error) = journal.save(&vm.directory) {
            vm.set_sleep_state(prior);
            return Err(driver_error(error));
        }
        let check = CreateCheck::default().for_sandbox(id);
        let mut wake_unconfirmed = false;
        let result = (|| -> io::Result<()> {
            self.check_sleep_upgrade(id).map_err(io::Error::other)?;
            vm.record_disk_rate_limit(self.launch_disk_rate_limit(id, &vm.record.config)?)?;
            self.spawn_in_jail(&vm, check)?;
            // Establish the production firewall and its capacity claim before
            // loading memory. Keep external traffic blocked until guest Wake.
            vm.record
                .network
                .set_host_link_up(&self.host_network, false)?;
            if let Some(lease) = journal.lease {
                retained::update_waking_lease(
                    &vm.directory,
                    self.boot_id,
                    lease.lease,
                    lease.boot_ms,
                )?;
                if !self.leases.install(id, &vm, lease.window, lease.lease)? {
                    return Err(io::Error::other("lease expired while waking"));
                }
            }
            if memory_restored {
                vm.checkpoint_api(CheckpointCall::LoadPaused, check)?;
                #[cfg(test)]
                if CHANGE_LOADED_IMAGE.with(std::cell::Cell::get) {
                    File::options()
                        .write(true)
                        .open(vm.root().join(SLEEP_MEMORY))?
                        .set_modified(std::time::SystemTime::UNIX_EPOCH)?;
                }
                let stamps = ImageStamp::pair(vm.root())?;
                if !vm
                    .verified_sleep_image
                    .lock()
                    .map_err(lock_io_error)?
                    .as_ref()
                    .is_some_and(|image| image.valid && image.stamps == stamps)
                {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "sleep snapshot changed while loading",
                    ));
                }
                vm.keep_sleep_base(&stamps[0], check);
                #[cfg(test)]
                checkpoint_test_fault("loaded");
                vm.update_disk_rate_limit(vm.disk_rate_limit()?, true, check)?;
                vm.update_internet_rate_limit(self.logical_cpus, check)?;
                // Set up the host's probe while the paused loader can still
                // be discarded and the checkpoint retried.
                let probe = vm
                    .record
                    .network
                    .prepare_restore_probe(&self.host_network, &vm.record.config.egress)?;
                let mut committing = journal.clone();
                committing.phase = Phase::Waking;
                committing.resume_checkpoint = true;
                #[cfg(test)]
                if FAIL_WAKE_COMMIT.with(std::cell::Cell::get) {
                    return Err(io::Error::from_raw_os_error(libc::ENOSPC));
                }
                committing.save(&vm.directory)?;
                journal = committing;
                #[cfg(test)]
                checkpoint_test_fault("consumed_names_present");
                #[cfg(test)]
                if EXIT_BEFORE_WAKE_CONSUME.with(std::cell::Cell::get) {
                    vm.terminate()?;
                    return Err(io::ErrorKind::BrokenPipe.into());
                }
                self.start_restored_checkpoint(&vm, check)?;
                wake_unconfirmed = true;
                self.confirm_restored_guest(&vm, check, probe)?;
            } else {
                discard_files(vm.root(), RemoveCheckpoint::Authorized)?;
                journal.forget_memory();
                journal.boot = journal
                    .boot
                    .checked_add(1)
                    .ok_or(io::ErrorKind::InvalidData)?;
                journal.cold_boot = Some(journal.boot);
                journal.save(&vm.directory)?;
                #[cfg(test)]
                if FAIL_COLD_WAKE.with(std::cell::Cell::get) {
                    return Err(io::Error::other("injected cold wake failure"));
                }
                vm.configure_cold_boot(false, self.logical_cpus, check)?;
                vm.checkpoint_api(CheckpointCall::BootDisk, check)?;
                vm.mark_anonymous_sleep_memory();
                vm.finish_boot(None, check)?;
            }
            Ok(())
        })();
        if let Err(error) = result {
            if journal.resumes_checkpoint() && vm.alive().map_err(driver_error)? {
                if wake_unconfirmed {
                    // The guest ran, so this was the first of its bounded tries.
                    journal.guest_wake_attempts = 1;
                    if let Err(error) = journal.save(&vm.directory) {
                        tracing::warn!(sandbox = %id, %error, "could not record guest wake attempt");
                    }
                }
                tracing::warn!(sandbox = %id, %error, "checkpoint loader needs a wake retry");
                return Err(VmmError::SleepBusy);
            }
            if memory_restored && !wake_unconfirmed {
                self.settle_departed_wake(&vm, &mut journal)
                    .map_err(driver_error)?;
            } else {
                if hosted && !memory_restored {
                    journal.rest_after_disk_start(crate::unix_millis()?);
                }
                self.fail_sleep(&vm, &mut journal, RemoveCheckpoint::Incomplete)
                    .map_err(driver_error)?;
            }
            if hosted && !memory_restored {
                tracing::warn!(sandbox = %id, %error, attempts = journal.cold_attempts, "hosted disk start failed");
                return Err(if journal.cold_attempts >= QUICK_DISK_STARTS {
                    VmmError::DiskStartResting {
                        left: pause_after_disk_starts(journal.cold_attempts),
                    }
                } else {
                    VmmError::SleepBusy
                });
            }
            if wake_unconfirmed {
                if allow_memory_loss {
                    drop(lifecycle);
                    drop(_wake_slot);
                    return self.unpark(id, true, false);
                }
                return Err(VmmError::WakeMemoryLossRequired);
            }
            return Err(driver_error(error));
        }
        vm.wake_ready.store(true, Ordering::Release);
        self.finish_wake(&vm, &mut journal, allow_memory_loss)
    }

    fn start_restored_checkpoint(&self, vm: &Machine, check: CreateCheck<'_>) -> io::Result<()> {
        discard_files(vm.root(), RemoveCheckpoint::Consume)?;
        #[cfg(test)]
        if FAIL_WAKE_RESUME.with(std::cell::Cell::get) {
            return Err(io::Error::other("injected checkpoint resume failure"));
        }
        #[cfg(test)]
        checkpoint_test_fault("consumed");
        match vm.state(check, Duration::from_secs(3))?.as_str() {
            "Paused" => vm.checkpoint_api(CheckpointCall::ResumeConsumed, check)?,
            "Running" => {}
            _ => return Err(io::Error::other("invalid checkpoint loader state")),
        }
        #[cfg(test)]
        checkpoint_test_fault("resumed");
        Ok(())
    }

    fn confirm_restored_guest(
        &self,
        vm: &Machine,
        check: CreateCheck<'_>,
        probe: Option<super::network::restore_probe::RestoreProbe<'_>>,
    ) -> io::Result<()> {
        vm.wait_guest(None, check)?;
        let mut seed = [0; 32];
        File::open("/dev/urandom")?.read_exact(&mut seed)?;
        if !matches!(
            vm.guest(
                Request::Wake {
                    unix_ns: unix_time_ns()?,
                    seed
                },
                Duration::from_secs(3),
                None,
            )?,
            Reply::WakeReady
        ) {
            return Err(io::Error::other(
                "guest wake clock or entropy initialization failed",
            ));
        }
        #[cfg(test)]
        if DROP_WAKE_ACK.with(std::cell::Cell::get) {
            return Err(io::Error::other("injected lost guest Wake confirmation"));
        }
        #[cfg(test)]
        checkpoint_test_fault("wake_acknowledged");
        if let Some(probe) = probe {
            #[cfg(test)]
            if EXIT_DURING_WAKE_PROBE.with(std::cell::Cell::get) {
                vm.terminate()?;
            }
            match probe.observe() {
                Ok(true) => {}
                Ok(false) => {
                    tracing::warn!(name: "wake_network_no_reply", instance = %vm.record.id, "wake network probe did not receive a reply");
                }
                Err(error) => {
                    tracing::warn!(instance = %vm.record.id, %error, "wake network probe could not observe a reply");
                }
            }
        }
        Ok(())
    }

    fn continue_wake(
        &self,
        vm: &Arc<Machine>,
        journal: &mut Journal,
        allow_memory_loss: bool,
    ) -> Result<bool, VmmError> {
        journal.refresh_lease(&vm.directory).map_err(driver_error)?;
        if vm.lease_expired.load(Ordering::Acquire)
            || journal
                .lease
                .is_some_and(|lease| lease.due(self.boot_id, journal.compatibility.boot_id))
        {
            return Err(VmmError::NotFound(journal.id));
        }
        if !vm.wake_ready.load(Ordering::Acquire) {
            if !journal.resumes_checkpoint() {
                return Err(VmmError::SleepBusy);
            }
            let check = CreateCheck::default().for_sandbox(journal.id);
            // Host setup can fail for reasons unrelated to this guest. Those
            // retries are free and leave the paused loader as it was.
            let probe = (|| {
                #[cfg(test)]
                if FAIL_WAKE_NETWORK.with(std::cell::Cell::get) {
                    return Err(io::Error::other("injected wake network setup failure"));
                }
                let network = &vm.record.network;
                let egress = &vm.record.config.egress;
                network.set_host_link_up(&self.host_network, false)?;
                if egress.mode == pp_profile::EgressMode::Internet
                    && !(network.internet_guard_matches(&self.host_network)
                        && network.internet_namespace_matches(&self.host_network))
                {
                    // Startup leaves the link fenced when the host has no
                    // internet capacity. Never open it with an old policy.
                    network.recover_internet_guard(
                        &self.host_network,
                        egress,
                        true,
                        false,
                        || vm.update_internet_rate_limit(self.logical_cpus, check),
                    )?;
                }
                network.prepare_restore_probe(&self.host_network, egress)
            })();
            let probe = match probe {
                Ok(probe) => probe,
                Err(error) => {
                    tracing::warn!(sandbox = %journal.id, %error, "wake network setup will retry");
                    if !vm.alive().map_err(driver_error)? {
                        return self.dead_wake(vm, journal, allow_memory_loss);
                    }
                    return Err(VmmError::SleepBusy);
                }
            };
            if journal.guest_wake_attempts < MAX_GUEST_WAKE_ATTEMPTS {
                journal.guest_wake_attempts += 1;
                if let Err(error) = journal.save(&vm.directory) {
                    tracing::warn!(sandbox = %journal.id, %error, "could not record guest wake attempt");
                    return Err(VmmError::SleepBusy);
                }
            }
            let result = self
                .start_restored_checkpoint(vm, check)
                .and_then(|()| self.confirm_restored_guest(vm, check, probe));
            if let Err(error) = result {
                tracing::warn!(sandbox = %journal.id, %error, attempts = journal.guest_wake_attempts, "guest did not confirm checkpoint wake");
                if !vm.alive().map_err(driver_error)? {
                    return self.dead_wake(vm, journal, allow_memory_loss);
                }
                if journal.guest_wake_attempts < MAX_GUEST_WAKE_ATTEMPTS {
                    return Err(VmmError::SleepBusy);
                }
                if !allow_memory_loss {
                    // Keep the guest. Its owner can retry, or accept a disk boot.
                    return Err(VmmError::WakeMemoryLossRequired);
                }
                tracing::warn!(sandbox = %journal.id, "giving up on restored memory");
                self.settle_departed_wake(vm, journal)
                    .map_err(driver_error)?;
                return Err(VmmError::SleepBusy);
            }
            vm.wake_ready.store(true, Ordering::Release);
        }
        self.finish_wake(vm, journal, allow_memory_loss)
    }

    pub(super) fn recover_waking_guests(&self) -> Result<(), VmmError> {
        let waking: Vec<_> = self
            .machines()?
            .iter()
            .filter_map(|(&id, vm)| (vm.sleep_state() == Some(SleepState::Waking)).then_some(id))
            .collect();
        for id in waking {
            if let Err(error) = self.unpark(id, false, false) {
                tracing::warn!(sandbox = %id, %error, "reattached wake needs a retry");
            }
        }
        Ok(())
    }

    fn dead_wake(
        &self,
        vm: &Machine,
        journal: &mut Journal,
        allow_memory_loss: bool,
    ) -> Result<bool, VmmError> {
        tracing::warn!(sandbox = %journal.id, "Firecracker exited while waking");
        self.settle_departed_wake(vm, journal)
            .map_err(driver_error)?;
        Err(if allow_memory_loss || journal.phase == Phase::Asleep {
            VmmError::SleepBusy
        } else {
            VmmError::WakeMemoryLossRequired
        })
    }

    fn finish_wake(
        &self,
        vm: &Arc<Machine>,
        journal: &mut Journal,
        allow_memory_loss: bool,
    ) -> Result<bool, VmmError> {
        if vm.lease_expired.load(Ordering::Acquire)
            || journal
                .lease
                .is_some_and(|lease| lease.due(self.boot_id, journal.compatibility.boot_id))
        {
            return Err(VmmError::NotFound(journal.id));
        }
        if !vm.alive().map_err(driver_error)? {
            return self.dead_wake(vm, journal, allow_memory_loss);
        }
        let mut awake = journal.clone();
        awake.mapped_mib = awake.storage_mib();
        awake.phase = Phase::Awake;
        awake.resume_checkpoint = false;
        awake.guest_wake_attempts = 0;
        awake.schedule_on_wake();
        // Startup finds the committed loader until both the guest and its
        // uplink are ready. No request is admitted until Awake is durable.
        let result = (|| {
            #[cfg(test)]
            if FAIL_WAKE_UPLINK.with(std::cell::Cell::get) {
                return Err(io::Error::other("injected wake uplink failure"));
            }
            #[cfg(test)]
            checkpoint_test_fault("uplink_pending");
            vm.record.network.open_verified_link(&self.host_network)?;
            #[cfg(test)]
            checkpoint_test_fault("uplink_up");
            #[cfg(test)]
            if FAIL_WAKE_FINISH.with(std::cell::Cell::get) {
                return Err(io::Error::from_raw_os_error(libc::ENOSPC));
            }
            awake.save(&vm.directory)
        })();
        if let Err(error) = result {
            tracing::warn!(sandbox = %journal.id, %error, "could not finish wake; keeping the guest");
            return Err(VmmError::SleepBusy);
        }
        #[cfg(test)]
        checkpoint_test_fault("wake_persisted");
        vm.wake_ready.store(false, Ordering::Release);
        vm.sleep_image_mib
            .store(awake.storage_mib(), Ordering::Release);
        vm.set_sleep_state(None);
        vm.admit_guests_after_wake(&awake);
        Ok(awake.memory_bytes != 0)
    }

    fn reserve_wake(&self, vm: &Machine) -> Result<(), VmmError> {
        self.host_network
            .check_egress_capacity(&vm.record.config.egress)
            .map_err(driver_error)?;
        let mut memory = self.host_memory().map_err(driver_error)?;
        let machines = self.machines()?;
        let active = active_sandboxes(&machines);
        check_capacity(
            super::SANDBOX_SLOTS,
            u64::from(self.limits.max_sandboxes.get()).saturating_sub(active),
            active,
            1,
        )?;
        if self.limits.oversubscription.memory > 1 {
            memory.refresh_swap().map_err(driver_error)?;
        }
        let config = &vm.record.config;
        let (usage, numa_usage) =
            commitments(&self.numa, machines.values().map(Arc::as_ref), config);
        let policy = self.limits.oversubscription;
        if vm.record.swap_mib > 0 {
            check_capacity(
                "disk swap",
                memory.swap_mib(policy, config),
                0,
                vm.record.swap_mib,
            )?;
        }
        memory.check_with_swap(
            self.logical_cpus,
            self.limits.memory_reserve_mib,
            policy,
            (&usage.total, &usage.profile),
            config,
            vm.record.swap_mib,
        )?;
        numa::check_wake_node(
            &self.numa.sample(&memory).map_err(driver_error)?,
            &numa_usage,
            policy,
            config,
            vm.record.numa_node,
            vm.record.swap_mib,
        )?;
        self.check_active_fds(&machines)?;
        vm.set_sleep_state(Some(SleepState::Waking));
        Ok(())
    }

    pub(super) fn load_sleepers(
        &self,
        sleepers: Vec<(MachineRecord, Journal)>,
    ) -> Result<(), VmmError> {
        for (record, journal) in sleepers {
            let directory = self.instances().join(record.id.to_string());
            if let Err(error) = away::remove_arriving(&directory) {
                // It only takes space, and the next download replaces it.
                tracing::warn!(sandbox = %journal.id, %error, "could not remove an unfinished download");
            }
            let (reserved, image) = away::reserved_mib(&record, &journal);
            let updated = record.disk_rate_limit;
            let warm_profile = record.warm_profile.clone();
            let vm = Arc::new(Machine {
                directory,
                record,
                process: Mutex::new(None),
                lifecycle: Mutex::new(()),
                sleep_lease_updates: Mutex::new(()),
                guest_operations: AtomicUsize::new(BLOCK_GUESTS),
                sleep_phase: std::sync::atomic::AtomicU8::new(0),
                sleep_demand: std::sync::atomic::AtomicU8::new(0),
                wake_ready: AtomicBool::new(false),
                finishing_save: AtomicBool::new(false),
                idle_sleep_cancelled: Mutex::new(0),
                reserved_disk_mib: AtomicU64::new(reserved),
                sleep_image_mib: AtomicU64::new(image),
                away: Mutex::new(journal.away.as_ref().map(|away| away.stage)),
                verified_sleep_image: Mutex::new(None),
                anonymous_sleep_memory: AtomicBool::new(false),
                sleep_base: Mutex::new(None),
                sleep_saves_all_memory: AtomicBool::new(false),
                slow_repeat_sleep: Mutex::new(None),
                sleep_unreadable: Mutex::new(None),
                retain_disk: AtomicBool::new(journal.lease.is_some()),
                hosted: AtomicBool::new(journal.lease.is_some()),
                lease_expired: AtomicBool::new(false),
                network_started: AtomicBool::new(false),
                network_prepared: AtomicBool::new(false),
                internal: AtomicBool::new(false),
                removing: AtomicBool::new(false),
                exited: AtomicBool::new(false),
                backup_resume_failed: AtomicBool::new(false),
                reattached_paused: AtomicBool::new(false),
                clone_pending: AtomicBool::new(false),
                spawned: AtomicBool::new(true),
                warm_profile,
                idle_warm: AtomicBool::new(false),
                recovered_internal: false,
                recovered_internal_paused: false,
                updated_disk_rate_limit: Mutex::new(updated),
                on_wake: Default::default(),
                sleep_drops_memory: AtomicBool::new(false),
            });
            vm.set_sleep_state(vm.sleep_state_before_wake(&journal));
            self.machines()?.insert(journal.id, vm);
        }
        Ok(())
    }

    // Memory saved before a reboot is never loaded. Once the owner confirms that
    // the sandbox still belongs here, only its disk is needed, so it can go on
    // sleeping. The journal is written first. A repeat finishes the rest.
    pub(super) fn keep_sleeper_after_reboot(
        &self,
        id: Uuid,
        kept: crate::KeptPlacement,
    ) -> Result<bool, VmmError> {
        let vm = match self.machine(id) {
            Ok(vm) => vm,
            Err(VmmError::NotFound(_)) => return Ok(false),
            Err(error) => return Err(error),
        };
        self.check_sleep_upgrade(id)?;
        let _lifecycle = vm.lifecycle.try_lock().map_err(|_| VmmError::SleepBusy)?;
        let _updates = vm.sleep_lease_updates.lock().map_err(lock_error)?;
        if !vm.releases_compute()
            || vm.removing.load(Ordering::Acquire)
            || vm.lease_expired.load(Ordering::Acquire)
            || vm.alive().map_err(driver_error)?
        {
            return Ok(false);
        }
        let Some(mut journal) = read_journal(&vm.directory).map_err(driver_error)? else {
            return Ok(false);
        };
        journal.refresh_lease(&vm.directory).map_err(driver_error)?;
        normalize_departed_journal(&vm.directory, vm.root(), &mut journal).map_err(driver_error)?;
        let captured_boot = journal.compatibility.boot_id;
        let Some(current) = journal
            .lease
            .filter(|lease| journal.id == id && !lease.due(self.boot_id, captured_boot))
        else {
            return Ok(false);
        };
        if captured_boot != self.boot_id {
            let window = current
                .window
                .after_reboot(kept.lease_maximum_ms)
                .map_err(driver_error)?;
            let Some(boot_ms) = window.deadline(current.lease) else {
                return Ok(false);
            };
            journal.lease = Some(SleepLease {
                lease: current.lease,
                window,
                boot_ms,
            });
            journal.compatibility.boot_id = self.boot_id;
            journal.forget_memory();
            journal.phase = Phase::Asleep;
            // No image is left to expire. The lease still ends the sleep.
            journal.asleep_until_ms = u64::MAX;
            journal.cold_attempts = 0;
            journal.retry_cold_at_ms = 0;
            journal.supply_on_wake(kept.on_wake);
            journal.save(&vm.directory).map_err(driver_error)?;
            #[cfg(test)]
            checkpoint_test_fault("reboot_kept");
        }
        if journal.disk_only() {
            discard_files(vm.root(), RemoveCheckpoint::Authorized).map_err(driver_error)?;
            vm.sleep_image_mib.store(0, Ordering::Release);
        }
        if let Some(lease) = journal.lease {
            retained::update_waking_lease(&vm.directory, self.boot_id, lease.lease, lease.boot_ms)
                .map_err(driver_error)?;
        }
        #[cfg(test)]
        checkpoint_test_fault("reboot_lease_moved");
        self.move_placement_to_this_boot(id, kept.generation)?;
        vm.set_sleep_state(vm.sleep_state_before_wake(&journal));
        tracing::info!(sandbox = %id, "sandbox stays asleep after a reboot and will start from disk");
        Ok(true)
    }

    pub(super) fn renew_sleeping_lease(
        &self,
        vm: &Machine,
        lease: VmLease,
    ) -> Result<bool, VmmError> {
        if crate::retained_cutover_held() {
            return Err(VmmError::SleepBusy);
        }
        let Some(mut journal) = read_journal(&vm.directory).map_err(driver_error)? else {
            return Ok(false);
        };
        journal.refresh_lease(&vm.directory).map_err(driver_error)?;
        let Some(current) = journal.lease else {
            return Ok(false);
        };
        let captured_boot = journal.compatibility.boot_id;
        if self.boot_id != captured_boot || current.due(self.boot_id, captured_boot) {
            return Ok(false);
        }
        if lease == current.lease {
            return Ok(true);
        }
        let Some(boot_ms) = current.window.deadline(lease) else {
            return Ok(false);
        };
        let proposal = SleepLease {
            lease,
            boot_ms,
            ..current
        };
        if lease.revision <= current.lease.revision || proposal.due(self.boot_id, captured_boot) {
            return Ok(false);
        }
        retained::update_waking_lease(
            &vm.directory,
            captured_boot,
            proposal.lease,
            proposal.boot_ms,
        )
        .map_err(driver_error)?;
        journal.lease = Some(proposal);
        journal.save(&vm.directory).map_err(driver_error)?;
        Ok(true)
    }

    pub(super) fn checks_sleep_expiry(&self) -> bool {
        self.sleep_enabled
            || self
                .machines()
                .is_ok_and(|machines| machines.values().any(|vm| vm.sleep_state().is_some()))
    }

    // The delete handshake holds the lifecycle lock. Unpublish an unfinished
    // wake before final backup so delete never has to wait for its uplink.
    // The same goes for a save that the last node process left behind, or whose end
    // could not be recorded.
    pub(super) fn stop_transition_for_delete(&self, vm: &Machine) -> Result<(), VmmError> {
        if let Ok(Some(mut journal)) = read_journal(&vm.directory)
            && (vm.finishing_save.load(Ordering::Acquire)
                || vm.sleep_state() == Some(SleepState::Sleeping)
                    && matches!(journal.phase, Phase::Capturing | Phase::AbortingCapture))
        {
            // A killed Firecracker exits once the disk has what it wrote so far.
            // Its guest is gone then, so an owner who has to ask again succeeds.
            let deadline = Instant::now() + SLEEP_OPERATION_WAIT - Duration::from_secs(8);
            while let Err(error) = self.give_up_save(vm, &mut journal) {
                match error.kind() {
                    io::ErrorKind::TimedOut if Instant::now() < deadline => {}
                    io::ErrorKind::TimedOut => return Err(VmmError::SleepBusy),
                    _ => return Err(driver_error(error)),
                }
            }
            vm.finishing_save.store(false, Ordering::Release);
            return Ok(());
        }
        if vm.sleep_state() == Some(SleepState::Waking)
            && let Ok(Some(mut journal)) = read_journal(&vm.directory)
        {
            self.fail_sleep(vm, &mut journal, RemoveCheckpoint::Authorized)
                .map_err(driver_error)?;
        }
        Ok(())
    }

    pub(super) fn expire_sleep(&self, vm: &Arc<Machine>) -> Result<bool, VmmError> {
        let Ok(_guard) = vm.lifecycle.try_lock() else {
            return Ok(true);
        };
        if vm.sleep_state().is_none() || vm.finishing_save.load(Ordering::Acquire) {
            return Ok(false);
        }
        if crate::retained_cutover_held() {
            return Ok(true);
        }
        if vm.removing.load(Ordering::Acquire) && vm.retain_disk.load(Ordering::Acquire) {
            let id = self
                .machines()?
                .iter()
                .find_map(|(id, entry)| Arc::ptr_eq(vm, entry).then_some(*id));
            if let Some(id) = id {
                self.retire_locked(id, vm)?;
            }
            return Ok(false);
        }
        let live_wake = vm.sleep_state() == Some(SleepState::Waking)
            && vm.alive().map_err(driver_error)?
            && !vm.lease_expired.load(Ordering::Acquire);
        let mut journal = match read_journal(&vm.directory) {
            Ok(Some(journal)) => journal,
            Err(error) if live_wake => return Err(driver_error(error)),
            Ok(None) if live_wake => {
                return Err(VmmError::Driver("missing live wake journal".into()));
            }
            Err(error) if error.kind() != io::ErrorKind::InvalidData => {
                return Err(driver_error(error));
            }
            _ => {
                let id = retained::hosted_lease_sandbox(&vm.directory)
                    .map_err(driver_error)?
                    .ok_or_else(|| {
                        VmmError::Driver("sleep journal is invalid or missing".into())
                    })?;
                self.release_sleep_compute(vm).map_err(driver_error)?;
                discard_jailed_checkpoint(&vm.directory).map_err(driver_error)?;
                self.retire_locked(id, vm)?;
                return Ok(false);
            }
        };
        journal.refresh_lease(&vm.directory).map_err(driver_error)?;
        if let Some(lease) = journal.lease
            && (vm.lease_expired.load(Ordering::Acquire)
                || lease.due(self.boot_id, journal.compatibility.boot_id))
        {
            self.fail_sleep(vm, &mut journal, RemoveCheckpoint::Authorized)
                .map_err(driver_error)?;
            retained::expire_sleeping_lease(
                &vm.directory,
                journal.compatibility.boot_id,
                lease.lease,
                lease.boot_ms,
            )
            .map_err(driver_error)?;
            vm.lease_expired.store(true, Ordering::Release);
            self.retire_locked(journal.id, vm)?;
            return Ok(false);
        }
        if live_wake {
            // The caller can retry a single bounded wake. Keep the live VM and
            // let the independent lease watchdog enforce expiry.
            return Ok(false);
        }
        if vm.sleep_state() == Some(SleepState::Failed) && journal.phase == Phase::Awake {
            // Its failure could not be recorded. Startup would take this sandbox
            // for one that ran until its process died, and remove its disk.
            self.fail_sleep(vm, &mut journal, RemoveCheckpoint::Incomplete)
                .map_err(driver_error)?;
        } else if vm.releases_compute() {
            normalize_departed_journal(&vm.directory, vm.root(), &mut journal)
                .map_err(driver_error)?;
        }
        if vm.sleep_state() == Some(SleepState::Waking) {
            self.settle_departed_wake(vm, &mut journal)
                .map_err(driver_error)?;
        } else if !vm.releases_compute() {
            // The guest runs, and only the start or the end of its attempt to sleep
            // failed. An error here makes the reaper try again.
            if vm.alive().map_err(driver_error)?
                && (journal.phase == Phase::Awake
                    || journal.phase == Phase::Capturing
                        && retry_sleep_check(Duration::from_secs(3), |remaining| {
                            vm.saving_state(remaining)
                        })
                        .is_ok_and(|state| state == "Running"))
            {
                if journal.phase == Phase::Capturing {
                    discard_files(vm.root(), RemoveCheckpoint::Incomplete).map_err(driver_error)?;
                    journal.phase = Phase::Awake;
                    journal.forget_memory();
                    journal.save(&vm.directory).map_err(driver_error)?;
                }
                vm.set_sleep_state(None);
                vm.admit_guests();
                return Ok(false);
            }
            self.release_sleep_compute(vm).map_err(driver_error)?;
            self.leases.remove(journal.id);
            match journal.phase {
                Phase::Asleep => {
                    vm.sleep_image_mib
                        .store(journal.storage_mib(), Ordering::Release);
                    vm.set_sleep_state(Some(SleepState::Asleep));
                }
                Phase::Loading => {
                    journal.phase = Phase::Asleep;
                    journal.save(&vm.directory).map_err(driver_error)?;
                    vm.set_sleep_state(Some(SleepState::Asleep));
                }
                _ => self.give_up_save(vm, &mut journal).map_err(driver_error)?,
            }
        }
        // A sandbox that is only in the backup storage still has to come back. Its
        // return leaves expired memory out and brings only the disk.
        if journal.phase == Phase::Asleep
            && journal.away.is_none()
            && crate::unix_millis()? >= journal.asleep_until_ms
        {
            self.fail_sleep(vm, &mut journal, RemoveCheckpoint::Authorized)
                .map_err(driver_error)?;
        }
        Ok(false)
    }
}

impl Machine {
    fn sleep_state_before_wake(&self, journal: &Journal) -> Option<SleepState> {
        Some(if matches!(journal.phase, Phase::Asleep | Phase::Loading) {
            SleepState::Asleep
        } else {
            SleepState::Failed
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wakes_start_in_the_order_they_were_asked_for() {
        let mut queue = WakeQueue::default();
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let ids: Vec<_> = (0..5).map(|_| Uuid::new_v4()).collect();
        assert!(!queue.busy(start));
        assert!(queue.claim(ids[0], at(0)) && queue.claim(ids[1], at(0)));
        for id in &ids[2..] {
            assert!(!queue.claim(*id, at(10)));
        }
        queue.active -= 1;
        // The last one asks first and still waits for its turn.
        assert!(!queue.claim(ids[4], at(60)));
        assert!(!queue.claim(ids[3], at(60)));
        assert!(queue.claim(ids[2], at(60)));
        // Nobody asks for the next place any more, so it does not hold up the rest.
        queue.active -= 1;
        assert!(queue.claim(ids[4], at(700)));
        queue.active = 0;
        assert!(!queue.busy(at(700)));
        assert!(queue.claim(ids[3], at(800)));
        queue.active = 0;
        assert!(queue.waiting.is_empty() && !queue.busy(at(800)));

        // A sandbox that keeps asking is served, however many come after it.
        queue.active = WakeQueue::SLOTS;
        assert!(!queue.claim(ids[0], at(1_000)));
        for step in 1..50 {
            let now = at(1_000 + step * 50);
            assert!(!queue.claim(Uuid::new_v4(), now));
            assert!(!queue.claim(ids[0], now));
        }
        assert!(queue.busy(at(3_450)));
        queue.active -= 1;
        assert!(!queue.claim(Uuid::new_v4(), at(3_450)));
        assert!(queue.claim(ids[0], at(3_460)));
        // Forgotten places do not pile up.
        queue.claim(ids[1], at(60_000));
        assert!(queue.waiting.len() <= 1);
    }

    #[test]
    fn a_refused_wake_leaves_the_queue_usable() {
        let (done, finished) = std::sync::mpsc::channel();
        // In a thread, because a mistake here blocks for ever.
        thread::spawn(move || {
            let queue = Mutex::new(WakeQueue::default());
            let first = WakeSlot::claim(&queue, Uuid::new_v4()).unwrap();
            let _second = WakeSlot::claim(&queue, Uuid::new_v4()).unwrap();
            let id = Uuid::new_v4();
            assert!(WakeSlot::claim(&queue, id).is_none());
            assert_eq!(queue.lock().unwrap().active, 2);
            drop(first);
            assert!(WakeSlot::claim(&queue, id).is_some());
            assert_eq!(queue.lock().unwrap().active, 1);
            done.send(()).unwrap();
        });
        finished.recv_timeout(Duration::from_secs(10)).unwrap();
    }

    #[test]
    fn requested_sleeps_save_in_order() {
        let queue = SaveQueue::default();
        let writer = Mutex::new(Vec::new());
        let ids: Vec<_> = (0..4).map(|_| Uuid::new_v4()).collect();
        let busy = writer.lock().unwrap();
        thread::scope(|scope| {
            for (position, id) in ids.iter().enumerate() {
                let (queue, writer) = (&queue, &writer);
                scope.spawn(move || {
                    let turn = queue.join(*id);
                    let result = sleep_lock_in_turn(
                        writer,
                        Instant::now() + Duration::from_secs(20),
                        || turn.is_next(),
                        // The second one is cancelled by a request.
                        || {
                            if position == 1 {
                                Err(VmmError::SleepBusy)
                            } else {
                                Ok(())
                            }
                        },
                    );
                    if let Ok(mut saved) = result {
                        saved.push(position);
                    }
                });
                while !queue.entries().contains(id) && position != 1 {
                    thread::yield_now();
                }
            }
            thread::sleep(Duration::from_millis(100));
            assert!(!queue.is_empty());
            drop(busy);
        });
        assert_eq!(*writer.lock().unwrap(), [0, 2, 3]);
        assert!(queue.is_empty());
    }

    #[test]
    fn held_sleep_recovery_refuses_to_treat_a_missing_journal_as_a_departed_vm() {
        const TEST: &str = "firecracker::sleep::tests::held_sleep_recovery_refuses_to_treat_a_missing_journal_as_a_departed_vm";
        const CHILD_ROOT: &str = "PP_TEST_HELD_SLEEP_RECOVERY_ROOT";
        if let Some(path) = std::env::var_os(CHILD_ROOT) {
            let root = PathBuf::from(path);
            let error = recover(
                &root.join("jails"),
                &root.join("cgroups"),
                Uuid::nil(),
                &HashSet::new(),
            )
            .err()
            .expect("the held journal must exist before ordinary startup recovery");
            assert!(error.to_string().contains("differs from the held cohort"));
            return;
        }

        let root = tempfile::tempdir().unwrap();
        let physical = Uuid::new_v4();
        let jail = root.path().join("jails").join(physical.to_string());
        fs::create_dir_all(&jail).unwrap();
        fs::write(jail.join("saved-disk"), b"guest disk").unwrap();
        let marker = root.path().join("retained-cutover.json");
        write_json(
            &marker,
            &serde_json::json!({
                "operation": Uuid::new_v4(),
                "sleepers": {physical.to_string(): {"sandbox_id": Uuid::new_v4()}},
            }),
        )
        .unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST])
            .env(CHILD_ROOT, root.path())
            .env("PP_ADDITIONAL_RETAINED_CUTOVER_HOLD", marker)
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(fs::read(jail.join("saved-disk")).unwrap(), b"guest disk");
    }

    #[test]
    fn versioned_sleep_checkpoints_omit_the_executable_stamp_but_legacy_remains_strict() {
        let root = tempfile::tempdir().unwrap();
        let firecracker = root.path().join("firecracker");
        fs::write(&firecracker, b"fixture").unwrap();
        fs::write(root.path().join(KERNEL), b"kernel").unwrap();
        let vmm = SnapshotMetadata {
            format_version: SNAPSHOT_FORMAT_VERSION.into(),
            vmm: "firecracker".into(),
            vmm_version: FIRECRACKER_VERSION.into(),
            cpu_model: "fixture".into(),
        };
        let current = |format| {
            Compatibility::current(Uuid::nil(), &vmm, &firecracker, root.path(), format, 4).unwrap()
        };
        let modern = current(Some(super::super::SLEEP_CHECKPOINT_FORMAT));
        let modern_json = serde_json::to_value(&modern).unwrap();
        assert!(modern_json.get("executable").is_none());
        assert_eq!(modern.checkpoint_format, Some(2));

        let mut legacy = serde_json::to_value(current(None)).unwrap();
        assert!(legacy.get("checkpoint_format").is_none());
        assert_eq!(
            serde_json::from_value::<Compatibility>(legacy.clone()).unwrap(),
            current(None)
        );
        legacy["executable"]["inode"] = 0.into();
        assert_ne!(
            serde_json::from_value::<Compatibility>(legacy).unwrap(),
            current(None)
        );
        let mut incompatible = modern;
        incompatible.vmm.cpu_model = "changed".into();
        assert_ne!(
            incompatible,
            current(Some(super::super::SLEEP_CHECKPOINT_FORMAT))
        );
    }

    #[test]
    fn failed_disk_starts_rest_longer_each_time_and_never_end() {
        let rest = |attempts, retry_at, now| reset_cold_retry(attempts, retry_at, now, false);
        let mut now = 1_000_000;
        for (attempts, seconds) in [(3, 60), (4, 120), (5, 300), (6, 900), (7, 900), (255, 900)] {
            let retry_at = now + seconds * 1000;
            assert!(matches!(
                rest(attempts, retry_at, now + 1000),
                Err(VmmError::DiskStartResting { left }) if left.as_secs() == seconds - 1
            ));
            assert!(!rest(attempts, retry_at, retry_at).unwrap());
            // Someone who asks for the wake does not have to wait.
            assert!(reset_cold_retry(attempts, retry_at, now, true).unwrap());
            now = retry_at;
        }
        // The first tries follow quickly, also for that caller.
        for management in [false, true] {
            assert!(matches!(
                reset_cold_retry(2, 1100, 100, management),
                Err(VmmError::SleepBusy)
            ));
            assert!(!reset_cold_retry(2, 100, 100, management).unwrap());
        }
        // A clock that was set back does not hold a sandbox for longer.
        assert!(!rest(3, now, 0).unwrap());
    }

    #[test]
    fn departed_awake_vm_is_handled_by_the_ordinary_inventory() {
        assert_eq!(checkpoint_phase_after_departure(Phase::Awake), None);
    }

    #[test]
    fn startup_never_offers_a_consumed_checkpoint_again() {
        assert_eq!(
            checkpoint_phase_after_departure(Phase::Waking),
            Some(Phase::Failed)
        );
        assert_eq!(
            checkpoint_phase_after_departure(Phase::Loading),
            Some(Phase::Asleep)
        );
    }

    #[test]
    fn disabled_sleep_policy_rejects_an_idle_guest() {
        let policy = pp_profile::SleepPolicy {
            enabled: false,
            idle_seconds: std::num::NonZeroU32::MIN,
            max_sleep_seconds: std::num::NonZeroU32::MIN,
            allow_background: false,
            allow_connections: false,
        };
        assert!(!idle_for_sleep(
            &SandboxActivity {
                guest_operations: 0,
                background_processes: Some(0),
                network_may_be_active: Some(false),
                vmgenid: false,
                cpu_busy_percent: Some(0),
                changing_state: false,
            },
            policy
        ));
    }

    fn idle_report() -> SandboxActivity {
        SandboxActivity {
            guest_operations: 0,
            background_processes: Some(0),
            network_may_be_active: Some(false),
            vmgenid: true,
            cpu_busy_percent: Some(0),
            changing_state: false,
        }
    }

    fn idle_policy() -> pp_profile::SleepPolicy {
        pp_profile::SleepPolicy {
            enabled: true,
            idle_seconds: std::num::NonZeroU32::MIN,
            max_sleep_seconds: std::num::NonZeroU32::MIN,
            allow_background: false,
            allow_connections: false,
        }
    }

    #[test]
    fn idle_sleep_busy_guests_are_refused_even_with_allowances() {
        let policy = pp_profile::SleepPolicy {
            allow_background: true,
            allow_connections: true,
            ..idle_policy()
        };
        for report in [
            SandboxActivity {
                guest_operations: 1,
                ..idle_report()
            },
            SandboxActivity {
                changing_state: true,
                ..idle_report()
            },
        ] {
            assert_eq!(
                activity_refusal(&report, None, policy, TEST_LIMIT),
                Some(IdleSleepRefusal::Busy)
            );
        }
        let cpu = SandboxActivity {
            cpu_busy_percent: Some(6),
            ..idle_report()
        };
        assert_eq!(
            activity_refusal(&cpu, None, policy, TEST_LIMIT),
            Some(IdleSleepRefusal::CpuBusy)
        );
    }

    const IDLE_USAGE: ActivityUsage = ActivityUsage {
        sample_ms: 750,
        cpu_ms: 10,
        always_runnable: false,
        disk_kib: 0,
        parts: 5,
        disk_parts: 0,
    };

    #[test]
    fn small_background_work_does_not_keep_a_guest_awake() {
        // The guest still says 100 for older hosts.
        for usage in [
            IDLE_USAGE,
            // A journal commit, and the delayed write measured on AWS.
            ActivityUsage {
                disk_kib: 108,
                disk_parts: 1,
                ..IDLE_USAGE
            },
            ActivityUsage {
                disk_kib: 488,
                disk_parts: 2,
                ..IDLE_USAGE
            },
            // Idle Chromium: 8% of two vCPUs.
            ActivityUsage {
                cpu_ms: 120,
                ..IDLE_USAGE
            },
        ] {
            for vcpus in [1, 2, 64] {
                let limit = GuestLimit {
                    vcpus,
                    ..TEST_LIMIT
                };
                assert!(!limit.exceeded(100, Some(usage)), "{usage:?}");
            }
        }
    }

    #[test]
    fn sustained_work_keeps_a_guest_awake() {
        for usage in [
            // More than a fifth of one CPU, however many vCPUs there are.
            ActivityUsage {
                cpu_ms: 160,
                ..IDLE_USAGE
            },
            ActivityUsage {
                always_runnable: true,
                ..IDLE_USAGE
            },
            // Much data in one go, and little data all the time.
            ActivityUsage {
                disk_kib: IDLE_DISK_KIB + 1,
                disk_parts: 1,
                ..IDLE_USAGE
            },
            ActivityUsage {
                disk_kib: 12,
                disk_parts: 3,
                ..IDLE_USAGE
            },
        ] {
            for vcpus in [1, 2, 64] {
                let limit = GuestLimit {
                    vcpus,
                    ..TEST_LIMIT
                };
                assert!(limit.exceeded(0, Some(usage)), "{usage:?}");
            }
        }
        let strict = GuestLimit {
            cpu_percent: 5,
            ..TEST_LIMIT
        };
        assert!(strict.exceeded(
            0,
            Some(ActivityUsage {
                cpu_ms: 40,
                ..IDLE_USAGE
            })
        ));
    }

    #[test]
    fn an_impossible_sample_falls_back_to_the_older_reading() {
        for usage in [
            ActivityUsage {
                sample_ms: 0,
                ..IDLE_USAGE
            },
            ActivityUsage {
                sample_ms: 749,
                ..IDLE_USAGE
            },
            ActivityUsage {
                sample_ms: 3001,
                ..IDLE_USAGE
            },
            ActivityUsage {
                parts: 0,
                ..IDLE_USAGE
            },
            ActivityUsage {
                disk_parts: 6,
                ..IDLE_USAGE
            },
        ] {
            assert!(TEST_LIMIT.exceeded(100, Some(usage)), "{usage:?}");
            assert!(!TEST_LIMIT.exceeded(3, Some(usage)), "{usage:?}");
        }
        for sample_ms in [750, 3000] {
            let usage = ActivityUsage {
                sample_ms,
                ..IDLE_USAGE
            };
            assert!(!TEST_LIMIT.exceeded(100, Some(usage)), "{usage:?}");
        }
    }

    #[test]
    fn older_guests_are_judged_by_their_share_of_all_vcpus() {
        for (vcpus, percent, busy) in [
            (2, 5, false),
            (2, 7, false),
            (2, 10, false),
            (2, 11, true),
            (1, 20, false),
            (1, 21, true),
            // One busy thread in a large guest.
            (8, 13, true),
            (16, 7, true),
            // Never stricter than the fixed 5% before.
            (64, 5, false),
            // Work that never got a CPU, and any use of a disk.
            (1, 6, true),
            (1, 100, true),
        ] {
            let limit = GuestLimit {
                vcpus,
                ..TEST_LIMIT
            };
            assert_eq!(limit.exceeded(percent, None), busy, "{vcpus} {percent}");
        }
        let off = GuestLimit {
            vcpus: 1,
            cpu_percent: 100,
        };
        assert!(off.exceeded(100, None));
    }

    #[test]
    fn explicit_sleep_asks_a_busy_guest_again_but_not_forever() {
        let busy = || Err(VmmError::IdleSleepRefused(IdleSleepRefusal::CpuBusy));
        let wait = Duration::from_millis(300);
        let pause = Duration::from_millis(20);
        let least = Duration::from_millis(100);
        let mut calls = 0;
        retry_busy_guest(wait, pause, least, |_| {
            calls += 1;
            if calls < 3 { busy() } else { Ok(()) }
        })
        .unwrap();
        assert_eq!(calls, 3);

        let started = Instant::now();
        let mut calls = 0;
        let result = retry_busy_guest(wait, pause, least, |until| {
            calls += 1;
            // Only the first attempt may use the whole probe timeout. Every
            // other one ends with the wait and has time left when it starts.
            assert_eq!(until.is_none(), calls == 1);
            if let Some(until) = until {
                assert!(until <= Instant::now() + wait);
                assert!(until > Instant::now());
            }
            busy()
        });
        assert!(
            matches!(
                result,
                Err(VmmError::IdleSleepRefused(IdleSleepRefusal::CpuBusy))
            ),
            "{result:?}"
        );
        assert!(calls > 1);
        assert!(started.elapsed() < wait);

        // Too little time is left after the first attempt.
        let mut calls = 0;
        let result = retry_busy_guest(wait, pause, wait, |_| {
            calls += 1;
            busy()
        });
        assert!(matches!(
            result,
            Err(VmmError::IdleSleepRefused(IdleSleepRefusal::CpuBusy))
        ));
        assert_eq!(calls, 1);

        // Every other result ends it at once.
        let mut calls = 0;
        let result = retry_busy_guest(wait, pause, least, |_| {
            calls += 1;
            Err(VmmError::SleepBusy)
        });
        assert!(matches!(result, Err(VmmError::SleepBusy)));
        assert_eq!(calls, 1);
    }

    #[test]
    fn a_further_attempt_waits_for_the_guest_only_as_long_as_is_left() {
        assert_eq!(probe_timeout(false, None), PROBE_TIMEOUT);
        assert_eq!(probe_timeout(true, None), Duration::from_secs(5));
        let now = Instant::now();
        let left = probe_timeout(false, Some(now + Duration::from_secs(3)));
        assert!(left <= Duration::from_secs(3) && left > BUSY_GUEST_PROBE);
        assert_eq!(probe_timeout(false, Some(now)), BUSY_GUEST_PROBE);
    }

    #[test]
    fn idle_sleep_background_and_connections_require_their_own_allowances() {
        let background = SandboxActivity {
            background_processes: Some(1),
            ..idle_report()
        };
        let connections = SandboxActivity {
            network_may_be_active: Some(true),
            ..idle_report()
        };
        let policy = idle_policy();
        assert_eq!(
            activity_refusal(&background, None, policy, TEST_LIMIT),
            Some(IdleSleepRefusal::Background)
        );
        assert_eq!(
            activity_refusal(&connections, None, policy, TEST_LIMIT),
            Some(IdleSleepRefusal::Connections)
        );
        let allow_background = pp_profile::SleepPolicy {
            allow_background: true,
            ..policy
        };
        let allow_connections = pp_profile::SleepPolicy {
            allow_connections: true,
            ..policy
        };
        assert_eq!(
            activity_refusal(&background, None, allow_background, TEST_LIMIT),
            None
        );
        assert_eq!(
            activity_refusal(&connections, None, allow_connections, TEST_LIMIT),
            None
        );
        assert_eq!(
            activity_refusal(&background, None, allow_connections, TEST_LIMIT),
            Some(IdleSleepRefusal::Background)
        );
        assert_eq!(
            activity_refusal(&connections, None, allow_background, TEST_LIMIT),
            Some(IdleSleepRefusal::Connections)
        );
    }

    #[test]
    fn idle_sleep_missing_reports_fail_closed_even_with_allowances() {
        let policy = pp_profile::SleepPolicy {
            allow_background: true,
            allow_connections: true,
            ..idle_policy()
        };
        for report in [
            SandboxActivity {
                background_processes: None,
                ..idle_report()
            },
            SandboxActivity {
                network_may_be_active: None,
                ..idle_report()
            },
            SandboxActivity {
                cpu_busy_percent: None,
                ..idle_report()
            },
        ] {
            assert_eq!(
                activity_refusal(&report, None, policy, TEST_LIMIT),
                Some(IdleSleepRefusal::ActivityUnknown)
            );
        }
    }

    #[test]
    fn idle_sleep_cancel_or_restart_fences_earlier_attempts() {
        assert!(!idle_attempt_cancelled(100, 90, 99));
        assert!(idle_attempt_cancelled(100, 90, 100));
        assert!(idle_attempt_cancelled(100, 101, 99));
        assert!(!idle_attempt_cancelled(102, 101, 100));
    }

    #[test]
    fn idle_abort_budget_uses_slowest_recent_rate_without_large_extrapolation() {
        let now = Instant::now();
        let mut rates = SaveRates::default();
        assert_eq!(idle_abort_budget(2000, 500, &rates, now), IDLE_ABORT_LIMIT);
        rates.record(144, Duration::from_millis(200), 1.0, now);
        assert_eq!(rates.rate(144, now), 125);
        assert!(idle_abort_budget(6144 + 16, 500, &rates, now) > IDLE_ABORT_LIMIT);
        rates.record(1024, Duration::from_secs(2), 1.0, now);
        assert_eq!(rates.rate(1200, now), 512);
        assert_eq!(rates.rate(1300, now), 125);
        assert!(idle_abort_budget(6144, 500, &rates, now) > IDLE_ABORT_LIMIT);
        assert!(idle_abort_budget(2048, 100, &rates, now) > IDLE_ABORT_LIMIT);
        rates.record(1024, Duration::from_secs(4), 1.0, now);
        rates.record(1024, Duration::from_secs(2), 1.0, now);
        assert_eq!(rates.rate(1200, now), 256);
        rates.failed(1200, None, now);
        assert_eq!(rates.rate(1200, now), 62);
        assert_eq!(rates.rate(6144, now), 62);
        let later = now + SAVE_RATE_MAX_AGE + Duration::from_secs(1);
        assert_eq!(rates.rate(1200, later), 125);
        rates.record(500, Duration::from_secs(50), 1.0, later);
        assert_eq!(rates.rate(6144, later), 10);
    }

    #[test]
    fn a_slow_time_passes_or_ends_with_a_fast_large_save() {
        let now = Instant::now();
        let second = Duration::from_secs(1);
        let mut rates = SaveRates::default();
        assert!(rates.after_slow_time(now).is_none());
        rates.failed(3088, Some(20), now);
        assert_eq!(rates.slowed(100, now), 20);
        let later = rates.after_slow_time(now).unwrap();
        assert_eq!((later.slowed(100, now), later.rate(3088, now)), (100, 125));
        let passed = now + SAVE_RATE_MAX_AGE + second;
        assert!(rates.after_slow_time(passed).is_none());
        // Small saves, and large ones far below the limit, do not end it.
        rates.saved(100, 100, 300, 3 * second, 1.0, now);
        rates.saved(100, 100, 1040, 20 * second, 1.0, now);
        assert_eq!(rates.slowed(100, now), 20);
        rates.saved(100, 100, 1040, 10 * second, 1.0, now);
        assert_eq!(rates.slowed(100, now), 100);
    }

    #[test]
    fn only_a_save_that_shows_the_volume_ends_a_slow_time() {
        let now = Instant::now();
        let took = |speed: u64| Duration::from_millis(1040 * 1000 / speed);
        let mut rates = SaveRates::default();
        rates.failed(3088, Some(20), now);
        // At the limit of its own sandbox, on a volume that should do 500 MiB/s.
        rates.saved(100, 500, 1040, took(100), 1.0, now);
        assert_eq!((rates.slowed(500, now), rates.rate(3088, now)), (20, 20));
        // The volume itself does 100 MiB/s, so nobody may count on 500 yet.
        rates.saved(500, 500, 1040, took(100), 1.0, now);
        assert_eq!((rates.slowed(500, now), rates.rate(3088, now)), (100, 100));
        rates.saved(500, 500, 1040, took(400), 1.0, now);
        assert_eq!(rates.slowed(500, now), 400);
    }

    #[test]
    fn a_large_copy_at_its_own_pace_ends_a_slow_time() {
        let now = Instant::now();
        // The least time that a copy may take.
        let work = |mib| copy::CopyWork {
            bytes: mib * MIB,
            runs: 1,
        };
        let pace = |limit, mib| DiskLimit::new(limit, None).copy_time(work(mib), (0, 0));
        let slowed = |own, volume, mib, elapsed| {
            let (own, work) = (DiskLimit::new(own, None), work(mib));
            let mut rates = SaveRates::default();
            rates.copied(own, volume, work, elapsed);
            assert!(rates.failure.is_none() && rates.recent.is_empty());
            rates.failed(3088, Some(20), now);
            rates.copied(own, volume, work, elapsed);
            rates.slowed(volume, now)
        };
        // Saving the state and the last sync take a moment too.
        let moment = Duration::from_millis(500);
        assert!(slowed(100, 100, 900, pace(100, 900) + moment) >= 95);
        assert_eq!(slowed(100, 100, 900, pace(100, 900)), 100);
        // A small copy, or one that the disk or other sandboxes held up, does not.
        assert_eq!(slowed(100, 100, 500, pace(100, 500)), 20);
        assert_eq!(slowed(100, 100, 900, pace(100, 900) * 3 / 2), 20);
        assert_eq!(slowed(100, 100, 900, pace(100, 900) * 9 / 8), 20);
        // The disk did 60 MiB/s. With the share of others that looked like 80.
        assert_eq!(
            slowed(100, 100, 1024, Duration::from_secs_f64(1024.0 / 60.0)),
            20
        );
        // A disk that is fast enough without that share still does.
        assert_eq!(slowed(500, 500, 900, pace(500, 900) * 2), 187);
        // Nor does one at the lower limit of its own sandbox.
        assert_eq!(slowed(40, 500, 900, pace(40, 900)), 20);
        // It shows no more than what it was allowed to use.
        assert_eq!(slowed(125, 500, 900, pace(125, 900)), 125);
        assert_eq!(slowed(500, 500, 900, pace(500, 900)), 500);
    }

    #[test]
    fn a_save_that_ran_out_of_time_is_forgotten_as_predicted() {
        let now = Instant::now();
        let passed = now + SAVE_RATE_MAX_AGE + Duration::from_secs(1);
        let mut rates = SaveRates {
            measured: Some((now, 500)),
            ..SaveRates::default()
        };
        rates.failed(3088, Some(20), now);
        assert!(idle_abort_budget(3088, 500, &rates, now) > IDLE_ABORT_LIMIT);
        let later = rates.after_slow_time(now).unwrap();
        let predicted = idle_abort_budget(3088, 500, &later, now);
        assert!(predicted <= IDLE_ABORT_LIMIT);
        // Once the time has passed, the real plan is the predicted one.
        assert_eq!(idle_abort_budget(3088, 500, &rates, passed), predicted);
        // Without a measurement, the disk may be measured again.
        rates.measured = None;
        let known = NonZeroU32::new(500);
        assert!(!rates.worth_measuring(known, 3088, now));
        assert!(rates.worth_measuring(known, 3088, passed));
    }

    #[test]
    fn small_sparse_saves_do_not_disturb_the_speed_estimate() {
        let now = Instant::now();
        // A 125 MiB/s disk with 600 ms of fixed work per save.
        let took = |mib: u64| Duration::from_millis(600 + mib * 1000 / 125);
        for saved in [16, 60, 200, 500] {
            let mut rates = SaveRates::default();
            rates.record(saved, took(saved), 1.0, now);
            assert_eq!(rates.rate(1040, now), 125, "{saved} MiB");
            assert!(idle_abort_budget(1040, 1000, &rates, now) <= IDLE_ABORT_LIMIT);
        }
        // A disk that really is slow still lowers the estimate.
        let mut rates = SaveRates::default();
        rates.record(60, Duration::from_secs(7), 1.0, now);
        assert_eq!(rates.rate(1040, now), 10);
        // A 2 GiB guest is judged by the memory its save will write.
        let rates = SaveRates::default();
        assert!(idle_abort_budget(2064, 1000, &rates, now) > IDLE_ABORT_LIMIT);
        assert!(idle_abort_budget(216, 1000, &rates, now) <= IDLE_ABORT_LIMIT);
    }

    #[test]
    fn untouched_memory_is_skipped_only_without_swap_or_a_second_slot() {
        let cgroup = tempfile::tempdir().unwrap();
        let set = |name: &str, value: &str| fs::write(cgroup.path().join(name), value).unwrap();
        assert!(!written_memory_is_resident(1024, cgroup.path()));
        set("memory.swap.max", "0\n");
        assert!(!written_memory_is_resident(1024, cgroup.path()));
        set("memory.swap.current", "0\n");
        assert!(written_memory_is_resident(1024, cgroup.path()));
        assert!(written_memory_is_resident(3072, cgroup.path()));
        assert!(!written_memory_is_resident(3073, cgroup.path()));
        set("memory.swap.current", "4096\n");
        assert!(!written_memory_is_resident(1024, cgroup.path()));
        set("memory.swap.current", "0\n");
        set("memory.swap.max", "max\n");
        assert!(!written_memory_is_resident(1024, cgroup.path()));
    }

    const GP3: DiskLimit = DiskLimit {
        mib_per_sec: 125,
        iops: 3000,
        assumed_iops: false,
    };

    fn plan(capture: Capture, pause: u64) -> CapturePlan {
        CapturePlan {
            capture,
            save_mib: 0,
            abort: Duration::ZERO,
            pause: Duration::from_secs(pause),
        }
    }

    #[test]
    fn the_cheaper_capture_that_can_finish_goes_first() {
        // Measured on AWS with a default gp3 volume. In the first two, a repeat
        // sleep paused the guest for less time than a full one: 4 instead of 28
        // seconds, and 0.4 instead of 8.5. In the others it took longer: 17
        // instead of 13, and 67 instead of 34.
        for (guest_mib, save_mib, stored_mib, pieces, changed_runs, changed_blocks, capture) in [
            // An idle browser with the most writes and pieces of 20 sleeps.
            (2048, 333, 539, 8_232, 4_000, 3_700, Capture::OnBase),
            // The same with the old image still in the page cache.
            (2048, 900, 539, 12_000, 4_000, 3_700, Capture::OnBase),
            // An idle agent.
            (1024, 30, 81, 1_159, 600, 450, Capture::OnBase),
            // An agent that changed 5% of its memory in single pages.
            (1024, 85, 725, 4_484, 13_100, 7_900, Capture::Full),
            // A guest that changed 20% of 1.8 GiB in single pages.
            (3072, 434, 1_994, 500, 75_000, 29_300, Capture::Full),
        ] {
            let work = RepeatWork {
                save_mib,
                changed_runs,
                changed_blocks,
                stored_mib,
                pieces,
                reflink: reflink_time(pieces),
            };
            let repeat = CapturePlan {
                pause: work.pause(GP3, GP3),
                ..plan(Capture::OnBase, 0)
            };
            let full = CapturePlan {
                pause: capture_pause_budget(guest_mib + STATE_BUDGET_MIB, 125, 125),
                ..plan(Capture::Full, 0)
            };
            let too_many = pieces > guest_mib * MIB / extents::PIECE;
            let first = order_plans(repeat, full, too_many, false)[0];
            assert_eq!(first.capture, capture, "{work:?} {repeat:?} {full:?}");
        }

        let first = |repeat, pieces, slow| {
            let plans = order_plans(
                plan(Capture::OnBase, repeat),
                plan(Capture::Full, 44),
                pieces,
                slow,
            );
            (plans[0].capture, plans.len())
        };
        assert_eq!(first(20, false, false), (Capture::OnBase, 2));
        assert_eq!(first(45, false, false), (Capture::Full, 2));
        assert_eq!(first(20, true, false), (Capture::Full, 2));
        assert_eq!(first(20, false, true), (Capture::Full, 1));
    }

    #[test]
    fn a_request_may_wait_for_the_reflink_and_every_scattered_write() {
        let work = RepeatWork {
            save_mib: 300,
            changed_runs: 45_000,
            reflink: Duration::from_secs(2),
            ..RepeatWork::default()
        };
        let abort = |work: RepeatWork| work.abort(Duration::from_secs(7), GP3, 1.0).as_millis();
        assert_eq!(abort(work), 21_400);
        let few = RepeatWork {
            changed_runs: 100,
            ..work
        };
        assert_eq!(abort(few), 9_000);
    }

    #[test]
    fn a_slower_disk_also_takes_longer_for_scattered_writes() {
        let now = Instant::now();
        for (slower, runs) in [(1, 45_000), (4, 15_000), (4, 45_000)] {
            let work = RepeatWork {
                save_mib: runs / 256,
                changed_runs: runs,
                ..RepeatWork::default()
            };
            let took = GP3.time(work.save_mib, runs) * slower;
            let mut rates = SaveRates::default();
            let share = GP3.sequential_share(work.save_mib, runs);
            rates.record(work.save_mib, took, share, now);
            let save = idle_abort_budget(work.save_mib, 125, &rates, now);
            let abort = work.abort(save, GP3, rates.slowdown(GP3, work.save_mib, now));
            let real = (took + IDLE_RESUME_ALLOWANCE).as_secs_f64();
            assert!(
                (abort.as_secs_f64() / real - 1.0).abs() < 0.1,
                "{abort:?} {real}"
            );
            let later = now + SAVE_RATE_MAX_AGE + Duration::from_secs(1);
            assert_eq!(rates.slowdown(GP3, work.save_mib, later), 1.0);
        }
        // A node with the default bandwidth and no limit on operations.
        let write = DiskLimit::new(500, None);
        assert_eq!(write.operations(0, 48_000), Duration::from_secs(4));
        let mut rates = SaveRates::default();
        assert_eq!(rates.slowdown(write, 100, now), 4.0);
        rates.record(1000, Duration::from_secs(2), 1.0, now);
        assert_eq!(rates.slowdown(write, 1000, now), 1.0);
    }

    #[test]
    fn a_measured_fast_disk_raises_the_assumed_speed() {
        let now = Instant::now();
        let known = NonZeroU32::new(500);
        let write = DiskLimit::new(500, Some(12_000));
        let work = RepeatWork {
            save_mib: 2_100,
            changed_runs: 60_000,
            ..RepeatWork::default()
        };
        let abort_on = |write: DiskLimit, rates: &SaveRates, at| {
            let save = idle_abort_budget(work.save_mib, 500, rates, at);
            work.abort(save, write, rates.slowdown(write, work.save_mib, at))
        };
        let abort = |rates: &SaveRates, at| abort_on(write, rates, at);
        let mut rates = SaveRates::default();
        assert!(abort(&rates, now) > IDLE_ABORT_LIMIT);
        assert!(rates.worth_measuring(known, work.save_mib, now));
        // The volume's limit is unknown, or leaves nothing to find.
        assert!(!rates.worth_measuring(None, work.save_mib, now));
        assert!(!rates.worth_measuring(NonZeroU32::new(125), work.save_mib, now));

        rates.measuring_since = Some(now);
        assert!(!rates.worth_measuring(known, work.save_mib, now));
        rates.measured = Some((now, 500));
        assert!(abort(&rates, now) <= IDLE_ABORT_LIMIT);
        // Much bandwidth says nothing about operations nobody configured.
        assert!(abort_on(DiskLimit::new(500, None), &rates, now) > IDLE_ABORT_LIMIT);
        // A slow measurement changes nothing.
        rates.measured = Some((now, 20));
        assert_eq!(abort(&rates, now), abort(&SaveRates::default(), now));

        // A small save has too much fixed work to disprove the measurement.
        rates.measured = Some((now, 500));
        rates.record(300, Duration::from_millis(2_500), 1.0, now);
        assert_eq!(rates.rate(1_650, now), 500);
        // Even a slow one counts only while it is recent.
        let later = now + SAVE_RATE_MAX_AGE + Duration::from_secs(1);
        let mut small = SaveRates {
            measured: rates.measured,
            ..SaveRates::default()
        };
        small.record(300, Duration::from_secs(6), 1.0, now);
        assert!(small.rate(1_650, now) < 125);
        assert_eq!(small.rate(1_650, later), 500);
    }

    #[test]
    fn a_slow_large_save_counts_for_more_than_any_later_measurement() {
        let now = Instant::now();
        let known = NonZeroU32::new(500);
        let later = now + 2 * DISK_SPEED_MAX_AGE;
        let mut rates = SaveRates::default();
        rates.record(1_650, Duration::from_secs(15), 1.0, now);
        assert!(!rates.worth_measuring(known, 1_650, later));
        rates.measured = Some((later, 500));
        assert_eq!(rates.rate(1_650, later), 125);
        // The last eight large saves decide.
        for _ in 0..SAVE_RATE_SAMPLES {
            rates.record(1_650, Duration::from_secs(4), 1.0, later);
        }
        assert!(rates.worth_measuring(known, 1_650, later));
        assert_eq!(rates.rate(4_000, later), 412);
    }

    #[test]
    fn small_saves_never_hide_a_slow_large_one() {
        let now = Instant::now();
        let mut rates = SaveRates::default();
        rates.record(1_650, Duration::from_secs(15), 1.0, now);
        let mut later = now;
        for _ in 0..2 * SAVE_RATE_SAMPLES {
            later += 2 * SAVE_RATE_MAX_AGE;
            rates.record(60, Duration::from_secs(3), 1.0, later);
        }
        later += 2 * SAVE_RATE_MAX_AGE;
        assert!(!rates.worth_measuring(NonZeroU32::new(500), 1_650, later));
        rates.measured = Some((later, 500));
        assert_eq!(rates.rate(1_650, later), 125);
    }

    #[test]
    fn a_sandbox_with_its_own_limit_never_slows_the_others() {
        let now = Instant::now();
        let mut rates = SaveRates {
            measured: Some((now, 500)),
            ..Default::default()
        };
        // 1,040 MiB at 40 MiB/s, on a volume that does 500.
        rates.saved(40, 500, 1_040, Duration::from_secs(26), 1.0, now);
        rates.ran_out_of_time(40, 500, 1_040, Some(38), now);
        // Nobody knows how fast this one was.
        rates.ran_out_of_time(40, 500, 1_040, None, now);
        assert_eq!(rates.rate(1_040, now), 500);
        // The volume gave it far less than it may use.
        rates.ran_out_of_time(40, 500, 1_040, Some(12), now);
        assert_eq!(rates.rate(1_040, now), 12);
        let mut rates = SaveRates::default();
        rates.saved(40, 500, 1_040, Duration::from_secs(52), 1.0, now);
        assert_eq!(rates.rate(1_040, now), 20);
        let mut rates = SaveRates::default();
        rates.saved(500, 500, 1_040, Duration::from_secs(26), 1.0, now);
        assert_eq!(rates.rate(1_040, now), 40);
    }

    #[test]
    fn only_memory_that_must_be_saved_counts_for_the_pause() {
        let seconds = Duration::as_secs;
        let slow = DiskLimit::new(20, Some(3_000));
        let read = DiskLimit::new(500, None);
        // 3 GiB at 20 MiB/s cannot be saved in two minutes.
        let full = capture_pause_budget(3_088, 20, 500);
        assert!(full > MAX_CAPTURE_PAUSE);
        // 512 MiB of it was touched, in single pages at worst.
        let touched = fresh_pause(full, 528, slow, read);
        assert_eq!(seconds(&touched), 45 + 11 + 10 + 1);
        // Too many single pages, and all of it, still count as a full save.
        assert_eq!(fresh_pause(full, 3_088, slow, read), full);
        let choose = |plans, automatic| choose_plan(plans, automatic, |_| Ok(()));
        // A repeat sleep is not refused because a full save would not fit.
        let plans = || vec![plan(Capture::Full, 151), plan(Capture::OnBase, 40)];
        assert_eq!(choose(plans(), true).unwrap().capture, Capture::OnBase);
        let full = CapturePlan {
            save_mib: 16_400,
            ..plan(Capture::Full, 174)
        };
        assert!(matches!(
            choose(vec![full], false),
            Err(VmmError::SleepTooSlow { mib: 16_400 })
        ));
        // A faster disk could still allow the repeat sleep, so it is measured.
        let repeat = CapturePlan {
            abort: IDLE_ABORT_LIMIT * 2,
            ..plan(Capture::OnBase, 40)
        };
        for plans in [vec![full, repeat], vec![repeat, full]] {
            assert!(matches!(
                choose(plans, true),
                Err(VmmError::IdleSleepRefused(IdleSleepRefusal::AbortTooSlow))
            ));
        }
    }

    #[test]
    fn a_copy_shares_the_disk_with_running_sandboxes() {
        let limit = DiskLimit::new(100, Some(1_000));
        let time = |mib, runs, others: (u64, u64)| {
            let work = copy::CopyWork {
                bytes: mib * MIB,
                runs,
            };
            limit
                .copy_time(work, (others.0 * MIB, others.1))
                .as_secs_f64()
        };
        assert_eq!(time(0, 0, (900, 0)), 0.0);
        assert_eq!(time(300, 0, (0, 0)), 4.0);
        assert_eq!(time(300, 0, (300, 0)), 6.0);
        assert_eq!(time(300, 0, (9_000, 0)), 12.0);
        // Many small pieces take operations, and so do the others.
        assert_eq!(time(1, 2_996, (0, 0)), 4.0);
        assert_eq!(time(1, 2_996, (0, 3_000)), 6.0);
    }

    #[test]
    fn only_a_refused_memory_file_means_that_the_state_is_saved() {
        let answer = |text: &str| only_state_saved(Err(io::Error::other(text.to_owned())));
        assert!(
            answer(
                "400: Cannot perform open on the memory backing file: Is a directory (os error 21)"
            )
            .is_ok()
        );
        for other in [
            "400: Cannot perform open on the snapshot backing file: Is a directory (os error 21)",
            "400: Cannot perform open on the memory backing file: No space left on device",
            "timed out",
        ] {
            assert!(answer(other).is_err());
        }
        assert!(only_state_saved(Ok(serde_json::Value::Null)).is_err());
    }

    #[test]
    fn a_save_is_no_faster_than_its_sandbox_may_write() {
        assert_eq!(sandbox_write_limit(500, None), 500);
        assert_eq!(sandbox_write_limit(500, NonZeroU32::new(60)), 60);
        assert_eq!(sandbox_write_limit(125, NonZeroU32::new(300)), 125);
    }

    #[test]
    fn a_save_that_ran_out_of_time_counts_what_it_wrote() {
        let cgroup = tempfile::tempdir().unwrap();
        fs::write(
            cgroup.path().join("io.stat"),
            "253:0 rbytes=9 wbytes=1048576 rios=1 wios=256 dbytes=0 dios=0\n259:0 rbytes=9 wbytes=1048576 rios=1 wios=300 dbytes=0 dios=0\n",
        )
        .unwrap();
        assert_eq!(disk_writes(cgroup.path()).unwrap(), (MIB, 300));

        let reached = |mib: u64, pieces: u64, seconds| {
            reached_rate(
                GP3,
                (7, 7),
                (mib * MIB + 7, pieces + 7),
                Duration::from_secs(seconds),
            )
        };
        assert_eq!(reached(1_200, 2_400, 120), Some(10));
        assert_eq!(reached(0, 0, 120), Some(0));
        assert_eq!(reached(1, 1, 5), None);
        // 30,000 single pages in ten seconds are all that this disk can do.
        assert!(reached(117, 30_000, 11).unwrap() > 100);

        let now = Instant::now();
        let after = |reached| {
            let mut rates = SaveRates::default();
            rates.failed(1_040, reached, now);
            rates.rate(1_040, now)
        };
        assert_eq!(after(Some(10)), 10);
        assert_eq!(after(Some(0)), 1);
        // Ran out of time all the same, so not faster than half the estimate.
        assert_eq!(after(Some(100)), 62);
        assert_eq!(after(None), 62);
    }

    #[test]
    fn scattered_writes_do_not_look_like_a_slow_disk() {
        let now = Instant::now();
        let rate = |seconds, mib, pieces| {
            let mut rates = SaveRates::default();
            let share = GP3.sequential_share(mib, pieces);
            rates.record(mib, Duration::from_secs(seconds), share, now);
            rates.rate(mib, now)
        };
        // 15,000 single pages take five seconds at 3,000 a second.
        assert_eq!(rate(5, 60, 15_000), 125);
        // The same save on a disk that is six times slower shows.
        assert!(rate(30, 60, 15_000) < 40);
        assert!(rate(20, 600, 0) <= 30);
    }

    #[test]
    fn devices_that_change_guest_memory_are_found() {
        let config = |name: &str| {
            let mut config = json!({"machine-config": {}, "balloon": null});
            config[name] = json!({"any": 1});
            has_memory_device(&config)
        };
        assert!(!config("drives"));
        assert!(config("balloon"));
        assert!(config("memory-hotplug"));
        assert!(has_memory_device(&json!({})));
    }

    #[test]
    fn a_repeat_save_is_estimated_from_what_it_can_write() {
        // An idle 2 GiB guest: 90 MiB changed, 40 MiB read, 150 MiB stored.
        let write = on_base_write(90 * MIB, 40 * MIB, 150 * MIB);
        assert_eq!(write, 280 * MIB);
        assert_eq!(on_base_write(u64::MAX, 1, 1), u64::MAX);
        let rates = SaveRates::default();
        let budget = |mib| idle_abort_budget(mib, 125, &rates, Instant::now());
        assert!(budget(write / MIB + STATE_BUDGET_MIB) <= IDLE_ABORT_LIMIT);
        assert!(budget(2048 + STATE_BUDGET_MIB) > IDLE_ABORT_LIMIT);
    }

    #[test]
    fn a_journal_without_memory_can_be_read_by_the_previous_release() {
        let mut journal: Journal =
            serde_json::from_str(include_str!("sleep/format-1.json")).unwrap();
        journal.compatibility.checkpoint_format = Some(super::super::SLEEP_CHECKPOINT_FORMAT);
        journal.forget_memory();
        assert_eq!((journal.memory_bytes, journal.state_bytes), (0, 0));
        assert_eq!(journal.compatibility.checkpoint_format, Some(1));
        // Releases before versioned checkpoints compare the executable.
        journal.compatibility.checkpoint_format = None;
        journal.forget_memory();
        assert_eq!(journal.compatibility.checkpoint_format, None);
    }

    #[test]
    fn idle_sleep_old_reports_cannot_authorize_a_pause() {
        let sample = Instant::now();
        assert!(idle_report_is_fresh(sample, sample + IDLE_PROBE_FRESHNESS));
        assert!(!idle_report_is_fresh(
            sample,
            sample + IDLE_PROBE_FRESHNESS + Duration::from_millis(1)
        ));
    }

    #[test]
    fn sleep_read_checks_retry_only_interrupted_replies() {
        use std::cell::Cell;

        for (kind, expected) in [
            (io::ErrorKind::UnexpectedEof, 2),
            (io::ErrorKind::ConnectionReset, 2),
            (io::ErrorKind::PermissionDenied, 1),
        ] {
            let attempts = Cell::new(0);
            let error = retry_sleep_check(Duration::from_secs(1), |remaining| {
                assert!(remaining <= Duration::from_secs(1));
                attempts.set(attempts.get() + 1);
                Err::<(), _>(io::Error::from(kind))
            })
            .unwrap_err();
            assert_eq!(attempts.get(), expected);
            assert_eq!(error.kind(), kind);
            assert_eq!(
                matches!(probe_error(error), VmmError::SleepBusy),
                expected == 2
            );
        }
    }

    #[test]
    fn sleep_capture_accounts_for_both_write_and_verification() {
        let budget = capture_pause_budget(4 * 1024 + STATE_BUDGET_MIB, 125, 125);
        assert_eq!(budget, Duration::from_secs(76));
        assert!(capture_pause_budget(4 * 1024 + STATE_BUDGET_MIB, 125, 75) > budget);
        assert!(capture_pause_budget(4 * 1024, 25, 125) > MAX_CAPTURE_PAUSE);
        // The zero scan gets what the write left over, never verification time.
        let verify = verify_time(4 * 1024 + STATE_BUDGET_MIB, 125);
        assert_eq!(verify, Duration::from_secs(33));
        let scan = |limit, save| zero_scan_deadline(limit, verify, Duration::from_secs(save));
        assert_eq!(scan(budget, 10), Duration::from_secs(38));
        assert_eq!(scan(verify, 10), Duration::ZERO);
        // A slow save means verification needs as long again.
        assert_eq!(scan(MAX_CAPTURE_PAUSE, 45), Duration::from_secs(70));
        // A slow disk may use more than the budget, but never the lease margin.
        assert_eq!(pause_limit(None), MAX_CAPTURE_PAUSE);
        assert_eq!(
            pause_limit(Some(Duration::from_secs(600))),
            MAX_CAPTURE_PAUSE
        );
        assert_eq!(
            pause_limit(Some(Duration::from_secs(100))),
            Duration::from_secs(85)
        );
        assert_eq!(pause_limit(Some(Duration::from_secs(10))), Duration::ZERO);
    }

    #[test]
    fn replacing_a_checkpoint_invalidates_cached_integrity() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        fs::write(root.join(SLEEP_MEMORY), b"memory").unwrap();
        fs::write(root.join(SLEEP_VMSTATE), b"state").unwrap();
        let expected = snapshot_digests(root, false).unwrap();
        let cache = Mutex::new(None);
        assert!(verified_snapshot(root, &cache, Some(&expected), false).unwrap());
        let original = cache.lock().unwrap().as_ref().unwrap().stamps[0]
            .metadata
            .inode;
        fs::write(root.join("replacement"), b"tamper").unwrap();
        fs::rename(root.join("replacement"), root.join(SLEEP_MEMORY)).unwrap();
        assert!(!verified_snapshot(root, &cache, Some(&expected), false).unwrap());
        assert_ne!(
            cache.lock().unwrap().as_ref().unwrap().stamps[0]
                .metadata
                .inode,
            original
        );
    }

    #[test]
    #[ignore = "requires a root-owned sleep journal"]
    fn recovery_cleanup_never_removes_an_offered_checkpoint() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("root");
        fs::create_dir(&root).unwrap();
        let mut journal: Journal =
            serde_json::from_str(include_str!("sleep/format-1.json")).unwrap();
        journal.memory_bytes = 6;
        let names = [root.join(SLEEP_MEMORY), root.join(SLEEP_VMSTATE)];
        for (phase, resumable, incomplete, consume) in [
            (Phase::Asleep, false, false, false),
            (Phase::Loading, false, false, false),
            (Phase::Waking, true, false, true),
            (Phase::Waking, false, true, false),
            (Phase::Failed, false, true, false),
            (Phase::Capturing, false, true, false),
        ] {
            journal.phase = phase;
            journal.resume_checkpoint = resumable;
            journal.save(directory.path()).unwrap();
            for (reason, permitted) in [
                (RemoveCheckpoint::Incomplete, incomplete),
                (RemoveCheckpoint::Consume, consume),
                (RemoveCheckpoint::Authorized, true),
            ] {
                for name in &names {
                    fs::write(name, b"memory").unwrap();
                }
                assert_eq!(discard_files(&root, reason).is_ok(), permitted, "{phase:?}");
                for name in &names {
                    assert_eq!(name.exists(), !permitted, "{phase:?}");
                }
            }
        }
        // A checkpoint offered again gets a full set of guest tries.
        journal.phase = Phase::Waking;
        journal.resume_checkpoint = true;
        journal.guest_wake_attempts = 2;
        for name in &names {
            fs::write(name, b"memory").unwrap();
        }
        normalize_departed_journal(directory.path(), &root, &mut journal).unwrap();
        let saved = read_journal(directory.path()).unwrap().unwrap();
        assert_eq!(saved.phase, Phase::Asleep);
        assert_eq!(saved.guest_wake_attempts, 0);
        // A damaged or missing record cannot prove that the image is unwanted.
        for damaged in [true, false] {
            if damaged {
                fs::write(directory.path().join(JOURNAL), b"{").unwrap();
            } else {
                fs::remove_file(directory.path().join(JOURNAL)).unwrap();
            }
            for name in &names {
                fs::write(name, b"memory").unwrap();
            }
            assert!(discard_files(&root, RemoveCheckpoint::Incomplete).is_err());
            assert!(discard_files(&root, RemoveCheckpoint::Consume).is_err());
            assert!(names.iter().all(|name| name.exists()));
        }
    }

    // A node with one sandbox whose process is `command`, and whose journal says
    // that it is awake.
    fn node_with_awake_journal(
        root: &Path,
        command: &mut Command,
    ) -> (Firecracker, Uuid, Arc<Machine>) {
        let node = crate::firecracker::retained::hold_tests::fixture_driver(root);
        let directory = root.join("jail");
        fs::create_dir_all(directory.join("root")).unwrap();
        let process = Process::new(command.spawn().unwrap()).unwrap();
        let vm = Arc::new(crate::firecracker::tests::test_machine_with_process(
            &directory, process,
        ));
        let mut journal: Journal =
            serde_json::from_str(include_str!("sleep/format-1.json")).unwrap();
        journal.id = Uuid::new_v4();
        journal.phase = Phase::Awake;
        journal.lease = None;
        journal.save(&directory).unwrap();
        node.machines().unwrap().insert(journal.id, Arc::clone(&vm));
        (node, journal.id, vm)
    }

    #[test]
    fn a_failed_sandbox_never_stays_awake_in_its_journal() {
        let root = tempfile::tempdir().unwrap();
        let (node, _, vm) = node_with_awake_journal(root.path(), &mut Command::new("true"));
        vm.process
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .terminate()
            .unwrap();
        // It was given up when nothing could be written.
        vm.set_sleep_state(Some(SleepState::Failed));
        FAIL_RECOVERY_WRITE.with(|fail| fail.set(true));
        let failed = node.expire_sleep(&vm);
        FAIL_RECOVERY_WRITE.with(|fail| fail.set(false));
        // An error makes the reaper try again.
        assert!(failed.is_err());
        assert!(!keeps_jail(&vm.directory).unwrap());
        node.expire_sleep(&vm).unwrap();
        assert!(keeps_jail(&vm.directory).unwrap());
        assert_eq!(vm.sleep_state(), Some(SleepState::Failed));
    }

    // The journal was written, and then syncing its folder failed.
    #[test]
    fn a_guest_that_runs_again_is_not_stopped_for_a_failed_sync() {
        for restarted in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let (node, id, vm) =
                node_with_awake_journal(root.path(), Command::new("sleep").arg("30"));
            vm.set_sleep_state(Some(SleepState::Sleeping));
            vm.guest_operations.store(BLOCK_GUESTS, Ordering::Release);
            if restarted {
                vm.finishing_save.store(true, Ordering::Release);
                let state = Err(io::Error::from_raw_os_error(libc::EIO));
                assert!(node.end_interrupted_save(id, &vm, state, true).unwrap());
            } else {
                node.expire_sleep(&vm).unwrap();
            }
            assert!(vm.alive().unwrap(), "{restarted}");
            assert_eq!(vm.sleep_state(), None);
            assert_eq!(vm.guest_operations.load(Ordering::Acquire), 0);
            vm.terminate_process().unwrap();
        }
    }

    // The journal says that a save began. Either the guest was never paused, or it
    // runs again and the cleanup failed.
    #[test]
    fn a_running_guest_is_not_stopped_for_a_leftover_save() {
        use std::io::Write;
        for deleted in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let (node, _, vm) =
                node_with_awake_journal(root.path(), Command::new("sleep").arg("30"));
            let listener =
                std::os::unix::net::UnixListener::bind(vm.root().join("api.sock")).unwrap();
            thread::spawn(move || {
                for stream in listener.incoming() {
                    let mut stream = stream.unwrap();
                    let _ = stream.read(&mut [0; 1024]);
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 19\r\n\r\n{\"state\":\"Running\"}",
                    );
                }
            });
            let mut journal = read_journal(&vm.directory).unwrap().unwrap();
            journal.phase = Phase::Capturing;
            journal.save(&vm.directory).unwrap();
            let image = vm.root().join(SLEEP_MEMORY);
            vm.set_sleep_state(Some(SleepState::Sleeping));
            vm.guest_operations.store(BLOCK_GUESTS, Ordering::Release);
            // This cannot be cleaned up yet.
            fs::create_dir(&image).unwrap();
            assert!(node.expire_sleep(&vm).is_err());
            assert!(vm.alive().unwrap());
            assert_eq!(vm.sleep_state(), Some(SleepState::Sleeping));
            fs::remove_dir(&image).unwrap();
            if deleted {
                node.stop_transition_for_delete(&vm).unwrap();
                assert!(!vm.alive().unwrap());
                assert_eq!(vm.sleep_state(), Some(SleepState::Failed));
                continue;
            }
            fs::write(&image, b"unfinished").unwrap();
            node.expire_sleep(&vm).unwrap();
            assert!(vm.alive().unwrap());
            assert!(!image.exists());
            assert_eq!(vm.sleep_state(), None);
            assert_eq!(vm.guest_operations.load(Ordering::Acquire), 0);
            assert!(!keeps_jail(&vm.directory).unwrap());
            vm.terminate_process().unwrap();
        }
    }

    // A node restart records the interrupted save as aborting.
    #[test]
    fn a_delete_ends_a_given_up_save_also_after_a_node_restart() {
        for phase in [Phase::Capturing, Phase::AbortingCapture] {
            let root = tempfile::tempdir().unwrap();
            let (node, _, vm) =
                node_with_awake_journal(root.path(), Command::new("sleep").arg("30"));
            let mut journal = read_journal(&vm.directory).unwrap().unwrap();
            journal.phase = phase;
            journal.save(&vm.directory).unwrap();
            vm.set_sleep_state(Some(SleepState::Sleeping));
            assert!(!vm.finishing_save.load(Ordering::Acquire));
            node.stop_transition_for_delete(&vm).unwrap();
            assert!(!vm.alive().unwrap(), "{phase:?}");
            assert_eq!(vm.sleep_state(), Some(SleepState::Failed), "{phase:?}");
        }
    }

    #[test]
    fn a_journal_that_cannot_be_read_stops_the_start_and_not_the_guest() {
        let root = tempfile::tempdir().unwrap();
        let (node, id, vm) = node_with_awake_journal(root.path(), Command::new("sleep").arg("30"));
        node.resume_interrupted_sleeps().unwrap();
        // Reading anything below a file fails with an I/O error.
        let file = root.path().join("file");
        fs::write(&file, []).unwrap();
        let mut vm = Arc::into_inner({
            node.machines().unwrap().remove(&id);
            vm
        })
        .unwrap();
        vm.directory = file.clone();
        let vm = Arc::new(vm);
        node.machines().unwrap().insert(id, Arc::clone(&vm));
        let error = node.resume_interrupted_sleeps().unwrap_err().to_string();
        let named = file.join(JOURNAL).display().to_string();
        assert!(error.contains(&named), "{error}");
        assert!(vm.alive().unwrap());
        assert_eq!(vm.sleep_state(), None);
        let error = keeps_jail(&file).unwrap_err().to_string();
        assert!(error.contains(&named), "{error}");
        vm.terminate_process().unwrap();
    }

    // Run as root, or in a user namespace, to cover trusted jails as well.
    #[test]
    fn damaged_records_never_stop_startup() {
        let root = tempfile::tempdir().unwrap();
        let instances = root.path().join("instances");
        let cgroups = root.path().join("cgroups");
        fs::create_dir(&instances).unwrap();
        fs::create_dir(&cgroups).unwrap();
        let broken = Uuid::new_v4();
        let jail = instances.join(broken.to_string());
        let upper = jail.join("root").join(rootfs::UPPER);
        fs::create_dir_all(upper.parent().unwrap()).unwrap();
        fs::set_permissions(&jail, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(&upper, b"disk").unwrap();
        for name in [JOURNAL, "vm.json", "retain.json"] {
            fs::write(jail.join(name), b"{\"id\":").unwrap();
            fs::set_permissions(jail.join(name), fs::Permissions::from_mode(0o600)).unwrap();
        }
        for _ in 0..3 {
            assert!(
                recover(&instances, &cgroups, Uuid::nil(), &HashSet::new())
                    .unwrap()
                    .is_empty()
            );
            assert!(vm_entries(&instances).unwrap().is_empty());
        }
        let preserved = fs::read_dir(&instances).unwrap().flatten().next().unwrap();
        assert_eq!(
            fs::read(preserved.path().join("root").join(rootfs::UPPER)).unwrap(),
            b"disk"
        );

        assert!(damaged_record(&io::Error::other("invalid VM record")));
        assert!(damaged_record(&io::ErrorKind::UnexpectedEof.into()));
        assert!(!damaged_record(&io::Error::from_raw_os_error(libc::ENOSPC)));
        assert!(!damaged_record(&io::Error::from_raw_os_error(libc::EIO)));
    }

    #[test]
    fn malformed_sleep_jail_is_preserved_outside_startup_inventory() {
        let root = tempfile::tempdir().unwrap();
        let instances = root.path().join("instances");
        let cgroups = root.path().join("cgroups");
        fs::create_dir(&instances).unwrap();
        fs::create_dir(&cgroups).unwrap();
        let broken = Uuid::new_v4();
        let good = Uuid::new_v4();
        fs::create_dir(instances.join(broken.to_string())).unwrap();
        fs::create_dir(instances.join(good.to_string())).unwrap();
        fs::write(instances.join(broken.to_string()).join(JOURNAL), b"partial").unwrap();
        assert!(
            recover(&instances, &cgroups, Uuid::nil(), &HashSet::new())
                .unwrap()
                .is_empty()
        );
        assert_eq!(vm_entries(&instances).unwrap()[0].0, good);
        let preserved = fs::read_dir(&instances)
            .unwrap()
            .flatten()
            .find(|entry| entry.file_name().to_string_lossy().contains("quarantined"))
            .unwrap();
        assert_eq!(
            fs::read(preserved.path().join(JOURNAL)).unwrap(),
            b"partial"
        );
    }
}
