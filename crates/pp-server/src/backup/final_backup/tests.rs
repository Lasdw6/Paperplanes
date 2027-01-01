use super::{
    super::{
        s3::gc_fault_tests::{ACCOUNT, Fault, MemoryBucket, NOW, Write, bucket},
        tests::manifest,
    },
    *,
};
use pp_vmm::{DiskLayout, FakeVmm};
use std::io::{Seek as _, SeekFrom, Write as _};

const HALF_AN_HOUR_LATER: &str = "Wed, 21 Oct 2015 07:58:02 GMT";
const A_DAY_LATER: &str = "Thu, 22 Oct 2015 07:28:02 GMT";

/// Its sandbox has a disk until it is deleted.
struct Machine {
    vm: FakeVmm,
    staging: PathBuf,
    disk: Mutex<Option<u8>>,
}

impl Vmm for Machine {
    fn capabilities(&self) -> pp_vmm::Capabilities {
        self.vm.capabilities()
    }
    fn prepare_image(&self, guest: &Guest) -> Result<pp_vmm::PreparedImage, VmmError> {
        self.vm.prepare_image(guest)
    }
    fn create(&self, id: Uuid, config: &pp_vmm::MachineConfig) -> Result<(), VmmError> {
        self.vm.create(id, config)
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
    fn restore(&self, id: Uuid, snapshot: &pp_vmm::Snapshot) -> Result<(), VmmError> {
        self.vm.restore(id, snapshot)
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
    fn capture_disk(&self, _: Uuid) -> Result<(pp_vmm::BackupDisk, DiskLayout, u64), VmmError> {
        let byte = self.disk.lock().unwrap();
        let byte = byte.ok_or_else(|| VmmError::Driver("no room".into()))?;
        let layout = DiskLayout {
            bytes: MIB,
            base_sha256: None,
        };
        let mut file = tempfile::NamedTempFile::new_in(&self.staging).unwrap();
        file.write_all(&block(byte)).unwrap();
        file.as_file().set_len(layout.bytes).unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        Ok((
            pp_vmm::BackupDisk::from_staged_file(file),
            layout,
            NOW as u64,
        ))
    }
}

fn block(byte: u8) -> Vec<u8> {
    vec![byte; MIB as usize]
}

struct Server {
    service: Arc<BackupService>,
    store: S3,
    bucket: Arc<Mutex<MemoryBucket>>,
    http: tokio::task::JoinHandle<()>,
    vmm: Arc<Machine>,
    source: Sandbox,
    dir: tempfile::TempDir,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.http.abort();
    }
}

fn service(store: &S3, dir: &Path) -> Arc<BackupService> {
    let mut service = BackupService::new(
        Some(store.clone()),
        Policy::default(),
        1024 * MIB,
        1024 * MIB,
        DEFAULT_FULL_VERIFY,
        DEFAULT_COORDINATION_STALE_SECONDS,
    );
    service.checks_dir = Some(dir.join("backup-checks"));
    service.find_final_backups().unwrap();
    Arc::new(service)
}

impl Server {
    async fn new() -> Self {
        let (store, bucket, http) = bucket(Write::Other, Fault::RefuseFor(Duration::ZERO)).await;
        let store = store.for_account(ACCOUNT);
        bucket.lock().unwrap().objects.clear();
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join("snapshots");
        fs::create_dir(&staging).unwrap();
        Self {
            service: service(&store, dir.path()),
            store,
            bucket,
            http,
            vmm: Arc::new(Machine {
                vm: FakeVmm::default(),
                staging,
                disk: Mutex::new(Some(7)),
            }),
            source: manifest().source,
            dir,
        }
    }

    /// The process is gone, and a new one starts.
    fn restart(&mut self) {
        self.service.stopping.store(true, Ordering::Release);
        self.service = service(&self.store, self.dir.path());
    }

    async fn delete(&self) -> Reply {
        let reply = self.capture().await;
        *self.vmm.disk.lock().unwrap() = None;
        reply
    }

    async fn capture(&self) -> Reply {
        let request = Request::Capture {
            sandbox: self.source.clone(),
            sandbox_type: None,
            guest: manifest().guest,
            report_busy: true,
            distinguish_capture_busy: true,
            account: Some(ACCOUNT.into()),
            placement: None,
            reuse_unchanged: true,
            remember: true,
            last: true,
        };
        let (service, vmm) = (Arc::clone(&self.service), Arc::clone(&self.vmm));
        tokio::task::spawn_blocking(move || service.call(&*vmm, request))
            .await
            .unwrap()
    }

    /// Everything that is waiting has had one more try.
    async fn try_again(&self) {
        let service = Arc::clone(&self.service);
        tokio::task::spawn_blocking(move || {
            // The first try may still be running.
            drop(service.final_worker.lock().unwrap());
            for waiting in service.finals().waiting.values_mut() {
                waiting.next = Instant::now();
            }
            service.upload_finals();
        })
        .await
        .unwrap();
    }

    fn counts(&self) -> (u32, u32) {
        let (_, health) = self.service.status(false);
        (health.final_backups_waiting, health.final_backups_lost)
    }

    fn files(&self) -> usize {
        let count = |dir: PathBuf| fs::read_dir(dir).map_or(0, Iterator::count);
        count(self.vmm.staging.clone()) + count(self.service.finals_dir().unwrap())
    }

    /// The backups of the sandbox in the bucket, if all of their blocks are there.
    async fn stored(&self) -> Vec<Manifest> {
        let keys: Vec<_> = {
            let bucket = self.bucket.lock().unwrap();
            let keys = bucket.objects.keys();
            keys.filter(|key| key.contains(&format!("/{}/", self.source.id)))
                .filter(|key| key.ends_with(".json") && key.contains("manifests"))
                .cloned()
                .collect()
        };
        let mut stored = Vec::new();
        for key in keys {
            let data = self.bucket.lock().unwrap().objects[&key].1.clone();
            let backup: Manifest = serde_json::from_slice(&data).unwrap();
            assert_eq!(backup.chunks[0].sha256, checksum(&block(7)));
            assert!(self.store.has_blocks_of(&backup).await);
            stored.push(backup);
        }
        stored
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_last_backup_waits_for_a_dead_cleanup_and_survives_a_restart() {
    for (restart, holds_lock) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut server = Server::new().await;
        // The manager died with its lock while it deleted the block of this disk.
        server
            .store
            .lose_cleanup_of(&block(7), &server.bucket)
            .await;
        let poll = async |server: &Server| server.service.poll_coordination().await;
        if !holds_lock {
            server.bucket.lock().unwrap().storage_date = HALF_AN_HOUR_LATER;
            poll(&server).await;
        }
        let reply = server.delete().await;
        let Reply::Snapshot(snapshot) = reply else {
            panic!("{reply:?}");
        };
        assert_eq!(snapshot.status, BackupStatus::Pending);
        if holds_lock {
            server.bucket.lock().unwrap().storage_date = HALF_AN_HOUR_LATER;
            poll(&server).await;
        }
        server.try_again().await;
        assert_eq!(server.counts(), (1, 0));
        assert_eq!(server.files(), 2);
        assert!(server.stored().await.is_empty());
        let waits = server
            .service
            .finals()
            .waiting
            .values()
            .next()
            .unwrap()
            .next;
        assert!(waits > Instant::now() + Duration::from_secs(50 * 60));
        if restart {
            server.restart();
            assert_eq!(server.counts(), (1, 0));
            let blockers = server.service.retirement_blockers().unwrap();
            assert!(!blockers.is_empty());
        }
        let listed = server.service.jobs().front().cloned().unwrap();
        assert_eq!(listed.status, BackupStatus::Pending);
        assert_eq!(listed.source.id, server.source.id);

        server.bucket.lock().unwrap().storage_date = A_DAY_LATER;
        poll(&server).await;
        server.try_again().await;
        assert_eq!(server.counts(), (0, 0));
        assert_eq!(server.stored().await.len(), 1);
        assert_eq!(server.files(), 0);
        assert!(server.service.jobs().is_empty());
        assert_eq!(server.bucket.lock().unwrap().deliver_held(), 0);
        assert_eq!(server.stored().await.len(), 1);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_last_backup_arrives_wherever_storage_or_the_server_stops() {
    let server = Server::new().await;
    server.bucket.lock().unwrap().writes.clear();
    server.delete().await;
    server.try_again().await;
    assert_eq!(server.stored().await.len(), 1);
    let steps = server.bucket.lock().unwrap().writes.len();
    assert!(steps >= 4, "{steps}");
    let mut runs = tokio::task::JoinSet::new();
    for step in 0..steps {
        for (stored, restart) in [(false, false), (false, true), (true, false), (true, true)] {
            runs.spawn(async move {
                let mut server = Server::new().await;
                server.bucket.lock().unwrap().gone_after = Some((step, stored));
                server.delete().await;
                server.try_again().await;
                if restart {
                    server.restart();
                }
                server.bucket.lock().unwrap().come_back();
                for _ in 0..3 {
                    server.try_again().await;
                }
                let at = format!("{step} {stored} {restart}");
                assert_eq!(server.counts(), (0, 0), "{at}");
                assert_eq!(server.files(), 0, "{at}");
                assert_eq!(server.stored().await.len(), 1, "{at}");
                assert!(server.service.jobs().is_empty(), "{at}");
            });
        }
    }
    while let Some(run) = runs.join_next().await {
        run.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_delete_does_not_wait_for_another_upload() {
    let server = Server::new().await;
    let turn = Arc::clone(&server.service.transfer).acquire_owned().await;
    let reply = server.delete().await;
    assert!(matches!(reply, Reply::Snapshot(_)), "{reply:?}");
    assert_eq!(server.counts(), (1, 0));
    drop(turn);
    server.try_again().await;
    assert_eq!(server.stored().await.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repeated_delete_of_a_stopped_sandbox_copies_its_disk_once() {
    let mut server = Server::new().await;
    server.bucket.lock().unwrap().gone_after = Some((0, false));
    for (state, copies) in [(SandboxState::Running, 2), (SandboxState::Dead, 3)] {
        server.source.state = state;
        for _ in 0..2 {
            let reply = server.capture().await;
            assert!(matches!(reply, Reply::Snapshot(_)), "{reply:?}");
        }
        assert_eq!(server.counts(), (copies, 0));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_last_backup_that_cannot_be_kept_is_tried_once_and_a_loss_is_shown() {
    for reaches_storage in [true, false] {
        let server = Server::new().await;
        // No place for the record.
        let checks = server.dir.path().join("backup-checks");
        fs::create_dir(&checks).unwrap();
        fs::write(checks.join(DIRECTORY), "").unwrap();
        if !reaches_storage {
            server.bucket.lock().unwrap().gone_after = Some((0, false));
        }
        server.capture().await;
        let ended = async || {
            let pending = |job: &StateSnapshot| job.status == BackupStatus::Pending;
            while server.service.jobs().iter().any(pending) || server.files() > 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(20), ended())
            .await
            .unwrap();
        assert_eq!(server.stored().await.len(), usize::from(reaches_storage));
        assert_eq!(server.counts(), (0, u32::from(!reaches_storage)));
    }

    // No room for the copy itself.
    let mut server = Server::new().await;
    *server.vmm.disk.lock().unwrap() = None;
    let reply = server.capture().await;
    assert!(
        matches!(reply, Reply::Error(BackupError::Capture)),
        "{reply:?}"
    );
    assert_eq!(server.counts(), (0, 1));
    let shown = server.service.jobs().front().cloned().unwrap();
    assert_eq!(shown.status, BackupStatus::Failed);
    assert_eq!(shown.source.id, server.source.id);
    let (_, health) = server.service.status(false);
    assert!(health.check.degraded);

    // A restart does not hide it, but after a week it is old news.
    server.restart();
    assert_eq!(server.counts(), (0, 1));
    assert_eq!(server.service.jobs().front(), Some(&shown));
    let record = server
        .service
        .lost_dir()
        .unwrap()
        .join(shown.id.to_string());
    let mut lost: Lost = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
    lost.at_ms -= SHOW_LOST_MS;
    fs::write(&record, serde_json::to_vec(&lost).unwrap()).unwrap();
    server.restart();
    assert_eq!(server.counts(), (0, 0));
    assert!(!record.exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_start_copes_with_what_a_crash_left() {
    let mut server = Server::new().await;
    server.bucket.lock().unwrap().gone_after = Some((0, false));
    server.delete().await;
    server.try_again().await;
    let dir = server.service.finals_dir().unwrap();
    fs::write(dir.join(".unfinished"), "{").unwrap();
    fs::write(dir.join(Uuid::new_v4().to_string()), "{").unwrap();
    server.restart();
    // One is damaged, and nobody can tell which disk it was for.
    assert_eq!(server.counts(), (1, 1));

    // The record was saved, but the delete did not go on.
    let kept = fs::read_dir(&server.vmm.staging).unwrap().next().unwrap();
    fs::remove_file(kept.unwrap().path()).unwrap();
    server.restart();
    assert_eq!(server.counts(), (0, 1));
    assert!(server.service.jobs().is_empty());
}
