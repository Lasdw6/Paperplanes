//! Automatic sleeps in which the node copies guest memory itself.
use super::resleep::{MARKER, assert_clean_after_refusal, automatic_within, boot};
use super::*;
use crate::firecracker::sleep::copy::COPY_STEP;
use crate::firecracker::sleep::{Capture, LAST_CAPTURE};
use pp_api::power::{IdleSleepRefusal, SleepState};
use std::{
    cell::{Cell, RefCell},
    os::{fd::AsRawFd, unix::fs::FileExt},
    rc::Rc,
    sync::mpsc,
};

// What a node on AWS may write to a gp3 volume with default settings. Run these tests
// with their own cgroup held to such a volume: 125 MiB/s each way and 3,000 IOPS.
const DEFAULT_VOLUME: u32 = 100;

fn fixture_node(fixture: &Fixture, write_mib_per_sec: u32, copies: bool) -> Arc<Firecracker> {
    let mut node = sleep_enabled_fixture(fixture);
    let options = Arc::get_mut(&mut node).unwrap();
    options.limits.disk_budget.write_mib_per_sec = NonZeroU32::new(write_mib_per_sec);
    if write_mib_per_sec == DEFAULT_VOLUME {
        options.limits.disk_budget.read_mib_per_sec = NonZeroU32::new(125);
        options.limits.disk_budget.write_iops = Some(2400);
    }
    options.set_sleep_copies_memory(copies);
    node
}

// A clone of a warm template, or a sandbox that has used most of its memory.
fn sandbox(node: &Firecracker, memory_mib: u32, clone: bool) -> (Uuid, Arc<Machine>) {
    let (id, vm) = if clone {
        let (mut profile, mut config) = profile_and_config(node);
        profile.resources.memory_mb = NonZeroU32::new(memory_mib).unwrap();
        config.resources.memory_mb = profile.resources.memory_mb;
        config.resources.disk_io = None;
        let pool = PoolProfile {
            id: profile.id.clone(),
            slot: node.warm.prepare_profile(node, &profile, false).unwrap(),
            target: 1,
        };
        assert!(matches!(
            refill_one(node, &pool, false).unwrap(),
            Refill::Added
        ));
        let StartMode::Warm { warmup, .. } = &profile.start else {
            unreachable!()
        };
        let id = Uuid::new_v4();
        node.start_warm(id, &profile.id, warmup, &config, CreateCheck::default())
            .unwrap();
        exec(node, id, "echo present >/dev/shm/marker");
        (id, node.machine(id).unwrap())
    } else {
        boot(node, memory_mib)
    };
    // Random data, cleared pages, and memory that was used and given back.
    let mib = if clone { 64 } else { memory_mib - 700 };
    let fill = if clone { "False" } else { "True" };
    let script = format!(
        r#"cat >/dev/shm/fill.py <<'PY'
import hashlib, mmap, os, signal
data = mmap.mmap(-1, {mib} << 20, flags=mmap.MAP_PRIVATE)
block = os.urandom(1 << 20)
free = [int(line.split()[1]) for line in open('/proc/meminfo') if line.startswith('MemAvailable')][0]
for at in range({mib}):
    data[at << 20:(at + 1) << 20] = at.to_bytes(4, 'big') + block[4:]
used = mmap.mmap(-1, max(free // 1024 - {mib} - 90, 1) << 20, flags=mmap.MAP_PRIVATE)
if {fill}:
    for at in range(len(used) >> 20):
        used[at << 20:(at + 1) << 20] = block
used.close()
data[1 << 20:9 << 20] = bytes(8 << 20)
def check(number, frame):
    open('/dev/shm/sum.tmp', 'w').write(hashlib.sha256(data).hexdigest())
    os.replace('/dev/shm/sum.tmp', '/dev/shm/sum')
signal.signal(signal.SIGUSR1, check)
check(0, 0)
os.replace('/dev/shm/sum', '/dev/shm/expected')
while True:
    signal.pause()
PY
nohup python3 /dev/shm/fill.py >/dev/shm/fill.log 2>&1 </dev/null &
echo $! >/dev/shm/fill.pid
while ! test -s /dev/shm/expected; do kill -0 "$(cat /dev/shm/fill.pid)"; sleep 0.1; done"#
    );
    exec_with_timeout(node, id, &script, 90_000);
    (id, vm)
}

fn check_memory(node: &Firecracker, id: Uuid) {
    exec(node, id, MARKER);
    let script = r#"rm -f /dev/shm/sum; kill -USR1 "$(cat /dev/shm/fill.pid)"
while ! test -s /dev/shm/sum; do sleep 0.05; done; cmp /dev/shm/sum /dev/shm/expected"#;
    exec_with_timeout(node, id, script, 60_000);
}

fn automatic(node: &Firecracker, id: Uuid) -> (Result<(), VmmError>, Option<Capture>) {
    LAST_CAPTURE.with(|value| value.set(None));
    let result = automatic_within(node, id, None);
    (result, LAST_CAPTURE.with(|value| value.take()))
}

fn at_step(hook: impl FnMut(&str, u64) -> std::io::Result<()> + 'static) {
    COPY_STEP.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
}

fn clear_step() {
    COPY_STEP.with(|slot| slot.borrow_mut().take());
}

fn has_refusal(result: &Result<(), VmmError>, reason: IdleSleepRefusal) -> bool {
    matches!(result, Err(VmmError::IdleSleepRefused(found)) if *found == reason)
}

// Has Firecracker save the paused guest, all of its memory.
fn save_with_firecracker(vm: &Machine) {
    for name in ["own-memory", "own-state"] {
        let file = fs::File::create(vm.root().join(name)).unwrap();
        std::os::unix::fs::fchown(&file, Some(vm.uid()), Some(vm.uid())).unwrap();
    }
    vm.raw_api_with_timeout(
        "PUT",
        "/snapshot/create",
        json!({"snapshot_type": "Full", "snapshot_path": "/own-state", "mem_file_path": "/own-memory"}),
        CreateCheck::default(),
        Duration::from_secs(120),
    )
    .unwrap();
}

fn assert_same_as_firecracker(vm: &Machine) {
    let open = |name| fs::File::open(vm.root().join(name)).unwrap();
    let (own, copied) = (open("own-memory"), open("sleep-memory"));
    let len = own.metadata().unwrap().len();
    assert_eq!(len, copied.metadata().unwrap().len());
    let (mut a, mut b) = (vec![0; MIB as usize], vec![0; MIB as usize]);
    for at in (0..len).step_by(MIB as usize) {
        own.read_exact_at(&mut a, at).unwrap();
        copied.read_exact_at(&mut b, at).unwrap();
        assert!(a == b, "the images differ near {at}");
    }
    let stored = |file: &fs::File| file.metadata().unwrap().blocks() * 512 / MIB;
    eprintln!(
        "same {len} bytes; stored {} and {} MiB",
        stored(&own),
        stored(&copied)
    );
    for name in ["own-memory", "own-state"] {
        fs::remove_file(vm.root().join(name)).unwrap();
    }
}

// On a node that never saved anything: refused without the copy, and with it an
// image equal to one from Firecracker that wakes with its memory.
fn sleeps_on_a_fresh_node(
    memory_mib: u32,
    clone: bool,
    write_mib_per_sec: u32,
    copies: Option<bool>,
) {
    let fixture = Fixture::from_env();
    let node = fixture_node(&fixture, write_mib_per_sec, true);
    let (id, vm) = sandbox(&node, memory_mib, clone);
    if copies == Some(true) {
        // Each save by Firecracker first tells the guest that its connections were
        // reset, which changes its memory. So let it save before the copy starts,
        // and then compare the two. That sleep is given up.
        let (compared, machine) = (Rc::new(Cell::new(false)), Arc::clone(&vm));
        let done = Rc::clone(&compared);
        at_step(move |phase, offset| {
            if phase == "copy" && offset == 0 {
                save_with_firecracker(&machine);
            } else if phase == "compare" {
                assert_same_as_firecracker(&machine);
                done.set(true);
                return Err(std::io::Error::from_raw_os_error(libc::EIO));
            }
            Ok(())
        });
        let (result, capture) = automatic(&node, id);
        clear_step();
        assert!(compared.get(), "{result:?} {capture:?}");
        assert_clean_after_refusal(&node, id, &vm);
    }
    let (result, capture) = automatic(&node, id);
    result.unwrap();
    assert_eq!(node.power(id).unwrap().power, SleepState::Asleep);
    eprintln!("{memory_mib} MiB, clone {clone}, limit {write_mib_per_sec}: {capture:?}");
    // The others can still use Firecracker's own save.
    if let Some(copies) = copies {
        assert_eq!(capture == Some(Capture::Copy), copies, "{capture:?}");
    }
    assert!(node.wake(id, false).unwrap());
    check_memory(&node, id);
    // The next sleep starts from this image, like after any other wake.
    let (result, capture) = automatic(&node, id);
    result.unwrap();
    assert!(capture.is_some());
    assert!(node.wake(id, false).unwrap());
    check_memory(&node, id);
    drop(vm);
    node.delete(id).unwrap();
}

macro_rules! sizes {
    ($($name:ident: $memory:expr, $clone:expr, $limit:expr, $copies:expr;)*) => {$(
        #[test]
        #[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
        fn $name() {
            sleeps_on_a_fresh_node($memory, $clone, $limit, $copies);
        }
    )*};
}

// A new node counts with 125 MiB/s at most, whatever the disk can do. The very slow
// disks make sizes that Firecracker can save in time use the copy too. With 2 GiB it
// depends on how much memory the guest touched.
sizes! {
    copy_1_gib_booted_very_slow_disk: 1024, false, 40, Some(true);
    copy_1_gib_clone_very_slow_disk: 1024, true, 40, Some(true);
    copy_2_gib_booted_very_slow_disk: 2048, false, 90, Some(true);
    copy_1_gib_booted_default_volume: 1024, false, DEFAULT_VOLUME, Some(false);
    copy_1_gib_clone_default_volume: 1024, true, DEFAULT_VOLUME, Some(false);
    copy_2_gib_booted_default_volume: 2048, false, DEFAULT_VOLUME, None;
    copy_2_gib_clone_default_volume: 2048, true, DEFAULT_VOLUME, Some(true);
    copy_3_gib_booted_default_volume: 3072, false, DEFAULT_VOLUME, Some(true);
    copy_3_gib_clone_default_volume: 3072, true, DEFAULT_VOLUME, Some(true);
    copy_1_gib_booted_slow_disk: 1024, false, 125, Some(false);
    copy_1_gib_clone_slow_disk: 1024, true, 125, Some(false);
    copy_2_gib_booted_slow_disk: 2048, false, 125, None;
    copy_2_gib_clone_slow_disk: 2048, true, 125, Some(true);
    copy_3_gib_booted_slow_disk: 3072, false, 125, Some(true);
    copy_3_gib_clone_slow_disk: 3072, true, 125, Some(true);
    copy_2_gib_booted_fast_disk: 2048, false, 800, None;
    copy_2_gib_clone_fast_disk: 2048, true, 800, Some(true);
    copy_3_gib_booted_fast_disk: 3072, false, 800, Some(true);
    copy_3_gib_clone_fast_disk: 3072, true, 800, Some(true);
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn without_the_switch_a_large_clone_is_still_refused() {
    let fixture = Fixture::from_env();
    let node = fixture_node(&fixture, 125, false);
    let (id, vm) = sandbox(&node, 2048, true);
    let (result, _) = automatic(&node, id);
    assert!(
        has_refusal(&result, IdleSleepRefusal::AbortTooSlow),
        "{result:?}"
    );
    assert_clean_after_refusal(&node, id, &vm);
    check_memory(&node, id);
    drop(vm);
    node.delete(id).unwrap();
}

// A save of another sandbox ran out of time a moment ago.
#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn a_slow_save_of_another_sandbox_delays_a_large_one_only_for_a_while() {
    let fixture = Fixture::from_env();
    let node = fixture_node(&fixture, 100, true);
    let (id, vm) = sandbox(&node, 3072, true);
    let now = Instant::now();
    node.sleep_writer
        .lock()
        .unwrap()
        .failed(3088, Some(20), now);
    let saved = |own_limit, seconds| {
        node.sleep_writer.lock().unwrap().saved(
            own_limit,
            100,
            1040,
            Duration::from_secs(seconds),
            1.0,
            Instant::now(),
        );
    };
    for _ in 0..3 {
        // A sandbox that may only write 80 MiB/s does not show what the disk can do.
        saved(80, 13);
        let (result, _) = automatic(&node, id);
        assert!(
            has_refusal(&result, IdleSleepRefusal::DiskSlow),
            "{result:?}"
        );
        assert_clean_after_refusal(&node, id, &vm);
    }
    // A large save of another sandbox at full speed ends it early.
    saved(100, 11);
    let (result, capture) = automatic(&node, id);
    result.unwrap();
    assert_eq!(capture, Some(Capture::Copy));
    assert!(node.wake(id, false).unwrap());
    check_memory(&node, id);
    drop(vm);
    node.delete(id).unwrap();
}

// After a slow save, a sandbox of 1 GiB is saved by a copy as well. It ends the wait.
#[test]
#[ignore = "requires Firecracker, KVM, 6 GiB of memory and an isolated root-owned test fixture"]
fn a_copy_of_another_sandbox_ends_a_slow_time_for_a_large_one() {
    let fixture = Fixture::from_env();
    let node = fixture_node(&fixture, DEFAULT_VOLUME, true);
    let (large, large_vm) = sandbox(&node, 3072, true);
    let (other, other_vm) = sandbox(&node, 1024, false);
    let now = Instant::now();
    node.sleep_writer
        .lock()
        .unwrap()
        .failed(3088, Some(20), now);
    let (result, _) = automatic(&node, large);
    assert!(
        has_refusal(&result, IdleSleepRefusal::DiskSlow),
        "{result:?}"
    );
    assert_clean_after_refusal(&node, large, &large_vm);
    for id in [other, large] {
        let (result, capture) = automatic(&node, id);
        result.unwrap();
        assert_eq!(capture, Some(Capture::Copy));
    }
    drop((large_vm, other_vm));
    for id in [other, large] {
        assert!(node.wake(id, false).unwrap());
        check_memory(&node, id);
        node.delete(id).unwrap();
    }
}

// Sends a request at a given place of the copy and returns how long it waits
// until the guest answers.
fn wait_of_a_request(node: &Firecracker, id: Uuid, phase: &'static str, from: u64) -> Duration {
    let (arrived, arrival) = mpsc::channel();
    thread::scope(|scope| {
        let request = scope.spawn(move || {
            arrival.recv_timeout(Duration::from_secs(120)).unwrap();
            let start = Instant::now();
            node.cancel_idle_sleep(id, crate::create_clock_us())
                .unwrap();
            while node.power(id).unwrap().power != SleepState::Awake {
                assert!(start.elapsed() < Duration::from_secs(60));
                thread::sleep(Duration::from_millis(5));
            }
            exec(node, id, MARKER);
            start.elapsed()
        });
        at_step(move |now, offset| {
            if now == phase && offset >= from {
                let _ = arrived.send(());
                // The request reaches the node while this piece is written.
                thread::sleep(Duration::from_millis(50));
            }
            Ok(())
        });
        let (result, capture) = automatic(node, id);
        clear_step();
        assert!(
            has_refusal(&result, IdleSleepRefusal::Request),
            "{phase} {from}: {result:?} {capture:?}"
        );
        assert_eq!(capture, Some(Capture::Copy));
        request.join().unwrap()
    })
}

fn requests_wait_briefly(memory_mib: u32, clone: bool, write_mib_per_sec: u32) {
    let fixture = Fixture::from_env();
    let node = fixture_node(&fixture, write_mib_per_sec, true);
    let (id, vm) = sandbox(&node, memory_mib, clone);
    let end = u64::from(memory_mib) * MIB - 256 * 1024;
    for (phase, from) in [
        ("copy", 0),
        ("copy", end / 2),
        ("copy", end),
        ("compare", 0),
        ("compare", end),
    ] {
        let waited = wait_of_a_request(&node, id, phase, from);
        eprintln!("{memory_mib} MiB, {phase} at {from}: waited {waited:?}");
        // The same bound for every size.
        assert!(waited < Duration::from_secs(3), "{waited:?}");
        assert_clean_after_refusal(&node, id, &vm);
    }
    check_memory(&node, id);
    // The sandbox can still sleep afterwards.
    let (result, capture) = automatic(&node, id);
    result.unwrap();
    assert_eq!(capture, Some(Capture::Copy));
    assert!(node.wake(id, false).unwrap());
    check_memory(&node, id);
    drop(vm);
    node.delete(id).unwrap();
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn copy_lets_a_request_through_at_1_gib() {
    requests_wait_briefly(1024, true, 40);
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn copy_lets_a_request_through_at_2_gib() {
    requests_wait_briefly(2048, true, DEFAULT_VOLUME);
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn copy_lets_a_request_through_at_3_gib() {
    // All of its memory is in use.
    requests_wait_briefly(3072, false, DEFAULT_VOLUME);
}

fn firecracker_pid(vm: &Machine) -> i32 {
    let processes = cgroup_root()
        .join(vm.record.id.to_string())
        .join("cgroup.procs");
    fs::read_to_string(processes)
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

// Disk errors, a full disk, a page that changes during the save, and packets.
#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn copy_never_commits_after_a_failure() {
    let fixture = Fixture::from_env();
    let node = fixture_node(&fixture, 125, true);
    let (id, vm) = sandbox(&node, 2048, true);
    let middle = 1024 * MIB;
    for (phase, errno) in [
        ("copy", libc::EIO),
        ("copy", libc::ENOSPC),
        ("compare", libc::EIO),
    ] {
        at_step(move |now, offset| {
            if now == phase && offset >= middle {
                return Err(std::io::Error::from_raw_os_error(errno));
            }
            Ok(())
        });
        let (result, _) = automatic(&node, id);
        clear_step();
        assert!(
            matches!(result, Err(VmmError::IdleSleepRefused(_))),
            "{phase} {errno}: {result:?}"
        );
        assert_clean_after_refusal(&node, id, &vm);
        check_memory(&node, id);
    }

    // Something writes to a page after it was copied.
    let pid = firecracker_pid(&vm);
    let maps = fs::read_to_string(format!("/proc/{pid}/maps")).unwrap();
    let start = maps
        .lines()
        .filter(|line| line.contains("rw-p") && line.ends_with(" /memory"))
        .find_map(|line| {
            let mut fields = line.split_whitespace();
            let range = fields.next()?;
            (fields.nth(1)? == "00000000").then(|| range.split_once('-').unwrap().0)
        })
        .unwrap_or_else(|| panic!("{maps}"));
    let start = u64::from_str_radix(start, 16).unwrap();
    let memory = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(format!("/proc/{pid}/mem"))
        .unwrap();
    // A page above the kernel that the guest gets back unchanged.
    let page = start + middle + 512 * MIB;
    let mut old = [0];
    memory.read_exact_at(&mut old, page).unwrap();
    let writer = memory.try_clone().unwrap();
    at_step(move |now, _| {
        if now == "compare" {
            writer.write_all_at(&[!old[0]], page)?;
        }
        Ok(())
    });
    let (result, _) = automatic(&node, id);
    clear_step();
    memory.write_all_at(&old, page).unwrap();
    assert!(
        has_refusal(&result, IdleSleepRefusal::CaptureFailed),
        "{result:?}"
    );
    assert_clean_after_refusal(&node, id, &vm);
    check_memory(&node, id);

    // Connections to the guest while it is paused do not change its memory.
    let socket = vm.root().join("vsock.sock");
    at_step(move |_, _| {
        use std::io::Write;
        if let Ok(mut stream) = std::os::unix::net::UnixStream::connect(&socket) {
            let _ = stream.set_nonblocking(true);
            let _ = stream.write_all(b"CONNECT 1024\n");
        }
        Ok(())
    });
    let (result, capture) = automatic(&node, id);
    clear_step();
    result.unwrap();
    assert_eq!(capture, Some(Capture::Copy));
    assert!(node.wake(id, false).unwrap());
    check_memory(&node, id);

    drop(vm);
    node.delete(id).unwrap();
}

// Takes all space that is left, down to single blocks.
fn fill_disk(path: &Path) -> std::io::Result<()> {
    let file = fs::File::create(path)?;
    let (mut end, mut size) = (0, 1024 * MIB);
    while size >= 4096 {
        // SAFETY: the descriptor stays open for this call.
        let filled = unsafe { libc::fallocate(file.as_raw_fd(), 0, end as i64, size as i64) == 0 };
        if filled {
            end += size;
        } else {
            size /= 2;
        }
    }
    file.sync_all()
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn copy_survives_a_disk_that_fills_up() {
    let fixture = Fixture::from_env();
    let node = fixture_node(&fixture, 125, true);
    let (id, vm) = sandbox(&node, 2048, true);
    let filler = fixture.sandbox.join("filler");
    for from in [0, 64 * MIB] {
        let (path, filled) = (filler.clone(), Rc::new(Cell::new(false)));
        let done = Rc::clone(&filled);
        at_step(move |phase, offset| {
            if phase == "copy" && offset >= from && !done.replace(true) {
                fill_disk(&path)?;
            }
            Ok(())
        });
        let (result, _) = automatic(&node, id);
        clear_step();
        assert!(filled.get());
        assert!(
            has_refusal(&result, IdleSleepRefusal::DiskSpace),
            "{result:?}"
        );
        // The disk is still full.
        assert_clean_after_refusal(&node, id, &vm);
        exec(&node, id, MARKER);
        fs::remove_file(&filler).unwrap();
        check_memory(&node, id);
    }
    let (result, capture) = automatic(&node, id);
    result.unwrap();
    assert_eq!(capture, Some(Capture::Copy));
    assert!(node.wake(id, false).unwrap());
    check_memory(&node, id);
    drop(vm);
    node.delete(id).unwrap();
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn copy_leaves_no_image_when_firecracker_dies() {
    let fixture = Fixture::from_env();
    let node = fixture_node(&fixture, 125, true);
    for (phase, from) in [("copy", 512 * MIB), ("compare", 0)] {
        let (id, vm) = sandbox(&node, 2048, true);
        let pid = firecracker_pid(&vm);
        at_step(move |now, offset| {
            if now == phase && offset == from {
                assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
                thread::sleep(Duration::from_millis(200));
            }
            Ok(())
        });
        let (result, _) = automatic(&node, id);
        clear_step();
        assert!(result.is_err(), "{phase}");
        assert!(!vm.root().join("sleep-memory").exists());
        assert!(!vm.root().join("sleep-vmstate").exists());
        assert_eq!(node.snapshot_disk_mib.load(Ordering::Acquire), 0);
        // Its memory is gone, and nothing claims to have it.
        assert!(!matches!(node.wake(id, false), Ok(true)));
        drop(vm);
        node.delete(id).unwrap();
    }
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn copy_recovers_when_the_node_stops_at_each_step() {
    const CASE: &str =
        "firecracker::warm::metal_tests::copy::copy_recovers_when_the_node_stops_at_each_step";
    let fixture = Fixture::from_env();
    if let Ok(id) = env::var("PP_SLEEP_TEST_ID") {
        // A low limit makes a small guest slow enough to need the copy.
        let node = fixture_node(&fixture, 12, true);
        let id = id.parse().unwrap();
        setup_sleep_guest(&node, id);
        exec(
            &node,
            id,
            "pkill sleep || true; echo present >/dev/shm/marker",
        );
        let fault = env::var("PP_SLEEP_TEST_FAULT").unwrap();
        at_step(move |phase, offset| {
            if fault == phase && offset >= 128 * MIB {
                std::process::exit(72);
            }
            Ok(())
        });
        let result = automatic(&node, id);
        panic!("fault was not reached: {result:?}");
    }
    for (point, power) in [
        ("paused", SleepState::Awake),
        ("state_saved", SleepState::Awake),
        ("copy", SleepState::Awake),
        ("copied", SleepState::Awake),
        ("compare", SleepState::Awake),
        ("copy_compared", SleepState::Awake),
        ("sparsified", SleepState::Awake),
        ("saved", SleepState::Asleep),
    ] {
        let id = Uuid::new_v4();
        let status = Command::new(env::current_exe().unwrap())
            .args(["--ignored", "--exact", CASE, "--nocapture"])
            .env("PP_SLEEP_TEST_FAULT", point)
            .env("PP_SLEEP_TEST_ID", id.to_string())
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(72), "{point}");
        let node = fixture_node(&fixture, 12, true);
        let _reaper = node.start_exit_reaper().unwrap();
        assert_eq!(node.power(id).unwrap().power, power, "{point}");
        let vm = node.machine(id).unwrap();
        if power == SleepState::Asleep {
            assert!(node.wake(id, false).unwrap());
        } else {
            assert_clean_after_refusal(&node, id, &vm);
        }
        exec(&node, id, MARKER);
        // The new node did not start this process, and can copy it all the same.
        let (result, capture) = automatic(&node, id);
        result.unwrap();
        eprintln!("{point}: {capture:?}");
        assert!(node.wake(id, false).unwrap());
        exec(&node, id, MARKER);
        drop(vm);
        node.delete(id).unwrap();
    }
}

// With PP_SLEEP_CUTOVER_PEER_TEST_BINARY, the older runtime wakes the image.
#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn hosted_sleep_cutover_copied_image_wakes_on_another_runtime() {
    const OTHER: &str = "firecracker::warm::metal_tests::hosted_sleep_cutover_preserves_memory_across_runtime_binaries";
    let fixture = Fixture::from_env();
    let id = Uuid::new_v4();
    let node = fixture_node(&fixture, 12, true);
    setup_sleep_guest(&node, id);
    node.install_hosted_lease(id, 3600, 3600).unwrap();
    let (result, capture) = automatic(&node, id);
    result.unwrap();
    assert_eq!(capture, Some(Capture::Copy));
    drop(node);
    let peer = env::var_os("PP_SLEEP_CUTOVER_PEER_TEST_BINARY")
        .map_or_else(|| env::current_exe().unwrap(), PathBuf::from);
    let status = Command::new(peer)
        .args(["--ignored", "--exact", OTHER, "--nocapture"])
        .env("PP_SLEEP_CUTOVER_TEST_STEP", "unhold")
        .env("PP_SLEEP_CUTOVER_TEST_ID", id.to_string())
        .status()
        .unwrap();
    assert!(status.success());
}

// Three sandboxes keep writing to a disk that allows `LIMIT` in total, while the
// node copies a fourth. Run it with the test's own cgroup held to the same disk.
#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn many_copy_gives_way_to_running_sandboxes() {
    const LIMIT: u32 = 120;
    let fixture = Fixture::from_env();
    let mut node = fixture.open_with_disk_limits(4, None);
    let options = Arc::get_mut(&mut node).unwrap();
    options.set_sleep_options(true, 0);
    options.limits.disk_budget.write_mib_per_sec = NonZeroU32::new(LIMIT);
    options.set_sleep_copies_memory(true);
    let (id, vm) = sandbox(&node, 2048, true);
    // Enough to copy that the others get to compete with it.
    exec_with_timeout(
        &node,
        id,
        r#"nohup python3 -c 'import os, time
data = [os.urandom(1 << 20) for _ in range(600)]
open("/dev/shm/filled", "w").close()
time.sleep(100000)' >/dev/null 2>&1 </dev/null &
while ! test -e /dev/shm/filled; do sleep 0.1; done"#,
        60_000,
    );
    let busy: Vec<_> = (0..3)
        .map(|_| {
            let (busy, _) = boot(&node, 256);
            exec(
                &node,
                busy,
                "nohup sh -c 'while :; do dd if=/dev/zero of=/root/busy bs=1M count=64 oflag=direct conv=notrunc,fsync 2>/dev/null; done' >/dev/null 2>&1 </dev/null &",
            );
            busy
        })
        .collect();
    let written = || {
        let stat = fs::read_to_string(cgroup_root().join("io.stat")).unwrap();
        stat.split_whitespace()
            .filter_map(|field| field.strip_prefix("wbytes=")?.parse::<u64>().ok())
            .max()
            .unwrap()
    };
    let speed = |during: &dyn Fn()| {
        let (start, before) = (Instant::now(), written());
        during();
        (written() - before) as f64 / MIB as f64 / start.elapsed().as_secs_f64()
    };
    let alone = speed(&|| thread::sleep(Duration::from_secs(8)));
    assert!(
        alone > f64::from(LIMIT) / 2.0,
        "the disk is not busy: {alone}"
    );
    let copied = Rc::new(RefCell::new((None, None)));
    let times = Rc::clone(&copied);
    let start_bytes = written();
    at_step(move |phase, _| {
        let mut times = times.borrow_mut();
        let slot = if phase == "copy" {
            &mut times.0
        } else {
            &mut times.1
        };
        slot.get_or_insert_with(|| (Instant::now(), written()));
        Ok(())
    });
    let (result, capture) = automatic(&node, id);
    clear_step();
    result.unwrap();
    assert_eq!(capture, Some(Capture::Copy));
    let (Some(first), Some(last)) = *copied.borrow() else {
        panic!("nothing was copied")
    };
    assert!(first.1 >= start_bytes);
    let shared = (last.1 - first.1) as f64 / MIB as f64 / (last.0 - first.0).as_secs_f64();
    eprintln!("sandboxes wrote {alone:.0} MiB/s alone and {shared:.0} MiB/s during the copy");
    assert!(shared > alone * 0.6, "{shared} {alone}");
    assert!(node.wake(id, false).unwrap());
    check_memory(&node, id);
    for busy in busy {
        node.delete(busy).unwrap();
    }
    drop(vm);
    node.delete(id).unwrap();
}
