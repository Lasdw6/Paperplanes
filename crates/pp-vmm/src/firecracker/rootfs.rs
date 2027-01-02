use super::{copy_file, host, launch_assets, lock_for_create, lock_io_error, run_storage_command};
use crate::{CreateCheck, MachineConfig};
use pp_api::hosted::ImageCheck;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    ffi::CString,
    fs::{self, File, OpenOptions},
    io::{self, Read},
    os::{
        fd::AsRawFd,
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt, fchown},
        },
    },
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

pub(super) const LEGACY_ROOT: &str = "rootfs.ext4";
pub(super) const UPPER: &str = "rootfs-upper.ext4";

pub(super) fn writable_drive(shared: bool) -> &'static str {
    if shared { UPPER } else { LEGACY_ROOT }
}

/// Guest-visible writable capacity. The host reservation also charges for jail overhead.
pub(super) fn writable_bytes(config: &MachineConfig) -> u64 {
    u64::from(config.resources.disk_mb.get()) * host::MIB
}

pub(super) fn verify_writable_disk(
    root: &Path,
    config: &MachineConfig,
    uid: u32,
) -> io::Result<PathBuf> {
    let disk = root.join(writable_drive(config.image.rootfs_sha256.is_some()));
    let stat = fs::symlink_metadata(&disk)?;
    if !stat.is_file() {
        return Err(io::Error::other(format!(
            "checkpoint writable disk {}: expected a regular file, found {:?}",
            disk.display(),
            stat.file_type(),
        )));
    }
    if stat.uid() != uid {
        return Err(io::Error::other(format!(
            "checkpoint writable disk {}: expected UID {uid}, found {}",
            disk.display(),
            stat.uid(),
        )));
    }
    let expected = writable_bytes(config);
    if stat.len() != expected {
        return Err(io::Error::other(format!(
            "checkpoint writable disk {}: expected {expected} bytes, found {}",
            disk.display(),
            stat.len(),
        )));
    }
    Ok(disk)
}

pub(super) fn base_name(digest: &str) -> io::Result<String> {
    if digest.len() != 64
        || !digest
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(io::Error::other("invalid base image SHA-256"));
    }
    Ok(format!("agent-rootfs-{digest}.ext4"))
}

fn open_base(path: &Path, digest: &str) -> io::Result<File> {
    let expected = base_name(digest)?;
    if path.file_name().and_then(|name| name.to_str()) != Some(expected.as_str()) {
        return Err(io::Error::other(
            "base image path does not match its SHA-256",
        ));
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.uid() != 0 || metadata.mode() & 0o7777 != 0o444 {
        return Err(io::Error::other(
            "shared base image must be a root-owned 0444 file",
        ));
    }
    Ok(file)
}

pub(super) fn managed_base(path: &Path, base_directory: &Path) -> io::Result<(PathBuf, String)> {
    let directory = fs::symlink_metadata(base_directory)?;
    if !directory.is_dir() || directory.uid() != 0 || directory.mode() & 0o022 != 0 {
        return Err(io::Error::other(
            "shared base directory must be writable only by root",
        ));
    }
    // The installer alias may be a symlink. Do not resolve the digest-named entry itself.
    let target = match fs::read_link(path) {
        Ok(target) => path.parent().expect("asset path has a parent").join(target),
        Err(error) if error.kind() == io::ErrorKind::InvalidInput => path.to_owned(),
        Err(error) => return Err(error),
    };
    let parent = target
        .parent()
        .ok_or_else(|| io::Error::other("missing base image directory"))?;
    if parent.canonicalize()? != base_directory {
        return Err(io::Error::other(
            "shared base image must reside on the sandbox volume",
        ));
    }
    let digest = target
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix("agent-rootfs-"))
        .and_then(|name| name.strip_suffix(".ext4"))
        .ok_or_else(|| io::Error::other("shared base image must have a content-addressed path"))?
        .to_owned();
    let path = base_directory.join(base_name(&digest)?);
    Ok((path, digest))
}

#[derive(Clone, Default)]
pub(super) struct VerifiedBases(Arc<Bases>);

#[derive(Default)]
struct Bases {
    // Held while an image is read, which takes long after a start of the node.
    pinned: Mutex<HashMap<String, PinnedBase>>,
    checks: Mutex<HashMap<String, BaseCheck>>,
    reported_slow: AtomicBool,
}

/// A failed check is repeated after this time, because somebody can repair the image.
const CHECK_AGAIN: Duration = Duration::from_secs(300);
/// Bytes per second. Sandboxes may use the disk while a check is repeated.
const REPEAT_RATE: u64 = 64 * host::MIB;

/// The newest check of an image. It stays failed while it is repeated.
struct BaseCheck {
    stamp: BaseStamp,
    started: Instant,
    running: bool,
    failed: bool,
}

struct PinnedBase {
    file: File,
    stamp: BaseStamp,
}

#[derive(Clone, Copy, PartialEq)]
struct BaseStamp {
    device: u64,
    inode: u64,
    size: u64,
    modified: (i64, i64),
}

impl From<fs::Metadata> for BaseStamp {
    fn from(metadata: fs::Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            size: metadata.len(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
        }
    }
}

impl PinnedBase {
    fn verify(
        file: File,
        stamp: BaseStamp,
        digest: &str,
        check: CreateCheck<'_>,
        rate: Option<u64>,
    ) -> io::Result<Self> {
        let started = Instant::now();
        let mut total = 0;
        let mut stream = &file;
        let mut hash = Sha256::new();
        let mut buffer = [0; 128 * 1024];
        loop {
            check.check().map_err(io::Error::other)?;
            let read = stream.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            hash.update(&buffer[..read]);
            total += read as u64;
            if let Some(rate) = rate {
                let due = Duration::from_millis(total * 1000 / rate);
                thread::sleep(due.saturating_sub(started.elapsed()));
            }
        }
        if format!("{:x}", hash.finalize()) != digest || BaseStamp::from(file.metadata()?) != stamp
        {
            return Err(io::Error::other(
                "shared base image failed its SHA-256 verification",
            ));
        }
        Ok(Self { file, stamp })
    }
}

impl VerifiedBases {
    /// Starts the first check of this image if it has not run, and no deadline of a
    /// create ends it. Only one check of an image runs at a time, also a hanging one.
    pub(super) fn state(
        &self,
        path: &Path,
        digest: &str,
        limit: Duration,
    ) -> io::Result<ImageCheck> {
        self.state_after(path, digest, limit, CHECK_AGAIN, open_base)
    }

    fn state_after(
        &self,
        path: &Path,
        digest: &str,
        limit: Duration,
        again: Duration,
        open: fn(&Path, &str) -> io::Result<File>,
    ) -> io::Result<ImageCheck> {
        let file = open(path, digest)?;
        let stamp = BaseStamp::from(file.metadata()?);
        let mut checks = self.0.checks.lock().map_err(lock_io_error)?;
        let previous = checks.get(digest);
        let failed = match previous {
            Some(check) if check.running => {
                return Ok(if check.failed {
                    ImageCheck::Failed
                } else if check.started.elapsed() < limit {
                    ImageCheck::Checking
                } else {
                    ImageCheck::TimedOut
                });
            }
            Some(check) if check.stamp == stamp => {
                if !check.failed {
                    return Ok(ImageCheck::Ready);
                }
                if check.started.elapsed() < again {
                    return Ok(ImageCheck::Failed);
                }
                true
            }
            _ => false,
        };
        let rate = previous.is_some().then_some(REPEAT_RATE);
        let (bases, path, name) = (self.clone(), path.to_owned(), digest.to_owned());
        thread::Builder::new()
            .name("base-image-check".into())
            .spawn(move || {
                let result = bases.verify_open(file, &name, CreateCheck::default(), rate);
                let matches_stamp = |file: &File| {
                    file.metadata()
                        .is_ok_and(|metadata| BaseStamp::from(metadata) == stamp)
                };
                let stale = result.as_ref().is_ok_and(|verified| {
                    !matches_stamp(verified)
                        || !open(&path, &name).is_ok_and(|current| matches_stamp(&current))
                });
                if let Err(error) = &result {
                    tracing::error!(digest = %name, %error, "could not verify the base image");
                }
                if let Ok(mut checks) = bases.0.checks.lock() {
                    if stale {
                        // The verified bytes no longer describe the path. Retry on the next poll.
                        checks.remove(&name);
                    } else if let Some(check) = checks.get_mut(&name) {
                        (check.running, check.failed) = (false, result.is_err());
                    }
                }
            })?;
        let started = Instant::now();
        checks.insert(
            digest.to_owned(),
            BaseCheck {
                stamp,
                started,
                running: true,
                failed,
            },
        );
        Ok(if failed {
            ImageCheck::Failed
        } else {
            ImageCheck::Checking
        })
    }

    /// Whether the first check of an image takes so long that someone should look.
    /// The server takes no new sandboxes until it ends.
    pub(super) fn check_is_slow(&self, limit: Duration) -> bool {
        let slow = self.0.checks.lock().is_ok_and(|checks| {
            checks
                .values()
                .any(|check| check.running && !check.failed && check.started.elapsed() >= limit)
        });
        if slow && !self.0.reported_slow.swap(true, Ordering::Relaxed) {
            tracing::error!(
                minutes = limit.as_secs() / 60,
                "the base image is still being checked, so no new sandbox can start; the disk may be failing"
            );
        }
        slow
    }

    pub(super) fn open(
        &self,
        path: &Path,
        digest: &str,
        check: CreateCheck<'_>,
    ) -> io::Result<File> {
        check.check().map_err(io::Error::other)?;
        let file = open_base(path, digest)?;
        self.verify_open(file, digest, check, None)
    }

    fn verify_open(
        &self,
        file: File,
        digest: &str,
        check: CreateCheck<'_>,
        rate: Option<u64>,
    ) -> io::Result<File> {
        let stamp = BaseStamp::from(file.metadata()?);
        let started = Instant::now();
        let mut bases = lock_for_create(&self.0.pinned, check)?;
        crate::CreatePhase::record_debug(
            check.sandbox,
            "verified_rootfs_lock_wait",
            started.elapsed(),
        );
        if let Some(base) = bases.get(digest)
            && base.stamp == stamp
        {
            return base.file.try_clone();
        }
        let started = Instant::now();
        let bytes = stamp.size;
        let base = PinnedBase::verify(file, stamp, digest, check, rate)?;
        tracing::info!(target: "pp_startup", %digest, bytes, elapsed_ms = started.elapsed().as_millis() as u64, "base image verified");
        let file = base.file.try_clone()?;
        bases.insert(digest.to_owned(), base);
        Ok(file)
    }
}

pub(super) fn link_base(file: &File, destination: &Path) -> io::Result<()> {
    let source = CString::new(format!("/proc/self/fd/{}", file.as_raw_fd()))?;
    let destination = CString::new(destination.as_os_str().as_bytes())?;
    if unsafe {
        libc::linkat(
            libc::AT_FDCWD,
            source.as_ptr(),
            libc::AT_FDCWD,
            destination.as_ptr(),
            libc::AT_SYMLINK_FOLLOW,
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(super) fn stage(
    root: &Path,
    config: &MachineConfig,
    snapshot: Option<&Path>,
    uid: u32,
    bases: &VerifiedBases,
    assets: &launch_assets::LaunchAssets,
    check: CreateCheck<'_>,
) -> io::Result<bool> {
    check.check().map_err(io::Error::other)?;
    let disk_bytes = writable_bytes(config);
    let image = Path::new(&config.image.image_ref);
    let Some(digest) = config.image.rootfs_sha256.as_deref() else {
        let saved = snapshot.map(|directory| directory.join(LEGACY_ROOT));
        let source = saved.as_deref().unwrap_or(image);
        let target = root.join(LEGACY_ROOT);
        let stage = |source: &Path| {
            stage_writable(source, &target, disk_bytes, uid, snapshot.is_some(), check)
        };
        return if snapshot.is_none() && fs::metadata(source)?.dev() != root.metadata()?.dev() {
            let cached = assets.asset(source, check)?;
            let cloned = stage(&launch_assets::file_path(&cached))?;
            let staging = if cloned { "reflink" } else { "copy" };
            tracing::debug!(target: "pp_create", asset = "legacy rootfs", staging);
            Ok(cloned)
        } else {
            stage(source)
        };
    };

    let base_name = base_name(digest)?;
    let saved = snapshot.map(|directory| directory.join(&base_name));
    let source = saved.as_deref().unwrap_or(image);
    let base = bases.open(source, digest, check)?;
    if base.metadata()?.len() > disk_bytes {
        return Err(io::Error::other(
            "profile disk is smaller than the base image",
        ));
    }
    link_base(&base, &root.join(&base_name))?;
    let upper = root.join(UPPER);
    if let Some(directory) = snapshot {
        return stage_writable(&directory.join(UPPER), &upper, disk_bytes, uid, true, check);
    }

    let file = private_disk(&upper)?;
    file.set_len(disk_bytes)?;
    run_storage_command(
        Command::new("mkfs.ext4")
            .args([
                "-q",
                "-F",
                "-m",
                "0",
                "-E",
                "lazy_itable_init=0,lazy_journal_init=0",
            ])
            .arg(&upper),
        check,
    )?;
    fchown(&file, Some(uid), Some(uid))?;
    // The sparse writable layer retains its full promised capacity.
    Ok(true)
}

pub(super) fn stage_portable(
    root: &Path,
    config: &MachineConfig,
    source: &Path,
    uid: u32,
    bases: &VerifiedBases,
    check: CreateCheck<'_>,
) -> io::Result<()> {
    let digest = config.image.rootfs_sha256.as_deref();
    if let Some(digest) = digest {
        let base = bases.open(Path::new(&config.image.image_ref), digest, check)?;
        link_base(&base, &root.join(base_name(digest)?))?;
    }
    check.check().map_err(io::Error::other)?;
    let disk = File::open(source)?;
    if disk.metadata()?.len() != writable_bytes(config) {
        return Err(io::Error::other(
            "backup disk size does not match the profile disk",
        ));
    }
    fchown(&disk, Some(uid), Some(uid))?;
    fs::rename(source, root.join(writable_drive(digest.is_some())))
}

fn private_disk(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

fn stage_writable(
    source: &Path,
    target: &Path,
    disk_bytes: u64,
    uid: u32,
    snapshot: bool,
    check: CreateCheck<'_>,
) -> io::Result<bool> {
    check.check().map_err(io::Error::other)?;
    let image = File::open(source)?;
    let source_bytes = image.metadata()?.len();
    if snapshot && disk_bytes != source_bytes {
        return Err(io::Error::other(
            "snapshot disk size does not match the profile disk",
        ));
    }
    if disk_bytes < source_bytes {
        return Err(io::Error::other(
            "profile disk is smaller than the base image",
        ));
    }
    let file = private_disk(target)?;
    let cloned = host::reflink(&image, &file)?;
    if cloned {
        tracing::debug!(target: "pp_create", asset = "writable rootfs", staging = "reflink");
        file.set_len(disk_bytes)?;
    } else {
        tracing::debug!(target: "pp_create", asset = "writable rootfs", staging = "copy");
        copy_file(source, target, "--reflink=never", check)?;
        // Preserve the physical reservation while making allocation cancellable.
        run_storage_command(
            Command::new("fallocate")
                .args(["--length", &disk_bytes.to_string(), "--"])
                .arg(target),
            check,
        )?;
    }
    if !snapshot && disk_bytes > source_bytes {
        run_storage_command(Command::new("resize2fs").arg(target), check)?;
    }
    fchown(&file, Some(uid), Some(uid))?;
    Ok(cloned)
}

pub(super) fn capture(
    root: &Path,
    directory: &Path,
    digest: Option<&str>,
    reflink: &str,
    bases: &VerifiedBases,
    check: CreateCheck<'_>,
) -> io::Result<()> {
    check.check().map_err(io::Error::other)?;
    if let Some(digest) = digest {
        let name = base_name(digest)?;
        let source = root.join(&name);
        let base = bases.open(&source, digest, check)?;
        link_base(&base, &directory.join(name))?;
        copy_file(&root.join(UPPER), &directory.join(UPPER), reflink, check)
    } else {
        copy_file(
            &root.join(LEGACY_ROOT),
            &directory.join(LEGACY_ROOT),
            reflink,
            check,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn the_first_check_of_an_image_ends_also_when_it_fails() {
        let directory = tempfile::tempdir().unwrap();
        let digest = "0".repeat(64);
        let base = directory.path().join(base_name(&digest).unwrap());
        let bases = VerifiedBases::default();
        let reading = bases.0.pinned.lock().unwrap();
        assert!(!bases.check_is_slow(Duration::ZERO));
        fs::write(&base, b"other bytes").unwrap();
        let long = Duration::from_secs(300);
        let state_within = |limit, again| {
            bases
                .state_after(&base, &digest, limit, again, |path, _| File::open(path))
                .unwrap()
        };
        let state = |again| state_within(long, again);
        let ended = || !bases.0.checks.lock().unwrap()[&digest].running;
        let end = Instant::now() + Duration::from_secs(10);
        let wait = || {
            while !ended() {
                assert!(Instant::now() < end);
                thread::sleep(Duration::from_millis(1));
            }
        };
        assert_eq!(state(CHECK_AGAIN), ImageCheck::Checking);
        assert_eq!(state(Duration::ZERO), ImageCheck::Checking);
        // One that hangs is reported, and no second one starts next to it.
        let first = bases.0.checks.lock().unwrap()[&digest].started;
        assert_eq!(
            state_within(Duration::ZERO, Duration::ZERO),
            ImageCheck::TimedOut
        );
        assert_eq!(bases.0.checks.lock().unwrap()[&digest].started, first);
        assert!(bases.check_is_slow(Duration::ZERO));
        assert!(!bases.check_is_slow(Duration::from_secs(300)));
        drop(reading);
        wait();
        assert_eq!(state(CHECK_AGAIN), ImageCheck::Failed);
        assert!(ended(), "it is not repeated at once");
        assert!(!bases.check_is_slow(Duration::ZERO));

        // The repeated check still reports the failure, and its result replaces it.
        let started = bases.0.checks.lock().unwrap()[&digest].started;
        assert_eq!(state(Duration::ZERO), ImageCheck::Failed);
        assert!(bases.0.checks.lock().unwrap()[&digest].started > started);
        assert!(!bases.check_is_slow(Duration::ZERO));
        wait();
        assert_eq!(state(CHECK_AGAIN), ImageCheck::Failed);
    }

    #[test]
    fn a_repeated_check_reads_slowly() {
        let directory = tempfile::tempdir().unwrap();
        let bytes = vec![7; 512 * 1024];
        let digest = format!("{:x}", Sha256::digest(&bytes));
        let base = directory.path().join(base_name(&digest).unwrap());
        fs::write(&base, bytes).unwrap();
        let started = Instant::now();
        VerifiedBases::default()
            .verify_open(
                File::open(&base).unwrap(),
                &digest,
                CreateCheck::default(),
                Some(host::MIB),
            )
            .unwrap();
        assert!(started.elapsed() >= Duration::from_millis(500));
    }

    #[test]
    fn base_verification_checks_bytes_and_pins_the_inode() {
        let directory = tempfile::tempdir().unwrap();
        let original = b"valid base image";
        let digest = format!("{:x}", Sha256::digest(original));
        let base = directory.path().join(base_name(&digest).unwrap());
        let bases = VerifiedBases::default();
        fs::write(&base, b"invalid base image").unwrap();
        let error = bases
            .verify_open(
                File::open(&base).unwrap(),
                &digest,
                CreateCheck::default(),
                None,
            )
            .unwrap_err();
        assert!(error.to_string().contains("SHA-256"));

        fs::write(&base, original).unwrap();
        let pin = bases
            .verify_open(
                File::open(&base).unwrap(),
                &digest,
                CreateCheck::default(),
                None,
            )
            .unwrap();
        let snapshot = directory.path().join("snapshot");
        fs::create_dir(&snapshot).unwrap();
        let snapshot_base = snapshot.join(base.file_name().unwrap());
        link_base(&pin, &snapshot_base).unwrap();
        assert!(
            bases
                .verify_open(
                    File::open(&snapshot_base).unwrap(),
                    &digest,
                    CreateCheck::default(),
                    None
                )
                .is_ok()
        );
        fs::remove_file(&base).unwrap();
        fs::write(&base, original).unwrap();
        let replacement = bases
            .verify_open(
                File::open(&base).unwrap(),
                &digest,
                CreateCheck::default(),
                None,
            )
            .unwrap();
        assert_ne!(
            replacement.metadata().unwrap().ino(),
            pin.metadata().unwrap().ino()
        );

        fs::remove_file(&base).unwrap();
        symlink(&snapshot_base, &base).unwrap();
        assert_eq!(
            open_base(&base, &digest).unwrap_err().raw_os_error(),
            Some(libc::ELOOP)
        );
        assert_eq!(
            fs::metadata(snapshot_base).unwrap().ino(),
            pin.metadata().unwrap().ino()
        );
    }

    #[test]
    #[ignore = "requires root or a mapped root user namespace for managed image ownership"]
    fn a_replaced_managed_image_must_pass_verification_again() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let original = b"valid base image";
        let digest = format!("{:x}", Sha256::digest(original));
        let base = temp.path().join(base_name(&digest).unwrap());
        let replacement = temp.path().join("replacement");
        let replace = |bytes: &[u8]| {
            fs::write(&replacement, bytes).unwrap();
            fs::set_permissions(&replacement, fs::Permissions::from_mode(0o444)).unwrap();
            fs::rename(&replacement, &base).unwrap();
        };
        let bases = VerifiedBases::default();
        let state = || {
            bases
                .state(&base, &digest, Duration::from_secs(10))
                .unwrap()
        };
        let wait = || {
            let deadline = Instant::now() + Duration::from_secs(10);
            while bases.0.checks.lock().unwrap()[&digest].running {
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(1));
            }
        };
        let settled = || {
            wait();
            state()
        };
        replace(original);
        assert_eq!(state(), ImageCheck::Checking);
        assert_eq!(settled(), ImageCheck::Ready);
        let old_image = temp.path().join("running-jail-base");
        fs::hard_link(&base, &old_image).unwrap();

        replace(b"other bytes");
        assert_ne!(state(), ImageCheck::Ready);
        assert_eq!(settled(), ImageCheck::Failed);
        assert!(bases.open(&base, &digest, CreateCheck::default()).is_err());

        replace(original);
        assert_ne!(state(), ImageCheck::Ready);
        assert_eq!(settled(), ImageCheck::Ready);
        assert!(bases.open(&base, &digest, CreateCheck::default()).is_ok());
        assert_eq!(fs::read(&old_image).unwrap(), original);
        assert_ne!(
            fs::metadata(&old_image).unwrap().ino(),
            fs::metadata(&base).unwrap().ino()
        );
    }

    #[test]
    fn an_image_renamed_during_verification_can_be_checked_again_immediately() {
        let temp = tempfile::tempdir().unwrap();
        let bytes = b"valid base image";
        let digest = format!("{:x}", Sha256::digest(bytes));
        let base = temp.path().join(base_name(&digest).unwrap());
        let aside = temp.path().join("aside");
        fs::write(&base, bytes).unwrap();
        let bases = VerifiedBases::default();
        let state = || {
            bases.state_after(
                &base,
                &digest,
                Duration::from_secs(10),
                CHECK_AGAIN,
                |path, _| File::open(path),
            )
        };
        let wait = || {
            let deadline = Instant::now() + Duration::from_secs(10);
            while bases
                .0
                .checks
                .lock()
                .unwrap()
                .get(&digest)
                .is_some_and(|check| check.running)
            {
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(1));
            }
        };

        let reading = bases.0.pinned.lock().unwrap();
        assert_eq!(state().unwrap(), ImageCheck::Checking);
        fs::rename(&base, &aside).unwrap();
        drop(reading);
        wait();
        assert_eq!(state().unwrap_err().kind(), io::ErrorKind::NotFound);

        fs::rename(&aside, &base).unwrap();
        assert_eq!(state().unwrap(), ImageCheck::Checking);
        wait();
        assert_eq!(state().unwrap(), ImageCheck::Ready);
    }

    #[test]
    #[ignore = "requires root, mkfs.ext4, fallocate and resize2fs"]
    fn checkpoint_verifies_real_shared_and_resized_legacy_disks() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let uid = super::super::UID_BASE;
        let check = CreateCheck::default();
        let assets = launch_assets::LaunchAssets::open(temp.path()).unwrap();
        let bases = VerifiedBases::default();
        let mut config = super::super::tests::agent_config();
        config.resources.disk_mb = 32_u32.try_into().unwrap();

        let source = temp.path().join("source.ext4");
        File::create(&source)
            .unwrap()
            .set_len(16 * host::MIB)
            .unwrap();
        run_storage_command(
            Command::new("mkfs.ext4").args(["-q", "-F"]).arg(&source),
            check,
        )
        .unwrap();

        for shared in [false, true] {
            let root = temp.path().join(if shared { "shared" } else { "legacy" });
            fs::create_dir(&root).unwrap();
            if shared {
                let digest = format!("{:x}", Sha256::digest(fs::read(&source).unwrap()));
                let base = temp.path().join(base_name(&digest).unwrap());
                fs::copy(&source, &base).unwrap();
                fs::set_permissions(&base, fs::Permissions::from_mode(0o444)).unwrap();
                config.image.image_ref = base.to_string_lossy().into_owned();
                config.image.rootfs_sha256 = Some(digest);
            } else {
                config.image.image_ref = source.to_string_lossy().into_owned();
                config.image.rootfs_sha256 = None;
            }
            stage(&root, &config, None, uid, &bases, &assets, check).unwrap();
            let disk = verify_writable_disk(&root, &config, uid).unwrap();
            assert_eq!(
                disk.file_name().unwrap(),
                if shared { UPPER } else { LEGACY_ROOT }
            );
            assert_eq!(fs::metadata(&disk).unwrap().len(), 32 * host::MIB);
            assert_eq!(
                super::super::disk_mib(&config.resources),
                32 + pp_profile::HOSTED_DISK_OVERHEAD_MIB,
            );
            assert!(
                verify_writable_disk(&root, &config, uid + 1)
                    .unwrap_err()
                    .to_string()
                    .contains("expected UID")
            );
            File::options()
                .write(true)
                .open(&disk)
                .unwrap()
                .set_len(33 * host::MIB)
                .unwrap();
            let error = verify_writable_disk(&root, &config, uid)
                .unwrap_err()
                .to_string();
            assert!(error.contains(&format!(
                "expected {} bytes, found {}",
                32 * host::MIB,
                33 * host::MIB
            )));
            fs::remove_file(&disk).unwrap();
            symlink(&source, &disk).unwrap();
            assert!(
                verify_writable_disk(&root, &config, uid)
                    .unwrap_err()
                    .to_string()
                    .contains("expected a regular file")
            );
        }
    }

    #[test]
    fn snapshot_disks_are_never_resized() {
        let directory = tempfile::tempdir().unwrap();
        for name in [LEGACY_ROOT, UPPER] {
            let source = directory.path().join(name);
            let target = directory.path().join("staged");
            fs::write(&source, b"guest bytes").unwrap();
            for size in [1, 1024 * 1024] {
                let error = stage_writable(&source, &target, size, 0, true, CreateCheck::default())
                    .unwrap_err();
                assert!(error.to_string().contains("snapshot disk size"));
                assert!(!target.exists());
            }
        }
    }
}
