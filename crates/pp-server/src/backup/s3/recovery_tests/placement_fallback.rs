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
    fn fence_placement(&self, _: Uuid, _: u64) -> Result<(), VmmError> {
        Ok(())
    }
    fn supersede_placement(&self, _: Uuid) -> Result<(), VmmError> {
        self.live.store(false, Ordering::SeqCst);
        Ok(())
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
    service: Arc<BackupService>,
    lease_base: u64,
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
        service,
        lease_base: crate::runtime::now_ms().unwrap(),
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
    place_with_budget(h, id, generation, previous_host, source, chain, 30_000).await
}

async fn place_with_budget(
    h: &Host,
    id: Uuid,
    generation: u64,
    previous_host: &str,
    source: (&Manifest, u64),
    chain: Option<Vec<(u64, &str, order::Origin)>>,
    ms: u32,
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
            lease_expires_at: ts(h.lease_base + 180_000).unwrap(),
            lease_maximum_at: ts(h.lease_base + 200_000).unwrap(),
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
                    deadline_ms: now + u64::from(ms),
                    remaining_ms: ms,
                },
                Instant::now() + Duration::from_millis(u64::from(ms)),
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

use std::sync::atomic::AtomicU64;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
#[derive(Default)]
struct Rules {
    head_delay_ms: AtomicU64,
    gets: AtomicUsize,
    heads: AtomicUsize,
    concurrent_heads: AtomicUsize,
    maximum_heads: AtomicUsize,
    deny_page2: AtomicBool,
}

/// One TCP proxy; GETs have no body, so each client chunk starting with GET is one request.
async fn proxy(rules: Arc<Rules>) -> String {
    let upstream = std::env::var("PP_BACKUP_ENDPOINT")
        .unwrap()
        .replace("http://", "");
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let (mut c, _) = l.accept().await.unwrap();
            let (rules, upstream) = (rules.clone(), upstream.clone());
            tokio::spawn(async move {
                let mut u = tokio::net::TcpStream::connect(upstream).await.unwrap();
                let (mut a, mut b) = (vec![0; 65536], vec![0; 65536]);
                loop {
                    tokio::select! {
                        n = c.read(&mut a) => { let Ok(n) = n else { return }; if n == 0 { return }
                            if a[..n].starts_with(b"GET ") || a[..n].starts_with(b"HEAD ") {
                                let line = String::from_utf8_lossy(&a[..n]).lines().next().unwrap().to_owned();
                                let list = line.contains("list-type=2") && line.contains("manifests");
                                let head = line.starts_with("HEAD ") && line.contains("manifests");
                                if head {
                                    rules.heads.fetch_add(1, Ordering::SeqCst);
                            let active = rules.concurrent_heads.fetch_add(1, Ordering::SeqCst) + 1;
                            rules.maximum_heads.fetch_max(active, Ordering::SeqCst);

                                    tokio::time::sleep(Duration::from_millis(rules.head_delay_ms.load(Ordering::SeqCst))).await;
                            rules.concurrent_heads.fetch_sub(1, Ordering::SeqCst);
                                } else if line.contains("manifests") && !list {
                                    rules.gets.fetch_add(1, Ordering::SeqCst);
                                }
                                if list && line.contains("continuation-token") && rules.deny_page2.load(Ordering::SeqCst) {
                                    let s = 403;
                                    let body = "<?xml version=\"1.0\"?><Error><Code>AccessDenied</Code><Message>no</Message></Error>";
                                    let _ = c.write_all(format!("HTTP/1.1 {s} X\r\ncontent-type: application/xml\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).as_bytes()).await;
                                    return;
                                }
                            }
                            if u.write_all(&a[..n]).await.is_err() { return } }
                        n = u.read(&mut b) => { let Ok(n) = n else { return }; if n == 0 || c.write_all(&b[..n]).await.is_err() { return } }
                    }
                }
            });
        }
    });
    address
}
async fn via(store: &S3, account: &str, endpoint: Option<String>) -> S3 {
    let mut config = Config::from_env().unwrap().unwrap();
    config.account = Some(account.into());
    config.bucket = store.bucket.clone();
    config.host_id = "replacement".into();
    if endpoint.is_some() {
        config.endpoint = endpoint;
    }
    S3::new(config).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a local MinIO fixture"]
async fn inventory_of_2016_snapshots_is_bounded_and_retries_partial_listing() {
    let store = create_bucket().await;
    let id = Uuid::new_v4();
    let current = snapshot(&store, &placement(id, 1), 5000, true).await;
    let mut puts = tokio::task::JoinSet::new();
    for sequence in 1..2016u128 {
        let mut old = current.clone();
        old.id = Uuid::from_u128(sequence);
        old.captured_at_ms = sequence as u64;
        let store = store.clone();
        puts.spawn(async move {
            store.put_test_manifest(&old).await.unwrap();
        });
        if puts.len() == 16 {
            puts.join_next().await.unwrap().unwrap();
        }
    }
    while let Some(done) = puts.join_next().await {
        done.unwrap();
    }
    let rules = Arc::new(Rules::default());
    let endpoint = proxy(rules.clone()).await;
    let h = host(&via(&store, ACCOUNT, Some(endpoint)).await).await;
    rules.head_delay_ms.store(250, Ordering::SeqCst);
    let outcome = place_with_budget(&h, id, 2, "a", (&current, 1), None, 500)
        .await
        .unwrap();
    assert!(
        matches!(outcome, wire::CreateOutcome::Pending { .. }),
        "{outcome:?}"
    );
    assert_eq!(h.vmm.boots.load(Ordering::SeqCst), 0);
    assert!((2..=16).contains(&rules.maximum_heads.load(Ordering::SeqCst)));
    rules.head_delay_ms.store(0, Ordering::SeqCst);
    rules.deny_page2.store(true, Ordering::SeqCst);
    let outcome = place(&h, id, 2, "a", (&current, 1), None).await.unwrap();
    assert!(
        matches!(outcome, wire::CreateOutcome::Pending { .. }),
        "{outcome:?}"
    );
    assert_eq!(h.vmm.boots.load(Ordering::SeqCst), 0);
    rules.deny_page2.store(false, Ordering::SeqCst);
    rules.gets.store(0, Ordering::SeqCst);
    rules.heads.store(0, Ordering::SeqCst);
    let outcome = place(&h, id, 2, "a", (&current, 1), None).await.unwrap();
    assert!(
        matches!(outcome, wire::CreateOutcome::Ready { .. }),
        "{outcome:?}"
    );
    assert_eq!(h.vmm.boots.load(Ordering::SeqCst), 1);
    assert_eq!(rules.heads.load(Ordering::SeqCst), 2015);
    assert_eq!(
        rules.gets.load(Ordering::SeqCst),
        1,
        "only the selected manifest body is needed"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a local MinIO fixture"]
async fn a_corrupt_manifest_blocks_only_when_it_could_be_newer() {
    let store = create_bucket().await;
    for (chosen_generation, accepted) in [(1, false), (2, true)] {
        let id = Uuid::new_v4();
        let chosen = snapshot(&store, &placement(id, chosen_generation), 10, true).await;
        let corrupt = Uuid::new_v4();
        store
            .put(
                &store.manifest_key(corrupt, Some(id)),
                b"{}".to_vec(),
                "application/json",
            )
            .await
            .unwrap();
        let h = host(&store).await;
        let result = place(
            &h,
            id,
            chosen_generation + 1,
            "a",
            (&chosen, chosen_generation),
            None,
        )
        .await
        .unwrap();
        if accepted {
            assert!(
                matches!(result, wire::CreateOutcome::Ready { .. }),
                "{result:?}"
            );
        } else {
            assert!(matches!(result, wire::CreateOutcome::Failed { reason, .. }
                if reason == format!("unreadable_snapshot:{corrupt}")));
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a local MinIO fixture"]
async fn supersede_refuses_an_active_upload_and_reports_its_committed_snapshot() {
    let store = create_bucket().await;
    let id = Uuid::new_v4();
    let initial = snapshot(&store, &placement(id, 1), 10, true).await;
    let h = host(&store).await;
    let ready = place(&h, id, 2, "a", (&initial, 1), None).await.unwrap();
    assert!(matches!(ready, wire::CreateOutcome::Ready { .. }));
    let permit = h.service.transfer.clone().try_acquire_owned().unwrap();
    let stop = || {
        let runtime = h.runtime.clone();
        tokio::task::spawn_blocking(move || {
            runtime.supersede_placement(
                &target(id, 2, "replacement"),
                &target(id, 3, "elsewhere"),
                Instant::now() + Duration::from_secs(30),
            )
        })
    };
    assert!(stop().await.unwrap().is_err());
    assert!(h.vmm.live.load(Ordering::SeqCst));
    let final_snapshot = snapshot(&store, &placement(id, 2), 20, true).await;
    drop(permit);
    assert_eq!(stop().await.unwrap().unwrap(), Some(final_snapshot.id));
    assert!(!h.vmm.live.load(Ordering::SeqCst));
    assert_eq!(stop().await.unwrap().unwrap(), Some(final_snapshot.id));
}
