use super::*;

mod release;
use crate::{
    HostedEnrollment, HostedProfile, RuntimeToken,
    node::NodeClient,
    runtime::{Released, Runtime, disk_state},
};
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
    /// When it fell asleep. It sleeps after each start, unless a test says otherwise.
    parked: AtomicU64,
    /// The sleep that it is in once the next capture is done.
    parks_again: AtomicU64,
    crashed: AtomicBool,
    given_up: std::sync::Mutex<Option<pp_vmm::GivenUp>>,
    lose_answer: AtomicBool,
    /// The VM ends by itself after the server looked at it.
    crashes_before_fence: AtomicBool,
    capture_fails: AtomicBool,
    /// For a start from the kept disk.
    has_room: AtomicBool,
    /// The node set it aside, because a record was damaged.
    quarantined: AtomicBool,
    started: AtomicBool,
    /// The boot of the node, if it is another one than the order came to first.
    boot: std::sync::Mutex<Option<Uuid>>,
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
        Ok(if self.quarantined.load(Ordering::SeqCst) {
            LeaseStatus::Quarantined { expired: false }
        } else if self.crashed.load(Ordering::SeqCst) {
            LeaseStatus::Retired {
                lease: None,
                expired: false,
            }
        } else if self.live.load(Ordering::SeqCst) {
            LeaseStatus::Live
        } else {
            LeaseStatus::Missing
        })
    }
    fn fence_placement(&self, _: Uuid, generation: u64) -> Result<(), VmmError> {
        self.fenced.fetch_max(generation, Ordering::SeqCst);
        Ok(())
    }
    fn sandbox_power(&self, id: Uuid) -> Result<pp_api::power::SandboxPower, VmmError> {
        use pp_api::power::SleepState;
        if !self.live.load(Ordering::SeqCst) {
            return Err(VmmError::NotFound(id));
        }
        let parked_at_ms = Some(self.parked.load(Ordering::SeqCst)).filter(|&at| at != 0);
        Ok(pp_api::power::SandboxPower {
            generation: 1,
            boot: 1,
            power: parked_at_ms.map_or(SleepState::Awake, |_| SleepState::Asleep),
            wake_reason: None,
            snapshot_bytes: 0,
            pause_ms: 0,
            parked_at_ms,
            waiting_for_boot_confirmation: false,
            on_wake: None,
            cannot_sleep: None,
        })
    }
    fn placement_given_up(&self, _: Uuid, _: u64) -> Result<Option<pp_vmm::GivenUp>, VmmError> {
        Ok(self.given_up.lock().unwrap().clone())
    }
    /// The rules of the real node, without its disk.
    fn retire_placement_through(
        &self,
        id: Uuid,
        generation: u64,
        release: Option<&pp_vmm::Release>,
    ) -> Result<bool, VmmError> {
        if self.crashes_before_fence.swap(false, Ordering::SeqCst) {
            self.live.store(false, Ordering::SeqCst);
            self.crashed.store(true, Ordering::SeqCst);
        }
        let mut given_up = self.given_up.lock().unwrap();
        if given_up.is_none() {
            let parked = self.parked.load(Ordering::SeqCst);
            let live = self.live.load(Ordering::SeqCst);
            if live && parked == 0 {
                return Err(VmmError::PlacementAwake);
            }
            if release.is_some_and(|release| {
                release.running || release.parked_at_ms != live.then_some(parked)
            }) {
                return Err(VmmError::SleepBusy);
            }
        }
        let saved = given_up.get_or_insert_default();
        saved.released = saved.released.take().or(release.cloned());
        drop(given_up);
        self.fence_placement(id, generation)?;
        self.supersede_placement(id)?;
        if self.lose_answer.swap(false, Ordering::SeqCst) {
            return Err(VmmError::Driver("the answer was lost".into()));
        }
        Ok(true)
    }
    fn check_placement_capture(&self, id: Uuid, generation: u64) -> Result<(), VmmError> {
        let given_up = self.given_up.lock().unwrap();
        let released = given_up.as_ref().is_some_and(|it| it.released.is_some());
        if released && generation <= self.fenced.load(Ordering::SeqCst) {
            return Err(VmmError::NotFound(id));
        }
        Ok(())
    }
    fn capture_disk(
        &self,
        _: Uuid,
    ) -> Result<(pp_vmm::BackupDisk, pp_vmm::DiskLayout, u64), VmmError> {
        if self.capture_fails.load(Ordering::SeqCst) {
            return Err(VmmError::Driver("the disk cannot be read".into()));
        }
        self.captures.fetch_add(1, Ordering::SeqCst);
        match self.parks_again.swap(0, Ordering::SeqCst) {
            0 => {}
            at => self.parked.store(at, Ordering::SeqCst),
        }
        let layout = manifest().disk;
        let at = self.capture_time.load(Ordering::SeqCst);
        let mut disk = self.stage_backup_disk(layout.bytes)?;
        // Each disk state is a different one.
        std::io::Write::write_all(disk.file.as_file_mut(), &at.to_le_bytes()).unwrap();
        Ok((disk, layout, at))
    }
    fn supersede_placement(&self, _: Uuid) -> Result<(), VmmError> {
        self.live.store(false, Ordering::SeqCst);
        Ok(())
    }
    fn confirm_hosted_disk_missing(&self, _: Uuid) -> Result<bool, VmmError> {
        Ok(!self.live.load(Ordering::SeqCst) && !self.crashed.load(Ordering::SeqCst))
    }
    fn placement_boot_id(&self) -> Option<Uuid> {
        self.boot.lock().unwrap().or_else(crate::machine_boot_id)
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
    fn settle_placement(&self, _: Uuid, _: u64) -> Result<pp_vmm::PlacementPreparation, VmmError> {
        Ok(if self.started.load(Ordering::SeqCst) {
            pp_vmm::PlacementPreparation::Ready(crate::runtime::now_ms().unwrap())
        } else {
            pp_vmm::PlacementPreparation::Stopped
        })
    }
    fn finish_placement(&self, _: Uuid, _: bool) -> Result<u64, VmmError> {
        Ok(crate::runtime::now_ms().unwrap())
    }
    fn stage_retained_placement(
        &self,
        _: Uuid,
    ) -> Result<(pp_vmm::BackupDisk, pp_vmm::DiskLayout), VmmError> {
        if self.has_room.load(Ordering::SeqCst) {
            let layout = manifest().disk;
            return Ok((self.stage_backup_disk(layout.bytes)?, layout));
        }
        Err(VmmError::HostCapacity {
            resource: "memory",
            limit: 1,
            current: 1,
        })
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
        self.parked.store(1_000, Ordering::SeqCst);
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
    host_with_backup(store, host_id, true).await
}

async fn host_with_backup(store: &S3, host_id: &str, backup: bool) -> Host {
    host_at(store, host_id, backup, 500 * crate::backup::MIB).await
}

async fn host_at(store: &S3, host_id: &str, backup: bool, rate: u64) -> Host {
    use std::os::unix::fs::MetadataExt;
    let host_id = host_id.to_owned();
    let dir = tempfile::tempdir().unwrap();
    let vmm = Arc::new(RvVmm::default());
    let mut service = BackupService::new(
        Some(store.clone()),
        Policy::default(),
        rate,
        rate,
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
        backup.then(|| service.clone()),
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
                None,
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
    fail_chunks: AtomicBool,
    deny_list: AtomicBool,
    manifest_put: AtomicUsize,
    missing_manifest: std::sync::Mutex<Option<Uuid>>,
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
                let mut lose_response = false;
                loop {
                    tokio::select! {
                        n = c.read(&mut a) => { let Ok(n) = n else { return }; if n == 0 { return }
                            let line = String::from_utf8_lossy(&a[..n]).lines().next().unwrap_or_default().to_owned();
                            if line.starts_with("PUT ") && line.contains("/manifests/") {
                                while rules.manifest_put.load(Ordering::SeqCst) == 3 {
                                    tokio::time::sleep(Duration::from_millis(20)).await;
                                }
                                match rules.manifest_put.load(Ordering::SeqCst) {
                                    1 => return,
                                    2 => lose_response = true,
                                    status @ (403 | 500 | 503) => {
                                        let code = if status == 403 { "AccessDenied" } else { "InternalError" };
                                        send_s3_error(&mut c, status, code).await;
                                        return;
                                    }
                                    _ => {}
                                }
                            }
                            let removed = line.starts_with("GET ") && line.contains("/manifests/")
                                && rules.missing_manifest.lock().unwrap().is_some_and(|id| line.contains(&id.to_string()));
                            if line.starts_with("GET ") && line.contains("/manifests/")
                                && !line.contains("list-type=2") && rules.manifest_put.load(Ordering::SeqCst) == 2 {
                                send_s3_error(&mut c, 503, "InternalError").await;
                                return;
                            }
                            if removed {
                                send_s3_error(&mut c, 404, "NoSuchKey").await;
                                return;
                            }
                            if a[..n].starts_with(b"GET ") || a[..n].starts_with(b"HEAD ") {
                                let line = String::from_utf8_lossy(&a[..n]).lines().next().unwrap().to_owned();
                                let list = line.contains("list-type=2") && line.contains("manifests");
                                let head = line.starts_with("HEAD ") && line.contains("manifests");
                                if line.contains("/chunks/") && rules.fail_chunks.load(Ordering::SeqCst) {
                                    send_s3_error(&mut c, 503, "ServiceUnavailable").await;
                                    return;
                                }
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
                        n = u.read(&mut b) => {
                            let Ok(n) = n else { return };
                            if n == 0 || lose_response || c.write_all(&b[..n]).await.is_err() { return }
                        }
                    }
                }
            });
        }
    });
    address
}
async fn send_s3_error(out: &mut tokio::net::TcpStream, status: usize, code: &str) {
    let body = format!("<Error><Code>{code}</Code><Message>fixture</Message></Error>");
    let response = format!(
        "HTTP/1.1 {status} X\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len(),
    );
    let _ = out.write_all(response.as_bytes()).await;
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

/// The next order would load everything again and run out of time again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a local MinIO fixture"]
async fn a_download_that_needs_more_time_than_the_order_has_fails_for_good() {
    let store = create_bucket().await;
    let id = Uuid::new_v4();
    let saved = snapshot(&store, &placement(id, 1), 10, true).await;
    let rules = Arc::new(Rules::default());
    let through = via(&store, ACCOUNT, Some(proxy(rules.clone()).await)).await;
    // The first block alone takes longer than the first orders have.
    let h = host_at(&through, "replacement", true, crate::backup::MIB).await;
    let order = |generation, ms| {
        place_with_budget(&h, id, generation, "snapshot-host", (&saved, 1), None, ms)
    };

    // Another load runs. Nothing was tried, so the same order can come again.
    let busy = h.service.transfer.try_acquire().unwrap();
    let waits = order(2, 3_000).await.unwrap();
    assert!(
        matches!(waits, wire::CreateOutcome::Pending { .. }),
        "{waits:?}"
    );
    drop(busy);

    let late = order(2, 3_000).await.unwrap();
    assert!(
        matches!(&late, wire::CreateOutcome::Failed { reason, .. } if reason == "deadline_exceeded"),
        "{late:?}"
    );
    assert_eq!(h.vmm.boots.load(Ordering::SeqCst), 0);
    assert!(pins(&store).await.is_empty());

    // The answer stays, also with more time.
    let again = order(2, 30_000).await.unwrap();
    assert!(
        matches!(&again, wire::CreateOutcome::Failed { reason, .. } if reason == "deadline_exceeded"),
        "{again:?}"
    );
    assert_eq!(h.vmm.boots.load(Ordering::SeqCst), 0);
}

async fn pins(store: &S3) -> Vec<String> {
    let listed = store
        .client
        .list_objects_v2()
        .bucket(&store.bucket)
        .send()
        .await
        .unwrap();
    let keys = listed.contents().iter().filter_map(|object| object.key());
    keys.filter(|key| key.contains("retention/pins/"))
        .map(str::to_owned)
        .collect()
}

/// A backup of another sandbox can run when the order comes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a local MinIO fixture"]
async fn a_start_waits_a_moment_for_its_turn() {
    const BUSY: &str = "another backup or restore is running";
    let store = create_bucket().await;
    let id = Uuid::new_v4();
    let saved = snapshot(&store, &placement(id, 1), 10, true).await;
    let h = host(&store).await;
    let busy = h.service.transfer.clone().try_acquire_owned().unwrap();
    // Not longer than a quarter of its time.
    let began = std::time::Instant::now();
    for _ in 0..2 {
        let order = place_with_budget(&h, id, 2, "snapshot-host", (&saved, 1), None, 4_000);
        let waits = order.await;
        assert!(
            matches!(waits, Ok(wire::CreateOutcome::Pending { .. })),
            "{waits:?}"
        );
    }
    assert!(began.elapsed() >= Duration::from_millis(1_500));
    assert!(began.elapsed() < Duration::from_millis(3_900));
    assert_eq!(h.runtime.waiting_placements().reasons(id), [BUSY]);

    let ends = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        drop(busy);
    };
    let order = place_with_budget(&h, id, 2, "snapshot-host", (&saved, 1), None, 30_000);
    let (ready, ()) = tokio::join!(order, ends);
    assert!(
        matches!(ready, Ok(wire::CreateOutcome::Ready { .. })),
        "{ready:?}"
    );
    assert!(h.runtime.waiting_placements().reasons(id).is_empty());
}

/// The same order works as soon as the storage does.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a local MinIO fixture"]
async fn a_storage_that_fails_does_not_end_an_order() {
    let store = create_bucket().await;
    let id = Uuid::new_v4();
    let saved = snapshot(&store, &placement(id, 1), 10, true).await;
    let rules = Arc::new(Rules::default());
    let through = via(&store, ACCOUNT, Some(proxy(rules.clone()).await)).await;
    let h = host(&through).await;
    rules.fail_chunks.store(true, Ordering::SeqCst);
    let held = place_with_budget(&h, id, 2, "snapshot-host", (&saved, 1), None, 3_000).await;
    assert!(
        matches!(held, Ok(wire::CreateOutcome::Pending { .. })),
        "{held:?}"
    );
    rules.fail_chunks.store(false, Ordering::SeqCst);
    let ready = place(&h, id, 2, "snapshot-host", (&saved, 1), None).await;
    assert!(
        matches!(ready, Ok(wire::CreateOutcome::Ready { .. })),
        "{ready:?}"
    );
}

/// After the lease only the status is asked for, and the order never comes again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a local MinIO fixture"]
async fn a_start_without_an_answer_ends_after_its_lease() {
    let store = create_bucket().await;
    for kept in [false, true] {
        let id = Uuid::new_v4();
        let saved = snapshot(&store, &placement(id, 1), 10, true).await;
        let mut h = host(&store).await;
        // The lease ends in six seconds.
        h.lease_base = crate::runtime::now_ms().unwrap() - 174_000;
        let busy = h.service.transfer.try_acquire().unwrap();
        let waits = place_with_budget(&h, id, 2, "snapshot-host", (&saved, 1), None, 2_000).await;
        assert!(
            matches!(waits, Ok(wire::CreateOutcome::Pending { .. })),
            "{waits:?}"
        );
        drop(busy);
        let attempt = wire::Attempt {
            account_id: ACCOUNT.into(),
            host_id: h.enrollment.host_id.clone(),
            operation_id: "op-2".into(),
            attempt_key: "op-2".into(),
        };
        let status = async || {
            let runtime = h.runtime.clone();
            tokio::task::spawn_blocking(move || runtime.reconcile_node())
                .await
                .unwrap()
                .unwrap();
            let store = h.runtime.read_store().unwrap();
            let reserved = store.reservation_result(id).unwrap();
            (store.hosted_attempt(&attempt).unwrap(), reserved)
        };
        let (early, _) = status().await;
        assert!(
            matches!(early, wire::CreateOutcome::Pending { .. }),
            "{early:?}"
        );
        tokio::time::sleep(Duration::from_secs(6)).await;
        // Something is there, so its room stays taken.
        h.vmm.live.store(true, Ordering::SeqCst);
        let (unsure, reserved) = status().await;
        assert!(
            matches!(unsure, wire::CreateOutcome::Pending { .. }),
            "{unsure:?}"
        );
        assert!(reserved.is_some());
        h.vmm.live.store(false, Ordering::SeqCst);
        h.vmm.crashed.store(kept, Ordering::SeqCst);
        let (ended, reserved) = status().await;
        let wire::CreateOutcome::Failed {
            reason,
            released_at,
            ..
        } = ended
        else {
            panic!("{ended:?}")
        };
        assert_eq!(reason, "placement_interrupted");
        assert_eq!(released_at.is_none(), kept);
        assert_eq!(reserved.is_some(), kept);
        let record = {
            let store = h.runtime.read_store().unwrap();
            store.hosted_record(&target(id, 2, "replacement")).unwrap()
        };
        assert_eq!(
            record.map(|record| record.sandbox.state),
            kept.then_some(wire::SandboxState::Stopped)
        );
        assert_eq!(h.vmm.boots.load(Ordering::SeqCst), 0);
    }
}

/// A lease can last a day. The Console repeats the order once and then only asks.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a local MinIO fixture"]
async fn a_start_ends_when_its_order_does_not_come_again() {
    const WAIT_MS: u64 = 10 * 60 * 1000;
    let store = create_bucket().await;
    for started in [false, true] {
        let id = Uuid::new_v4();
        let saved = snapshot(&store, &placement(id, 1), 10, true).await;
        let h = host(&store).await;
        let order = |ms| place_with_budget(&h, id, 2, "snapshot-host", (&saved, 1), None, ms);
        let attempt = wire::Attempt {
            account_id: ACCOUNT.into(),
            host_id: h.enrollment.host_id.clone(),
            operation_id: "op-2".into(),
            attempt_key: "op-2".into(),
        };
        // As if the time of the last order had ended `ago`.
        let after = async |ago: Option<u64>| {
            let runtime = h.runtime.clone();
            let target = target(id, 2, "replacement");
            tokio::task::spawn_blocking(move || {
                if let Some(ago) = ago {
                    let end = crate::runtime::now_ms().unwrap() - ago;
                    let store = runtime.store().unwrap();
                    store.repeat_placement_order(&target, end, None).unwrap();
                }
                runtime.reconcile_node().unwrap();
            })
            .await
            .unwrap();
            let store = h.runtime.read_store().unwrap();
            store.hosted_attempt(&attempt).unwrap()
        };
        let pending = |outcome: &wire::CreateOutcome| {
            assert!(
                matches!(outcome, wire::CreateOutcome::Pending { .. }),
                "{outcome:?}"
            );
        };
        let busy = h.service.transfer.try_acquire().unwrap();
        pending(&order(2_000).await.unwrap());
        pending(&after(None).await);
        pending(&after(Some(WAIT_MS - 30_000)).await);
        // The same order comes again, so the wait begins again.
        {
            let end = crate::runtime::now_ms().unwrap() - WAIT_MS;
            let store = h.runtime.store().unwrap();
            let target = target(id, 2, "replacement");
            store.repeat_placement_order(&target, end, None).unwrap();
        }
        pending(&order(2_000).await.unwrap());
        pending(&after(None).await);
        drop(busy);

        // The last repeat can start it on another boot than the order came to first.
        let boot = Uuid::new_v4();
        *h.vmm.boot.lock().unwrap() = Some(boot);
        h.vmm.started.store(started, Ordering::SeqCst);
        let ended = after(Some(WAIT_MS)).await;
        let record = {
            let store = h.runtime.read_store().unwrap();
            store.hosted_record(&target(id, 2, "replacement")).unwrap()
        };
        let state = record.as_ref().map(|record| record.sandbox.state.clone());
        if started {
            assert!(
                matches!(ended, wire::CreateOutcome::Ready { .. }),
                "{ended:?}"
            );
            assert_eq!(state, Some(wire::SandboxState::Running));
            // With the first boot, the next confirmation would stop it.
            assert_eq!(record.unwrap().boot_id, Some(boot));
        } else {
            assert!(
                matches!(&ended, wire::CreateOutcome::Failed { reason, released_at: Some(_), .. }
                    if reason == "placement_interrupted"),
                "{ended:?}"
            );
            assert_eq!(state, None);
            // A late repeat gets the same answer and starts nothing.
            assert_eq!(order(30_000).await.unwrap(), ended);
        }
        assert_eq!(h.vmm.boots.load(Ordering::SeqCst), 0);
    }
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

/// A release whose owner gives up changes that are in no backup. `release` has the others.
async fn supersede(h: &Host, id: Uuid, generation: u64, budget: Duration) -> order::FinalSnapshot {
    let runtime = h.runtime.clone();
    let parked_at_ms = h.vmm.sandbox_power(id).ok().and_then(|it| it.parked_at_ms);
    let released = tokio::task::spawn_blocking(move || {
        let held = target(id, generation, "replacement");
        // The state is the one of the copy that is here, also if the order names a later one.
        let here = runtime.store().unwrap().hosted_target(id).unwrap();
        let state = disk_state(here.as_ref().unwrap_or(&held), parked_at_ms);
        runtime.supersede_placement(
            &held,
            &target(id, generation + 1, "elsewhere"),
            Some(state),
            Instant::now() + budget,
            None,
        )
    })
    .await
    .unwrap()
    .unwrap();
    match released {
        Released::To(order::FinalSnapshot::Known {
            snapshot_id,
            generation,
            ..
        }) => known(snapshot_id, generation),
        Released::To(found) => found,
        Released::NotBackedUp(refusal) => panic!("refused: {:?}", refusal.reason),
    }
}

fn known(snapshot_id: Uuid, generation: u64) -> order::FinalSnapshot {
    order::FinalSnapshot::Known {
        snapshot_id,
        generation,
        disk: None,
    }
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
    assert_eq!(result, known(final_snapshot.id, 2));
    let unrelated_upload = crate::backup::UploadGuard {
        service: h.service.clone(),
        _permit: h.service.transfer.clone().try_acquire_owned().unwrap(),
    };
    h.service.disk_access.lock().unwrap().upload =
        Some((Uuid::new_v4(), NonZeroU64::new(2).unwrap()));
    assert_eq!(
        supersede(&h, id, 2, Duration::from_secs(5)).await,
        known(final_snapshot.id, 2)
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
        known(last.id, 2)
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
    // The store still works on the requests of the call that was cut off. Only
    // the next call is counted below.
    tokio::time::timeout(Duration::from_secs(10), async {
        while rules.concurrent_heads.load(Ordering::SeqCst) != 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let start = Instant::now();
    assert_eq!(
        supersede(&h, id, 1, Duration::from_secs(120)).await,
        known(current.id, 1)
    );
    assert!(start.elapsed() > Duration::from_secs(15));
    let at_once = rules.maximum_heads.load(Ordering::SeqCst);
    assert!((2..=16).contains(&at_once), "{at_once} requests at once");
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
        runtime.confirm_placement(&target, crate::machine_boot_id().unwrap(), None)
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
        remember: false,
        last: false,
    };
    tokio::task::spawn_blocking(move || service.call(&(vmm as Arc<dyn Vmm>), request))
        .await
        .unwrap()
}

async fn committed_capture(h: &Host, source: &Manifest, at: u64) -> Uuid {
    let crate::backup::Reply::Snapshot(queued) = capture(h, source, at).await else {
        panic!("capture was not queued");
    };
    assert_eq!(queued.generation, Some(2));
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
    // The number that the next place order has to name for each backup.
    for (backup, generation) in [(initial.id, 1), (first.id, 2), (last.id, 2)] {
        let service = h.service.clone();
        let found = tokio::task::spawn_blocking(move || service.lookup(backup, Some(id)))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(found.status, pp_api::BackupStatus::Complete);
        assert_eq!(found.generation, Some(generation));
    }

    rules.deny_list.store(true, Ordering::SeqCst);
    assert_eq!(
        supersede(&h, id, 2, Duration::from_secs(5)).await,
        known(last.id, 2)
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
        known(last.id, 2)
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
    let record = crate::backup::Publication::reserve(
        h.service.checks_dir.as_deref().unwrap(),
        &key,
        pending.id,
        None,
        None,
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
        known(pending.id, 2),
    );
}

fn publication_dir(host: &Host) -> &std::path::Path {
    host.service.checks_dir.as_deref().unwrap()
}

fn publication_key(host: &Host, id: Uuid) -> String {
    host.service
        .store()
        .unwrap()
        .publication_key(id, NonZeroU64::new(2).unwrap())
}

fn reserve_publication(host: &Host, id: Uuid, snapshot: Uuid) -> crate::backup::Publication {
    let key = publication_key(host, id);
    let dir = publication_dir(host);
    let previous = crate::backup::Publication::load(dir, &key).unwrap();
    crate::backup::Publication::reserve(dir, &key, snapshot, previous, None).unwrap()
}

fn grace_elapsed(host: &Host, snapshot: Uuid) {
    let mut missing = host.service.missing_publications.lock().unwrap();
    *missing
        .get_mut(&snapshot)
        .expect("observed a quiescent missing publication") =
        Instant::now() - crate::backup::s3::PUBLICATION_GRACE;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires local MinIO"]
async fn failed_publication_settles_after_storage_recovers() {
    for failure in [1, 403, 500, 503] {
        let store = create_bucket().await;
        let id = Uuid::new_v4();
        let initial = snapshot(&store, &placement(id, 1), 10, true).await;
        let rules = Arc::new(Rules::default());
        let endpoint = proxy(rules.clone()).await;
        let host = host(&via(&store, ACCOUNT, Some(endpoint)).await).await;
        assert!(matches!(
            place(&host, id, 2, "old", (&initial, 1), None)
                .await
                .unwrap(),
            wire::CreateOutcome::Ready { .. }
        ));
        let previous = committed_capture(&host, &initial, 100).await;
        rules.manifest_put.store(failure, Ordering::SeqCst);
        let failed = committed_capture(&host, &initial, 110).await;
        assert!(matches!(
            store.read_manifest(failed, Some(id)).await,
            Err(BackupError::Missing)
        ));
        let key = publication_key(&host, id);
        let record = crate::backup::Publication::load(publication_dir(&host), &key)
            .unwrap()
            .unwrap();
        assert_eq!(record.sequence.get(), 2);
        rules.manifest_put.store(0, Ordering::SeqCst);
        if failure == 403 {
            // The confirmed rejection recovers the previous receipt immediately.
            assert_eq!(record.snapshot.unwrap().id, previous);
            assert!(record.snapshot.unwrap().confirmed);
        } else {
            assert_eq!(record.previous.unwrap().id, previous);
            assert_eq!(
                supersede(&host, id, 2, Duration::from_secs(5)).await,
                unknown("upload_pending")
            );
            grace_elapsed(&host, failed);
        }
        assert_eq!(
            supersede(&host, id, 2, Duration::from_secs(5)).await,
            known(previous, 2)
        );
        assert_eq!(
            supersede(&host, id, 2, Duration::from_secs(5)).await,
            known(previous, 2)
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires local MinIO"]
async fn lost_manifest_put_reply_is_resolved_from_the_committed_manifest() {
    let store = create_bucket().await;
    let id = Uuid::new_v4();
    let initial = snapshot(&store, &placement(id, 1), 10, true).await;
    let rules = Arc::new(Rules::default());
    let endpoint = proxy(rules.clone()).await;
    let host = host(&via(&store, ACCOUNT, Some(endpoint)).await).await;
    assert!(matches!(
        place(&host, id, 2, "old", (&initial, 1), None)
            .await
            .unwrap(),
        wire::CreateOutcome::Ready { .. }
    ));
    committed_capture(&host, &initial, 100).await;
    rules.manifest_put.store(2, Ordering::SeqCst);
    let actual = committed_capture(&host, &initial, 110).await;
    let record =
        crate::backup::Publication::load(publication_dir(&host), &publication_key(&host, id))
            .unwrap()
            .unwrap();
    assert!(!record.snapshot.unwrap().confirmed);
    assert!(store.read_manifest(actual, Some(id)).await.is_ok());
    assert_eq!(
        supersede(&host, id, 2, Duration::from_secs(5)).await,
        unknown("storage_unavailable")
    );
    rules.manifest_put.store(0, Ordering::SeqCst);
    assert_eq!(
        supersede(&host, id, 2, Duration::from_secs(5)).await,
        known(actual, 2)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires local MinIO"]
async fn restart_before_manifest_put_settles_and_fences_the_empty_key() {
    const CHILD_DIR: &str = "PP_TEST_RESERVE_PUBLICATION_DIR";
    const CHILD_KEY: &str = "PP_TEST_RESERVE_PUBLICATION_KEY";
    const CHILD_ID: &str = "PP_TEST_RESERVE_PUBLICATION_ID";
    if let Some(dir) = std::env::var_os(CHILD_DIR) {
        let dir = std::path::PathBuf::from(dir);
        let key = std::env::var(CHILD_KEY).unwrap();
        let snapshot = std::env::var(CHILD_ID).unwrap().parse().unwrap();
        let previous = crate::backup::Publication::load(&dir, &key).unwrap();
        crate::backup::Publication::reserve(&dir, &key, snapshot, previous, None).unwrap();
        return;
    }

    let store = create_bucket().await;
    let id = Uuid::new_v4();
    let initial = snapshot(&store, &placement(id, 1), 10, true).await;
    let mut restricted = store.clone();
    if let Ok(access) = std::env::var("PP_BACKUP_TEST_PROBE_ACCESS_KEY_ID") {
        let credentials = aws_sdk_s3::config::Credentials::new(
            access,
            std::env::var("PP_BACKUP_TEST_PROBE_SECRET_ACCESS_KEY").unwrap(),
            None,
            None,
            "restricted MinIO test fixture",
        );
        restricted.client = Client::from_conf(
            store
                .client
                .config()
                .to_builder()
                .credentials_provider(credentials)
                .build(),
        );
        let denied = restricted
            .client
            .delete_object()
            .bucket(&store.bucket)
            .key(store.manifest_key(Uuid::new_v4(), Some(id)))
            .send()
            .await
            .unwrap_err();
        assert_eq!(denied.raw_response().unwrap().status().as_u16(), 403);
    }
    let host = host(&restricted).await;
    assert!(matches!(
        place(&host, id, 2, "old", (&initial, 1), None)
            .await
            .unwrap(),
        wire::CreateOutcome::Ready { .. }
    ));
    let previous = committed_capture(&host, &initial, 100).await;
    let pending = Uuid::new_v4();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            concat!(
                module_path!(),
                "::restart_before_manifest_put_settles_and_fences_the_empty_key"
            )
            .strip_prefix("pp_server::")
            .unwrap(),
        ])
        .env(CHILD_DIR, publication_dir(&host))
        .env(CHILD_KEY, publication_key(&host, id))
        .env(CHILD_ID, pending.to_string())
        .output()
        .unwrap();
    assert!(status.status.success(), "{status:?}");
    let saved =
        crate::backup::Publication::load(publication_dir(&host), &publication_key(&host, id))
            .unwrap()
            .unwrap();
    assert_eq!(saved.snapshot.unwrap().id, pending);

    // No generation-3 record exists. Its acknowledgment still covers the
    // unsettled generation-2 writer, including after that writer's exit.
    assert_eq!(
        supersede(&host, id, 3, Duration::from_secs(5)).await,
        unknown("upload_pending")
    );
    grace_elapsed(&host, pending);
    assert_eq!(
        supersede(&host, id, 3, Duration::from_secs(5)).await,
        known(previous, 2)
    );

    let mut manifest = initial.clone();
    manifest.id = pending;
    let generation = NonZeroU64::new(2).unwrap();
    let mut transfer = store.transfer().await.unwrap();
    assert!(
        transfer
            .commit_sequenced(&manifest, generation, Some(saved.sequence))
            .await
            .is_err()
    );
    transfer.release().await.unwrap();
    assert!(matches!(
        store.manifest(pending, Some(id)).await,
        Err(BackupError::Missing)
    ));
    let listed = store.list(None, Some(id)).await.unwrap();
    assert_eq!(listed.items.len(), 2);
    assert!(!listed.items.contains(&pending));
    let preview = store
        .preview_gc(store.cleanup_now().await.unwrap(), cleanup_policy(7, false))
        .await
        .unwrap();
    assert_eq!(preview.stored.snapshots, 2);
    assert!(
        !preview
            .objects
            .iter()
            .any(|entry| entry.object.key == store.manifest_key(pending, Some(id)))
    );

    let (older, _) = store.read_manifest(previous, Some(id)).await.unwrap();
    let successor = host_named(&store, "successor").await;
    assert!(matches!(
        place(&successor, id, 3, "replacement", (&older, 2), None)
            .await
            .unwrap(),
        wire::CreateOutcome::Ready { .. }
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires local MinIO"]
async fn publication_that_lands_after_not_found_wins_the_cutoff() {
    let store = create_bucket().await;
    let id = Uuid::new_v4();
    let initial = snapshot(&store, &placement(id, 1), 10, true).await;
    let host = host(&store).await;
    assert!(matches!(
        place(&host, id, 2, "old", (&initial, 1), None)
            .await
            .unwrap(),
        wire::CreateOutcome::Ready { .. }
    ));
    let _previous = committed_capture(&host, &initial, 100).await;
    let mut late = initial;
    late.id = Uuid::new_v4();
    let record = reserve_publication(&host, id, late.id);
    assert_eq!(
        supersede(&host, id, 3, Duration::from_secs(5)).await,
        unknown("upload_pending")
    );
    let mut transfer = store.transfer().await.unwrap();
    transfer
        .commit_sequenced(&late, NonZeroU64::new(2).unwrap(), Some(record.sequence))
        .await
        .unwrap();
    transfer.release().await.unwrap();
    assert_eq!(
        supersede(&host, id, 3, Duration::from_secs(5)).await,
        known(late.id, 2)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires local MinIO"]
async fn lost_record_recovers_sequence_and_deleted_archive_replays() {
    let store = create_bucket().await;
    let id = Uuid::new_v4();
    let initial = snapshot(&store, &placement(id, 1), 10, true).await;
    let host = host(&store).await;
    assert!(matches!(
        place(&host, id, 2, "old", (&initial, 1), None)
            .await
            .unwrap(),
        wire::CreateOutcome::Ready { .. }
    ));
    committed_capture(&host, &initial, 110).await;
    let older = committed_capture(&host, &initial, 100).await;
    std::fs::remove_file(publication_dir(&host).join(publication_key(&host, id))).unwrap();
    let newest = committed_capture(&host, &initial, 90).await;
    let (manifest, object) = store.read_manifest(newest, Some(id)).await.unwrap();
    assert_eq!(object.sequence().unwrap().unwrap().get(), 3);
    let successor = host_named(&store, "successor").await;
    assert!(matches!(
        place(&successor, id, 3, "replacement", (&manifest, 2), None)
            .await
            .unwrap(),
        wire::CreateOutcome::Ready { .. }
    ));
    assert_eq!(
        supersede(&host, id, 2, Duration::from_secs(5)).await,
        known(newest, 2)
    );
    host.runtime
        .store()
        .unwrap()
        .delete_placement(&target(id, 2, "replacement"))
        .unwrap();
    store
        .client
        .delete_object()
        .bucket(&store.bucket)
        .key(store.manifest_key(newest, Some(id)))
        .send()
        .await
        .unwrap();
    assert_eq!(
        supersede(&host, id, 2, Duration::from_secs(5)).await,
        known(older, 2)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires local MinIO"]
async fn inventory_checks_the_chosen_manifest_is_still_readable() {
    let store = create_bucket().await;
    let id = Uuid::new_v4();
    let older = snapshot(&store, &placement(id, 1), 10, true).await;
    let last = snapshot(&store, &placement(id, 1), 20, true).await;
    let rules = Arc::new(Rules::default());
    let endpoint = proxy(rules.clone()).await;
    let host = host(&via(&store, ACCOUNT, Some(endpoint)).await).await;
    *rules.missing_manifest.lock().unwrap() = Some(last.id);
    assert_eq!(
        supersede(&host, id, 1, Duration::from_secs(5)).await,
        unknown("storage_unavailable")
    );
    store
        .client
        .delete_object()
        .bucket(&store.bucket)
        .key(store.manifest_key(last.id, Some(id)))
        .send()
        .await
        .unwrap();
    assert_eq!(
        supersede(&host, id, 1, Duration::from_secs(5)).await,
        known(older.id, 1)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires local MinIO"]
async fn disabled_backup_leaves_the_final_snapshot_unknown() {
    let store = create_bucket().await;
    let id = Uuid::new_v4();
    snapshot(&store, &placement(id, 1), 10, true).await;
    let host = host_with_backup(&store, "replacement", false).await;
    assert_eq!(
        supersede(&host, id, 1, Duration::from_secs(5)).await,
        unknown("backups_disabled")
    );
}
