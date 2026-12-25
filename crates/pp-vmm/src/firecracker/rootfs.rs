use super::{copy_file, host, launch_assets, lock_for_create, run_storage_command};
use crate::{CreateCheck, MachineConfig};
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
    sync::Mutex,
    time::Instant,
};

pub(super) const LEGACY_ROOT: &str = "rootfs.ext4";
pub(super) const UPPER: &str = "rootfs-upper.ext4";

pub(super) fn writable_drive(shared: bool) -> &'static str {
    if shared { UPPER } else { LEGACY_ROOT }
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

#[derive(Default)]
pub(super) struct VerifiedBases(Mutex<HashMap<String, PinnedBase>>);

struct PinnedBase {
    file: File,
    stamp: BaseStamp,
    // The digest so far. A create that runs out of time leaves it for the next one.
    unverified: Option<Sha256>,
}

#[derive(PartialEq)]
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
    /// Hashes more of the file. Returns false when `check` ends first.
    fn hash(&mut self, check: CreateCheck<'_>) -> io::Result<bool> {
        let Some(hash) = &mut self.unverified else {
            return Ok(true);
        };
        let mut buffer = [0; 128 * 1024];
        while check.check().is_ok() {
            let read = self.file.read(&mut buffer)?;
            if read == 0 {
                return Ok(true);
            }
            hash.update(&buffer[..read]);
        }
        Ok(false)
    }

    fn finish(&mut self, digest: &str) -> io::Result<()> {
        if let Some(hash) = self.unverified.take()
            && (format!("{:x}", hash.finalize()) != digest
                || BaseStamp::from(self.file.metadata()?) != self.stamp)
        {
            return Err(io::Error::other(
                "shared base image failed its SHA-256 verification",
            ));
        }
        Ok(())
    }
}

impl VerifiedBases {
    pub(super) fn open(
        &self,
        path: &Path,
        digest: &str,
        check: CreateCheck<'_>,
    ) -> io::Result<File> {
        check.check().map_err(io::Error::other)?;
        let file = open_base(path, digest)?;
        self.verify_open(file, digest, check)
    }

    fn verify_open(&self, file: File, digest: &str, check: CreateCheck<'_>) -> io::Result<File> {
        let stamp = BaseStamp::from(file.metadata()?);
        let started = Instant::now();
        let mut bases = lock_for_create(&self.0, check)?;
        crate::CreatePhase::record_debug(
            check.sandbox,
            "verified_rootfs_lock_wait",
            started.elapsed(),
        );
        if let Some(base) = bases.get(digest)
            && base.stamp != stamp
        {
            if base.unverified.is_none() {
                return Err(io::Error::other(
                    "shared base image differs from the verified inode",
                ));
            }
            bases.remove(digest);
        }
        let bytes = stamp.size;
        let base = bases.entry(digest.to_owned()).or_insert(PinnedBase {
            file,
            stamp,
            unverified: Some(Sha256::new()),
        });
        if base.unverified.is_none() {
            return base.file.try_clone();
        }
        let started = Instant::now();
        let result = match base.hash(check) {
            Ok(false) => {
                check.check().map_err(io::Error::other)?;
                return Err(io::Error::other("base image verification was interrupted"));
            }
            Ok(true) => base.finish(digest).and_then(|()| base.file.try_clone()),
            Err(error) => Err(error),
        };
        if result.is_err() {
            bases.remove(digest);
        } else {
            tracing::info!(target: "pp_startup", %digest, bytes, elapsed_ms = started.elapsed().as_millis() as u64, "base image verified");
        }
        result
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
    let disk_bytes = u64::from(config.resources.disk_mb.get()) * host::MIB;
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
    if disk.metadata()?.len() != u64::from(config.resources.disk_mb.get()) * host::MIB {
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
    fn base_verification_checks_bytes_and_pins_the_inode() {
        let directory = tempfile::tempdir().unwrap();
        let original = b"valid base image";
        let digest = format!("{:x}", Sha256::digest(original));
        let base = directory.path().join(base_name(&digest).unwrap());
        let bases = VerifiedBases::default();
        fs::write(&base, b"invalid base image").unwrap();
        let error = bases
            .verify_open(File::open(&base).unwrap(), &digest, CreateCheck::default())
            .unwrap_err();
        assert!(error.to_string().contains("SHA-256"));

        fs::write(&base, original).unwrap();
        let pin = bases
            .verify_open(File::open(&base).unwrap(), &digest, CreateCheck::default())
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
                    CreateCheck::default()
                )
                .is_ok()
        );
        fs::remove_file(&base).unwrap();
        fs::write(&base, original).unwrap();
        let error = bases
            .verify_open(File::open(&base).unwrap(), &digest, CreateCheck::default())
            .unwrap_err();
        assert!(error.to_string().contains("verified inode"));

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
    fn interrupted_base_verification_resumes_and_still_rejects_bad_bytes() {
        let directory = tempfile::tempdir().unwrap();
        let bytes = vec![7; 300 * 1024];
        let digest = format!("{:x}", Sha256::digest(&bytes));
        let base = directory.path().join(base_name(&digest).unwrap());
        let start = |contents: &[u8]| {
            fs::write(&base, contents).unwrap();
            let file = File::open(&base).unwrap();
            let mut partial = PinnedBase {
                stamp: BaseStamp::from(file.metadata().unwrap()),
                file,
                unverified: Some(Sha256::new()),
            };
            // Stand in for a create that expired after the first buffer.
            let mut buffer = vec![0; 128 * 1024];
            partial.file.read_exact(&mut buffer).unwrap();
            partial.unverified.as_mut().unwrap().update(&buffer);
            VerifiedBases(Mutex::new(HashMap::from([(digest.clone(), partial)])))
        };
        let open = |bases: &VerifiedBases, check: CreateCheck<'_>| {
            bases.verify_open(File::open(&base).unwrap(), &digest, check)
        };
        let position = |bases: &VerifiedBases| {
            use std::io::Seek;
            (&bases.0.lock().unwrap()[&digest].file)
                .stream_position()
                .unwrap()
        };

        let bases = start(&bytes);
        let cancelled = std::sync::atomic::AtomicBool::new(true);
        assert!(open(&bases, CreateCheck::cancellable(&cancelled)).is_err());
        assert_eq!(position(&bases), 128 * 1024);
        assert!(open(&bases, CreateCheck::default()).is_ok());
        assert_eq!(position(&bases), bytes.len() as u64);

        let mut damaged = bytes.clone();
        *damaged.last_mut().unwrap() = 8;
        let error = open(&start(&damaged), CreateCheck::default()).unwrap_err();
        assert!(error.to_string().contains("SHA-256"));

        // A file that changed since the interrupted check is hashed from the start.
        let bases = start(&damaged);
        fs::remove_file(&base).unwrap();
        fs::write(&base, &bytes).unwrap();
        assert!(open(&bases, CreateCheck::default()).is_ok());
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
