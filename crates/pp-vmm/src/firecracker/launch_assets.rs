use super::{copy_file, lock_for_create, write_json};
use crate::CreateCheck;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::{self, DirBuilder, File, OpenOptions, Permissions},
    io::{self, Read},
    os::fd::AsRawFd,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Mutex,
};
use uuid::Uuid;

pub(super) struct LaunchAssets {
    directory: PathBuf,
    owner: u32,
    entries: Mutex<Entries>,
}

#[derive(Default)]
struct Entries {
    sources: HashMap<PathBuf, (Stamp, String)>,
    assets: HashMap<String, File>,
    references: HashMap<PathBuf, String>,
}

#[derive(PartialEq, Eq)]
struct Stamp {
    device: u64,
    inode: u64,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl From<fs::Metadata> for Stamp {
    fn from(metadata: fs::Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            size: metadata.len(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        }
    }
}

impl LaunchAssets {
    pub(super) fn open(sandbox_directory: &Path) -> io::Result<Self> {
        let directory = sandbox_directory.join("launch-assets");
        let owner = unsafe { libc::geteuid() };
        let device = sandbox_directory.metadata()?.dev();
        match DirBuilder::new().mode(0o700).create(&directory) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        let metadata = fs::symlink_metadata(&directory)?;
        if !metadata.is_dir()
            || metadata.uid() != owner
            || metadata.mode() & 0o077 != 0
            || metadata.dev() != device
        {
            return Err(io::Error::other(
                "launch asset cache must be a private directory on the sandbox filesystem",
            ));
        }
        let reference_file = directory.join("sources.json");
        let mut references = load_references(&reference_file)?;
        let previous_count = references.len();
        references.retain(|path, _| path.try_exists().unwrap_or(true));
        if references.len() != previous_count {
            write_json(&reference_file, &references)?;
        }
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let unreferenced =
                is_digest(&name) && !references.values().any(|digest| digest == &name);
            let interrupted = name
                .strip_prefix(".stage-")
                .is_some_and(|suffix| Uuid::parse_str(suffix).is_ok());
            if unreferenced || interrupted {
                delete_cache_entry(&entry.path())?;
            }
        }
        Ok(Self {
            directory,
            owner,
            entries: Mutex::new(Entries {
                references,
                ..Entries::default()
            }),
        })
    }

    pub(super) fn asset(&self, source: &Path, check: CreateCheck<'_>) -> io::Result<File> {
        let started = std::time::Instant::now();
        let mut entries = lock_for_create(&self.entries, check)?;
        tracing::debug!(target: "pp_create", phase = "launch_asset_lock_wait",
            path = %source.display(), elapsed_us = started.elapsed().as_micros() as u64);
        let source_file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(source)?;
        let metadata = source_file.metadata()?;
        if !metadata.is_file() {
            return Err(io::Error::other("launch asset must be a regular file"));
        }
        let stamp = Stamp::from(metadata);
        if let Some((previous, digest)) = entries.sources.get(source)
            && previous == &stamp
        {
            return entries.assets[digest].try_clone();
        }

        let digest = digest_file(&source_file, check)?;
        if Stamp::from(source_file.metadata()?) != stamp {
            return Err(io::Error::other("launch asset changed during hashing"));
        }
        let path = self.directory.join(&digest);
        if !entries.assets.contains_key(&digest) {
            let asset = match self.open_verified(&path, &digest, check) {
                Ok(asset) => asset,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    self.install(&source_file, &path, &digest, check)?
                }
                Err(error)
                    if error.kind() == io::ErrorKind::InvalidData
                        || error.raw_os_error() == Some(libc::ELOOP) =>
                {
                    tracing::warn!(target: "pp_create", %digest, %error, "replacing invalid cached launch asset");
                    delete_cache_entry(&path)?;
                    self.install(&source_file, &path, &digest, check)?
                }
                Err(error) => return Err(error),
            };
            entries.assets.insert(digest.clone(), asset);
        }
        if entries.references.get(source) != Some(&digest) {
            let mut references = entries.references.clone();
            let previous = references.insert(source.to_owned(), digest.clone());
            write_json(&self.directory.join("sources.json"), &references)?;
            entries.references = references;
            if let Some(old) = previous
                && entries.references.values().all(|known| known != &old)
            {
                delete_cache_entry(&self.directory.join(&old))?;
                entries.assets.remove(&old);
            }
        }
        entries
            .sources
            .insert(source.to_owned(), (stamp, digest.clone()));
        entries.assets[&digest].try_clone()
    }

    fn open_verified(&self, path: &Path, digest: &str, check: CreateCheck<'_>) -> io::Result<File> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.uid() != self.owner || metadata.mode() & 0o7777 != 0o444
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "cached launch asset must be a read-only regular file",
            ));
        }
        if digest_file(&file, check)? != digest {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "cached launch asset failed its SHA-256 verification",
            ));
        }
        Ok(file)
    }

    fn install(
        &self,
        source: &File,
        path: &Path,
        digest: &str,
        check: CreateCheck<'_>,
    ) -> io::Result<File> {
        let temporary = self.directory.join(format!(".stage-{}", Uuid::new_v4()));
        let result = (|| {
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temporary)?;
            copy_file(&file_path(source), &temporary, "--reflink=auto", check)?;
            fs::set_permissions(&temporary, Permissions::from_mode(0o444))?;
            let file = self.open_verified(&temporary, digest, check)?;
            file.sync_all()?;
            match fs::hard_link(&temporary, path) {
                Ok(()) => {
                    File::open(&self.directory)?.sync_all()?;
                    tracing::debug!(target: "pp_create", %digest, "cached immutable launch asset");
                    Ok(file)
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    self.open_verified(path, digest, check)
                }
                Err(error) => Err(error),
            }
        })();
        let cleanup = delete_cache_entry(&temporary);
        result.and_then(|file| cleanup.map(|()| file))
    }
}

pub(super) fn file_path(file: &File) -> PathBuf {
    PathBuf::from(format!(
        "/proc/{}/fd/{}",
        std::process::id(),
        file.as_raw_fd()
    ))
}

fn is_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn load_references(path: &Path) -> io::Result<HashMap<PathBuf, String>> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(HashMap::new()),
        Err(error) => return Err(error),
    };
    let references: HashMap<PathBuf, String> = serde_json::from_reader(file)?;
    if references.values().any(|digest| !is_digest(digest)) {
        return Err(io::Error::other("invalid launch asset reference"));
    }
    Ok(references)
}

fn delete_cache_entry(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn digest_file(file: &File, check: CreateCheck<'_>) -> io::Result<String> {
    let mut stream = file;
    let mut hash = Sha256::new();
    let mut buffer = [0; 128 * 1024];
    loop {
        check.check().map_err(io::Error::other)?;
        let count = stream.read(&mut buffer)?;
        if count == 0 {
            return Ok(format!("{:x}", hash.finalize()));
        }
        hash.update(&buffer[..count]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::firecracker::stage_kernel;
    use std::{sync::Barrier, thread};

    #[test]
    fn stages_kernel_by_link_and_collects_replaced_cache_entry() {
        let state = tempfile::tempdir().unwrap();
        let cache = LaunchAssets::open(state.path()).unwrap();
        let source = state.path().join("source");
        fs::write(&source, b"first kernel").unwrap();
        let digest = format!("{:x}", Sha256::digest(b"first kernel"));
        let cached = cache.directory.join(digest);
        let first_jail = state.path().join("first");
        let second_jail = state.path().join("second");
        stage_kernel(&source, &first_jail, &cache, CreateCheck::default()).unwrap();
        stage_kernel(&source, &second_jail, &cache, CreateCheck::default()).unwrap();

        let first = fs::metadata(&first_jail).unwrap();
        assert_eq!(first.mode() & 0o7777, 0o444);
        assert_eq!(first.ino(), fs::metadata(&second_jail).unwrap().ino());
        assert_eq!(first.ino(), fs::metadata(&cached).unwrap().ino());

        drop(cache);
        let cache = LaunchAssets::open(state.path()).unwrap();
        assert!(cached.exists());
        fs::write(&source, b"replacement kernel").unwrap();
        let replacement = state.path().join("replacement");
        stage_kernel(&source, &replacement, &cache, CreateCheck::default()).unwrap();
        assert_eq!(fs::read(&replacement).unwrap(), b"replacement kernel");
        assert_eq!(fs::read(&first_jail).unwrap(), b"first kernel");
        assert!(!cached.exists());
    }

    #[test]
    fn stages_a_cross_mount_kernel_into_each_jail_by_hardlink() {
        let state = tempfile::tempdir().unwrap();
        let Ok(source_dir) = tempfile::tempdir_in("/dev/shm") else {
            return;
        };
        if source_dir.path().metadata().unwrap().dev() == state.path().metadata().unwrap().dev() {
            return;
        }
        let cache = LaunchAssets::open(state.path()).unwrap();
        let source = source_dir.path().join("vmlinux");
        let kernel = b"kernel on a separate mount";
        fs::write(&source, kernel).unwrap();
        let first = state.path().join("first");
        let second = state.path().join("second");
        stage_kernel(&source, &first, &cache, CreateCheck::default()).unwrap();
        stage_kernel(&source, &second, &cache, CreateCheck::default()).unwrap();

        let cached = cache
            .directory
            .join(format!("{:x}", Sha256::digest(kernel)));
        let backing = cached.metadata().unwrap();
        assert_eq!(backing.nlink(), 3);
        assert_eq!(backing.ino(), first.metadata().unwrap().ino());
        assert_eq!(backing.ino(), second.metadata().unwrap().ino());
        assert_eq!(fs::read(&second).unwrap(), kernel);
    }

    #[test]
    fn replaces_a_corrupt_cached_inode_from_the_verified_source() {
        let state = tempfile::tempdir().unwrap();
        let cache = LaunchAssets::open(state.path()).unwrap();
        let source = state.path().join("source");
        fs::write(&source, b"valid kernel").unwrap();
        let digest = format!("{:x}", Sha256::digest(b"valid kernel"));
        let cached = cache.directory.join(digest);
        fs::write(&cached, b"corrupt kernel").unwrap();
        fs::set_permissions(&cached, Permissions::from_mode(0o444)).unwrap();
        let old = File::open(&cached).unwrap();
        let jail = state.path().join("jail");
        stage_kernel(&source, &jail, &cache, CreateCheck::default()).unwrap();

        let replacement = cached.metadata().unwrap();
        assert_eq!(fs::read(&jail).unwrap(), b"valid kernel");
        assert_eq!(replacement.ino(), jail.metadata().unwrap().ino());
        assert_ne!(replacement.ino(), old.metadata().unwrap().ino());
        assert_eq!(replacement.mode() & 0o7777, 0o444);
    }

    #[test]
    fn refuses_to_publish_staged_bytes_that_do_not_match_the_source_digest() {
        let state = tempfile::tempdir().unwrap();
        let cache = LaunchAssets::open(state.path()).unwrap();
        let source = state.path().join("source");
        fs::write(&source, b"changed since hashing").unwrap();
        let digest = format!("{:x}", Sha256::digest(b"expected kernel"));
        let cached = cache.directory.join(&digest);
        let error = cache
            .install(
                &File::open(&source).unwrap(),
                &cached,
                &digest,
                CreateCheck::default(),
            )
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("SHA-256"));
        assert!(cache.directory.read_dir().unwrap().next().is_none());
    }

    #[test]
    fn concurrent_lookups_reuse_one_inode_for_the_same_digest() {
        let state = tempfile::tempdir().unwrap();
        let cache = LaunchAssets::open(state.path()).unwrap();
        let sources = [state.path().join("first"), state.path().join("second")];
        let kernel = b"shared by every worker";
        for source in &sources {
            fs::write(source, kernel).unwrap();
        }
        let digest = format!("{:x}", Sha256::digest(kernel));
        let workers = 8;
        let barrier = Barrier::new(workers);
        thread::scope(|scope| {
            let lookups: Vec<_> = (0..workers)
                .map(|index| {
                    let (source, cache, barrier) =
                        (&sources[index % sources.len()], &cache, &barrier);
                    scope.spawn(move || {
                        barrier.wait();
                        let first = cache.asset(source, CreateCheck::default()).unwrap();
                        let inode = first.metadata().unwrap().ino();
                        for _ in 0..32 {
                            let hit = cache.asset(source, CreateCheck::default()).unwrap();
                            assert_eq!(hit.metadata().unwrap().ino(), inode);
                        }
                        inode
                    })
                })
                .collect();
            let expected = lookups
                .into_iter()
                .map(|worker| worker.join().unwrap())
                .collect::<Vec<_>>();
            let installed = cache.directory.join(digest).metadata().unwrap();
            assert!(expected.iter().all(|inode| *inode == installed.ino()));
        });
        assert_eq!(cache.directory.read_dir().unwrap().count(), 2);
    }
}
