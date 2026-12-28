use super::*;
use crate::{HostedEnrollment, HostedProfile, RuntimeToken, node::NodeClient, runtime::Runtime};
use pp_api::{hosted as wire, placement as order};
use pp_store::Store;
use pp_vmm::{FakeVmm, LeaseStatus, Vmm, VmmError};
use std::{
    collections::BTreeMap,
    num::NonZeroU32,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize},
    },
    time::Instant,
};

#[derive(Default)]
struct RvVmm {
    vm: FakeVmm,
    live: AtomicBool,
    boots: AtomicUsize,
}
impl Vmm for RvVmm {
    fn capabilities(&self) -> pp_vmm::Capabilities {
        self.vm.capabilities()
    }
    fn prepare_image(&self, g: &pp_profile::Guest) -> Result<pp_vmm::PreparedImage, VmmError> {
        self.vm.prepare_image(g)
    }
    fn create(&self, id: Uuid, c: &pp_vmm::MachineConfig) -> Result<(), VmmError> {
        self.vm.create(id, c)
    }
    fn start(&self, id: Uuid) -> Result<(), VmmError> {
        self.vm.start(id)
    }
    fn pause(&self, id: Uuid) -> Result<(), VmmError> {
        self.vm.pause(id)
    }
    fn resume(&self, id: Uuid) -> Result<(), VmmError> {
        self.vm.resume(id)
    }
    fn snapshot(&self, id: Uuid) -> Result<pp_vmm::Snapshot, VmmError> {
        self.vm.snapshot(id)
    }
    fn restore(&self, id: Uuid, s: &pp_vmm::Snapshot) -> Result<(), VmmError> {
        self.vm.restore(id, s)
    }
    fn stop(&self, id: Uuid) -> Result<(), VmmError> {
        self.vm.stop(id)
    }
    fn destroy(&self, id: Uuid) -> Result<(), VmmError> {
        self.vm.destroy(id)
    }
    fn inventory(&self) -> Result<Vec<Uuid>, VmmError> {
        self.vm.inventory()
    }
    fn hosted_lease_status(&self, _: Uuid) -> Result<LeaseStatus, VmmError> {
        Ok(if self.live.load(Ordering::SeqCst) {
            LeaseStatus::Live
        } else {
            LeaseStatus::Missing
        })
    }
    fn confirm_hosted_disk_missing(&self, _: Uuid) -> Result<bool, VmmError> {
        Ok(!self.live.load(Ordering::SeqCst))
    }
    fn placement_boot_id(&self) -> Option<Uuid> {
        crate::machine_boot_id()
    }
    fn prepare_placement(
        &self,
        _: Uuid,
        _: pp_vmm::PlacementLease,
        _: bool,
    ) -> Result<pp_vmm::PlacementPreparation, VmmError> {
        Ok(pp_vmm::PlacementPreparation::New)
    }
    fn retry_placement(&self, _: Uuid, _: u64) -> Result<(), VmmError> {
        Ok(())
    }
    fn finish_placement(&self, _: Uuid, _: bool) -> Result<u64, VmmError> {
        Ok(crate::runtime::now_ms().unwrap())
    }
    fn stage_backup_disk(&self, bytes: u64) -> Result<pp_vmm::BackupDisk, VmmError> {
        let file = tempfile::NamedTempFile::new().unwrap();
        file.as_file().set_len(bytes).unwrap();
        Ok(pp_vmm::BackupDisk::from_staged_file(file))
    }
    fn boot_placement_disk(
        &self,
        _: Uuid,
        _: &pp_vmm::MachineConfig,
        _: pp_vmm::BackupDisk,
        _: &pp_vmm::DiskLayout,
        _: pp_vmm::PlacementLease,
        _: CreateCheck<'_>,
    ) -> Result<(), VmmError> {
        self.boots.fetch_add(1, Ordering::SeqCst);
        self.live.store(true, Ordering::SeqCst);
        Ok(())
    }
}

struct Host {
    runtime: Arc<Runtime>,
    vmm: Arc<RvVmm>,
    enrollment: Arc<HostedEnrollment>,
    profile: String,
    _dir: tempfile::TempDir,
}

async fn host(store: &S3) -> Host {
    use std::os::unix::fs::MetadataExt;
    let dir = tempfile::tempdir().unwrap();
    let vmm = Arc::new(RvVmm::default());
    let service = Arc::new(BackupService::new(
        Some(store.clone()),
        Policy::default(),
        500 * crate::backup::MIB,
        500 * crate::backup::MIB,
        DEFAULT_FULL_VERIFY,
        DEFAULT_COORDINATION_STALE_SECONDS,
    ));
    let path = dir.path().join("node.sock");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let uid = std::fs::metadata(&path).unwrap().uid();
    let router = crate::node::node_router_with_backup(
        vmm.clone(),
        RuntimeToken::new("node").unwrap(),
        Some(service.clone()),
    );
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let mut profile = pp_profile::built_in_profiles().unwrap().remove(0);
    profile.resources.disk_mb =
        NonZeroU32::new((manifest().disk.bytes / crate::backup::MIB) as u32).unwrap();
    profile.start = pp_profile::StartMode::Cold;
    let name = profile.id.clone();
    let (runtime, enrollment) = tokio::task::spawn_blocking(move || {
        let id = profile.id.clone();
        let runtime = Runtime::new(
            Store::in_memory("local").unwrap(),
            &[profile],
            Some(NodeClient::new(path, uid, "node".into()).unwrap()),
            NonZeroU32::new(4).unwrap(),
        )
        .unwrap();
        let enrollment = HostedEnrollment {
            account_id: ACCOUNT.into(),
            host_id: "replacement".into(),
            data_origin: "https://host.example".into(),
            trust_root_id: "root".into(),
            profiles: BTreeMap::from([(
                id,
                HostedProfile {
                    revision: "rev-1".into(),
                    lease: wire::LeasePolicy {
                        default_seconds: 120,
                        maximum_seconds: 300,
                    },
                },
            )]),
            retained_disk_limit_mib: NonZeroU32::MAX,
            release_finished_disks: false,
        };
        runtime.pin_hosted(&enrollment).unwrap();
        (Arc::new(runtime), Arc::new(enrollment))
    })
    .await
    .unwrap();
    Host {
        runtime,
        vmm,
        enrollment,
        profile: name,
        _dir: dir,
    }
}

fn target(id: Uuid, generation: u64, host: &str) -> wire::Target {
    wire::Target {
        account_id: ACCOUNT.into(),
        host_id: host.into(),
        sandbox_id: id,
        generation,
    }
}
fn fence() -> order::Fence {
    order::Fence::InstanceTerminated {
        evidence_id: "fixture-termination".into(),
    }
}

/// chain = (generation, host, snapshot it was actually started from)
async fn place(
    h: &Host,
    id: Uuid,
    generation: u64,
    previous_host: &str,
    source: (&Manifest, u64),
    chain: Option<Vec<(u64, &str, order::Origin)>>,
) -> Result<wire::CreateOutcome, String> {
    let now = crate::runtime::now_ms().unwrap();
    let ts = crate::runtime::hosted::from_ms;
    let claims = order::Claims {
        iss: "x".into(),
        aud: order::AUDIENCE.into(),
        iat: now / 1000,
        exp: now / 1000 + 100,
        target: target(id, generation, "replacement"),
        boot_id: crate::machine_boot_id().unwrap(),
        order: order::Place {
            operation_id: format!("op-{generation}"),
            profile_id: h.profile.clone(),
            profile_revision: "rev-1".into(),
            source: order::Source::Snapshot {
                snapshot_id: source.0.id,
                generation: source.1,
            },
            predecessor: target(id, generation - 1, previous_host),
            fence: fence(),
            fallback: chain.map(|items| order::SnapshotFallback {
                latest_confirmed_snapshot_id: source.0.id,
                snapshot_release: order::SnapshotRelease {
                    target: target(
                        id,
                        source.1,
                        if source.1 == 2 {
                            "other-host"
                        } else {
                            "snapshot-host"
                        },
                    ),
                    fence: fence(),
                },
                superseded: items
                    .into_iter()
                    .map(|(g, host, from)| order::SupersededSource {
                        target: target(id, g, host),
                        started_from: from,
                        fence: fence(),
                    })
                    .collect(),
            }),
            revision_floor: 5,
            lease_expires_at: ts(now / 60_000 * 60_000 + 180_000).unwrap(),
            lease_maximum_at: ts(now / 60_000 * 60_000 + 200_000).unwrap(),
            metadata: BTreeMap::new(),
            binding: None,
        },
    };
    let (runtime, enrollment) = (h.runtime.clone(), h.enrollment.clone());
    tokio::task::spawn_blocking(move || {
        runtime
            .place(
                &enrollment,
                claims,
                wire::Budget {
                    deadline_ms: now + 30_000,
                    remaining_ms: 30_000,
                },
                Instant::now() + Duration::from_secs(30),
            )
            .map_err(|error| format!("{error:?}"))
    })
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a local MinIO fixture"]
async fn failed_placements_can_use_a_newer_source_with_truthful_provenance() {
    let store = create_bucket().await;
    let id = Uuid::new_v4();
    let first = snapshot(&store, &placement(id, 1), 10, true).await;
    let newer = snapshot(&store, &placement(id, 2), 20, true).await;
    let h = host(&store).await;
    let first_origin = order::Origin::Snapshot {
        snapshot_id: first.id,
    };
    let newer_origin = order::Origin::Snapshot {
        snapshot_id: newer.id,
    };
    let refused = place(
        &h,
        id,
        3,
        "other-host",
        (&first, 1),
        Some(vec![(2, "other-host", first_origin)]),
    )
    .await
    .unwrap();
    assert!(matches!(refused, wire::CreateOutcome::Failed { reason, .. }
        if reason == format!("newer_snapshot:{}", newer.id)));
    assert_eq!(h.vmm.boots.load(Ordering::SeqCst), 0);
    let false_origin = place(
        &h,
        id,
        4,
        "replacement",
        (&newer, 2),
        Some(vec![(3, "replacement", newer_origin)]),
    )
    .await;
    assert!(false_origin.is_err(), "{false_origin:?}");
    assert_eq!(h.vmm.boots.load(Ordering::SeqCst), 0);
    let honest = place(
        &h,
        id,
        4,
        "replacement",
        (&newer, 2),
        Some(vec![(3, "replacement", first_origin)]),
    )
    .await
    .unwrap();
    assert!(
        matches!(honest, wire::CreateOutcome::Ready { .. }),
        "{honest:?}"
    );
    assert_eq!(h.vmm.boots.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a local MinIO fixture"]
async fn missing_snapshot_can_fall_back_to_the_latest_existing_snapshot() {
    let store = create_bucket().await;
    let id = Uuid::new_v4();
    let existing = snapshot(&store, &placement(id, 1), 10, true).await;
    let gone = manifest();
    let h = host(&store).await;
    let refused = place(&h, id, 2, "source", (&gone, 1), None).await.unwrap();
    assert!(
        matches!(refused, wire::CreateOutcome::Failed { .. }),
        "{refused:?}"
    );
    let honest = place(
        &h,
        id,
        3,
        "replacement",
        (&existing, 1),
        Some(vec![(
            2,
            "replacement",
            order::Origin::Snapshot {
                snapshot_id: gone.id,
            },
        )]),
    )
    .await
    .unwrap();
    assert!(
        matches!(honest, wire::CreateOutcome::Ready { .. }),
        "{honest:?}"
    );
    assert_eq!(h.vmm.boots.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a local MinIO fixture"]
async fn ordinary_same_id_restore_refuses_older_snapshot_and_names_the_newer_one() {
    let store = create_bucket().await;
    let id = Uuid::new_v4();
    let older = snapshot(&store, &placement(id, 1), 10, true).await;
    let newer = snapshot(&store, &placement(id, 1), 20, true).await;
    let h = host(&store).await;
    let refused = place(&h, id, 2, "source", (&older, 1), None).await.unwrap();
    assert!(matches!(refused, wire::CreateOutcome::Failed { reason, .. }
        if reason == format!("newer_snapshot:{}", newer.id)));
    assert_eq!(h.vmm.boots.load(Ordering::SeqCst), 0);
}
