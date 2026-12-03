use super::{
    Firecracker, GuestTiming, MAX_SLOTS, MEMORY, Machine, SnapshotFiles, VM_STATE, driver_error,
    lock_error, retry, unix_time_ns,
};
use crate::{CreateCheck, CreatePhase, MachineConfig, Snapshot, Vmm, VmmError};
use pp_guest::{Reply, Request};
use pp_profile::{Profile, StartMode};
use serde_json::json;
use std::{
    collections::HashMap,
    fs::{self, File},
    io::{self, Read},
    os::unix::fs::{MetadataExt, PermissionsExt, chown},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, atomic::Ordering},
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;

type ProfileSlot = Arc<Mutex<ProfileCache>>;
const REFILL_INTERVAL: Duration = Duration::from_millis(250);

struct PoolProfile {
    id: String,
    slot: ProfileSlot,
    target: usize,
}

pub struct WarmStarts {
    directory: PathBuf,
    profiles: Mutex<HashMap<String, ProfileSlot>>,
    eviction: Mutex<()>,
}

#[derive(Default)]
struct ProfileCache {
    base: Option<Arc<Base>>,
    pool: Vec<Uuid>,
    last_launch_or_eviction: Option<Instant>,
}

impl ProfileCache {
    fn adopt(
        &mut self,
        id: Uuid,
        machines: &Mutex<HashMap<Uuid, Arc<Machine>>>,
        check: CreateCheck<'_>,
    ) -> Result<bool, VmmError> {
        while let Some(pooled) = self.pool.last().copied() {
            let mut machines = machines.lock().map_err(lock_error)?;
            check.check()?;
            if machines.contains_key(&id) {
                return Err(VmmError::AlreadyExists(id));
            }
            self.pool.pop();
            if let Some(machine) = machines.get(&pooled)
                && machine.internal.load(Ordering::Acquire)
            {
                let machine = machines.remove(&pooled).expect("pool entry is present");
                machine.internal.store(false, Ordering::Release);
                machines.insert(id, machine);
                return Ok(true);
            }
        }
        Ok(false)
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
}

#[derive(PartialEq)]
struct Signature {
    config: Vec<u8>,
    assets: [(u64, u64, i64, i64); 2],
}

impl Signature {
    fn new(config: &MachineConfig, warmup: &[Vec<String>]) -> io::Result<Self> {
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
            config: serde_json::to_vec(&(config, warmup))?,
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
            eviction: Mutex::new(()),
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
        let lookup = CreatePhase::begin(id, "warm_lookup");
        let config = vmm.configure_warm_root(config.clone())?;
        let slot = self.slot(profile)?;
        let mut cache = slot.lock().map_err(lock_error)?;
        check.check()?;
        cache.last_launch_or_eviction = Some(Instant::now());
        let base = self.base(vmm, id, &config, warmup, &mut cache, check)?;
        check.check()?;
        let adopted = cache.adopt(id, &vmm.machines, check)?;
        drop(cache);
        drop(lookup);

        if adopted {
            CreatePhase::record(id, "warm_pool_adopt", Duration::ZERO);
        } else {
            CreatePhase::record(id, "warm_pool_miss", Duration::ZERO);
            vmm.verify_snapshot(&base.directory, &base.snapshot)?;
            check.check()?;
            vmm.restore_at(
                id,
                &config,
                SnapshotFiles::Template(&base.directory, profile),
                false,
                check,
            )?;
        }
        let _guest_ready = CreatePhase::begin(id, "guest_ready");
        if let Err(error) = initialize(vmm, id, check) {
            return Err(vmm.failed_create(id, error));
        }
        Ok(())
    }

    pub fn prepare_profiles(
        &self,
        vmm: &Arc<Firecracker>,
        profiles: &[Profile],
    ) -> Result<(), VmmError> {
        let mut pools = Vec::new();
        // Capture the bases first so a large pool cannot prevent another
        // profile's template from being built during startup.
        for profile in profiles {
            let StartMode::Warm { pool_size, warmup } = &profile.start else {
                continue;
            };
            let target = pool_size
                .map_or(profile.admission.max_per_node.get(), u32::from)
                .min(u32::from(MAX_SLOTS)) as usize;
            match self.prepare_profile(vmm, profile, warmup) {
                Ok(slot) if target > 0 => pools.push(PoolProfile {
                    id: profile.id.clone(),
                    slot,
                    target,
                }),
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(profile = %profile.id, %error, "could not prepare warm template")
                }
            }
        }
        pools.sort_by_key(|pool| std::cmp::Reverse(pool.target));
        for pool in &pools {
            loop {
                match refill_one(vmm, pool, false) {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(error) => {
                        tracing::warn!(profile = %pool.id, %error, "warm pool preparation stopped");
                        break;
                    }
                }
            }
            let ready = pool.slot.lock().map_err(lock_error)?.pool.len();
            tracing::info!(profile = %pool.id, target = pool.target, ready, "warm pool prepared");
        }
        if !pools.is_empty() {
            let vmm = Arc::downgrade(vmm);
            thread::Builder::new()
                .name("paperplanes-warm-pool".into())
                .spawn(move || loop {
                    let Some(vmm) = vmm.upgrade() else { break };
                    let mut filled = false;
                    for pool in &pools {
                        match refill_one(&vmm, pool, true) {
                            Ok(result) => filled |= result,
                            Err(error) => tracing::warn!(profile = %pool.id, %error, "warm pool refill failed"),
                        }
                    }
                    drop(vmm);
                    if !filled {
                        thread::sleep(REFILL_INTERVAL);
                    }
                })
                .map_err(driver_error)?;
        }
        Ok(())
    }

    fn prepare_profile(
        &self,
        vmm: &Firecracker,
        profile: &Profile,
        warmup: &[Vec<String>],
    ) -> Result<ProfileSlot, VmmError> {
        profile
            .validate()
            .map_err(|error| VmmError::Driver(error.to_string()))?;
        let config = vmm.configure_warm_root(MachineConfig {
            image: vmm.prepare_image(&profile.guest)?,
            resources: profile.resources.clone(),
            max_per_node: Some(profile.admission.max_per_node),
            egress: profile.egress.clone(),
            readiness: profile.readiness.clone(),
        })?;
        let slot = self.slot(&profile.id)?;
        {
            let mut cache = slot.lock().map_err(lock_error)?;
            self.base(
                vmm,
                Uuid::new_v4(),
                &config,
                warmup,
                &mut cache,
                CreateCheck::default(),
            )?;
        }
        Ok(slot)
    }

    pub(super) fn evict_idle(&self, vmm: &Firecracker) -> Result<bool, VmmError> {
        let _eviction = self.eviction.lock().map_err(lock_error)?;
        let slots: Vec<_> = self
            .profiles
            .lock()
            .map_err(lock_error)?
            .values()
            .cloned()
            .collect();
        for slot in slots {
            // A request can be rebuilding its own template while reserving
            // space. Eviction only considers available clones.
            let Ok(mut cache) = slot.try_lock() else {
                continue;
            };
            if let Some(id) = cache.pool.pop() {
                cache.last_launch_or_eviction = Some(Instant::now());
                drop(cache);
                vmm.delete(id)?;
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn slot(&self, profile: &str) -> Result<ProfileSlot, VmmError> {
        let mut profiles = self.profiles.lock().map_err(lock_error)?;
        Ok(Arc::clone(profiles.entry(profile.into()).or_default()))
    }

    fn base(
        &self,
        vmm: &Firecracker,
        id: Uuid,
        config: &MachineConfig,
        warmup: &[Vec<String>],
        cache: &mut ProfileCache,
        check: CreateCheck<'_>,
    ) -> Result<Arc<Base>, VmmError> {
        if config.image.agent_protocol < 2 {
            return Err(VmmError::Driver(
                "warm starts require a guest image with clone initialization support".into(),
            ));
        }
        let signature = Signature::new(config, warmup).map_err(driver_error)?;
        if let Some(base) = &cache.base
            && base.signature == signature
        {
            return Ok(Arc::clone(base));
        }
        while let Some(&id) = cache.pool.last() {
            vmm.delete(id)?;
            cache.pool.pop();
        }
        cache.base = None;
        let mut template = config.clone();
        template.egress.allowlist.clear();
        // A request builds its temporary VM under the same ID as its reservation.
        // The clone can use that ID only after the template jail has been removed.
        vmm.allocate(id, &template, None, true)?;
        let result = capture(vmm, id, &self.directory, warmup, check).and_then(|snapshot| {
            let base = Arc::new(Base {
                config: config.clone(),
                directory: self.directory.join(snapshot.id.to_string()),
                snapshot,
                signature,
            });
            for name in [MEMORY, VM_STATE] {
                let path = base.directory.join(name);
                chown(&path, Some(0), Some(0)).map_err(driver_error)?;
                fs::set_permissions(path, fs::Permissions::from_mode(0o444))
                    .map_err(driver_error)?;
            }
            vmm.verify_snapshot(&base.directory, &base.snapshot)?;
            Ok(base)
        });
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

fn refill_one(vmm: &Firecracker, pool: &PoolProfile, background: bool) -> Result<bool, VmmError> {
    let base = {
        let cache = pool.slot.lock().map_err(lock_error)?;
        let Some(base) = &cache.base else {
            return Ok(false);
        };
        if background
            && cache
                .last_launch_or_eviction
                .is_some_and(|start| start.elapsed() < REFILL_INTERVAL)
        {
            return Ok(false);
        }
        let active = vmm
            .machines()?
            .values()
            .filter(|machine| {
                machine.warm_profile.as_deref() == Some(pool.id.as_str())
                    && !machine.internal.load(Ordering::Acquire)
            })
            .count();
        let max_per_node = base
            .config
            .max_per_node
            .map_or(usize::from(MAX_SLOTS), |max| max.get() as usize);
        if !cache.can_refill(pool.target, active, max_per_node) {
            return Ok(false);
        }
        Arc::clone(base)
    };

    let id = Uuid::new_v4();
    match vmm.restore_at(
        id,
        &base.config,
        SnapshotFiles::Template(&base.directory, &pool.id),
        true,
        CreateCheck::default(),
    ) {
        Ok(()) => {}
        Err(VmmError::HostCapacity { .. }) => return Ok(false),
        Err(error) => return Err(error),
    }
    let mut cache = pool.slot.lock().map_err(lock_error)?;
    if cache
        .base
        .as_ref()
        .is_some_and(|current| Arc::ptr_eq(current, &base))
    {
        cache.pool.push(id);
        return Ok(true);
    }
    // The profile changed during restore. The old VM must never be adopted.
    drop(cache);
    vmm.delete(id)?;
    Ok(false)
}

fn capture(
    vmm: &Firecracker,
    id: Uuid,
    directory: &Path,
    warmup: &[Vec<String>],
    check: CreateCheck<'_>,
) -> Result<Snapshot, VmmError> {
    vmm.start_checked(id, check)?;
    let machine = vmm.machine(id)?;
    for (index, argv) in warmup.iter().enumerate() {
        let timeout_ms = pp_guest::DEFAULT_EXEC_TIMEOUT_MS;
        let timeout = check
            .io_timeout(Duration::from_millis(u64::from(timeout_ms) + 1_000))
            .map_err(driver_error)?;
        let request = Request::Exec(pp_api::ExecRequest {
            argv: argv.clone(),
            timeout_ms: Some(timeout_ms),
        });
        match machine
            .guest(request, timeout, None)
            .map_err(driver_error)?
        {
            Reply::Exec(reply) if reply.result.exit_code == 0 => {}
            _ => {
                return Err(VmmError::Driver(format!(
                    "warmup command {} failed",
                    index + 1
                )));
            }
        }
    }
    let timeout = check
        .io_timeout(Duration::from_secs(5))
        .map_err(driver_error)?;
    match machine
        .guest(Request::SyncForSnapshot, timeout, None)
        .map_err(driver_error)?
    {
        Reply::Ok => {}
        _ => return Err(VmmError::Driver("guest filesystem sync failed".into())),
    }
    vmm.pause_checked(id, check)?;
    vmm.capture_snapshot(id, directory, check)
}

fn clone_identity(id: Uuid) -> io::Result<(String, [u8; 32])> {
    let mut seed = [0; 32];
    File::open("/dev/urandom")?.read_exact(&mut seed)?;
    Ok((id.simple().to_string(), seed))
}

fn initialize(vmm: &Firecracker, id: Uuid, check: CreateCheck<'_>) -> io::Result<()> {
    let machine = vmm.machine(id).map_err(io::Error::other)?;
    let (machine_id, seed) = clone_identity(id)?;
    {
        let _resume = CreatePhase::begin(id, "warm_resume");
        machine.api_checked("PATCH", "/vm", json!({"state": "Resumed"}), check)?;
    }
    let _initialize = CreatePhase::begin(id, "clone_initialize");
    // The guest listener survives but the snapshot resets the transport.
    // Leave room for another handshake if the first connection stalls.
    let mut attempts = 0_u64;
    let reply = retry(
        check.io_timeout(machine.readiness_timeout())?,
        Duration::from_millis(5),
        |remaining| {
            attempts += 1;
            let _rpc = CreatePhase::begin(id, "clone_initialize_rpc");
            let request = Request::InitializeClone {
                machine_id: machine_id.clone(),
                seed,
                unix_ns: Some(unix_time_ns()?),
            };
            machine.guest(
                request,
                check.io_timeout(remaining.min(Duration::from_millis(250)))?,
                Some(GuestTiming::CloneInit(id)),
            )
        },
    );
    tracing::debug!(target: "pp_create", sandbox = %id, attempts, "clone initialization attempts");
    match reply? {
        Reply::CloneInitialized => Ok(()),
        Reply::Ok => {
            let _legacy_clock = CreatePhase::begin(id, "clone_legacy_clock");
            machine.sync_clock(check)
        }
        _ => Err(io::Error::other("guest clone initialization failed")),
    }
}

#[cfg(test)]
mod metal_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::firecracker::{MachineRecord, Network};
    use crate::{FakeVmm, create_clock_us};
    use std::{
        sync::atomic::{AtomicBool, AtomicU64},
        thread,
        time::Duration,
    };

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
    fn expiry_while_waiting_to_adopt_keeps_the_pool_machine_available() {
        let mut profile = pp_profile::built_in_profiles().unwrap().remove(0);
        profile.egress.allowlist.clear();
        let config = MachineConfig {
            image: FakeVmm::default().prepare_image(&profile.guest).unwrap(),
            resources: profile.resources,
            max_per_node: None,
            egress: profile.egress,
            readiness: profile.readiness,
        };
        let pooled = Uuid::new_v4();
        let requested = Uuid::new_v4();
        let directory = tempfile::tempdir().unwrap();
        let machine = Arc::new(Machine {
            directory: directory.path().to_owned(),
            record: MachineRecord {
                id: pooled,
                slot: 0,
                uid: 1,
                root: directory.path().join("root"),
                network: Network::new(pooled, 0),
                config,
                disk_rate_limit: None,
            },
            process: Mutex::new(None),
            lifecycle: Mutex::new(()),
            guest_operation: Mutex::new(()),
            reserved_disk_mib: AtomicU64::new(0),
            network_started: AtomicBool::new(false),
            network_prepared: AtomicBool::new(false),
            internal: AtomicBool::new(true),
            spawned: AtomicBool::new(true),
            warm_profile: Some("agent".into()),
        });
        let machines = Mutex::new(HashMap::from([(pooled, Arc::clone(&machine))]));
        let mut cache = ProfileCache {
            pool: vec![pooled],
            ..ProfileCache::default()
        };
        let cancelled = AtomicBool::new(false);
        let expiry = create_clock_us() + 100_000;
        let guard = machines.lock().unwrap();
        thread::scope(|scope| {
            let adoption = scope
                .spawn(|| cache.adopt(requested, &machines, CreateCheck::new(&cancelled, expiry)));
            while create_clock_us() < expiry {
                thread::sleep(Duration::from_millis(1));
            }
            drop(guard);
            assert!(adoption.join().unwrap().is_err());
        });
        assert_eq!(cache.pool, [pooled]);
        assert!(machine.internal.load(Ordering::Acquire));
        assert!(!machines.lock().unwrap().contains_key(&requested));

        assert!(
            cache
                .adopt(requested, &machines, CreateCheck::default())
                .unwrap()
        );
        assert!(cache.pool.is_empty());
        assert!(!machine.internal.load(Ordering::Acquire));
        let machines = machines.lock().unwrap();
        assert!(!machines.contains_key(&pooled));
        assert!(Arc::ptr_eq(&machines[&requested], &machine));
    }
}
