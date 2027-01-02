use super::{
    FIRECRACKER_VERSION, Firecracker, GuestTiming, MAX_SLOTS, MEMORY, Machine, SnapshotFiles,
    VM_STATE, driver_error, launch_asset_error, lock_error, lock_for_create, read_json, retry,
    unix_time_ns, write_json,
};
use crate::{
    CreateCheck, CreatePhase, MachineConfig, PreparedImage, Snapshot, Vmm, VmmError,
    recovery_failure_threshold, unix_millis,
};
use pp_api::{RecoveryCheck, RecoveryErrorClass, WarmPoolStatus};
use pp_guest::{Reply, Request};
use pp_profile::{Profile, StartMode};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    cell::Cell,
    collections::{BTreeMap, HashMap, HashSet},
    fs::{self, File},
    io::{self, Read},
    num::NonZeroU32,
    os::unix::fs::{MetadataExt, PermissionsExt, chown},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use uuid::Uuid;

#[cfg(test)]
type TestHook = Mutex<Option<Box<dyn FnOnce() + Send>>>;

#[cfg(test)]
fn run_test_hook(hook: &TestHook) {
    let callback = hook.lock().unwrap().take();
    if let Some(callback) = callback {
        callback();
    }
}

#[derive(Default)]
struct ProfileSlot {
    cache: Mutex<ProfileCache>,
    preparing: AtomicBool,
    /// The background worker builds this template, so a create never has to.
    managed: AtomicBool,
    /// What the next template is for, if a create found that the last one does not fit.
    wanted: Mutex<Option<MachineConfig>>,
    recovered: OnceLock<IdleClone>,
    #[cfg(test)]
    before_recovered_template: TestHook,
    #[cfg(test)]
    before_refill_publish: TestHook,
}
const REFILL: &str = "warm refill";
const REFILL_INTERVAL: Duration = Duration::from_millis(250);
/// Without room a try for a template only looks for it, and starts nothing.
const TEMPLATE_ROOM_INTERVAL: Duration = Duration::from_secs(1);
/// A template that gave its room away may be missing this long before health says so.
const TEMPLATE_GAVE_WAY: Duration = Duration::from_secs(15);
const DEFAULT_ADMISSION_TIMEOUT: Duration = Duration::from_secs(60);
const BACKGROUND_WAIT: Duration = Duration::from_secs(20);
const WAKE_BACKGROUND_WAIT: Duration = Duration::from_secs(2);
const IDLE_CLONE_RECORD: &str = "warm-clone.json";
// Bump when the retained clone, snapshot, or initialization contract changes.
// Version 2 came with alpha.28. Machines prepared before it are replaced.
const IDLE_CLONE_COMPATIBILITY_VERSION: u32 = 2;

struct WarmRetry {
    next: Instant,
    failures: u32,
    /// Said once, until there is room again.
    no_room: bool,
    /// From when on health counts a template without room, and how often it did.
    missing: (Option<Instant>, u32),
}

impl WarmRetry {
    fn new(now: Instant) -> Self {
        Self {
            next: now,
            failures: 0,
            no_room: false,
            missing: (None, 0),
        }
    }

    /// Whether that is news.
    fn found_no_room(&mut self) -> bool {
        !std::mem::replace(&mut self.no_room, true)
    }

    /// Every time longer, up to a minute.
    fn delay(failures: u32, random: u64) -> Duration {
        let base_ms = (5_000_u64 << failures.min(4)).min(60_000);
        let spread_ms = base_ms / 4;
        let minimum_ms = base_ms.min(60_000 - spread_ms);
        Duration::from_millis(minimum_ms + random % (spread_ms + 1))
    }

    fn failed(&mut self, now: Instant, random: u64) {
        self.next = now + Self::delay(self.failures, random);
        self.failures = self.failures.saturating_add(1);
    }

    /// A wake or a new sandbox took the room of the template. That is no failure of it.
    fn gave_way(&mut self, now: Instant) {
        self.next = now + TEMPLATE_ROOM_INTERVAL;
        self.missing.0 = self.missing.0.max(Some(now + TEMPLATE_GAVE_WAY));
    }

    /// The template starts soon after there is room. Returns whether health counts that it
    /// is still missing, which it does less and less often.
    fn template_without_room(&mut self, now: Instant, random: u64) -> bool {
        self.next = now + TEMPLATE_ROOM_INTERVAL;
        let (from, times) = self.missing;
        if from.is_some_and(|from| now < from) {
            return false;
        }
        self.missing = (
            Some(now + Self::delay(times, random)),
            times.saturating_add(1),
        );
        true
    }
}

impl ProfileSlot {
    fn available_cache(&self) -> Option<std::sync::MutexGuard<'_, ProfileCache>> {
        // Template preparation can hold this lock while booting a guest.
        self.cache.try_lock().ok()
    }

    fn lock_cache(
        &self,
        id: Uuid,
        check: CreateCheck<'_>,
    ) -> Result<std::sync::MutexGuard<'_, ProfileCache>, VmmError> {
        let started = Instant::now();
        let result = lock_for_create(&self.cache, check).map_err(driver_error);
        CreatePhase::record_debug(id, "warm_cache_lock_wait", started.elapsed());
        result
    }

    fn recover_pool(
        &self,
        mut candidates: Vec<(Uuid, IdleClone)>,
        signature: &Signature,
        target: usize,
    ) -> Result<Vec<Uuid>, VmmError> {
        candidates.sort_unstable_by_key(|(id, _)| *id);
        let mut cache = self.cache.lock().map_err(lock_error)?;
        for (id, record) in candidates {
            if cache.pool.len() == target {
                break;
            }
            if !record.is_compatible()
                || record.signature != *signature
                || self.recovered.get().is_some_and(|first| *first != record)
            {
                continue;
            }
            self.recovered.get_or_init(|| record);
            cache.pool.push(id);
        }
        Ok(cache.pool.clone())
    }
}

struct PoolProfile {
    id: String,
    slot: Arc<ProfileSlot>,
    target: usize,
}

fn profile_machine_config(profile: &Profile, image: PreparedImage) -> MachineConfig {
    MachineConfig {
        placement: Some(profile.into()),
        image,
        resources: profile.resources.clone(),
        max_per_node: Some(profile.admission.max_per_node),
        egress: profile.egress.clone(),
        readiness: profile.readiness.clone(),
    }
}

fn validate_profile_ids(profiles: &[Profile]) -> Result<(), VmmError> {
    let mut ids = HashSet::new();
    for profile in profiles {
        if !ids.insert(&profile.id) {
            return Err(VmmError::Driver(format!(
                "duplicate profile ID: {}",
                profile.id
            )));
        }
    }
    Ok(())
}

pub struct WarmStarts {
    directory: PathBuf,
    profiles: Mutex<HashMap<String, Arc<ProfileSlot>>>,
    health: Mutex<BTreeMap<String, RecoveryCheck<WarmPoolStatus>>>,
    failure_threshold: NonZeroU32,
    eviction: Mutex<()>,
    releases: AtomicU64,
    background: Mutex<Background>,
    background_done: Condvar,
    demand: AtomicUsize,
    worker: Mutex<Option<JoinHandle<()>>>,
    stopping: AtomicBool,
    // Stops the template being built, for a wake or for shutdown.
    template_cancelled: AtomicBool,
    #[cfg(test)]
    before_template_capture: TestHook,
    #[cfg(test)]
    before_clone_warmup: TestHook,
    #[cfg(test)]
    before_refill_reserve: TestHook,
    #[cfg(test)]
    after_spare_eviction: TestHook,
}

#[derive(Default)]
struct Background {
    machine: Option<Uuid>,
    completed: u64,
}

struct BackgroundWork<'a>(&'a WarmStarts);

impl Drop for BackgroundWork<'_> {
    fn drop(&mut self) {
        if let Ok(mut background) = self.0.background.lock() {
            background.machine = None;
            background.completed += 1;
            self.0.background_done.notify_all();
        }
    }
}

pub(super) enum CapacityRequest<'a> {
    Create {
        config: &'a MachineConfig,
        profile: Option<&'a str>,
        disk: u64,
        template: bool,
    },
    Wake(&'a Machine),
    /// A wake that first brings the files back.
    Return {
        disk: u64,
    },
    Snapshot {
        disk: u64,
        internal: bool,
    },
}

impl CapacityRequest<'_> {
    // Project only for deciding whether it is worth reclaiming capacity.
    // A successful projection never reserves resources or bypasses admission.
    fn could_fit(
        &self,
        vmm: &Firecracker,
        active: &[(Uuid, Arc<Machine>)],
        spare: &[(Uuid, Arc<Machine>)],
    ) -> Result<bool, VmmError> {
        let machines = active.iter().map(|(_, vm)| vm.as_ref());
        let disk = match *self {
            Self::Create {
                config,
                profile,
                disk,
                template,
            } => {
                if let Some(profile) = profile
                    && vmm.check_warm_headroom(config).is_ok()
                    && vmm.check_warm_admission().is_ok()
                {
                    let signature = Signature::new(config)?;
                    for (_, vm) in spare
                        .iter()
                        .filter(|(_, vm)| vm.warm_profile.as_deref() == Some(profile))
                    {
                        if Signature::new(&vm.record.config)
                            .is_ok_and(|candidate| candidate == signature)
                        {
                            return Ok(true);
                        }
                    }
                }
                if super::check_warm_slots(machines.clone(), config, profile).is_err() {
                    return Ok(false);
                }
                let (usage, nodes) = super::create_commitments(
                    &vmm.numa,
                    machines.clone(),
                    config,
                    super::wake_reservations(machines.clone(), vmm.wake_reserve_slots),
                );
                let (memory, samples) = projected_memory(vmm, spare)?;
                if vmm
                    .placement()
                    .select(&memory, &usage, &nodes, config, || Ok(samples))
                    .is_err()
                {
                    return Ok(false);
                }
                // A template also needs an in-flight snapshot reservation.
                // Leave the pool intact if reclaiming it would still not
                // let the template reach capture.
                if template {
                    disk + super::snapshot_disk_mib(config)
                } else {
                    disk
                }
            }
            Self::Wake(vm) => {
                let config = &vm.record.config;
                let (usage, nodes) = super::commitments(&vmm.numa, machines, config);
                let policy = vmm.limits.oversubscription;
                let (memory, samples) = projected_memory(vmm, spare)?;
                if memory.swap_mib(policy, config) < vm.record.swap_mib {
                    return Ok(false);
                }
                return Ok(memory
                    .check_with_swap(
                        vmm.logical_cpus,
                        vmm.limits.memory_reserve_mib,
                        policy,
                        (&usage.total, &usage.profile),
                        config,
                        vm.record.swap_mib,
                    )
                    .is_ok()
                    && super::numa::check_wake_node(
                        &samples,
                        &nodes,
                        policy,
                        config,
                        vm.record.numa_node,
                        vm.record.swap_mib,
                    )
                    .is_ok());
            }
            Self::Snapshot { disk, .. } | Self::Return { disk } => disk,
        };
        let (total, free) = super::disk_budget_mib(&vmm.jails, vmm.limits.disk_reserve_mib)
            .map_err(driver_error)?;
        let reserved = vmm.snapshot_disk_mib.load(Ordering::Acquire)
            + vmm.retained_disk_mib.load(Ordering::Acquire)
            + machines
                .map(|vm| {
                    vm.reserved_disk_mib.load(Ordering::Acquire)
                        + vm.sleep_image_mib.load(Ordering::Acquire)
                })
                .sum::<u64>();
        // The volume may also return physical blocks already written by a spare.
        let released = spare
            .iter()
            .map(|(_, vm)| super::disk_mib(&vm.record.config.resources))
            .sum::<u64>();
        Ok(disk
            <= free
                .saturating_add(released)
                .min(total)
                .saturating_sub(reserved))
    }
}

fn projected_memory<'a>(
    vmm: &'a Firecracker,
    spare: &[(Uuid, Arc<Machine>)],
) -> Result<(super::Memory, Vec<super::numa::Sample<'a>>), VmmError> {
    let memory = vmm.host_memory().map_err(driver_error)?;
    let mut nodes = vmm.numa.sample(&memory).map_err(driver_error)?;
    let memory = super::memory_after_eviction(
        memory,
        &mut nodes,
        spare
            .iter()
            .map(|(id, _)| super::host::resident_anonymous_memory(*id)),
    );
    Ok((memory, nodes))
}

pub(super) struct Admission<'a> {
    demand: &'a AtomicUsize,
    pending: Cell<bool>,
}

impl Admission<'_> {
    fn request(&self) {
        if !self.pending.replace(true) {
            self.demand.fetch_add(1, Ordering::AcqRel);
        }
    }

    pub(super) fn admitted(&self) {
        if self.pending.replace(false) {
            self.demand.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

impl Drop for Admission<'_> {
    fn drop(&mut self) {
        self.admitted();
    }
}

enum Recovery {
    Retry,
    Wait(Uuid),
    Full,
}

#[derive(Default)]
struct ProfileCache {
    base: Option<Arc<Base>>,
    pool: Vec<Uuid>,
}

type AbandonAdoption<'a> = &'a (dyn Fn(Uuid, &Arc<Machine>) -> Result<(), VmmError> + Sync);

#[must_use]
struct Adoption<'a> {
    id: Uuid,
    machine: Arc<Machine>,
    abandon: Option<AbandonAdoption<'a>>,
}

impl Adoption<'_> {
    fn persist(
        mut self,
        assign: impl FnOnce(&Machine, Uuid) -> io::Result<()>,
    ) -> Result<Arc<Machine>, VmmError> {
        let id = self.id;
        let machine = &self.machine;
        {
            let started = Instant::now();
            let _lifecycle = machine.lifecycle.lock().map_err(lock_error)?;
            CreatePhase::record_debug(id, "warm_adoption_lifecycle_wait", started.elapsed());
            if machine.removing.load(Ordering::Acquire) {
                return Err(VmmError::NotFound(id));
            }
            let started = Instant::now();
            let result = assign(machine, id);
            self.abandon = None;
            CreatePhase::record_debug(id, "warm_adoption_persist", started.elapsed());
            if let Err(error) = result {
                // A sync error may follow the rename. Leave the machine claimed
                // for cleanup under the new ID and never offer it again.
                machine.removing.store(true, Ordering::Release);
                return Err(driver_error(error));
            }
            machine.internal.store(false, Ordering::Release);
        }
        Ok(Arc::clone(machine))
    }
}

impl Drop for Adoption<'_> {
    fn drop(&mut self) {
        if let Some(abandon) = self.abandon.take()
            && let Err(error) = abandon(self.id, &self.machine)
        {
            tracing::warn!(sandbox = %self.id, %error, "could not clean up uncommitted warm adoption");
        }
    }
}

impl Firecracker {
    // Ends a template build in any of its steps. The worker removes the VM. A
    // template never becomes a sandbox, unlike a spare.
    fn stop_template(&self, id: Uuid) -> Result<(), VmmError> {
        let Ok(vm) = self.machine(id) else {
            return Ok(());
        };
        if vm.internal.load(Ordering::Acquire)
            && vm.warm_profile.is_none()
            && let Some(process) = vm.process.lock().map_err(lock_error)?.as_ref()
        {
            super::leases::signal_exit(&process.pidfd).map_err(driver_error)?;
        }
        Ok(())
    }
}

impl Machine {
    pub(super) fn evictable(&self, id: Uuid) -> bool {
        (self.recovered_internal || self.idle_warm.load(Ordering::Acquire))
            && id == self.record.id
            && self.internal.load(Ordering::Acquire)
            && !self.removing.load(Ordering::Acquire)
    }

    pub(super) fn can_adopt(&self) -> Result<bool, VmmError> {
        Ok(self.internal.load(Ordering::Acquire)
            && !self.removing.load(Ordering::Acquire)
            && !self.process_exited().map_err(driver_error)?)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum IdleCloneDisposition {
    Compatible,
    StaleTemplate,
    OtherPool,
}

impl ProfileCache {
    fn matching_base(&self, signature: &Signature) -> Option<&Arc<Base>> {
        self.base
            .as_ref()
            .filter(|base| base.signature == *signature)
    }

    fn disposition(
        &self,
        slot: &ProfileSlot,
        signature: Option<&Signature>,
    ) -> IdleCloneDisposition {
        let Some(signature) = signature else {
            return IdleCloneDisposition::OtherPool;
        };
        if self.base.is_some() {
            if self.matching_base(signature).is_some() {
                IdleCloneDisposition::Compatible
            } else {
                IdleCloneDisposition::StaleTemplate
            }
        } else if let Some(idle) = slot.recovered.get() {
            if idle.signature == *signature {
                IdleCloneDisposition::Compatible
            } else {
                // Recovered clones are refreshed by the background worker.
                // A create can take the cold path before that refresh finishes.
                IdleCloneDisposition::OtherPool
            }
        } else {
            IdleCloneDisposition::OtherPool
        }
    }

    fn discard_template(
        &mut self,
        mut delete: impl FnMut(Uuid) -> Result<(), VmmError>,
    ) -> Result<(), VmmError> {
        while let Some(&id) = self.pool.last() {
            delete(id)?;
            self.pool.pop();
        }
        self.base = None;
        Ok(())
    }

    fn claim<'a>(
        &mut self,
        id: Uuid,
        machines: &Mutex<HashMap<Uuid, Arc<Machine>>>,
        check: CreateCheck<'_>,
        abandon: AbandonAdoption<'a>,
        check_admission: impl Fn(&HashMap<Uuid, Arc<Machine>>) -> Result<(), VmmError>,
    ) -> Result<Option<Adoption<'a>>, VmmError> {
        while let Some(pooled) = self.pool.last().copied() {
            let started = Instant::now();
            let mut machines = machines.lock().map_err(lock_error)?;
            CreatePhase::record_debug(id, "warm_machine_map_lock_wait", started.elapsed());
            check.check()?;
            if machines.contains_key(&id) || machines.values().any(|vm| vm.record.id == id) {
                return Err(VmmError::AlreadyExists(id));
            }
            if let Some(machine) = machines.get(&pooled)
                && machine.can_adopt()?
            {
                // The prepared VM already holds its disk commitment. A new
                // customer still needs the configured physical free-space floor.
                check_admission(&machines)?;
                self.pool.pop();
                // Transfer the reservation in memory before releasing either
                // shared lock. The VM stays internal until its ownership is durable.
                let machine = machines.remove(&pooled).expect("pool entry is present");
                machines.insert(id, Arc::clone(&machine));
                return Ok(Some(Adoption {
                    id,
                    machine,
                    abandon: Some(abandon),
                }));
            }
            self.pool.pop();
        }
        Ok(None)
    }

    fn can_refill(&self, target: usize, active: usize, max_per_node: usize) -> bool {
        self.pool.len() < target && self.pool.len() + active < max_per_node
    }
}

struct Base {
    config: MachineConfig,
    snapshot: Snapshot,
    directory: PathBuf,
    signature: Signature,
    recoverable_init: bool,
}

#[derive(Clone, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Signature {
    config: Vec<u8>,
    assets: [(u64, u64, i64, i64); 2],
}

#[derive(Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct IdleClone {
    compatibility_version: u32,
    runtime_version: String,
    firecracker_version: String,
    signature: Signature,
    recoverable_init: bool,
}

impl IdleClone {
    fn new(signature: Signature, recoverable_init: bool) -> Self {
        Self {
            compatibility_version: IDLE_CLONE_COMPATIBILITY_VERSION,
            runtime_version: env!("CARGO_PKG_VERSION").into(),
            firecracker_version: FIRECRACKER_VERSION.into(),
            signature,
            recoverable_init,
        }
    }

    fn is_compatible(&self) -> bool {
        self.compatibility_version == IDLE_CLONE_COMPATIBILITY_VERSION
            && self.runtime_version == env!("CARGO_PKG_VERSION")
            && self.firecracker_version == FIRECRACKER_VERSION
    }
}

impl Signature {
    fn new(config: &MachineConfig) -> Result<Self, VmmError> {
        fn stamp(path: &str, shared: bool) -> Result<(u64, u64, i64, i64), VmmError> {
            let file = fs::metadata(path).map_err(launch_asset_error)?;
            // Linking the immutable base into a jail updates ctime without changing its contents.
            let changed = if shared {
                (file.mtime(), file.mtime_nsec())
            } else {
                (file.ctime(), file.ctime_nsec())
            };
            Ok((file.dev(), file.ino(), changed.0, changed.1))
        }
        Ok(Self {
            config: serde_json::to_vec(config).map_err(|error| driver_error(error.into()))?,
            assets: [
                stamp(
                    &config.image.image_ref,
                    config.image.rootfs_sha256.is_some(),
                )?,
                stamp(&config.image.kernel_ref, false)?,
            ],
        })
    }
}

impl Drop for Base {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.directory) {
            tracing::warn!(snapshot = %self.snapshot.id, %error, "could not remove warm snapshot");
        }
    }
}

impl WarmStarts {
    pub fn open(directory: PathBuf) -> io::Result<Self> {
        fs::create_dir_all(&directory)?;
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            if entry.file_name().to_string_lossy().parse::<Uuid>().is_ok() {
                fs::remove_dir_all(entry.path())?;
            }
        }
        Ok(Self {
            directory,
            profiles: Mutex::new(HashMap::new()),
            health: Mutex::new(BTreeMap::new()),
            failure_threshold: recovery_failure_threshold("PP_NODE_WARM_POOL_FAILURE_THRESHOLD"),
            eviction: Mutex::new(()),
            releases: AtomicU64::new(0),
            background: Mutex::default(),
            background_done: Condvar::new(),
            demand: AtomicUsize::new(0),
            worker: Mutex::new(None),
            stopping: AtomicBool::new(false),
            template_cancelled: AtomicBool::new(false),
            #[cfg(test)]
            before_template_capture: TestHook::default(),
            #[cfg(test)]
            before_clone_warmup: TestHook::default(),
            #[cfg(test)]
            before_refill_reserve: TestHook::default(),
            #[cfg(test)]
            after_spare_eviction: TestHook::default(),
        })
    }

    pub(super) fn capacity_released(&self) {
        self.releases.fetch_add(1, Ordering::Release);
    }

    pub(super) fn check_refill_admission(&self) -> Result<(), VmmError> {
        if self.demand.load(Ordering::Acquire) != 0 {
            return Err(VmmError::HostCapacity {
                resource: REFILL,
                limit: 0,
                current: 0,
            });
        }
        Ok(())
    }

    fn background_work(&self, id: Uuid) -> Result<Option<BackgroundWork<'_>>, VmmError> {
        let mut background = self.background.lock().map_err(lock_error)?;
        if background.machine.is_some() || self.demand.load(Ordering::Acquire) != 0 {
            return Ok(None);
        }
        background.machine = Some(id);
        self.template_cancelled
            .store(self.stopping.load(Ordering::Acquire), Ordering::Release);
        Ok(Some(BackgroundWork(self)))
    }

    pub(super) fn prioritize<T>(
        &self,
        vmm: &Firecracker,
        check: CreateCheck<'_>,
        request: CapacityRequest<'_>,
        mut admit: impl FnMut(CreateCheck<'_>, &Admission<'_>) -> Result<T, VmmError>,
    ) -> Result<T, VmmError> {
        let check = CreateCheck {
            expires_at_us: Some(check.expires_at_us.unwrap_or_else(|| {
                crate::create_clock_us() + DEFAULT_ADMISSION_TIMEOUT.as_micros() as u64
            })),
            ..check
        };
        let admission = Admission {
            demand: &self.demand,
            pending: Cell::new(false),
        };
        // For a customer, room that comes too late must never look like a full server.
        let customer = matches!(
            request,
            CapacityRequest::Create {
                template: false,
                ..
            }
        );
        let late = |original: Option<VmmError>, error| {
            if customer {
                VmmError::RoomBusy
            } else {
                original.unwrap_or(error)
            }
        };
        let mut wait_limit = None;
        let mut original = None;
        loop {
            if let Err(error) = check.check() {
                return Err(if check.is_cancelled() || original.is_none() {
                    error
                } else {
                    late(original, error)
                });
            }
            let releases = self.releases.load(Ordering::Acquire);
            let completed = self.background.lock().map_err(lock_error)?.completed;
            let (error, resource) = match admit(check, &admission) {
                Err(
                    error @ VmmError::HostCapacity {
                        resource,
                        limit,
                        current,
                    },
                ) if !matches!(
                    resource,
                    super::SPOT_INTERRUPTION | super::WAKE_RESERVED_SLOTS | super::SANDBOX_SLOTS
                ) =>
                {
                    if !admission.pending.get() {
                        original = Some(VmmError::HostCapacity {
                            resource,
                            limit,
                            current,
                        });
                        wait_limit = None;
                    }
                    (error, resource)
                }
                result => return result,
            };
            // A successful reservation releases demand before boot. Only an
            // allocation that encountered pressure can defer new warm work.
            admission.request();
            let recovery = match self.recover(vmm, &request, resource, releases, completed, check) {
                Err(_) if check.check().is_err() => {
                    if check.is_cancelled() {
                        check.check()?;
                    }
                    return Err(late(original, error));
                }
                result => result?,
            };
            match recovery {
                Recovery::Retry => {}
                Recovery::Full => return Err(error),
                Recovery::Wait(id) => {
                    let timeout = match request {
                        CapacityRequest::Wake(_)
                        | CapacityRequest::Return { .. }
                        | CapacityRequest::Create {
                            template: false, ..
                        } => {
                            // Neither a wake nor a customer's new sandbox waits
                            // for a template. The build starts again later.
                            let background = self.background.lock().map_err(lock_error)?;
                            let current = background.machine == Some(id);
                            if current {
                                self.template_cancelled.store(true, Ordering::Release);
                            }
                            drop(background);
                            if current {
                                vmm.stop_template(id)?;
                            }
                            if customer {
                                // A spare is left to finish, as it may serve this
                                // request. Keep half of the time for the start.
                                let left = check.limit(BACKGROUND_WAIT * 2).unwrap_or_default();
                                left / 2
                            } else {
                                WAKE_BACKGROUND_WAIT
                            }
                        }
                        _ => BACKGROUND_WAIT,
                    };
                    let deadline = *wait_limit.get_or_insert_with(|| {
                        (crate::create_clock_us() + timeout.as_micros() as u64)
                            .min(check.expires_at_us.unwrap())
                    });
                    if !self.wait_for_background(
                        id,
                        CreateCheck {
                            expires_at_us: Some(deadline),
                            ..check
                        },
                    )? {
                        return Err(late(original, error));
                    }
                }
            }
        }
    }

    fn wait_for_background(&self, id: Uuid, check: CreateCheck<'_>) -> Result<bool, VmmError> {
        let mut background = self.background.lock().map_err(lock_error)?;
        loop {
            let timeout = match check.limit(Duration::from_millis(50)) {
                Ok(timeout) => timeout,
                Err(error) if check.is_cancelled() => return Err(error),
                Err(_) => return Ok(false),
            };
            if background.machine != Some(id) {
                return Ok(true);
            }
            (background, _) = self
                .background_done
                .wait_timeout(background, timeout)
                .map_err(lock_error)?;
        }
    }

    pub(super) fn launch(
        &self,
        vmm: &Firecracker,
        id: Uuid,
        profile: &str,
        warmup: &[Vec<String>],
        config: &MachineConfig,
        attempt: (CreateCheck<'_>, &Admission<'_>),
    ) -> Result<(), VmmError> {
        let (check, admission) = attempt;
        let check = check.for_sandbox(id);
        let lookup = CreatePhase::begin(id, "warm_lookup");
        vmm.host_network
            .check_egress_capacity(&config.egress)
            .map_err(driver_error)?;
        vmm.check_warm_headroom(config)?;
        let started = Instant::now();
        let slot = self.slot(profile)?;
        CreatePhase::record_debug(id, "warm_profile_lookup", started.elapsed());
        let abandon = |id, machine: &Arc<Machine>| {
            let _lifecycle = machine.lifecycle.lock().map_err(lock_error)?;
            vmm.remove_locked(id, machine, true)
        };
        let cold_start = || {
            CloneLaunch {
                id,
                warmup,
                config,
                check,
                // Generation 5 includes acknowledgement recovery. Generation 4
                // has builds with and without it, and no template to negotiate here.
                recoverable_init: config.image.agent_protocol
                    >= pp_guest::CONCURRENT_GUEST_PROTOCOL,
            }
            .cold(vmm, profile, admission)
        };
        let preparing = slot.preparing.load(Ordering::Acquire);
        let recovered = slot.recovered.get();
        if preparing && recovered.is_none() {
            drop(lookup);
            return cold_start();
        }
        let mut cache = slot.lock_cache(id, check)?;
        let signature = Signature::new(config)?;
        let fits = cache.matching_base(&signature).is_some();
        if !fits && slot.managed.load(Ordering::Acquire) {
            // Another create can have asked for it since this one looked.
            if !slot.preparing.load(Ordering::Acquire) {
                self.request_template(profile, &slot, config)?;
            }
            // Spares of a template that does not fit are no use either.
            let adopted = if let Some(recovered) = recovered
                && cache.base.is_none()
                && recovered.signature == signature
            {
                cache
                    .claim(id, &vmm.machines, check, &abandon, |machines| {
                        vmm.check_create_slots(machines)?;
                        vmm.check_warm_admission()
                    })?
                    .map(|adoption| (adoption, recovered.recoverable_init))
            } else {
                None
            };
            drop(cache);
            drop(lookup);
            if let Some((adopted, recoverable_init)) = adopted {
                CreatePhase::record(id, "warm_pool_adopt", Duration::ZERO);
                admission.admitted();
                let machine = adopted.persist(Machine::assign_sandbox)?;
                let launch = CloneLaunch {
                    id,
                    warmup,
                    config,
                    check,
                    recoverable_init,
                };
                if launch.complete(vmm, &machine, true)?.is_none() {
                    return Ok(());
                }
            }
            return cold_start();
        }
        check.check()?;
        let started = Instant::now();
        let base = self.base(vmm, id, config, &mut cache, prefetch_node(warmup), check)?;
        CreatePhase::record_debug(id, "warm_template_lookup", started.elapsed());
        check.check()?;
        let adopted = cache.claim(id, &vmm.machines, check, &abandon, |machines| {
            vmm.check_create_slots(machines)?;
            vmm.check_warm_admission()
        })?;
        drop(cache);
        drop(lookup);

        let machine = if let Some(machine) = adopted {
            CreatePhase::record(id, "warm_pool_adopt", Duration::ZERO);
            admission.admitted();
            machine.persist(Machine::assign_sandbox)?
        } else {
            CreatePhase::record(id, "warm_pool_miss", Duration::ZERO);
            vmm.verify_snapshot(&base.directory, &base.snapshot, check)?;
            check.check()?;
            let files = SnapshotFiles::Template(&base.directory, profile, Some(admission));
            vmm.restore_at(id, config, files, false, check)?
        };
        let launch = CloneLaunch {
            id,
            warmup,
            config,
            check,
            recoverable_init: base.recoverable_init,
        };
        if launch.complete(vmm, &machine, true)?.is_none() {
            return Ok(());
        }
        check.check()?;
        let replacement = {
            let mut cache = slot.lock_cache(id, check)?;
            if cache
                .base
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &base))
            {
                cache.claim(id, &vmm.machines, check, &abandon, |machines| {
                    vmm.check_create_slots(machines)?;
                    vmm.check_warm_admission()
                })?
            } else {
                None
            }
        };
        if let Some(replacement) = replacement {
            CreatePhase::record(id, "warm_pool_replace", Duration::ZERO);
            let replacement = replacement.persist(Machine::assign_sandbox)?;
            if launch.complete(vmm, &replacement, true)?.is_none() {
                return Ok(());
            }
        }

        launch.cold(vmm, profile, admission)
    }

    /// The worker builds the template again. Until then sandboxes start without one. A
    /// create must not build it, because it would fail if that takes longer than it has.
    fn request_template(
        &self,
        profile: &str,
        slot: &ProfileSlot,
        config: &MachineConfig,
    ) -> Result<(), VmmError> {
        *slot.wanted.lock().map_err(lock_error)? = Some(config.clone());
        if let Some(check) = self
            .health
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get_mut(profile)
        {
            check.status = WarmPoolStatus::Preparing;
        }
        tracing::warn!(%profile, "the warm template is missing or its files changed, so it is built again");
        slot.preparing.store(true, Ordering::Release);
        Ok(())
    }

    pub fn prepare_profiles(
        &self,
        vmm: &Arc<Firecracker>,
        profiles: &[Profile],
    ) -> Result<(), VmmError> {
        let mut worker = self.worker.lock().map_err(lock_error)?;
        if worker.is_some() || self.stopping.load(Ordering::Acquire) {
            return Err(VmmError::Driver("warm pool cannot be started twice".into()));
        }
        validate_profile_ids(profiles)?;
        let mut pools = Vec::new();
        for profile in profiles {
            let StartMode::Warm { pool_size, .. } = &profile.start else {
                continue;
            };
            let target = pool_size
                .map_or(profile.admission.max_per_node.get(), u32::from)
                .min(u32::from(MAX_SLOTS)) as usize;
            let slot = self.slot(&profile.id)?;
            slot.preparing.store(true, Ordering::Release);
            slot.managed.store(true, Ordering::Release);
            self.health
                .lock()
                .map_err(lock_error)?
                .entry(profile.id.clone())
                .or_default();
            pools.push((
                profile.clone(),
                PoolProfile {
                    id: profile.id.clone(),
                    slot,
                    target,
                },
                WarmRetry::new(Instant::now()),
            ));
        }
        self.recover_pools(vmm, &pools)?;
        pools.sort_by_key(|(_, pool, ..)| std::cmp::Reverse(pool.target));
        if !pools.is_empty() {
            let vmm = Arc::downgrade(vmm);
            *worker = Some(thread::Builder::new()
                .name("paperplanes-warm-pool".into())
                .spawn(move || loop {
                    let Some(vmm) = vmm.upgrade() else { break };
                    if vmm.warm.stopping.load(Ordering::Acquire) {
                        break;
                    }
                    if !vmm.refill_allowed() {
                        drop(vmm);
                        thread::park_timeout(REFILL_INTERVAL);
                        continue;
                    }
                    // Build templates before filling the pools. Once a
                    // profile has a template, refill only uses free capacity.
                    for (profile, pool, retry) in &mut pools {
                        if vmm.warm.stopping.load(Ordering::Acquire) {
                            return;
                        }
                        if !vmm.refill_allowed() {
                            break;
                        }
                        if pool.slot.preparing.load(Ordering::Acquire) {
                            if Instant::now() < retry.next {
                                continue;
                            }
                            let id = Uuid::new_v4();
                            let background = match vmm.warm.background_work(id) {
                                Ok(Some(work)) => work,
                                Ok(None) => continue,
                                Err(error) => {
                                    tracing::warn!(%error, "could not begin warm template preparation");
                                    return;
                                }
                            };
                            let prefetch = matches!(&profile.start, StartMode::Warm { warmup, .. } if prefetch_node(warmup));
                            let prepared = vmm.warm.prepare_template(&vmm, id, profile, prefetch);
                            let (now, random) = (Instant::now(), Uuid::new_v4().as_u128() as u64);
                            match prepared {
                                Ok(_) => {
                                    *retry = WarmRetry::new(Instant::now());
                                    vmm.warm.record_health(&pool.id, Ok(()));
                                    pool.slot.preparing.store(false, Ordering::Release);
                                    tracing::info!(profile = %pool.id, target = pool.target, "warm template prepared");
                                }
                                Err(error)
                                    if vmm.warm.template_cancelled.load(Ordering::Acquire)
                                        && !vmm.warm.stopping.load(Ordering::Acquire) =>
                                {
                                    tracing::info!(profile = %pool.id, %error, "a wake or a new sandbox took the room of a warm template");
                                    retry.gave_way(now);
                                    continue;
                                }
                                Err(error) => {
                                    if !matches!(error, VmmError::HostCapacity { .. }) {
                                        retry.failed(now, random);
                                    } else if !retry.template_without_room(now, random) {
                                        continue;
                                    }
                                    vmm.warm.record_health(&pool.id, Err(RecoveryErrorClass::WarmTemplate));
                                    vmm.warm.explain_failure(&pool.id, super::plain_snapshot_error(&error));
                                    tracing::warn!(profile = %pool.id, %error, "could not prepare warm template");
                                    continue;
                                }
                            }
                            drop(background);
                        }
                    }
                    let mut filled = false;
                    for (_, pool, retry) in &mut pools {
                        if vmm.warm.stopping.load(Ordering::Acquire) || !vmm.refill_allowed() {
                            break;
                        }
                        if !pool.slot.preparing.load(Ordering::Acquire)
                            && Instant::now() >= retry.next
                        {
                            let result = refill_one(&vmm, pool, true);
                            match &result {
                                Err(_) => retry.failed(Instant::now(), Uuid::new_v4().as_u128() as u64),
                                Ok(Refill::Added | Refill::Satisfied) => *retry = WarmRetry::new(Instant::now()),
                                Ok(Refill::NoRoom(error)) => {
                                    if retry.found_no_room() {
                                        tracing::info!(profile = %pool.id, %error, "no room for more warm VMs");
                                    }
                                }
                                Ok(Refill::Deferred) => {}
                            }
                            filled |= vmm.warm.record_refill(&pool.id, result);
                        }
                    }
                    drop(vmm);
                    if !filled {
                        thread::park_timeout(REFILL_INTERVAL);
                    }
                })
                .map_err(driver_error)?);
        }
        Ok(())
    }

    fn recover_pools(
        &self,
        vmm: &Firecracker,
        profiles: &[(Profile, PoolProfile, WarmRetry)],
    ) -> Result<(), VmmError> {
        let machines = vmm.machines()?.clone();
        let mut retained = HashSet::new();
        for (profile, pool, ..) in profiles {
            let candidates: Vec<_> = machines
                .iter()
                .filter(|(_, vm)| {
                    vm.recovered_internal_paused
                        && vm.warm_profile.as_deref() == Some(pool.id.as_str())
                })
                .filter_map(|(&id, vm)| {
                    if vm.process_exited().ok() != Some(false) {
                        return None;
                    }
                    let record =
                        read_json::<IdleClone>(&vm.directory.join(IDLE_CLONE_RECORD)).ok()?;
                    Some((id, record))
                })
                .collect();
            if candidates.is_empty() {
                continue;
            }
            let signature = vmm.prepare_image(&profile.guest).and_then(|image| {
                let config = vmm.configure_warm_root(profile_machine_config(profile, image))?;
                Signature::new(&config)
            });
            let Ok(signature) = signature else {
                // An unavailable or changed image cannot validate retained clones.
                // The normal template worker can retry preparation later.
                continue;
            };
            let active = machines
                .values()
                .filter(|vm| {
                    !vm.internal.load(Ordering::Acquire)
                        && vm.warm_profile.as_deref() == Some(pool.id.as_str())
                })
                .count();
            let spare = (profile.admission.max_per_node.get() as usize).saturating_sub(active);
            retained.extend(pool.slot.recover_pool(
                candidates,
                &signature,
                pool.target.min(spare),
            )?);
        }
        // A recovered internal VM either belongs to an adoptable pool or must
        // give up its registry slot before any profile worker starts refilling.
        for (id, vm) in machines {
            if vm.recovered_internal && !retained.contains(&id) {
                vmm.delete(id)?;
            }
        }
        Ok(())
    }

    fn pool_slots(&self) -> Result<Vec<(String, Arc<ProfileSlot>)>, VmmError> {
        Ok(self
            .profiles
            .lock()
            .map_err(lock_error)?
            .iter()
            .map(|(profile, slot)| (profile.clone(), Arc::clone(slot)))
            .collect())
    }

    pub(super) fn idle_clones(
        &self,
        requested: Option<(&str, &MachineConfig)>,
    ) -> Result<HashMap<Uuid, IdleCloneDisposition>, VmmError> {
        let signature = requested
            .map(|(_, config)| Signature::new(config))
            .transpose()?;
        let mut clones = HashMap::new();
        for (profile, slot) in self.pool_slots()? {
            let Some(cache) = slot.available_cache() else {
                continue;
            };
            let requested_signature = signature
                .as_ref()
                .filter(|_| requested.is_some_and(|(id, _)| id == profile));
            let disposition = cache.disposition(&slot, requested_signature);
            clones.extend(cache.pool.iter().map(|&id| (id, disposition)));
        }
        Ok(clones)
    }

    pub(super) fn health(&self) -> BTreeMap<String, RecoveryCheck<WarmPoolStatus>> {
        self.health
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn record_health(&self, profile: &str, result: Result<(), RecoveryErrorClass>) {
        let mut health = self
            .health
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let check = health
            .get_mut(profile)
            .expect("warm profile registered before recovery");
        match result {
            Ok(()) => check.record_success(WarmPoolStatus::Ready, unix_millis().ok()),
            Err(error) => {
                check.record_failure(WarmPoolStatus::Failing, error, self.failure_threshold)
            }
        }
    }

    fn explain_failure(&self, profile: &str, text: Option<String>) {
        let mut health = self
            .health
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(check) = health.get_mut(profile) {
            check.last_error = text;
        }
    }

    fn record_refill(&self, profile: &str, result: Result<Refill, VmmError>) -> bool {
        match result {
            Ok(Refill::Added) => {
                self.record_health(profile, Ok(()));
                true
            }
            Ok(Refill::Satisfied) => {
                let mut health = self
                    .health
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                let check = health
                    .get_mut(profile)
                    .expect("warm profile registered before refill");
                if check.status == WarmPoolStatus::Failing {
                    check.record_success(WarmPoolStatus::Ready, unix_millis().ok());
                }
                false
            }
            Ok(Refill::Deferred | Refill::NoRoom(_)) => false,
            Err(error) => {
                self.record_health(profile, Err(RecoveryErrorClass::WarmRefill));
                tracing::warn!(%profile, %error, "warm pool refill failed");
                false
            }
        }
    }

    pub(super) fn stop_refill(&self) {
        self.stopping.store(true, Ordering::Release);
        if let Ok(_background) = self.background.lock() {
            self.template_cancelled.store(true, Ordering::Release);
        }
        if let Ok(worker) = self.worker.lock()
            && let Some(worker) = worker.as_ref()
        {
            worker.thread().unpark();
        }
    }

    pub(super) fn join_refill(&self) -> Result<(), VmmError> {
        self.stop_refill();
        let worker = self.worker.lock().map_err(lock_error)?.take();
        if let Some(worker) = worker {
            worker
                .join()
                .map_err(|_| VmmError::Driver("warm pool worker panicked".into()))?;
        }
        Ok(())
    }

    #[cfg(test)]
    fn prepare_profile(
        &self,
        vmm: &Firecracker,
        profile: &Profile,
        prefetch: bool,
    ) -> Result<Arc<ProfileSlot>, VmmError> {
        self.prepare_template(vmm, Uuid::new_v4(), profile, prefetch)
    }

    fn prepare_template(
        &self,
        vmm: &Firecracker,
        id: Uuid,
        profile: &Profile,
        prefetch: bool,
    ) -> Result<Arc<ProfileSlot>, VmmError> {
        profile
            .validate()
            .map_err(|error| VmmError::Driver(error.to_string()))?;
        let slot = self.slot(&profile.id)?;
        // If this try fails, the next one uses the profile as the node knows it.
        let wanted = slot.wanted.lock().map_err(lock_error)?.take();
        let config = match wanted {
            Some(config) => config,
            None => vmm.configure_warm_root(profile_machine_config(
                profile,
                vmm.prepare_image(&profile.guest)?,
            ))?,
        };
        let check = CreateCheck::cancellable(&self.template_cancelled);
        let signature = Signature::new(&config)?;
        {
            let mut cache = slot.cache.lock().map_err(lock_error)?;
            if cache.base.is_some() && cache.matching_base(&signature).is_none() {
                cache.discard_template(|id| vmm.delete(id))?;
            }
        }
        if let Some(recovered) = slot.recovered.get() {
            #[cfg(test)]
            run_test_hook(&slot.before_recovered_template);
            // The recovered pool remains available while the replacement
            // template takes a snapshot outside the published pool lock.
            let base = self.base(
                vmm,
                id,
                &config,
                &mut ProfileCache::default(),
                prefetch,
                check,
            )?;
            let mut cache = slot.cache.lock().map_err(lock_error)?;
            if recovered.signature != base.signature
                || recovered.recoverable_init != base.recoverable_init
            {
                while let Some(&id) = cache.pool.last() {
                    vmm.delete(id)?;
                    cache.pool.pop();
                }
            }
            cache.base = Some(base);
            drop(cache);
            return Ok(slot);
        }
        // Creates that looked before the build began wait for this lock. So it is not held
        // during the build.
        let mut built = ProfileCache {
            base: slot.cache.lock().map_err(lock_error)?.base.clone(),
            ..ProfileCache::default()
        };
        let base = self.base(
            vmm,
            id,
            &config,
            &mut built,
            prefetch,
            check.for_sandbox(id),
        )?;
        slot.cache.lock().map_err(lock_error)?.base = Some(base);
        Ok(slot)
    }

    fn recover(
        &self,
        vmm: &Firecracker,
        request: &CapacityRequest<'_>,
        resource: &str,
        releases: u64,
        completed: u64,
        check: CreateCheck<'_>,
    ) -> Result<Recovery, VmmError> {
        let _eviction = lock_for_create(&self.eviction, check).map_err(driver_error)?;
        let background = self.background.lock().map_err(lock_error)?;
        if self.releases.load(Ordering::Acquire) != releases || background.completed != completed {
            return Ok(Recovery::Retry);
        }
        // A template can hold a profile cache or the background operation
        // itself. Reclaim idle spares without waiting for that operation.
        let work = match request {
            CapacityRequest::Snapshot { internal: true, .. }
            | CapacityRequest::Create { template: true, .. } => None,
            _ => background.machine,
        };
        drop(background);
        let profile = if resource == super::WARM_PROFILE_SLOTS {
            let CapacityRequest::Create {
                profile: Some(profile),
                ..
            } = request
            else {
                return Ok(Recovery::Full);
            };
            Some(*profile)
        } else {
            None
        };
        let (active, spare): (Vec<_>, Vec<_>) = vmm
            .machines()?
            .iter()
            .map(|(&id, vm)| (id, Arc::clone(vm)))
            .partition(|(id, vm)| {
                profile.is_some_and(|profile| vm.warm_profile.as_deref() != Some(profile))
                    || (!vm.evictable(*id) && Some(*id) != work)
            });
        // A template can release its VM before the worker finishes
        // publishing the snapshot. Recheck admission in that window too.
        if self.releases.load(Ordering::Acquire) != releases
            || self.background.lock().map_err(lock_error)?.completed != completed
        {
            return Ok(Recovery::Retry);
        }
        if spare.is_empty() || !request.could_fit(vmm, &active, &spare)? {
            return Ok(Recovery::Full);
        }
        let idle = {
            let machines = vmm.machines()?;
            spare.iter().find_map(|(id, _)| {
                machines.get(id).filter(|vm| vm.evictable(*id)).map(|vm| {
                    // Fence adoption before releasing the map lock and keep
                    // charging the spare until deletion releases its resources.
                    vm.removing.store(true, Ordering::Release);
                    *id
                })
            })
        };
        if let Some(id) = idle {
            vmm.delete(id)?;
            #[cfg(test)]
            run_test_hook(&self.after_spare_eviction);
            return Ok(Recovery::Retry);
        }
        // A refill in this projection either still owns its reservation or
        // has just published it. A retry then sees the completed pool state.
        Ok(work
            .filter(|id| spare.iter().any(|(vm, _)| vm == id))
            .map_or(Recovery::Retry, Recovery::Wait))
    }

    fn slot(&self, profile: &str) -> Result<Arc<ProfileSlot>, VmmError> {
        let mut profiles = self.profiles.lock().map_err(lock_error)?;
        Ok(Arc::clone(profiles.entry(profile.into()).or_default()))
    }

    fn base(
        &self,
        vmm: &Firecracker,
        id: Uuid,
        config: &MachineConfig,
        cache: &mut ProfileCache,
        prefetch_node: bool,
        check: CreateCheck<'_>,
    ) -> Result<Arc<Base>, VmmError> {
        require_clone_support(config)?;
        let signature = Signature::new(config)?;
        if let Some(base) = cache.matching_base(&signature) {
            return Ok(Arc::clone(base));
        }
        cache.discard_template(|id| {
            check.check()?;
            vmm.delete(id)
        })?;
        let mut template = config.clone();
        template.egress.allowlist.clear();
        // A request builds its temporary VM under the same ID as its reservation.
        // The clone can use that ID only after the template jail has been removed.
        vmm.allocate(id, &template, None, true, None, check)?;
        let result = capture(vmm, id, &self.directory, prefetch_node, check).and_then(
            |(snapshot, recoverable_init)| {
                let base = Arc::new(Base {
                    config: config.clone(),
                    directory: self.directory.join(snapshot.id.to_string()),
                    snapshot,
                    signature,
                    recoverable_init,
                });
                for name in [MEMORY, VM_STATE] {
                    let path = base.directory.join(name);
                    chown(&path, Some(0), Some(0)).map_err(driver_error)?;
                    fs::set_permissions(path, fs::Permissions::from_mode(0o444))
                        .map_err(driver_error)?;
                }
                vmm.verify_snapshot(&base.directory, &base.snapshot, check)?;
                Ok(base)
            },
        );
        let cleanup = vmm.delete(id);
        let base = match (result, cleanup) {
            (Ok(base), Ok(())) => base,
            (Err(error), Ok(())) | (Ok(_), Err(error)) => return Err(error),
            (Err(error), Err(cleanup)) => {
                return Err(VmmError::Driver(format!(
                    "{error}; warm template cleanup failed: {cleanup}"
                )));
            }
        };
        cache.base = Some(Arc::clone(&base));
        Ok(base)
    }
}

struct CloneLaunch<'a> {
    id: Uuid,
    warmup: &'a [Vec<String>],
    config: &'a MachineConfig,
    check: CreateCheck<'a>,
    recoverable_init: bool,
}

impl CloneLaunch<'_> {
    fn cold(
        &self,
        vmm: &Firecracker,
        profile: &str,
        admission: &Admission<'_>,
    ) -> Result<(), VmmError> {
        let Self {
            id, config, check, ..
        } = *self;
        check.check()?;
        let _cold = CreatePhase::begin(id, "warm_cold_fallback");
        let machine = vmm.allocate(id, config, None, false, Some((profile, admission)), check)?;
        if let Err(error) = vmm.start_checked(id, check) {
            let _lifecycle = machine.lifecycle.lock().map_err(lock_error)?;
            return Err(vmm.failed_create_locked(id, &machine, io::Error::other(error)));
        }
        self.complete(vmm, &machine, false)?
            .map_or(Ok(()), |error| Err(driver_error(error)))
    }

    fn complete(
        &self,
        vmm: &Firecracker,
        machine: &Arc<Machine>,
        resume: bool,
    ) -> Result<Option<io::Error>, VmmError> {
        let Self {
            id,
            warmup,
            config,
            check,
            recoverable_init,
        } = *self;
        let _guest_ready = CreatePhase::begin(id, "guest_ready");
        let started = Instant::now();
        let _lifecycle = machine.lifecycle.lock().map_err(lock_error)?;
        CreatePhase::record_debug(id, "clone_lifecycle_wait", started.elapsed());
        if machine.removing.load(Ordering::Acquire) {
            return Err(VmmError::NotFound(id));
        }
        if let Err(error) = initialize(machine, id, check, resume, recoverable_init) {
            tracing::warn!(sandbox = %id, clone = %machine.record.id, resume, %error, "discarding clone after initialization failure");
            vmm.remove_locked(id, machine, true).map_err(|cleanup| {
                VmmError::Driver(format!("{error}; cleanup failed: {cleanup}"))
            })?;
            return Ok(Some(error));
        }
        let result = (|| -> io::Result<()> {
            {
                #[cfg(test)]
                run_test_hook(&vmm.warm.before_clone_warmup);
                let _warmup = CreatePhase::begin(id, "clone_warmup");
                run_warmup(machine, warmup, check)?;
            }
            // Drain initialization and warmup writes before granting credits.
            let flushed = {
                let _flush = CreatePhase::begin(id, "clone_flush");
                machine.guest(
                    Request::PrepareClone {
                        prefetch_node: false,
                        recoverable_init: false,
                    },
                    check.io_timeout(machine.readiness_timeout())?,
                    None,
                )?
            };
            let limit = match flushed {
                Reply::ClonePrepared => {
                    let _grant = CreatePhase::begin(id, "clone_credit_grant");
                    vmm.launch_disk_rate_limit(id, config)?
                }
                Reply::Invalid => vmm.disk_rate_limit(config, 0),
                _ => return Err(io::Error::other("guest could not flush clone writes")),
            };
            {
                let _patch = CreatePhase::begin(id, "clone_disk_limit");
                machine.update_disk_rate_limit(limit, true, check)?;
            }
            {
                let _egress = CreatePhase::begin(id, "clone_egress");
                check.check().map_err(io::Error::other)?;
                machine.update_internet_rate_limit(vmm.logical_cpus, check)?;
                machine.persist_clone_initialized()?;
                machine
                    .record
                    .network
                    .apply_claimed_egress(&vmm.host_network, &config.egress)?;
            }
            machine.clone_pending.store(false, Ordering::Release);
            Ok(())
        })();
        result
            .map(|()| None)
            .map_err(|error| vmm.failed_create_locked(id, machine, error))
    }
}

pub(super) fn require_clone_support(config: &MachineConfig) -> Result<(), VmmError> {
    if config.image.agent_protocol < pp_guest::CLONE_PROTOCOL {
        return Err(VmmError::Driver(
            "warm starts require a guest image with clone initialization support".into(),
        ));
    }
    Ok(())
}

enum Refill {
    Added,
    Satisfied,
    Deferred,
    NoRoom(VmmError),
}

fn refill_one(vmm: &Firecracker, pool: &PoolProfile, background: bool) -> Result<Refill, VmmError> {
    let id = Uuid::new_v4();
    let Some(_work) = vmm.warm.background_work(id)? else {
        return Ok(Refill::Deferred);
    };
    let base = {
        let mut cache = pool.slot.cache.lock().map_err(lock_error)?;
        let machines = vmm.machines()?;
        cache.pool.retain(|id| {
            machines.get(id).is_some_and(|machine| {
                machine.internal.load(Ordering::Acquire)
                    && !machine.removing.load(Ordering::Acquire)
            })
        });
        let Some(base) = &cache.base else {
            return Ok(Refill::Deferred);
        };
        let active = machines
            .iter()
            .filter(|(id, machine)| {
                machine.warm_profile.as_deref() == Some(pool.id.as_str())
                    // A claimed clone counts against the refill target even
                    // while its ownership record is being committed.
                    && (**id != machine.record.id || !machine.internal.load(Ordering::Acquire))
            })
            .count();
        drop(machines);
        let max_per_node = base
            .config
            .max_per_node
            .map_or(usize::from(MAX_SLOTS), |max| max.get() as usize);
        if !cache.can_refill(pool.target, active, max_per_node) {
            return Ok(Refill::Satisfied);
        }
        if !super::host::host_fd_headroom(base.config.resources.vcpu.get()).map_err(driver_error)? {
            return Ok(Refill::Deferred);
        }
        Arc::clone(base)
    };

    let check = if background {
        CreateCheck::cancellable(&vmm.warm.stopping)
    } else {
        CreateCheck::default()
    };
    #[cfg(test)]
    run_test_hook(&vmm.warm.before_refill_reserve);
    let restored = vmm
        .restore_at(
            id,
            &base.config,
            SnapshotFiles::Template(&base.directory, &pool.id, None),
            true,
            check,
        )
        .and_then(|vm| {
            let idle = IdleClone::new(base.signature.clone(), base.recoverable_init);
            if let Err(error) = write_json(&vm.directory.join(IDLE_CLONE_RECORD), &idle) {
                vmm.delete(id)?;
                return Err(driver_error(error));
            }
            Ok(vm)
        });
    #[cfg(test)]
    run_test_hook(&pool.slot.before_refill_publish);
    let mut cache = pool.slot.cache.lock().map_err(lock_error)?;
    let machine = match restored {
        Ok(machine) => machine,
        // Only for as long as a create or a wake takes the room.
        Err(VmmError::HostCapacity {
            resource: REFILL, ..
        }) => return Ok(Refill::Deferred),
        Err(error @ VmmError::HostCapacity { .. }) => return Ok(Refill::NoRoom(error)),
        Err(error) => return Err(error),
    };
    if !vmm.warm.stopping.load(Ordering::Acquire)
        && cache
            .base
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &base))
    {
        machine.idle_warm.store(true, Ordering::Release);
        cache.pool.push(id);
        return Ok(Refill::Added);
    }
    // The profile changed during restore. The old VM must never be adopted.
    drop(cache);
    vmm.delete(id)?;
    Ok(Refill::Deferred)
}

fn capture(
    vmm: &Firecracker,
    id: Uuid,
    directory: &Path,
    prefetch_node: bool,
    check: CreateCheck<'_>,
) -> Result<(Snapshot, bool), VmmError> {
    vmm.start_checked(id, check)?;
    #[cfg(test)]
    run_test_hook(&vmm.warm.before_template_capture);
    let machine = vmm.machine(id)?;
    let timeout = check
        .io_timeout(Duration::from_secs(5))
        .map_err(driver_error)?;
    let recoverable_init = match machine
        .guest(
            Request::PrepareClone {
                prefetch_node,
                recoverable_init: true,
            },
            timeout,
            None,
        )
        .map_err(driver_error)?
    {
        Reply::ClonePrepared => false,
        Reply::ClonePreparedWithRecovery => true,
        _ => {
            return Err(VmmError::Driver(
                "guest did not prepare a clone template".into(),
            ));
        }
    };
    // Clones initialize and warm up at workload rates. Launch credits are
    // charged and installed only after those writes have been flushed.
    let limit = vmm.disk_rate_limit(&machine.record.config, 0);
    machine
        .update_disk_rate_limit(limit, true, check)
        .map_err(driver_error)?;
    vmm.pause_checked(id, check)?;
    Ok((
        vmm.capture_snapshot(id, directory, check)?,
        recoverable_init,
    ))
}

fn prefetch_node(warmup: &[Vec<String>]) -> bool {
    matches!(warmup, [argv] if argv == &["node", "-v"])
}

fn run_warmup(machine: &Machine, warmup: &[Vec<String>], check: CreateCheck<'_>) -> io::Result<()> {
    for (index, argv) in warmup.iter().enumerate() {
        let timeout_ms = pp_guest::DEFAULT_EXEC_TIMEOUT_MS;
        let timeout = check.io_timeout(Duration::from_millis(u64::from(timeout_ms) + 1_000))?;
        let request = Request::exec(pp_api::ExecRequest {
            argv: argv.clone(),
            timeout_ms: Some(timeout_ms),
        });
        match machine.guest(request, timeout, None)? {
            Reply::Exec(reply) if reply.result.exit_code == 0 => {}
            _ => {
                return Err(io::Error::other(format!(
                    "warmup command {} failed",
                    index + 1
                )));
            }
        }
    }
    Ok(())
}

fn clone_identity(id: Uuid) -> io::Result<(String, [u8; 32])> {
    let mut seed = [0; 32];
    File::open("/dev/random")?.read_exact(&mut seed)?;
    Ok((id.simple().to_string(), seed))
}

fn initialize(
    machine: &Machine,
    id: Uuid,
    check: CreateCheck<'_>,
    resume: bool,
    recoverable: bool,
) -> io::Result<()> {
    let (machine_id, seed) = clone_identity(id)?;
    if resume {
        let _resume = CreatePhase::begin(id, "warm_resume");
        machine.api_checked("PATCH", "/vm", json!({"state": "Resumed"}), check)?;
    }
    let _initialize = CreatePhase::begin(id, "clone_initialize");
    confirm_initialization(
        id,
        machine_id,
        seed,
        recoverable,
        machine.readiness_timeout(),
        check,
        |request, timeout, request_started| {
            machine.guest(
                request,
                timeout,
                Some(GuestTiming::CloneInit(id, request_started)),
            )
        },
    )
}

fn confirm_initialization(
    id: Uuid,
    machine_id: String,
    seed: [u8; 32],
    recoverable: bool,
    timeout: Duration,
    check: CreateCheck<'_>,
    mut rpc: impl FnMut(Request, Duration, &mut bool) -> io::Result<Reply>,
) -> io::Result<()> {
    let nonce = recoverable.then(|| Uuid::new_v4().simple().to_string());
    // The guest listener survives but the snapshot resets the transport.
    // Once an initialization write may have reached the guest, reconnect to
    // retrieve the proof, and send it again only if the guest never got it.
    // The fresh listener must never learn the nonce from the confirmation
    // request.
    let started = Instant::now();
    let mut attempts = 0_u64;
    let mut request_started = false;
    let result = retry(
        check.io_timeout(timeout)?,
        Duration::from_millis(5),
        |remaining| {
            attempts += 1;
            let _rpc = CreatePhase::begin(id, "clone_initialize_rpc");
            let timeout = match check.io_timeout(remaining.min(Duration::from_millis(250))) {
                Ok(timeout) => timeout,
                Err(error) => return Ok(Err(error)),
            };
            let confirming = recoverable && request_started;
            let request = if confirming {
                Request::ConfirmClone {
                    machine_id: machine_id.clone(),
                }
            } else {
                Request::InitializeClone {
                    machine_id: machine_id.clone(),
                    seed,
                    unix_ns: unix_time_ns()?,
                    nonce: nonce.clone(),
                }
            };
            match rpc(request, timeout, &mut request_started) {
                // The write can time out before its first byte. A guest that
                // never got the request still waits for it, so send it again.
                // It serves connections in order, so the first one is over by
                // now. A guest that did start refuses a second request.
                Ok(Reply::Invalid) if confirming => {
                    request_started = false;
                    Err(io::Error::other("guest did not get the start request"))
                }
                Ok(reply) => Ok(require_initialized(reply, &machine_id, nonce.as_deref())),
                Err(error) if error.kind() == io::ErrorKind::BrokenPipe => {
                    Err(io::Error::new(io::ErrorKind::ConnectionReset, error))
                }
                Err(error) => Err(error),
            }
        },
    )
    .and_then(|result| result);
    tracing::debug!(target: "pp_create", sandbox = %id, attempts, elapsed_ms = started.elapsed().as_millis(), "clone initialization attempts");
    result
}

fn require_initialized(
    reply: Reply,
    expected_id: &str,
    expected_nonce: Option<&str>,
) -> io::Result<()> {
    match reply {
        Reply::CloneInitConfirmed { machine_id, nonce }
            if machine_id == expected_id && Some(nonce.as_str()) == expected_nonce =>
        {
            Ok(())
        }
        Reply::CloneInitialized if expected_nonce.is_none() => Ok(()),
        Reply::CloneInitFailed(stage) => Err(io::Error::other(format!(
            "guest clone initialization failed at {stage:?}"
        ))),
        _ => Err(io::Error::other(
            "guest did not confirm clone initialization",
        )),
    }
}

#[cfg(test)]
mod metal_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::firecracker::{MachineOwner, MachineRecord, Network, Process, read_json};
    use crate::{FakeVmm, create_clock_us};
    use std::{
        sync::atomic::{AtomicBool, AtomicU64},
        thread,
        time::Duration,
    };

    #[test]
    fn warm_failures_degrade_only_the_affected_profile() {
        let directory = tempfile::tempdir().unwrap();
        let mut warm = WarmStarts::open(directory.path().to_owned()).unwrap();
        warm.failure_threshold = NonZeroU32::new(2).unwrap();
        warm.health.lock().unwrap().extend([
            ("agent".into(), RecoveryCheck::default()),
            ("other".into(), RecoveryCheck::default()),
        ]);

        warm.record_health("agent", Err(RecoveryErrorClass::WarmTemplate));
        let health = warm.health();
        assert_eq!(health["agent"].status, WarmPoolStatus::Failing);
        assert_eq!(health["agent"].consecutive_failures, 1);
        assert!(!health["agent"].degraded);

        warm.record_health("agent", Err(RecoveryErrorClass::WarmTemplate));
        let health = warm.health();
        assert!(health["agent"].degraded);
        assert_eq!(
            health["agent"].last_error_class,
            Some(RecoveryErrorClass::WarmTemplate)
        );
        assert_eq!(health["other"].status, WarmPoolStatus::Preparing);
        assert!(!health["other"].degraded);

        warm.record_health("agent", Ok(()));
        let health = warm.health();
        assert_eq!(health["agent"].status, WarmPoolStatus::Ready);
        assert_eq!(health["agent"].consecutive_failures, 0);
        assert!(health["agent"].last_success_at_ms.is_some());
        assert!(!health["agent"].degraded);

        for _ in 0..2 {
            warm.record_refill("agent", Err(VmmError::Driver("restore failed".into())));
        }
        warm.record_refill("agent", Ok(Refill::Deferred));
        let health = warm.health();
        assert!(health["agent"].degraded);
        assert_eq!(
            health["agent"].last_error_class,
            Some(RecoveryErrorClass::WarmRefill)
        );

        assert!(warm.record_refill("agent", Ok(Refill::Added)));
        assert!(!warm.health()["agent"].degraded);
    }

    #[test]
    fn standalone_node_version_probe_requests_a_template_prefetch() {
        let probe = vec!["node".to_owned(), "-v".to_owned()];
        assert!(prefetch_node(std::slice::from_ref(&probe)));
        assert!(!prefetch_node(&[probe.clone(), probe]));
        assert!(!prefetch_node(&[vec![
            "node".into(),
            "-e".into(),
            "console.log(process.env)".into(),
        ]]));
        assert!(!prefetch_node(&[]));
    }

    #[test]
    fn clone_initialization_rejects_legacy_and_failure_replies() {
        let id = "expected";
        let nonce = "current";
        for reply in [
            Reply::Ok,
            Reply::ClonePrepared,
            Reply::Failed,
            Reply::Invalid,
            Reply::CloneInitialized,
            Reply::CloneInitConfirmed {
                machine_id: id.into(),
                nonce: "old".into(),
            },
            Reply::CloneInitConfirmed {
                machine_id: "wrong".into(),
                nonce: nonce.into(),
            },
        ] {
            assert!(require_initialized(reply, id, Some(nonce)).is_err());
        }
        assert!(require_initialized(Reply::CloneInitialized, id, None).is_ok());
        let error = require_initialized(
            Reply::CloneInitFailed(pp_guest::CloneInitStage::Identity),
            id,
            Some(nonce),
        )
        .unwrap_err();
        assert!(error.to_string().contains("Identity"));
    }

    #[test]
    fn clone_acknowledgement_is_recovered_after_the_first_connection_closes() {
        let id = Uuid::new_v4();
        let (identity, seed) = clone_identity(id).unwrap();
        let mut completed = None;
        let mut connected = false;
        confirm_initialization(
            id,
            identity.clone(),
            seed,
            true,
            Duration::from_secs(1),
            CreateCheck::default(),
            |request, _, request_started| match request {
                Request::InitializeClone {
                    machine_id,
                    seed: sent_seed,
                    nonce: Some(nonce),
                    ..
                } => {
                    assert_eq!(machine_id, identity);
                    assert_eq!(sent_seed, seed);
                    assert!(completed.is_none(), "initialization was already sent");
                    if !connected {
                        connected = true;
                        return Err(io::ErrorKind::BrokenPipe.into());
                    }
                    *request_started = true;
                    completed = Some(nonce);
                    Err(io::ErrorKind::BrokenPipe.into())
                }
                Request::ConfirmClone { machine_id } => {
                    assert_eq!(machine_id, identity);
                    let nonce = completed.take().expect("initialization was sent first");
                    Ok(Reply::CloneInitConfirmed { machine_id, nonce })
                }
                _ => panic!("unexpected clone initialization request"),
            },
        )
        .unwrap();
    }

    /// Runs one initialization against scripted answers. Returns its result and
    /// the requests it sent: `true` for a start request, `false` for a question.
    fn scripted_initialization(
        timeout: Duration,
        mut answer: impl FnMut(usize, Option<&str>, &str) -> io::Result<Reply>,
    ) -> (io::Result<()>, Vec<bool>) {
        let id = Uuid::new_v4();
        let (identity, seed) = clone_identity(id).unwrap();
        let mut sent = Vec::new();
        let mut first_nonce = None;
        let result = confirm_initialization(
            id,
            identity.clone(),
            seed,
            true,
            timeout,
            CreateCheck::default(),
            |request, _, request_started| {
                *request_started = true;
                let nonce = match request {
                    Request::InitializeClone {
                        machine_id,
                        seed: sent_seed,
                        nonce: Some(nonce),
                        ..
                    } => {
                        assert_eq!((machine_id, sent_seed), (identity.clone(), seed));
                        assert_eq!(first_nonce.get_or_insert_with(|| nonce.clone()), &nonce);
                        Some(nonce)
                    }
                    Request::ConfirmClone { machine_id } => {
                        assert_eq!(machine_id, identity);
                        None
                    }
                    _ => panic!("unexpected clone initialization request"),
                };
                sent.push(nonce.is_some());
                answer(sent.len(), nonce.as_deref(), &identity)
            },
        );
        (result, sent)
    }

    #[test]
    fn a_start_request_that_never_arrived_is_sent_again() {
        let (result, sent) = scripted_initialization(
            Duration::from_secs(5),
            |attempt, nonce, identity| match attempt {
                1 => Err(io::ErrorKind::TimedOut.into()),
                2 => Ok(Reply::Invalid),
                _ => Ok(Reply::CloneInitConfirmed {
                    machine_id: identity.into(),
                    nonce: nonce.expect("the start request is sent again").into(),
                }),
            },
        );
        result.unwrap();
        assert_eq!(sent, [true, false, true]);
    }

    #[test]
    fn warm_failures_wait_longer_with_a_random_spread_and_a_limit() {
        let now = Instant::now();
        let mut retry = WarmRetry::new(now);
        retry.failed(now, 1000);
        assert_eq!(retry.next - now, Duration::from_secs(6));
        retry.failed(now, 0);
        assert_eq!(retry.next - now, Duration::from_secs(10));
        for _ in 0..10 {
            retry.failed(now, 15_000);
        }
        assert_eq!(retry.next - now, Duration::from_secs(60));
        retry.failed(now, 0);
        assert_eq!(retry.next - now, Duration::from_secs(45));
        retry = WarmRetry::new(now);
        retry.failed(now, 0);
        assert_eq!(retry.next - now, Duration::from_secs(5));
    }

    #[test]
    fn a_template_that_gave_way_waits_for_room_and_not_for_a_failure() {
        let mut now = Instant::now();
        let mut retry = WarmRetry::new(now);
        // A burst of new sandboxes takes its room again and again.
        for _ in 0..10 {
            retry.gave_way(now);
            assert_eq!(retry.next - now, TEMPLATE_ROOM_INTERVAL);
            now = retry.next;
        }
        // Then the server is full for ten minutes. It looks for room all the time, but
        // health counts that only now and then.
        let mut counted = Vec::new();
        for second in 0..600 {
            if retry.template_without_room(now, 0) {
                counted.push(second);
            }
            assert_eq!(retry.next - now, TEMPLATE_ROOM_INTERVAL);
            now = retry.next;
        }
        assert_eq!(counted[..5], [14, 19, 29, 49, 89]);
        assert!(counted.len() < 20, "{counted:?}");
        // A build that fails after that is its first failure.
        retry.failed(now, 0);
        assert_eq!(retry.next - now, Duration::from_secs(5));
        // Without a reason to wait, health shows a full server at once.
        assert!(WarmRetry::new(now).template_without_room(now, 0));
    }

    #[test]
    fn a_full_server_is_news_only_once() {
        let mut retry = WarmRetry::new(Instant::now());
        assert!(retry.found_no_room());
        assert!(!retry.found_no_room());
        // There was room in between.
        retry = WarmRetry::new(Instant::now());
        assert!(retry.found_no_room());
    }

    #[test]
    fn a_guest_that_refuses_the_start_request_is_given_up_at_once() {
        let started = Instant::now();
        let (result, sent) =
            scripted_initialization(Duration::from_secs(30), |attempt, _, _| match attempt {
                1 => Err(io::ErrorKind::TimedOut.into()),
                _ => Ok(Reply::Invalid),
            });
        assert!(result.is_err());
        assert_eq!(sent, [true, false, true]);
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn a_guest_that_never_gets_the_start_request_is_given_up_in_time() {
        let started = Instant::now();
        let (result, sent) =
            scripted_initialization(Duration::from_millis(200), |_, nonce, _| match nonce {
                Some(_) => Err(io::ErrorKind::TimedOut.into()),
                None => Ok(Reply::Invalid),
            });
        assert!(result.is_err());
        assert!(sent.len() > 3);
        assert!(started.elapsed() >= Duration::from_millis(200));
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn clone_identity_uses_the_request_id_and_fresh_host_entropy() {
        use std::collections::HashSet;

        let mut ids = HashSet::new();
        let mut seeds = HashSet::new();
        for _ in 0..100 {
            let id = Uuid::new_v4();
            let (machine_id, seed) = clone_identity(id).unwrap();
            assert_eq!(Uuid::parse_str(&machine_id).unwrap(), id);
            assert!(ids.insert(machine_id));
            assert!(seeds.insert(seed));
        }
    }

    #[test]
    fn idle_and_active_clones_share_profile_capacity() {
        let mut cache = ProfileCache {
            pool: (0..100).map(|_| Uuid::new_v4()).collect(),
            ..ProfileCache::default()
        };
        assert!(!cache.can_refill(100, 0, 100));
        cache.pool.pop();
        assert!(!cache.can_refill(100, 1, 100));
        assert!(cache.can_refill(100, 0, 100));
        cache.pool.truncate(1);
        assert!(!cache.can_refill(1, 0, 100));
        assert!(!cache.can_refill(2, 99, 100));
        assert!(cache.can_refill(2, 98, 100));
    }

    #[test]
    fn recovery_registers_only_compatible_clones_within_the_remaining_slots() {
        let slot = ProfileSlot::default();
        let signature = Signature {
            config: b"profile".to_vec(),
            assets: [(1, 2, 3, 4); 2],
        };
        let mut stale = signature.clone();
        stale.assets[0].3 += 1;
        let id = Uuid::from_u128;
        let record = IdleClone::new;
        let candidates = vec![
            (id(5), record(signature.clone(), true)),
            (id(4), record(signature.clone(), true)),
            (id(3), record(signature.clone(), false)),
            (id(2), record(signature.clone(), true)),
            (id(1), record(stale, true)),
        ];
        let retained = slot.recover_pool(candidates, &signature, 2).unwrap();
        assert_eq!(retained, [id(2), id(4)]);
        let cache = slot.cache.lock().unwrap();
        assert_eq!(cache.pool, retained);
        assert!(!cache.can_refill(4, 2, 4));
    }

    #[test]
    fn recovery_rejects_incompatible_retained_clone_versions() {
        let signature = Signature {
            config: b"profile".to_vec(),
            assets: [(1, 2, 3, 4); 2],
        };
        let record = || IdleClone::new(signature.clone(), true);
        let candidates = vec![
            (
                Uuid::from_u128(1),
                IdleClone {
                    compatibility_version: IDLE_CLONE_COMPATIBILITY_VERSION + 1,
                    ..record()
                },
            ),
            (
                Uuid::from_u128(2),
                IdleClone {
                    runtime_version: "0.0.0".into(),
                    ..record()
                },
            ),
            (
                Uuid::from_u128(3),
                IdleClone {
                    firecracker_version: "v0.0.0".into(),
                    ..record()
                },
            ),
            (Uuid::from_u128(4), record()),
        ];
        let slot = ProfileSlot::default();
        assert_eq!(
            slot.recover_pool(candidates, &signature, 4).unwrap(),
            [Uuid::from_u128(4)]
        );
    }

    #[test]
    fn retained_clone_record_rejects_unknown_fields() {
        let signature = Signature {
            config: b"profile".to_vec(),
            assets: [(1, 2, 3, 4); 2],
        };
        let record = serde_json::to_value(IdleClone::new(signature, true)).unwrap();
        assert!(serde_json::from_value::<IdleClone>(record.clone()).is_ok());
        let mut versioned = record.clone();
        versioned["version"] = json!("incompatible");
        let mut nested = record;
        nested["signature"]["version"] = json!("incompatible");
        for bad in [versioned, nested] {
            let error = serde_json::from_value::<IdleClone>(bad).err().unwrap();
            assert!(error.to_string().contains("unknown field `version`"));
        }
    }

    #[test]
    fn duplicate_identical_profiles_are_rejected() {
        let profiles = pp_profile::built_in_profiles().unwrap();
        assert!(validate_profile_ids(&profiles).is_ok());
        let profile = profiles.into_iter().next().unwrap();
        let error = validate_profile_ids(&[profile.clone(), profile.clone()]).unwrap_err();
        assert!(
            error
                .to_string()
                .contains(&format!("duplicate profile ID: {}", profile.id))
        );
    }

    fn pooled_machine(pooled: Uuid, directory: &Path) -> Arc<Machine> {
        let mut profile = pp_profile::built_in_profiles().unwrap().remove(0);
        profile.egress.allowlist.clear();
        let config = MachineConfig {
            placement: None,
            image: FakeVmm::default().prepare_image(&profile.guest).unwrap(),
            resources: profile.resources,
            max_per_node: None,
            egress: profile.egress,
            readiness: profile.readiness,
        };
        Arc::new(Machine {
            directory: directory.to_owned(),
            record: MachineRecord {
                swap_mib: 0,
                numa_node: Some(3),
                id: pooled,
                slot: 0,
                uid: 1,
                root: directory.join("root"),
                network: Network::new(pooled, 0),
                config,
                disk_rate_limit: None,
                reserved_disk_mib: 0,
                owner: Some(MachineOwner::Internal),
                clone_initialized: None,
                warm_profile: Some("agent".into()),
            },
            process: Mutex::new(None),
            lifecycle: Mutex::new(()),
            sleep_lease_updates: Mutex::new(()),
            guest_operations: 0.into(),
            sleep_phase: 0.into(),
            sleep_demand: 0.into(),
            wake_ready: AtomicBool::new(false),
            finishing_save: AtomicBool::new(false),
            idle_sleep_cancelled: Mutex::new(0),
            reserved_disk_mib: AtomicU64::new(0),
            sleep_image_mib: AtomicU64::new(0),
            away: Mutex::new(None),
            verified_sleep_image: Mutex::new(None),
            anonymous_sleep_memory: AtomicBool::new(false),
            sleep_base: Mutex::new(None),
            sleep_saves_all_memory: AtomicBool::new(false),
            slow_repeat_sleep: Mutex::new(None),
            sleep_unreadable: Mutex::new(None),
            retain_disk: AtomicBool::new(false),
            hosted: AtomicBool::new(false),
            lease_expired: AtomicBool::new(false),
            network_started: AtomicBool::new(false),
            network_prepared: AtomicBool::new(false),
            internal: AtomicBool::new(true),
            removing: AtomicBool::new(false),
            exited: AtomicBool::new(false),
            backup_resume_failed: AtomicBool::new(false),
            reattached_paused: AtomicBool::new(false),
            clone_pending: AtomicBool::new(true),
            spawned: AtomicBool::new(true),
            warm_profile: Some("agent".into()),
            idle_warm: AtomicBool::new(true),
            recovered_internal: false,
            recovered_internal_paused: false,
            updated_disk_rate_limit: Mutex::new(None),
            on_wake: Default::default(),
            sleep_drops_memory: AtomicBool::new(false),
        })
    }

    fn ignore_abandon(_: Uuid, _: &Arc<Machine>) -> Result<(), VmmError> {
        panic!("unexpected adoption cleanup")
    }

    // The admission, the projection and the wait are real. Only the VMs are missing.
    #[test]
    fn a_create_gets_the_room_of_a_template_or_hears_that_the_server_is_busy() {
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Holder {
            Template,
            StuckTemplate,
            Customer,
        }
        for (holder, snapshot) in [
            (Holder::Template, false),
            (Holder::StuckTemplate, false),
            (Holder::StuckTemplate, true),
            (Holder::Customer, false),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let vmm = super::super::retained::hold_tests::fixture_driver(directory.path());
            fs::create_dir(&vmm.jails).unwrap();
            let id = Uuid::new_v4();
            let mut machine = pooled_machine(id, directory.path());
            let config = machine.record.config.clone();
            let vm = Arc::get_mut(&mut machine).unwrap();
            vm.warm_profile = None;
            vm.idle_warm = AtomicBool::new(false);
            vm.internal = AtomicBool::new(holder != Holder::Customer);
            vmm.machines().unwrap().insert(id, machine);
            let request = if snapshot {
                CapacityRequest::Snapshot {
                    disk: 1,
                    internal: false,
                }
            } else {
                CapacityRequest::Create {
                    config: &config,
                    profile: None,
                    disk: 1,
                    template: false,
                }
            };
            let cancelled = AtomicBool::new(false);
            let started = Instant::now();
            let expires = create_clock_us() + 2_000_000;
            let (began, begun) = std::sync::mpsc::channel();
            let (result, ended) = thread::scope(|scope| {
                scope.spawn(|| {
                    let work = (holder != Holder::Customer)
                        .then(|| vmm.warm.background_work(id).unwrap().unwrap());
                    began.send(()).unwrap();
                    if holder == Holder::Template {
                        while !vmm.warm.template_cancelled.load(Ordering::Acquire) {
                            assert!(started.elapsed() < Duration::from_secs(10));
                            thread::sleep(Duration::from_millis(1));
                        }
                        vmm.machines().unwrap().remove(&id);
                    } else {
                        thread::sleep(Duration::from_millis(2_500));
                    }
                    drop(work);
                });
                begun.recv().unwrap();
                let result = vmm.warm.prioritize(
                    &vmm,
                    CreateCheck::new(&cancelled, expires),
                    request,
                    |_, _| {
                        if vmm.machines()?.is_empty() {
                            return Ok(());
                        }
                        Err(VmmError::HostCapacity {
                            resource: "vCPU",
                            limit: 1,
                            current: 1,
                        })
                    },
                );
                (result, create_clock_us())
            });
            let told_to_stop = vmm.warm.template_cancelled.load(Ordering::Acquire);
            match (holder, snapshot) {
                (Holder::Template, _) => result.unwrap(),
                (Holder::StuckTemplate, false) => {
                    assert!(matches!(result, Err(VmmError::RoomBusy)), "{result:?}");
                    // Early enough for the caller to hear it and ask again.
                    assert!(ended < expires - 500_000);
                    assert!(told_to_stop);
                }
                _ => {
                    assert!(
                        matches!(result, Err(VmmError::HostCapacity { .. })),
                        "{holder:?}: {result:?}"
                    );
                    assert!(!told_to_stop);
                }
            }
        }
    }

    #[test]
    fn a_new_signature_reclaims_the_stale_clone_in_its_own_pool() {
        use super::super::{commitments, numa, warm_capacity};

        let dir = tempfile::tempdir().unwrap();
        let warmed = WarmStarts::open(dir.path().join("warm")).unwrap();
        let slot = warmed.slot("agent").unwrap();
        let id = Uuid::new_v4();
        let machine = pooled_machine(id, dir.path());
        let mut config = machine.record.config.clone();
        for (path, target) in [
            ("rootfs", &mut config.image.image_ref),
            ("kernel", &mut config.image.kernel_ref),
        ] {
            let asset = dir.path().join(path);
            fs::write(&asset, path).unwrap();
            *target = asset.to_str().unwrap().into();
        }
        let snapshot_dir = dir.path().join("snapshot");
        fs::create_dir(&snapshot_dir).unwrap();
        {
            let mut cache = slot.cache.lock().unwrap();
            cache.pool.push(id);
            cache.base = Some(Arc::new(Base {
                config: config.clone(),
                signature: Signature::new(&config).unwrap(),
                directory: snapshot_dir,
                snapshot: Snapshot {
                    id: Uuid::new_v4(),
                    metadata: crate::SnapshotMetadata {
                        format_version: String::new(),
                        vmm: String::new(),
                        vmm_version: String::new(),
                        cpu_model: String::new(),
                    },
                },
                recoverable_init: true,
            }));
        }
        assert_eq!(
            warmed.idle_clones(Some(("agent", &config))).unwrap()[&id],
            IdleCloneDisposition::Compatible
        );

        let new_kernel = dir.path().join("new-kernel");
        fs::write(&new_kernel, b"new kernel image").unwrap();
        config.image.kernel_ref = new_kernel.to_str().unwrap().into();
        let idle = warmed.idle_clones(Some(("agent", &config))).unwrap();
        assert_eq!(idle[&id], IdleCloneDisposition::StaleTemplate);
        let mut snapshot = vec![(id, machine, 4096)];
        for _ in 0..6 {
            let id = Uuid::new_v4();
            let active = pooled_machine(id, dir.path());
            active.internal.store(false, Ordering::Release);
            snapshot.push((id, active, 4096));
        }
        let topology = numa::Topology::default();
        assert_eq!(
            commitments(
                &topology,
                snapshot.iter().map(|(_, vm, _)| vm.as_ref()),
                &config
            )
            .0
            .total
            .vcpus,
            7
        );
        let plan = warm_capacity(&snapshot, 8192, true, &idle).unwrap();
        assert_eq!(
            (
                plan.reusable,
                plan.reclaimable.len(),
                plan.active.len(),
                plan.reserved_disk
            ),
            (0, 1, 6, 8192 + 6 * 4096)
        );
        let mut cache = slot.cache.lock().unwrap();
        assert!(
            cache
                .matching_base(&Signature::new(&config).unwrap())
                .is_none()
        );
        let mut removed = Vec::new();
        cache
            .discard_template(|id| {
                removed.push(id);
                Ok(())
            })
            .unwrap();
        assert_eq!(removed, [id]);
        assert!(cache.pool.is_empty());
    }

    #[test]
    fn measured_warm_slots_match_adoption_and_eviction() {
        use super::super::{
            Placement,
            capacity::{Memory, Oversubscription},
            commitments, numa, warm_capacity,
        };

        let directory = tempfile::tempdir().unwrap();
        let idle_id = Uuid::new_v4();
        let idle = pooled_machine(idle_id, directory.path());
        let config = &idle.record.config;
        let mut snapshot = vec![(idle_id, Arc::clone(&idle), 4096)];
        for _ in 0..7 {
            let id = Uuid::new_v4();
            let machine = pooled_machine(id, directory.path());
            machine.internal.store(false, Ordering::Release);
            snapshot.push((id, machine, 4096));
        }
        let topology = numa::Topology::default();
        let placement = Placement {
            topology: &topology,
            cpus: 8,
            reserve: 2048,
            policy: Oversubscription::default(),
        };
        let memory = Memory {
            total: 32768,
            available: 32768,
            swap: 0,
            swap_free: 0,
            pressure: false,
        };
        let fit = |machines: Vec<&Machine>| {
            let (usage, numa_usage) = commitments(&topology, machines, config);
            placement.select(&memory, &usage, &numa_usage, config, || Ok([]))
        };
        assert!(fit(snapshot.iter().map(|(_, vm, _)| vm.as_ref()).collect()).is_err());

        let retained = 8_192;
        for reusable in [false, true] {
            let plan = warm_capacity(
                &snapshot,
                retained,
                true,
                &HashMap::from([(
                    idle_id,
                    if reusable {
                        IdleCloneDisposition::Compatible
                    } else {
                        IdleCloneDisposition::OtherPool
                    },
                )]),
            )
            .unwrap();
            let mut pool = ProfileCache {
                pool: vec![idle_id],
                ..ProfileCache::default()
            };
            let machines = Mutex::new(
                snapshot
                    .iter()
                    .map(|(id, vm, _)| (*id, Arc::clone(vm)))
                    .collect(),
            );
            if reusable {
                assert_eq!(
                    (plan.reusable, plan.reclaimable.len(), plan.reserved_disk),
                    (1, 0, retained + 8 * 4096)
                );
                assert!(fit(plan.active).is_err());
                let abandon = |_: Uuid, _: &Arc<Machine>| Ok(());
                assert!(
                    pool.claim(
                        Uuid::new_v4(),
                        &machines,
                        CreateCheck::default(),
                        &abandon,
                        |_| Ok(())
                    )
                    .unwrap()
                    .is_some()
                );
            } else {
                assert_eq!(
                    (plan.reusable, plan.reclaimable.len(), plan.reserved_disk),
                    (0, 1, retained + 7 * 4096)
                );
                assert!(fit(plan.active).is_ok());
                let evicted = machines
                    .lock()
                    .unwrap()
                    .iter()
                    .find_map(|(&id, machine)| machine.evictable(id).then_some(id))
                    .unwrap();
                assert_eq!(evicted, idle_id);
                let mut remaining = machines.lock().unwrap();
                remaining.remove(&evicted).unwrap();
                assert!(fit(remaining.values().map(Arc::as_ref).collect()).is_ok());
            }
        }
    }

    #[test]
    fn dropped_adoption_cleans_up_the_claimed_clone() {
        let pooled = Uuid::new_v4();
        let sandbox = Uuid::new_v4();
        let dir = tempfile::tempdir().unwrap();
        let machine = pooled_machine(pooled, dir.path());
        let machines = Mutex::new(HashMap::from([(pooled, Arc::clone(&machine))]));
        let mut cache = ProfileCache {
            pool: vec![pooled],
            ..ProfileCache::default()
        };
        let abandon = |id, abandoned: &Arc<Machine>| {
            assert_eq!(id, sandbox);
            assert!(Arc::ptr_eq(abandoned, &machine));
            let removed = machines.lock().unwrap().remove(&id).unwrap();
            assert!(Arc::ptr_eq(&removed, &machine));
            Ok(())
        };

        let adoption = cache
            .claim(sandbox, &machines, CreateCheck::default(), &abandon, |_| {
                Ok(())
            })
            .unwrap()
            .unwrap();
        assert!(machines.lock().unwrap().contains_key(&sandbox));
        drop(adoption);
        assert!(machines.lock().unwrap().is_empty());
        assert!(cache.pool.is_empty());
    }

    #[test]
    fn shutdown_only_selects_warm_machines_under_their_physical_id() {
        let pooled = Uuid::new_v4();
        let sandbox = Uuid::new_v4();
        let dir = tempfile::tempdir().unwrap();
        let machine = pooled_machine(pooled, dir.path());
        assert!(machine.needs_warm_shutdown(pooled));
        assert!(!machine.needs_warm_shutdown(sandbox));
        machine
            .remove_if_idle_warm_on_shutdown(sandbox, || {
                panic!("shutdown tried to remove a clone claimed under a sandbox ID")
            })
            .unwrap();
        // Simulate a state change after the shutdown scan and before cleanup.
        machine.internal.store(false, Ordering::Release);
        machine
            .remove_if_idle_warm_on_shutdown(pooled, || {
                panic!("shutdown tried to remove a clone that is no longer internal")
            })
            .unwrap();
    }

    #[test]
    fn deletion_fence_prevents_adoption_and_retains_its_reservation() {
        let id = Uuid::new_v4();
        let requested = Uuid::new_v4();
        let directory = tempfile::tempdir().unwrap();
        let machine = pooled_machine(id, directory.path());
        let machines = Mutex::new(HashMap::from([(id, Arc::clone(&machine))]));
        let mut cache = ProfileCache {
            pool: vec![id],
            ..ProfileCache::default()
        };
        {
            let _machines = machines.lock().unwrap();
            machine.removing.store(true, Ordering::Release);
        }
        assert!(
            cache
                .claim(
                    requested,
                    &machines,
                    CreateCheck::default(),
                    &ignore_abandon,
                    |_| Ok(())
                )
                .unwrap()
                .is_none()
        );
        assert!(cache.pool.is_empty());
        let machines = machines.lock().unwrap();
        assert!(Arc::ptr_eq(&machines[&id], &machine));
        assert!(!machines.contains_key(&requested));
    }

    #[test]
    fn warm_adoption_persists_the_new_sandbox_id_before_returning() {
        let physical = Uuid::new_v4();
        let sandbox = Uuid::new_v4();
        let directory = tempfile::tempdir().unwrap();
        let machine = pooled_machine(physical, directory.path());
        machine.save().unwrap();
        let child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        *machine.process.lock().unwrap() = Some(Process::new(child).unwrap());
        let machines = Mutex::new(HashMap::from([(physical, Arc::clone(&machine))]));
        let mut cache = ProfileCache {
            pool: vec![physical],
            ..ProfileCache::default()
        };
        let result = cache
            .claim(
                sandbox,
                &machines,
                CreateCheck::default(),
                &ignore_abandon,
                |_| Ok(()),
            )
            .unwrap()
            .unwrap()
            .persist(Machine::assign_sandbox);
        let mut process = machine.process.lock().unwrap();
        let child = process.as_mut().unwrap().child.as_mut().unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(result.is_ok());
        let saved: MachineRecord = read_json(&directory.path().join("vm.json")).unwrap();
        assert_eq!(saved.id, physical);
        assert_eq!(saved.owner, Some(MachineOwner::Sandbox(sandbox)));
        assert!(machines.lock().unwrap().contains_key(&sandbox));
    }

    #[test]
    fn failed_ownership_sync_keeps_the_clone_reserved_for_cleanup() {
        let pooled = Uuid::new_v4();
        let sandbox = Uuid::new_v4();
        let dir = tempfile::tempdir().unwrap();
        let machine = pooled_machine(pooled, dir.path());
        let machines = Mutex::new(HashMap::from([(pooled, Arc::clone(&machine))]));
        let mut cache = ProfileCache {
            pool: vec![pooled],
            ..ProfileCache::default()
        };

        let adoption = cache
            .claim(
                sandbox,
                &machines,
                CreateCheck::default(),
                &ignore_abandon,
                |_| Ok(()),
            )
            .unwrap()
            .unwrap();
        let result = adoption.persist(|machine, id| {
            machine.assign_sandbox(id)?;
            Err(io::Error::other(
                "injected directory sync failure after rename",
            ))
        });

        assert!(matches!(result, Err(VmmError::Driver(_))));
        assert!(machine.internal.load(Ordering::Acquire));
        assert!(machine.removing.load(Ordering::Acquire));
        assert!(cache.pool.is_empty());
        let machines = machines.lock().unwrap();
        assert!(!machines.contains_key(&pooled));
        assert!(Arc::ptr_eq(&machines[&sandbox], &machine));
    }

    #[test]
    fn expiry_while_waiting_to_adopt_keeps_the_pool_machine_available() {
        let pooled = Uuid::new_v4();
        let requested = Uuid::new_v4();
        let directory = tempfile::tempdir().unwrap();
        let machine = pooled_machine(pooled, directory.path());
        let machines = Mutex::new(HashMap::from([(pooled, Arc::clone(&machine))]));
        let mut cache = ProfileCache {
            pool: vec![pooled],
            ..ProfileCache::default()
        };
        let cancelled = AtomicBool::new(false);
        let expiry = create_clock_us() + 100_000;
        let guard = machines.lock().unwrap();
        thread::scope(|scope| {
            let adoption = scope.spawn(|| {
                cache.claim(
                    requested,
                    &machines,
                    CreateCheck::new(&cancelled, expiry),
                    &ignore_abandon,
                    |_| Ok(()),
                )
            });
            while create_clock_us() < expiry {
                thread::sleep(Duration::from_millis(1));
            }
            drop(guard);
            assert!(adoption.join().unwrap().is_err());
        });
        assert_eq!(cache.pool, [pooled]);
        assert!(machine.internal.load(Ordering::Acquire));
        assert!(!machines.lock().unwrap().contains_key(&requested));

        cache
            .claim(
                requested,
                &machines,
                CreateCheck::default(),
                &ignore_abandon,
                |_| Ok(()),
            )
            .unwrap()
            .unwrap()
            .persist(Machine::assign_sandbox)
            .unwrap();
        assert!(cache.pool.is_empty());
        assert!(!machine.internal.load(Ordering::Acquire));
        let machines = machines.lock().unwrap();
        assert!(!machines.contains_key(&pooled));
        assert!(Arc::ptr_eq(&machines[&requested], &machine));
        assert_eq!(machines[&requested].record.numa_node, Some(3));
    }

    #[test]
    fn disk_pressure_rejects_adoption_without_consuming_a_warm_vm() {
        let pooled = Uuid::new_v4();
        let requested = Uuid::new_v4();
        let directory = tempfile::tempdir().unwrap();
        let machine = pooled_machine(pooled, directory.path());
        let machines = Mutex::new(HashMap::from([(pooled, Arc::clone(&machine))]));
        let mut cache = ProfileCache {
            pool: vec![pooled],
            ..ProfileCache::default()
        };

        let result = cache.claim(
            requested,
            &machines,
            CreateCheck::default(),
            &ignore_abandon,
            |_| super::super::check_capacity("disk", 64, 0, 1024),
        );
        assert!(matches!(
            result,
            Err(VmmError::HostCapacity {
                resource: "disk",
                ..
            })
        ));
        assert_eq!(cache.pool, [pooled]);
        assert!(machine.internal.load(Ordering::Acquire));
        assert!(!machines.lock().unwrap().contains_key(&requested));
        cache
            .claim(
                requested,
                &machines,
                CreateCheck::default(),
                &ignore_abandon,
                |_| Ok(()),
            )
            .unwrap()
            .unwrap()
            .persist(Machine::assign_sandbox)
            .unwrap();
    }
}
