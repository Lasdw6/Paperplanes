use super::{Config, S3, s3::Owner};
use pp_api::{BackupError, BackupProcess};
use ring::signature::{ED25519, UnparsedPublicKey};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use uuid::Uuid;

const MAX_EVIDENCE: usize = 4096;
const MAX_VALIDITY_MS: u64 = 5 * 60 * 1_000;
pub(super) const FENCE_WAIT: Duration = Duration::from_secs(15 * 60);
const AUTHORITY_KEY: &str = "/etc/paperplanes/backup-fence.pub";

#[derive(Debug, thiserror::Error)]
pub enum FenceError {
    #[error("backup fencing evidence is invalid, untrusted, or expired")]
    Invalid,
    #[error("backup fencing evidence does not prove the holder ended and the wait elapsed")]
    Unfenced,
    #[error("registration does not match the fencing evidence or its owner is unknown")]
    Mismatch,
    #[error("cannot read the trusted backup fencing key: {0}")]
    Authority(#[source] std::io::Error),
    #[error("backup coordination failed: {0:?}")]
    Backup(BackupError),
}

impl From<BackupError> for FenceError {
    fn from(error: BackupError) -> Self {
        Self::Backup(error)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Evidence {
    version: u8,
    pub(super) bucket: String,
    pub(super) prefix: String,
    pub(super) holder: Uuid,
    pub(super) cleanup: bool,
    pub(super) owner: ReceiptOwner,
    pub(super) reference: String,
    proof: HostProof,
    observed_at_ms: u64,
    waited_until_ms: u64,
    issued_at_ms: u64,
    expires_at_ms: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ReceiptOwner {
    pub(super) host_id: String,
    boot_id: Option<Uuid>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum HostProof {
    Stopped {},
    Terminated {},
    BootEnded { current_boot_id: Uuid },
}

impl Evidence {
    pub(super) fn verify(
        key: &[u8],
        evidence: &[u8],
        signature: &[u8],
    ) -> Result<Self, FenceError> {
        if evidence.len() > MAX_EVIDENCE {
            return Err(FenceError::Invalid);
        }
        UnparsedPublicKey::new(&ED25519, key)
            .verify(evidence, signature)
            .map_err(|_| FenceError::Invalid)?;
        let receipt: Self = serde_json::from_slice(evidence).map_err(|_| FenceError::Invalid)?;
        if receipt.version != 2
            || !crate::runtime::hosted::identifier(&receipt.owner.host_id)
            || receipt.reference.trim().is_empty()
            || receipt.reference.chars().any(char::is_control)
        {
            return Err(FenceError::Invalid);
        }
        if receipt.observed_at_ms == 0
            || receipt
                .waited_until_ms
                .saturating_sub(receipt.observed_at_ms)
                < FENCE_WAIT.as_millis() as u64
            || receipt.waited_until_ms > receipt.issued_at_ms
            || matches!(receipt.proof, HostProof::BootEnded { current_boot_id }
                if current_boot_id.is_nil()
                    || receipt.owner.boot_id.is_none_or(|boot| boot.is_nil() || boot == current_boot_id))
        {
            return Err(FenceError::Unfenced);
        }
        receipt.check_expiry()?;
        Ok(receipt)
    }

    pub(super) fn matches(&self, owner: &Owner) -> bool {
        self.owner.host_id == owner.host_id && self.owner.boot_id == owner.boot_id
    }

    pub(super) fn observed_at_ms(&self) -> u64 {
        self.observed_at_ms
    }

    pub(super) fn check_expiry(&self) -> Result<(), FenceError> {
        let now = pp_vmm::unix_millis().map_err(|_| FenceError::Invalid)?;
        if self.issued_at_ms > now
            || self.expires_at_ms <= now
            || self.expires_at_ms.saturating_sub(self.issued_at_ms) > MAX_VALIDITY_MS
        {
            return Err(FenceError::Invalid);
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
fn read_authority(path: &std::path::Path) -> std::io::Result<[u8; 32]> {
    use std::{
        fs::OpenOptions,
        io::{Error, ErrorKind, Read},
        os::unix::fs::{MetadataExt, OpenOptionsExt},
    };
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.uid() != 0 || metadata.mode() & 0o022 != 0 {
        return Err(Error::new(
            ErrorKind::PermissionDenied,
            "expected a root-owned regular file with no group or other write access",
        ));
    }
    let mut key = [0; 32];
    file.read_exact(&mut key)?;
    if file.read(&mut [0])? != 0 {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "expected a 32-byte Ed25519 public key",
        ));
    }
    Ok(key)
}

#[cfg(not(target_os = "linux"))]
fn read_authority(_path: &std::path::Path) -> std::io::Result<[u8; 32]> {
    Err(std::io::ErrorKind::Unsupported.into())
}

#[cfg(target_os = "linux")]
fn process_namespace() -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    // NSpid lists one PID only when procfs is mounted for our own namespace.
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let mut pids = status
        .lines()
        .find_map(|line| line.strip_prefix("NSpid:"))?
        .split_whitespace();
    if pids.next()?.parse::<u32>().ok()? != std::process::id() || pids.next().is_some() {
        return None;
    }
    std::fs::metadata("/proc/self/ns/pid")
        .ok()
        .map(|ns| ns.ino())
}

#[cfg(target_os = "linux")]
fn time_namespace() -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata("/proc/self/ns/time")
        .ok()
        .map(|ns| ns.ino())
}

#[cfg(target_os = "linux")]
fn process_start(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (leader, rest) = stat.rsplit_once(')')?;
    if leader.split_once(' ')?.0.parse::<u32>().ok()? != pid {
        return None;
    }
    // The state after comm is field 3. Start time is field 22.
    rest.split_whitespace().nth(19)?.parse().ok()
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct LocalProcess {
    #[serde(flatten)]
    identity: BackupProcess,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    time_namespace: Option<u64>,
}

#[cfg(target_os = "linux")]
pub(super) fn local_process() -> Option<LocalProcess> {
    let pid = std::process::id();
    Some(LocalProcess {
        identity: BackupProcess {
            pid,
            start_ticks: process_start(pid)?,
            pid_namespace: process_namespace()?,
        },
        time_namespace: time_namespace(),
    })
}

#[cfg(not(target_os = "linux"))]
pub(super) fn local_process() -> Option<LocalProcess> {
    None
}

/// Names this server, also after a reboot. A copy of its disk on other hardware gets
/// another name.
#[cfg(all(target_os = "linux", not(test)))]
pub(super) fn local_machine() -> Option<String> {
    let hardware = std::fs::read_to_string("/sys/class/dmi/id/product_uuid").ok()?;
    let system = std::fs::read_to_string("/etc/machine-id").ok()?;
    name_machine(&hardware, &system)
}

#[cfg(all(not(target_os = "linux"), not(test)))]
pub(super) fn local_machine() -> Option<String> {
    None
}

// Only root can read the name of the hardware.
#[cfg(test)]
pub(super) fn local_machine() -> Option<String> {
    name_machine(
        "8f2a7c1e-52f4-4c1b-9a51-0d0c6d1f4b7e",
        "4d8c0e6ab1f94f0c8a3b5e7d9c2f1a60",
    )
}

#[cfg(any(target_os = "linux", test))]
fn name_machine(hardware: &str, system: &str) -> Option<String> {
    // Some boards are sold with this one, or with only zeros or ones.
    const PLACEHOLDER: Uuid = Uuid::from_u128(0x03000200_0400_0500_0006_000700080009);
    let hardware: Uuid = hardware.trim().parse().ok()?;
    let system: Uuid = system.trim().parse().ok()?;
    if [Uuid::nil(), Uuid::from_u128(u128::MAX), PLACEHOLDER].contains(&hardware) || system.is_nil()
    {
        return None;
    }
    Some(super::checksum(format!("{hardware}/{system}").as_bytes()))
}

/// Whether the owner ran on this server and is gone, because its process exited or the
/// server was started again since. The latter also takes the `enrolled` name of this server.
#[cfg(target_os = "linux")]
pub(super) fn require_local_exit(owner: &Owner, enrolled: Option<&str>) -> Result<(), FenceError> {
    let (Some(boot), Some(current)) = (owner.boot_id, crate::machine_boot_id()) else {
        return Err(FenceError::Mismatch);
    };
    if boot != current {
        // Another server has another boot, too, and its process may be alive. Two virtual
        // machines can even have the same hardware and system IDs.
        let machine = owner.extra.get("machine").and_then(|name| name.as_str());
        return if enrolled == Some(owner.host_id.as_str())
            && machine.is_some()
            && machine == local_machine().as_deref()
        {
            Ok(())
        } else {
            Err(FenceError::Mismatch)
        };
    }
    let process: LocalProcess = owner
        .extra
        .get("process")
        .and_then(|value| serde_json::from_value(value.clone()).ok())
        .ok_or(FenceError::Mismatch)?;
    require_process_exit(&process)
}

#[cfg(target_os = "linux")]
fn require_process_exit(process: &LocalProcess) -> Result<(), FenceError> {
    use std::os::fd::{FromRawFd, OwnedFd};
    let identity = &process.identity;
    if process_namespace() != Some(identity.pid_namespace)
        || process.time_namespace.is_none()
        || time_namespace() != process.time_namespace
        || !(1..=i32::MAX as u32).contains(&identity.pid)
    {
        return Err(FenceError::Mismatch);
    }
    // Unlike an absent procfs path, ESRCH also rules out a process hidden by hidepid.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, identity.pid as libc::pid_t, 0) };
    if fd < 0 {
        return if std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
            Ok(())
        } else {
            Err(FenceError::Unfenced)
        };
    }
    let _pidfd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
    if process_start(identity.pid).is_some_and(|start| start != identity.start_ticks) {
        return Ok(());
    }
    Err(FenceError::Unfenced)
}

// The caller owns the upload slot or has waited for the fenced sandbox's
// local upload to finish. A different writer must also be proven gone.
pub(super) fn publication_writer_quiesced(
    boot: Option<Uuid>,
    process: Option<&LocalProcess>,
) -> bool {
    match (boot, crate::machine_boot_id()) {
        (Some(previous), Some(current)) if previous != current => return true,
        (Some(_), Some(_)) => {}
        _ => return false,
    }
    match process {
        Some(process) if local_process().as_ref() == Some(process) => true,
        #[cfg(target_os = "linux")]
        Some(process) => require_process_exit(process).is_ok(),
        _ => false,
    }
}

#[cfg(not(target_os = "linux"))]
pub(super) fn require_local_exit(
    _owner: &Owner,
    _enrolled: Option<&str>,
) -> Result<(), FenceError> {
    Err(FenceError::Unfenced)
}

/// Remove one registration using the locally installed fencing authority key.
pub async fn clear_backup_registration(
    evidence: &[u8],
    signature: &[u8],
) -> Result<(), FenceError> {
    let path = std::path::Path::new(AUTHORITY_KEY);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        let directory = path.parent().ok_or(FenceError::Invalid)?;
        let parent = std::fs::symlink_metadata(directory).map_err(FenceError::Authority)?;
        if !parent.is_dir() || parent.uid() != 0 || parent.mode() & 0o022 != 0 {
            return Err(FenceError::Authority(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "expected a root-owned authority directory with no group or other write access",
            )));
        }
    }
    let key = read_authority(path).map_err(FenceError::Authority)?;
    let proof = Evidence::verify(&key, evidence, signature)?;
    let config = Config::from_env()?.ok_or(BackupError::Disabled)?;
    S3::new(config).await.clear_registration(&proof).await
}

/// Observe an exact local process exit, wait, then recheck before removing its registration.
pub async fn clear_local_backup_registration(
    holder: Uuid,
    cleanup: bool,
) -> Result<(), FenceError> {
    let config = Config::from_env()?.ok_or(BackupError::Disabled)?;
    S3::new(config)
        .await
        .clear_local_holder(holder, cleanup, None, async {
            tokio::time::sleep(FENCE_WAIT).await
        })
        .await
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    #[test]
    fn local_fencing_requires_the_recorded_time_namespace() {
        let Some(mut process) = local_process() else {
            // This host has no time namespace or cannot identify its procfs.
            return;
        };
        let Some(current) = process.time_namespace else {
            return;
        };
        // Simulate an environment where procfs reports different boot-relative
        // ticks for the same live PID. That must never prove exit.
        process.identity.start_ticks = process.identity.start_ticks.wrapping_add(1);
        for recorded in [None, Some(current.wrapping_add(1))] {
            process.time_namespace = recorded;
            let owner = Owner {
                host_id: "local-test".into(),
                boot_id: crate::machine_boot_id(),
                extra: std::collections::BTreeMap::from([(
                    "process".into(),
                    serde_json::to_value(&process).unwrap(),
                )]),
            };
            assert!(matches!(
                require_local_exit(&owner, None),
                Err(FenceError::Mismatch)
            ));
        }
    }

    use super::*;
    use ring::{
        rand::SystemRandom,
        signature::{Ed25519KeyPair, KeyPair},
    };
    use serde_json::json;

    #[test]
    fn receipts_require_a_current_signature_and_fifteen_minutes_after_a_verified_fence() {
        let key = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
        let key = Ed25519KeyPair::from_pkcs8(key.as_ref()).unwrap();
        let now = pp_vmm::unix_millis().unwrap();
        let boot_id = Uuid::new_v4();
        let mut receipt = json!({
            "version": 2, "bucket": "backup-test", "prefix": "paperplanes/v1/",
            "holder": Uuid::new_v4(), "cleanup": true,
            "owner": {"host_id": "host", "boot_id": boot_id},
            "reference": "fence-test", "proof": {"kind":"terminated"},
            "observed_at_ms": now - 900_000, "waited_until_ms": now,
            "issued_at_ms": now, "expires_at_ms": now + 60_000,
        });
        let public = key.public_key().as_ref();
        let verify = |receipt: &serde_json::Value| {
            let data = serde_json::to_vec(receipt).unwrap();
            Evidence::verify(public, &data, key.sign(&data).as_ref())
        };
        assert!(verify(&receipt).is_ok());
        let data = serde_json::to_vec(&receipt).unwrap();
        let signature = key.sign(&data);
        let mut tampered = data.clone();
        tampered.push(b' ');
        assert!(matches!(
            Evidence::verify(public, &tampered, signature.as_ref()),
            Err(FenceError::Invalid)
        ));
        receipt["proof"] = json!({"kind":"stopped", "unknown":true});
        assert!(matches!(verify(&receipt), Err(FenceError::Invalid)));
        receipt["proof"] = json!({"kind":"running"});
        assert!(matches!(verify(&receipt), Err(FenceError::Invalid)));
        receipt["proof"] = json!({"kind":"boot_ended", "current_boot_id":boot_id});
        assert!(matches!(verify(&receipt), Err(FenceError::Unfenced)));
        receipt["proof"]["current_boot_id"] = json!(Uuid::new_v4());
        assert!(verify(&receipt).is_ok());
        receipt["observed_at_ms"] = json!(now - 899_999);
        assert!(matches!(verify(&receipt), Err(FenceError::Unfenced)));
        receipt["observed_at_ms"] = json!(now - 900_000);
        receipt["owner"]["future_field"] = json!(true);
        assert!(matches!(verify(&receipt), Err(FenceError::Invalid)));
        receipt["owner"]
            .as_object_mut()
            .unwrap()
            .remove("future_field");
        receipt["expires_at_ms"] = json!(now);
        assert!(matches!(verify(&receipt), Err(FenceError::Invalid)));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_local_holder_is_live_only_for_the_exact_boot_namespace_and_start_time() {
        let current = local_process().unwrap();
        let mut owner = Owner {
            host_id: "test-host".into(),
            boot_id: crate::machine_boot_id(),
            extra: [("process".into(), json!(current))].into(),
        };
        if current.time_namespace.is_none() {
            assert!(matches!(
                require_local_exit(&owner, None),
                Err(FenceError::Mismatch)
            ));
            return;
        }
        assert!(matches!(
            require_local_exit(&owner, None),
            Err(FenceError::Unfenced)
        ));
        owner.extra.get_mut("process").unwrap()["start_ticks"] =
            json!(current.identity.start_ticks + 1);
        assert!(require_local_exit(&owner, None).is_ok());
        owner.boot_id = Some(Uuid::new_v4());
        assert!(matches!(
            require_local_exit(&owner, None),
            Err(FenceError::Mismatch)
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn nothing_from_before_a_reboot_of_this_server_is_alive() {
        let owner = |boot_id, machine: Option<String>| Owner {
            host_id: "test-host".into(),
            boot_id,
            extra: machine
                .map(|name| ("machine".into(), json!(name)))
                .into_iter()
                .collect(),
        };
        let former = Some(Uuid::new_v4());
        let enrolled = Some("test-host");
        let clone = owner(former, local_machine());
        assert!(require_local_exit(&clone, enrolled).is_ok());
        for name in [None, Some("another server")] {
            assert!(matches!(
                require_local_exit(&clone, name),
                Err(FenceError::Mismatch)
            ));
        }
        for other in [
            owner(former, Some("another server".into())),
            owner(former, None),
            owner(None, local_machine()),
            // Its process is not known, and it may be this one.
            owner(crate::machine_boot_id(), local_machine()),
        ] {
            assert!(matches!(
                require_local_exit(&other, enrolled),
                Err(FenceError::Mismatch)
            ));
        }
    }

    #[test]
    fn a_server_has_a_name_only_if_its_hardware_has_one() {
        const HARDWARE: &str = "ec2a7c1e-52f4-4c1b-9a51-0d0c6d1f4b7e";
        const SYSTEM: &str = "4d8c0e6ab1f94f0c8a3b5e7d9c2f1a60";
        let name = name_machine(HARDWARE, SYSTEM).unwrap();
        let printed = format!("{}\n", HARDWARE.to_uppercase());
        assert_eq!(
            name_machine(&printed, &format!("{SYSTEM}\n")),
            Some(name.clone())
        );
        let copied = name_machine("ec2b7c1e-52f4-4c1b-9a51-0d0c6d1f4b7e", SYSTEM);
        assert!(copied.is_some_and(|copied| copied != name));
        for hardware in [
            "",
            "Not Specified",
            "00000000-0000-0000-0000-000000000000",
            "FFFFFFFF-FFFF-FFFF-FFFF-FFFFFFFFFFFF",
            "03000200-0400-0500-0006-000700080009",
        ] {
            assert_eq!(name_machine(hardware, SYSTEM), None, "{hardware}");
        }
        assert_eq!(name_machine(HARDWARE, "uninitialized"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn authority_rejects_untrusted_file_permissions_and_symlinks() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("key");
        std::fs::write(&file, [123; 32]).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o664)).unwrap();
        assert_eq!(
            read_authority(&file).unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        if unsafe { libc::geteuid() } == 0 {
            assert_eq!(read_authority(&file).unwrap(), [123; 32]);
        } else {
            assert_eq!(
                read_authority(&file).unwrap_err().kind(),
                std::io::ErrorKind::PermissionDenied
            );
        }
        let link = dir.path().join("link");
        symlink(&file, &link).unwrap();
        assert!(read_authority(&link).is_err());
    }
}
