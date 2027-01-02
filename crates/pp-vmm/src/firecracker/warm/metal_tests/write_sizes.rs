//! The write limit holds back a large write as a whole, and every other sandbox
//! behind it. So saved memory must reach the disk in small writes.
use super::resleep::{MARKER, boot, limit_device};
use super::*;
use crate::firecracker::sleep::{Capture, LAST_CAPTURE};

// While Firecracker still fills the file, the kernel starts writes by itself, each of
// up to half a second at the speed of the disk. Ours are far smaller.
const LARGEST_MIB: u64 = 100;

// The limit that a server sets on a default gp3 volume.
fn limit_sandboxes(fixture: &Fixture) {
    let device = std::os::unix::fs::MetadataExt::dev(&fs::metadata(&fixture.sandbox).unwrap());
    limit_device(device, &cgroup_root(), 100);
}

// What sandboxes, also those that are gone, have written so far. The kernel counts
// a write as a whole, at the moment the limit lets it through.
fn written() -> u64 {
    let stat = fs::read_to_string(cgroup_root().join("io.stat")).unwrap();
    let fields = stat.split_whitespace();
    let bytes = fields.filter_map(|field| field.strip_prefix("wbytes=")?.parse::<u64>().ok());
    bytes.sum()
}

// Returns how many MiB `work` wrote, and how many at most in one piece.
fn watch<T>(work: impl FnOnce() -> T) -> (T, u64, u64) {
    let done = AtomicBool::new(false);
    let start = written();
    thread::scope(|scope| {
        let watcher = scope.spawn(|| {
            let (mut last, mut largest) = (start, 0);
            loop {
                let end = done.load(Ordering::Acquire);
                let now = written();
                largest = largest.max(now - last);
                last = now;
                if end {
                    return ((now - start) / MIB, largest / MIB);
                }
                thread::sleep(Duration::from_millis(1));
            }
        });
        let result = work();
        done.store(true, Ordering::Release);
        let (total, largest) = watcher.join().unwrap();
        (result, total, largest)
    })
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn a_template_reaches_the_disk_in_small_writes() {
    let fixture = Fixture::from_env();
    let node = fixture.open();
    let (mut profile, config) = profile_and_config(&node);
    hash_image_first(&node, &config);
    profile.resources.memory_mb = 1024_u32.try_into().unwrap();
    limit_sandboxes(&fixture);
    let (slot, total, largest) =
        watch(|| node.warm.prepare_profile(&node, &profile, false).unwrap());
    eprintln!("template: {total} MiB, largest write {largest} MiB");
    assert!(slot.cache.lock().unwrap().base.is_some());
    assert!(total >= 1024, "{total}");
    assert!(largest <= LARGEST_MIB, "{largest}");
    node.shutdown_warm_pool().unwrap();
}

#[test]
#[ignore = "requires Firecracker, KVM and an isolated root-owned test fixture"]
fn a_sleep_reaches_the_disk_in_small_writes() {
    let fixture = Fixture::from_env();
    let node = sleep_enabled_fixture(&fixture);
    limit_sandboxes(&fixture);
    let (id, _) = boot(&node, 1024);
    for (name, expected) in [("first", Capture::Fresh), ("second", Capture::OnBase)] {
        let fill = format!(
            r#"cat >/dev/shm/{name}.py <<'PY'
import mmap, os, signal
data = mmap.mmap(-1, 300 << 20, flags=mmap.MAP_PRIVATE)
for at in range(300):
    data[at << 20:(at + 1) << 20] = os.urandom(1 << 20)
open('/dev/shm/{name}', 'w').write('1')
signal.pause()
PY
nohup python3 /dev/shm/{name}.py >/dev/shm/{name}.log 2>&1 </dev/null &
while ! test -s /dev/shm/{name}; do kill -0 $!; sleep 0.1; done"#
        );
        exec_with_timeout(&node, id, &fill, 60_000);
        LAST_CAPTURE.with(|value| value.set(None));
        let ((), total, largest) = watch(|| sleep_when_ready(&node, id, background_sleep_policy()));
        eprintln!("{name} sleep: {total} MiB, largest write {largest} MiB");
        assert_eq!(LAST_CAPTURE.with(|value| value.take()), Some(expected));
        assert!(total >= 300, "{total}");
        assert!(largest <= LARGEST_MIB, "{largest}");
        assert!(node.wake(id, false).unwrap());
        exec(&node, id, MARKER);
    }
    node.delete(id).unwrap();
}
