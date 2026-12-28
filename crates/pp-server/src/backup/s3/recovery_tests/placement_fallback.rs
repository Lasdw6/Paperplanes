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
    fenced: AtomicU64,
    capture_time: AtomicU64,
    captures: AtomicUsize,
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
    fn fence_placement(&self, _: Uuid, generation: u64) -> Result<(), VmmError> {
        self.fenced.fetch_max(generation, Ordering::SeqCst);
        Ok(())
    }
    fn check_placement_capture(&self, id: Uuid, generation: u64) -> Result<(), VmmError> {
        if generation <= self.fenced.load(Ordering::SeqCst) {
            return Err(VmmError::NotFound(id));
        }
        Ok(())
    }
    fn capture_disk(
        &self,
        _: Uuid,
    ) -> Result<(pp_vmm::BackupDisk, pp_vmm::DiskLayout, u64), VmmError> {
        self.captures.fetch_add(1, Ordering::SeqCst);
        let layout = manifest().disk;
        Ok((
            self.stage_backup_disk(layout.bytes)?,
            layout,
            self.capture_time.load(Ordering::SeqCst),
        ))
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
    host_named(store, "replacement").await
}

async fn host_named(store: &S3, host_id: &str) -> Host {
    use std::os::unix::fs::MetadataExt;
    let host_id = host_id.to_owned();
    let dir = tempfile::tempdir().unwrap();
    let vmm = Arc::new(RvVmm::default());
    let mut service = BackupService::new(
        Some(store.clone()),
        Policy::default(),
        500 * crate::backup::MIB,
        500 * crate::backup::MIB,
        DEFAULT_FULL_VERIFY,
        DEFAULT_COORDINATION_STALE_SECONDS,
    );
    service.checks_dir = Some(dir.path().join("backup-checks"));
    let service = Arc::new(service);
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
            host_id,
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
        target: target(id, generation, &h.enrollment.host_id),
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
    get_delay_ms: AtomicU64,
    deny_list: AtomicBool,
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
                                    tokio::time::sleep(Duration::from_millis(rules.get_delay_ms.load(Ordering::SeqCst))).await;
                                }
                                if list && (rules.deny_list.load(Ordering::SeqCst)
                                    || line.contains("continuation-token") && rules.deny_page2.load(Ordering::SeqCst)) {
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

async fn supersede(h: &Host, id: Uuid, generation: u64, budget: Duration) -> order::FinalSnapshot {
    let runtime = h.runtime.clone();
    tokio::task::spawn_blocking(move || {
        runtime.supersede_placement(
            &target(id, generation, "replacement"),
            &target(id, generation + 1, "elsewhere"),
            Instant::now() + budget,
        )
    })
    .await
    .unwrap()
    .unwrap()
}

fn known(snapshot_id: Uuid) -> order::FinalSnapshot {
    order::FinalSnapshot::Known { snapshot_id }
}

fn unknown(reason: &str) -> order::FinalSnapshot {
    order::FinalSnapshot::Unknown {
        reason: reason.into(),
    }
}

fn assert_catalog_stopped(h: &Host, id: Uuid, generation: u64) {
    let store = h.runtime.read_store().unwrap();
    assert_eq!(
        store.sandbox(id).unwrap().unwrap().0.state,
        pp_api::SandboxState::Dead
    );
    assert!(h.vmm.fenced.load(Ordering::SeqCst) >= generation);
    assert!(!h.vmm.live.load(Ordering::SeqCst));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a local MinIO fixture"]
async fn supersede_stops_before_waiting_for_its_upload_and_ignores_another_upload() {
    let store = create_bucket().await;
    let id = Uuid::new_v4();
    let initial = snapshot(&store, &placement(id, 1), 10, true).await;
    let h = host(&store).await;
    let ready = place(&h, id, 2, "a", (&initial, 1), None).await.unwrap();
    assert!(matches!(ready, wire::CreateOutcome::Ready { .. }));
    let upload = crate::backup::UploadGuard {
        service: h.service.clone(),
        _permit: h.service.transfer.clone().try_acquire_owned().unwrap(),
    };
    h.service.disk_access.lock().unwrap().upload = Some((id, NonZeroU64::new(2).unwrap()));
    assert_eq!(
        supersede(&h, id, 2, Duration::from_millis(500)).await,
        unknown("upload_pending")
    );
    assert_catalog_stopped(&h, id, 2);
    let _newer = snapshot(&store, &placement(id, 3), 30, true).await;
    let (result, final_snapshot) =
        tokio::join!(supersede(&h, id, 2, Duration::from_secs(5)), async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let final_snapshot = snapshot(&store, &placement(id, 2), 20, true).await;
            drop(upload);
            final_snapshot
        },);
    assert_eq!(result, known(final_snapshot.id));
    let unrelated_upload = crate::backup::UploadGuard {
        service: h.service.clone(),
        _permit: h.service.transfer.clone().try_acquire_owned().unwrap(),
    };
    h.service.disk_access.lock().unwrap().upload =
        Some((Uuid::new_v4(), NonZeroU64::new(2).unwrap()));
    assert_eq!(
        supersede(&h, id, 2, Duration::from_secs(5)).await,
        known(final_snapshot.id)
    );
    drop(unrelated_upload);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a local MinIO fixture"]
async fn supersede_reports_unreadable_or_unavailable_inventory_after_acknowledging_stop() {
    let store = create_bucket().await;
    let id = Uuid::new_v4();
    let initial = snapshot(&store, &placement(id, 1), 10, true).await;
    let rules = Arc::new(Rules::default());
    let endpoint = proxy(rules.clone()).await;
    let h = host(&via(&store, ACCOUNT, Some(endpoint)).await).await;
    let ready = place(&h, id, 2, "a", (&initial, 1), None).await.unwrap();
    assert!(matches!(ready, wire::CreateOutcome::Ready { .. }));
    let corrupt = Uuid::new_v4();
    let key = store.manifest_key(corrupt, Some(id));
    store
        .put(&key, b"{}".to_vec(), "application/json")
        .await
        .unwrap();
    let stray = format!("{}note.txt", store.manifest_prefix(Some(id)));
    store
        .put(&stray, b"notes".to_vec(), "text/plain")
        .await
        .unwrap();

    rules.deny_list.store(true, Ordering::SeqCst);
    assert_eq!(
        supersede(&h, id, 2, Duration::from_secs(5)).await,
        unknown("storage_unavailable")
    );
    assert_catalog_stopped(&h, id, 2);
    rules.deny_list.store(false, Ordering::SeqCst);
    assert_eq!(
        supersede(&h, id, 2, Duration::from_secs(5)).await,
        unknown(&format!("unreadable_snapshot:{corrupt}"))
    );

    let fresh = host(&store).await;
    let refused = place(&fresh, id, 2, "a", (&initial, 1), None)
        .await
        .unwrap();
    assert!(matches!(refused, wire::CreateOutcome::Failed { reason, .. }
        if reason == format!("unreadable_snapshot:{corrupt}")));
    assert_eq!(fresh.vmm.boots.load(Ordering::SeqCst), 0);

    let last = snapshot(&store, &placement(id, 2), 20, true).await;
    assert_eq!(
        supersede(&h, id, 2, Duration::from_secs(5)).await,
        known(last.id)
    );
    let fresh = host_named(&store, "successor").await;
    assert!(matches!(
        place(&fresh, id, 3, "replacement", (&last, 2), None)
            .await
            .unwrap(),
        wire::CreateOutcome::Ready { .. }
    ));
    assert_eq!(
        supersede(&h, Uuid::new_v4(), 1, Duration::from_secs(5)).await,
        order::FinalSnapshot::None
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a local MinIO fixture"]
async fn supersede_uses_the_request_budget_for_2016_legacy_snapshots() {
    let store = create_bucket().await;
    let id = Uuid::new_v4();
    let current = snapshot(&store, &placement(id, 1), 5000, false).await;
    let mut puts = tokio::task::JoinSet::new();
    for sequence in 1..2016u128 {
        let store = store.clone();
        let mut older = current.clone();
        older.id = Uuid::from_u128(sequence);
        older.captured_at_ms = sequence as u64;
        puts.spawn(async move {
            store
                .put(
                    &store.manifest_key(older.id, Some(id)),
                    serde_json::to_vec(&older).unwrap(),
                    "application/json",
                )
                .await
                .unwrap();
        });
        if puts.len() == 16 {
            puts.join_next().await.unwrap().unwrap();
        }
    }
    while let Some(done) = puts.join_next().await {
        done.unwrap();
    }
    let rules = Arc::new(Rules::default());
    rules.head_delay_ms.store(60, Ordering::SeqCst);
    rules.get_delay_ms.store(80, Ordering::SeqCst);
    let endpoint = proxy(rules.clone()).await;
    let h = host(&via(&store, ACCOUNT, Some(endpoint)).await).await;

    assert_eq!(
        supersede(&h, id, 1, Duration::from_millis(600)).await,
        unknown("deadline")
    );
    let start = Instant::now();
    assert_eq!(
        supersede(&h, id, 1, Duration::from_secs(120)).await,
        known(current.id)
    );
    assert!(start.elapsed() > Duration::from_secs(15));
    assert!((2..=16).contains(&rules.maximum_heads.load(Ordering::SeqCst)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a local MinIO fixture"]
async fn confirm_after_a_reboot_stops_the_old_copy_even_when_storage_is_down() {
    let store = create_bucket().await;
    let id = Uuid::new_v4();
    let initial = snapshot(&store, &placement(id, 1), 10, true).await;
    let rules = Arc::new(Rules::default());
    let endpoint = proxy(rules.clone()).await;
    let h = host(&via(&store, ACCOUNT, Some(endpoint)).await).await;
    assert!(matches!(
        place(&h, id, 2, "a", (&initial, 1), None).await.unwrap(),
        wire::CreateOutcome::Ready { .. }
    ));
    let target = target(id, 2, "replacement");
    assert!(
        h.runtime
            .store()
            .unwrap()
            .confirm_placement(&target, Uuid::new_v4())
            .unwrap()
    );
    rules.deny_list.store(true, Ordering::SeqCst);
    let runtime = h.runtime.clone();
    tokio::task::spawn_blocking(move || {
        runtime.confirm_placement(&target, crate::machine_boot_id().unwrap())
    })
    .await
    .unwrap()
    .unwrap();
    assert_catalog_stopped(&h, id, 2);
}

async fn capture(h: &Host, source: &Manifest, at: u64) -> crate::backup::Reply {
    let (service, vmm) = (h.service.clone(), h.vmm.clone());
    vmm.capture_time.store(at, Ordering::SeqCst);
    let request = crate::backup::Request::Capture {
        sandbox: source.source.clone(),
        guest: source.guest.clone(),
        sandbox_type: None,
        account: Some(ACCOUNT.into()),
        placement: Some(crate::backup::CapturePlacement {
            generation: NonZeroU64::new(2).unwrap(),
            host_id: "replacement".into(),
        }),
        report_busy: false,
        distinguish_capture_busy: false,
        reuse_unchanged: false,
    };
    tokio::task::spawn_blocking(move || service.call(vmm.as_ref(), request))
        .await
        .unwrap()
}

async fn committed_capture(h: &Host, source: &Manifest, at: u64) -> Uuid {
    let crate::backup::Reply::Snapshot(queued) = capture(h, source, at).await else {
        panic!("capture was not queued");
    };
    // Publication releases the permit only after writing the durable receipt.
    let permit = tokio::time::timeout(Duration::from_secs(30), h.service.transfer.acquire())
        .await
        .unwrap()
        .unwrap();
    drop(permit);
    queued.id
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a local MinIO fixture"]
async fn durable_publication_orders_snapshots_across_clock_reversal_and_fences_capture() {
    let store = create_bucket().await;
    let id = Uuid::new_v4();
    let initial = snapshot(&store, &placement(id, 1), 10, true).await;
    let rules = Arc::new(Rules::default());
    let endpoint = proxy(rules.clone()).await;
    let h = host(&via(&store, ACCOUNT, Some(endpoint)).await).await;
    assert!(matches!(
        place(&h, id, 2, "a", (&initial, 1), None).await.unwrap(),
        wire::CreateOutcome::Ready { .. }
    ));
    let first = committed_capture(&h, &initial, 100).await;
    let last = committed_capture(&h, &initial, 90).await;
    let (first, first_object) = store.read_manifest(first, Some(id)).await.unwrap();
    let (last, last_object) = store.read_manifest(last, Some(id)).await.unwrap();
    assert_eq!(first_object.sequence().unwrap().unwrap().get(), 1);
    assert_eq!(last_object.sequence().unwrap().unwrap().get(), 2);
    assert!(last.captured_at_ms < first.captured_at_ms);

    rules.deny_list.store(true, Ordering::SeqCst);
    assert_eq!(
        supersede(&h, id, 2, Duration::from_secs(5)).await,
        known(last.id)
    );
    assert_catalog_stopped(&h, id, 2);
    assert!(matches!(
        capture(&h, &initial, 110).await,
        crate::backup::Reply::Error(BackupError::Busy)
    ));
    assert_eq!(h.vmm.captures.load(Ordering::SeqCst), 2);

    let fresh = host(&store).await;
    assert_eq!(
        supersede(&fresh, id, 2, Duration::from_secs(5)).await,
        known(last.id)
    );
    let fresh = host_named(&store, "successor").await;
    let refused = place(&fresh, id, 3, "replacement", (&first, 2), None)
        .await
        .unwrap();
    assert!(matches!(refused, wire::CreateOutcome::Failed { reason, .. }
        if reason == format!("newer_snapshot:{}", last.id)));

    let mut pending = initial;
    pending.id = Uuid::new_v4();
    pending.source.id = Uuid::new_v4();
    let generation = NonZeroU64::new(2).unwrap();
    let key = h
        .service
        .store()
        .unwrap()
        .publication_key(pending.source.id, generation);
    let (record, _) = crate::backup::Publication::reserve(
        h.service.checks_dir.as_deref().unwrap(),
        &key,
        pending.id,
    )
    .unwrap();
    assert_eq!(
        supersede(
            &h,
            pending.source.id,
            generation.get(),
            Duration::from_secs(5)
        )
        .await,
        unknown("upload_pending"),
    );
    let mut transfer = store.transfer().await.unwrap();
    transfer
        .commit_sequenced(&pending, generation, Some(record.sequence))
        .await
        .unwrap();
    transfer.release().await.unwrap();
    assert_eq!(
        supersede(
            &h,
            pending.source.id,
            generation.get(),
            Duration::from_secs(5)
        )
        .await,
        known(pending.id),
    );
}
