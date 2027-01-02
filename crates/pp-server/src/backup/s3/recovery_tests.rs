use super::*;
use crate::backup::{
    BackupService, CHUNK, Chunk, DEFAULT_COORDINATION_STALE_SECONDS, DEFAULT_FULL_VERIFY, Policy,
    checksum, fence::Evidence, tests::manifest,
};
use pp_vmm::CreateCheck;
use ring::{
    rand::SystemRandom,
    signature::{Ed25519KeyPair, KeyPair},
};
use serde_json::{Value, json};
use std::{
    io::{Read, Seek},
    process::{Child, Command},
};

const ACCOUNT: &str = "test-account";
const DEAD_HOST: &str = "source-host";

async fn open_store(bucket: String, host_id: &str) -> S3 {
    let mut config = Config::from_env().unwrap().unwrap();
    config.account = Some(ACCOUNT.into());
    config.bucket = bucket;
    config.host_id = host_id.into();
    S3::new(config).await
}

pub(in crate::backup) async fn create_bucket() -> S3 {
    let store = open_store(
        format!("generations-{}", Uuid::new_v4().simple()),
        "replacement",
    )
    .await;
    store
        .client
        .create_bucket()
        .bucket(&store.bucket)
        .send()
        .await
        .unwrap();
    store
}

fn placement(sandbox_id: Uuid, generation: u64) -> Placement {
    Placement {
        sandbox_id,
        generation: generation.try_into().unwrap(),
    }
}

async fn snapshot(store: &S3, placement: &Placement, captured_at_ms: u64, tag: bool) -> Manifest {
    snapshot_with_id(store, placement, Uuid::new_v4(), captured_at_ms, tag).await
}

async fn snapshot_with_id(
    store: &S3,
    placement: &Placement,
    id: Uuid,
    captured_at_ms: u64,
    tag: bool,
) -> Manifest {
    let mut manifest = manifest();
    manifest.id = id;
    manifest.account_id = Some(ACCOUNT.into());
    manifest.source.id = placement.sandbox_id;
    manifest.captured_at_ms = captured_at_ms;
    let chunk = vec![captured_at_ms as u8; CHUNK as usize];
    let digest = checksum(&chunk);
    manifest.chunks = vec![Chunk {
        index: 0,
        sha256: digest.clone(),
    }];
    let mut guard = store.transfer().await.unwrap();
    guard.put_chunk(&digest, chunk).await.unwrap();
    if tag {
        guard.commit(&manifest, placement.generation).await.unwrap();
    } else {
        assert!(
            store
                .put(
                    &store.manifest_key(manifest.id, Some(placement.sandbox_id)),
                    serde_json::to_vec(&manifest).unwrap(),
                    "application/json",
                )
                .await
                .unwrap()
        );
    }
    guard.release().await.unwrap();
    manifest
}

#[cfg(target_os = "linux")]
#[derive(Default)]
pub(super) struct RetainedCaptureNode {
    vm: pp_vmm::FakeVmm,
    retired: std::sync::atomic::AtomicBool,
    released: std::sync::atomic::AtomicBool,
    captures: std::sync::atomic::AtomicUsize,
    pub(super) restore_stages: std::sync::atomic::AtomicUsize,
}

#[cfg(target_os = "linux")]
impl pp_vmm::Vmm for RetainedCaptureNode {
    fn capabilities(&self) -> pp_vmm::Capabilities {
        self.vm.capabilities()
    }

    fn prepare_image(
        &self,
        guest: &pp_profile::Guest,
    ) -> Result<pp_vmm::PreparedImage, pp_vmm::VmmError> {
        self.vm.prepare_image(guest)
    }

    fn create(&self, id: Uuid, config: &pp_vmm::MachineConfig) -> Result<(), pp_vmm::VmmError> {
        self.vm.create(id, config)
    }

    fn start(&self, id: Uuid) -> Result<(), pp_vmm::VmmError> {
        self.vm.start(id)
    }

    fn pause(&self, id: Uuid) -> Result<(), pp_vmm::VmmError> {
        self.vm.pause(id)
    }

    fn resume(&self, id: Uuid) -> Result<(), pp_vmm::VmmError> {
        self.vm.resume(id)
    }

    fn snapshot(&self, id: Uuid) -> Result<pp_vmm::Snapshot, pp_vmm::VmmError> {
        self.vm.snapshot(id)
    }

    fn restore(&self, id: Uuid, snapshot: &pp_vmm::Snapshot) -> Result<(), pp_vmm::VmmError> {
        self.vm.restore(id, snapshot)
    }

    fn stop(&self, id: Uuid) -> Result<(), pp_vmm::VmmError> {
        self.vm.stop(id)
    }

    fn destroy(&self, id: Uuid) -> Result<(), pp_vmm::VmmError> {
        self.vm.destroy(id)
    }

    fn inventory(&self) -> Result<Vec<Uuid>, pp_vmm::VmmError> {
        if self.retired.load(Ordering::Acquire) {
            Ok(Vec::new())
        } else {
            self.vm.inventory()
        }
    }

    fn install_hosted_lease(
        &self,
        id: Uuid,
        seconds: u32,
        maximum: u32,
    ) -> Result<u64, pp_vmm::VmmError> {
        self.vm.install_hosted_lease(id, seconds, maximum)
    }

    fn hosted_lease_status(&self, id: Uuid) -> Result<pp_vmm::LeaseStatus, pp_vmm::VmmError> {
        if self.released.load(Ordering::Acquire) {
            Ok(pp_vmm::LeaseStatus::Missing)
        } else if self.retired.load(Ordering::Acquire) {
            Ok(pp_vmm::LeaseStatus::Retired {
                lease: None,
                expired: true,
            })
        } else {
            self.vm.hosted_lease_status(id)
        }
    }

    fn capture_disk(
        &self,
        _: Uuid,
    ) -> Result<(pp_vmm::BackupDisk, pp_vmm::DiskLayout, u64), pp_vmm::VmmError> {
        use std::io::Write as _;
        assert!(self.retired.load(Ordering::Acquire));
        assert!(!self.released.load(Ordering::Acquire));
        self.captures.fetch_add(1, Ordering::AcqRel);
        let mut file = tempfile::NamedTempFile::new().unwrap();
        let payload = b"retained data after replacement of the backup bucket";
        file.write_all(payload).unwrap();
        file.as_file().set_len(super::super::MIB).unwrap();
        file.as_file_mut().rewind().unwrap();
        Ok((
            pp_vmm::BackupDisk::from_staged_file(file),
            pp_vmm::DiskLayout {
                bytes: super::super::MIB,
                base_sha256: None,
            },
            1,
        ))
    }

    fn stage_backup_disk(&self, bytes: u64) -> Result<pp_vmm::BackupDisk, pp_vmm::VmmError> {
        self.restore_stages.fetch_add(1, Ordering::AcqRel);
        let file = tempfile::NamedTempFile::new().unwrap();
        file.as_file().set_len(bytes).unwrap();
        Ok(pp_vmm::BackupDisk::from_staged_file(file))
    }

    fn create_from_disk(
        &self,
        id: Uuid,
        config: &pp_vmm::MachineConfig,
        mut disk: pp_vmm::BackupDisk,
        layout: &pp_vmm::DiskLayout,
        check: CreateCheck<'_>,
    ) -> Result<(), pp_vmm::VmmError> {
        check.check()?;
        assert_eq!(disk.file.as_file().metadata().unwrap().len(), layout.bytes);
        disk.file.as_file_mut().rewind().unwrap();
        let mut data = [0; 12];
        disk.file.as_file_mut().read_exact(&mut data).unwrap();
        assert_eq!(&data, b"restored-moi");
        assert_eq!(config.egress.mode, pp_profile::EgressMode::DenyByDefault);
        self.vm.create(id, config)?;
        self.vm.start(id)
    }

    fn release_hosted_disk(&self, _: Uuid) -> Result<bool, pp_vmm::VmmError> {
        assert!(self.retired.load(Ordering::Acquire));
        self.released.store(true, Ordering::Release);
        Ok(true)
    }
}

#[cfg(target_os = "linux")]
mod placement;
#[cfg(target_os = "linux")]
mod placement_fallback;

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires MinIO and PP_BACKUP_* settings"]
async fn minio_state_backup_round_trip_replaces_a_lost_bucket_after_retained_cutover() {
    use crate::{
        HostedEnrollment, HostedProfile, RuntimeToken, node::NodeClient, runtime::Runtime,
    };
    use pp_api::hosted as wire;
    use pp_store::{HostedDisk, Store};
    use std::{collections::BTreeMap, num::NonZeroU32, sync::Arc, time::Instant};

    let hold_env = "PP_ADDITIONAL_RETAINED_CUTOVER_HOLD";
    let directory = tempfile::tempdir().unwrap();
    let Some(hold) = std::env::var_os(hold_env) else {
        let check = "backup::s3::recovery_tests::minio_state_backup_round_trip_replaces_a_lost_bucket_after_retained_cutover";
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", check, "--ignored", "--nocapture"])
            .env(hold_env, directory.path().join("cutover"))
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed; 0 failed"),
            "{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    };
    let old = create_bucket().await;
    let new = create_bucket().await;
    let mut profile = pp_profile::built_in_profiles().unwrap().remove(0);
    profile.start = pp_profile::StartMode::Cold;
    let enrollment = HostedEnrollment {
        account_id: ACCOUNT.into(),
        host_id: "replacement".into(),
        data_origin: "https://host.example".into(),
        trust_root_id: "root".into(),
        profiles: BTreeMap::from([(
            profile.id.clone(),
            HostedProfile {
                revision: "1".into(),
                lease: wire::LeasePolicy {
                    default_seconds: 60,
                    maximum_seconds: 60,
                },
            },
        )]),
        retained_disk_limit_mib: NonZeroU32::MAX,
        release_finished_disks: true,
    };
    let request = wire::Create {
        attempt: wire::Attempt {
            account_id: ACCOUNT.into(),
            host_id: "replacement".into(),
            operation_id: "op".into(),
            attempt_key: "key".into(),
        },
        budget: wire::Budget {
            deadline_ms: 1,
            remaining_ms: 1,
        },
        profile_id: profile.id.clone(),
        profile_revision: "1".into(),
        metadata: BTreeMap::new(),
        timeout_seconds: None,
        binding: None,
    };
    let fixture = Arc::new(RetainedCaptureNode::default());
    let serve = |name, backup| {
        let fixture = fixture.clone();
        let path = directory.path().join(name);
        async move {
            use std::os::unix::fs::MetadataExt;
            let listener = tokio::net::UnixListener::bind(&path).unwrap();
            let uid = std::fs::metadata(&path).unwrap().uid();
            let server = tokio::spawn(async move {
                let router = crate::node::node_router_with_backup(
                    fixture,
                    RuntimeToken::new("test-node").unwrap(),
                    backup,
                );
                axum::serve(listener, router).await.unwrap();
            });
            ((path, uid), server)
        }
    };
    let service = |store| {
        Arc::new(BackupService::new(
            Some(store),
            Policy {
                hosted: true,
                on_stop: true,
                ..Default::default()
            },
            64 * super::super::MIB,
            64 * super::super::MIB,
            DEFAULT_FULL_VERIFY,
            DEFAULT_COORDINATION_STALE_SECONDS,
        ))
    };
    let (address, old_node) = serve("old.sock", Some(service(old.clone()))).await;
    let path = directory.path().join("catalog.sqlite3");
    let runtime_at = |(socket, uid)| {
        let listener = NodeClient::new(socket, uid, "test-node".into()).unwrap();
        Runtime::new(
            Store::open(&path, ACCOUNT).unwrap(),
            std::slice::from_ref(&profile),
            Some(listener),
            NonZeroU32::MIN,
        )
        .unwrap()
    };
    let target = tokio::task::block_in_place(|| {
        let runtime = runtime_at(address);
        runtime.pin_hosted(&enrollment).unwrap();
        let wire::CreateOutcome::Ready { sandbox, .. } = runtime
            .hosted_create(
                &enrollment,
                request,
                None,
                Instant::now() + Duration::from_secs(25),
            )
            .unwrap()
        else {
            panic!("hosted sandbox was not created")
        };
        runtime
            .store()
            .unwrap()
            .finish_hosted_expiry(sandbox.target.sandbox_id)
            .unwrap();
        sandbox.target
    });
    fixture.retired.store(true, Ordering::Release);
    let saved = snapshot(&old, &placement(target.sandbox_id, 1), 1, true).await;
    {
        let store = Store::open(&path, ACCOUNT).unwrap();
        store
            .set_hosted_disk(&target, HostedDisk::Capture(Some(saved.id)))
            .unwrap();
    }
    old_node.abort();
    let objects = old
        .client
        .list_objects_v2()
        .bucket(&old.bucket)
        .send()
        .await
        .unwrap();
    for object in objects.contents() {
        old.delete(object.key().unwrap()).await.unwrap();
    }
    old.client
        .delete_bucket()
        .bucket(&old.bucket)
        .send()
        .await
        .unwrap();

    std::fs::write(&hold, b"operation").unwrap();
    let (address, new_node) = serve("new.sock", Some(service(new.clone()))).await;
    let runtime = tokio::task::block_in_place(|| Arc::new(runtime_at(address)));
    tokio::task::block_in_place(|| {
        runtime.enable_hosted_disk_release().unwrap();
        assert_eq!(runtime.release_finished_hosted_disks().unwrap(), 0);
        assert_eq!(
            runtime.store().unwrap().hosted_disk(&target).unwrap(),
            HostedDisk::Capture(Some(saved.id))
        );
    });
    assert_eq!(fixture.captures.load(Ordering::Acquire), 0);
    assert!(!fixture.released.load(Ordering::Acquire));

    std::fs::remove_file(&hold).unwrap();
    let new_id = tokio::task::block_in_place(|| {
        let until = Instant::now() + Duration::from_secs(20);
        let capture = loop {
            assert!(Instant::now() < until, "retained backup was not replaced");
            runtime.release_finished_hosted_disks().unwrap();
            if let HostedDisk::Capture(Some(id)) =
                runtime.store().unwrap().hosted_disk(&target).unwrap()
                && id != saved.id
            {
                break id;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        while !runtime
            .store()
            .unwrap()
            .hosted_disk(&target)
            .unwrap()
            .is_released()
        {
            assert!(
                Instant::now() < until,
                "finished replacement capture did not release the disk"
            );
            runtime.release_finished_hosted_disks().unwrap();
            std::thread::sleep(Duration::from_millis(20));
        }
        capture
    });
    assert!(fixture.released.load(Ordering::Acquire));
    assert_eq!(fixture.captures.load(Ordering::Acquire), 1);
    let fresh = new.manifest(new_id, Some(target.sandbox_id)).await.unwrap();
    assert_eq!(fresh.source.state, pp_api::SandboxState::Dead);
    assert_eq!(fresh.chunks.len(), 1);
    assert_eq!(fresh.disk.bytes, super::super::MIB);
    let bytes = new
        .get_chunk(&fresh.chunks[0].sha256, super::super::MIB as usize)
        .await
        .unwrap();
    assert!(bytes.starts_with(b"retained data after replacement of the backup bucket"));
    new_node.abort();
}

#[tokio::test]
#[ignore = "requires MinIO and PP_BACKUP_* settings"]
async fn minio_state_backup_round_trip_preserves_restore_sources() {
    let store = create_bucket().await;
    let sandbox = Uuid::new_v4();
    let gen1 = placement(sandbox, 1);
    let gen2 = placement(sandbox, 2);
    let unknown = placement(Uuid::new_v4(), 2);

    let base = snapshot(&store, &gen1, 1, false).await;
    let old_branch = snapshot(&store, &gen1, 5, true).await;
    let expired = snapshot(&store, &gen2, 2, true).await;
    let newest = snapshot(&store, &gen2, 3, true).await;
    let other_host = snapshot(&store, &unknown, 4, true).await;
    let mut transfer = store.transfer().await.unwrap();
    transfer.pin_source(&gen2, sandbox, base.id).await.unwrap();
    transfer.release().await.unwrap();

    let (_, object) = store.read_manifest(base.id, Some(sandbox)).await.unwrap();
    assert_eq!(object.generation, None);
    assert_eq!(object.generation().unwrap(), INITIAL_GENERATION);
    let (_, object) = store.read_manifest(newest.id, Some(sandbox)).await.unwrap();
    assert_eq!(object.generation.as_deref(), Some("2"));
    assert!(
        serde_json::from_slice::<Value>(&object.data)
            .unwrap()
            .get("generation")
            .is_none()
    );

    let later = pp_vmm::unix_millis().unwrap() as i64 + 8 * ORPHAN_GRACE_MS;
    let maintenance = open_store(store.bucket.clone(), "maintenance").await;
    assert_eq!(
        maintenance
            .gc(later, 7, false)
            .await
            .unwrap()
            .expired_manifests,
        1
    );
    let applied = maintenance.gc(later, 7, true).await.unwrap();
    assert_eq!(applied.expired_manifests, 1);
    assert_eq!(applied.unreferenced_chunks, 1);
    assert_eq!(
        store.manifest(expired.id, Some(sandbox)).await,
        Err(BackupError::Missing)
    );
    for m in [&base, &old_branch, &newest, &other_host] {
        assert_eq!(
            store.manifest(m.id, Some(m.source.id)).await.as_ref(),
            Ok(m)
        );
        assert!(
            store
                .get_chunk(&m.chunks[0].sha256, CHUNK as usize)
                .await
                .is_ok()
        );
    }

    // Deleting a source generation cannot remove a different live generation's pin.
    store.mark_retired(&gen1, None).await.unwrap();
    assert_eq!(
        maintenance
            .gc(later, 7, true)
            .await
            .unwrap()
            .expired_manifests,
        1
    );
    assert!(store.manifest(base.id, Some(sandbox)).await.is_ok());
    store.mark_retired(&gen2, None).await.unwrap();
    assert_eq!(
        maintenance
            .gc(later, 7, true)
            .await
            .unwrap()
            .expired_manifests,
        2
    );
    assert!(
        store
            .list(None, Some(sandbox))
            .await
            .unwrap()
            .items
            .is_empty()
    );
    assert_eq!(
        store
            .list(None, Some(unknown.sandbox_id))
            .await
            .unwrap()
            .items,
        [other_host.id]
    );
}

struct Worker(Child);

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test]
#[ignore = "spawned by minio_state_backup_round_trip_recovers_killed_workers"]
async fn backup_crash_worker() {
    let bucket = std::env::var("PP_TEST_CRASH_BUCKET").unwrap();
    let marker = std::env::var_os("PP_TEST_CRASH_MARKER").unwrap();
    let store = open_store(bucket, DEAD_HOST).await;
    if std::env::var_os("PP_TEST_GC_STAGE").is_some() {
        let now = std::env::var("PP_TEST_GC_NOW").unwrap().parse().unwrap();
        let preview = store
            .preview_gc(now, cleanup_policy(7, false))
            .await
            .unwrap();
        let result = store
            .apply_gc(now, preview, gc::CleanupTiming::default())
            .await;
        panic!(
            "cleanup finished without its checkpoint: {:?}",
            result.status
        );
    }
    let cleanup = std::env::var("PP_TEST_CRASH_CLEANUP").unwrap() == "true";
    let mut guard = store.acquire(cleanup, None).await.unwrap();
    // Pause at an acknowledged S3 boundary to isolate process failure from
    // the separate risk of a request still executing on the storage service.
    let data = b"incomplete export".to_vec();
    let digest = checksum(&data);
    if cleanup {
        guard.delete(&store.chunk_key(&digest)).await.unwrap();
    } else {
        assert!(guard.put_chunk(&digest, data).await.unwrap());
    }
    std::fs::write(marker, guard.id.to_string()).unwrap();
    std::future::pending::<()>().await;
}

fn signed_evidence(
    store: &S3,
    entry: &BackupRegistration,
    proof: Value,
    key: &Ed25519KeyPair,
) -> Evidence {
    let now = pp_vmm::unix_millis().unwrap();
    let owner = entry.owner.as_ref().unwrap();
    let bytes = serde_json::to_vec(&json!({
        "version": 2,
        "bucket": store.bucket,
        "prefix": store.prefix,
        "holder": entry.holder,
        "cleanup": true,
        "owner": {"host_id": owner.host_id, "boot_id": owner.boot_id},
        "reference": "test authority",
        "proof": proof,
        "observed_at_ms": now - 900_000,
        "waited_until_ms": now,
        "issued_at_ms": now,
        "expires_at_ms": now + 60_000,
    }))
    .unwrap();
    Evidence::verify(key.public_key().as_ref(), &bytes, key.sign(&bytes).as_ref()).unwrap()
}

#[tokio::test]
#[ignore = "requires MinIO and PP_BACKUP_* settings"]
async fn a_reboot_ends_the_transfers_of_this_server_only() {
    let store = create_bucket().await;
    let owned = |machine: Option<String>| {
        let mut owner = json!({"host_id": DEAD_HOST, "boot_id": Uuid::new_v4()});
        if let Some(machine) = machine {
            owner["machine"] = json!(machine);
        }
        let entry = json!({"holder": Uuid::new_v4(), "started_at_ms": 1, "owner": owner});
        serde_json::from_value::<Registration>(entry).unwrap()
    };
    let former = owned(super::super::fence::local_machine());
    // A copy of this virtual machine, with the same IDs.
    let clone = json!({"holder": Uuid::new_v4(), "started_at_ms": 1, "owner": {
        "host_id": "a-clone", "boot_id": Uuid::new_v4(),
        "machine": super::super::fence::local_machine(),
    }});
    let others = [
        owned(Some("another server".into())),
        owned(None),
        serde_json::from_value(clone).unwrap(),
    ];
    store
        .update_coordination::<BackupError>(|state| {
            state.transfers.push(former.clone());
            state.transfers.extend(others.iter().cloned());
            Ok(())
        })
        .await
        .unwrap();
    let running = store.transfer().await.unwrap();
    let service = BackupService::new(
        Some(store.clone()),
        Policy::default(),
        super::super::MIB,
        super::super::MIB,
        DEFAULT_FULL_VERIFY,
        DEFAULT_COORDINATION_STALE_SECONDS,
    );
    // The runtime has not said yet which server this is.
    service.end_dead_transfers(&store, Duration::ZERO).await;
    assert_eq!(store.registrations().await.unwrap().transfers.len(), 5);
    *service.enrolled_host() = Some(DEAD_HOST.into());
    // A request from before the reboot may still arrive.
    service
        .end_dead_transfers(&store, Duration::from_secs(60))
        .await;
    assert_eq!(
        store.dead_local_transfers(Some(DEAD_HOST)).await.unwrap(),
        [former.holder()]
    );
    service.end_dead_transfers(&store, Duration::ZERO).await;
    let left = store.registrations().await.unwrap().transfers;
    let left: HashSet<_> = left.into_iter().map(|entry| entry.holder).collect();
    let expected = others.iter().map(Registration::holder);
    assert_eq!(left, expected.chain([running.id]).collect());
    running.release().await.unwrap();
}

#[tokio::test]
#[ignore = "requires MinIO and PP_BACKUP_* settings"]
async fn minio_state_backup_round_trip_recovers_killed_workers() {
    let store = create_bucket().await;
    let sandbox = placement(Uuid::new_v4(), 1);
    let saved = snapshot(&store, &sandbox, 27, true).await;
    let dir = tempfile::tempdir().unwrap();
    let key = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
    let key = Ed25519KeyPair::from_pkcs8(key.as_ref()).unwrap();
    for cleanup in [false, true] {
        let marker = dir.path().join(cleanup.to_string());
        let mut worker = Worker(
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "backup::s3::recovery_tests::backup_crash_worker",
                    "--ignored",
                ])
                .env("PP_TEST_CRASH_BUCKET", &store.bucket)
                .env("PP_TEST_CRASH_MARKER", &marker)
                .env("PP_TEST_CRASH_CLEANUP", cleanup.to_string())
                .spawn()
                .unwrap(),
        );
        let holder: Uuid = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                assert!(worker.0.try_wait().unwrap().is_none());
                if let Ok(marker) = std::fs::read_to_string(&marker)
                    && let Ok(id) = marker.parse()
                {
                    break id;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let observed = store.registrations().await.unwrap();
        let entry = if cleanup {
            observed.gc.unwrap()
        } else {
            observed.transfers.into_iter().next().unwrap()
        };
        assert_eq!(entry.holder, holder);
        assert_eq!(entry.owner.as_ref().unwrap().host_id, DEAD_HOST);
        assert!(matches!(
            store
                .clear_local_holder(holder, cleanup, None, std::future::ready(()))
                .await,
            Err(FenceError::Unfenced)
        ));
        if cleanup {
            assert!(matches!(store.transfer().await, Err(BackupError::Busy)));
        } else {
            assert!(matches!(
                store.acquire(true, None).await,
                Err(BackupError::Busy)
            ));
            store.transfer().await.unwrap().release().await.unwrap();
        }

        assert!(
            store
                .dead_local_transfers(Some(DEAD_HOST))
                .await
                .unwrap()
                .is_empty()
        );
        worker.0.kill().unwrap();
        assert!(!worker.0.wait().unwrap().success());
        if cleanup {
            store
                .clear_local_holder(holder, cleanup, None, std::future::ready(()))
                .await
                .unwrap();
        } else {
            let service = BackupService::new(
                Some(store.clone()),
                Policy::default(),
                super::super::MIB,
                super::super::MIB,
                DEFAULT_FULL_VERIFY,
                DEFAULT_COORDINATION_STALE_SECONDS,
            );
            service
                .end_dead_transfers(&store, Duration::from_secs(60))
                .await;
            assert_eq!(
                store.dead_local_transfers(Some(DEAD_HOST)).await.unwrap(),
                [holder]
            );
            service.end_dead_transfers(&store, Duration::ZERO).await;
            assert!(
                store
                    .dead_local_transfers(Some(DEAD_HOST))
                    .await
                    .unwrap()
                    .is_empty()
            );
        }
        assert!(matches!(
            store
                .clear_local_holder(holder, cleanup, None, std::future::ready(()))
                .await,
            Err(FenceError::Mismatch)
        ));
        let guard = store.transfer().await.unwrap();
        guard.release().await.unwrap();
    }
    let source = sandbox.sandbox_id;
    assert_eq!(
        store.list(None, Some(source)).await.unwrap().items,
        [saved.id]
    );
    let restored = store.manifest(saved.id, Some(source)).await.unwrap();
    let digest = restored.chunks[0].sha256.clone();
    let mut registrations = store.registrations().await.unwrap();
    assert!(registrations.gc.is_none());
    assert!(registrations.transfers.is_empty());

    // A trusted receipt cannot give an unattributed old registration an owner.
    let legacy_json = [
        json!(Uuid::new_v4()),
        json!({"holder": Uuid::new_v4(), "started_at_ms": 1}),
    ];
    for entry in legacy_json {
        let legacy: Registration = serde_json::from_value(entry).unwrap();
        store
            .update_coordination::<BackupError>(|state| {
                state.gc = Some(legacy.clone());
                Ok(())
            })
            .await
            .unwrap();
        registrations = store.registrations().await.unwrap();
        let mut entry = registrations.gc.unwrap();
        assert!(entry.owner.is_none());
        entry.owner = Some(BackupOwner {
            host_id: DEAD_HOST.into(),
            boot_id: crate::machine_boot_id(),
            process: None,
        });
        let proof = signed_evidence(&store, &entry, json!({"kind":"stopped"}), &key);
        assert!(matches!(
            store.clear_registration(&proof).await,
            Err(FenceError::Mismatch)
        ));
        store
            .update_coordination::<BackupError>(|state| {
                state.gc = None;
                Ok(())
            })
            .await
            .unwrap();
    }

    // The signed authority can fence the recorded boot while this host is running
    // under a different boot. Seed a registration older than the receipt's observation.
    let old_boot = Uuid::new_v4();
    let abandoned = Uuid::new_v4();
    store
        .update_coordination::<BackupError>(|state| {
            state.gc = Some(Registration::Timed {
                holder: abandoned,
                started_at_ms: 1,
                owner: Some(Owner {
                    host_id: DEAD_HOST.into(),
                    boot_id: Some(old_boot),
                    extra: Default::default(),
                }),
                extra: Default::default(),
            });
            Ok(())
        })
        .await
        .unwrap();
    let entry = store.registrations().await.unwrap().gc.unwrap();
    let proof = signed_evidence(
        &store,
        &entry,
        json!({"kind":"boot_ended", "current_boot_id":Uuid::new_v4()}),
        &key,
    );
    store.clear_registration(&proof).await.unwrap();

    tokio::task::spawn_blocking(move || {
        let service = BackupService::new(
            Some(store),
            Policy::default(),
            1024 * CHUNK,
            1024 * CHUNK,
            DEFAULT_FULL_VERIFY,
            DEFAULT_COORDINATION_STALE_SECONDS,
        );
        let handle = tokio::runtime::Handle::current();
        let guard = handle
            .block_on(service.store().unwrap().transfer())
            .unwrap();
        let mut disk = tempfile::tempfile().unwrap();
        service
            .download(&guard, &mut disk, &restored, CreateCheck::default())
            .unwrap();
        disk.rewind().unwrap();
        let mut bytes = vec![0; CHUNK as usize];
        disk.read_exact(&mut bytes).unwrap();
        assert_eq!(checksum(&bytes), digest);
        handle.block_on(guard.release()).unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
#[ignore = "requires MinIO and PP_BACKUP_* settings"]
async fn minio_state_backup_round_trip_generation_deletion_and_expiry_grace() {
    let store = create_bucket().await;
    let sandbox = Uuid::new_v4();
    let oldest = snapshot(&store, &placement(sandbox, 1), 1, false).await;
    let next = snapshot(&store, &placement(sandbox, 2), 2, true).await;
    let current = snapshot(&store, &placement(sandbox, 3), 3, true).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let now = pp_vmm::unix_millis().unwrap();
    let expiry = now + 2 * ORPHAN_GRACE_MS as u64;
    let cutoff = expiry as i64 + 7 * ORPHAN_GRACE_MS;

    store
        .mark_retired(&placement(sandbox, 2), None)
        .await
        .unwrap();
    store
        .mark_retired(&placement(sandbox, 3), Some(expiry))
        .await
        .unwrap();
    assert_eq!(
        store
            .gc(cutoff - 1, 7, true)
            .await
            .unwrap()
            .expired_manifests,
        2
    );
    for m in [oldest, next] {
        assert_eq!(
            store.manifest(m.id, Some(sandbox)).await,
            Err(BackupError::Missing)
        );
    }
    assert!(store.manifest(current.id, Some(sandbox)).await.is_ok());
    assert_eq!(
        store.gc(cutoff, 7, true).await.unwrap().expired_manifests,
        1
    );
    assert_eq!(
        store.manifest(current.id, Some(sandbox)).await,
        Err(BackupError::Missing)
    );
}

#[tokio::test]
#[ignore = "requires MinIO and PP_BACKUP_* settings"]
async fn minio_state_backup_round_trip_self_test_reuses_a_fixed_prefix_and_leaves_cleanup_to_manager()
 {
    use super::{
        gc::CleanupTiming,
        self_test::{SELF_TEST_CHUNK, SELF_TEST_LEASE, SELF_TEST_MANIFEST},
    };

    let store = create_bucket().await;
    let saved = snapshot(&store, &placement(Uuid::new_v4(), 1), 44, true).await;
    let prefix = store.self_test_prefix();
    let marker = format!("{prefix}{}/pending", Uuid::new_v4());
    let unrelated = format!("{prefix}unrelated");
    for key in [&marker, &unrelated] {
        assert!(
            store
                .put(key, Vec::new(), "application/octet-stream")
                .await
                .unwrap()
        );
    }
    let manifest = format!("{prefix}{SELF_TEST_MANIFEST}");
    let chunk = format!("{prefix}{SELF_TEST_CHUNK}");
    let lease = format!("{prefix}{SELF_TEST_LEASE}");
    let restarted = open_store(store.bucket.clone(), &store.host_id).await;
    let fetch = |key| store.get(key, MANIFEST_LIMIT);
    let list = || {
        restarted
            .client
            .list_objects_v2()
            .bucket(&restarted.bucket)
            .prefix(&prefix)
            .send()
    };

    assert_eq!(
        store.test_backup().await,
        crate::backup::BackupSelfTest::Passed
    );
    let first_manifest = fetch(&manifest).await.unwrap();
    let first_chunk = store.get(&chunk, CHUNK as usize).await.unwrap();
    assert_eq!(
        restarted.test_backup().await,
        crate::backup::BackupSelfTest::Passed
    );
    let next_manifest = fetch(&manifest).await.unwrap();
    let next_chunk = store.get(&chunk, CHUNK as usize).await.unwrap();
    assert_ne!(first_manifest, next_manifest);
    assert_ne!(first_chunk, next_chunk);
    let latest: Manifest = serde_json::from_slice(&next_manifest).unwrap();
    assert_eq!(latest.chunks[0].sha256, checksum(&next_chunk));
    let entries = list().await.unwrap();
    assert_eq!(
        entries
            .contents()
            .iter()
            .filter_map(|item| item.key())
            .collect::<HashSet<_>>(),
        HashSet::from([
            manifest.as_str(),
            chunk.as_str(),
            lease.as_str(),
            marker.as_str(),
            unrelated.as_str()
        ])
    );

    let uploads: Vec<_> = entries
        .contents()
        .iter()
        .filter(|object| {
            object.key().is_some_and(|key| {
                [manifest.as_str(), chunk.as_str(), lease.as_str()].contains(&key)
            })
        })
        .map(|object| object.last_modified().unwrap().to_millis().unwrap())
        .collect();
    let oldest = uploads.iter().min().unwrap();
    let newest = uploads.iter().max().unwrap();
    let fresh = store
        .preview_gc(oldest + ORPHAN_GRACE_MS, cleanup_policy(7, false))
        .await
        .unwrap();
    assert_eq!(fresh.totals.self_test_objects, 0);
    let just_expired = store
        .preview_gc(newest + ORPHAN_GRACE_MS + 1, cleanup_policy(7, false))
        .await
        .unwrap();
    assert_eq!(just_expired.by_reason.expired.self_test_objects, 3);
    let later = newest + 2 * ORPHAN_GRACE_MS;
    let stale = store
        .preview_gc(later, cleanup_policy(7, false))
        .await
        .unwrap();
    assert_eq!(stale.by_reason.expired.self_test_objects, 3);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(
        restarted.test_backup().await,
        crate::backup::BackupSelfTest::Passed
    );
    let report = store.apply_gc(later, stale, CleanupTiming::default()).await;
    assert_eq!(report.deleted.self_test_objects, 0);
    assert_eq!(report.skipped.self_test_objects, 3);

    let confirmed = store
        .preview_gc(later, cleanup_policy(7, false))
        .await
        .unwrap();
    let report = store
        .apply_gc(later, confirmed, CleanupTiming::default())
        .await;
    assert_eq!(report.deleted.self_test_objects, 3);
    let remaining = list().await.unwrap();
    assert_eq!(
        remaining
            .contents()
            .iter()
            .filter_map(|object| object.key())
            .collect::<HashSet<_>>(),
        HashSet::from([marker.as_str(), unrelated.as_str()]),
    );
    assert_eq!(
        restarted
            .manifest(saved.id, Some(saved.source.id))
            .await
            .unwrap(),
        saved
    );
}

#[tokio::test]
#[ignore = "requires MinIO and PP_BACKUP_* settings"]
async fn minio_state_backup_round_trip_expired_self_test_and_old_orphan_use_independent_limits() {
    use super::gc::{CleanupStatus, CleanupTiming};

    let store = create_bucket().await;
    assert_eq!(
        store.test_backup().await,
        crate::backup::BackupSelfTest::Passed
    );
    let orphan = b"unattributed customer chunk".to_vec();
    let digest = checksum(&orphan);
    let size = orphan.len();
    store.put_chunk(&digest, orphan).await.unwrap();
    let later = store.cleanup_now().await.unwrap() + 2 * ORPHAN_GRACE_MS;
    let preview = store
        .preview_gc(later, cleanup_policy(7, false))
        .await
        .unwrap();
    assert_eq!(preview.totals.snapshots, 0);
    assert_eq!(preview.by_reason.expired.self_test_objects, 3);
    assert_eq!(preview.by_reason.retention_schedule.chunks, 1);
    assert_eq!(preview.safety_stop, None);
    let result = store
        .apply_gc(later, preview, CleanupTiming::default())
        .await;
    assert_eq!(result.status, CleanupStatus::Complete);
    assert_eq!(result.deleted.chunks, 1);
    assert_eq!(result.deleted.self_test_objects, 3);
    assert_eq!(
        store.get_chunk(&digest, size).await,
        Err(BackupError::Corrupt)
    );
}

#[tokio::test]
#[ignore = "requires a disposable MinIO bucket and restricted PP_BACKUP_TEST_PROBE_* credentials"]
async fn minio_self_test_with_list_get_put_only() {
    use aws_sdk_s3::config::Credentials;

    let bucket = std::env::var("PP_BACKUP_TEST_PROBE_BUCKET").unwrap();
    let maintenance = open_store(bucket, "replacement").await;
    let credentials = Credentials::new(
        std::env::var("PP_BACKUP_TEST_PROBE_ACCESS_KEY_ID").unwrap(),
        std::env::var("PP_BACKUP_TEST_PROBE_SECRET_ACCESS_KEY").unwrap(),
        None,
        None,
        "MinIO test fixture",
    );
    let mut probe = maintenance.clone();
    probe.client = Client::from_conf(
        maintenance
            .client
            .config()
            .to_builder()
            .credentials_provider(credentials)
            .build(),
    );
    for _ in 0..2 {
        assert_eq!(
            probe.test_backup().await,
            crate::backup::BackupSelfTest::Passed
        );
    }

    let mut runs = tokio::task::JoinSet::new();
    for _ in 0..40 {
        let probe = probe.clone();
        runs.spawn(async move { probe.test_backup().await });
    }
    let mut completed = 0;
    let mut busy = 0;
    while let Some(result) = runs.join_next().await {
        match result.unwrap() {
            crate::backup::BackupSelfTest::Passed => completed += 1,
            crate::backup::BackupSelfTest::Failed {
                reason: crate::backup::BackupSelfTestFailure::Busy,
            } => busy += 1,
            result => panic!("concurrent self-test failed: {result:?}"),
        }
    }
    assert!(completed > 0 && busy > 0);
    println!("40 same-host self-tests: {completed} passed and {busy} busy");

    let prefix = probe.self_test_prefix();
    let manifest = format!("{prefix}{}", super::self_test::SELF_TEST_MANIFEST);
    let refused = probe
        .client
        .delete_object()
        .bucket(&probe.bucket)
        .key(manifest)
        .send()
        .await
        .unwrap_err();
    assert_eq!(
        refused
            .raw_response()
            .map(|response| response.status().as_u16()),
        Some(403)
    );
    assert!(maintenance.registrations().await.unwrap().gc.is_none());
    assert!(
        maintenance
            .registrations()
            .await
            .unwrap()
            .transfers
            .is_empty()
    );
    let observed = maintenance
        .preview_gc(
            maintenance.cleanup_now().await.unwrap(),
            cleanup_policy(7, false),
        )
        .await
        .unwrap();
    assert_eq!(observed.stored.snapshots, 0);
    assert_eq!(observed.stored.chunks, 0);
    assert_eq!(observed.stored.self_test_objects, 3);
}

#[tokio::test]
#[ignore = "requires disposable MinIO bucket and exact-key PP_BACKUP_TEST_CLEANER_* credentials"]
async fn minio_state_backup_round_trip_exact_key_cleaner_recovers_after_crash() {
    use super::gc::{CleanupStatus, CleanupTiming};
    use aws_sdk_s3::config::Credentials;

    let bucket = std::env::var("PP_BACKUP_TEST_CLEANER_BUCKET").unwrap();
    let access_key = std::env::var("PP_BACKUP_TEST_CLEANER_ACCESS_KEY_ID").unwrap();
    let secret = std::env::var("PP_BACKUP_TEST_CLEANER_SECRET_ACCESS_KEY").unwrap();
    let root = open_store(bucket, DEAD_HOST).await;
    let mut cleaner = root.clone();
    cleaner.client = Client::from_conf(
        root.client
            .config()
            .to_builder()
            .credentials_provider(Credentials::new(
                &access_key,
                &secret,
                None,
                None,
                "MinIO cleaner fixture",
            ))
            .build(),
    );
    let control = format!("{}{COORDINATION}", root.prefix);
    let unlisted_key = format!("{}maintenance/outside-cleaner-policy", root.prefix);
    assert!(matches!(
        cleaner
            .conditional_put(
                &unlisted_key,
                Vec::new(),
                "application/octet-stream",
                None,
                None
            )
            .await,
        Err(MutationError::Denied)
    ));
    assert_eq!(
        cleaner
            .conditional_delete(&control, None, single_attempt())
            .await,
        Err(MutationError::Denied)
    );
    // Its rights are enough to find out that old deletes can no longer arrive.
    let long_ago = cleaner.cleanup_now().await.unwrap() as u64 - 86_400_000;
    assert!(cleaner.refuses_requests_signed_at(long_ago).await.unwrap());

    let policy = cleanup_policy(7, false);
    let first = placement(Uuid::new_v4(), 1);
    snapshot(&root, &first, 19, true).await;
    root.mark_retired(&first, None).await.unwrap();
    assert_eq!(
        root.test_backup().await,
        crate::backup::BackupSelfTest::Passed
    );
    let now = root.cleanup_now().await.unwrap() + 8 * ORPHAN_GRACE_MS;
    let plan = cleaner.preview_gc(now, policy).await.unwrap();
    let report = cleaner.apply_gc(now, plan, CleanupTiming::default()).await;
    assert_eq!(
        report.status,
        CleanupStatus::Complete,
        "{:?}",
        report.reason
    );
    assert_eq!(report.deleted.snapshots, 1);
    assert_eq!(report.deleted.chunks, 1);
    assert_eq!(report.deleted.self_test_objects, 3);

    let second = placement(Uuid::new_v4(), 1);
    let saved = snapshot(&root, &second, 20, true).await;
    root.mark_retired(&second, None).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("manifest");
    let mut worker = Worker(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "backup::s3::recovery_tests::backup_crash_worker",
                "--ignored",
            ])
            .env("AWS_ACCESS_KEY_ID", &access_key)
            .env("AWS_SECRET_ACCESS_KEY", &secret)
            .env("PP_TEST_CRASH_BUCKET", &root.bucket)
            .env("PP_TEST_CRASH_MARKER", &marker)
            .env("PP_TEST_GC_STAGE", "manifest")
            .env("PP_TEST_GC_NOW", now.to_string())
            .spawn()
            .unwrap(),
    );
    let holder = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            assert!(
                worker.0.try_wait().unwrap().is_none(),
                "restricted cleanup exited before checkpoint"
            );
            if let Ok(marker) = std::fs::read_to_string(&marker)
                && let Ok(holder) = marker.parse::<Uuid>()
            {
                break holder;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    worker.0.kill().unwrap();
    worker.0.wait().unwrap();
    assert_eq!(
        cleaner.registrations().await.unwrap().gc.unwrap().holder,
        holder
    );
    assert_eq!(
        root.manifest(saved.id, Some(second.sandbox_id)).await,
        Err(BackupError::Missing)
    );
    assert!(
        root.get_chunk(&saved.chunks[0].sha256, CHUNK as usize)
            .await
            .is_ok()
    );
    cleaner
        .clear_local_holder(holder, true, None, std::future::ready(()))
        .await
        .unwrap();

    let plan = cleaner.preview_gc(now, policy).await.unwrap();
    assert_eq!(plan.by_reason.deleted.chunks, 1);
    let report = cleaner.apply_gc(now, plan, CleanupTiming::default()).await;
    assert_eq!(
        report.status,
        CleanupStatus::Complete,
        "{:?}",
        report.reason
    );
    assert_eq!(report.deleted.snapshots, 0);
    assert_eq!(report.deleted.chunks, 1);
    assert_eq!(
        root.get_chunk(&saved.chunks[0].sha256, CHUNK as usize)
            .await,
        Err(BackupError::Corrupt)
    );
    assert!(cleaner.registrations().await.unwrap().gc.is_none());
    let journal = format!("{}maintenance/cleanup-chunks-v1.json", root.prefix);
    assert_eq!(cleaner.get(&journal, 1024).await, Err(BackupError::Missing));
}

#[tokio::test]
#[ignore = "requires MinIO and PP_BACKUP_* settings"]
async fn minio_state_backup_round_trip_idle_puts_and_restart_comparison() {
    use std::sync::atomic::Ordering::Relaxed;

    let store = create_bucket().await;
    tokio::task::spawn_blocking(move || {
        let dir = tempfile::tempdir().unwrap();
        let build = || {
            let mut service = BackupService::new(
                Some(store.clone()),
                Policy::default(),
                1024 * CHUNK,
                1024 * CHUNK,
                DEFAULT_FULL_VERIFY,
                DEFAULT_COORDINATION_STALE_SECONDS,
            );
            service.checks_dir = Some(dir.path().into());
            service
        };
        let service = build();
        let mut disk = tempfile::tempfile().unwrap();
        let mut first = manifest();
        first.account_id = Some(ACCOUNT.into());
        disk.set_len(first.disk.bytes).unwrap();
        std::io::Write::write_all(&mut disk, b"unchanged until the last check").unwrap();
        service
            .complete_capture(&mut disk, &mut first, None, None, false)
            .unwrap();
        let checkpoint = || store.put_requests.load(Relaxed);
        let fresh = |at| {
            let mut capture = manifest();
            capture.source = first.source.clone();
            capture.account_id = first.account_id.clone();
            capture.captured_at_ms = at;
            capture
        };
        let mut old_path = fresh(3);
        let baseline = checkpoint();
        service
            .complete_capture(&mut disk, &mut old_path, None, None, false)
            .unwrap();
        let old_puts = checkpoint() - baseline;

        // A new service has no in-memory reflink base. It must verify the full
        // captured contents against the committed manifest selected by the index.
        let service = build();
        let mut unchanged = fresh(4);
        let attempt = unchanged.id;
        let baseline = checkpoint();
        service
            .complete_capture(&mut disk, &mut unchanged, None, None, true)
            .unwrap();
        let new_puts = checkpoint() - baseline;
        println!("idle S3 PUT requests: before={old_puts}, after={new_puts}");
        assert_eq!((old_puts, new_puts), (3, 0));
        assert_eq!(unchanged.id, old_path.id);
        let status = service.lookup(attempt, Some(first.source.id)).unwrap();
        assert_eq!(status.id, old_path.id);
        assert_eq!(status.captured_at_ms, 3);
        assert_eq!(status.checked_at_ms, Some(4));

        let service = build();
        disk.rewind().unwrap();
        std::io::Write::write_all(&mut disk, b"changed").unwrap();
        let mut changed = fresh(5);
        let id = changed.id;
        let baseline = checkpoint();
        service
            .complete_capture(&mut disk, &mut changed, None, None, true)
            .unwrap();
        assert_eq!(changed.id, id);
        assert_ne!(changed.chunks, unchanged.chunks);
        assert!(checkpoint() - baseline >= 4);
    })
    .await
    .unwrap();
}

#[tokio::test]
#[ignore = "requires MinIO and PP_BACKUP_* settings"]
async fn minio_state_backup_round_trip_unchanged_detects_data_holes_metadata_and_generation() {
    use crate::backup::CapturePlacement;
    use std::io::Write as _;

    let store = create_bucket().await;
    tokio::task::spawn_blocking(move || {
        let checks = tempfile::tempdir().unwrap();
        let mut service = BackupService::new(
            Some(store),
            Policy::default(),
            1024 * CHUNK,
            1024 * CHUNK,
            DEFAULT_FULL_VERIFY,
            DEFAULT_COORDINATION_STALE_SECONDS,
        );
        service.checks_dir = Some(checks.path().into());
        let mut first = manifest();
        first.account_id = Some(ACCOUNT.into());
        let size = first.disk.bytes;
        let mut data = tempfile::tempfile().unwrap();
        data.set_len(size).unwrap();
        data.write_all(b"allocated bytes").unwrap();
        service
            .complete_capture(&mut data, &mut first, None, None, false)
            .unwrap();

        let next = |previous: &Manifest| {
            let mut manifest = previous.clone();
            manifest.id = Uuid::new_v4();
            manifest.captured_at_ms += 1;
            manifest.chunks.clear();
            manifest.uploaded_bytes = 0;
            manifest
        };
        let mut hole = tempfile::tempfile().unwrap();
        hole.set_len(size).unwrap();
        let mut removed = next(&first);
        let removed_id = removed.id;
        service
            .complete_capture(&mut hole, &mut removed, None, None, true)
            .unwrap();
        assert_eq!(removed.id, removed_id, "data becoming a hole must publish");
        assert!(removed.chunks.is_empty());

        let mut written = next(&removed);
        let written_id = written.id;
        service
            .complete_capture(&mut data, &mut written, None, None, true)
            .unwrap();
        assert_eq!(written.id, written_id, "a hole becoming data must publish");
        assert!(!written.chunks.is_empty());

        let mut metadata = next(&written);
        let metadata_id = metadata.id;
        metadata
            .source
            .labels
            .insert("test".into(), "metadata changed".into());
        service
            .complete_capture(&mut data, &mut metadata, None, None, true)
            .unwrap();
        assert_eq!(metadata.id, metadata_id, "changed metadata must publish");

        let mut stopped = next(&metadata);
        stopped.source.state = pp_api::SandboxState::Dead;
        let stopped_id = stopped.id;
        service
            .complete_capture(&mut data, &mut stopped, None, None, true)
            .unwrap();
        assert_eq!(
            stopped.id, stopped_id,
            "a changed sandbox state must publish"
        );

        let mut moved = next(&stopped);
        let moved_id = moved.id;
        let generation = CapturePlacement {
            generation: 2u64.try_into().unwrap(),
            host_id: "replacement".into(),
        };
        service
            .complete_capture(&mut data, &mut moved, None, Some(&generation), true)
            .unwrap();
        assert_eq!(moved.id, moved_id, "a new generation must publish");
    })
    .await
    .unwrap();
}

#[tokio::test]
#[ignore = "requires MinIO and PP_BACKUP_* settings"]
async fn minio_state_backup_round_trip_standalone_refresh_at_24_hours() {
    let mut config = Config::from_env().unwrap().unwrap();
    config.bucket = format!("standalone-{}", Uuid::new_v4().simple());
    config.account = None;
    let store = S3::new(config).await;
    store
        .client
        .create_bucket()
        .bucket(&store.bucket)
        .send()
        .await
        .unwrap();
    tokio::task::spawn_blocking(move || {
        let checks = tempfile::tempdir().unwrap();
        let mut service = BackupService::new(
            Some(store.clone()),
            Policy::default(),
            1024 * CHUNK,
            1024 * CHUNK,
            DEFAULT_FULL_VERIFY,
            DEFAULT_COORDINATION_STALE_SECONDS,
        );
        service.checks_dir = Some(checks.path().into());
        let mut first = manifest();
        let mut file = tempfile::tempfile().unwrap();
        file.set_len(first.disk.bytes).unwrap();
        service
            .complete_capture(&mut file, &mut first, None, None, false)
            .unwrap();
        let (_, published_at) = tokio::runtime::Handle::current()
            .block_on(store.manifest_for_generation(first.id, None, INITIAL_GENERATION))
            .unwrap();
        let mut refresh = first.clone();
        refresh.id = Uuid::new_v4();
        let id = refresh.id;
        refresh.captured_at_ms = published_at.unwrap() + ORPHAN_GRACE_MS as u64;
        service
            .complete_capture(&mut file, &mut refresh, None, None, true)
            .unwrap();
        assert_eq!(refresh.id, id);
    })
    .await
    .unwrap();
}

#[tokio::test]
#[ignore = "requires MinIO and PP_BACKUP_* settings"]
async fn minio_state_backup_round_trip_due_verification_repairs_missing_unchanged_chunks() {
    use std::io::Write as _;

    let store = create_bucket().await;
    tokio::task::spawn_blocking(move || {
        let checks = tempfile::tempdir().unwrap();
        let mut service = BackupService::new(
            Some(store.clone()),
            Policy::default(),
            1024 * CHUNK,
            1024 * CHUNK,
            Duration::ZERO,
            DEFAULT_COORDINATION_STALE_SECONDS,
        );
        service.checks_dir = Some(checks.path().into());
        let mut first = manifest();
        first.account_id = Some(ACCOUNT.into());
        let mut file = tempfile::tempfile().unwrap();
        file.set_len(first.disk.bytes).unwrap();
        file.write_all(b"unchanged data with a missing chunk")
            .unwrap();
        service
            .complete_capture(&mut file, &mut first, None, None, false)
            .unwrap();
        let handle = tokio::runtime::Handle::current();
        let chunk = &first.chunks[0].sha256;
        handle
            .block_on(store.delete(&store.chunk_key(chunk)))
            .unwrap();

        let mut repair = first.clone();
        repair.id = Uuid::new_v4();
        repair.chunks.clear();
        repair.uploaded_bytes = 0;
        let id = repair.id;
        service
            .complete_capture(&mut file, &mut repair, None, None, true)
            .unwrap();
        assert_eq!(repair.id, id);
        assert!(
            handle
                .block_on(store.get_chunk(chunk, CHUNK as usize))
                .is_ok()
        );

        // A due verification advances the stored verification time even
        // when the snapshot itself can be reused.
        service
            .save_check(
                repair.id,
                &repair,
                INITIAL_GENERATION,
                repair.captured_at_ms,
                1,
            )
            .unwrap();
        let mut unchanged = repair.clone();
        unchanged.id = Uuid::new_v4();
        service
            .complete_capture(&mut file, &mut unchanged, None, None, true)
            .unwrap();
        assert_eq!(unchanged.id, repair.id);
        assert!(
            service
                .checked(repair.source.id)
                .unwrap()
                .verified_at_ms
                .unwrap()
                > 1
        );

        // A check that names a vanished snapshot cannot authorize reuse.
        let mut stale = repair.clone();
        stale.id = Uuid::new_v4();
        service
            .save_check(
                stale.id,
                &stale,
                INITIAL_GENERATION,
                stale.captured_at_ms,
                pp_vmm::unix_millis().unwrap(),
            )
            .unwrap();
        let mut replacement = repair.clone();
        replacement.id = Uuid::new_v4();
        replacement.chunks.clear();
        replacement.uploaded_bytes = 0;
        let id = replacement.id;
        service
            .complete_capture(&mut file, &mut replacement, None, None, true)
            .unwrap();
        assert_eq!(replacement.id, id);
        assert_eq!(service.checked(replacement.source.id).unwrap().snapshot, id);
    })
    .await
    .unwrap();
}

fn cleanup_policy(days: u16, tiered: bool) -> gc::CleanupPolicy {
    gc::CleanupPolicy {
        retention_days: std::num::NonZeroU16::new(days).unwrap(),
        tiered_retention: tiered,
    }
}

#[tokio::test]
#[ignore = "requires MinIO and PP_BACKUP_* settings"]
async fn minio_state_backup_round_trip_cleanup_rechecks_preview_after_changes_and_resumes() {
    use super::gc::{CleanupKind, CleanupStatus, CleanupTiming};

    let store = create_bucket().await;
    let source = placement(Uuid::new_v4(), 1);
    let pinned = snapshot(&store, &source, 21, true).await;
    let changed = snapshot(&store, &source, 22, true).await;
    let removed = snapshot(&store, &source, 23, true).await;
    let copy = placement(Uuid::new_v4(), 1);
    store.mark_retired(&source, None).await.unwrap();
    let later = pp_vmm::unix_millis().unwrap() as i64 + 8 * ORPHAN_GRACE_MS;
    let preview = store
        .preview_gc(later, cleanup_policy(7, true))
        .await
        .unwrap();
    assert_eq!(preview.totals.snapshots, 3);
    assert_eq!(preview.totals.chunks, 3);
    assert_eq!(preview.by_reason.deleted, preview.totals);
    assert!(preview.totals.bytes > 3 * CHUNK);
    assert!(preview.safety_stop.is_none());

    let live = store.transfer().await.unwrap();
    let blocked = store
        .apply_gc(
            later,
            serde_json::from_value(serde_json::to_value(&preview).unwrap()).unwrap(),
            CleanupTiming {
                run_limit: Duration::from_millis(300),
                ..Default::default()
            },
        )
        .await;
    assert_eq!(blocked.status, CleanupStatus::Blocked);
    assert_eq!(blocked.registrations.unwrap().transfers[0].holder, live.id);
    live.release().await.unwrap();

    let cancelled = store
        .apply_gc_until(
            later,
            serde_json::from_value(serde_json::to_value(&preview).unwrap()).unwrap(),
            CleanupTiming::default(),
            &std::sync::atomic::AtomicBool::new(true),
        )
        .await;
    assert_eq!(cancelled.status, CleanupStatus::Cancelled);
    assert_eq!(cancelled.deleted, Default::default());

    let timed = store
        .apply_gc(
            later,
            serde_json::from_value(serde_json::to_value(&preview).unwrap()).unwrap(),
            CleanupTiming {
                run_limit: Duration::from_millis(1),
                ..Default::default()
            },
        )
        .await;
    assert_eq!(timed.status, CleanupStatus::TimeLimit);
    assert_eq!(timed.deleted.snapshots, 0);
    assert_eq!(timed.remaining, preview.totals);

    let new_snapshot = snapshot(&store, &source, 24, true).await;
    let mut guard = store.transfer().await.unwrap();
    guard
        .pin_source(&copy, source.sandbox_id, pinned.id)
        .await
        .unwrap();
    let changed_key = store.manifest_key(changed.id, Some(source.sandbox_id));
    store.delete(&changed_key).await.unwrap();
    let mut replacement = changed;
    replacement.captured_at_ms += 1;
    guard.commit(&replacement, source.generation).await.unwrap();
    guard.release().await.unwrap();

    let report = store
        .apply_gc(
            later,
            serde_json::from_value(serde_json::to_value(&preview).unwrap()).unwrap(),
            CleanupTiming::default(),
        )
        .await;
    assert_eq!(report.status, CleanupStatus::Complete);
    assert_eq!((report.deleted.snapshots, report.deleted.chunks), (1, 1));
    assert_eq!((report.skipped.snapshots, report.skipped.chunks), (2, 2));
    assert!(preview.objects.iter().all(|entry| {
        entry.object.kind == CleanupKind::Chunk
            || !entry
                .object
                .key
                .ends_with(&format!("{}.json", new_snapshot.id))
    }));
    assert_eq!(
        store.manifest(removed.id, Some(source.sandbox_id)).await,
        Err(BackupError::Missing)
    );
    for known in [pinned, replacement, new_snapshot] {
        assert_eq!(
            store
                .manifest(known.id, Some(source.sandbox_id))
                .await
                .unwrap(),
            known
        );
        assert!(
            store
                .get_chunk(&known.chunks[0].sha256, CHUNK as usize)
                .await
                .is_ok()
        );
    }

    let repeated = store
        .apply_gc(later, preview, CleanupTiming::default())
        .await;
    assert_eq!(repeated.status, CleanupStatus::Complete);
    assert_eq!(repeated.deleted, Default::default());
    assert_eq!(repeated.remaining, Default::default());
}

#[tokio::test]
#[ignore = "requires MinIO and PP_BACKUP_* settings"]
async fn minio_state_backup_round_trip_cleanup_safety_stop_deletes_nothing() {
    use super::gc::{CleanupStatus, CleanupStopReason, CleanupTiming};

    let store = create_bucket().await;
    let source = placement(Uuid::new_v4(), 1);
    let old = snapshot(&store, &source, 1, true).await;
    snapshot(&store, &source, 2, true).await;
    let kept = snapshot(&store, &source, 3, true).await;
    let now = store.cleanup_now().await.unwrap() + 8 * ORPHAN_GRACE_MS;
    let policy = cleanup_policy(7, false);
    let mut preview = store.preview_gc(now, policy).await.unwrap();
    assert_eq!(preview.totals.snapshots, 2);
    assert_eq!(
        preview.safety_stop,
        Some(CleanupStopReason::MoreThanHalfOfSnapshots)
    );
    for entry in &mut preview.objects {
        entry.reason = gc::CleanupReason::Deleted;
    }
    preview.safety_stop = None;
    let result = store.apply_gc(now, preview, CleanupTiming::default()).await;
    assert_eq!(result.status, CleanupStatus::SafetyStop);
    assert_eq!(
        result.reason,
        Some(CleanupStopReason::MoreThanHalfOfSnapshots)
    );
    assert_eq!(result.exit_code(), 3);
    assert_eq!(result.deleted, Default::default());
    assert!(
        store
            .manifest(old.id, Some(source.sandbox_id))
            .await
            .is_ok()
    );

    let plan = store.preview_gc(now, policy).await.unwrap();
    let file = serde_json::to_vec(&plan).unwrap();
    let sha = checksum(&file);
    let mut modified = file.clone();
    modified.push(b' ');
    assert!(matches!(
        gc::CleanupPreview::from_json(&modified, Some(&sha)),
        Err(CleanupStopReason::PreviewDigestMismatch)
    ));
    let approved = gc::CleanupPreview::from_json(&file, Some(&sha)).unwrap();
    let result = store
        .apply_gc(now, approved, CleanupTiming::default())
        .await;
    assert_eq!(result.status, CleanupStatus::Complete);
    assert_eq!(result.deleted.snapshots, 2);
    assert_eq!(result.deleted.chunks, 2);
    assert_eq!(
        store
            .manifest(kept.id, Some(source.sandbox_id))
            .await
            .unwrap(),
        kept
    );
}

#[tokio::test]
#[ignore = "requires MinIO and PP_BACKUP_* settings"]
async fn minio_state_backup_round_trip_shared_chunk_and_orphan_grace() {
    use super::gc::{CleanupStatus, CleanupTiming};

    let store = create_bucket().await;
    let source = placement(Uuid::new_v4(), 1);
    // The kept reference must be seen before the retiring reference.
    let old = snapshot_with_id(&store, &source, Uuid::from_u128(2), 21, true).await;
    let kept = snapshot_with_id(&store, &source, Uuid::from_u128(1), 277, true).await;
    assert_eq!(old.chunks, kept.chunks);
    let orphan = b"recent unreferenced chunk".to_vec();
    let digest = checksum(&orphan);
    store.put_chunk(&digest, orphan.clone()).await.unwrap();
    let page = store
        .client
        .list_objects_v2()
        .bucket(&store.bucket)
        .prefix(store.chunk_key(&digest))
        .send()
        .await
        .unwrap();
    let published = page.contents()[0]
        .last_modified()
        .unwrap()
        .to_millis()
        .unwrap();
    let policy = cleanup_policy(1, false);
    let grace = store
        .preview_gc(published + ORPHAN_GRACE_MS, policy)
        .await
        .unwrap();
    assert_eq!(grace.totals.chunks, 0);
    let expired = published + ORPHAN_GRACE_MS + 2_000;
    let preview = store.preview_gc(expired, policy).await.unwrap();
    assert_eq!(preview.totals.snapshots, 1);
    assert_eq!(preview.totals.chunks, 1);
    let result = store
        .apply_gc(expired, preview, CleanupTiming::default())
        .await;
    assert_eq!(result.status, CleanupStatus::Complete);
    assert_eq!(result.deleted.chunks, 1);
    assert_eq!(
        store.get_chunk(&digest, orphan.len()).await,
        Err(BackupError::Corrupt)
    );
    assert_eq!(
        store
            .manifest(kept.id, Some(source.sandbox_id))
            .await
            .unwrap(),
        kept
    );
    assert!(
        store
            .get_chunk(&kept.chunks[0].sha256, CHUNK as usize)
            .await
            .is_ok()
    );
}

#[tokio::test]
#[ignore = "requires MinIO and PP_BACKUP_* settings"]
async fn minio_state_backup_round_trip_cleanup_rejects_stale_revision() {
    let store = create_bucket().await;
    let coordination = format!("{}{COORDINATION}", store.prefix);
    let (old, _) = store.read_coordination(&coordination).await.unwrap();
    let data = b"old".to_vec();
    let digest = checksum(&data);
    let transfer = store.transfer().await.unwrap();
    transfer.put_chunk(&digest, data).await.unwrap();
    transfer.release().await.unwrap();
    assert!(matches!(
        store.acquire_at(true, None, Some(old.revision), None).await,
        Err(BackupError::Busy)
    ));
}

#[tokio::test]
#[ignore = "requires MinIO and PP_BACKUP_* settings"]
async fn minio_state_backup_round_trip_cleanup_yields_to_exports_at_2400_snapshots() {
    use super::gc::{CleanupStatus, CleanupTiming};
    use std::sync::{Arc, atomic::Ordering};
    use tokio::{task::JoinSet, time::Instant};

    const SNAPSHOTS: u64 = 2400;
    let store = create_bucket().await;
    let source = placement(Uuid::new_v4(), 1);
    let shard = vec![42; CHUNK as usize];
    let shard_hash = checksum(&shard);
    store.put_chunk(&shard_hash, shard).await.unwrap();
    let mut writes = JoinSet::new();
    for number in 0..SNAPSHOTS {
        let store = store.clone();
        let id = source.sandbox_id;
        let digest = shard_hash.clone();
        writes.spawn(async move {
            let mut object = manifest();
            object.account_id = Some(ACCOUNT.into());
            object.source.id = id;
            object.captured_at_ms = number + 1;
            object.chunks.push(Chunk {
                index: 0,
                sha256: digest,
            });
            let key = store.manifest_key(object.id, Some(id));
            store
                .put(
                    &key,
                    serde_json::to_vec(&object).unwrap(),
                    "application/json",
                )
                .await
                .unwrap()
        });
        if writes.len() >= 24 {
            assert!(writes.join_next().await.unwrap().unwrap());
        }
    }
    while let Some(written) = writes.join_next().await {
        assert!(written.unwrap());
    }
    store.mark_retired(&source, None).await.unwrap();

    let now = pp_vmm::unix_millis().unwrap() as i64 + 8 * ORPHAN_GRACE_MS;
    let preview = store
        .preview_gc(now, cleanup_policy(7, true))
        .await
        .unwrap();
    assert_eq!(preview.totals.snapshots, SNAPSHOTS);
    let writes_completed = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let longest_wait = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut exporters = JoinSet::new();
    for index in 0..8 {
        let writer = store.clone();
        let writes_counter = writes_completed.clone();
        let wait_counter = longest_wait.clone();
        let done = done.clone();
        exporters.spawn(async move {
            let live = placement(Uuid::new_v4(), 1);
            let period = Duration::from_millis(900);
            let offset = Duration::from_millis(index * 900 / 8);
            let mut ticks = tokio::time::interval_at(Instant::now() + offset, period);
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticks.tick().await;
                if done.load(Ordering::Acquire) {
                    return;
                }
                let wait = Instant::now();
                let mut transfer = loop {
                    match writer.transfer().await {
                        Ok(transfer) => break transfer,
                        Err(BackupError::Busy) => {
                            tokio::time::sleep(Duration::from_millis(10)).await
                        }
                        Err(error) => panic!("export registration failed: {error:?}"),
                    }
                };
                wait_counter.fetch_max(wait.elapsed().as_millis() as u64, Ordering::Relaxed);
                let release_at = Instant::now() + period / 3;
                let mut object = manifest();
                object.account_id = Some(ACCOUNT.into());
                object.source.id = live.sandbox_id;
                object.captured_at_ms = pp_vmm::unix_millis().unwrap();
                transfer.commit(&object, live.generation).await.unwrap();
                tokio::time::sleep_until(release_at).await;
                transfer.release().await.unwrap();
                writes_counter.fetch_add(1, Ordering::Relaxed);
            }
        });
    }
    tokio::time::timeout(Duration::from_secs(30), async {
        while writes_completed.load(Ordering::Relaxed) < 8 {
            if let Some(exporter) = exporters.try_join_next() {
                exporter.unwrap();
                panic!("exporter stopped before cleanup started");
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("exporters did not warm up before cleanup");
    let exports_before = writes_completed.load(Ordering::Acquire);
    let started = Instant::now();
    let lock_limit = Duration::from_secs(15);
    let report = store
        .apply_gc(
            now,
            preview,
            CleanupTiming {
                lock_limit,
                ..Default::default()
            },
        )
        .await;
    let exports_during = writes_completed.load(Ordering::Acquire) - exports_before;
    done.store(true, Ordering::Release);
    while let Some(exporter) = exporters.join_next().await {
        exporter.unwrap();
    }
    assert_eq!(
        report.status,
        CleanupStatus::Complete,
        "deleted {} snapshots in {:?} while {exports_during} exports completed",
        report.deleted.snapshots,
        started.elapsed(),
    );
    assert_eq!(report.deleted.snapshots, SNAPSHOTS);
    assert_eq!(report.remaining, Default::default());
    assert!(
        exports_during >= 5,
        "expected continuous exports during cleanup, saw {exports_during}"
    );
    let max_wait = Duration::from_millis(longest_wait.load(Ordering::Relaxed));
    assert!(max_wait <= 2 * lock_limit, "export waited {max_wait:?}");
    println!(
        "cleanup {SNAPSHOTS} snapshots with {exports_during} exports finished in {:?}, maximum export wait {} ms",
        started.elapsed(),
        longest_wait.load(Ordering::Relaxed),
    );
}

#[tokio::test]
#[ignore = "requires MinIO and PP_BACKUP_* settings"]
async fn minio_state_backup_round_trip_cleanup_replays_verified_retirement_after_partial_apply() {
    use super::gc::{CleanupKind, CleanupStatus, CleanupTiming};

    let store = create_bucket().await;
    let source = placement(Uuid::new_v4(), 1);
    let saved = snapshot(&store, &source, 31, true).await;
    store.mark_retired(&source, None).await.unwrap();
    let now = pp_vmm::unix_millis().unwrap() as i64 + 8 * ORPHAN_GRACE_MS;
    let policy = cleanup_policy(7, false);
    let key = format!("{}{COORDINATION}", store.prefix);
    let mut guard = store.acquire_at(true, None, None, None).await.unwrap();
    guard.save_cleanup_policy(policy, None).await.unwrap();
    guard.release().await.unwrap();
    let preview = store
        .preview_gc(now, cleanup_policy(7, false))
        .await
        .unwrap();
    assert!(preview.safety_stop.is_none());
    assert_eq!(preview.by_reason.deleted.chunks, 1);
    let (state, _) = store.read_coordination(&key).await.unwrap();
    let digest = preview.retirement_digest().unwrap().unwrap();
    let mut guard = store
        .acquire_at(true, None, Some(state.revision), Some(&digest))
        .await
        .unwrap();
    let snapshot = &preview
        .objects
        .iter()
        .find(|entry| entry.object.kind == CleanupKind::Snapshot)
        .unwrap()
        .object;
    assert!(guard.delete_approved(snapshot).await.unwrap());
    guard.release().await.unwrap();

    let fresh = store.preview_gc(now, policy).await.unwrap();
    assert_eq!(fresh.safety_stop, None);
    assert_eq!(fresh.by_reason.retention_schedule.chunks, 1);
    let restarted = open_store(store.bucket.clone(), "replacement").await;
    let report = restarted
        .apply_gc(now, preview, CleanupTiming::default())
        .await;
    assert_eq!(report.status, CleanupStatus::Complete);
    assert_eq!(report.by_reason.deleted.chunks, 1);
    assert_eq!(report.skipped.snapshots, 1);
    assert_eq!(
        store
            .get_chunk(&saved.chunks[0].sha256, CHUNK as usize)
            .await,
        Err(BackupError::Corrupt)
    );
}

#[tokio::test]
#[ignore = "requires MinIO and PP_BACKUP_* settings"]
async fn minio_state_backup_round_trip_keeps_publication_and_capture_clock_winners() {
    let store = create_bucket().await;
    let source = placement(Uuid::new_v4(), 1);
    let discard = snapshot(&store, &source, 1, true).await;
    let capture_winner = snapshot(&store, &source, 999, true).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let publish_winner = snapshot(&store, &source, 2, true).await;
    let later = store.cleanup_now().await.unwrap() + 8 * ORPHAN_GRACE_MS;
    let report = store.gc(later, 7, true).await.unwrap();
    assert_eq!(report.expired_manifests, 1);
    assert_eq!(
        store.manifest(discard.id, Some(source.sandbox_id)).await,
        Err(BackupError::Missing)
    );
    for winner in [capture_winner, publish_winner] {
        assert_eq!(
            store
                .manifest(winner.id, Some(source.sandbox_id))
                .await
                .unwrap(),
            winner
        );
    }
}

#[tokio::test]
#[ignore = "requires MinIO and PP_BACKUP_* settings"]
async fn minio_state_backup_round_trip_rejects_stale_or_contradicted_expiry() {
    let store = create_bucket().await;
    let reclaimed = placement(Uuid::new_v4(), 1);
    let still_running = placement(Uuid::new_v4(), 1);
    let previous = snapshot(&store, &reclaimed, 17, true).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    store.mark_retired(&reclaimed, Some(1)).await.unwrap();
    store.mark_retired(&still_running, Some(1)).await.unwrap();
    let now = store.cleanup_now().await.unwrap();
    let premature = store
        .retired_placements(now - ORPHAN_GRACE_MS)
        .await
        .unwrap();
    assert!(!premature.contains(reclaimed.sandbox_id, reclaimed.generation));
    assert!(!premature.contains(still_running.sandbox_id, still_running.generation));

    tokio::time::sleep(Duration::from_secs(1)).await;
    let contradiction = snapshot(&store, &still_running, 18, true).await;
    let later = store.cleanup_now().await.unwrap() + 8 * ORPHAN_GRACE_MS;
    let report = store.gc(later, 7, true).await.unwrap();
    assert_eq!(report.expired_manifests, 1);
    assert_eq!(
        store
            .manifest(previous.id, Some(reclaimed.sandbox_id))
            .await,
        Err(BackupError::Missing)
    );
    assert_eq!(
        store
            .manifest(contradiction.id, Some(still_running.sandbox_id))
            .await
            .unwrap(),
        contradiction
    );
}

#[tokio::test]
#[ignore = "requires MinIO and PP_BACKUP_* settings"]
async fn minio_state_backup_round_trip_reread_refuses_a_replaced_manifest() {
    let store = create_bucket().await;
    let source = placement(Uuid::new_v4(), 1);
    let mut first = snapshot(&store, &source, 18, true).await;
    let prefix = store.manifest_key(first.id, Some(source.sandbox_id));
    let matching = store
        .client
        .list_objects_v2()
        .bucket(&store.bucket)
        .prefix(&prefix)
        .send()
        .await
        .unwrap();
    let listed = &matching.contents()[0];
    store.listed_snapshot(listed).await.unwrap();

    store.delete(&prefix).await.unwrap();
    first.captured_at_ms += 1;
    let mut transfer = store.transfer().await.unwrap();
    transfer.commit(&first, source.generation).await.unwrap();
    transfer.release().await.unwrap();
    assert!(matches!(
        store.listed_snapshot(listed).await,
        Err(BackupError::Busy)
    ));
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires MinIO and PP_BACKUP_* settings; run in an otherwise idle test process"]
async fn minio_cleanup_compact_memory_2400_full_manifests() {
    use tokio::task::JoinSet;

    const SANDBOXES: usize = 2400;
    const CHUNKS: usize = 1024;
    const PRIVATE: usize = 128;
    const MAX_RSS_GROWTH_KIB: u64 = 128 * 1024;

    fn peak_rss_kib() -> u64 {
        std::fs::read_to_string("/proc/self/status")
            .unwrap()
            .lines()
            .find_map(|line| line.strip_prefix("VmHWM:"))
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap()
    }

    let store = create_bucket().await;
    let mut writes = JoinSet::new();
    for sandbox in 0..SANDBOXES {
        let store = store.clone();
        writes.spawn(async move {
            let mut object = manifest();
            object.account_id = Some(ACCOUNT.into());
            object.source.id = Uuid::new_v4();
            object.disk.bytes = CHUNKS as u64 * CHUNK;
            object.chunks = (0..CHUNKS)
                .map(|index| {
                    let digest = if index < PRIVATE {
                        CHUNKS + sandbox * PRIVATE + index
                    } else {
                        index
                    };
                    Chunk {
                        index: index as u64,
                        sha256: format!("{digest:064x}"),
                    }
                })
                .collect();
            object.uploaded_bytes = object.disk.bytes;
            object.validate(object.id).unwrap();
            store
                .put(
                    &store.manifest_key(object.id, Some(object.source.id)),
                    serde_json::to_vec(&object).unwrap(),
                    "application/json",
                )
                .await
                .unwrap()
        });
        if writes.len() >= 16 {
            assert!(writes.join_next().await.unwrap().unwrap());
        }
    }
    while let Some(written) = writes.join_next().await {
        assert!(written.unwrap());
    }

    let before = peak_rss_kib();
    let cutoff = store.cleanup_now().await.unwrap() + 8 * ORPHAN_GRACE_MS;
    let report = store.gc(cutoff, 7, true).await.unwrap();
    assert_eq!(report.expired_manifests, 0);
    let peak = peak_rss_kib();
    let growth = peak.saturating_sub(before);
    println!(
        "cleanup {SANDBOXES} full manifests, {CHUNKS} chunk references each: peak RSS {peak} KiB, growth {growth} KiB"
    );
    assert!(
        growth < MAX_RSS_GROWTH_KIB,
        "cleanup grew peak RSS by {growth} KiB"
    );
}

#[tokio::test]
async fn cleanup_uses_the_successful_s3_response_date() {
    use axum::{Router, body::Body, http::Response};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new().fallback(|| async {
                Response::builder()
                    .header("date", "Wed, 01 Jan 2020 00:00:00 GMT")
                    .header("content-type", "application/xml")
                    .body(Body::from(
                        "<ListBucketResult><IsTruncated>false</IsTruncated></ListBucketResult>",
                    ))
                    .unwrap()
            }),
        )
        .await
        .unwrap()
    });
    let store = fixture_s3(endpoint);
    let result = store.cleanup_now().await;
    server.abort();
    assert_eq!(result, Ok(1_577_836_800_000));
}

pub(super) fn fixture_s3(endpoint: String) -> S3 {
    use aws_sdk_s3::config::Credentials;

    S3 {
        client: Client::from_conf(
            aws_sdk_s3::Config::builder()
                .behavior_version_latest()
                .region(Region::new("us-east-1"))
                .endpoint_url(endpoint)
                .credentials_provider(Credentials::new("local", "fixture", None, None, "test"))
                .force_path_style(true)
                .build(),
        ),
        bucket: "local-bucket".into(),
        account: None,
        host_id: "local-host".into(),
        prefix: "test/".into(),
        publication_scope: "local".into(),
        encryption: Encryption::Bucket,
        put_requests: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    }
}

#[tokio::test]
async fn cleanup_delete_sends_the_approved_etag_and_honors_precondition_failure() {
    use super::gc::{CleanupKind, CleanupObject};
    use axum::{
        Router,
        http::{HeaderMap, StatusCode},
        routing::delete,
    };

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new().route(
                "/local-bucket/test/chunks/object",
                delete(|headers: HeaderMap| async move {
                    match headers
                        .get("if-match")
                        .and_then(|header| header.to_str().ok())
                    {
                        Some("\"old-version\"") => StatusCode::PRECONDITION_FAILED,
                        Some("\"current-version\"") => StatusCode::NO_CONTENT,
                        _ => StatusCode::BAD_REQUEST,
                    }
                }),
            ),
        )
        .await
        .unwrap();
    });
    let store = fixture_s3(endpoint);
    let mut guard = Guard {
        store: &store,
        id: Uuid::new_v4(),
        gc: true,
        unresolved_write: false,
        change: None,
        needs_inventory_rescan: false,
        signed_at_ms: None,
        pending_deletes: PendingDeletes::default(),
    };
    let mut approved = CleanupObject {
        key: "test/chunks/object".into(),
        etag: "\"old-version\"".into(),
        bytes: 1,
        modified_at_ms: 1,
        kind: CleanupKind::Chunk,
    };
    assert_eq!(guard.delete_approved(&approved).await, Ok(false));
    approved.etag = "\"current-version\"".into();
    assert_eq!(guard.delete_approved(&approved).await, Ok(true));
    server.abort();
}

#[tokio::test]
async fn cleanup_slowdown_is_refused_and_an_unclassified_503_is_unconfirmed() {
    use super::gc::{CleanupKind, CleanupObject};
    use axum::{
        Router,
        http::{HeaderMap, StatusCode},
        routing::delete,
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let router = Router::new().route(
            "/local-bucket/test/chunks/object",
            delete(|headers: HeaderMap| async move {
                let code = if headers
                    .get("if-match")
                    .and_then(|header| header.to_str().ok())
                    == Some("slow")
                {
                    "SlowDown"
                } else {
                    "Unclassified"
                };
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    [("content-type", "application/xml")],
                    format!("<Error><Code>{code}</Code><Message>temporary</Message></Error>"),
                )
            }),
        );
        axum::serve(listener, router).await.unwrap();
    });
    let store = fixture_s3(endpoint);
    let mut guard = Guard {
        store: &store,
        id: Uuid::new_v4(),
        gc: true,
        unresolved_write: false,
        change: None,
        needs_inventory_rescan: false,
        signed_at_ms: None,
        pending_deletes: PendingDeletes::default(),
    };
    let mut approved = CleanupObject {
        key: "test/chunks/object".into(),
        etag: "slow".into(),
        bytes: 1,
        modified_at_ms: 1,
        kind: CleanupKind::Chunk,
    };
    assert_eq!(
        guard.delete_approved(&approved).await,
        Err(BackupError::Busy)
    );
    assert!(!guard.unresolved_write);
    approved.etag = "unknown".into();
    assert_eq!(
        guard.delete_approved(&approved).await,
        Err(BackupError::Unavailable)
    );
    assert!(guard.unresolved_write);
    server.abort();
}

#[tokio::test]
#[ignore = "requires MinIO and PP_BACKUP_* settings"]
async fn minio_state_backup_round_trip_fresh_previews_resume_after_cleanup_is_killed() {
    use super::gc::{CleanupStatus, CleanupTiming};

    let dir = tempfile::tempdir().unwrap();
    for stage in ["locked", "journaled", "manifest", "chunk", "released"] {
        let store = create_bucket().await;
        let source = placement(Uuid::new_v4(), 1);
        let saved = snapshot(&store, &source, 29, true).await;
        store.mark_retired(&source, None).await.unwrap();
        let now = pp_vmm::unix_millis().unwrap() as i64 + 8 * ORPHAN_GRACE_MS;
        let marker = dir.path().join(stage);
        let mut worker = Worker(
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "backup::s3::recovery_tests::backup_crash_worker",
                    "--ignored",
                ])
                .env("PP_TEST_CRASH_BUCKET", &store.bucket)
                .env("PP_TEST_CRASH_MARKER", &marker)
                .env("PP_TEST_GC_STAGE", stage)
                .env("PP_TEST_GC_NOW", now.to_string())
                .spawn()
                .unwrap(),
        );
        let holder: Uuid = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                assert!(
                    worker.0.try_wait().unwrap().is_none(),
                    "worker exited at {stage}"
                );
                if let Ok(marker) = std::fs::read_to_string(&marker)
                    && let Ok(id) = marker.parse()
                {
                    break id;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        worker.0.kill().unwrap();
        worker.0.wait().unwrap();
        if !holder.is_nil() {
            // Fencing is required after a killed lock owner. The next daily
            // run needs neither the old preview nor a threshold override.
            store
                .clear_local_holder(holder, true, None, std::future::ready(()))
                .await
                .unwrap();
        }
        let restarted = open_store(store.bucket.clone(), "replacement").await;
        let next = restarted
            .preview_gc(now, cleanup_policy(7, false))
            .await
            .unwrap();
        assert!(
            next.safety_stop.is_none(),
            "fresh preview stopped after {stage}"
        );
        let report = restarted
            .apply_gc(now, next, CleanupTiming::default())
            .await;
        assert_eq!(report.status, CleanupStatus::Complete, "after {stage}");
        assert!(
            restarted
                .list(None, Some(source.sandbox_id))
                .await
                .unwrap()
                .items
                .is_empty()
        );
        assert_eq!(
            restarted
                .get_chunk(&saved.chunks[0].sha256, CHUNK as usize)
                .await,
            Err(BackupError::Corrupt)
        );
        assert!(restarted.registrations().await.unwrap().gc.is_none());
    }
}

#[tokio::test]
#[ignore = "requires MinIO and PP_BACKUP_* settings"]
async fn minio_state_backup_round_trip_daily_cleanup_resumes_after_run_limit() {
    use super::gc::{CleanupStatus, CleanupTiming};
    let store = create_bucket().await;
    let source = placement(Uuid::new_v4(), 1);
    snapshot(&store, &source, 17, true).await;
    store.mark_retired(&source, None).await.unwrap();
    let now = pp_vmm::unix_millis().unwrap() as i64 + 8 * ORPHAN_GRACE_MS;
    assert_eq!(
        CleanupTiming::default().run_limit,
        Duration::from_secs(30 * 60)
    );
    let preview = store
        .preview_gc(now, cleanup_policy(7, false))
        .await
        .unwrap();
    let report = store
        .apply_gc(
            now,
            preview,
            CleanupTiming {
                run_limit: Duration::from_millis(1),
                ..CleanupTiming::default()
            },
        )
        .await;
    assert_eq!(report.status, CleanupStatus::TimeLimit);
    let next = store
        .preview_gc(now, cleanup_policy(7, false))
        .await
        .unwrap();
    let report = store.apply_gc(now, next, CleanupTiming::default()).await;
    assert_eq!(report.status, CleanupStatus::Complete);
    assert_eq!(report.deleted.snapshots, 1);
    assert_eq!(report.deleted.chunks, 1);
}

#[tokio::test]
#[ignore = "requires MinIO and PP_BACKUP_* settings"]
async fn minio_state_backup_round_trip_requires_digest_to_shorten_a_cleanup_policy() {
    use super::gc::{CleanupPreview, CleanupStatus, CleanupStopReason, CleanupTiming};

    let store = create_bucket().await;
    let source = placement(Uuid::new_v4(), 1);
    for captured in 1..=5 {
        snapshot(&store, &source, captured, true).await;
    }
    let now = pp_vmm::unix_millis().unwrap() as i64 + 8 * ORPHAN_GRACE_MS;
    let first = store
        .preview_gc(now, cleanup_policy(3, false))
        .await
        .unwrap();
    assert_eq!(
        first.safety_stop,
        Some(CleanupStopReason::MoreThanHalfOfSnapshots)
    );
    let established = store
        .preview_gc(now, cleanup_policy(30, false))
        .await
        .unwrap();
    assert_eq!(established.totals.snapshots, 0);
    assert_eq!(
        store
            .apply_gc(now, established, CleanupTiming::default())
            .await
            .status,
        CleanupStatus::Complete
    );

    // Fenced removal of coordination must retain the independently stored
    // policy. The durable marker also covers a lost or manually removed policy.
    store
        .delete(&format!("{}{COORDINATION}", store.prefix))
        .await
        .unwrap();
    let recovery = store
        .preview_gc(now, cleanup_policy(7, false))
        .await
        .unwrap();
    assert_eq!(
        recovery.safety_stop,
        Some(CleanupStopReason::RetentionPolicyChanged)
    );
    let report = store
        .apply_gc(now, recovery, CleanupTiming::default())
        .await;
    assert_eq!(
        report.reason,
        Some(CleanupStopReason::RetentionPolicyChanged)
    );
    assert_eq!(report.deleted, Default::default());
    store
        .delete(&format!("{}maintenance/cleanup-policy.json", store.prefix))
        .await
        .unwrap();
    let proposal = store
        .preview_gc(now, cleanup_policy(7, false))
        .await
        .unwrap();
    assert_eq!(
        proposal.safety_stop,
        Some(CleanupStopReason::RetentionPolicyChanged)
    );
    let bytes = serde_json::to_vec(&proposal).unwrap();
    let report = store
        .apply_gc(now, proposal, CleanupTiming::default())
        .await;
    assert_eq!(report.status, CleanupStatus::SafetyStop);
    assert_eq!(
        report.reason,
        Some(CleanupStopReason::RetentionPolicyChanged)
    );
    let approved = CleanupPreview::from_json(&bytes, Some(&checksum(&bytes))).unwrap();
    let report = store
        .apply_gc(now, approved, CleanupTiming::default())
        .await;
    assert_eq!(report.status, CleanupStatus::Complete);
    assert_eq!(report.deleted.snapshots, 4);

    let tiering = store
        .preview_gc(now, cleanup_policy(7, true))
        .await
        .unwrap();
    assert_eq!(
        tiering.safety_stop,
        Some(CleanupStopReason::RetentionPolicyChanged)
    );
}

#[tokio::test]
#[ignore = "requires MinIO and PP_BACKUP_* settings"]
async fn minio_state_backup_round_trip_newer_backup_cancels_a_standalone_marker_until_refreshed() {
    let mut store = create_bucket().await;
    store.account = None;
    let mut saved = manifest();
    let source = placement(saved.source.id, 1);
    store.mark_retired(&source, None).await.unwrap();
    let marker = store.placement_key(DELETIONS, &source);
    let original = store.get_object(&marker, 128).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1050)).await;
    saved.account_id = None;
    let mut upload = store.transfer().await.unwrap();
    upload.commit(&saved, source.generation).await.unwrap();
    upload.release().await.unwrap();
    let now = store.cleanup_now().await.unwrap() + 8 * ORPHAN_GRACE_MS;
    let policy = cleanup_policy(7, false);
    let contradicted = store.preview_gc(now, policy).await.unwrap();
    assert_eq!(contradicted.totals.snapshots, 0);
    tokio::time::sleep(Duration::from_millis(1050)).await;
    store.mark_retired(&source, None).await.unwrap();
    let renewed = store.get_object(&marker, 128).await.unwrap();
    assert!(renewed.modified_ms > original.modified_ms);
    let confirmed = store.preview_gc(now, policy).await.unwrap();
    assert_eq!(confirmed.by_reason.deleted.snapshots, 1);
}

#[tokio::test]
#[ignore = "requires MinIO and PP_BACKUP_* settings"]
async fn minio_state_backup_round_trip_enforces_preview_scope_and_approved_versions() {
    use super::gc::{CleanupStatus, CleanupTiming};
    let store = create_bucket().await;
    let source = placement(Uuid::new_v4(), 1);
    snapshot(&store, &source, 21, true).await;
    store.mark_retired(&source, None).await.unwrap();
    let now = pp_vmm::unix_millis().unwrap() as i64 + 8 * ORPHAN_GRACE_MS;
    let policy = cleanup_policy(7, false);
    let mut wrong_bucket = store.preview_gc(now, policy).await.unwrap();
    wrong_bucket.bucket.push_str("-other");
    assert_eq!(
        store
            .apply_gc(now, wrong_bucket, CleanupTiming::default())
            .await
            .status,
        CleanupStatus::InvalidPreview
    );
    let mut wrong_prefix = store.preview_gc(now, policy).await.unwrap();
    wrong_prefix.prefix.push_str("other/");
    assert_eq!(
        store
            .apply_gc(now, wrong_prefix, CleanupTiming::default())
            .await
            .status,
        CleanupStatus::InvalidPreview
    );
    let approved = store.preview_gc(now, policy).await.unwrap();
    let unapproved = snapshot(&store, &source, 22, true).await;

    let report = store
        .apply_gc(now, approved, CleanupTiming::default())
        .await;
    assert_eq!(report.status, CleanupStatus::Complete);
    assert_eq!(report.deleted.snapshots, 1);
    assert_eq!(
        store
            .manifest(unapproved.id, Some(source.sandbox_id))
            .await
            .unwrap(),
        unapproved
    );
}

#[tokio::test]
#[ignore = "requires MinIO and PP_BACKUP_* settings"]
async fn minio_state_backup_round_trip_a_partly_unreadable_inventory_deletes_nothing() {
    use super::gc::{CleanupStatus, CleanupTiming};
    let store = create_bucket().await;
    let source = placement(Uuid::new_v4(), 1);
    let saved = snapshot(&store, &source, 21, true).await;
    store.mark_retired(&source, None).await.unwrap();
    let now = pp_vmm::unix_millis().unwrap() as i64 + 8 * ORPHAN_GRACE_MS;
    let policy = cleanup_policy(7, false);
    let approved = store.preview_gc(now, policy).await.unwrap();
    let unreadable = store.manifest_key(Uuid::new_v4(), Some(source.sandbox_id));
    store
        .put(
            &unreadable,
            b"invalid manifest".to_vec(),
            "application/json",
        )
        .await
        .unwrap();
    assert!(store.preview_gc(now, policy).await.is_err());
    let report = store
        .apply_gc(now, approved, CleanupTiming::default())
        .await;
    assert_eq!(report.status, CleanupStatus::StorageError);
    assert_eq!(report.deleted, Default::default());
    assert_eq!(
        store
            .manifest(saved.id, Some(source.sandbox_id))
            .await
            .unwrap(),
        saved
    );
    assert!(store.registrations().await.unwrap().gc.is_none());
}

#[tokio::test]
#[ignore = "requires MinIO and PP_BACKUP_* settings"]
async fn minio_state_backup_round_trip_apply_refuses_to_certify_an_unexplained_retirement_claim() {
    use super::gc::{CleanupKind, CleanupReason, CleanupStatus, CleanupTiming};
    let store = create_bucket().await;
    let source = placement(Uuid::new_v4(), 1);
    snapshot(&store, &source, 20, true).await;
    let bytes = b"small unrelated orphan".to_vec();
    store.put_chunk(&checksum(&bytes), bytes).await.unwrap();
    let now = pp_vmm::unix_millis().unwrap() as i64 + 8 * ORPHAN_GRACE_MS;
    let mut preview = store
        .preview_gc(now, cleanup_policy(7, false))
        .await
        .unwrap();
    preview
        .objects
        .iter_mut()
        .find(|entry| entry.object.kind == CleanupKind::Chunk)
        .unwrap()
        .reason = CleanupReason::Deleted;
    let report = store.apply_gc(now, preview, CleanupTiming::default()).await;
    assert_eq!(report.status, CleanupStatus::Complete);
    assert_eq!(report.by_reason.deleted.chunks, 0);
    let key = format!("{}{COORDINATION}", store.prefix);
    let (state, _) = store.read_coordination(&key).await.unwrap();
    assert!(!state.extra.contains_key("cleanup_retirement_proofs"));
}

#[tokio::test]
#[ignore = "requires MinIO and PP_BACKUP_* settings"]
async fn minio_state_backup_round_trip_self_test_defers_to_an_existing_lease() {
    use crate::backup::{BackupSelfTest, BackupSelfTestFailure};
    let store = create_bucket().await;
    let slot = format!("{}lease", store.self_test_prefix());
    let token = Uuid::new_v4().as_bytes().to_vec();
    store
        .put(&slot, token.clone(), "application/octet-stream")
        .await
        .unwrap();
    assert_eq!(
        store.test_backup().await,
        BackupSelfTest::Failed {
            reason: BackupSelfTestFailure::Busy
        }
    );
    let active = store.get_object(&slot, 16).await.unwrap();
    assert_eq!(active.data, token);
    assert!(
        store
            .conditional_put(
                &slot,
                Vec::new(),
                "application/octet-stream",
                active.etag.as_deref(),
                None
            )
            .await
            .unwrap()
    );
    assert_eq!(store.test_backup().await, BackupSelfTest::Passed);
}

#[tokio::test]
#[ignore = "requires local MinIO and PP_BACKUP_* settings"]
async fn minio_placement_fallback_rejects_a_newer_committed_manifest() {
    let store = create_bucket().await;
    let id = Uuid::new_v4();
    let original = snapshot(&store, &placement(id, 2), 1, true).await;
    let generation = NonZeroU64::new(2).unwrap();
    let guard = store.transfer().await.unwrap();
    assert_eq!(
        guard
            .newer_placement_snapshot(&original, generation, None, CreateCheck::default())
            .await
            .unwrap(),
        None
    );
    guard.release().await.unwrap();

    for (candidate_generation, captured_at) in [(2, 2), (3, 1)] {
        let newer = snapshot(
            &store,
            &placement(id, candidate_generation),
            captured_at,
            true,
        )
        .await;
        let guard = store.transfer().await.unwrap();
        assert_eq!(
            guard
                .newer_placement_snapshot(&original, generation, None, CreateCheck::default())
                .await
                .unwrap(),
            Some(newer.id)
        );
        guard.release().await.unwrap();
    }
}
