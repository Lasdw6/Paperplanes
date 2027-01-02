use super::*;
use crate::{
    SleepCopyNote,
    firecracker::{
        SLEEP_CHECKPOINT_FORMAT, rootfs,
        sleep::image::tests::{PARKED, STATE, Sleeper, disk_dir, memory},
    },
};
use std::os::unix::fs::FileExt;

const DISK_MIB: u64 = 16;
const LOCAL: &[u8] = b"disk before";
const STORED: &[u8] = b"disk stored";

fn disk(sleeper: &Sleeper) -> PathBuf {
    let image = &sleeper.vm.record.config.image;
    let drive = rootfs::writable_drive(image.rootfs_sha256.is_some());
    sleeper.vm.root().join(drive)
}

fn lease(revision: u64, seconds: u64) -> VmLease {
    VmLease {
        revision,
        expires_at_ms: crate::unix_millis().unwrap() + seconds * 1000,
    }
}

/// A hosted sleeper, as it was before its copy was released.
fn hosted(format: u32) -> Sleeper {
    let mut sleeper = Sleeper::new(format);
    let first = lease(1, 600);
    let window = leases::LeaseWindow::new(86_400).unwrap();
    sleeper.journal.original_disk_mib = Some(DISK_MIB);
    sleeper.journal.lease = Some(SleepLease {
        lease: first,
        window,
        boot_ms: window.deadline(first).unwrap(),
    });
    sleeper.save();
    let record = serde_json::json!({
        "sandbox_id": sleeper.id, "disk_mib": DISK_MIB, "lease": first,
    });
    write_json(&sleeper.vm.directory.join("retain.json"), &record).unwrap();
    fs::write(disk(&sleeper), LOCAL).unwrap();
    sleeper.vm.follow(&sleeper.journal).unwrap();
    sleeper
}

/// Room of the disk and of the saved memory on this server.
fn room(vm: &Machine) -> (u64, u64) {
    (
        vm.reserved_disk_mib.load(Ordering::Acquire),
        vm.sleep_image_mib.load(Ordering::Acquire),
    )
}

fn local_files(sleeper: &Sleeper) -> usize {
    let root = sleeper.vm.root();
    let files = [
        disk(sleeper),
        root.join(SLEEP_MEMORY),
        root.join(SLEEP_VMSTATE),
    ];
    files.iter().filter(|path| path.exists()).count()
}

fn note(sleeper: &Sleeper) -> SleepCopyNote {
    sleeper.source().notes().unwrap().remove(0)
}

fn away(sleeper: &Sleeper) -> SleepAway {
    let away = SleepAway {
        copy: Uuid::new_v4(),
        host_id: "host-1".into(),
        generation: 3.try_into().unwrap(),
        record_sha256: "1".repeat(64),
        claim: Uuid::new_v4(),
        stage: AwayStage::Leaving,
    };
    let note = SleepCopyNote {
        copy: away.copy,
        host_id: away.host_id.clone(),
        generation: away.generation,
        parked_at_ms: PARKED,
        recorded: true,
        claim: None,
    };
    sleeper.source().save_notes(&[note]).unwrap();
    away
}

/// The storage has the only copy, and nothing here is right any more.
fn sent_away(format: u32) -> Sleeper {
    let sleeper = hosted(format);
    let id = sleeper.id;
    let away = away(&sleeper);
    sleeper.node.leave(id, PARKED, &away).unwrap();
    sleeper.node.confirm_left(id, away.copy).unwrap();
    for name in [SLEEP_MEMORY, SLEEP_VMSTATE] {
        fs::write(sleeper.vm.root().join(name), b"useless").unwrap();
    }
    sleeper
}

/// Like `sent_away`, and nothing is left here.
fn removed(format: u32) -> Sleeper {
    let sleeper = sent_away(format);
    let copy = journal(&sleeper).away.unwrap().copy;
    sleeper.node.remove_left(sleeper.id, copy).unwrap();
    assert_removed(&sleeper);
    sleeper
}

#[test]
fn a_sandbox_that_left_keeps_no_memory_of_its_template() {
    use std::os::unix::fs::MetadataExt;
    let sleeper = sent_away(SLEEP_CHECKPOINT_FORMAT);
    let template = tempfile::tempdir_in(&sleeper.vm.directory).unwrap();
    let names = [MEMORY, VM_STATE];
    for name in names {
        let original = template.path().join(name);
        fs::write(&original, b"template").unwrap();
        fs::hard_link(original, sleeper.vm.root().join(name)).unwrap();
    }
    let copy = journal(&sleeper).away.unwrap().copy;
    sleeper.node.remove_left(sleeper.id, copy).unwrap();
    assert_removed(&sleeper);
    for name in names {
        assert!(!sleeper.vm.root().join(name).exists());
        // Other sandboxes still start from it.
        let original = template.path().join(name);
        assert_eq!(fs::metadata(original).unwrap().nlink(), 1);
    }
}

fn assert_removed(sleeper: &Sleeper) {
    assert_eq!(journal(sleeper).away.unwrap().stage, AwayStage::Removed);
    assert_eq!(local_files(sleeper), 0);
    assert_eq!(arriving_files(sleeper), 0);
    assert_eq!(room(&sleeper.vm), (0, 0));
}

fn journal(sleeper: &Sleeper) -> Journal {
    read_journal(&sleeper.vm.directory).unwrap().unwrap()
}

fn open(sleeper: &Sleeper) -> Result<Box<dyn SleepReturn>, VmmError> {
    let id = sleeper.id;
    sleeper.node.open_return(id).map(Option::unwrap)
}

fn download(arriving: &dyn SleepReturn) {
    let files = arriving.files().unwrap();
    files.disk.write_all_at(STORED, 0).unwrap();
    if let Some(file) = files.memory {
        for (index, block) in memory().chunks(4096).enumerate() {
            if block.iter().any(|&byte| byte != 0) {
                file.write_all_at(block, index as u64 * 4096).unwrap();
            }
        }
    }
}

fn arriving_files(sleeper: &Sleeper) -> usize {
    [ARRIVING_DISK, ARRIVING_MEMORY, ARRIVING_STATE]
        .iter()
        .filter(|name| sleeper.vm.directory.join(name).exists())
        .count()
}

fn assert_returned(sleeper: &Sleeper) {
    let journal = journal(sleeper);
    assert_eq!(journal.away, None);
    assert!(fs::read(disk(sleeper)).unwrap().starts_with(STORED));
    assert!(fs::read(sleeper.vm.root().join(SLEEP_MEMORY)).unwrap() == memory());
    assert_eq!(
        fs::read(sleeper.vm.root().join(SLEEP_VMSTATE)).unwrap(),
        STATE
    );
    let usable = || {
        let vm = &sleeper.vm;
        if unsafe { libc::geteuid() == 0 || libc::getegid() == vm.uid() } {
            return usable_snapshot(vm, &journal, &journal.compatibility).unwrap();
        }
        // The group cannot be right without root.
        let sparse = journal.compatibility.checkpoint_format == Some(SLEEP_CHECKPOINT_FORMAT);
        let digests = journal.digests.as_ref();
        verified_snapshot(vm.root(), &vm.verified_sleep_image, digests, sparse).unwrap()
    };
    assert!(usable());
    // Also without what the download remembered.
    *sleeper.vm.verified_sleep_image.lock().unwrap() = None;
    assert!(usable());
    assert_eq!(arriving_files(sleeper), 0);
}

fn assert_still_away(sleeper: &Sleeper) {
    assert_eq!(journal(sleeper).away.unwrap().stage, AwayStage::Away);
    assert_eq!(fs::read(disk(sleeper)).unwrap(), LOCAL);
    assert_eq!(arriving_files(sleeper), 0);
    assert_eq!(sleeper.node.snapshot_disk_mib.load(Ordering::Acquire), 0);
}

#[test]
fn files_of_a_sleep_that_left_never_start_a_vm() {
    let sleeper = hosted(SLEEP_CHECKPOINT_FORMAT);
    let (node, id) = (&sleeper.node, sleeper.id);
    assert!(node.open_return(id).unwrap().is_none());
    let away = away(&sleeper);
    node.leave(id, PARKED, &away).unwrap();
    assert_eq!(node.away(id).unwrap(), Some(away.clone()));
    assert_eq!(note(&sleeper).claim, Some(away.claim));
    for loss in [false, true] {
        assert!(matches!(
            node.unpark(id, loss, true),
            Err(VmmError::SleepBusy)
        ));
    }
    // Twice, or for another copy.
    assert!(node.leave(id, PARKED, &away).is_err());
    assert!(node.confirm_left(id, Uuid::new_v4()).is_err());

    node.confirm_left(id, away.copy).unwrap();
    assert_eq!(journal(&sleeper).away.unwrap().stage, AwayStage::Away);
    assert!(matches!(
        node.unpark(id, true, true),
        Err(VmmError::SleepBusy)
    ));
    // That was the last word.
    assert!(node.confirm_left(id, away.copy).is_err());
    assert!(open(&sleeper).unwrap().keep_local().is_err());
    assert!(journal(&sleeper).away.is_some());
}

#[test]
fn a_sleep_that_did_not_leave_goes_on_here() {
    let sleeper = hosted(SLEEP_CHECKPOINT_FORMAT);
    let (node, id) = (&sleeper.node, sleeper.id);
    let away = away(&sleeper);
    // This server claimed it back before it was sure.
    node.leave(id, PARKED, &away).unwrap();
    let arriving = open(&sleeper).unwrap();
    assert_eq!(arriving.away(), &away);
    // Needs no room, because nothing is downloaded.
    assert_eq!(node.snapshot_disk_mib.load(Ordering::Acquire), 0);
    arriving.keep_local().unwrap();
    assert_eq!(journal(&sleeper).away, None);
    // The copy still has to be marked as used.
    assert_eq!(note(&sleeper).claim, Some(away.claim));
    assert_eq!(fs::read(disk(&sleeper)).unwrap(), LOCAL);
}

#[test]
fn only_a_current_hosted_sleep_can_leave() {
    let mut sleeper = hosted(SLEEP_CHECKPOINT_FORMAT);
    let id = sleeper.id;
    let away = away(&sleeper);
    let refused = |sleeper: &Sleeper, parked_at_ms| {
        assert!(sleeper.node.leave(id, parked_at_ms, &away).is_err());
        assert_eq!(journal(sleeper).away, None);
    };
    refused(&sleeper, PARKED + 1);
    let saved = sleeper.journal.clone();
    let changes: [fn(&mut Journal); 3] = [
        |journal| journal.lease = None,
        |journal| journal.lease.as_mut().unwrap().lease.expires_at_ms = 1,
        |journal| journal.phase = Phase::Loading,
    ];
    for change in changes {
        sleeper.journal = saved.clone();
        change(&mut sleeper.journal);
        sleeper.save();
        refused(&sleeper, PARKED);
    }
    sleeper.journal = saved;
    sleeper.save();
    sleeper.vm.set_sleep_state(Some(SleepState::Waking));
    refused(&sleeper, PARKED);
    sleeper.vm.set_sleep_state(Some(SleepState::Asleep));
    sleeper.node.leave(id, PARKED, &away).unwrap();
}

#[test]
fn a_finished_download_replaces_the_files_here() {
    for format in [DENSE_CHECKPOINT_FORMAT, SLEEP_CHECKPOINT_FORMAT] {
        let sleeper = sent_away(format);
        let arriving = open(&sleeper).unwrap();
        assert_eq!(arriving.memory_bytes(), Some(memory().len() as u64));
        assert_eq!(arriving.layout().bytes, 16 * MIB);
        assert!(sleeper.node.snapshot_disk_mib.load(Ordering::Acquire) > 16);
        download(&*arriving);
        // Until the end, nothing that is here changes.
        assert_eq!(fs::read(disk(&sleeper)).unwrap(), LOCAL);
        assert!(journal(&sleeper).away.is_some());
        arriving.finish(Some(STATE)).unwrap();
        assert!(arriving.finish(Some(STATE)).is_err());
        drop(arriving);
        assert_returned(&sleeper);
        assert_eq!(sleeper.node.snapshot_disk_mib.load(Ordering::Acquire), 0);
    }
}

#[test]
fn without_its_memory_only_the_disk_comes_back() {
    let sleeper = sent_away(SLEEP_CHECKPOINT_FORMAT);
    let arriving = open(&sleeper).unwrap();
    download(&*arriving);
    arriving.finish(None).unwrap();
    drop(arriving);
    let journal = journal(&sleeper);
    assert!(journal.disk_only() && journal.away.is_none());
    assert!(fs::read(disk(&sleeper)).unwrap().starts_with(STORED));
    for name in [SLEEP_MEMORY, SLEEP_VMSTATE] {
        assert!(!sleeper.vm.root().join(name).exists());
    }
    assert_eq!(arriving_files(&sleeper), 0);
}

#[test]
fn memory_that_this_server_cannot_use_is_not_downloaded() {
    let mut sleeper = sent_away(SLEEP_CHECKPOINT_FORMAT);
    sleeper.journal = journal(&sleeper);
    sleeper.journal.asleep_until_ms = 1;
    sleeper.save();
    let arriving = open(&sleeper).unwrap();
    assert_eq!(arriving.memory_bytes(), None);
    assert!(arriving.files().unwrap().memory.is_none());
}

#[test]
fn a_sandbox_still_comes_back_after_its_memory_has_expired() {
    for prepare in [sent_away, removed] {
        let mut sleeper = prepare(SLEEP_CHECKPOINT_FORMAT);
        sleeper.journal = journal(&sleeper);
        sleeper.journal.asleep_until_ms = 1;
        sleeper.save();
        // The server looks for expired memory all the time.
        for _ in 0..2 {
            sleeper.node.expire_sleep(&sleeper.vm).unwrap();
        }
        assert_eq!(journal(&sleeper).phase, Phase::Asleep);
        let arriving = open(&sleeper).unwrap();
        assert_eq!(arriving.memory_bytes(), None);
        download(&*arriving);
        arriving.finish(None).unwrap();
        drop(arriving);
        assert!(journal(&sleeper).disk_only() && journal(&sleeper).away.is_none());
        assert!(fs::read(disk(&sleeper)).unwrap().starts_with(STORED));
    }
}

#[test]
fn a_delete_or_an_expiry_ends_the_download_and_nothing_is_installed() {
    let ends: [fn(&Sleeper); 4] = [
        |sleeper| sleeper.vm.removing.store(true, Ordering::Release),
        |sleeper| sleeper.vm.lease_expired.store(true, Ordering::Release),
        |sleeper| {
            let mut journal = journal(sleeper);
            journal.lease.as_mut().unwrap().lease.expires_at_ms = 1;
            journal.save(&sleeper.vm.directory).unwrap();
        },
        |sleeper| {
            let mut journal = journal(sleeper);
            journal.parked_at_ms = Some(PARKED + 1);
            journal.save(&sleeper.vm.directory).unwrap();
        },
    ];
    for (index, end) in ends.into_iter().enumerate() {
        let sleeper = sent_away(SLEEP_CHECKPOINT_FORMAT);
        let arriving = open(&sleeper).unwrap();
        download(&*arriving);
        assert!(arriving.goes_on(), "{index}");
        end(&sleeper);
        assert!(!arriving.goes_on(), "{index}");
        assert!(arriving.finish(Some(STATE)).is_err(), "{index}");
        drop(arriving);
        assert_still_away(&sleeper);
    }
}

#[test]
fn a_lease_renewed_during_the_download_counts() {
    let sleeper = sent_away(SLEEP_CHECKPOINT_FORMAT);
    let id = sleeper.id;
    let arriving = open(&sleeper).unwrap();
    download(&*arriving);
    assert!(sleeper.node.persist_lease(id, lease(2, 1200)).unwrap());
    assert!(arriving.goes_on());

    // A crash can leave the renewal in only one of the two files.
    let mut old = journal(&sleeper);
    let current = old.lease.as_mut().unwrap();
    (current.lease.revision, current.lease.expires_at_ms) = (1, 1);
    old.save(&sleeper.vm.directory).unwrap();
    assert!(arriving.goes_on());
    arriving.finish(Some(STATE)).unwrap();
    assert_eq!(journal(&sleeper).lease.unwrap().lease.revision, 2);
    drop(arriving);
    assert_returned(&sleeper);
}

#[test]
fn the_end_of_a_download_waits_for_a_short_lock() {
    let sleeper = sent_away(SLEEP_CHECKPOINT_FORMAT);
    let arriving = open(&sleeper).unwrap();
    download(&*arriving);
    let (locked, wait) = std::sync::mpsc::channel();
    let vm = Arc::clone(&sleeper.vm);
    let other = thread::spawn(move || {
        let _lifecycle = vm.lifecycle.lock().unwrap();
        locked.send(()).unwrap();
        thread::sleep(Duration::from_millis(100));
    });
    wait.recv().unwrap();
    arriving.finish(Some(STATE)).unwrap();
    other.join().unwrap();
    drop(arriving);
    assert_returned(&sleeper);
}

#[test]
fn without_room_nothing_is_created() {
    let sleeper = sent_away(SLEEP_CHECKPOINT_FORMAT);
    let used = &sleeper.node.snapshot_disk_mib;
    used.store(1 << 50, Ordering::Release);
    assert!(matches!(open(&sleeper), Err(VmmError::HostCapacity { .. })));
    assert_eq!(used.load(Ordering::Acquire), 1 << 50);
    used.store(0, Ordering::Release);
    assert_still_away(&sleeper);
    // With room again, the same wake works.
    let arriving = open(&sleeper).unwrap();
    download(&*arriving);
    arriving.finish(Some(STATE)).unwrap();
    drop(arriving);
    assert_returned(&sleeper);
}

#[test]
fn an_abandoned_download_leaves_nothing_behind() {
    let sleeper = sent_away(SLEEP_CHECKPOINT_FORMAT);
    let arriving = open(&sleeper).unwrap();
    download(&*arriving);
    assert_eq!(arriving_files(&sleeper), 2);
    drop(arriving);
    assert_still_away(&sleeper);

    // After a crash, the next start removes them.
    let vm = sleeper.vm.record.id;
    let directory = sleeper.node.instances().join(vm.to_string());
    fs::create_dir_all(&directory).unwrap();
    for name in [ARRIVING_DISK, ARRIVING_MEMORY, ARRIVING_STATE] {
        fs::write(directory.join(name), b"part").unwrap();
    }
    let sleepers = vec![(sleeper.vm.record.clone(), journal(&sleeper))];
    sleeper.node.load_sleepers(sleepers).unwrap();
    assert_eq!(fs::read_dir(&directory).unwrap().count(), 0);
}

/// What a server finds that stopped at `point` while it finished a download.
fn crashed(case: &str, point: &str, state: Option<&[u8]>) -> Sleeper {
    if std::env::var_os("PP_SLEEP_TEST_FAULT").is_some() {
        let sleeper = sent_away(SLEEP_CHECKPOINT_FORMAT);
        let arriving = open(&sleeper).unwrap();
        download(&*arriving);
        let _ = arriving.finish(state);
        panic!("fault was not reached");
    }
    let directory = disk_dir();
    let case = format!("firecracker::sleep::away::tests::{case}");
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &case, "--nocapture"])
        .env("PP_SLEEP_TEST_FAULT", point)
        .env("PP_BACKUP_TEST_XFS_DIR", directory.path())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(72));
    Sleeper::reopen(directory)
}

/// From the journal entry on, the sandbox can wake and sleep again. So useless memory must be
/// gone by then, or its removal could hit the memory of the next sleep.
#[test]
fn useless_memory_is_gone_before_the_sandbox_counts_as_back() {
    let case = "useless_memory_is_gone_before_the_sandbox_counts_as_back";
    let sleeper = crashed(case, "arrived_saved", None);
    let journal = journal(&sleeper);
    assert!(journal.disk_only() && journal.away.is_none());
    assert!(fs::read(disk(&sleeper)).unwrap().starts_with(STORED));
    for name in [SLEEP_MEMORY, SLEEP_VMSTATE] {
        assert!(!sleeper.vm.root().join(name).exists());
    }
}

#[test]
fn a_crash_before_the_last_step_leaves_the_sandbox_away() {
    let case = "a_crash_before_the_last_step_leaves_the_sandbox_away";
    let sleeper = crashed(case, "arrived_files", Some(STATE));
    let id = sleeper.id;
    // The files are complete, but that is not written down.
    assert!(fs::read(disk(&sleeper)).unwrap().starts_with(STORED));
    assert_eq!(journal(&sleeper).away.unwrap().stage, AwayStage::Away);
    assert!(matches!(
        sleeper.node.unpark(id, true, true),
        Err(VmmError::SleepBusy)
    ));
    let arriving = open(&sleeper).unwrap();
    download(&*arriving);
    arriving.finish(Some(STATE)).unwrap();
    drop(arriving);
    assert_returned(&sleeper);
}

#[test]
fn files_go_only_after_the_sandbox_has_left() {
    let sleeper = hosted(SLEEP_CHECKPOINT_FORMAT);
    let (node, id) = (&sleeper.node, sleeper.id);
    let before = room(&sleeper.vm);
    assert!(before.0 == DISK_MIB && before.1 > 0);
    let kept = |copy| {
        assert!(matches!(
            node.remove_left(id, copy),
            Err(VmmError::SleepBusy)
        ));
        assert_eq!(local_files(&sleeper), 3);
        assert_eq!(room(&sleeper.vm), before);
    };
    let away = away(&sleeper);
    kept(away.copy);
    node.leave(id, PARKED, &away).unwrap();
    kept(away.copy);
    node.confirm_left(id, away.copy).unwrap();
    kept(Uuid::new_v4());
    for _ in 0..2 {
        node.remove_left(id, away.copy).unwrap();
        assert_removed(&sleeper);
    }
    // Nothing here starts a VM, and only this sandbox's small folder is left.
    assert!(matches!(
        node.unpark(id, true, true),
        Err(VmmError::SleepBusy)
    ));
    assert!(sleeper.vm.directory.join("retain.json").exists());
    // What the copy still needs is remembered.
    assert_eq!(node.away(id).unwrap().unwrap().claim, away.claim);
}

#[test]
fn a_sandbox_without_files_comes_back_and_takes_its_room_again() {
    for format in [DENSE_CHECKPOINT_FORMAT, SLEEP_CHECKPOINT_FORMAT] {
        let sleeper = removed(format);
        let before = (DISK_MIB, journal(&sleeper).memory_storage_bytes());
        // A crash can have left a file that nobody counts.
        fs::write(disk(&sleeper), LOCAL).unwrap();
        let arriving = open(&sleeper).unwrap();
        assert_eq!(local_files(&sleeper), 0);
        // First the room, then the download.
        assert!(sleeper.node.snapshot_disk_mib.load(Ordering::Acquire) > DISK_MIB);
        download(&*arriving);
        arriving.finish(Some(STATE)).unwrap();
        drop(arriving);
        assert_returned(&sleeper);
        let after = room(&sleeper.vm);
        assert_eq!(after.0, before.0);
        assert!(after.1 * MIB >= before.1 && after.1 > 0);
        assert_eq!(sleeper.node.snapshot_disk_mib.load(Ordering::Acquire), 0);
    }
}

#[test]
fn a_sandbox_without_files_stays_away_when_its_download_ends_early() {
    let sleeper = removed(SLEEP_CHECKPOINT_FORMAT);
    let used = &sleeper.node.snapshot_disk_mib;
    used.store(1 << 50, Ordering::Release);
    assert!(matches!(open(&sleeper), Err(VmmError::HostCapacity { .. })));
    used.store(0, Ordering::Release);
    assert_removed(&sleeper);
    let arriving = open(&sleeper).unwrap();
    download(&*arriving);
    drop(arriving);
    assert_removed(&sleeper);
    assert_eq!(used.load(Ordering::Acquire), 0);
}

#[test]
fn a_restarted_server_counts_no_room_for_files_that_are_gone() {
    for gone in [false, true] {
        let sleeper = if gone {
            removed(SLEEP_CHECKPOINT_FORMAT)
        } else {
            sent_away(SLEEP_CHECKPOINT_FORMAT)
        };
        let directory = sleeper
            .node
            .instances()
            .join(sleeper.vm.record.id.to_string());
        fs::create_dir_all(&directory).unwrap();
        let sleepers = vec![(sleeper.vm.record.clone(), journal(&sleeper))];
        sleeper.node.load_sleepers(sleepers).unwrap();
        let vm = sleeper.node.machine(journal(&sleeper).id).unwrap();
        assert!(!Arc::ptr_eq(&vm, &sleeper.vm));
        assert_eq!(room(&vm) == (0, 0), gone);
        assert_eq!(room(&vm), room(&sleeper.vm));
    }
}

#[test]
fn a_deleted_sandbox_without_files_keeps_no_room() {
    for gone in [false, true] {
        let sleeper = if gone {
            removed(SLEEP_CHECKPOINT_FORMAT)
        } else {
            sent_away(SLEEP_CHECKPOINT_FORMAT)
        };
        let (node, id) = (&sleeper.node, sleeper.id);
        let away = node.away(id).unwrap();
        let before = node.retained_disk_mib.load(Ordering::Acquire);
        node.retire_retained(id).unwrap();
        assert!(matches!(node.machine(id), Err(VmmError::NotFound(_))));
        let kept = if gone { 0 } else { DISK_MIB };
        let counted = node.retained_disk_mib.load(Ordering::Acquire);
        assert_eq!(counted - before, kept);
        let marker = node.retained_dir.join(id.to_string()).join("retain.json");
        let marker: serde_json::Value = read_json(&marker).unwrap();
        assert_eq!(marker["disk_mib"], kept);
        // A last backup still finds the copy, and no disk here is taken for it.
        assert_eq!(node.away(id).unwrap(), away);
        if gone {
            assert!(matches!(
                node.capture_archived_disk(id, false),
                Err(VmmError::NotFound(_))
            ));
            // It cannot start again from a disk here, and trying changes nothing.
            assert!(matches!(
                node.stage_placement_source(id),
                Err(VmmError::NotFound(_))
            ));
            assert_eq!(node.away(id).unwrap(), away);
        }
    }
}

#[test]
fn a_crash_while_files_are_removed_loses_no_room_and_no_sandbox() {
    const CASE: &str = "firecracker::sleep::away::tests::\
        a_crash_while_files_are_removed_loses_no_room_and_no_sandbox";
    if std::env::var_os("PP_SLEEP_TEST_FAULT").is_some() {
        let sleeper = sent_away(SLEEP_CHECKPOINT_FORMAT);
        let copy = journal(&sleeper).away.unwrap().copy;
        let _ = sleeper.node.remove_left(sleeper.id, copy);
        panic!("fault was not reached");
    }
    for remove_first in [false, true] {
        let directory = disk_dir();
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", CASE, "--nocapture"])
            .env("PP_SLEEP_TEST_FAULT", "left_files_removed")
            .env("PP_BACKUP_TEST_XFS_DIR", directory.path())
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(72));
        let sleeper = Sleeper::reopen(directory);
        let id = sleeper.id;
        // The files are gone, but that is not written down, so their room is still counted.
        assert_eq!(local_files(&sleeper), 0);
        let away = journal(&sleeper).away.unwrap();
        assert_eq!(away.stage, AwayStage::Away);
        let counted = reserved_mib(&sleeper.vm.record, &journal(&sleeper));
        assert!(counted.0 == DISK_MIB && counted.1 > 0);
        if remove_first {
            sleeper.node.remove_left(id, away.copy).unwrap();
            assert_removed(&sleeper);
        }
        let arriving = open(&sleeper).unwrap();
        download(&*arriving);
        arriving.finish(Some(STATE)).unwrap();
        drop(arriving);
        assert_returned(&sleeper);
        assert_eq!(room(&sleeper.vm), counted);
    }
}

#[test]
fn the_inventory_says_where_the_files_are() {
    let sleeper = hosted(SLEEP_CHECKPOINT_FORMAT);
    let (node, id) = (&sleeper.node, sleeper.id);
    sleeper.vm.set_sleep_state(Some(SleepState::Asleep));
    let stage = || {
        let inventory = node.power_inventory().unwrap();
        assert!(inventory.sleeping.contains_key(&id));
        inventory.away.get(&id).copied()
    };
    assert_eq!(stage(), None);
    let away = away(&sleeper);
    node.leave(id, PARKED, &away).unwrap();
    assert_eq!(stage(), Some(AwayStage::Leaving));
    node.confirm_left(id, away.copy).unwrap();
    assert_eq!(stage(), Some(AwayStage::Away));
    node.remove_left(id, away.copy).unwrap();
    assert_eq!(stage(), Some(AwayStage::Removed));
    let arriving = open(&sleeper).unwrap();
    download(&*arriving);
    assert_eq!(stage(), Some(AwayStage::Removed));
    arriving.finish(Some(STATE)).unwrap();
    assert_eq!(stage(), None);
}

/// The last backup needs only the disk.
#[test]
#[ignore = "requires a reflink XFS mount at PP_BACKUP_TEST_XFS_DIR"]
fn the_disk_can_be_read_without_a_readable_journal() {
    for ended in [false, true] {
        let sleeper = hosted(SLEEP_CHECKPOINT_FORMAT);
        let (node, id) = (&sleeper.node, sleeper.id);
        let bytes = u64::from(sleeper.vm.record.config.resources.disk_mb.get()) * MIB;
        let file = File::options().write(true).open(disk(&sleeper)).unwrap();
        file.set_len(bytes).unwrap();
        fs::create_dir_all(&node.snapshots).unwrap();
        write_json(
            &sleeper.vm.directory.join("vm.json"),
            &serde_json::to_value(&sleeper.vm.record).unwrap(),
        )
        .unwrap();
        fs::write(sleeper.vm.directory.join(JOURNAL), b"{").unwrap();
        if ended {
            fs::create_dir_all(&node.retained_dir).unwrap();
            let retained = node.retained_dir.join(id.to_string());
            fs::rename(&sleeper.vm.directory, retained).unwrap();
            node.machines().unwrap().remove(&id);
        }
        assert!(node.away(id).is_err(), "{ended}");
        let (copy, layout, _) = node.capture_backup_disk(id).unwrap();
        assert_eq!(layout.bytes, bytes);
        let mut start = [0; LOCAL.len()];
        copy.file.as_file().read_exact_at(&mut start, 0).unwrap();
        assert_eq!(start, LOCAL);
    }
}

/// A spare that waits for the next create.
fn idle_spare(sleeper: &Sleeper, mib: u64) -> Uuid {
    let directory = sleeper.node.instances().join("spare");
    fs::create_dir_all(directory.join("root")).unwrap();
    let process = crate::firecracker::Process::new(Command::new("true").spawn().unwrap()).unwrap();
    let mut spare = crate::firecracker::tests::test_machine_with_process(&directory, process);
    spare.internal.store(true, Ordering::Release);
    spare.idle_warm.store(true, Ordering::Release);
    spare.warm_profile = Some("agent".into());
    spare.record.config.resources.disk_mb = u32::try_from(mib).unwrap().try_into().unwrap();
    spare.reserved_disk_mib.store(mib, Ordering::Release);
    let id = spare.record.id;
    sleeper.node.machines().unwrap().insert(id, Arc::new(spare));
    id
}

#[test]
fn a_spare_gives_its_room_to_a_sandbox_that_comes_back() {
    let sleeper = removed(SLEEP_CHECKPOINT_FORMAT);
    let node = &sleeper.node;
    let budget = crate::firecracker::disk_budget_mib(&node.jails, node.limits.disk_reserve_mib);
    // It took the room that the sleeper gave back, and all other room.
    let spare = idle_spare(&sleeper, budget.unwrap().0);
    let arriving = open(&sleeper).unwrap();
    assert!(!node.machines().unwrap().contains_key(&spare));
    download(&*arriving);
    arriving.finish(Some(STATE)).unwrap();
    drop(arriving);
    assert_returned(&sleeper);
}

#[test]
fn a_delete_during_a_download_removes_what_arrived() {
    let sleeper = removed(SLEEP_CHECKPOINT_FORMAT);
    let (node, id) = (&sleeper.node, sleeper.id);
    let arriving = open(&sleeper).unwrap();
    download(&*arriving);
    assert_eq!(arriving_files(&sleeper), 2);
    node.retire_retained(id).unwrap();
    assert!(!arriving.goes_on());
    drop(arriving);
    let kept = node.retained_dir.join(id.to_string());
    assert!(kept.join("retain.json").exists());
    for name in [ARRIVING_DISK, ARRIVING_MEMORY] {
        assert!(!kept.join(name).exists(), "{name}");
    }
}

#[test]
fn a_replaced_journal_does_not_end_a_sleep_whose_disk_is_only_in_the_storage() {
    let sleeper = removed(SLEEP_CHECKPOINT_FORMAT);
    let id = sleeper.id;
    let ended = || sleeper.node.notes_of_ended_sleeps().unwrap();
    assert!(ended().is_empty());
    // As after a reboot that found the journal damaged.
    let mut replaced = journal(&sleeper);
    replaced.forget_memory();
    replaced.away = None;
    replaced.parked_at_ms = None;
    replaced.invalidate_backup_epoch(PARKED + 1000);
    replaced.save(&sleeper.vm.directory).unwrap();
    assert!(ended().is_empty());
    // With its disk here, it has slept again.
    fs::write(disk(&sleeper), LOCAL).unwrap();
    let [(sandbox, notes)] = &ended()[..] else {
        panic!("one sleep ended");
    };
    assert_eq!((*sandbox, notes.len()), (id, 1));
    assert!(notes[0].claim.is_some());
}
