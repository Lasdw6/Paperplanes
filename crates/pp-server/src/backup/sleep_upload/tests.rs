use super::{
    super::{
        s3::gc_fault_tests::{ACCOUNT, Fault, MemoryBucket, NOW, Write, bucket},
        sleep_copy::fixtures,
        tests::manifest,
    },
    *,
};
use pp_vmm::{ArrivingFiles, FakeVmm, SleepAway, SleepNeeds, SleepReturn};
use std::io::{Seek as _, SeekFrom, Write as _};

pub(in crate::backup) use crate::backup::s3::gc_fault_tests::ACCOUNT as ACCOUNT_ID;

const PARKED_AT_MS: u64 = 5;
const GENERATION: NonZeroU64 = NonZeroU64::new(3).unwrap();

type Hook = Box<dyn FnMut(&Sleep) + Send>;

/// A sleeping sandbox with memory and a place for the server's notes.
pub(in crate::backup) struct Sleep {
    pub(in crate::backup) memory: Vec<u8>,
    pub(in crate::backup) state: Vec<u8>,
    /// It woke or was deleted.
    pub(in crate::backup) awake: AtomicBool,
    /// It wakes while S3 proves the copy.
    pub(in crate::backup) wakes_during_proof: AtomicBool,
    /// The server has no room for it.
    pub(in crate::backup) full: AtomicBool,
    /// The file for which the disk has no room in the middle of a download.
    pub(in crate::backup) no_room_for: Mutex<Option<&'static str>>,
    unfinished: std::sync::atomic::AtomicUsize,
    /// A way back waits until the node looks where the files are, and ends before it answers.
    pub(in crate::backup) returns_during_a_look: AtomicBool,
    /// Its files cannot be removed right now.
    pub(in crate::backup) keeps_files: AtomicBool,
    /// Its files leave right before its disk is read.
    pub(in crate::backup) leaves_during_capture: AtomicBool,
    /// As in the journal.
    away: Mutex<Option<SleepAway>>,
    arrived: Mutex<Option<Arrived>>,
    damaged: AtomicBool,
    notes: Mutex<Vec<SleepCopyNote>>,
    /// Saves of the notes that still succeed.
    saves: std::sync::atomic::AtomicUsize,
    /// Called before each piece of memory.
    before_piece: Mutex<Option<Hook>>,
}

/// The files that came back from S3.
#[derive(Clone)]
pub(in crate::backup) struct Arrived {
    pub(in crate::backup) disk: Vec<u8>,
    pub(in crate::backup) memory: Option<(Vec<u8>, Vec<u8>)>,
}

impl Sleep {
    pub(in crate::backup) fn away(&self) -> Option<SleepAway> {
        self.away.lock().unwrap().clone()
    }

    pub(in crate::backup) fn set_away(&self, away: SleepAway) {
        *self.away.lock().unwrap() = Some(away);
    }

    pub(in crate::backup) fn stage(&self) -> Option<AwayStage> {
        self.away().map(|away| away.stage)
    }

    pub(in crate::backup) fn arrived(&self) -> Arrived {
        self.arrived.lock().unwrap().clone().unwrap()
    }

    pub(in crate::backup) fn has_arrived(&self) -> bool {
        self.arrived.lock().unwrap().is_some()
    }

    pub(in crate::backup) fn fail_to_finish(&self, times: usize) {
        self.unfinished.store(times, Ordering::Release);
    }

    pub(in crate::backup) fn disk(self: &Arc<Self>) -> Vec<u8> {
        std::fs::read(self.image().disk.file.path()).unwrap()
    }

    /// Three pieces of memory, of which the middle one is zero and the last one short.
    pub(in crate::backup) fn new() -> Arc<Self> {
        let mut memory = vec![0; 2 * PIECE as usize + 100];
        memory[7] = 1;
        memory[2 * PIECE as usize + 99] = 2;
        Self::with_memory(memory)
    }

    pub(in crate::backup) fn with_memory(memory: Vec<u8>) -> Arc<Self> {
        Arc::new(Self {
            memory,
            state: b"cpu registers".to_vec(),
            awake: AtomicBool::new(false),
            full: AtomicBool::new(false),
            no_room_for: Mutex::default(),
            unfinished: std::sync::atomic::AtomicUsize::new(0),
            returns_during_a_look: AtomicBool::new(false),
            keeps_files: AtomicBool::new(false),
            leaves_during_capture: AtomicBool::new(false),
            away: Mutex::default(),
            arrived: Mutex::default(),
            damaged: AtomicBool::new(false),
            notes: Mutex::default(),
            saves: std::sync::atomic::AtomicUsize::new(usize::MAX),
            wakes_during_proof: AtomicBool::new(false),
            before_piece: Mutex::default(),
        })
    }

    pub(in crate::backup) fn noted(&self) -> Vec<SleepCopyNote> {
        self.notes.lock().unwrap().clone()
    }

    fn image(self: &Arc<Self>) -> SleepImage {
        let layout = manifest().disk;
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.as_file().set_len(layout.bytes).unwrap();
        for (block, byte) in [(0, 1), (2, 2)] {
            file.seek(SeekFrom::Start(block * CHUNK)).unwrap();
            file.write_all(&[byte; 4096]).unwrap();
        }
        SleepImage {
            boot: 1,
            disk: pp_vmm::BackupDisk::from_staged_file(file),
            layout,
            captured_at_ms: NOW as u64,
            memory: (!self.memory.is_empty()).then(|| SleepMemory {
                bytes: self.memory.len() as u64,
                needs: needs(),
            }),
            sleep: Box::new(Source(Arc::clone(self))),
        }
    }
}

struct Source(Arc<Sleep>);

impl SleepSource for Source {
    fn goes_on(&self) -> bool {
        !self.0.awake.load(Ordering::Acquire)
    }

    fn read_memory(&self, piece: usize, reader: &mut dyn SleepReader) -> Result<(), VmmError> {
        for (index, data) in self.0.memory.chunks(piece).enumerate() {
            let hook = self.0.before_piece.lock().unwrap().take();
            if let Some(mut hook) = hook {
                hook(&self.0);
                self.0.before_piece.lock().unwrap().get_or_insert(hook);
            }
            reader.pace(data.len())?;
            if data.iter().any(|&byte| byte != 0) {
                reader.piece(index as u64, data)?;
            }
        }
        if self.0.damaged.load(Ordering::Acquire) {
            return Err(VmmError::Driver("damaged".into()));
        }
        Ok(())
    }

    fn read_state(&self) -> Result<Vec<u8>, VmmError> {
        Ok(self.0.state.clone())
    }

    fn notes(&self) -> Result<Vec<SleepCopyNote>, VmmError> {
        Ok(self.0.noted())
    }

    fn save_notes(&self, notes: &[SleepCopyNote]) -> Result<(), VmmError> {
        let left = &self.0.saves;
        left.try_update(Ordering::AcqRel, Ordering::Acquire, |left| {
            left.checked_sub(1)
        })
        .map_err(|_| VmmError::SleepBusy)?;
        *self.0.notes.lock().unwrap() = notes.to_vec();
        Ok(())
    }
}

/// A way back, with files in a folder of its own.
struct Return {
    sleep: Arc<Sleep>,
    away: SleepAway,
    layout: DiskLayout,
    folder: tempfile::TempDir,
}

impl SleepReturn for Return {
    fn away(&self) -> &SleepAway {
        &self.away
    }
    fn layout(&self) -> &DiskLayout {
        &self.layout
    }
    fn memory_bytes(&self) -> Option<u64> {
        let bytes = self.sleep.memory.len() as u64;
        (bytes != 0).then_some(bytes)
    }
    fn goes_on(&self) -> bool {
        !self.sleep.awake.load(Ordering::Acquire) && self.sleep.away().as_ref() == Some(&self.away)
    }
    fn files(&self) -> Result<ArrivingFiles, VmmError> {
        let create = |name, bytes| {
            if *self.sleep.no_room_for.lock().unwrap() == Some(name) {
                return File::options().write(true).open("/dev/full").unwrap();
            }
            let file = File::options()
                .read(true)
                .write(true)
                .create_new(true)
                .open(self.folder.path().join(name))
                .unwrap();
            file.set_len(bytes).unwrap();
            file
        };
        Ok(ArrivingFiles {
            disk: create("disk", self.layout.bytes),
            memory: self.memory_bytes().map(|bytes| create("memory", bytes)),
        })
    }
    fn keep_local(&self) -> Result<(), VmmError> {
        assert!(self.goes_on());
        assert_eq!(self.away.stage, AwayStage::Leaving);
        *self.sleep.away.lock().unwrap() = None;
        Ok(())
    }
    fn finish(&self, state: Option<&[u8]>) -> Result<(), VmmError> {
        while self.sleep.returns_during_a_look.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(5));
        }
        let left = &self.sleep.unfinished;
        if left
            .try_update(Ordering::AcqRel, Ordering::Acquire, |left| {
                left.checked_sub(1)
            })
            .is_ok()
            || !self.goes_on()
        {
            return Err(VmmError::SleepBusy);
        }
        let read = |name| std::fs::read(self.folder.path().join(name)).unwrap();
        *self.sleep.arrived.lock().unwrap() = Some(Arrived {
            disk: read("disk"),
            memory: state.map(|state| (read("memory"), state.to_vec())),
        });
        *self.sleep.away.lock().unwrap() = None;
        Ok(())
    }
}

/// A server with one sleeping sandbox.
pub(in crate::backup) struct Sleeper {
    vm: FakeVmm,
    pub(in crate::backup) sleep: Arc<Sleep>,
    sandbox: Uuid,
    fenced: AtomicBool,
}

impl Vmm for Sleeper {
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
    fn check_placement_capture(&self, id: Uuid, _: u64) -> Result<(), VmmError> {
        if self.fenced.load(Ordering::Acquire) {
            return Err(VmmError::NotFound(id));
        }
        Ok(())
    }
    fn sleep_image(&self, id: Uuid, parked_at_ms: u64) -> Result<SleepImage, VmmError> {
        if id != self.sandbox
            || parked_at_ms != PARKED_AT_MS
            || self.sleep.awake.load(Ordering::Acquire)
        {
            return Err(VmmError::SleepBusy);
        }
        Ok(self.sleep.image())
    }
    fn ended_sleep_copies(&self) -> Result<Vec<(Uuid, Vec<SleepCopyNote>)>, VmmError> {
        let notes = self.sleep.noted();
        Ok(
            if self.sleep.awake.load(Ordering::Acquire) && !notes.is_empty() {
                vec![(self.sandbox, notes)]
            } else {
                Vec::new()
            },
        )
    }
    fn leave_sleep(&self, id: Uuid, parked_at_ms: u64, away: &SleepAway) -> Result<(), VmmError> {
        assert_eq!((id, parked_at_ms), (self.sandbox, PARKED_AT_MS));
        if self.sleep.wakes_during_proof.load(Ordering::Acquire) {
            self.sleep.awake.store(true, Ordering::Release);
        }
        if self.sleep.awake.load(Ordering::Acquire) || self.sleep.away().is_some() {
            return Err(VmmError::SleepBusy);
        }
        let mut notes = self.sleep.notes.lock().unwrap();
        let note = notes.iter_mut().find(|note| note.copy == away.copy);
        note.unwrap().claim = Some(away.claim);
        self.sleep.set_away(away.clone());
        Ok(())
    }
    fn confirm_sleep_left(&self, _: Uuid, copy: Uuid) -> Result<(), VmmError> {
        let mut away = self.sleep.away.lock().unwrap();
        let Some(entry) = away
            .as_mut()
            .filter(|away| away.copy == copy && away.stage == AwayStage::Leaving)
        else {
            return Err(VmmError::SleepBusy);
        };
        entry.stage = AwayStage::Away;
        Ok(())
    }
    fn remove_left_files(&self, _: Uuid, copy: Uuid) -> Result<(), VmmError> {
        let mut away = self.sleep.away.lock().unwrap();
        let Some(entry) = away.as_mut().filter(|away| {
            away.copy == copy
                && away.stage != AwayStage::Leaving
                && !self.sleep.keeps_files.load(Ordering::Acquire)
        }) else {
            return Err(VmmError::SleepBusy);
        };
        entry.stage = AwayStage::Removed;
        Ok(())
    }
    fn capture_disk(&self, _: Uuid) -> Result<(pp_vmm::BackupDisk, DiskLayout, u64), VmmError> {
        if self.sleep.leaves_during_capture.load(Ordering::Acquire) {
            self.sleep.away.lock().unwrap().as_mut().unwrap().stage = AwayStage::Away;
        }
        Err(VmmError::Driver("No such file or directory".into()))
    }
    fn sleep_away(&self, _: Uuid) -> Result<Option<SleepAway>, VmmError> {
        Ok(self.sleep.away())
    }
    fn power_inventory(&self) -> Result<pp_vmm::PowerInventory, VmmError> {
        let stage = self.sleep.stage();
        let looked = &self.sleep.returns_during_a_look;
        if looked.swap(false, Ordering::AcqRel) {
            while self.sleep.away().is_some() {
                std::thread::sleep(Duration::from_millis(5));
            }
            // Time to end completely, if nothing holds it back.
            std::thread::sleep(Duration::from_millis(200));
        }
        Ok(pp_vmm::PowerInventory {
            awake: Vec::new(),
            sleeping: [(self.sandbox, pp_api::power::SleepState::Asleep)].into(),
            away: stage
                .map(|stage| (self.sandbox, stage))
                .into_iter()
                .collect(),
        })
    }
    fn open_sleep_return(&self, _: Uuid) -> Result<Option<Box<dyn SleepReturn>>, VmmError> {
        let Some(away) = self.sleep.away() else {
            return Ok(None);
        };
        if self.sleep.full.load(Ordering::Acquire) {
            return Err(VmmError::HostCapacity {
                resource: "disk",
                limit: 1,
                current: 1,
            });
        }
        Ok(Some(Box::new(Return {
            sleep: Arc::clone(&self.sleep),
            away,
            layout: manifest().disk,
            folder: tempfile::tempdir().unwrap(),
        })))
    }
    fn forget_sleep_copies(&self, _: Uuid, notes: &[SleepCopyNote]) -> Result<(), VmmError> {
        self.sleep
            .notes
            .lock()
            .unwrap()
            .retain(|note| !notes.contains(note));
        Ok(())
    }
}

fn needs() -> SleepNeeds {
    let needs = fixtures::record().memory.unwrap().needs;
    SleepNeeds {
        firecracker_version: needs.firecracker_version,
        firecracker_sha256: needs.firecracker_sha256,
        snapshot_format: needs.snapshot_format,
        checkpoint_format: needs.checkpoint_format,
        guest_kernel_sha256: needs.guest_kernel_sha256,
        guest_protocol: needs.guest_protocol,
        cpu_model: needs.cpu_model,
        cpu_signature: needs.cpu_signature,
        host_kernel: needs.host_kernel,
    }
}

/// A server that copies to a bucket in memory.
pub(in crate::backup) struct Server {
    pub(in crate::backup) service: Arc<BackupService>,
    pub(in crate::backup) bucket: Arc<Mutex<MemoryBucket>>,
    http: tokio::task::JoinHandle<()>,
    pub(in crate::backup) vmm: Arc<Sleeper>,
    pub(in crate::backup) source: Sandbox,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.http.abort();
    }
}

impl Server {
    pub(in crate::backup) async fn new(sleep: Arc<Sleep>) -> Self {
        Self::with_fault(sleep, Write::Other, Fault::RefuseFor(Duration::ZERO)).await
    }

    /// Another server that knows the same sandbox, as after a move.
    pub(in crate::backup) async fn twin(&self) -> Self {
        let mut twin = Self::new(Sleep::new()).await;
        twin.service = service(self.service.store().unwrap().clone());
        twin.source = self.source.clone();
        Arc::get_mut(&mut twin.vmm).unwrap().sandbox = self.source.id;
        twin
    }

    async fn with_fault(sleep: Arc<Sleep>, write: Write, fault: Fault) -> Self {
        let (store, bucket, http) = bucket(write, fault).await;
        bucket.lock().unwrap().objects.clear();
        let source = manifest().source;
        Self {
            service: service(store),
            bucket,
            http,
            vmm: Arc::new(Sleeper {
                vm: FakeVmm::default(),
                sleep,
                sandbox: source.id,
                fenced: AtomicBool::new(false),
            }),
            source,
        }
    }

    fn request(&self) -> CopySleep {
        CopySleep {
            sandbox: self.source.clone(),
            sandbox_type: None,
            guest: manifest().guest,
            account: ACCOUNT.into(),
            placement: CapturePlacement {
                generation: GENERATION,
                host_id: "host-1".into(),
            },
            parked_at_ms: PARKED_AT_MS,
        }
    }

    /// One try, until it has ended.
    pub(in crate::backup) async fn upload(&self) -> Result<SleepRecord, BackupError> {
        self.start().await.unwrap()
    }

    fn start(&self) -> tokio::task::JoinHandle<Result<SleepRecord, BackupError>> {
        let service = Arc::clone(&self.service);
        let request = self.request();
        let sleep = Arc::clone(&self.vmm.sleep);
        tokio::task::spawn_blocking(move || {
            service.upload_sleep(sleep.image(), request, sleep.noted())
        })
    }

    pub(in crate::backup) async fn ask(&self, request: Request) -> Reply {
        let service = Arc::clone(&self.service);
        let vmm: Arc<dyn Vmm> = self.vmm.clone();
        tokio::task::spawn_blocking(move || service.call(&vmm, request))
            .await
            .unwrap()
    }

    pub(in crate::backup) async fn ask_for_copy(&self) -> Reply {
        self.ask(Request::CopySleep(Box::new(self.request()))).await
    }

    pub(in crate::backup) fn keys(&self, prefix: &str) -> Vec<String> {
        let prefix = format!("test/{prefix}");
        let bucket = self.bucket.lock().unwrap();
        bucket
            .objects
            .keys()
            .filter(|key| key.starts_with(&prefix))
            .map(|key| key["test/".len()..].to_owned())
            .collect()
    }

    pub(in crate::backup) fn object(&self, key: &str) -> Vec<u8> {
        self.bucket.lock().unwrap().objects[&format!("test/{key}")]
            .1
            .clone()
    }

    pub(in crate::backup) fn folder(&self, copy: Uuid) -> CopyFolder {
        CopyFolder {
            sandbox: self.source.id,
            generation: GENERATION,
            copy,
        }
    }

    fn records(&self) -> Vec<CopyFolder> {
        self.keys("sleep/")
            .iter()
            .map(|key| CopyFolder::parse(key).expect(key))
            .filter(|(_, file)| *file == CopyFile::Record)
            .map(|(folder, _)| folder)
            .collect()
    }

    /// Puts the sandbox together from S3 alone and compares it with the original.
    pub(in crate::backup) fn check_copy(&self) {
        let [folder] = self.records()[..] else {
            panic!("{:?}", self.keys("sleep/"));
        };
        let record = SleepRecord::decode(
            &folder,
            ACCOUNT,
            &self.object(&folder.key(CopyFile::Record)),
        )
        .unwrap();
        assert_eq!(record.parked_at_ms, PARKED_AT_MS);
        let sleep = &self.vmm.sleep;
        if let Some(memory) = &record.memory {
            let packs: Vec<_> = (0..)
                .zip(&memory.packs)
                .map(|(index, stored)| {
                    let pack = self.object(&folder.key(CopyFile::Pack(index)));
                    assert_eq!(checksum(&pack), stored.sha256);
                    pack
                })
                .collect();
            assert!(join(memory, &packs) == sleep.memory);
            assert_eq!(self.object(&folder.key(CopyFile::State)), sleep.state);
        } else {
            assert!(sleep.memory.is_empty());
        }
        let chunks = &record.disk.chunks;
        assert_eq!(chunks.iter().map(|c| c.index).collect::<Vec<_>>(), [0, 2]);
        for (chunk, byte) in chunks.iter().zip([1, 2]) {
            let data = self.object(&format!("chunks/{}", chunk.sha256));
            assert_eq!(data.len() as u64, CHUNK);
            assert_eq!(checksum(&data), chunk.sha256);
            assert_eq!(data[..4097], [&[byte; 4096][..], &[0]].concat());
        }
        // It is not a backup that a customer could see or restore.
        assert!(self.keys("manifests/").is_empty());
    }

    fn transfers(&self) -> usize {
        let coordination: serde_json::Value =
            serde_json::from_slice(&self.object("coordination.json")).unwrap();
        coordination["transfers"].as_array().unwrap().len()
    }
}

pub(in crate::backup) fn service(store: S3) -> Arc<BackupService> {
    Arc::new(BackupService::new(
        Some(store),
        Policy {
            sleep_copies: true,
            hosted: true,
            ..Policy::default()
        },
        u64::MAX,
        u64::MAX,
        Duration::ZERO,
        DEFAULT_COORDINATION_STALE_SECONDS,
    ))
}

/// What a server would load into memory.
fn join(memory: &SavedMemory, packs: &[Vec<u8>]) -> Vec<u8> {
    let mut joined = vec![0; memory.bytes as usize];
    for piece in &memory.pieces {
        let place = &mut joined[(piece.index * PIECE) as usize..];
        let size = place.len().min(PIECE as usize);
        let compressed = &packs[piece.pack as usize][piece.offset as usize..];
        let data = zstd::bulk::decompress(&compressed[..piece.bytes as usize], size).unwrap();
        assert_eq!(data.len(), size);
        assert_eq!(checksum(&data), piece.sha256);
        place[..size].copy_from_slice(&data);
    }
    joined
}

#[test]
fn the_example_files_hold_compressed_memory() {
    let memory = fixtures::record().memory.unwrap();
    let joined = join(&memory, &[fixtures::PACK.to_vec()]);
    assert!(joined.iter().any(|&byte| byte != 0));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_copy_has_the_whole_sleep() {
    // Memory that does not get smaller needs more than one pack.
    let mut state = 1_u64;
    let random = std::iter::repeat_with(|| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state.to_le_bytes()
    });
    let random: Vec<u8> = random.take(5 * PIECE as usize / 8).flatten().collect();
    for (sleep, packs) in [
        (Sleep::new(), 1),
        (Sleep::with_memory(random), 2),
        // A sandbox that sleeps without its memory.
        (Sleep::with_memory(Vec::new()), 0),
    ] {
        let server = Server::new(sleep).await;
        let record = server.upload().await.unwrap();
        server.check_copy();
        assert_eq!(server.transfers(), 0);
        assert_eq!(record.memory.map_or(0, |memory| memory.packs.len()), packs);
        let [note] = &server.vmm.sleep.noted()[..] else {
            panic!("one note");
        };
        assert_eq!((note.copy, note.recorded), (record.copy, true));
        assert_eq!(note.parked_at_ms, PARKED_AT_MS);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_copy_that_breaks_at_any_step_is_made_once_by_the_next_try() {
    let whole = Server::new(Sleep::new()).await;
    whole.upload().await.unwrap();
    let writes = whole.bucket.lock().unwrap().writes().len();
    assert!(writes > 7, "{writes}");
    let mut tries = tokio::task::JoinSet::new();
    for step in 0..writes {
        // The last write is lost on the way there, or its answer on the way back.
        for stored in [false, true] {
            tries.spawn(async move {
                let server = Server::new(Sleep::new()).await;
                server.bucket.lock().unwrap().gone_after = Some((step, stored));
                let broken = server.upload().await;
                let name = format!("step {step}, stored {stored}");
                assert!(broken.is_err(), "{name}");
                // Nothing in S3 is unknown to the server.
                let noted: Vec<_> = server.vmm.sleep.noted().iter().map(|n| n.copy).collect();
                for key in server.keys("sleep/") {
                    let (folder, _) = CopyFolder::parse(&key).unwrap();
                    assert!(noted.contains(&folder.copy), "{name}");
                }
                assert!(server.records().len() <= 1, "{name}");
                let recorded = server.records();
                server.bucket.lock().unwrap().come_back();
                let record = server.upload().await.expect(&name);
                server.check_copy();
                if let [folder] = recorded[..] {
                    assert_eq!(folder.copy, record.copy, "{name}");
                }
                let notes = server.vmm.sleep.noted();
                assert_eq!(notes.iter().filter(|n| n.recorded).count(), 1, "{name}");
            });
        }
    }
    while let Some(done) = tries.join_next().await {
        done.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_stops_before_its_note_finds_the_finished_copy() {
    let server = Server::new(Sleep::new()).await;
    server.vmm.sleep.saves.store(0, Ordering::Release);
    assert_eq!(server.upload().await.unwrap_err(), BackupError::Busy);
    // Without the first note, nothing may be in S3.
    assert!(server.keys("sleep/").is_empty());

    server.vmm.sleep.saves.store(1, Ordering::Release);
    assert_eq!(server.upload().await.unwrap_err(), BackupError::Busy);
    server.check_copy();
    assert!(!server.vmm.sleep.noted()[0].recorded);
    let before = server.keys("");

    server.vmm.sleep.saves.store(9, Ordering::Release);
    server.upload().await.unwrap();
    assert_eq!(server.keys(""), before);
    assert!(server.vmm.sleep.noted()[0].recorded);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_record_whose_files_are_gone_does_not_count() {
    for missing in ["memory/00000", "state", "chunks/"] {
        let server = Server::new(Sleep::new()).await;
        server.vmm.sleep.saves.store(1, Ordering::Release);
        server.upload().await.unwrap_err();
        server.vmm.sleep.saves.store(9, Ordering::Release);
        let first = server.vmm.sleep.noted()[0].copy;
        let key = server
            .keys("")
            .into_iter()
            .find(|key| key.contains(missing))
            .unwrap();
        let taken = server
            .bucket
            .lock()
            .unwrap()
            .objects
            .remove(&format!("test/{key}"));
        assert!(taken.is_some());
        let record = server.upload().await.unwrap();
        assert_ne!(record.copy, first, "{missing}");
        assert!(server.records().contains(&server.folder(record.copy)));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wake_or_delete_ends_the_copy_without_a_record() {
    for pieces in [0_u32, 1, 2] {
        let server = Server::new(Sleep::new()).await;
        let mut left = pieces;
        *server.vmm.sleep.before_piece.lock().unwrap() = Some(Box::new(move |sleep: &Sleep| {
            if left == 0 {
                sleep.awake.store(true, Ordering::Release);
            }
            left = left.wrapping_sub(1);
        }));
        assert_eq!(server.upload().await.unwrap_err(), BackupError::Busy);
        assert!(server.records().is_empty());
        assert!(server.keys("chunks/").is_empty());

        // Cleanup hears about the rest.
        server.ask(Request::SettleSleepCopies).await;
        let copy = server
            .keys("sleep/")
            .into_iter()
            .map(|key| CopyFolder::parse(&key).unwrap())
            .find(|(_, file)| *file == CopyFile::Used)
            .unwrap()
            .0;
        assert_eq!(copy.sandbox, server.source.id);
        assert!(server.vmm.sleep.noted().is_empty());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn damaged_memory_is_not_recorded_and_no_backup_failure_is_reported() {
    let server = Server::new(Sleep::new()).await;
    server.vmm.sleep.damaged.store(true, Ordering::Release);
    assert_eq!(server.upload().await.unwrap_err(), BackupError::Capture);
    assert!(server.records().is_empty());
    assert_eq!(server.service.status(false).1.check.consecutive_failures, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_storage_that_does_not_take_copies_shows_in_the_health() {
    use pp_api::BackupHealthStatus;

    // These servers make no backups. Copies are all they use the storage for.
    let status = |server: &Server| server.service.status(false).1.check.status;
    let without_storage = || async {
        let server = Server::new(Sleep::new()).await;
        server.http.abort();
        while !server.http.is_finished() {
            tokio::task::yield_now().await;
        }
        assert_eq!(status(&server), BackupHealthStatus::Off);
        server
    };
    let server = without_storage().await;
    server.ask_for_copy().await;
    tokio::time::timeout(Duration::from_secs(30), async {
        while status(&server) != BackupHealthStatus::Failed {
            tokio::time::sleep(WAIT / 4).await;
        }
    })
    .await
    .unwrap();

    let server = without_storage().await;
    server.vmm.sleep.awake.store(true, Ordering::Release);
    server.vmm.sleep.notes.lock().unwrap().push(SleepCopyNote {
        copy: Uuid::new_v4(),
        host_id: "host-1".into(),
        generation: GENERATION,
        parked_at_ms: PARKED_AT_MS,
        recorded: true,
        claim: None,
    });
    let reply = server.ask(Request::SettleSleepCopies).await;
    assert!(
        matches!(reply, Reply::Error(BackupError::Unavailable)),
        "{reply:?}"
    );
    assert_eq!(status(&server), BackupHealthStatus::Failed);

    // A copy or a mark that arrives ends the failure.
    let server = Server::new(Sleep::new()).await;
    let fail = || {
        let failed = Err(BackupError::Unavailable);
        server
            .service
            .record_sleep_storage(server.source.id, failed);
        assert_eq!(status(&server), BackupHealthStatus::Failed);
    };
    fail();
    tokio::time::timeout(Duration::from_secs(30), async {
        while !matches!(
            server.ask_for_copy().await,
            Reply::SleepCopy(SleepCopied::Done)
        ) {
            tokio::time::sleep(WAIT / 4).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(status(&server), BackupHealthStatus::Off);
    fail();
    server.vmm.sleep.awake.store(true, Ordering::Release);
    server.ask(Request::SettleSleepCopies).await;
    assert_eq!(status(&server), BackupHealthStatus::Off);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_damaged_record_in_the_storage_shows_in_the_health() {
    use pp_api::BackupHealthStatus;

    // The server stopped before it took note of the finished copy.
    let server = Server::new(Sleep::new()).await;
    server.vmm.sleep.saves.store(1, Ordering::Release);
    server.upload().await.unwrap_err();
    server.vmm.sleep.saves.store(9, Ordering::Release);
    let record = server.records()[0].key(CopyFile::Record);
    {
        let mut bucket = server.bucket.lock().unwrap();
        let stored = bucket.objects.get_mut(&format!("test/{record}")).unwrap();
        stored.1 = b"{".to_vec();
    }
    let status = || server.service.status(false).1.check.status;
    assert_eq!(status(), BackupHealthStatus::Off);
    server.ask_for_copy().await;
    tokio::time::timeout(Duration::from_secs(30), async {
        while status() != BackupHealthStatus::Failed {
            tokio::time::sleep(WAIT / 4).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_storage_that_refuses_for_a_moment_does_not_break_the_copy() {
    for fault in [Fault::SlowDown, Fault::LoseReply, Fault::LoseBeforeCommit] {
        let server = Server::with_fault(Sleep::new(), Write::SleepFile, fault).await;
        server.upload().await.unwrap();
        server.check_copy();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_backup_or_restore_never_waits_for_a_copy() {
    let server = Server::new(Sleep::new()).await;
    let (seen, saw) = std::sync::mpsc::channel();
    let service = Arc::clone(&server.service);
    let mut backup = None;
    *server.vmm.sleep.before_piece.lock().unwrap() = Some(Box::new(move |_: &Sleep| {
        // The slot is free all the time. This backup takes it once.
        if backup.is_none() {
            backup = Some(());
            let permit = Arc::clone(&service.transfer).try_acquire_owned().unwrap();
            seen.send(permit).unwrap();
        }
    }));
    let copy = server.start();
    let permit = tokio::task::spawn_blocking(move || saw.recv().unwrap())
        .await
        .unwrap();
    tokio::time::sleep(WAIT * 3).await;
    assert!(!copy.is_finished());
    assert!(server.keys("sleep/").is_empty(), "the copy did not pause");
    drop(permit);
    copy.await.unwrap().unwrap();
    server.check_copy();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_copy_waits_for_a_running_cleanup_and_a_wake_ends_the_wait() {
    for wake in [false, true] {
        let server = Server::new(Sleep::new()).await;
        let store = server.service.store().unwrap();
        store.announce_sleep_copies().await.unwrap();
        let cleanup = store.acquire(true, None).await.unwrap();
        let copy = server.start();
        tokio::time::sleep(WAIT * 5).await;
        assert!(!copy.is_finished());
        assert!(server.records().is_empty());
        if wake {
            server.vmm.sleep.awake.store(true, Ordering::Release);
            assert_eq!(copy.await.unwrap().unwrap_err(), BackupError::Busy);
            cleanup.release().await.unwrap();
        } else {
            cleanup.release().await.unwrap();
            copy.await.unwrap().unwrap();
            server.check_copy();
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn cleanup_keeps_the_copy_until_the_sandbox_ran_again() {
    let server = Server::new(Sleep::new()).await;
    server.upload().await.unwrap();
    let store = server.service.store().unwrap();
    store.gc(NOW, 7, true).await.unwrap();
    server.check_copy();

    // Still asleep, so nothing is marked.
    server.ask(Request::SettleSleepCopies).await;
    store.gc(NOW, 7, true).await.unwrap();
    server.check_copy();

    server.vmm.sleep.awake.store(true, Ordering::Release);
    server.ask(Request::SettleSleepCopies).await;
    store.gc(NOW, 7, true).await.unwrap();
    store.gc(NOW, 7, true).await.unwrap();
    assert_eq!(server.keys("sleep/"), [""; 0]);
    assert_eq!(server.keys("chunks/"), [""; 0]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mark_that_did_not_arrive_is_written_again() {
    for stored in [false, true] {
        let server = Server::new(Sleep::new()).await;
        server.upload().await.unwrap();
        let notes = server.vmm.sleep.noted();
        server.vmm.sleep.awake.store(true, Ordering::Release);
        server.bucket.lock().unwrap().gone_after = Some((0, stored));
        let reply = server.ask(Request::SettleSleepCopies).await;
        assert!(matches!(reply, Reply::Error(_)), "{reply:?}");
        assert_eq!(server.vmm.sleep.noted(), notes);

        server.bucket.lock().unwrap().come_back();
        server.ask(Request::SettleSleepCopies).await;
        assert!(server.vmm.sleep.noted().is_empty());
        let used = server.folder(notes[0].copy).key(CopyFile::Used);
        assert!(server.keys("sleep/").contains(&used));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_server_answers_what_became_of_a_copy() {
    let server = Server::new(Sleep::new()).await;
    let (entered, started) = std::sync::mpsc::channel();
    let (go, wait) = std::sync::mpsc::channel::<()>();
    *server.vmm.sleep.before_piece.lock().unwrap() = Some(Box::new(move |_: &Sleep| {
        let _ = entered.send(());
        let _ = wait.recv();
    }));
    let started_reply = server.ask_for_copy().await;
    assert!(matches!(
        started_reply,
        Reply::SleepCopy(SleepCopied::Started)
    ));
    tokio::task::spawn_blocking(move || started.recv().unwrap())
        .await
        .unwrap();
    // Neither a second copy nor a mark may come in between.
    for request in [
        Request::CopySleep(Box::new(server.request())),
        Request::SettleSleepCopies,
    ] {
        let reply = server.ask(request).await;
        assert!(
            matches!(reply, Reply::Error(BackupError::Busy)),
            "{reply:?}"
        );
    }
    drop(go);
    let done = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            match server.ask_for_copy().await {
                Reply::SleepCopy(SleepCopied::Done) => break,
                Reply::Error(BackupError::Busy) => tokio::time::sleep(WAIT / 4).await,
                reply => panic!("{reply:?}"),
            }
        }
    });
    done.await.unwrap();
    server.check_copy();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sandbox_that_does_not_sleep_here_is_not_copied() {
    let server = Server::new(Sleep::new()).await;
    for (sleep, fenced) in [(6, false), (PARKED_AT_MS, true)] {
        server.vmm.fenced.store(fenced, Ordering::Release);
        let mut request = server.request();
        request.parked_at_ms = sleep;
        let reply = server.ask(Request::CopySleep(Box::new(request))).await;
        assert!(
            matches!(reply, Reply::SleepCopy(SleepCopied::NotNow(_))),
            "{reply:?}"
        );
    }
    let mut request = server.request();
    request.account = "another-account".into();
    let reply = server.ask(Request::CopySleep(Box::new(request))).await;
    assert!(matches!(reply, Reply::Error(_)), "{reply:?}");
    assert!(server.keys("").is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_copied_unless_the_switch_is_on() {
    let mut server = Server::new(Sleep::new()).await;
    Arc::get_mut(&mut server.service)
        .unwrap()
        .policy
        .sleep_copies = false;
    let reply = server.ask_for_copy().await;
    assert!(
        matches!(reply, Reply::Error(BackupError::Disabled)),
        "{reply:?}"
    );
    assert!(server.keys("").is_empty());
}

#[test]
fn an_old_server_never_says_that_it_makes_copies() {
    let old = serde_json::to_value(Policy::default()).unwrap();
    assert!(old.get("sleep_copies").is_none());
    assert!(!serde_json::from_value::<Policy>(old).unwrap().sleep_copies);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires MinIO and PP_BACKUP_* settings"]
async fn minio_state_backup_round_trip_copies_a_sleeping_sandbox() {
    let store = s3::recovery_tests::create_bucket()
        .await
        .for_account(ACCOUNT);
    let mut server = Server::new(Sleep::new()).await;
    server.service = service(store.clone());
    // The first try stops before it takes note of the record. The second one finds it.
    server.vmm.sleep.saves.store(1, Ordering::Release);
    assert_eq!(server.upload().await.unwrap_err(), BackupError::Busy);
    server.vmm.sleep.saves.store(9, Ordering::Release);
    let record = server.upload().await.unwrap();
    assert_eq!(server.vmm.sleep.noted().len(), 1);

    let folder = server.folder(record.copy);
    let memory = record.memory.as_ref().unwrap();
    let pack = store.read_file(&folder.key(CopyFile::Pack(0))).await;
    assert!(join(memory, &[pack]) == server.vmm.sleep.memory);
    let state = store.read_file(&folder.key(CopyFile::State)).await;
    assert_eq!(state, server.vmm.sleep.state);
    for chunk in &record.disk.chunks {
        let data = store.read_file(&format!("chunks/{}", chunk.sha256)).await;
        assert_eq!(checksum(&data), chunk.sha256);
    }
    store
        .release_sleep_copy(&folder, "host-1", |_| true)
        .await
        .unwrap();
    // After a lost answer, the same mark is written again.
    store
        .release_sleep_copy(&folder, "host-1", |_| true)
        .await
        .unwrap();

    server.vmm.sleep.awake.store(true, Ordering::Release);
    server.ask(Request::SettleSleepCopies).await;
    assert!(server.vmm.sleep.noted().is_empty());
    store.read_file(&folder.key(CopyFile::Used)).await;
}
