use super::{Firecracker, MEMORY, SnapshotFiles, VM_STATE, driver_error, lock_error, retry};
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
};
use uuid::Uuid;

type ProfileSlot = Arc<Mutex<ProfileCache>>;

pub struct WarmStarts {
    directory: PathBuf,
    profiles: Mutex<HashMap<String, ProfileSlot>>,
}

#[derive(Default)]
struct ProfileCache {
    base: Option<Arc<Base>>,
    pool: Vec<Uuid>,
}

struct Base {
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
        })
    }

    pub fn launch(
        &self,
        vmm: &Firecracker,
        id: Uuid,
        profile: &str,
        config: &MachineConfig,
        check: CreateCheck<'_>,
    ) -> Result<(), VmmError> {
        let lookup = CreatePhase::begin(id, "warm_lookup");
        let config = vmm.configure_warm_root(config.clone())?;
        let slot = self.slot(profile)?;
        let mut cache = slot.lock().map_err(lock_error)?;
        check.check()?;
        let base = self.base(vmm, &config, &mut cache, check)?;
        check.check()?;
        let mut adopted = false;
        while let Some(pooled) = cache.pool.last().copied() {
            let mut machines = vmm.machines()?;
            check.check()?;
            if machines.contains_key(&id) {
                return Err(VmmError::AlreadyExists(id));
            }
            cache.pool.pop();
            if let Some(machine) = machines.get(&pooled)
                && machine.internal.load(Ordering::Acquire)
            {
                let machine = machines.remove(&pooled).expect("pool entry is present");
                machine.internal.store(false, Ordering::Release);
                machines.insert(id, machine);
                adopted = true;
                break;
            }
        }
        drop(cache);
        drop(lookup);

        if !adopted {
            vmm.verify_snapshot(&base.directory, &base.snapshot)?;
            check.check()?;
            vmm.restore_at(
                id,
                &config,
                SnapshotFiles::Template(&base.directory),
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

    pub fn prepare_pools(&self, vmm: &Firecracker, profiles: &[Profile]) {
        for profile in profiles {
            if let StartMode::Warm {
                pool_size: Some(size),
            } = profile.start
                && let Err(error) = self.prepare_pool(vmm, profile, size.get())
            {
                tracing::warn!(profile = %profile.id, %error, "warm pool preparation stopped");
            }
        }
    }

    fn prepare_pool(
        &self,
        vmm: &Firecracker,
        profile: &Profile,
        size: u16,
    ) -> Result<(), VmmError> {
        profile
            .validate()
            .map_err(|error| VmmError::Driver(error.to_string()))?;
        let config = vmm.configure_warm_root(MachineConfig {
            image: vmm.prepare_image(&profile.guest)?,
            resources: profile.resources.clone(),
            egress: profile.egress.clone(),
            readiness: profile.readiness.clone(),
        })?;
        let slot = self.slot(&profile.id)?;
        let mut cache = slot.lock().map_err(lock_error)?;
        let check = CreateCheck::default();
        let base = self.base(vmm, &config, &mut cache, check)?;
        vmm.verify_snapshot(&base.directory, &base.snapshot)?;
        while cache.pool.len() < usize::from(size) {
            let id = Uuid::new_v4();
            vmm.restore_at(
                id,
                &config,
                SnapshotFiles::Template(&base.directory),
                true,
                check,
            )?;
            cache.pool.push(id);
        }
        Ok(())
    }

    fn slot(&self, profile: &str) -> Result<ProfileSlot, VmmError> {
        let mut profiles = self.profiles.lock().map_err(lock_error)?;
        Ok(Arc::clone(profiles.entry(profile.into()).or_default()))
    }

    fn base(
        &self,
        vmm: &Firecracker,
        config: &MachineConfig,
        cache: &mut ProfileCache,
        check: CreateCheck<'_>,
    ) -> Result<Arc<Base>, VmmError> {
        if config.image.agent_protocol < 2 {
            return Err(VmmError::Driver(
                "warm starts require a guest image with clone initialization support".into(),
            ));
        }
        let signature = Signature::new(config).map_err(driver_error)?;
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
        let id = Uuid::new_v4();
        let mut template = config.clone();
        template.egress.allowlist.clear();
        vmm.allocate(id, &template, None, true)?;
        let result = capture(vmm, id, &self.directory, check).and_then(|snapshot| {
            let base = Arc::new(Base {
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

fn capture(
    vmm: &Firecracker,
    id: Uuid,
    directory: &Path,
    check: CreateCheck<'_>,
) -> Result<Snapshot, VmmError> {
    vmm.start_checked(id, check)?;
    match vmm.guest(id, Request::SyncForSnapshot)? {
        Reply::Ok => {}
        _ => return Err(VmmError::Driver("guest filesystem sync failed".into())),
    }
    vmm.pause(id)?;
    vmm.capture_snapshot(id, directory)
}

fn initialize(vmm: &Firecracker, id: Uuid, check: CreateCheck<'_>) -> io::Result<()> {
    let machine = vmm.machine(id).map_err(io::Error::other)?;
    machine.api_checked("PATCH", "/vm", json!({"state": "Resumed"}), check)?;
    let mut seed = [0; 32];
    File::open("/dev/urandom")?.read_exact(&mut seed)?;
    let machine_id = id.simple().to_string();
    // The guest's listening socket survives, but Firecracker resets transport.
    let reply = retry(machine.readiness_timeout(), |remaining| {
        let request = Request::InitializeClone {
            machine_id: machine_id.clone(),
            seed,
        };
        machine.guest(request, remaining, None)
    })?;
    match reply {
        Reply::Ok => machine.sync_clock(),
        _ => Err(io::Error::other("guest clone initialization failed")),
    }
}
