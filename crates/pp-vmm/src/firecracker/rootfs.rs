use super::{copy_file, host, network::output};
use crate::MachineConfig;
use std::{
    fs::{self, File, OpenOptions},
    io,
    os::unix::fs::{MetadataExt, OpenOptionsExt, chown},
    path::{Path, PathBuf},
    process::Command,
};

pub(super) const LEGACY_ROOT: &str = "rootfs.ext4";
pub(super) const UPPER: &str = "rootfs-upper.ext4";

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

fn base_metadata(path: &Path, digest: &str) -> io::Result<fs::Metadata> {
    let expected = base_name(digest)?;
    if path.file_name().and_then(|name| name.to_str()) != Some(expected.as_str()) {
        return Err(io::Error::other(
            "base image path does not match its SHA-256",
        ));
    }
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_file() || metadata.uid() != 0 || metadata.mode() & 0o7777 != 0o444 {
        return Err(io::Error::other(
            "shared base image must be a root-owned 0444 file",
        ));
    }
    Ok(metadata)
}

pub(super) fn managed_base(path: &Path, base_directory: &Path) -> io::Result<(PathBuf, String)> {
    let directory = fs::symlink_metadata(base_directory)?;
    if !directory.is_dir() || directory.uid() != 0 || directory.mode() & 0o022 != 0 {
        return Err(io::Error::other(
            "shared base directory must be writable only by root",
        ));
    }
    let path = path.canonicalize()?;
    if path.parent() != Some(base_directory) {
        return Err(io::Error::other(
            "shared base image must reside on the sandbox volume",
        ));
    }
    let digest = path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix("agent-rootfs-"))
        .and_then(|name| name.strip_suffix(".ext4"))
        .ok_or_else(|| io::Error::other("shared base image must have a content-addressed path"))?
        .to_owned();
    base_metadata(&path, &digest)?;
    Ok((path, digest))
}

pub(super) fn check_snapshot_base(directory: &Path, digest: &str) -> io::Result<()> {
    base_metadata(&directory.join(base_name(digest)?), digest).map(drop)
}

pub(super) fn stage(
    root: &Path,
    config: &MachineConfig,
    snapshot: Option<&Path>,
    uid: u32,
) -> io::Result<bool> {
    let disk_bytes = u64::from(config.resources.disk_mb.get()) * host::MIB;
    let image = Path::new(&config.image.image_ref);
    let Some(digest) = config.image.rootfs_sha256.as_deref() else {
        let saved = snapshot.map(|directory| directory.join(LEGACY_ROOT));
        return stage_writable(
            saved.as_deref().unwrap_or(image),
            &root.join(LEGACY_ROOT),
            disk_bytes,
            uid,
        );
    };

    let base_name = base_name(digest)?;
    let saved = snapshot.map(|directory| directory.join(&base_name));
    let source = saved.as_deref().unwrap_or(image);
    if base_metadata(source, digest)?.len() > disk_bytes {
        return Err(io::Error::other(
            "profile disk is smaller than the base image",
        ));
    }
    fs::hard_link(source, root.join(&base_name))?;
    let upper = root.join(UPPER);
    if let Some(directory) = snapshot {
        return stage_writable(&directory.join(UPPER), &upper, disk_bytes, uid);
    }

    let file = private_disk(&upper)?;
    file.set_len(disk_bytes)?;
    output(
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
    )?;
    chown(&upper, Some(uid), Some(uid))?;
    // The sparse writable layer retains its full promised capacity.
    Ok(true)
}

fn private_disk(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

fn stage_writable(source: &Path, target: &Path, disk_bytes: u64, uid: u32) -> io::Result<bool> {
    let image = File::open(source)?;
    let source_bytes = image.metadata()?.len();
    if disk_bytes < source_bytes {
        return Err(io::Error::other(
            "profile disk is smaller than the base image",
        ));
    }
    let file = private_disk(target)?;
    let cloned = host::reflink(&image, &file)?;
    if cloned {
        file.set_len(disk_bytes)?;
    } else {
        copy_file(source, target, "--reflink=never")?;
        host::allocate_disk(&file, disk_bytes)?;
    }
    if disk_bytes > source_bytes {
        output(Command::new("resize2fs").arg(target))?;
    }
    chown(target, Some(uid), Some(uid))?;
    Ok(cloned)
}

pub(super) fn capture(
    root: &Path,
    directory: &Path,
    digest: Option<&str>,
    reflink: &str,
) -> io::Result<()> {
    if let Some(digest) = digest {
        let name = base_name(digest)?;
        let source = root.join(&name);
        base_metadata(&source, digest)?;
        fs::hard_link(source, directory.join(name))?;
        copy_file(&root.join(UPPER), &directory.join(UPPER), reflink)
    } else {
        copy_file(
            &root.join(LEGACY_ROOT),
            &directory.join(LEGACY_ROOT),
            reflink,
        )
    }
}
