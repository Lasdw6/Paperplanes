//! Repeat sleeps that start from a copy of the image the guest woke from.
use super::*;
use crate::firecracker::sleep::{
    ADD_BALLOON, CAPTURE_TIME_USED, CHANGE_LOADED_IMAGE, Capture, FAIL_WAKE_COMMIT,
    FAIL_WAKE_RESUME, FILL_REFLINK_DISK, LAST_CAPTURE, LAST_SAVE_TIMEOUT, PAUSE_COMMIT_TEST,
    PAUSE_REFLINK_TEST, PAUSE_SAVE_TEST, SLOW_REFLINK, SaveRates, SaveTestGate,
    image_bytes_for_test, image_pieces_for_test, keep_sleep_base_for_test,
    write_format_one_for_test,
};
use crate::firecracker::sleep::{
    AFTER_MARKER_TEST, BEFORE_ENDING_SAVES, BEFORE_MARKER_TEST, BEFORE_PAUSE_TEST,
    FIRECRACKER_SYNCS,
};
use pp_api::power::{IdleSleepRefusal, SleepState};
use std::{cell::RefCell, os::fd::AsRawFd, os::unix::fs::FileExt, thread::LocalKey};

type Gate = &'static LocalKey<RefCell<Option<SaveTestGate>>>;

pub(super) const MARKER: &str = "grep -qx present /dev/shm/marker";

pub(super) fn boot(node: &Firecracker, memory_mib: u32) -> (Uuid, Arc<Machine>) {
    let (_, mut config) = profile_and_config(node);
    config.resources.memory_mb = NonZeroU32::new(memory_mib).unwrap();
    let id = Uuid::new_v4();
    node.create(id, &config).unwrap();
    node.start(id).unwrap();
    exec(node, id, "echo present >/dev/shm/marker");
    (id, node.machine(id).unwrap())
}

fn sleep(node: &Firecracker, id: Uuid) -> Option<Capture> {
    LAST_CAPTURE.with(|value| value.set(None));
    sleep_when_ready(node, id, background_sleep_policy());
    LAST_CAPTURE.with(|value| value.take())
}

fn sleep_and_wake(node: &Firecracker, id: Uuid) -> Option<Capture> {
    let capture = sleep(node, id);
    assert!(node.wake(id, false).unwrap());
    capture
}

fn automatic(node: &Firecracker, id: Uuid) -> Result<(), VmmError> {
    automatic_within(node, id, None)
}

// `left` is the time until the lease ends, counted again for each attempt.
pub(super) fn automatic_within(
    node: &Firecracker,
    id: Uuid,
    left: Option<Duration>,
) -> Result<(), VmmError> {
    let deadline = Instant::now() + Duration::from_secs(40);
    loop {
        let attempt = crate::IdleSleepAttempt {
            number: crate::create_clock_us(),
            lease_cutoff_ms: left
                .map(|left| crate::unix_millis().unwrap() + left.as_millis() as u64),
        };
        match node.idle_sleep(id, background_sleep_policy(), attempt) {
            Err(
                VmmError::SleepBusy
                | VmmError::IdleSleepRefused(
                    IdleSleepRefusal::CpuBusy | IdleSleepRefusal::ActivityUnknown,
                ),
            ) if Instant::now() < deadline => thread::sleep(Duration::from_millis(250)),
            result => return result,
        }
    }
}

// Runs one explicit sleep and calls `during` while it waits at the gate. A
// guest that is briefly busy never reaches the gate, so that sleep is retried.
fn sleep_with(
    node: &Firecracker,
    id: Uuid,
    gate: Gate,
    during: impl FnOnce(),
) -> (Result<(), VmmError>, Option<Capture>) {
    order_sleep_with(node, id, background_sleep_policy(), gate, during)
}

fn order_sleep_with(
    node: &Firecracker,
    id: Uuid,
    policy: pp_profile::SleepPolicy,
    gate: Gate,
    during: impl FnOnce(),
) -> (Result<(), VmmError>, Option<Capture>) {
    let deadline = Instant::now() + Duration::from_secs(40);
    let mut during = Some(during);
    loop {
        let (entered, waiting) = std::sync::mpsc::channel();
        let (release, proceed) = std::sync::mpsc::channel();
        let result = thread::scope(|scope| {
            let capture = scope.spawn(move || {
                gate.with(|slot| {
                    *slot.borrow_mut() = Some(SaveTestGate {
                        entered,
                        release: proceed,
                    });
                });
                let result = node.sleep(id, policy);
                gate.with(|slot| slot.borrow_mut().take());
                (result, LAST_CAPTURE.with(|value| value.take()))
            });
            // The sender is dropped when the attempt ends early.
            if waiting.recv_timeout(Duration::from_secs(40)).is_ok() {
                during.take().unwrap()();
                release.send(()).unwrap();
            }
            capture.join().unwrap()
        });
        if during.is_none() {
            return result;
        }
        assert!(Instant::now() < deadline, "{result:?}");
        thread::sleep(Duration::from_millis(250));
    }
}

fn base(vm: &Machine) -> Option<Arc<fs::File>> {
    vm.sleep_base.lock().unwrap().clone()
}

// Descriptors of this process that still hold an unlinked sleep image.
fn held_images() -> usize {
    fs::read_dir("/proc/self/fd")
        .unwrap()
        .filter_map(|entry| fs::read_link(entry.ok()?.path()).ok())
        .filter(|path| path.to_string_lossy().contains("sleep-memory"))
        .count()
}

fn cgroup(vm: &Machine) -> PathBuf {
    cgroup_root().join(vm.record.id.to_string())
}

// Drop the base from the page cache, also where the guest maps it. Without this
// Firecracker saves every page and a wrong starting image would go unnoticed.
fn evict_base(vm: &Machine) {
    let processes = fs::read_to_string(cgroup(vm).join("cgroup.procs")).unwrap();
    let pid = processes.lines().next().unwrap();
    let maps = fs::read_to_string(format!("/proc/{pid}/maps")).unwrap();
    let range = maps
        .lines()
        .find(|line| line.contains("/sleep-memory"))
        .and_then(|line| line.split_whitespace().next()?.split_once('-'))
        .unwrap();
    let address = |value| usize::from_str_radix(value, 16).unwrap();
    let (start, end) = (address(range.0), address(range.1));
    let memory = libc::iovec {
        iov_base: start as *mut libc::c_void,
        iov_len: end - start,
    };
    let process = vm.process.lock().unwrap();
    let pidfd = process.as_ref().unwrap().pidfd.as_raw_fd();
    // SAFETY: the range names memory of the other process. This request only
    // writes back or drops pages, and pages without swap stay where they are.
    let result = unsafe {
        libc::syscall(
            libc::SYS_process_madvise,
            pidfd,
            &memory,
            1,
            libc::MADV_PAGEOUT,
            0,
        )
    };
    assert!(result > 0, "{}", std::io::Error::last_os_error());
    drop(process);
    // SAFETY: the descriptor refers to a regular file.
    let result = unsafe {
        libc::posix_fadvise(
            base(vm).unwrap().as_raw_fd(),
            0,
            0,
            libc::POSIX_FADV_DONTNEED,
        )
    };
    assert_eq!(result, 0);
}

pub(super) fn assert_clean_after_refusal(node: &Firecracker, id: Uuid, vm: &Machine) {
    assert_eq!(node.power(id).unwrap().power, SleepState::Awake);
    assert!(vm.alive().unwrap());
    assert!(!vm.root().join("sleep-memory").exists());
    assert!(!vm.root().join("sleep-vmstate").exists());
    assert!(!crate::firecracker::sleep::has_marker(&vm.directory).unwrap());
    assert_eq!(node.snapshot_disk_mib.load(Ordering::Acquire), 0);
    let leftovers = fs::read_dir(&vm.directory).unwrap().filter(|entry| {
        let name = entry.as_ref().unwrap().file_name();
        name.to_string_lossy().starts_with(".sleep-rollback-")
    });
    assert_eq!(leftovers.count(), 0);
}

// Each `step` checks all data since the last one, then writes random pages,
// clears others and reads part of the disk back into memory.
const WORKLOAD: &str = r#"
cat >/dev/shm/work.py <<'PY'
import hashlib, mmap, os, random, signal
page = 4096
size = int(os.environ['WORK_MIB']) << 20
data = mmap.mmap(-1, size, flags=mmap.MAP_PRIVATE)
for at in range(0, size, 1 << 20):
    data[at:at + (1 << 20)] = os.urandom(1 << 20)
with open('/root/blob', 'wb') as out:
    for _ in range(24):
        out.write(os.urandom(1 << 20))
    os.fsync(out.fileno())
blob = hashlib.sha256(open('/root/blob', 'rb').read()).hexdigest()
expected = hashlib.sha256(data).hexdigest()
step = 0
def work(number, frame):
    global expected, step
    good = hashlib.sha256(data).hexdigest() == expected
    for _ in range(1500):
        at = random.randrange(size // page) * page
        data[at:at + page] = os.urandom(page)
    for _ in range(500):
        at = random.randrange(size // page) * page
        data[at:at + page] = bytes(page)
    open('/proc/sys/vm/drop_caches', 'w').write('3')
    good = good and hashlib.sha256(open('/root/blob', 'rb').read()).hexdigest() == blob
    expected = hashlib.sha256(data).hexdigest()
    step += 1
    with open('/dev/shm/work.tmp', 'w') as out:
        print(step if good else 'corrupt', file=out)
    os.replace('/dev/shm/work.tmp', '/dev/shm/work-done')
signal.signal(signal.SIGUSR1, work)
open('/dev/shm/work-ready', 'w').close()
while True:
    signal.pause()
PY
nohup python3 /dev/shm/work.py >/dev/shm/work-log 2>&1 </dev/null &
echo $! >/dev/shm/work-pid
while ! test -e /dev/shm/work-ready; do
    kill -0 "$(cat /dev/shm/work-pid)" || { cat /dev/shm/work-log; exit 1; }
    sleep 0.1
done
"#;

fn start_work(node: &Firecracker, id: Uuid, mib: u32) {
    let script = format!("export WORK_MIB={mib}\n{WORKLOAD}");
    exec_with_timeout(node, id, &script, 60_000);
}

fn step(node: &Firecracker, id: Uuid, expected: u32) {
    let script = r#"
rm -f /dev/shm/work-done
kill -USR1 "$(cat /dev/shm/work-pid)"
while ! test -s /dev/shm/work-done; do sleep 0.05; done
cat /dev/shm/work-done"#;
    let done = exec_with_timeout(node, id, script, 60_000);
    assert_eq!(done.trim(), expected.to_string());
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn resleep_chain_matches_guest_memory_with_cached_and_evicted_bases() {
    let fixture = Fixture::from_env();
    let node = sleep_enabled_fixture(&fixture);
    let (id, vm) = boot(&node, 512);
    start_work(&node, id, 128);
    step(&node, id, 1);
    assert_eq!(sleep_and_wake(&node, id), Some(Capture::Fresh));

    for cycle in 1..=6 {
        assert!(base(&vm).is_some());
        assert_eq!(held_images(), 1);
        step(&node, id, cycle + 1);
        let evicted = cycle % 3 != 0;
        if evicted {
            evict_base(&vm);
        }
        let (result, capture) = sleep_with(&node, id, &PAUSE_COMMIT_TEST, || {
            assert!(assert_image_matches_guest(&vm) > 1000);
            let image = fs::File::open(vm.root().join("sleep-memory")).unwrap();
            let (written, data) = image_bytes_for_test(&image);
            let stored = image.metadata().unwrap().blocks() * 512;
            eprintln!(
                "cycle={cycle} evicted={evicted} written={written} data={data} stored={stored}"
            );
            // Space that holds no data would inflate the next time estimate.
            assert!(stored < data + 4 * MIB, "{stored} bytes for {data}");
            if evicted {
                // The image depends on its base, so this run can find an error.
                assert!(written + 32 * MIB < data, "the base was not evicted");
            }
        });
        result.unwrap();
        assert_eq!(capture, Some(Capture::OnBase));
        // Only the new image remains, and only it is charged.
        assert_eq!(held_images(), 0);
        assert_eq!(node.snapshot_disk_mib.load(Ordering::Acquire), 0);
        let stored = fs::metadata(vm.root().join("sleep-memory"))
            .unwrap()
            .blocks()
            * 512;
        let charged = vm.sleep_image_mib.load(Ordering::Acquire);
        assert!(charged.abs_diff(stored / MIB) <= 2, "{charged} {stored}");
        if cycle == 4 {
            // An image from alpha.24 or alpha.25 also works as a base.
            write_format_one_for_test(&vm);
        }
        assert!(node.wake(id, false).unwrap());
        assert_eq!(node.power(id).unwrap().boot, 1);
        assert!(!vm.root().join("sleep-memory").exists());
    }
    step(&node, id, 8);
    exec(&node, id, MARKER);
    drop(vm);
    node.delete(id).unwrap();
    assert_eq!(held_images(), 0);
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn resleep_after_a_cancelled_or_full_disk_capture_loses_nothing() {
    let fixture = Fixture::from_env();
    let node = sleep_enabled_fixture(&fixture);
    let (id, vm) = boot(&node, 512);
    start_work(&node, id, 128);
    assert_eq!(sleep_and_wake(&node, id), Some(Capture::Fresh));
    let charged = vm.sleep_image_mib.load(Ordering::Acquire);
    let mut steps = 0;
    let mut work = || {
        steps += 1;
        step(&node, id, steps);
        evict_base(&vm);
    };

    // A request arrives after the copy, after the save, and before the commit.
    for gate in [
        &PAUSE_REFLINK_TEST as Gate,
        &PAUSE_SAVE_TEST,
        &PAUSE_COMMIT_TEST,
    ] {
        work();
        let (result, capture) = sleep_with(&node, id, gate, || {
            let reserved = node.snapshot_disk_mib.load(Ordering::Acquire);
            assert_eq!(
                reserved,
                512 + 16,
                "a sleep must reserve the full guest size"
            );
            vm.signal_sleep_demand();
        });
        assert!(matches!(result, Err(VmmError::SleepBusy)), "{result:?}");
        assert_eq!(capture, Some(Capture::OnBase));
        assert_clean_after_refusal(&node, id, &vm);
        assert_eq!(held_images(), 1);
        assert_eq!(vm.sleep_image_mib.load(Ordering::Acquire), charged);
    }

    // The volume fills up while Firecracker writes into the copy.
    work();
    let filler = fixture.sandbox.join("filler");
    let (result, capture) = sleep_with(&node, id, &PAUSE_REFLINK_TEST, || {
        let file = fs::File::create(&filler).unwrap();
        let (mut offset, mut size) = (0, 1_i64 << 30);
        while size >= 4096 {
            // SAFETY: the descriptor is open for writing.
            if unsafe { libc::fallocate(file.as_raw_fd(), 0, offset, size) } == 0 {
                offset += size;
            } else {
                size /= 2;
            }
        }
    });
    fs::remove_file(&filler).unwrap();
    assert!(
        matches!(
            result,
            Err(VmmError::HostCapacity {
                resource: "disk",
                ..
            })
        ),
        "{result:?}"
    );
    assert_eq!(capture, Some(Capture::OnBase));
    assert_clean_after_refusal(&node, id, &vm);
    assert_eq!(held_images(), 1);

    // The volume is already full when the copy itself is made.
    let deadline = Instant::now() + Duration::from_secs(40);
    FILL_REFLINK_DISK.with(|value| value.set(true));
    while FILL_REFLINK_DISK.with(std::cell::Cell::get) {
        assert!(Instant::now() < deadline);
        let result = node.sleep(id, background_sleep_policy());
        assert!(
            matches!(
                result,
                Err(VmmError::SleepBusy
                    | VmmError::IdleSleepRefused(_)
                    | VmmError::HostCapacity {
                        resource: "disk",
                        ..
                    })
            ),
            "{result:?}"
        );
    }
    assert_clean_after_refusal(&node, id, &vm);
    assert_eq!(held_images(), 1);

    // Everything the failed captures saw is still in the next image.
    work();
    let (result, capture) = sleep_with(&node, id, &PAUSE_COMMIT_TEST, || {
        assert_image_matches_guest(&vm);
    });
    result.unwrap();
    assert_eq!(capture, Some(Capture::OnBase));
    assert!(node.wake(id, false).unwrap());
    step(&node, id, 6);
    drop(vm);
    node.delete(id).unwrap();
}

// Puts one page that the guest changed back to its old contents.
fn lose_one_changed_page(vm: &Machine) {
    let base = base(vm).unwrap();
    let image = OpenOptions::new()
        .read(true)
        .write(true)
        .open(vm.root().join("sleep-memory"))
        .unwrap();
    let (mut old, mut new) = (vec![0; MIB as usize], vec![0; MIB as usize]);
    for offset in (0..image.metadata().unwrap().len()).step_by(MIB as usize) {
        base.read_exact_at(&mut old, offset).unwrap();
        image.read_exact_at(&mut new, offset).unwrap();
        let mut pages = old.chunks(4096).zip(new.chunks(4096));
        if let Some(page) = pages.position(|(old, new)| old != new) {
            let at = page * 4096;
            image
                .write_all_at(&old[at..at + 4096], offset + at as u64)
                .unwrap();
            return;
        }
    }
    panic!("the guest changed nothing");
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn resleep_refuses_an_image_that_misses_a_changed_page() {
    let fixture = Fixture::from_env();
    let node = sleep_enabled_fixture(&fixture);
    let (id, vm) = boot(&node, 512);
    assert_eq!(sleep_and_wake(&node, id), Some(Capture::Fresh));

    // Frames that arrive while the guest is paused wait outside its memory, so
    // they cannot make a complete image look wrong.
    let namespace = vm.record.network.path();
    let (result, capture) = sleep_with(&node, id, &PAUSE_SAVE_TEST, || {
        let guest = crate::firecracker::network::GUEST_IP;
        let sent = Command::new("nsenter")
            .arg(format!("--net={}", namespace.display()))
            .args(["bash", "-c"])
            .arg(format!(
                "for i in 1 2 3 4; do echo late >/dev/udp/{guest}/9; done"
            ))
            .status()
            .unwrap();
        assert!(sent.success());
        thread::sleep(Duration::from_millis(300));
    });
    result.unwrap();
    assert_eq!(capture, Some(Capture::OnBase));
    assert!(node.wake(id, false).unwrap());

    exec(&node, id, "echo changed >/dev/shm/after-wake");
    let (result, capture) = sleep_with(&node, id, &PAUSE_SAVE_TEST, || lose_one_changed_page(&vm));
    assert!(matches!(result, Err(VmmError::SleepBusy)), "{result:?}");
    assert_eq!(capture, Some(Capture::OnBase));
    assert_clean_after_refusal(&node, id, &vm);
    // This VM saves all of its memory from now on, also after its next wake.
    for _ in 0..2 {
        exec(&node, id, "grep -qx changed /dev/shm/after-wake");
        assert_eq!(sleep_and_wake(&node, id), Some(Capture::Full));
    }
    exec(&node, id, MARKER);
    node.delete(id).unwrap();

    // A file that this process did not wake from cannot stand in for the base.
    let (id, vm) = boot(&node, 512);
    assert_eq!(sleep_and_wake(&node, id), Some(Capture::Fresh));
    let other = tempfile::tempfile_in(&fixture.sandbox).unwrap();
    assert!(crate::firecracker::host::reflink(&base(&vm).unwrap(), &other).unwrap());
    *vm.sleep_base.lock().unwrap() = Some(Arc::new(other));
    let (result, _) = sleep_with(&node, id, &PAUSE_SAVE_TEST, || {});
    assert!(matches!(result, Err(VmmError::SleepBusy)), "{result:?}");
    assert_clean_after_refusal(&node, id, &vm);
    exec(&node, id, MARKER);
    assert_eq!(sleep_and_wake(&node, id), Some(Capture::Full));
    exec(&node, id, MARKER);
    node.delete(id).unwrap();
}

#[test]
#[ignore = "requires Firecracker, KVM, host swap and an isolated root-owned test fixture"]
fn resleep_with_swap_saves_all_memory() {
    let fixture = Fixture::from_env();
    let node = sleep_enabled_fixture(&fixture);
    let (id, vm) = boot(&node, 512);
    start_work(&node, id, 128);
    assert_eq!(sleep_and_wake(&node, id), Some(Capture::Fresh));
    let limit = cgroup(&vm).join("memory.swap.max");
    let used = || -> u64 {
        let used = fs::read_to_string(cgroup(&vm).join("memory.swap.current")).unwrap();
        used.trim().parse().unwrap()
    };

    // Swap that becomes possible during the save makes its image unusable.
    step(&node, id, 1);
    let (result, capture) = sleep_with(&node, id, &PAUSE_SAVE_TEST, || {
        fs::write(&limit, "max").unwrap();
    });
    fs::write(&limit, "0").unwrap();
    assert!(matches!(result, Err(VmmError::SleepBusy)), "{result:?}");
    assert_eq!(capture, Some(Capture::OnBase));
    assert_clean_after_refusal(&node, id, &vm);
    assert!(!vm.sleep_saves_all_memory.load(Ordering::Acquire));

    // Changed pages are in swap, although no more of them may go there.
    step(&node, id, 2);
    fs::write(&limit, "max").unwrap();
    for _ in 0..10 {
        let _ = fs::write(cgroup(&vm).join("memory.reclaim"), "64M swappiness=200");
        let _ = fs::write(cgroup(&vm).join("memory.reclaim"), "64M");
        if used() > 16 * MIB {
            break;
        }
    }
    assert!(used() > 16 * MIB, "this test needs host swap");
    fs::write(&limit, "0").unwrap();
    let (result, capture) = sleep_with(&node, id, &PAUSE_COMMIT_TEST, || {
        assert_image_matches_guest(&vm);
    });
    result.unwrap();
    assert_eq!(capture, Some(Capture::Full));
    assert!(node.wake(id, false).unwrap());
    step(&node, id, 3);
    // The new process has no swapped pages, so its next sleep is small again.
    assert_eq!(sleep_and_wake(&node, id), Some(Capture::OnBase));
    step(&node, id, 4);
    drop(vm);
    node.delete(id).unwrap();
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn automatic_resleep_of_a_two_gib_guest_fits_its_time_limit() {
    let fixture = Fixture::from_env();
    let mut node = sleep_enabled_fixture(&fixture);
    // Only a configured limit lets the node trust its own measurement.
    let limits = &mut Arc::get_mut(&mut node).unwrap().limits;
    limits.disk_budget.write_mib_per_sec = NonZeroU32::new(500);
    let (id, vm) = boot(&node, 2048);
    start_work(&node, id, 640);
    assert_eq!(sleep_and_wake(&node, id), Some(Capture::Fresh));

    // Measure only this capture. Blocks shared with the base were not written,
    // so the save is too small to count as a fast one.
    *node.sleep_writer.lock().unwrap() = SaveRates::default();
    evict_base(&vm);
    automatic(&node, id).unwrap();
    assert_eq!(
        LAST_CAPTURE.with(|value| value.take()),
        Some(Capture::OnBase)
    );
    let stored = fs::metadata(vm.root().join("sleep-memory"))
        .unwrap()
        .blocks()
        * 512;
    assert!(stored > 640 * MIB);
    let largest = node.sleep_writer.lock().unwrap().largest_save_mib();
    assert!(largest < 512, "a save of {largest} MiB was measured");
    assert!(node.wake(id, false).unwrap());
    step(&node, id, 1);

    // Without a base the whole guest must be written, which takes too long.
    *node.sleep_writer.lock().unwrap() = SaveRates::default();
    vm.forget_sleep_base();
    let refused = automatic(&node, id);
    assert!(
        matches!(
            refused,
            Err(VmmError::IdleSleepRefused(IdleSleepRefusal::AbortTooSlow))
        ),
        "{refused:?}"
    );
    exec(&node, id, MARKER);

    // That refusal rested on an assumed speed. The node then measures the disk,
    // while the guest runs, and the next attempt fits.
    wait_for(|| node.sleep_writer.lock().unwrap().is_measured());
    assert!(node.sleep_writer.lock().unwrap().rate(2064, Instant::now()) > 125);
    exec(&node, id, MARKER);
    automatic(&node, id).unwrap();
    assert_eq!(LAST_CAPTURE.with(|value| value.take()), Some(Capture::Full));
    assert!(node.wake(id, false).unwrap());
    step(&node, id, 2);
    node.delete(id).unwrap();
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn resleep_recovers_when_the_node_stops_at_each_step() {
    const CASE: &str = "firecracker::warm::metal_tests::resleep::resleep_recovers_when_the_node_stops_at_each_step";
    let fixture = Fixture::from_env();
    if let Ok(id) = env::var("PP_SLEEP_TEST_ID") {
        let id = id.parse().unwrap();
        let node = sleep_enabled_fixture(&fixture);
        let (_, config) = profile_and_config(&node);
        node.create(id, &config).unwrap();
        node.start(id).unwrap();
        exec(&node, id, "echo present >/dev/shm/marker");
        assert_eq!(sleep_and_wake(&node, id), Some(Capture::Fresh));
        exec(&node, id, "echo again >/dev/shm/second");
        if env::var("PP_SLEEP_TEST_FAULT").as_deref() == Ok("awake") {
            std::process::exit(72);
        }
        sleep_when_ready(&node, id, background_sleep_policy());
        panic!("fault was not reached");
    }
    for (point, power) in [
        ("awake", SleepState::Awake),
        ("reflinked", SleepState::Awake),
        ("diffed", SleepState::Awake),
        ("joined", SleepState::Awake),
        ("compared", SleepState::Awake),
        ("base_sparsified", SleepState::Awake),
        ("base_committed", SleepState::Asleep),
    ] {
        let id = Uuid::new_v4();
        let status = Command::new(env::current_exe().unwrap())
            .args(["--ignored", "--exact", CASE, "--nocapture"])
            .env("PP_SLEEP_TEST_FAULT", point)
            .env("PP_SLEEP_TEST_ID", id.to_string())
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(72), "{point}");
        let node = sleep_enabled_fixture(&fixture);
        let _reaper = node.start_exit_reaper().unwrap();
        assert_eq!(node.power(id).unwrap().power, power, "{point}");
        let vm = node.machine(id).unwrap();
        assert!(base(&vm).is_none(), "{point}");
        let check = |node: &Firecracker| {
            exec(node, id, "grep -qx again /dev/shm/second");
            exec(node, id, MARKER);
        };
        if power == SleepState::Asleep {
            assert!(node.wake(id, false).unwrap());
        } else {
            assert!(!vm.root().join("sleep-memory").exists());
            check(&node);
            // The new node process never held the image, so it saves everything.
            assert_eq!(sleep_and_wake(&node, id), Some(Capture::Full), "{point}");
        }
        check(&node);
        assert_eq!(sleep_and_wake(&node, id), Some(Capture::OnBase), "{point}");
        check(&node);
        drop(vm);
        node.delete(id).unwrap();
    }
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn sleep_base_is_never_offered_for_another_wake() {
    let fixture = Fixture::from_env();
    let node = sleep_enabled_fixture(&fixture);
    let (id, vm) = boot(&node, 512);
    assert_eq!(sleep(&node, id), Some(Capture::Fresh));

    // A wake that fails before it uses up the image holds nothing afterwards.
    for fail in [&CHANGE_LOADED_IMAGE, &FAIL_WAKE_COMMIT] {
        fail.with(|value| value.set(true));
        let failed = node.wake(id, false);
        fail.with(|value| value.set(false));
        assert!(failed.is_err(), "{failed:?}");
        assert_eq!(node.power(id).unwrap().power, SleepState::Asleep);
        assert_eq!(held_images(), 0);
    }
    // The loader of an unfinished wake stays, and so does its base.
    FAIL_WAKE_RESUME.with(|value| value.set(true));
    let failed = node.wake(id, false);
    FAIL_WAKE_RESUME.with(|value| value.set(false));
    assert!(matches!(failed, Err(VmmError::SleepBusy)), "{failed:?}");
    assert!(!vm.root().join("sleep-memory").exists());
    assert_eq!(held_images(), 1);
    assert!(node.wake(id, false).unwrap());
    exec(&node, id, MARKER);
    assert_eq!(sleep(&node, id), Some(Capture::OnBase));

    // A start from disk replaces the memory, and its next sleep needs no base.
    fs::write(vm.root().join("sleep-vmstate"), "damaged").unwrap();
    assert!(matches!(
        node.wake(id, false),
        Err(VmmError::WakeMemoryLossRequired)
    ));
    assert!(!node.wake(id, true).unwrap());
    assert_eq!(held_images(), 0);
    exec(
        &node,
        id,
        "! test -e /dev/shm/marker; echo present >/dev/shm/marker",
    );
    assert_eq!(sleep_and_wake(&node, id), Some(Capture::Fresh));
    exec(&node, id, MARKER);

    // Firecracker dies while the guest is awake. Its old image is out of date.
    assert_eq!(held_images(), 1);
    vm.terminate().unwrap();
    assert_eq!(held_images(), 0);
    assert!(!vm.root().join("sleep-memory").exists());
    assert!(!matches!(node.wake(id, true), Ok(true)));
    // Another holder of the machine must not keep the descriptor open.
    node.delete(id).unwrap();
    for exits_first in [false, true] {
        let (id, vm) = boot(&node, 512);
        assert_eq!(sleep_and_wake(&node, id), Some(Capture::Fresh));
        assert_eq!(held_images(), 1);
        if exits_first {
            let mut process = vm.process.lock().unwrap();
            let firecracker = process.as_mut().unwrap().child.as_mut().unwrap();
            firecracker.kill().unwrap();
            drop(process);
            while vm.alive().unwrap() {
                thread::sleep(Duration::from_millis(20));
            }
            node.destroy(id).unwrap();
        } else {
            node.delete(id).unwrap();
        }
        assert_eq!(held_images(), 0);
        assert!(base(&vm).is_none());
    }
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn resleep_of_a_guest_with_a_balloon_saves_all_memory() {
    let fixture = Fixture::from_env();
    let node = sleep_enabled_fixture(&fixture);
    // Memory that a balloon takes away reads as zero, not as the image.
    ADD_BALLOON.with(|value| value.set(true));
    let (id, vm) = boot(&node, 512);
    ADD_BALLOON.with(|value| value.set(false));
    assert_eq!(sleep_and_wake(&node, id), Some(Capture::Fresh));
    assert!(base(&vm).is_none());
    assert_eq!(sleep_and_wake(&node, id), Some(Capture::Full));
    exec(&node, id, MARKER);
    node.delete(id).unwrap();
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn resleep_of_a_guest_with_two_memory_slots_saves_all_memory() {
    let fixture = Fixture::from_env();
    let node = sleep_enabled_fixture(&fixture);
    // Two memory slots, which Firecracker 1.14.1 can save at the wrong place.
    let (_, mut config) = profile_and_config(&node);
    config.resources.memory_mb = NonZeroU32::new(3584).unwrap();
    config.image.kernel_args.push("memmap=2M$3070M".into());
    let id = Uuid::new_v4();
    node.create(id, &config).unwrap();
    node.start(id).unwrap();
    exec(&node, id, "echo present >/dev/shm/marker");
    let vm = node.machine(id).unwrap();
    assert_eq!(sleep_and_wake(&node, id), Some(Capture::Full));
    assert!(base(&vm).is_none());
    let (result, capture) = sleep_with(&node, id, &PAUSE_COMMIT_TEST, || {
        assert_image_matches_guest(&vm);
    });
    result.unwrap();
    assert_eq!(capture, Some(Capture::Full));
    assert!(node.wake(id, false).unwrap());
    exec(&node, id, MARKER);
    drop(vm);
    node.delete(id).unwrap();
}

#[test]
#[ignore = "requires KVM and an isolated fixture on a filesystem without reflink"]
fn capture_without_reflink_saves_all_memory() {
    let fixture = Fixture::from_env();
    let node = sleep_enabled_fixture(&fixture);
    for automatic_first in [false, true] {
        let (id, vm) = boot(&node, 512);
        assert_eq!(sleep_and_wake(&node, id), Some(Capture::Fresh));
        assert!(base(&vm).is_some());
        if automatic_first {
            // Its time limit assumed a small save, so it is refused once.
            let attempt = crate::IdleSleepAttempt {
                number: crate::create_clock_us(),
                lease_cutoff_ms: None,
            };
            let deadline = Instant::now() + Duration::from_secs(40);
            while base(&vm).is_some() {
                assert!(
                    node.idle_sleep(id, background_sleep_policy(), attempt)
                        .is_err()
                );
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(250));
            }
            assert_clean_after_refusal(&node, id, &vm);
        }
        assert_eq!(sleep_and_wake(&node, id), Some(Capture::Full));
        exec(&node, id, MARKER);
        node.delete(id).unwrap();
    }
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn repeat_sleeps_keep_the_image_in_large_pieces() {
    const PIECE: u64 = 64 * 1024;
    let fixture = Fixture::from_env();
    let node = sleep_enabled_fixture(&fixture);
    let (id, vm) = boot(&node, 512);
    start_work(&node, id, 128);
    assert_eq!(sleep_and_wake(&node, id), Some(Capture::Fresh));
    for cycle in 1..=10 {
        step(&node, id, cycle);
        evict_base(&vm);
        let slow = cycle == 1;
        if slow {
            *node.sleep_writer.lock().unwrap() = SaveRates::default();
            let (result, _) = sleep_with(&node, id, &PAUSE_REFLINK_TEST, || {
                thread::sleep(Duration::from_secs(8));
            });
            result.unwrap();
            // A slow copy says nothing about how fast the disk writes.
            let rate = node.sleep_writer.lock().unwrap().rate(1, Instant::now());
            assert!(rate > 40, "{rate}");
        } else {
            let (result, capture) = sleep_with(&node, id, &PAUSE_COMMIT_TEST, || {
                assert_image_matches_guest(&vm);
            });
            result.unwrap();
            assert_eq!(capture, Some(Capture::OnBase));
        }
        let image = fs::File::open(vm.root().join("sleep-memory")).unwrap();
        let stored = image.metadata().unwrap().blocks() * 512;
        let pieces = image_pieces_for_test(&image);
        eprintln!("cycle={cycle} pieces={pieces} stored={stored}");
        // Data next to a hole can be a little shorter than a whole piece.
        assert!(pieces * PIECE <= stored + stored / 8, "{pieces} {stored}");
        assert!(node.wake(id, false).unwrap());
    }
    step(&node, id, 11);

    // A request cannot stop the copy. When that would take too long, a full
    // capture of this small guest still fits.
    SLOW_REFLINK.with(|value| value.set(Some(Duration::from_secs(20))));
    LAST_CAPTURE.with(|value| value.set(None));
    let result = automatic(&node, id);
    SLOW_REFLINK.with(|value| value.set(None));
    result.unwrap();
    assert_eq!(LAST_CAPTURE.with(|value| value.take()), Some(Capture::Full));
    assert!(node.wake(id, false).unwrap());
    automatic(&node, id).unwrap();
    drop(vm);
    node.delete(id).unwrap();
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn a_firecracker_exit_during_the_check_does_not_disable_small_saves() {
    let fixture = Fixture::from_env();
    let node = sleep_enabled_fixture(&fixture);
    let (id, vm) = boot(&node, 512);
    assert_eq!(sleep_and_wake(&node, id), Some(Capture::Fresh));
    let (result, capture) = sleep_with(&node, id, &PAUSE_SAVE_TEST, || {
        let mut process = vm.process.lock().unwrap();
        let firecracker = process.as_mut().unwrap().child.as_mut().unwrap();
        firecracker.kill().unwrap();
    });
    assert!(result.is_err());
    assert_eq!(capture, Some(Capture::OnBase));
    assert!(!vm.sleep_saves_all_memory.load(Ordering::Acquire));
    assert!(!node.wake(id, true).unwrap());
    exec(&node, id, "echo present >/dev/shm/marker");
    assert_eq!(sleep_and_wake(&node, id), Some(Capture::Fresh));
    assert_eq!(sleep_and_wake(&node, id), Some(Capture::OnBase));
    exec(&node, id, MARKER);
    node.delete(id).unwrap();
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn resleep_refuses_an_image_that_changes_another_page() {
    let fixture = Fixture::from_env();
    let node = sleep_enabled_fixture(&fixture);
    // One wrong page that held data, and one in a part that is all zero.
    for in_hole in [false, true] {
        let (id, vm) = boot(&node, 512);
        assert_eq!(sleep_and_wake(&node, id), Some(Capture::Fresh));
        let (result, capture) = sleep_with(&node, id, &PAUSE_SAVE_TEST, || {
            let base = base(&vm).unwrap();
            let image = OpenOptions::new()
                .read(true)
                .write(true)
                .open(vm.root().join("sleep-memory"))
                .unwrap();
            let (mut old, mut new) = (vec![0; 4096], vec![0; 4096]);
            // Equal pages of base and image were not changed by the guest, or
            // hold what they did before, so either check must find this.
            let at = (0..512 * MIB / 4096)
                .map(|page| (512 * MIB / 4096 - 1 - page) * 4096)
                .find(|at| {
                    base.read_exact_at(&mut old, *at).unwrap();
                    image.read_exact_at(&mut new, *at).unwrap();
                    old == new && old.iter().all(|byte| *byte == 0) == in_hole
                })
                .unwrap();
            image.write_all_at(&[0xAB; 4096], at).unwrap();
        });
        assert!(matches!(result, Err(VmmError::SleepBusy)), "{result:?}");
        assert_eq!(capture, Some(Capture::OnBase));
        assert_clean_after_refusal(&node, id, &vm);
        assert_eq!(sleep_and_wake(&node, id), Some(Capture::Full));
        exec(&node, id, MARKER);
        node.delete(id).unwrap();
    }
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn a_short_lease_uses_the_capture_that_still_fits() {
    let fixture = Fixture::from_env();
    let mut node = sleep_enabled_fixture(&fixture);
    let limits = &mut Arc::get_mut(&mut node).unwrap().limits;
    limits.disk_budget.read_mib_per_sec = NonZeroU32::new(10);
    limits.disk_budget.write_mib_per_sec = NonZeroU32::new(125);
    let (id, _) = boot(&node, 512);
    start_work(&node, id, 128);
    assert_eq!(sleep_and_wake(&node, id), Some(Capture::Fresh));
    // A full capture may take 5 + 53 + 10 seconds, and the lease margin is 15.
    // A repeat sleep only reads what the last image stored.
    // The last one would be the shorter pause, but a request could not stop it.
    for (left, slow, expected) in [
        (76, None, Capture::OnBase),
        (98, Some(40), Capture::Full),
        (300, Some(18), Capture::Full),
    ] {
        LAST_CAPTURE.with(|value| value.set(None));
        SLOW_REFLINK.with(|value| value.set(slow.map(Duration::from_secs)));
        let result = automatic_within(&node, id, Some(Duration::from_secs(left)));
        SLOW_REFLINK.with(|value| value.set(None));
        result.unwrap();
        assert_eq!(LAST_CAPTURE.with(|value| value.take()), Some(expected));
        let timeout = LAST_SAVE_TIMEOUT.with(std::cell::Cell::get).as_secs();
        assert!(timeout <= (left - 15).min(120), "{left} {timeout}");
        assert!(node.wake(id, false).unwrap());
    }
    let refused = automatic_within(&node, id, Some(Duration::from_secs(30)));
    assert!(
        matches!(
            refused,
            Err(VmmError::IdleSleepRefused(IdleSleepRefusal::Lease))
        ),
        "{refused:?}"
    );
    step(&node, id, 1);
    node.delete(id).unwrap();
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn only_the_image_that_firecracker_maps_is_kept() {
    let fixture = Fixture::from_env();
    let node = sleep_enabled_fixture(&fixture);
    let (id, vm) = boot(&node, 512);
    assert_eq!(sleep_and_wake(&node, id), Some(Capture::Fresh));
    let base = base(&vm).unwrap();
    vm.forget_sleep_base();
    // The same bytes in another file, then a file of another length.
    let path = vm.root().join("sleep-memory");
    let other = fs::File::create(&path).unwrap();
    assert!(crate::firecracker::host::reflink(&base, &other).unwrap());
    keep_sleep_base_for_test(&vm);
    assert!(vm.sleep_base.lock().unwrap().is_none());
    other.set_len(513 * MIB).unwrap();
    keep_sleep_base_for_test(&vm);
    assert!(vm.sleep_base.lock().unwrap().is_none());
    fs::remove_file(path).unwrap();
    exec(&node, id, MARKER);
    node.delete(id).unwrap();
}

// Sleeps while the pause appears to have used `used` already.
fn sleep_late(node: &Firecracker, id: Uuid, used: u64) -> (Result<(), VmmError>, Capture) {
    let deadline = Instant::now() + Duration::from_secs(40);
    loop {
        LAST_CAPTURE.with(|value| value.set(None));
        CAPTURE_TIME_USED.with(|value| value.set(Duration::from_secs(used)));
        let result = node.sleep(id, background_sleep_policy());
        CAPTURE_TIME_USED.with(|value| value.set(Duration::ZERO));
        if let Some(capture) = LAST_CAPTURE.with(|value| value.take()) {
            return (result, capture);
        }
        assert!(Instant::now() < deadline, "{result:?}");
        thread::sleep(Duration::from_millis(250));
    }
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn a_repeat_sleep_that_runs_out_of_time_is_followed_by_a_full_one() {
    let fixture = Fixture::from_env();
    let mut node = sleep_enabled_fixture(&fixture);
    // Checking the image is expected to take 11 seconds at this speed.
    let budget = &mut Arc::get_mut(&mut node).unwrap().limits.disk_budget;
    budget.write_mib_per_sec = NonZeroU32::new(125);
    budget.read_mib_per_sec = NonZeroU32::new(50);
    (budget.write_iops, budget.read_iops) = (Some(100_000), Some(100_000));
    let (id, vm) = boot(&node, 512);
    start_work(&node, id, 128);
    assert_eq!(sleep_and_wake(&node, id), Some(Capture::Fresh));
    step(&node, id, 1);
    let (result, capture) = sleep_late(&node, id, 200);
    assert!(
        matches!(result, Err(VmmError::SleepStorageBusy)),
        "{result:?}"
    );
    assert_eq!(capture, Capture::OnBase);
    assert_clean_after_refusal(&node, id, &vm);
    assert_eq!(sleep_and_wake(&node, id), Some(Capture::Full));
    assert_eq!(sleep_and_wake(&node, id), Some(Capture::OnBase));
    step(&node, id, 2);

    // With 11 seconds left nothing is rewritten, but the sleep succeeds. The
    // pieces then add up until a full capture starts over.
    let limit = 512 * MIB / (64 * 1024);
    let (mut unfinished, mut full, mut last) = (0, 0, 0);
    for cycle in 3..=10 {
        step(&node, id, cycle);
        evict_base(&vm);
        let expected = if last > limit {
            Capture::Full
        } else {
            Capture::OnBase
        };
        let used = if last > limit { 0 } else { 109 };
        let (result, capture) = sleep_late(&node, id, used);
        result.unwrap();
        assert_eq!(capture, expected, "{last}");
        let image = fs::File::open(vm.root().join("sleep-memory")).unwrap();
        let pieces = image_pieces_for_test(&image);
        let stored = image.metadata().unwrap().blocks() * 512;
        eprintln!("cycle={cycle} {capture:?} pieces={pieces} stored={stored}");
        // One sleep can add two pieces for each of the 2,000 changed pages, and
        // some for what else the guest did.
        assert!(pieces < limit + 6000, "{pieces}");
        if capture == Capture::Full {
            full += 1;
            assert!(pieces < limit / 2, "{pieces}");
        } else {
            unfinished += u32::from(pieces * 64 * 1024 > stored);
        }
        last = pieces;
        assert!(node.wake(id, false).unwrap());
    }
    assert!(unfinished > 0 && full > 0, "{unfinished} {full}");
    step(&node, id, 11);
    exec(&node, id, MARKER);
    drop(vm);
    node.delete(id).unwrap();
}

// Holds the test and the guest to the operations of a default gp3 volume, and to
// this many bytes each way.
fn limit_disk(fixture: &Fixture, id: Uuid, mib_per_sec: u64) {
    limit_vm_disk(fixture, id, mib_per_sec);
    let device = std::os::unix::fs::MetadataExt::dev(&fs::metadata(&fixture.sandbox).unwrap());
    limit_device(device, Path::new("/sys/fs/cgroup/driver"), mib_per_sec);
}

fn limit_vm_disk(fixture: &Fixture, id: Uuid, mib_per_sec: u64) {
    let device = std::os::unix::fs::MetadataExt::dev(&fs::metadata(&fixture.sandbox).unwrap());
    limit_device(device, &cgroup_root().join(id.to_string()), mib_per_sec);
}

pub(super) fn limit_device(device: u64, cgroup: &Path, mib_per_sec: u64) {
    let bytes = mib_per_sec * MIB;
    let limit = format!(
        "{}:{} rbps={bytes} wbps={bytes} riops=3000 wiops=3000",
        libc::major(device),
        libc::minor(device)
    );
    fs::write(cgroup.join("io.max"), &limit).unwrap();
}

// Puts `mib` of data in guest memory. Each signal changes one page in `share`. In
// the first and last `edge` MiB it instead changes one page in every other 64 KiB.
fn scatter(node: &Firecracker, id: Uuid, mib: u32, share: u32, edge: u32) {
    let script = format!(
        r#"cat >/dev/shm/scatter.py <<'PY'
import mmap, os, random, signal
page = 4096
count = {mib} << 8
data = mmap.mmap(-1, count * page, flags=mmap.MAP_PRIVATE)
block = os.urandom(64) * (1 << 14)
for at in range({mib}):
    data[at << 20:(at + 1) << 20] = block
def change(number, frame):
    edge = {edge} << 8
    spread = [end for at in range(5, edge, 32) for end in (at, count - 1 - at)]
    for at in spread + random.sample(range(edge, count - edge), (count - 2 * edge) // {share}):
        data[at * page:at * page + 8] = os.urandom(8)
    open('/dev/shm/changed', 'w').write('1')
signal.signal(signal.SIGUSR1, change)
open('/dev/shm/ready', 'w').write('1')
while True:
    signal.pause()
PY
nohup python3 /dev/shm/scatter.py >/dev/shm/log 2>&1 </dev/null &
echo $! >/dev/shm/pid
while ! test -s /dev/shm/ready; do sleep 0.1; done"#
    );
    exec_with_timeout(node, id, &script, 90_000);
}

fn change_scattered(node: &Firecracker, id: Uuid) {
    let script = "rm -f /dev/shm/changed; kill -USR1 $(cat /dev/shm/pid); while ! test -s /dev/shm/changed; do sleep 0.1; done";
    exec_with_timeout(node, id, script, 60_000);
}

fn gp3_node(fixture: &Fixture) -> Arc<Firecracker> {
    let mut node = sleep_enabled_fixture(fixture);
    let limits = &mut Arc::get_mut(&mut node).unwrap().limits;
    limits.disk_budget.read_mib_per_sec = NonZeroU32::new(125);
    limits.disk_budget.write_mib_per_sec = NonZeroU32::new(125);
    node
}

#[test]
#[ignore = "requires Firecracker, KVM, 6 GiB of memory and an isolated root-owned test fixture"]
fn a_large_guest_with_scattered_changes_sleeps_on_a_slow_disk() {
    let fixture = Fixture::from_env();
    let node = gp3_node(&fixture);
    let (id, vm) = boot(&node, 3072);
    scatter(&node, id, 1843, 5, 0);
    assert_eq!(sleep_and_wake(&node, id), Some(Capture::Fresh));
    change_scattered(&node, id);
    evict_base(&vm);
    limit_disk(&fixture, id, 125);
    assert_eq!(sleep(&node, id), Some(Capture::Full));
    exec_after_wake(&node, id);
    drop(vm);
    node.delete(id).unwrap();
}

#[test]
#[ignore = "requires Firecracker, KVM, 6 GiB of memory and an isolated root-owned test fixture"]
fn scattered_changes_do_not_stop_the_sleep_of_other_guests() {
    let fixture = Fixture::from_env();
    let node = gp3_node(&fixture);
    let (id, vm) = boot(&node, 2048);
    scatter(&node, id, 1000, 20, 0);
    assert_eq!(sleep_and_wake(&node, id), Some(Capture::Fresh));
    change_scattered(&node, id);
    evict_base(&vm);
    limit_disk(&fixture, id, 125);
    *node.sleep_writer.lock().unwrap() = SaveRates::default();
    automatic(&node, id).unwrap();
    assert_eq!(
        LAST_CAPTURE.with(|value| value.take()),
        Some(Capture::OnBase)
    );
    let rate = node.sleep_writer.lock().unwrap().rate(300, Instant::now());
    assert!(rate >= 90, "{rate}");
    exec_after_wake(&node, id);
    drop(vm);
    node.delete(id).unwrap();
}

// Isolated changes at both ends of memory must not keep the rewrite from the
// dense ones between them. A full save of this guest takes too long to abort.
#[test]
#[ignore = "requires Firecracker, KVM, 6 GiB of memory and an isolated root-owned test fixture"]
fn automatic_repeat_sleeps_of_a_busy_two_gib_guest_go_on() {
    let fixture = Fixture::from_env();
    let node = gp3_node(&fixture);
    let (id, vm) = boot(&node, 2048);
    scatter(&node, id, 920, 23, 160);
    assert_eq!(sleep_and_wake(&node, id), Some(Capture::Fresh));
    for cycle in 0..8 {
        change_scattered(&node, id);
        evict_base(&vm);
        *node.sleep_writer.lock().unwrap() = SaveRates::default();
        automatic(&node, id).unwrap();
        assert_eq!(
            LAST_CAPTURE.with(|value| value.take()),
            Some(Capture::OnBase)
        );
        let image = fs::File::open(vm.root().join("sleep-memory")).unwrap();
        let stored = image.metadata().unwrap().blocks() * 512;
        let pieces = image_pieces_for_test(&image);
        eprintln!("cycle={cycle} pieces={pieces} stored={stored}");
        assert!(pieces * 64 * 1024 <= stored + stored / 8, "{pieces}");
        exec_after_wake(&node, id);
    }
    drop(vm);
    node.delete(id).unwrap();
}

// This node is set up for 500 MiB/s, and expects to need 16 seconds.
#[test]
#[ignore = "requires Firecracker, KVM, 6 GiB of memory and an isolated root-owned test fixture"]
fn a_disk_slower_than_its_setting_can_still_finish_a_save() {
    let fixture = Fixture::from_env();
    let node = sleep_enabled_fixture(&fixture);
    assert_eq!(node.limits.disk_budget.bandwidth_mib_per_sec.get(), 500);
    let (id, vm) = boot(&node, 1024);
    assert_eq!(sleep_and_wake(&node, id), Some(Capture::Fresh));
    vm.forget_sleep_base();
    limit_disk(&fixture, id, 40);
    let start = Instant::now();
    assert_eq!(sleep(&node, id), Some(Capture::Full));
    assert!(start.elapsed() > Duration::from_secs(20));
    exec_after_wake(&node, id);
    drop(vm);
    node.delete(id).unwrap();
}

// A save that runs out of time shows how slow the disk really was.
#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn a_save_that_runs_out_of_time_lowers_the_speed_to_what_it_wrote() {
    let fixture = Fixture::from_env();
    let node = sleep_enabled_fixture(&fixture);
    let (id, _) = boot(&node, 512);
    start_work(&node, id, 256);
    limit_disk(&fixture, id, 6);
    let refused = automatic_within(&node, id, Some(Duration::from_secs(45)));
    limit_disk(&fixture, id, 1000);
    assert!(
        matches!(
            refused,
            Err(VmmError::IdleSleepRefused(IdleSleepRefusal::CaptureFailed))
        ),
        "{refused:?}"
    );
    let rate = node.sleep_writer.lock().unwrap().rate(300, Instant::now());
    assert!((1..=12).contains(&rate), "{rate}");
    exec(&node, id, MARKER);
    step(&node, id, 1);
    node.delete(id).unwrap();
}

// Boots the listed sandboxes. The node process then dies while the last one, with
// 1 GiB of memory and open internet access, is saving all of it at 25 MiB/s.
// It dies while Firecracker saves, or else while the node writes out what was saved.
fn die_in_a_save(fixture: &Fixture, ids: &str, in_firecracker: bool) -> ! {
    let ids: Vec<Uuid> = ids.split(',').map(|id| id.parse().unwrap()).collect();
    let node = sleep_enabled_fixture(fixture);
    let (_, mut config) = profile_and_config(&node);
    for id in &ids {
        node.create(*id, &config).unwrap();
        node.start(*id).unwrap();
        exec(
            &node,
            *id,
            "echo present >/dev/shm/marker; echo kept >/var/tmp/kept; sync",
        );
        config.resources.memory_mb = NonZeroU32::new(1024).unwrap();
        config.egress.mode = pp_profile::EgressMode::Internet;
        config.egress.allowlist.clear();
    }
    let vm = node.machine(ids[1]).unwrap();
    assert_eq!(sleep_and_wake(&node, ids[1]), Some(Capture::Fresh));
    exec(&node, ids[1], "echo again >/dev/shm/second");
    vm.forget_sleep_base();
    // As if an older runtime had set another limit.
    vm.update_internet_rate_limit(100, CreateCheck::default())
        .unwrap();
    assert_ne!(internet_limit(&vm), expected_internet_limit(&node));
    limit_vm_disk(fixture, ids[1], 25);
    FIRECRACKER_SYNCS.with(|sync| sync.set(in_firecracker));
    thread::scope(|scope| {
        scope.spawn(|| {
            wait_for(|| {
                fs::metadata(vm.root().join("sleep-memory"))
                    .is_ok_and(|image| image.blocks() * 512 > 32 * MIB)
            });
            if !in_firecracker {
                // Writing it out takes 40 seconds.
                thread::sleep(Duration::from_secs(5));
            }
            std::process::exit(72);
        });
        while let Err(error) = node.sleep(ids[1], background_sleep_policy()) {
            assert!(
                matches!(error, VmmError::SleepBusy | VmmError::IdleSleepRefused(_)),
                "{error}"
            );
            thread::sleep(Duration::from_millis(250));
        }
    });
    panic!("the node was not stopped");
}

fn internet_limit(vm: &Machine) -> serde_json::Value {
    let config = vm
        .raw_api("GET", "/vm/config", json!(null), CreateCheck::default())
        .unwrap();
    config["network-interfaces"][0]["tx_rate_limiter"]["bandwidth"]["size"].clone()
}

fn expected_internet_limit(node: &Firecracker) -> serde_json::Value {
    crate::firecracker::internet_rate_limit(node.logical_cpus)["tx_rate_limiter"]["bandwidth"]["size"]
        .clone()
}

fn restart_in_a_save(case: &str, fixture: &Fixture) -> [Uuid; 2] {
    let ids = [Uuid::new_v4(), Uuid::new_v4()];
    let status = Command::new(env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            &format!("firecracker::warm::metal_tests::resleep::{case}"),
            "--nocapture",
        ])
        .env("PP_SLEEP_TEST_ID", format!("{},{}", ids[0], ids[1]))
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(72));
    assert!(fixture.jails().join(ids[1].to_string()).exists());
    ids
}

// Firecracker goes on with a save after the node process is killed.
#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn a_guest_that_is_still_saving_when_the_node_restarts_keeps_its_memory() {
    const CASE: &str = "a_guest_that_is_still_saving_when_the_node_restarts_keeps_its_memory";
    let fixture = Fixture::from_env();
    if let Ok(ids) = env::var("PP_SLEEP_TEST_ID") {
        die_in_a_save(&fixture, &ids, true);
    }
    for ending in ["finished", "deleted", "delete failed"] {
        let [other, id] = restart_in_a_save(CASE, &fixture);
        let start = Instant::now();
        let node = sleep_enabled_fixture(&fixture);
        let opened = start.elapsed();
        // The save needs about 40 seconds. Startup neither waits nor fails.
        assert!(opened < Duration::from_secs(12), "{opened:?}");
        let vm = node.machine(id).unwrap();
        assert!(vm.finishing_save.load(Ordering::Acquire));
        assert!(vm.root().join("sleep-memory").exists());
        assert!(vm.sleep_image_mib.load(Ordering::Acquire) >= 1024);
        assert_eq!(node.power(id).unwrap().power, SleepState::Sleeping);
        let _reaper = node.start_exit_reaper().unwrap();
        exec(&node, other, MARKER);
        assert!(matches!(node.wake(id, false), Err(VmmError::SleepBusy)));
        thread::sleep(Duration::from_secs(3));
        assert_eq!(node.power(id).unwrap().power, SleepState::Sleeping);
        if ending == "delete failed" {
            // As a delete leaves it whose Firecracker did not exit in time. The
            // reaper then stops the VM without another request.
            vm.removing.store(true, Ordering::Release);
            let deadline = Instant::now() + Duration::from_secs(60);
            while !vm.releases_compute() {
                assert!(Instant::now() < deadline, "{:?}", node.power(id));
                thread::sleep(Duration::from_millis(100));
            }
            assert!(!vm.alive().unwrap());
            node.delete(id).unwrap();
        } else if ending == "deleted" {
            // On a disk this slow, a killed Firecracker first has to finish its
            // writes, so the owner may have to ask again. Meanwhile the VM is
            // left to the reaper.
            if let Err(error) = node.delete(id) {
                assert!(error.to_string().contains("did not exit"), "{error}");
                wait_for(|| !vm.finishing_save.load(Ordering::Acquire));
                let deadline = Instant::now() + Duration::from_secs(60);
                while let Err(error) = node.delete(id) {
                    assert!(Instant::now() < deadline, "{error}");
                    thread::sleep(Duration::from_millis(100));
                }
            }
        } else {
            limit_vm_disk(&fixture, id, 1000);
            let deadline = Instant::now() + Duration::from_secs(90);
            // It gets its current internet limit before it runs again.
            while !vm
                .state(CreateCheck::default(), Duration::from_millis(100))
                .is_ok_and(|state| state == "Running")
            {
                assert!(Instant::now() < deadline, "{:?}", node.power(id));
            }
            assert_eq!(internet_limit(&vm), expected_internet_limit(&node));
            wait_for(|| node.power(id).unwrap().power == SleepState::Awake);
            assert!(!vm.root().join("sleep-memory").exists());
            let check = || {
                exec(&node, id, "grep -qx again /dev/shm/second");
                exec(&node, id, MARKER);
            };
            check();
            assert_eq!(sleep_and_wake(&node, id), Some(Capture::Full));
            check();
            node.delete(id).unwrap();
        }
        drop(vm);
        assert!(matches!(node.power(id), Err(VmmError::NotFound(_))));
        exec(&node, other, MARKER);
        node.delete(other).unwrap();
        assert_eq!(node.snapshot_disk_mib.load(Ordering::Acquire), 0);
    }
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn a_save_that_ends_while_the_node_starts_leaves_a_running_guest() {
    const CASE: &str = "a_save_that_ends_while_the_node_starts_leaves_a_running_guest";
    let fixture = Fixture::from_env();
    if let Ok(ids) = env::var("PP_SLEEP_TEST_ID") {
        die_in_a_save(&fixture, &ids, true);
    }
    let [other, id] = restart_in_a_save(CASE, &fixture);
    let device = std::os::unix::fs::MetadataExt::dev(&fs::metadata(&fixture.sandbox).unwrap());
    BEFORE_ENDING_SAVES.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move |node: &Firecracker| {
            // Startup already found this guest too busy to answer.
            let vm = node.machine(id).unwrap();
            let state = || vm.state(CreateCheck::default(), Duration::from_millis(200));
            assert!(state().is_err());
            limit_device(device, &cgroup_root().join(id.to_string()), 1000);
            let deadline = Instant::now() + Duration::from_secs(60);
            while state().is_err() {
                assert!(Instant::now() < deadline);
            }
            assert_eq!(state().unwrap(), "Paused");
        }));
    });
    let node = sleep_enabled_fixture(&fixture);
    let vm = node.machine(id).unwrap();
    assert_eq!(node.power(id).unwrap().power, SleepState::Awake);
    assert_eq!(
        vm.state(CreateCheck::default(), Duration::from_secs(1))
            .unwrap(),
        "Running"
    );
    assert_eq!(internet_limit(&vm), expected_internet_limit(&node));
    assert!(!vm.root().join("sleep-memory").exists());
    exec(&node, id, "grep -qx again /dev/shm/second");
    exec(&node, id, MARKER);
    drop(vm);
    node.delete(id).unwrap();
    node.delete(other).unwrap();
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn a_guest_runs_on_at_once_if_the_node_dies_while_it_writes_out_a_save() {
    const CASE: &str = "a_guest_runs_on_at_once_if_the_node_dies_while_it_writes_out_a_save";
    let fixture = Fixture::from_env();
    if let Ok(ids) = env::var("PP_SLEEP_TEST_ID") {
        die_in_a_save(&fixture, &ids, false);
    }
    let [other, id] = restart_in_a_save(CASE, &fixture);
    let node = sleep_enabled_fixture(&fixture);
    let vm = node.machine(id).unwrap();
    assert!(!vm.finishing_save.load(Ordering::Acquire));
    assert_eq!(node.power(id).unwrap().power, SleepState::Awake);
    assert!(!vm.root().join("sleep-memory").exists());
    let check = || {
        exec(&node, id, "grep -qx again /dev/shm/second");
        exec(&node, id, MARKER);
    };
    check();
    limit_vm_disk(&fixture, id, 1000);
    assert_eq!(sleep_and_wake(&node, id), Some(Capture::Full));
    check();
    drop(vm);
    node.delete(id).unwrap();
    node.delete(other).unwrap();
}

// The volume does 125 MiB/s, and nobody told the node, which assumes 500.
#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn a_disk_with_an_unknown_limit_never_looks_fast() {
    let fixture = Fixture::from_env();
    let node = sleep_enabled_fixture(&fixture);
    let (id, vm) = boot(&node, 2048);
    start_work(&node, id, 640);
    assert_eq!(sleep_and_wake(&node, id), Some(Capture::Fresh));
    vm.forget_sleep_base();
    *node.sleep_writer.lock().unwrap() = SaveRates::default();
    limit_disk(&fixture, id, 125);
    for _ in 0..2 {
        let refused = automatic(&node, id);
        assert!(
            matches!(
                refused,
                Err(VmmError::IdleSleepRefused(IdleSleepRefusal::AbortTooSlow))
            ),
            "{refused:?}"
        );
        thread::sleep(Duration::from_secs(3));
        let rate = node.sleep_writer.lock().unwrap().rate(2064, Instant::now());
        assert_eq!(rate, 125);
    }
    exec(&node, id, MARKER);
    drop(vm);
    node.delete(id).unwrap();
}

fn end_save(fixture: &Fixture, id: Uuid) {
    limit_vm_disk(fixture, id, 1000);
    let jail = fixture.jails().join(id.to_string());
    let record: crate::firecracker::MachineRecord = read_json(&jail.join("vm.json")).unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while !crate::firecracker::probe_survivor(&record, &cgroup_root())
        .is_ok_and(|peer| peer.state == "Paused")
    {
        assert!(Instant::now() < deadline);
    }
}

// The next node process dies after it freed the space of the unfinished image,
// before it wrote anything.
fn die_after_freeing(case: &str, fixture: &Fixture, id: Uuid) {
    let status = Command::new(env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            &format!("firecracker::warm::metal_tests::resleep::{case}"),
            "--nocapture",
        ])
        .env("PP_SLEEP_TEST_FAULT", "recovery_freed")
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(72));
    let jail = fixture.jails().join(id.to_string());
    assert!(!jail.join("root/sleep-memory").exists());
    let journal: serde_json::Value = read_json(&jail.join("sleep.json")).unwrap();
    assert_eq!(journal["phase"], "capturing");
}

pub(super) fn kill_guest(id: Uuid) {
    let cgroup = cgroup_root().join(id.to_string());
    fs::write(cgroup.join("cgroup.kill"), "1").unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while fs::read_to_string(cgroup.join("cgroup.events"))
        .unwrap()
        .contains("populated 1")
    {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(20));
    }
}

// Only a delete or an expiry may remove a sandbox's disk.
#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn a_guest_that_died_in_a_save_keeps_its_disk_when_nothing_can_be_written() {
    const CASE: &str = "a_guest_that_died_in_a_save_keeps_its_disk_when_nothing_can_be_written";
    use crate::firecracker::sleep::{AFTER_RECOVER, FAIL_RECOVERY_WRITE};
    let fixture = Fixture::from_env();
    if env::var_os("PP_SLEEP_TEST_FAULT").is_some() {
        sleep_enabled_fixture(&fixture);
        panic!("the node was not stopped");
    }
    if let Ok(ids) = env::var("PP_SLEEP_TEST_ID") {
        die_in_a_save(&fixture, &ids, true);
    }
    for situation in ["write error", "full disk", "dies while the node starts"] {
        let [other, id] = restart_in_a_save(CASE, &fixture);
        let jail = fixture.jails().join(id.to_string());
        end_save(&fixture, id);
        let mut fillers = Vec::new();
        match situation {
            "write error" => {
                kill_guest(id);
                FAIL_RECOVERY_WRITE.with(|fail| fail.set(true));
            }
            "full disk" => {
                die_after_freeing(CASE, &fixture, id);
                kill_guest(id);
                fillers = fill_disk(&fixture.sandbox);
            }
            _ => AFTER_RECOVER.set(Some(Box::new(move || kill_guest(id)))),
        }
        let node = sleep_enabled_fixture(&fixture);
        FAIL_RECOVERY_WRITE.with(|fail| fail.set(false));
        assert!(jail.exists(), "{situation}");
        // The API deletes a sandbox that this list does not have.
        let listed = node.power_inventory().unwrap();
        assert_eq!(
            listed.sleeping.get(&id),
            Some(&SleepState::Failed),
            "{situation}"
        );
        exec(&node, other, MARKER);
        for path in fillers {
            let _ = fs::remove_file(path);
        }
        // Its memory is gone, its disk is not.
        assert!(!node.wake(id, true).unwrap(), "{situation}");
        exec(
            &node,
            id,
            "grep -qx kept /var/tmp/kept && ! test -e /dev/shm/marker",
        );
        node.delete(id).unwrap();
        node.delete(other).unwrap();
        assert!(!jail.exists());
    }
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn a_save_given_up_on_a_full_disk_can_be_deleted() {
    const CASE: &str = "a_save_given_up_on_a_full_disk_can_be_deleted";
    use crate::firecracker::sleep::FAIL_RECOVERY_WRITE;
    let fixture = Fixture::from_env();
    if let Ok(ids) = env::var("PP_SLEEP_TEST_ID") {
        die_in_a_save(&fixture, &ids, true);
    }
    let [other, id] = restart_in_a_save(CASE, &fixture);
    let node = sleep_enabled_fixture(&fixture);
    let vm = node.machine(id).unwrap();
    limit_vm_disk(&fixture, id, 1000);
    // The last try, three minutes after the start.
    let state = Err(std::io::Error::from_raw_os_error(libc::ENOSPC));
    FAIL_RECOVERY_WRITE.with(|fail| fail.set(true));
    assert!(node.end_interrupted_save(id, &vm, state, true).unwrap());
    // The killed Firecracker first finishes its writes. The reaper asks again too.
    let start = Instant::now();
    while node.power(id).unwrap().power != SleepState::Failed {
        assert_eq!(node.power(id).unwrap().power, SleepState::Sleeping);
        assert!(start.elapsed() < Duration::from_secs(120));
        let _ = node.expire_sleep(&vm);
    }
    node.wait_idle_sleep(id, crate::create_clock_us(), true)
        .unwrap();
    FAIL_RECOVERY_WRITE.with(|fail| fail.set(false));
    drop(vm);
    node.delete(id).unwrap();
    assert!(!fixture.jails().join(id.to_string()).exists());
    exec(&node, other, MARKER);
    node.delete(other).unwrap();
}

// A killed Firecracker first finishes its writes. If that takes too long, the save
// is given up without an end, and the reaper has to finish it.
#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn a_save_given_up_on_a_busy_disk_ends_by_itself() {
    give_up_on_a_busy_disk("a_save_given_up_on_a_busy_disk_ends_by_itself", false);
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn a_save_given_up_on_a_busy_disk_can_be_deleted_before_it_ended() {
    give_up_on_a_busy_disk(
        "a_save_given_up_on_a_busy_disk_can_be_deleted_before_it_ended",
        true,
    );
}

fn give_up_on_a_busy_disk(case: &str, delete_at_once: bool) {
    use crate::firecracker::sleep::FAIL_RECOVERY_WRITE;
    struct Stop<'a>(&'a std::sync::atomic::AtomicBool);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }
    let fixture = Fixture::from_env();
    if let Ok(ids) = env::var("PP_SLEEP_TEST_ID") {
        die_in_a_save(&fixture, &ids, true);
    }
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .with_max_level(tracing::Level::INFO)
        .try_init();
    let mut late = 0;
    // MiB/s that the sandbox itself may write.
    let limits: &[u64] = if delete_at_once {
        &[25, 1000, 25, 1000]
    } else {
        &[1000, 1000, 25]
    };
    for &own_limit in limits {
        let [other, id] = restart_in_a_save(case, &fixture);
        let node = sleep_enabled_fixture(&fixture);
        let vm = node.machine(id).unwrap();
        let reserved = || {
            let machines = node.machines().unwrap();
            let memory: u32 = machines
                .values()
                .filter(|vm| !vm.releases_compute())
                .map(|vm| vm.record.config.resources.memory_mb.get())
                .sum();
            (
                crate::firecracker::active_sandboxes(&machines),
                memory,
                crate::firecracker::disk_commitment_mib(
                    &machines,
                    &node.snapshot_disk_mib,
                    &node.retained_disk_mib,
                ),
            )
        };
        let before = reserved();
        let stop = std::sync::atomic::AtomicBool::new(false);
        thread::scope(|scope| {
            let stopped = Stop(&stop);
            for n in 0..4 {
                let (stop, path) = (&stop, fixture.sandbox.join(format!("busy-{n}")));
                scope.spawn(move || {
                    while !stop.load(Ordering::Acquire) {
                        let status = Command::new("dd")
                            .args(["if=/dev/zero", "bs=1M", "count=256", "oflag=direct"])
                            .arg("conv=notrunc")
                            .arg(format!("of={}", path.display()))
                            .stderr(std::process::Stdio::null())
                            .status()
                            .unwrap();
                        assert!(status.success());
                    }
                    let _ = fs::remove_file(&path);
                });
            }
            thread::sleep(Duration::from_secs(2));
            let _reaper = node.start_exit_reaper().unwrap();
            limit_vm_disk(&fixture, id, own_limit);
            // The last try, three minutes after the start.
            let state = Err(std::io::Error::from_raw_os_error(libc::ENOSPC));
            let start = Instant::now();
            FAIL_RECOVERY_WRITE.with(|fail| fail.set(true));
            assert!(node.end_interrupted_save(id, &vm, state, true).unwrap());
            FAIL_RECOVERY_WRITE.with(|fail| fail.set(false));
            let (first, gave_up) = (node.power(id).unwrap().power, start.elapsed());
            late += usize::from(first == SleepState::Sleeping);
            if delete_at_once {
                // The same two calls as a delete through the API.
                let mut answers = Vec::new();
                loop {
                    let state = node.power(id).unwrap().power;
                    let asked = start.elapsed();
                    let answer = node
                        .wait_idle_sleep(id, crate::create_clock_us(), true)
                        .and_then(|()| node.delete(id));
                    answers.push(format!(
                        "{state:?} at {asked:?} -> {answer:?} at {:?}",
                        start.elapsed()
                    ));
                    match answer {
                        Ok(()) => break,
                        Err(VmmError::SleepBusy) => {}
                        Err(error) => panic!("{error}; {answers:?}"),
                    }
                    assert!(start.elapsed() < Duration::from_secs(180), "{answers:?}");
                    thread::sleep(Duration::from_millis(100));
                }
                eprintln!(
                    "OWN LIMIT {own_limit}: first {first:?} after {gave_up:?}, deletes {answers:?}; \
                     reserved (active, memory MiB, disk MiB) before {before:?}, deleted {:?}",
                    reserved()
                );
            } else {
                while node.power(id).unwrap().power != SleepState::Failed {
                    assert_eq!(node.power(id).unwrap().power, SleepState::Sleeping);
                    assert!(start.elapsed() < Duration::from_secs(120));
                    thread::sleep(Duration::from_millis(20));
                }
                let failed = start.elapsed();
                assert!(!vm.alive().unwrap());
                let parked = reserved();
                // The drive is still busy.
                let mut asked = 1;
                while let Err(error) = node.delete(id) {
                    assert!(start.elapsed() < Duration::from_secs(180), "{error}");
                    asked += 1;
                    thread::sleep(Duration::from_millis(100));
                }
                eprintln!(
                    "OWN LIMIT {own_limit}: first {first:?} after {gave_up:?}, Failed after {failed:?}, \
                     deleted at request {asked} after {:?}; reserved (active, memory MiB, disk MiB) \
                     before {before:?}, failed {parked:?}, deleted {:?}",
                    start.elapsed(),
                    reserved()
                );
            }
            drop(stopped);
        });
        drop(vm);
        assert!(matches!(node.power(id), Err(VmmError::NotFound(_))));
        assert!(!fixture.jails().join(id.to_string()).exists());
        assert!(!cgroup_root().join(id.to_string()).exists());
        exec(&node, other, MARKER);
        // Only two sandboxes fit, so this one needs the place that was given back.
        assert_eq!(reserved().0, 1);
        let (new, new_vm) = boot(&node, 1024);
        drop(new_vm);
        node.delete(new).unwrap();
        node.delete(other).unwrap();
        assert_eq!(reserved(), (0, 0, 0));
        eprintln!("OWN LIMIT {own_limit}: a new sandbox got the place, nothing is reserved");
    }
    assert!(
        late > usize::from(delete_at_once),
        "the drive was too slow in {late} cases only, so this showed nothing"
    );
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn automatic_sleep_counts_with_the_limit_of_the_sandbox() {
    let fixture = Fixture::from_env();
    for (peak, sleeps) in [(300, true), (40, false)] {
        let mut node = sleep_enabled_fixture(&fixture);
        let budget = &mut Arc::get_mut(&mut node).unwrap().limits.disk_budget;
        budget.write_mib_per_sec = NonZeroU32::new(500);
        budget.peak_mib_per_sec = NonZeroU32::new(peak);
        // Written at 125 MiB/s, all of this guest fits in the time limit.
        let (id, vm) = boot(&node, 1024);
        start_work(&node, id, 640);
        assert_eq!(sleep_and_wake(&node, id), Some(Capture::Fresh));
        // Its own limit says nothing about the volume. A save only counts if the disk of this
        // machine was even slower, and then the next one must not be judged by it.
        let mut writer = node.sleep_writer.lock().unwrap();
        if let Some(speed) = writer.slowest_save_mib_per_sec() {
            eprintln!("LIMIT {peak}: the disk wrote {speed} MiB/s");
            assert!(speed < u64::from(peak));
            *writer = SaveRates::default();
        }
        drop(writer);
        vm.forget_sleep_base();
        let result = automatic(&node, id);
        if sleeps {
            result.unwrap();
        } else {
            assert!(
                matches!(
                    result,
                    Err(VmmError::IdleSleepRefused(IdleSleepRefusal::AbortTooSlow))
                ),
                "{result:?}"
            );
            assert!(!node.sleep_writer.lock().unwrap().is_measured());
        }
        drop(vm);
        node.delete(id).unwrap();
    }
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn a_large_guest_sleeps_if_what_must_be_saved_fits() {
    let fixture = Fixture::from_env();
    let mut node = sleep_enabled_fixture(&fixture);
    let budget = &mut Arc::get_mut(&mut node).unwrap().limits.disk_budget;
    // All 2 GiB would take 138 seconds.
    budget.write_mib_per_sec = NonZeroU32::new(15);
    budget.write_iops = Some(3000);
    let (id, vm) = boot(&node, 2048);
    assert_eq!(sleep_and_wake(&node, id), Some(Capture::Fresh));
    assert_eq!(sleep_and_wake(&node, id), Some(Capture::OnBase));
    vm.forget_sleep_base();
    let refused = node.sleep(id, background_sleep_policy());
    assert!(
        matches!(refused, Err(VmmError::SleepTooSlow { mib: 2064 })),
        "{refused:?}"
    );
    assert_clean_after_refusal(&node, id, &vm);
    exec(&node, id, MARKER);
    drop(vm);
    node.delete(id).unwrap();
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn a_guest_that_grows_before_its_pause_is_not_saved_too_late() {
    let fixture = Fixture::from_env();
    for repeat in [false, true] {
        let mut node = sleep_enabled_fixture(&fixture);
        let budget = &mut Arc::get_mut(&mut node).unwrap().limits.disk_budget;
        // All 2 GiB would take 172 seconds.
        budget.write_mib_per_sec = NonZeroU32::new(12);
        budget.write_iops = Some(3000);
        let (id, vm) = boot(&node, 2048);
        if repeat {
            assert_eq!(sleep_and_wake(&node, id), Some(Capture::Fresh));
        }
        let (result, capture) = sleep_with(&node, id, &BEFORE_PAUSE_TEST, || {
            // The plan is made, so ordinary requests are refused by now.
            let grow =
                "mount -o remount,size=90% /dev/shm; head -c 1100M /dev/zero >/dev/shm/grown";
            let request = Request::exec(pp_api::ExecRequest {
                argv: vec!["/bin/sh".into(), "-ec".into(), grow.into()],
                timeout_ms: Some(15_000),
            });
            let reply = vm.guest(request, Duration::from_secs(18), None).unwrap();
            assert!(
                matches!(&reply, Reply::Exec(reply) if reply.result.exit_code == 0),
                "{reply:?}"
            );
        });
        assert!(matches!(result, Err(VmmError::SleepBusy)), "{result:?}");
        // It stopped before the save.
        assert_eq!(capture, None);
        assert_clean_after_refusal(&node, id, &vm);
        assert_eq!(
            vm.state(CreateCheck::default(), Duration::from_secs(1))
                .unwrap(),
            "Running"
        );
        exec(&node, id, MARKER);
        drop(vm);
        node.delete(id).unwrap();
    }
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn work_found_during_a_sleep_order_is_named_only_if_nothing_was_written() {
    use std::os::unix::fs::MetadataExt;
    let fixture = Fixture::from_env();
    let node = sleep_enabled_fixture(&fixture);
    let (id, vm) = boot(&node, 512);
    sleep_and_wake(&node, id);
    let journal = vm.directory.join("sleep.json");
    let seen = || {
        let file = fs::metadata(&journal).unwrap();
        (file.ino(), file.mtime_nsec(), fs::read(&journal).unwrap())
    };
    // The order is being carried out, so ordinary requests are refused by now.
    let guest = |command: &str| {
        let request = Request::exec(pp_api::ExecRequest {
            argv: vec!["/bin/sh".into(), "-ec".into(), command.into()],
            timeout_ms: Some(5_000),
        });
        let reply = vm.guest(request, Duration::from_secs(8), None).unwrap();
        assert!(
            matches!(&reply, Reply::Exec(reply) if reply.result.exit_code == 0),
            "{reply:?}"
        );
    };
    let work = || {
        guest("(setsid sleep 600 </dev/null >/dev/null 2>&1 & echo $! >/root/program)");
    };
    let end = || {
        exec(&node, id, "kill $(cat /root/program)");
    };

    let before = seen();
    let (result, _) = order_sleep_with(&node, id, sleep_policy(), &BEFORE_MARKER_TEST, work);
    assert!(
        matches!(
            result,
            Err(VmmError::IdleSleepRefused(IdleSleepRefusal::Background))
        ),
        "{result:?}"
    );
    assert_eq!(seen(), before);
    assert_clean_after_refusal(&node, id, &vm);
    end();

    // A disk that is slow to write the marker leaves time for new work.
    let (result, _) = order_sleep_with(&node, id, sleep_policy(), &AFTER_MARKER_TEST, || {
        work();
        thread::sleep(Duration::from_millis(1200));
    });
    assert!(matches!(result, Err(VmmError::SleepBusy)), "{result:?}");
    assert_ne!(seen(), before);
    assert_clean_after_refusal(&node, id, &vm);
    end();

    exec(&node, id, MARKER);
    sleep_when_ready(&node, id, sleep_policy());
    assert!(node.wake(id, false).unwrap());
    exec(&node, id, MARKER);
    drop(vm);
    node.delete(id).unwrap();
}

// Leaves no room for even one small file.
fn fill_disk(directory: &Path) -> Vec<PathBuf> {
    let mut files = vec![directory.join(format!("filler-{}", Uuid::new_v4()))];
    let file = fs::File::create(&files[0]).unwrap();
    let mut at = 0;
    for step in [1 << 30, 64 << 20, 1 << 20, 4096] {
        while unsafe { libc::fallocate(file.as_raw_fd(), 0, at, step) } == 0 {
            at += step;
        }
    }
    loop {
        let path = directory.join(format!("filler-{}", Uuid::new_v4()));
        let result = fs::write(&path, [1; 4096]);
        files.push(path);
        if result.is_err() {
            return files;
        }
        assert!(files.len() < 4096);
    }
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn a_full_disk_does_not_stop_the_start_after_an_interrupted_save() {
    const CASE: &str = "a_full_disk_does_not_stop_the_start_after_an_interrupted_save";
    let fixture = Fixture::from_env();
    if env::var_os("PP_SLEEP_TEST_FAULT").is_some() {
        sleep_enabled_fixture(&fixture);
        panic!("the node was not stopped");
    }
    if let Ok(ids) = env::var("PP_SLEEP_TEST_ID") {
        die_in_a_save(&fixture, &ids, true);
    }
    // The save has ended, or it goes on. Or its space is already taken again, and
    // the sandbox waits for some, unless its owner deletes it.
    for situation in ["ended", "nothing to free", "saving", "deleted"] {
        let [other, id] = restart_in_a_save(CASE, &fixture);
        let jail = fixture.jails().join(id.to_string());
        let cgroup = cgroup_root().join(id.to_string());
        let image = jail.join("root/sleep-memory");
        assert!(image.exists());
        if situation == "saving" {
            fs::write(cgroup.join("cgroup.freeze"), "1").unwrap();
        } else {
            end_save(&fixture, id);
        }
        if matches!(situation, "nothing to free" | "deleted") {
            die_after_freeing(CASE, &fixture, id);
        }
        let fillers = fill_disk(&fixture.sandbox);
        let node = sleep_enabled_fixture(&fixture);
        let reaper = node.start_exit_reaper().unwrap();
        exec(&node, other, MARKER);
        if situation != "ended" {
            thread::sleep(Duration::from_secs(2));
            assert_eq!(
                node.power(id).unwrap().power,
                SleepState::Sleeping,
                "{situation}"
            );
        }
        if situation == "deleted" {
            // As the API does it. This cannot write a journal either.
            let fault = &crate::firecracker::sleep::FAIL_RECOVERY_WRITE;
            fault.with(|fail| fail.set(true));
            node.wait_idle_sleep(id, crate::create_clock_us(), true)
                .unwrap();
            fault.with(|fail| fail.set(false));
            node.delete(id).unwrap();
        }
        for path in fillers {
            // The last one did not fit.
            let _ = fs::remove_file(path);
        }
        if situation == "deleted" {
            assert!(!jail.exists());
            node.delete(other).unwrap();
            drop(reaper);
            continue;
        }
        if situation == "saving" {
            limit_vm_disk(&fixture, id, 1000);
            fs::write(cgroup.join("cgroup.freeze"), "0").unwrap();
        }
        let deadline = Instant::now() + Duration::from_secs(60);
        while node.power(id).unwrap().power == SleepState::Sleeping {
            assert!(Instant::now() < deadline, "{situation}");
            thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(
            node.power(id).unwrap().power,
            SleepState::Awake,
            "{situation}"
        );
        assert!(!image.exists());
        let vm = node.machine(id).unwrap();
        assert_eq!(internet_limit(&vm), expected_internet_limit(&node));
        exec(&node, id, "grep -qx again /dev/shm/second");
        exec(&node, id, MARKER);
        drop(vm);
        node.delete(id).unwrap();
        node.delete(other).unwrap();
        drop(reaper);
    }
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn a_probe_that_fails_once_does_not_cost_a_guest_its_memory() {
    const CASE: &str = "a_probe_that_fails_once_does_not_cost_a_guest_its_memory";
    use crate::firecracker::sleep::FAIL_SAVE_PROBES;
    let fixture = Fixture::from_env();
    if let Ok(ids) = env::var("PP_SLEEP_TEST_ID") {
        die_in_a_save(&fixture, &ids, true);
    }
    let [other, id] = restart_in_a_save(CASE, &fixture);
    FAIL_SAVE_PROBES.store(2, Ordering::Release);
    let node = sleep_enabled_fixture(&fixture);
    assert_eq!(FAIL_SAVE_PROBES.load(Ordering::Acquire), 0);
    assert_eq!(node.power(id).unwrap().power, SleepState::Sleeping);
    FAIL_SAVE_PROBES.store(2, Ordering::Release);
    let _reaper = node.start_exit_reaper().unwrap();
    wait_for(|| FAIL_SAVE_PROBES.load(Ordering::Acquire) == 0);
    limit_vm_disk(&fixture, id, 1000);
    let deadline = Instant::now() + Duration::from_secs(60);
    while node.power(id).unwrap().power == SleepState::Sleeping {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(node.power(id).unwrap().power, SleepState::Awake);
    exec(&node, id, "grep -qx again /dev/shm/second");
    exec(&node, id, MARKER);
    node.delete(id).unwrap();
    node.delete(other).unwrap();
}

fn exec_after_wake(node: &Firecracker, id: Uuid) {
    assert!(node.wake(id, false).unwrap());
    exec(node, id, MARKER);
}
