use super::{
    FIRECRACKER_VERSION, Firecracker, GuestTiming, MAX_SLOTS, MEMORY, Machine, SnapshotFiles,
    VM_STATE, WARM_PROFILE_SLOTS, driver_error, lock_error, lock_for_create, read_json, retry,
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
    collections::{BTreeMap, HashMap, HashSet},
    fs::{self, File},
    io::{self, Read},
    num::NonZeroU32,
    os::unix::fs::{MetadataExt, PermissionsExt, chown},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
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
    refill_done: Condvar,
    preparing: AtomicBool,
    recovered: OnceLock<IdleClone>,
    #[cfg(test)]
    before_recovered_template: TestHook,
    #[cfg(test)]
    before_cold_start: TestHook,
}
const REFILL_INTERVAL: Duration = Duration::from_millis(250);
const PREPARE_RETRY: Duration = Duration::from_secs(5);
const IDLE_CLONE_RECORD: &str = "warm-clone.json";
// Bump when the retained clone, snapshot, or initialization contract changes.
const IDLE_CLONE_COMPATIBILITY_VERSION: u32 = 1;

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

    fn claim_after_refill<'a>(
        &self,
        vmm: &Firecracker,
        id: Uuid,
        base: &Arc<Base>,
        check: CreateCheck<'_>,
        abandon: AbandonAdoption<'a>,
    ) -> Result<Option<Adoption<'a>>, VmmError> {
        let mut cache = self.lock_cache(id, check)?;
        while cache
            .base
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, base))
        {
            if let Some(adoption) = cache.claim(id, &vmm.machines, check, abandon, |machines| {
                vmm.check_create_slots(machines)?;
                vmm.check_warm_admission()
            })? {
                return Ok(Some(adoption));
            }
            if !cache.refilling {
                break;
            }
            let timeout = check
                .io_timeout(Duration::from_millis(50))
                .map_err(driver_error)?;
            let started = Instant::now();
            (cache, _) = self
                .refill_done
                .wait_timeout(cache, timeout)
                .map_err(lock_error)?;
            CreatePhase::record_debug(id, "warm_refill_wait", started.elapsed());
        }
        Ok(None)
    }

    fn prepared_after_cold_fallback(
        &self,
        result: Result<(), VmmError>,
        id: Uuid,
        config: &MachineConfig,
        check: CreateCheck<'_>,
    ) -> Result<Option<std::sync::MutexGuard<'_, ProfileCache>>, VmmError> {
        let error = match result {
            Ok(()) => return Ok(None),
            Err(
                error @ VmmError::HostCapacity {
                    resource: WARM_PROFILE_SLOTS,
                    ..
                },
            ) => error,
            Err(error) => return Err(error),
        };
        // Without a recovered pool the worker holds the cache lock while it
        // builds the template, so waiting here would turn a real capacity
        // rejection into a deadline error.
        if self.recovered.get().is_none() && self.preparing.load(Ordering::Acquire) {
            return Err(error);
        }
        // The worker may have published a template and reserved the last slot
        // while the request was moving from the recovered pool to cold admission.
        let cache = self.lock_cache(id, check)?;
        if let Some(base) = &cache.base
            && base.signature == Signature::new(config).map_err(driver_error)?
        {
            return Ok(Some(cache));
        }
        Err(error)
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
    worker: Mutex<Option<JoinHandle<()>>>,
    stopping: AtomicBool,
}

#[derive(Default)]
struct ProfileCache {
    base: Option<Arc<Base>>,
    pool: Vec<Uuid>,
    refilling: bool,
    last_launch_or_eviction: Option<Instant>,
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

impl Machine {
    pub(super) fn evictable(&self, id: Uuid, pooled: bool) -> bool {
        (pooled || self.recovered_internal)
            && id == self.record.id
            && self.internal.load(Ordering::Acquire)
            && !self.removing.load(Ordering::Acquire)
    }

    pub(super) fn recovered_evictable(&self, id: Uuid) -> bool {
        self.evictable(id, false)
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
    fn take_evictable(
        &mut self,
        machines: &Mutex<HashMap<Uuid, Arc<Machine>>>,
    ) -> Result<Option<Uuid>, VmmError> {
        let machines = machines.lock().map_err(lock_error)?;
        while let Some(id) = self.pool.pop() {
            if machines.get(&id).is_some_and(|vm| vm.evictable(id, true)) {
                self.last_launch_or_eviction = Some(Instant::now());
                return Ok(Some(id));
            }
        }
        Ok(None)
    }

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
    fn new(config: &MachineConfig) -> io::Result<Self> {
        fn stamp(path: &str, shared: bool) -> io::Result<(u64, u64, i64, i64)> {
            let file = fs::metadata(path)?;
            // Linking the immutable base into a jail updates ctime without changing its contents.
            let changed = if shared {
                (file.mtime(), file.mtime_nsec())
            } else {
                (file.ctime(), file.ctime_nsec())
            };
            Ok((file.dev(), file.ino(), changed.0, changed.1))
        }
        Ok(Self {
            config: serde_json::to_vec(config)?,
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
            worker: Mutex::new(None),
            stopping: AtomicBool::new(false),
        })
    }

    pub fn launch(
        &self,
        vmm: &Firecracker,
        id: Uuid,
        profile: &str,
        warmup: &[Vec<String>],
        config: &MachineConfig,
        check: CreateCheck<'_>,
    ) -> Result<(), VmmError> {
        let check = check.for_sandbox(id);
        let mut lookup = Some(CreatePhase::begin(id, "warm_lookup"));
        vmm.host_network
            .check_egress_capacity(&config.egress)
            .map_err(driver_error)?;
        vmm.check_warm_headroom(config)?;
        require_clone_support(config)?;
        let config = vmm.configure_warm_root(config.clone())?;
        let started = Instant::now();
        let slot = self.slot(profile)?;
        CreatePhase::record_debug(id, "warm_profile_lookup", started.elapsed());
        let abandon = |id, machine: &Arc<Machine>| {
            let _lifecycle = machine.lifecycle.lock().map_err(lock_error)?;
            vmm.remove_locked(id, machine, true)
        };
        let cold_start = || {
            #[cfg(test)]
            run_test_hook(&slot.before_cold_start);
            CloneLaunch {
                id,
                warmup,
                config: &config,
                check,
                // Generation 5 includes acknowledgement recovery. Generation 4
                // has builds with and without it, and no template to negotiate here.
                recoverable_init: config.image.agent_protocol
                    >= pp_guest::CONCURRENT_GUEST_PROTOCOL,
            }
            .cold(vmm, profile)
        };
        let preparing = slot.preparing.load(Ordering::Acquire);
        let recovered = slot.recovered.get();
        let mut cache = if !preparing || recovered.is_some() {
            Some(slot.lock_cache(id, check)?)
        } else {
            None
        };
        if preparing && cache.as_ref().is_none_or(|cache| cache.base.is_none()) {
            let adopted = if let (Some(recovered), Some(cache)) = (recovered, cache.as_mut())
                && recovered.signature == Signature::new(&config).map_err(driver_error)?
            {
                cache.last_launch_or_eviction = Some(Instant::now());
                cache
                    .claim(id, &vmm.machines, check, &abandon, |machines| {
                        vmm.check_create_slots(machines)?;
                        vmm.check_warm_admission()
                    })?
                    .map(|adoption| (adoption, recovered.recoverable_init))
            } else {
                None
            };
            drop(cache.take());
            drop(lookup.take());
            if let Some((adopted, recoverable_init)) = adopted {
                CreatePhase::record(id, "warm_pool_adopt", Duration::ZERO);
                let machine = adopted.persist(Machine::assign_sandbox)?;
                let launch = CloneLaunch {
                    id,
                    warmup,
                    config: &config,
                    check,
                    recoverable_init,
                };
                if launch.complete(vmm, &machine, true)?.is_none() {
                    return Ok(());
                }
            }
            cache = slot.prepared_after_cold_fallback(cold_start(), id, &config, check)?;
        }
        let Some(mut cache) = cache else {
            return Ok(());
        };
        check.check()?;
        cache.last_launch_or_eviction = Some(Instant::now());
        let started = Instant::now();
        let base = self.base(vmm, id, &config, &mut cache, prefetch_node(warmup), check)?;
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
            machine.persist(Machine::assign_sandbox)?
        } else {
            CreatePhase::record(id, "warm_pool_miss", Duration::ZERO);
            vmm.verify_snapshot(&base.directory, &base.snapshot, check)?;
            check.check()?;
            let files = SnapshotFiles::Template(&base.directory, profile);
            match vmm.restore_at(id, &config, files, false, check) {
                Err(VmmError::HostCapacity {
                    resource: WARM_PROFILE_SLOTS,
                    ..
                }) => {
                    // Refill may have reserved the final slot while this request
                    // was moving from the pool lookup to host admission.
                    match slot.claim_after_refill(vmm, id, &base, check, &abandon)? {
                        Some(adoption) => adoption.persist(Machine::assign_sandbox)?,
                        None => vmm.restore_at(id, &config, files, false, check)?,
                    }
                }
                result => result?,
            }
        };
        let launch = CloneLaunch {
            id,
            warmup,
            config: &config,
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

        launch.cold(vmm, profile)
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
                Instant::now(),
            ));
        }
        self.recover_pools(vmm, &pools)?;
        pools.sort_by_key(|(_, pool, _)| std::cmp::Reverse(pool.target));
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
                    let mut filled = false;
                    for (profile, pool, retry_at) in &mut pools {
                        if vmm.warm.stopping.load(Ordering::Acquire) {
                            return;
                        }
                        if !vmm.refill_allowed() {
                            break;
                        }
                        if pool.slot.preparing.load(Ordering::Acquire) {
                            if Instant::now() < *retry_at {
                                continue;
                            }
                            let prefetch = matches!(&profile.start, StartMode::Warm { warmup, .. } if prefetch_node(warmup));
                            match vmm.warm.prepare_profile(&vmm, profile, prefetch) {
                                Ok(_) => {
                                    vmm.warm.record_health(&pool.id, Ok(()));
                                    pool.slot.preparing.store(false, Ordering::Release);
                                    tracing::info!(profile = %pool.id, target = pool.target, "warm template prepared");
                                }
                                Err(error) => {
                                    vmm.warm.record_health(&pool.id, Err(RecoveryErrorClass::WarmTemplate));
                                    tracing::warn!(profile = %pool.id, %error, "could not prepare warm template");
                                    *retry_at = Instant::now() + PREPARE_RETRY;
                                    continue;
                                }
                            }
                        }
                        filled |= vmm.warm.record_refill(&pool.id, refill_one(&vmm, pool, true));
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
        profiles: &[(Profile, PoolProfile, Instant)],
    ) -> Result<(), VmmError> {
        let machines = vmm.machines()?.clone();
        let mut retained = HashSet::new();
        for (profile, pool, _) in profiles {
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
                Signature::new(&config).map_err(driver_error)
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
            .transpose()
            .map_err(driver_error)?;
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
            Ok(Refill::Deferred) => false,
            Err(error) => {
                self.record_health(profile, Err(RecoveryErrorClass::WarmRefill));
                tracing::warn!(%profile, %error, "warm pool refill failed");
                false
            }
        }
    }

    pub(super) fn stop_refill(&self) {
        self.stopping.store(true, Ordering::Release);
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

    fn prepare_profile(
        &self,
        vmm: &Firecracker,
        profile: &Profile,
        prefetch: bool,
    ) -> Result<Arc<ProfileSlot>, VmmError> {
        profile
            .validate()
            .map_err(|error| VmmError::Driver(error.to_string()))?;
        let config = vmm.configure_warm_root(profile_machine_config(
            profile,
            vmm.prepare_image(&profile.guest)?,
        ))?;
        let check = CreateCheck::cancellable(&self.stopping);
        let slot = self.slot(&profile.id)?;
        let id = Uuid::new_v4();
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
        {
            let mut cache = slot.cache.lock().map_err(lock_error)?;
            self.base(
                vmm,
                id,
                &config,
                &mut cache,
                prefetch,
                check.for_sandbox(id),
            )?;
        }
        Ok(slot)
    }

    pub(super) fn evict_idle(&self, vmm: &Firecracker) -> Result<bool, VmmError> {
        let _eviction = self.eviction.lock().map_err(lock_error)?;
        for (_, slot) in self.pool_slots()? {
            let Some(mut cache) = slot.available_cache() else {
                continue;
            };
            if let Some(id) = cache.take_evictable(&vmm.machines)? {
                drop(cache);
                vmm.delete(id)?;
                return Ok(true);
            }
        }
        let recovered = vmm
            .machines()?
            .iter()
            .find_map(|(&id, machine)| machine.recovered_evictable(id).then_some(id));
        if let Some(id) = recovered {
            vmm.delete(id)?;
            return Ok(true);
        }
        Ok(false)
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
        let signature = Signature::new(config).map_err(driver_error)?;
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
    fn cold(&self, vmm: &Firecracker, profile: &str) -> Result<(), VmmError> {
        let Self {
            id, config, check, ..
        } = *self;
        check.check()?;
        let _cold = CreatePhase::begin(id, "warm_cold_fallback");
        let machine = vmm.allocate(id, config, None, false, Some(profile), check)?;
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

fn require_clone_support(config: &MachineConfig) -> Result<(), VmmError> {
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
}

fn refill_one(vmm: &Firecracker, pool: &PoolProfile, background: bool) -> Result<Refill, VmmError> {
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
        if background
            && cache
                .last_launch_or_eviction
                .is_some_and(|start| start.elapsed() < REFILL_INTERVAL)
        {
            return Ok(Refill::Deferred);
        }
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
        if cache.refilling {
            return Ok(Refill::Deferred);
        }
        if !cache.can_refill(pool.target, active, max_per_node) {
            return Ok(Refill::Satisfied);
        }
        if !super::host::host_fd_headroom(base.config.resources.vcpu.get()).map_err(driver_error)? {
            return Ok(Refill::Deferred);
        }
        let base = Arc::clone(base);
        cache.refilling = true;
        base
    };

    let id = Uuid::new_v4();
    let check = if background {
        CreateCheck::cancellable(&vmm.warm.stopping)
    } else {
        CreateCheck::default()
    };
    let restored = vmm
        .restore_at(
            id,
            &base.config,
            SnapshotFiles::Template(&base.directory, &pool.id),
            true,
            check,
        )
        .and_then(|vm| {
            let idle = IdleClone::new(base.signature.clone(), base.recoverable_init);
            if let Err(error) = write_json(&vm.directory.join(IDLE_CLONE_RECORD), &idle) {
                vmm.delete(id)?;
                return Err(driver_error(error));
            }
            Ok(())
        });
    let mut cache = pool.slot.cache.lock().map_err(lock_error)?;
    cache.refilling = false;
    pool.slot.refill_done.notify_all();
    match restored {
        Ok(()) => {}
        Err(VmmError::HostCapacity { .. }) => return Ok(Refill::Deferred),
        Err(error) => return Err(error),
    }
    if !vmm.warm.stopping.load(Ordering::Acquire)
        && cache
            .base
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &base))
    {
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
    // Once an initialization write may have reached the guest, reconnect only
    // to retrieve the proof. The fresh listener must never learn the nonce
    // from the confirmation request.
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
            let request = if recoverable && request_started {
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
            idle_sleep_cancelled: Mutex::new(0),
            reserved_disk_mib: AtomicU64::new(0),
            sleep_image_mib: AtomicU64::new(0),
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
            recovered_internal: false,
            recovered_internal_paused: false,
            updated_disk_rate_limit: Mutex::new(None),
        })
    }

    fn ignore_abandon(_: Uuid, _: &Arc<Machine>) -> Result<(), VmmError> {
        panic!("unexpected adoption cleanup")
    }

    #[test]
    fn cold_capacity_during_unrecovered_preparation_returns_without_the_cache_lock() {
        let dir = tempfile::tempdir().unwrap();
        let config = pooled_machine(Uuid::new_v4(), dir.path())
            .record
            .config
            .clone();
        let slot = ProfileSlot::default();
        slot.preparing.store(true, Ordering::Release);
        // The preparation worker holds the cache lock while it builds the template.
        let _held = slot.cache.lock().unwrap();
        let capacity = VmmError::HostCapacity {
            resource: WARM_PROFILE_SLOTS,
            limit: 4,
            current: 4,
        };
        assert!(matches!(
            slot.prepared_after_cold_fallback(
                Err(capacity),
                Uuid::new_v4(),
                &config,
                CreateCheck::default()
            ),
            Err(VmmError::HostCapacity {
                resource: WARM_PROFILE_SLOTS,
                ..
            })
        ));
    }

    #[test]
    fn cold_capacity_race_can_claim_the_refilled_clone() {
        let dir = tempfile::tempdir().unwrap();
        let pooled = Uuid::new_v4();
        let sandbox = Uuid::new_v4();
        let machine = pooled_machine(pooled, dir.path());
        let mut config = machine.record.config.clone();
        let root = dir.path().join("rootfs");
        let kernel = dir.path().join("kernel");
        fs::write(&root, b"rootfs").unwrap();
        fs::write(&kernel, b"kernel").unwrap();
        config.image.image_ref = root.to_str().unwrap().into();
        config.image.kernel_ref = kernel.to_str().unwrap().into();
        let snapshot_dir = dir.path().join("snapshot");
        fs::create_dir(&snapshot_dir).unwrap();
        let slot = ProfileSlot::default();
        assert!(slot.cache.lock().unwrap().base.is_none());
        let capacity = || VmmError::HostCapacity {
            resource: WARM_PROFILE_SLOTS,
            limit: 4,
            current: 4,
        };
        let check = CreateCheck::default();
        assert!(matches!(
            slot.prepared_after_cold_fallback(Err(capacity()), sandbox, &config, check),
            Err(VmmError::HostCapacity {
                resource: WARM_PROFILE_SLOTS,
                ..
            })
        ));

        let machines = Mutex::new(HashMap::from([(pooled, Arc::clone(&machine))]));
        let cold_start = || {
            // Refill publishes a base and consumes the slot after the pool miss.
            let mut cache = slot.cache.lock().unwrap();
            cache.base = Some(Arc::new(Base {
                config: config.clone(),
                signature: Signature::new(&config).unwrap(),
                snapshot: Snapshot {
                    id: Uuid::new_v4(),
                    metadata: crate::SnapshotMetadata {
                        format_version: String::new(),
                        vmm: String::new(),
                        vmm_version: String::new(),
                        cpu_model: String::new(),
                    },
                },
                directory: snapshot_dir,
                recoverable_init: true,
            }));
            cache.pool.push(pooled);
            Err(capacity())
        };
        let mut cache = slot
            .prepared_after_cold_fallback(cold_start(), sandbox, &config, check)
            .unwrap()
            .unwrap();
        let claimed = cache
            .claim(sandbox, &machines, check, &ignore_abandon, |_| Ok(()))
            .unwrap()
            .unwrap()
            .persist(|_, _| Ok(()))
            .unwrap();
        assert!(Arc::ptr_eq(&claimed, &machine));
        assert!(cache.pool.is_empty());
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
        let plan = warm_capacity(&snapshot, 8192, Some("agent"), true, &idle).unwrap();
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
            let warm_profile = if reusable { "agent" } else { "other-profile" };
            let plan = warm_capacity(
                &snapshot,
                retained,
                Some(warm_profile),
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
                let evicted = pool.take_evictable(&machines).unwrap().unwrap();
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
