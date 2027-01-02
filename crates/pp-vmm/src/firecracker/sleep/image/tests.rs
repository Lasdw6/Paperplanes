use super::*;
use crate::firecracker::retained::hold_tests::fixture_driver;

const PIECE: usize = 64 * 1024;
pub(in crate::firecracker::sleep) const STATE: &[u8] = b"device state";
pub(in crate::firecracker::sleep) const PARKED: u64 = 1_767_225_600_000;

/// The default temporary directory can be tmpfs, which has no extents.
pub(in crate::firecracker::sleep) fn disk_dir() -> tempfile::TempDir {
    let test_binary = std::env::current_exe().unwrap();
    let directory = std::env::var_os("PP_BACKUP_TEST_XFS_DIR").map(PathBuf::from);
    tempfile::tempdir_in(directory.unwrap_or(test_binary.parent().unwrap().into())).unwrap()
}

/// Memory with gaps, a block that is stored but zero, and an end within a piece.
pub(in crate::firecracker::sleep) fn memory() -> Vec<u8> {
    let mut memory = vec![0; 5 * PIECE + 4096];
    memory[0] = 1;
    memory[PIECE - 1..PIECE + 1].fill(2);
    memory[4 * PIECE + 4096..][..4096].fill(3);
    *memory.last_mut().unwrap() = 4;
    memory
}

pub(in crate::firecracker::sleep) struct Sleeper {
    pub(in crate::firecracker::sleep) node: Firecracker,
    /// Of the sandbox. Its VM came from the warm pool and has another one.
    pub(in crate::firecracker::sleep) id: Uuid,
    pub(in crate::firecracker::sleep) vm: Arc<Machine>,
    pub(in crate::firecracker::sleep) journal: Journal,
    _directory: tempfile::TempDir,
}

fn attach(directory: &Path, id: Uuid, owner: MachineOwner) -> (Firecracker, Arc<Machine>) {
    let node = fixture_driver(directory);
    fs::create_dir_all(&node.jails).unwrap();
    let jail = directory.join("vm");
    fs::create_dir_all(jail.join("root")).unwrap();
    let process = Process::new(Command::new("true").spawn().unwrap()).unwrap();
    let mut vm = crate::firecracker::tests::test_machine_with_process(&jail, process);
    *vm.process.lock().unwrap() = None;
    assert_ne!(vm.record.id, id);
    vm.record.owner = Some(owner);
    vm.record.config.resources.disk_mb = 16.try_into().unwrap();
    let vm = Arc::new(vm);
    vm.set_sleep_state(Some(SleepState::Asleep));
    node.machines().unwrap().insert(id, Arc::clone(&vm));
    (node, vm)
}

impl Sleeper {
    pub(in crate::firecracker::sleep) fn new(format: u32) -> Self {
        let directory = disk_dir();
        fs::write(directory.path().join("firecracker"), b"firecracker").unwrap();
        let id = Uuid::new_v4();
        // Only vm.json learns the owner when a sandbox takes a VM from the pool.
        let (node, vm) = attach(directory.path(), id, MachineOwner::Internal);
        fs::write(vm.root().join(KERNEL), b"kernel").unwrap();
        fs::write(vm.root().join(SLEEP_VMSTATE), STATE).unwrap();
        let image = File::create(vm.root().join(SLEEP_MEMORY)).unwrap();
        let data = memory();
        image.set_len(data.len() as u64).unwrap();
        for (index, block) in data.chunks(4096).enumerate() {
            // Block 20 is zero and stored all the same.
            if index == 20 || block.iter().any(|&byte| byte != 0) {
                image.write_all_at(block, index as u64 * 4096).unwrap();
            }
        }
        image.sync_all().unwrap();
        let mut journal: Journal = serde_json::from_str(include_str!("../format-1.json")).unwrap();
        journal.id = id;
        journal.phase = Phase::Asleep;
        journal.memory_bytes = data.len() as u64;
        journal.state_bytes = STATE.len() as u64;
        journal.parked_at_ms = Some(PARKED);
        journal.asleep_until_ms = u64::MAX;
        journal.compatibility = node.sleep_compatibility(&vm, Some(format)).unwrap();
        let sparse = format == crate::firecracker::SLEEP_CHECKPOINT_FORMAT;
        journal.digests = Some(snapshot_digests(vm.root(), sparse).unwrap());
        journal.save(&vm.directory).unwrap();
        Self {
            node,
            id,
            vm,
            journal,
            _directory: directory,
        }
    }

    /// The same files after the process that used them ended. `directory` is where that
    /// process made its own.
    pub(in crate::firecracker::sleep) fn reopen(directory: tempfile::TempDir) -> Self {
        let entry = fs::read_dir(directory.path()).unwrap().next().unwrap();
        let path = entry.unwrap().path();
        fs::remove_dir(path.join("retained")).unwrap();
        let journal = read_journal(&path.join("vm")).unwrap().unwrap();
        let id = journal.id;
        let (node, vm) = attach(&path, id, MachineOwner::Sandbox(id));
        Self {
            node,
            id,
            vm,
            journal,
            _directory: directory,
        }
    }

    pub(in crate::firecracker::sleep) fn save(&self) {
        self.journal.save(&self.vm.directory).unwrap();
    }

    pub(in crate::firecracker::sleep) fn source(&self) -> Box<dyn SleepSource> {
        Box::new(self.open().unwrap().1)
    }

    fn open(&self) -> Result<(Option<SleepMemory>, Source), VmmError> {
        self.node
            .open_sleep(self.id, PARKED)
            .map(|OpenSleep { memory, source, .. }| (memory, source))
    }
}

#[derive(Default)]
struct Collect {
    pieces: Vec<(u64, Vec<u8>)>,
    announced: usize,
    stop: bool,
}

impl SleepReader for Collect {
    fn pace(&mut self, bytes: usize) -> Result<(), VmmError> {
        self.announced += bytes;
        Ok(())
    }

    fn piece(&mut self, index: u64, data: &[u8]) -> Result<(), VmmError> {
        if self.stop {
            return Err(VmmError::SleepBusy);
        }
        self.pieces.push((index, data.to_vec()));
        Ok(())
    }
}

#[test]
fn one_read_returns_the_saved_memory_in_pieces() {
    for format in [
        DENSE_CHECKPOINT_FORMAT,
        crate::firecracker::SLEEP_CHECKPOINT_FORMAT,
    ] {
        let sleeper = Sleeper::new(format);
        let (described, source) = sleeper.open().unwrap();
        let described = described.unwrap();
        assert_eq!(described.bytes, memory().len() as u64);
        assert_eq!(described.needs.checkpoint_format, format);
        let digest = |data: &[u8]| format!("{:x}", Sha256::digest(data));
        assert_eq!(described.needs.firecracker_sha256, digest(b"firecracker"));
        assert_eq!(described.needs.guest_kernel_sha256, digest(b"kernel"));

        let mut read = Collect::default();
        source.read_memory(PIECE, &mut read).unwrap();
        // Pieces that are all zero are left out.
        let indexes: Vec<_> = read.pieces.iter().map(|(index, _)| *index).collect();
        assert_eq!(indexes, [0, 1, 4, 5]);
        let mut restored = vec![0; memory().len()];
        for (index, data) in &read.pieces {
            restored[*index as usize * PIECE..][..data.len()].copy_from_slice(data);
        }
        assert!(restored == memory());
        if format == DENSE_CHECKPOINT_FORMAT {
            assert_eq!(read.announced, memory().len());
        } else {
            assert!(read.announced < memory().len() / 2, "{}", read.announced);
        }
        assert_eq!(source.read_state().unwrap(), STATE);

        let mut stopped = Collect {
            stop: true,
            ..Collect::default()
        };
        assert!(matches!(
            source.read_memory(PIECE, &mut stopped),
            Err(VmmError::SleepBusy)
        ));
    }
}

#[test]
fn damaged_memory_or_state_is_never_passed_off_as_the_saved_one() {
    for format in [
        DENSE_CHECKPOINT_FORMAT,
        crate::firecracker::SLEEP_CHECKPOINT_FORMAT,
    ] {
        let sleeper = Sleeper::new(format);
        for name in [SLEEP_MEMORY, SLEEP_VMSTATE] {
            File::options()
                .write(true)
                .open(sleeper.vm.root().join(name))
                .unwrap()
                .write_all_at(&[9], 0)
                .unwrap();
        }
        let (_, source) = sleeper.open().unwrap();
        assert!(source.read_memory(PIECE, &mut Collect::default()).is_err());
        assert!(source.read_state().is_err());
    }
}

#[test]
fn only_a_sleep_that_this_node_could_wake_is_opened() {
    let mut sleeper = Sleeper::new(DENSE_CHECKPOINT_FORMAT);
    let id = sleeper.id;
    assert!(sleeper.open().is_ok());
    assert!(sleeper.node.open_sleep(id, PARKED + 1).is_err());

    let saved = sleeper.journal.clone();
    sleeper.journal.phase = Phase::Failed;
    sleeper.save();
    let error = sleeper.open().err().unwrap().to_string();
    assert!(error.contains("sleep or wake failed"), "{error}");
    let changes: [fn(&mut Journal); 6] = [
        |journal| journal.phase = Phase::Failed,
        |journal| journal.phase = Phase::Loading,
        |journal| journal.asleep_until_ms = 1,
        |journal| journal.compatibility.boot_id = Uuid::new_v4(),
        |journal| journal.digests = None,
        |journal| journal.memory_bytes += 1,
    ];
    for (index, change) in changes.into_iter().enumerate() {
        sleeper.journal = saved.clone();
        change(&mut sleeper.journal);
        sleeper.save();
        assert!(sleeper.open().is_err(), "{index}");
    }

    // Without memory, nothing has to match.
    sleeper.journal = saved;
    sleeper.journal.forget_memory();
    sleeper.journal.compatibility.boot_id = Uuid::new_v4();
    sleeper.save();
    let (memory, source) = sleeper.open().unwrap();
    assert!(memory.is_none());
    let mut read = Collect::default();
    source.read_memory(PIECE, &mut read).unwrap();
    assert!(read.pieces.is_empty());
}

#[test]
fn a_wake_or_a_delete_ends_the_copy_and_never_waits_for_it() {
    let mut sleeper = Sleeper::new(DENSE_CHECKPOINT_FORMAT);
    let (_, source) = sleeper.open().unwrap();
    assert!(source.goes_on());
    // The lock is free while the copy is made.
    let waking = sleeper.vm.lifecycle.try_lock().unwrap();
    assert!(sleeper.open().is_err());
    assert!(source.save_notes(&[]).is_err());
    drop(waking);

    sleeper.vm.set_sleep_state(Some(SleepState::Waking));
    assert!(!source.goes_on());
    sleeper.vm.set_sleep_state(Some(SleepState::Asleep));
    assert!(source.goes_on());
    // It woke and fell asleep again in the meantime.
    sleeper.journal.parked_at_ms = Some(PARKED + 1);
    sleeper.save();
    assert!(!source.goes_on());
    sleeper.journal.parked_at_ms = Some(PARKED);
    sleeper.save();
    sleeper.vm.removing.store(true, Ordering::Release);
    assert!(!source.goes_on());
    assert!(source.save_notes(&[]).is_err());
    assert!(!sleeper.vm.directory.join(NOTES).exists());
}

#[test]
fn notes_are_over_only_once_the_sandbox_ran_again() {
    let mut sleeper = Sleeper::new(DENSE_CHECKPOINT_FORMAT);
    let id = sleeper.id;
    let note = |parked_at_ms, recorded| SleepCopyNote {
        copy: Uuid::new_v4(),
        host_id: "host-1".into(),
        generation: 3.try_into().unwrap(),
        parked_at_ms,
        recorded,
        claim: None,
    };
    let (_, source) = sleeper.open().unwrap();
    assert_eq!(source.notes().unwrap(), []);
    assert!(sleeper.node.notes_of_ended_sleeps().unwrap().is_empty());
    let shared = sleeper.vm.record.config.image.rootfs_sha256.is_some();
    let disk = sleeper.vm.root().join(rootfs::writable_drive(shared));
    fs::write(disk, b"disk").unwrap();
    let (old, now) = (note(PARKED - 1, false), note(PARKED, true));
    let both = [old.clone(), now.clone()];
    source.save_notes(&both).unwrap();
    assert_eq!(source.notes().unwrap(), both);

    let ended = |sleeper: &Sleeper| sleeper.node.notes_of_ended_sleeps().unwrap();
    assert_eq!(ended(&sleeper), [(id, vec![old.clone()])]);
    // A wake that fails can return to the same sleep.
    for phase in [Phase::Loading, Phase::Waking] {
        sleeper.journal.phase = phase;
        sleeper.save();
        assert_eq!(ended(&sleeper), [(id, vec![old.clone()])]);
    }
    sleeper.journal.phase = Phase::Awake;
    sleeper.save();
    assert_eq!(ended(&sleeper), [(id, both.to_vec())]);

    sleeper
        .node
        .forget_sleep_notes(id, std::slice::from_ref(&old))
        .unwrap();
    assert_eq!(ended(&sleeper), [(id, vec![now.clone()])]);
    sleeper
        .node
        .forget_sleep_notes(id, std::slice::from_ref(&now))
        .unwrap();
    assert!(ended(&sleeper).is_empty());
}

#[test]
fn a_clock_that_went_back_never_puts_a_new_sleep_before_a_copied_one() {
    let mut sleeper = Sleeper::new(DENSE_CHECKPOINT_FORMAT);
    let (_, source) = sleeper.open().unwrap();
    let note = SleepCopyNote {
        copy: Uuid::new_v4(),
        host_id: "host-1".into(),
        generation: 3.try_into().unwrap(),
        parked_at_ms: PARKED,
        recorded: true,
        claim: None,
    };
    source.save_notes(std::slice::from_ref(&note)).unwrap();
    assert!(sleeper.open().is_ok());

    // The journal goes on from the sleep before.
    sleeper.journal.invalidate_backup_epoch(PARKED - 1000);
    assert_eq!(sleeper.journal.parked_at_ms, Some(PARKED + 1));
    // It was lost, and the note of the copy is settled.
    sleeper.journal.parked_at_ms = Some(PARKED - 1000);
    sleeper.save();
    let id = sleeper.id;
    sleeper.node.forget_sleep_notes(id, &[note]).unwrap();
    assert!(sleeper.node.open_sleep(id, PARKED - 1000).is_err());
}

#[test]
#[ignore = "requires a reflink XFS mount at PP_BACKUP_TEST_XFS_DIR"]
fn the_image_includes_a_private_copy_of_the_disk() {
    let sleeper = Sleeper::new(crate::firecracker::SLEEP_CHECKPOINT_FORMAT);
    for directory in [&sleeper.node.snapshots, &sleeper.node.jails] {
        fs::create_dir_all(directory).unwrap();
    }
    let config = &sleeper.vm.record.config;
    let layout = DiskLayout {
        bytes: u64::from(config.resources.disk_mb.get()) * MIB,
        base_sha256: config.image.rootfs_sha256.clone(),
    };
    let path = sleeper
        .vm
        .root()
        .join(rootfs::writable_drive(layout.base_sha256.is_some()));
    let disk = File::create_new(&path).unwrap();
    disk.set_len(layout.bytes).unwrap();
    disk.write_all_at(b"before", 0).unwrap();
    let image = sleeper.node.open_sleep_image(sleeper.id, PARKED);
    let image = image.unwrap();
    assert_eq!(image.layout, layout);
    assert!(image.memory.is_some() && image.sleep.goes_on());
    disk.write_all_at(b"after!", 0).unwrap();
    let mut copied = [0; 6];
    image
        .disk
        .file
        .as_file()
        .read_exact_at(&mut copied, 0)
        .unwrap();
    assert_eq!(&copied, b"before");
}
