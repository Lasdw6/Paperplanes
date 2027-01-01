use super::{
    super::{
        s3::gc_fault_tests::{ACCOUNT, Fault, MemoryBucket, NOW, Write, bucket},
        tests::manifest,
    },
    *,
};
use pp_api::elastic::BlockReason;
use pp_vmm::{DiskLayout, FakeVmm};
use std::{
    io::{Seek as _, SeekFrom, Write as _},
    sync::atomic::AtomicU64,
};

const HALF_AN_HOUR_LATER: &str = "Wed, 21 Oct 2015 07:58:02 GMT";
const HOST: &str = "host-1";
const A_DAY_LATER: &str = "Thu, 22 Oct 2015 07:28:02 GMT";

/// Its sandbox has a disk until it is deleted.
struct Machine {
    vm: FakeVmm,
    staging: PathBuf,
    disk: Mutex<Option<u8>>,
    /// In blocks. Zero is a disk that is smaller than one block.
    size: AtomicU64,
    free_mib: AtomicU64,
    /// Nobody can read where its files are.
    lost_journal: AtomicBool,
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
    fn has_free_disk(&self, mib: u64) -> Result<bool, VmmError> {
        Ok(self.free_mib.load(Ordering::Acquire) >= mib)
    }
    fn final_disks(&self, discard: bool) -> Result<u32, VmmError> {
        Ok(pp_vmm::final_disks_in(&self.staging, discard).unwrap())
    }
    fn sleep_away(&self, _: Uuid) -> Result<Option<pp_vmm::SleepAway>, VmmError> {
        if self.lost_journal.load(Ordering::Acquire) {
            return Err(VmmError::Driver("damaged sleep journal".into()));
        }
        Ok(None)
    }
    fn capture_disk(&self, _: Uuid) -> Result<(pp_vmm::BackupDisk, DiskLayout, u64), VmmError> {
        let byte = self.disk.lock().unwrap();
        let byte = byte.ok_or_else(|| VmmError::Driver("no room".into()))?;
        let blocks = self.size.load(Ordering::Acquire);
        let layout = DiskLayout {
            bytes: if blocks == 0 { MIB } else { blocks * CHUNK },
            base_sha256: None,
        };
        let mut file = tempfile::NamedTempFile::new_in(&self.staging).unwrap();
        file.write_all(&block(byte)).unwrap();
        for index in 1..blocks {
            file.seek(SeekFrom::Start(index * CHUNK)).unwrap();
            file.write_all(&block(byte + index as u8)).unwrap();
        }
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
    host: Option<String>,
    dir: tempfile::TempDir,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.http.abort();
    }
}

fn new_service(store: &S3, rate: u64, full_verify: Duration) -> BackupService {
    BackupService::new(
        Some(store.clone()),
        Policy::default(),
        rate,
        rate,
        full_verify,
        DEFAULT_COORDINATION_STALE_SECONDS,
    )
}

fn service(store: &S3, dir: &Path) -> Arc<BackupService> {
    let mut service = new_service(store, 1024 * MIB, DEFAULT_FULL_VERIFY);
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
                size: AtomicU64::new(0),
                free_mib: AtomicU64::new(DEFAULT_SANDBOX_MIB),
                lost_journal: AtomicBool::new(false),
            }),
            source: manifest().source,
            host: None,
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
        self.capture_of(self.source.id, true).await
    }

    async fn capture_of(&self, id: Uuid, last: bool) -> Reply {
        let mut sandbox = self.source.clone();
        sandbox.id = id;
        self.call(Request::Capture {
            sandbox,
            sandbox_type: None,
            guest: manifest().guest,
            report_busy: true,
            distinguish_capture_busy: true,
            account: Some(ACCOUNT.into()),
            placement: self.host.clone().map(|host_id| CapturePlacement {
                generation: INITIAL_GENERATION,
                host_id,
            }),
            reuse_unchanged: true,
            remember: true,
            last,
        })
        .await
    }

    /// As the command on the server does it.
    async fn final_backups(&self, give_up: Option<GiveUp>) -> FinalBackups {
        self.final_backups_of(None, give_up).await
    }

    async fn final_backups_of(
        &self,
        owner: Option<Owner>,
        give_up: Option<GiveUp>,
    ) -> FinalBackups {
        match self.call(Request::FinalBackups { owner, give_up }).await {
            Reply::FinalBackups(finals) => finals,
            reply => panic!("{reply:?}"),
        }
    }

    /// The only kept backup, with its disk.
    fn kept(&self) -> Kept {
        let names = records(&self.service.finals_dir().unwrap()).unwrap();
        assert_eq!(names.len(), 1);
        self.service.load_final(&names[0]).unwrap()
    }

    fn make_loss_old(&self) {
        let dir = self.service.lost_dir().unwrap();
        let record = dir.join(&records(&dir).unwrap()[0]);
        let mut lost: Lost = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
        lost.at_ms -= SHOW_LOST_MS;
        fs::write(&record, serde_json::to_vec(&lost).unwrap()).unwrap();
    }

    async fn call(&self, request: Request) -> Reply {
        let (service, vmm): (_, Arc<dyn Vmm>) = (Arc::clone(&self.service), self.vmm.clone());
        tokio::task::spawn_blocking(move || service.call(&vmm, request))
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

    /// Without any help from the test.
    async fn all_stored(&self) {
        let stored = async {
            while self.counts().0 > 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(20), stored)
            .await
            .unwrap();
        // A backup stops waiting just before its files are removed, under the same lock.
        drop(self.service.change_final_files());
    }

    fn counts(&self) -> (u32, u32) {
        let (_, health) = self.service.status(false);
        (health.final_backups_waiting, health.final_backups_lost)
    }

    fn files(&self) -> usize {
        let count = |dir: PathBuf| fs::read_dir(dir).map_or(0, Iterator::count);
        count(self.vmm.staging.clone()) + count(self.service.finals_dir().unwrap())
    }

    /// Names of the files in one folder of the bucket.
    fn keys(&self, folder: &str) -> Vec<String> {
        let bucket = self.bucket.lock().unwrap();
        let folder = format!("/{folder}/");
        let keys = bucket.objects.keys().filter(|key| key.contains(&folder));
        keys.cloned().collect()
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
        assert!(waits > Instant::now() + Duration::from_secs(23 * 60 * 60));
        if restart {
            server.restart();
            assert_eq!(server.counts(), (1, 0));
            let blockers = server.service.retirement_blockers().unwrap();
            assert_eq!(blockers.count(BlockReason::FinalBackupWaiting), 1);
            server.try_again().await;
        }
        // It reads the disk again only after a cleanup has ended. After a start it may
        // not know yet which cleanup it waits for, and asks once more.
        let look = async |server: &Server| {
            poll(server).await;
            let service = Arc::clone(&server.service);
            let due = tokio::task::spawn_blocking(move || service.upload_finals());
            due.await.unwrap();
            server.bucket.lock().unwrap().writes().len()
        };
        let asked = look(&server).await;
        assert_eq!(look(&server).await, asked);
        let listed = server.service.jobs().front().cloned().unwrap();
        assert_eq!(listed.status, BackupStatus::Pending);
        assert_eq!(listed.source.id, server.source.id);

        server.bucket.lock().unwrap().storage_date = A_DAY_LATER;
        look(&server).await;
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

#[tokio::test(flavor = "multi_thread")]
async fn other_backups_and_restores_go_first() {
    let mut server = Server::new().await;
    let mut slow = new_service(&server.store, 16 * MIB, DEFAULT_FULL_VERIFY);
    slow.checks_dir = Some(server.dir.path().join("backup-checks"));
    server.service = Arc::new(slow);
    server.vmm.size.store(6, Ordering::Release);
    for _ in 0..3 {
        let reply = server.capture_of(Uuid::new_v4(), true).await;
        assert!(matches!(reply, Reply::Snapshot(_)), "{reply:?}");
    }
    // In the middle of an upload, a running sandbox gets its backup at once.
    let begun = async || {
        while server.keys("chunks").is_empty() {
            assert_ne!(server.service.transfer.available_permits(), 0);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), begun())
        .await
        .unwrap();
    let turn = server.service.transfer.try_acquire().unwrap();
    // One block can be on its way.
    tokio::time::sleep(Duration::from_millis(700)).await;
    let chunks = server.keys("chunks").len();
    assert!(chunks < 6, "{chunks}");
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(server.keys("chunks").len(), chunks);
    assert_eq!(server.counts(), (3, 0));
    drop(turn);
    let reply = server.capture_of(server.source.id, false).await;
    assert!(matches!(reply, Reply::Snapshot(_)), "{reply:?}");
    server.all_stored().await;
    assert_eq!(server.counts(), (0, 0));
}

#[tokio::test(flavor = "multi_thread")]
async fn there_is_a_pause_after_each_last_backup() {
    let server = Server::new().await;
    let turn = server.service.transfer.try_acquire().unwrap();
    for _ in 0..3 {
        let reply = server.capture_of(Uuid::new_v4(), true).await;
        assert!(matches!(reply, Reply::Snapshot(_)), "{reply:?}");
    }
    let began = Instant::now();
    drop(turn);
    server.all_stored().await;
    assert_eq!(server.counts(), (0, 0));
    assert!(began.elapsed() >= GAP * 2, "{:?}", began.elapsed());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_disk_is_kept_only_if_another_sandbox_still_fits() {
    let default = &pp_profile::built_in_profiles().unwrap()[0].resources;
    assert_eq!(u64::from(default.disk_mb.get()), DEFAULT_SANDBOX_MIB);
    for (free, kept) in [(DEFAULT_SANDBOX_MIB, 1), (DEFAULT_SANDBOX_MIB - 1, 0)] {
        let mut server = Server::new().await;
        server.vmm.free_mib.store(free, Ordering::Release);
        server.bucket.lock().unwrap().gone_after = Some((0, false));
        let reply = server.delete().await;
        // The delete goes on after this answer, as it does if the copy itself fails.
        let refused = matches!(reply, Reply::Error(BackupError::Capture));
        assert_eq!(refused, kept == 0, "{reply:?}");
        server.try_again().await;
        assert_eq!(server.counts(), (kept, 1 - kept));
        assert_eq!(server.files(), 2 * kept as usize);
        server.restart();
        assert_eq!(server.counts(), (kept, 1 - kept));
        let shown = server.service.jobs().front().cloned().unwrap();
        assert_eq!(shown.source.id, server.source.id);
        assert_eq!(shown.status == BackupStatus::Failed, kept == 0);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn waiting_backups_can_be_given_up_and_are_shown_as_lost() {
    let mut server = Server::new().await;
    server.bucket.lock().unwrap().gone_after = Some((0, false));
    let mut ids: Vec<_> = (0..3).map(|_| Uuid::new_v4()).collect();
    ids.sort_unstable();
    for id in &ids {
        server.capture_of(*id, true).await;
    }
    server.try_again().await;
    let seen = server.final_backups(None).await;
    assert_eq!((seen.waiting, seen.given_up), (3, 0));
    assert_eq!(seen.sandbox_ids, ids);
    assert!(seen.lost_sandbox_ids.is_empty());
    let unknown = GiveUp::Sandboxes(vec![Uuid::new_v4()]);
    assert_eq!(server.final_backups(Some(unknown)).await, seen);

    let second = GiveUp::Sandboxes(vec![ids[1]]);
    let one = server.final_backups(Some(second.clone())).await;
    assert_eq!((one.waiting, one.given_up), (2, 1));
    assert_eq!(one.sandbox_ids, [ids[0], ids[2]]);
    assert_eq!(one.lost_sandbox_ids, [ids[1]]);
    assert_eq!(server.files(), 4);
    // The same request again changes nothing.
    let again = server.final_backups(Some(second)).await;
    assert_eq!((again.waiting, again.given_up), (2, 0));
    server.restart();
    assert_eq!(server.counts(), (2, 1));
    assert_eq!(server.final_backups(None).await, again);
    let lost = |server: &Server| -> Vec<_> {
        let jobs = server.service.jobs();
        let lost = jobs
            .iter()
            .filter(|job| job.error == Some(BackupError::GivenUp));
        lost.map(|job| job.source.id).collect()
    };
    assert_eq!(lost(&server), [ids[1]]);

    // Nobody can read this one any more, and it must not keep the server either.
    let damaged = Uuid::new_v4();
    let dir = server.service.finals_dir().unwrap();
    fs::write(dir.join(damaged.to_string()), "{").unwrap();
    let disk = server.vmm.staging.join(format!("final-{damaged}"));
    fs::write(disk, "disk").unwrap();
    let all = server.final_backups(Some(GiveUp::All)).await;
    assert_eq!((all.waiting, all.given_up), (0, 3));
    assert_eq!(server.files(), 0);
    let blockers = server.service.retirement_blockers().unwrap();
    assert!(blockers.is_empty(), "{blockers:?}");
    server.restart();
    assert_eq!(server.counts(), (0, 3));
    assert_eq!(lost(&server).len(), 3);
    server.bucket.lock().unwrap().come_back();
    server.try_again().await;
    assert!(server.stored().await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn giving_up_ends_an_upload_that_is_running() {
    let mut server = Server::new().await;
    let mut slow = new_service(&server.store, 8 * MIB, DEFAULT_FULL_VERIFY);
    slow.checks_dir = Some(server.dir.path().join("backup-checks"));
    server.service = Arc::new(slow);
    server.vmm.size.store(8, Ordering::Release);
    server.delete().await;
    while server.keys("chunks").is_empty() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let all = server.final_backups(Some(GiveUp::All)).await;
    assert_eq!((all.waiting, all.given_up), (0, 1));
    let began = Instant::now();
    server.try_again().await;
    assert!(began.elapsed() < Duration::from_secs(3));
    assert_eq!(server.counts(), (0, 1));
    assert_eq!(server.files(), 0);
    assert!(server.keys("manifests").is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_backup_that_is_stored_after_all_is_not_shown_as_lost() {
    let server = Server::new().await;
    server.bucket.lock().unwrap().gone_after = Some((0, false));
    server.delete().await;
    server.try_again().await;
    let kept = server.kept();
    server.final_backups(Some(GiveUp::All)).await;
    assert_eq!(server.counts(), (0, 1));
    server.service.final_backup_ended(&kept, Ok(()));
    assert_eq!(server.counts(), (0, 0));
    assert_eq!(
        fs::read_dir(server.service.lost_dir().unwrap())
            .unwrap()
            .count(),
        0
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_upload_that_ends_while_it_is_given_up_has_one_outcome() {
    let mut server = Server::new().await;
    server.bucket.lock().unwrap().gone_after = Some((0, false));
    server.delete().await;
    server.try_again().await;
    let (service, kept) = (Arc::clone(&server.service), Arc::new(server.kept()));
    let (began, begun) = std::sync::mpsc::channel();
    *server.service.before_loss.lock().unwrap() = Some(Box::new(move |_| {
        let (service, kept, began) = (Arc::clone(&service), Arc::clone(&kept), began.clone());
        thread::spawn(move || {
            service.final_backup_ended(&kept, Ok(()));
            began.send(()).unwrap();
        });
        // Time enough to end now, if nothing holds it back.
        thread::sleep(Duration::from_millis(500));
    }));
    server.final_backups(Some(GiveUp::All)).await;
    tokio::task::spawn_blocking(move || begun.recv().unwrap())
        .await
        .unwrap();
    *server.service.before_loss.lock().unwrap() = None;
    for _ in 0..2 {
        assert_eq!(server.counts(), (0, 0));
        assert!(server.service.jobs().is_empty());
        assert_eq!(server.files(), 0);
        server.restart();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_backup_that_was_given_up_is_lost_only_if_the_storage_does_not_have_it() {
    let server = Server::new().await;
    server.bucket.lock().unwrap().writes.clear();
    server.delete().await;
    server.try_again().await;
    let steps = server.bucket.lock().unwrap().writes.len();
    let mut cases = tokio::task::JoinSet::new();
    for step in 0..steps {
        cases.spawn(given_up_after_write(step, false));
        cases.spawn(given_up_after_write(step, true));
    }
    let outcomes = cases.join_all().await;
    assert!(
        outcomes.contains(&0) && outcomes.contains(&1),
        "{outcomes:?}"
    );
}

/// Returns how many backups the storage has in the end.
async fn given_up_after_write(step: usize, restart: bool) -> usize {
    let mut server = Server::new().await;
    // The storage took this write, but its answer never came.
    server.bucket.lock().unwrap().gone_after = Some((step, true));
    server.delete().await;
    server.try_again().await;
    let sandbox = GiveUp::Sandboxes(vec![server.source.id]);
    server.final_backups(Some(sandbox)).await;
    if restart {
        server.restart();
    }
    server.bucket.lock().unwrap().come_back();
    server.try_again().await;
    let stored = server.stored().await.len();
    assert!(stored <= 1);
    assert_eq!(server.counts(), (0, 1 - stored as u32), "{step} {restart}");
    assert_eq!(server.files(), 0);
    stored
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restart_never_uploads_what_was_given_up() {
    let mut cases = tokio::task::JoinSet::new();
    for (old, renamed) in [(false, false), (false, true), (true, false), (true, true)] {
        cases.spawn(restart_after_giving_up(old, renamed));
    }
    cases.join_all().await;
}

async fn restart_after_giving_up(old: bool, renamed: bool) {
    let mut server = Server::new().await;
    server.bucket.lock().unwrap().gone_after = Some((0, false));
    server.delete().await;
    server.try_again().await;
    let mut kept = server.kept();
    let path = kept.disk.clone().unwrap();
    let disk = fs::read(&path).unwrap();
    server.final_backups(Some(GiveUp::All)).await;
    assert_eq!(server.files(), 0);

    // The process stopped after it had recorded the loss, before it removed the files.
    // In the second case it had stopped during `rename_final` before.
    fs::write(&path, disk).unwrap();
    if renamed {
        kept.manifest.id = Uuid::new_v4();
    }
    let dir = server.service.finals_dir().unwrap();
    write_record(&dir, &kept.manifest.id.to_string(), &kept).unwrap();
    let lost_dir = server.service.lost_dir().unwrap();
    if old {
        server.make_loss_old();
    }
    server.bucket.lock().unwrap().come_back();
    for _ in 0..2 {
        server.restart();
        server.try_again().await;
        let at = format!("{old} {renamed}");
        assert_eq!(server.counts(), (0, u32::from(!old)), "{at}");
        assert!(server.stored().await.is_empty(), "{at}");
        assert_eq!(server.files(), 0, "{at}");
        assert_eq!(records(&lost_dir).unwrap().len(), usize::from(!old));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_disk_that_cannot_be_removed_is_tried_again_and_never_uploaded() {
    for restart in [false, true] {
        let mut server = Server::new().await;
        server.bucket.lock().unwrap().gone_after = Some((0, false));
        server.delete().await;
        server.try_again().await;
        let disk = server.kept().disk.unwrap();
        // The system refuses to remove this as a file.
        fs::remove_file(&disk).unwrap();
        fs::create_dir(&disk).unwrap();
        let sandbox = GiveUp::Sandboxes(vec![server.source.id]);
        let seen = server.final_backups(Some(sandbox)).await;
        assert_eq!((seen.waiting, seen.given_up), (0, 1));
        server.bucket.lock().unwrap().come_back();
        if restart {
            server.restart();
        }
        server.try_again().await;
        assert_eq!(server.counts(), (0, 1));
        assert_eq!(server.files(), 2);
        fs::remove_dir(&disk).unwrap();
        fs::write(&disk, block(7)).unwrap();
        server.try_again().await;
        assert_eq!(server.files(), 0);
        assert!(server.stored().await.is_empty());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_old_loss_is_remembered_until_its_disk_is_gone() {
    let mut server = Server::new().await;
    server.bucket.lock().unwrap().gone_after = Some((0, false));
    server.delete().await;
    server.try_again().await;
    let disk = server.kept().disk.unwrap();
    fs::remove_file(&disk).unwrap();
    fs::create_dir(&disk).unwrap();
    let sandbox = GiveUp::Sandboxes(vec![server.source.id]);
    server.final_backups(Some(sandbox)).await;
    server.make_loss_old();
    server.restart();
    assert_eq!(server.counts(), (0, 0));
    // Now it could be uploaded again.
    fs::remove_dir(&disk).unwrap();
    fs::write(&disk, block(7)).unwrap();
    server.restart();
    server.bucket.lock().unwrap().come_back();
    server.try_again().await;
    assert!(server.stored().await.is_empty());
    assert_eq!(server.files(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_given_up_if_that_cannot_be_recorded() {
    let server = Server::new().await;
    server.bucket.lock().unwrap().gone_after = Some((0, false));
    server.delete().await;
    server.try_again().await;
    let lost = server.service.lost_dir().unwrap();
    fs::write(&lost, "").unwrap();
    let request = Request::FinalBackups {
        owner: None,
        give_up: Some(GiveUp::All),
    };
    let reply = server.call(request).await;
    assert!(
        matches!(reply, Reply::Error(BackupError::Capture)),
        "{reply:?}"
    );
    assert_eq!(server.counts(), (1, 0));
    assert_eq!(server.files(), 2);
    server.bucket.lock().unwrap().come_back();
    server.try_again().await;
    assert_eq!(server.stored().await.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn another_account_neither_gets_nor_sees_a_last_backup() {
    let owner = |account: &str, host: &str| {
        Some(Owner {
            account: Some(account.into()),
            host: Some(host.into()),
        })
    };
    let mut server = Server::new().await;
    server.host = Some(HOST.into());
    server.bucket.lock().unwrap().gone_after = Some((0, false));
    server.delete().await;
    server.try_again().await;
    server.bucket.lock().unwrap().come_back();
    let other = "another-account";
    let own = server.store.clone();
    server.store = own.clone().for_account(other);
    server.restart();
    server.bucket.lock().unwrap().writes.clear();
    server.try_again().await;
    assert!(server.bucket.lock().unwrap().writes.is_empty());
    assert_eq!(server.files(), 2);
    // It stays visible on the server.
    assert_eq!(server.counts(), (1, 0));
    assert!(server.service.status(false).1.check.degraded);

    let sandbox = server.source.id;
    let asked = [
        (None, 1),
        (owner(ACCOUNT, HOST), 1),
        (owner(other, HOST), 0),
        (owner(ACCOUNT, "host-2"), 0),
    ];
    for (owner, waiting) in asked.clone() {
        let seen = server.final_backups_of(owner, None).await;
        assert_eq!(seen.sandbox_ids, vec![sandbox; waiting]);
        assert_eq!(seen.waiting, waiting as u32);
    }

    server.store = own;
    server.restart();
    server.try_again().await;
    assert_eq!(server.counts(), (0, 0));
    assert_eq!(server.stored().await.len(), 1);

    // The same for lost ones.
    *server.vmm.disk.lock().unwrap() = None;
    server.capture().await;
    for restart in [false, true] {
        if restart {
            server.restart();
        }
        for (owner, lost) in asked.clone() {
            let seen = server.final_backups_of(owner, None).await;
            assert_eq!(seen.lost_sandbox_ids, vec![sandbox; lost]);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cleanup_that_ends_during_an_upload_does_not_cost_a_day() {
    let mut server = Server::new().await;
    // The first block of a larger disk.
    let mut first = block(7);
    first.resize(CHUNK as usize, 0);
    server.store.lose_cleanup_of(&first, &server.bucket).await;
    let mut slow = new_service(&server.store, 16 * MIB, DEFAULT_FULL_VERIFY);
    slow.checks_dir = Some(server.dir.path().join("backup-checks"));
    server.service = Arc::new(slow);
    server.bucket.lock().unwrap().storage_date = HALF_AN_HOUR_LATER;
    server.service.poll_coordination().await;
    assert_eq!(server.service.unfinished_cleanups().unwrap().0, 1);
    server.vmm.size.store(8, Ordering::Release);
    server.delete().await;
    while server.keys("chunks").len() < 3 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    server.bucket.lock().unwrap().storage_date = A_DAY_LATER;
    server.service.poll_coordination().await;
    assert_eq!(server.service.unfinished_cleanups(), Some((0, None)));
    assert!(server.keys("manifests").is_empty());
    server.all_stored().await;
    assert_eq!(server.keys("manifests").len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn two_records_of_one_disk_end_with_one_backup() {
    let mut server = Server::new().await;
    server.bucket.lock().unwrap().gone_after = Some((0, false));
    server.delete().await;
    server.try_again().await;
    // A crash during `rename_final`.
    let dir = server.service.finals_dir().unwrap();
    let old = records(&dir).unwrap().pop().unwrap();
    let mut kept = server.service.load_final(&old).unwrap();
    kept.manifest.id = Uuid::new_v4();
    write_record(&dir, &kept.manifest.id.to_string(), &kept).unwrap();
    server.restart();
    assert_eq!(server.counts(), (2, 0));
    server.bucket.lock().unwrap().come_back();
    server.try_again().await;
    assert_eq!(server.counts(), (0, 0));
    assert_eq!(server.files(), 0);
    assert!(server.service.jobs().is_empty());
    assert_eq!(server.stored().await.len(), 1);
    assert!(server.service.retirement_blockers().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_backup_that_cannot_be_recorded_as_accepted_is_still_kept() {
    let server = Server::new().await;
    let checks = server.dir.path().join("backup-checks");
    fs::create_dir(&checks).unwrap();
    fs::write(checks.join("accepted"), "").unwrap();
    server.bucket.lock().unwrap().gone_after = Some((0, false));
    let reply = server.delete().await;
    assert!(matches!(reply, Reply::Snapshot(_)), "{reply:?}");
    assert_eq!(server.counts(), (1, 0));
    server.bucket.lock().unwrap().come_back();
    server.try_again().await;
    assert_eq!(server.stored().await.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_process_finds_and_stores_what_was_kept() {
    let mut server = Server::new().await;
    server.bucket.lock().unwrap().gone_after = Some((0, false));
    server.delete().await;
    server.try_again().await;
    server.service.stop();
    server.bucket.lock().unwrap().come_back();
    let started = new_service(&server.store, 1024 * MIB, DEFAULT_FULL_VERIFY);
    server.service = started.start(server.dir.path());
    server.all_stored().await;
    assert_eq!(server.stored().await.len(), 1);
    assert_eq!(server.files(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unchanged_disk_is_no_backup_while_a_cleanup_may_still_delete_its_blocks() {
    for interrupted in [false, true] {
        let mut server = Server::new().await;
        // Every check asks the storage again.
        let mut service = new_service(&server.store, 1024 * MIB, Duration::ZERO);
        service.checks_dir = Some(server.dir.path().join("backup-checks"));
        server.service = Arc::new(service);
        server.source.state = SandboxState::Dead;
        server.capture_of(server.source.id, true).await;
        server.all_stored().await;
        assert_eq!(server.stored().await.len(), 1);
        if interrupted {
            let key = format!("chunks/{}", checksum(&block(7)));
            server.store.lose_cleanup(&key).await;
        }
        server.capture_of(server.source.id, true).await;
        server.try_again().await;
        assert_eq!(server.counts(), (u32::from(interrupted), 0));
        let stored = if interrupted { 1 } else { 2 };
        assert_eq!(server.stored().await.len(), stored);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_older_backup_that_disappears_is_never_the_last_one() {
    let mut server = Server::new().await;
    server.vmm.size.store(8, Ordering::Release);
    server.capture().await;
    server.all_stored().await;
    assert_eq!(server.keys("manifests").len(), 1);
    // The same disk, and the storage was checked a moment ago.
    let mut slow = new_service(&server.store, 16 * MIB, DEFAULT_FULL_VERIFY);
    slow.checks_dir = Some(server.dir.path().join("backup-checks"));
    server.service = Arc::new(slow);
    server.delete().await;
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(server.counts(), (1, 0), "it still reads the disk");
    for key in server.keys("manifests") {
        server.bucket.lock().unwrap().objects.remove(&key);
    }
    server.all_stored().await;
    assert_eq!(server.keys("manifests").len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_backup_does_not_hold_the_server_after_a_crash() {
    let mut server = Server::new().await;
    server.bucket.lock().unwrap().gone_after = Some((0, false));
    server.delete().await;
    server.try_again().await;
    let name = server.kept().manifest.id.to_string();
    let accepted = server.dir.path().join("backup-checks/accepted").join(name);
    let receipt = fs::read(&accepted).unwrap();
    server.final_backups(Some(GiveUp::All)).await;
    assert!(!accepted.exists());
    // The process stopped after it had recorded the loss, before it removed this.
    fs::write(&accepted, &receipt).unwrap();
    server.restart();
    assert!(!accepted.exists());
    // Or it could not remove it.
    fs::write(&accepted, &receipt).unwrap();
    assert!(server.service.retirement_blockers().unwrap().is_empty());
    assert!(!accepted.exists());
    assert_eq!(server.counts(), (0, 1));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_damaged_record_does_not_end_an_accepted_backup() {
    let mut server = Server::new().await;
    server.bucket.lock().unwrap().gone_after = Some((0, false));
    server.delete().await;
    server.try_again().await;
    let id = server.kept().manifest.id;
    let name = id.to_string();
    let accepted = server.dir.path().join("backup-checks/accepted").join(&name);
    let record = server.service.finals_dir().unwrap().join(&name);
    fs::write(record, "{").unwrap();
    server.restart();
    assert_eq!(server.counts(), (0, 1));
    assert!(server.service.jobs().is_empty());
    let service = Arc::clone(&server.service);
    let unsettled = tokio::task::spawn_blocking(move || service.unsettled_accepted().unwrap());
    assert_eq!(unsettled.await.unwrap(), 1);
    assert!(accepted.exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cleanup_that_was_never_seen_does_not_cost_a_day() {
    let server = Server::new().await;
    server.service.poll_coordination().await;
    assert_eq!(server.service.unfinished_cleanups(), Some((0, None)));
    let block = block(7);
    server.store.lose_cleanup_of(&block, &server.bucket).await;
    // Another server ends its lock, and later its list.
    let other = service(&server.store, server.dir.path());
    server.bucket.lock().unwrap().storage_date = HALF_AN_HOUR_LATER;
    other.poll_coordination().await;
    assert_eq!(other.unfinished_cleanups().unwrap().0, 1);
    server.delete().await;
    server.try_again().await;
    assert_eq!(server.counts(), (1, 0));
    {
        let finals = server.service.finals();
        let waiting = finals.waiting.values().next().unwrap();
        assert!(waiting.refused_for.is_some());
        assert!(waiting.next <= Instant::now() + LAST_RETRY);
    }
    server.bucket.lock().unwrap().storage_date = A_DAY_LATER;
    other.poll_coordination().await;
    assert_eq!(other.unfinished_cleanups(), Some((0, None)));
    server.try_again().await;
    assert_eq!(server.stored().await.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_long_list_of_jobs_keeps_what_is_waiting() {
    let server = Server::new().await;
    server.bucket.lock().unwrap().gone_after = Some((0, false));
    server.delete().await;
    server.try_again().await;
    let waiting = server.service.jobs()[0].id;
    let mut jobs = server.service.jobs();
    for _ in 0..200 {
        let mut job = jobs.back().unwrap().clone();
        job.id = Uuid::new_v4();
        jobs.push_front(job);
    }
    server.service.shorten(&mut jobs);
    assert_eq!(jobs.len(), 129);
    assert_eq!(jobs.back().unwrap().id, waiting);
}

#[test]
fn kept_disks_can_be_removed_after_backups_were_turned_off() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["final-1", "final-2", "other"] {
        fs::write(dir.path().join(name), "disk").unwrap();
    }
    let vmm = Machine {
        vm: FakeVmm::default(),
        staging: dir.path().to_owned(),
        disk: Mutex::default(),
        size: AtomicU64::new(0),
        free_mib: AtomicU64::new(0),
        lost_journal: AtomicBool::new(false),
    };
    for (give_up, expected) in [(None, (2, 0)), (Some(GiveUp::All), (0, 2)), (None, (0, 0))] {
        // Nobody knows whose they are.
        let owner = Owner::default();
        let asked = final_disks_without_backups(&vmm, Some(&owner), give_up.as_ref());
        assert!(matches!(asked, Reply::Error(BackupError::Disabled)));
        let Reply::FinalBackups(seen) = final_disks_without_backups(&vmm, None, give_up.as_ref())
        else {
            panic!("no answer");
        };
        assert_eq!((seen.waiting, seen.given_up), expected);
    }
    let one = GiveUp::Sandboxes(vec![Uuid::nil()]);
    let one = final_disks_without_backups(&vmm, None, Some(&one));
    assert!(matches!(one, Reply::Error(BackupError::Disabled)));
    assert!(dir.path().join("other").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_disk_without_a_readable_journal_still_gets_its_last_backup() {
    let server = Server::new().await;
    server.vmm.lost_journal.store(true, Ordering::Release);
    assert!(matches!(server.delete().await, Reply::Snapshot(_)));
    server.all_stored().await;
    assert_eq!(server.stored().await.len(), 1);
    assert_eq!(server.counts(), (0, 0));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_backup_by_hand_that_fails_before_its_upload_shows_in_the_health() {
    use pp_api::BackupHealthStatus;

    let server = Server::new().await;
    let health = || server.service.status(false).1.check;
    assert_eq!(health().status, BackupHealthStatus::Off);
    // The old record of the last check cannot be removed.
    let id = server.source.id;
    let record = server.dir.path().join("backup-checks").join(id.to_string());
    fs::create_dir_all(&record).unwrap();
    let Reply::Snapshot(accepted) = server.capture_of(id, false).await else {
        panic!("not accepted");
    };
    let failed = || {
        let jobs = server.service.jobs();
        let job = jobs.iter().find(|job| job.id == accepted.id).unwrap();
        job.status == BackupStatus::Failed
    };
    tokio::time::timeout(Duration::from_secs(20), async {
        while !failed() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(health().status, BackupHealthStatus::Failed);
    assert_eq!(health().consecutive_failures, 1);

    fs::remove_dir(&record).unwrap();
    // The failed one may not have given back its turn yet.
    drop(server.service.transfer.acquire().await.unwrap());
    let accepted = server.capture_of(id, false).await;
    assert!(matches!(accepted, Reply::Snapshot(_)), "{accepted:?}");
    tokio::time::timeout(Duration::from_secs(20), async {
        while health().status != BackupHealthStatus::Off {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}
