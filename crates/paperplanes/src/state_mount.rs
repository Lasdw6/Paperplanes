use std::fs;
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::Path;
use std::time::Duration;

pub(crate) struct StateMount<'a> {
    path: &'a str,
    device: String,
}

impl<'a> StateMount<'a> {
    pub(crate) fn configured(database: &'a Path) -> io::Result<Option<Self>> {
        let Some(uuid) = std::env::var_os("PP_STATE_MOUNT_UUID") else {
            return Ok(None);
        };
        let path = database
            .parent()
            .filter(|path| path.is_absolute())
            .and_then(Path::to_str)
            .ok_or_else(|| io::Error::other("managed SQLite state needs an absolute UTF-8 path"))?;
        if Path::new(&uuid).file_name() != Some(uuid.as_os_str()) {
            return Err(io::Error::other("invalid state filesystem UUID"));
        }
        let metadata = fs::metadata(Path::new("/dev/disk/by-uuid").join(uuid))?;
        if !metadata.file_type().is_block_device() {
            return Err(io::Error::other(
                "state filesystem UUID must name a block device",
            ));
        }
        let device = metadata.rdev();
        let mount = Self {
            path,
            device: format!("{}:{}", libc::major(device), libc::minor(device)),
        };
        // Verify in the API's own mount namespace before opening SQLite.
        mount.check()?;
        Ok(Some(mount))
    }

    pub(crate) async fn wait_for_failure(&self) -> io::Result<()> {
        let mut ticks = tokio::time::interval(Duration::from_secs(1));
        loop {
            ticks.tick().await;
            self.check()?;
        }
    }

    fn check(&self) -> io::Result<()> {
        let mounts = fs::read_to_string("/proc/self/mountinfo")?;
        if self.is_writable(&mounts) {
            return Ok(());
        }
        Err(io::Error::other(format!(
            "SQLite state mount {} is missing, changed, or read-only",
            self.path
        )))
    }

    fn is_writable(&self, mounts: &str) -> bool {
        let mut found = false;
        for line in mounts.lines() {
            let Some((mount, superblock)) = line.split_once(" - ") else {
                continue;
            };
            let mut fields = mount.split_whitespace().skip(2);
            let (Some(device), Some(root), Some(path), Some(options)) =
                (fields.next(), fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            if path != self.path {
                continue;
            }
            let mut fields = superblock.split_whitespace();
            if device != self.device
                || root != "/"
                || fields.next() != Some("ext4")
                || !writable(options)
                || !fields.nth(1).is_some_and(writable)
            {
                return false;
            }
            found = true;
        }
        found
    }
}

fn writable(options: &str) -> bool {
    let mut rw = false;
    for option in options.split(',') {
        match option {
            "ro" | "emergency_ro" => return false,
            "rw" => rw = true,
            _ => {}
        }
    }
    rw
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_the_exact_writable_ext4_mount() {
        let mount = StateMount {
            path: "/var/lib/paperplanes/server",
            device: "253:0".into(),
        };
        let good = "91 27 253:0 / /var/lib/paperplanes/server rw,relatime master:1 - ext4 /dev/dm-0 rw,errors=remount-ro";
        assert!(mount.is_writable(good));
        for (from, to) in [
            ("/var/lib/paperplanes/server", "/var/lib/paperplanes"),
            ("253:0", "253:1"),
            ("0 / /var", "0 /subdir /var"),
            ("ext4", "xfs"),
            ("rw,relatime", "ro,relatime"),
            ("rw,errors", "ro,errors"),
            ("rw,errors", "rw,emergency_ro,errors"),
        ] {
            assert!(!mount.is_writable(&good.replace(from, to)), "{to}");
        }
    }
}
