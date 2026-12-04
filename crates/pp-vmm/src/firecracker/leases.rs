use super::*;
use crate::{VmLease, unix_millis};
use std::sync::Condvar;

struct Entry {
    machine: std::sync::Weak<Machine>,
    pidfd: OwnedFd,
    lease: VmLease,
    deadline: Instant,
}

impl Entry {
    fn due(&self, wall: u64) -> bool {
        wall >= self.lease.expires_at_ms || Instant::now() >= self.deadline
    }
}

#[derive(Default)]
struct Schedule {
    entries: HashMap<Uuid, Entry>,
    shutdown: bool,
}

#[derive(Default)]
struct Shared {
    state: Mutex<Schedule>,
    changed: Condvar,
}

/// Signal due processes independently of the API, filesystem writes, and exit cleanup.
pub(super) struct LeaseMonitor {
    shared: Arc<Shared>,
    worker: Option<thread::JoinHandle<()>>,
}

impl LeaseMonitor {
    pub(super) fn start() -> io::Result<Self> {
        let shared = Arc::new(Shared::default());
        let schedule = Arc::clone(&shared);
        let worker = thread::Builder::new()
            .name("pp-vmm-leases".into())
            .spawn(move || {
                if let Err(error) = monitor(&schedule) {
                    tracing::error!(%error, "Firecracker lease monitor stopped");
                }
            })?;
        Ok(Self {
            shared,
            worker: Some(worker),
        })
    }

    pub(super) fn set(
        &self,
        id: Uuid,
        machine: &Arc<Machine>,
        old: Option<VmLease>,
        lease: VmLease,
    ) -> io::Result<bool> {
        let mut state = self.shared.state.lock().map_err(lock_io_error)?;
        let now = unix_millis().map_err(io::Error::other)?;
        if lease.expires_at_ms <= now {
            return Ok(false);
        }
        let deadline = Instant::now() + Duration::from_millis(lease.expires_at_ms - now);
        if let Some(entry) = state.entries.get_mut(&id) {
            if Some(entry.lease) != old || entry.due(now) {
                return Ok(false);
            }
            entry.lease = lease;
            entry.deadline = deadline;
        } else {
            if old.is_some() || machine.lease_expired.load(Ordering::Acquire) {
                return Ok(false);
            }
            let process = machine.process.lock().map_err(lock_io_error)?;
            let Some(process) = process.as_ref() else {
                return Ok(false);
            };
            state.entries.insert(
                id,
                Entry {
                    machine: Arc::downgrade(machine),
                    pidfd: process.pidfd.try_clone()?,
                    lease,
                    deadline,
                },
            );
        }
        self.shared.changed.notify_one();
        Ok(true)
    }

    pub(super) fn remove(&self, id: Uuid) {
        if let Ok(mut state) = self.shared.state.lock() {
            state.entries.remove(&id);
            self.shared.changed.notify_one();
        }
    }

    pub(super) fn stop_after_write_error(&self, id: Uuid) -> io::Result<()> {
        let state = self.shared.state.lock().map_err(lock_io_error)?;
        if let Some(entry) = state.entries.get(&id) {
            signal_exit(&entry.pidfd)?;
        }
        Ok(())
    }
}

impl Drop for LeaseMonitor {
    fn drop(&mut self) {
        if let Ok(mut state) = self.shared.state.lock() {
            state.shutdown = true;
            self.shared.changed.notify_one();
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn monitor(shared: &Shared) -> io::Result<()> {
    let mut state = shared.state.lock().map_err(lock_io_error)?;
    while !state.shutdown {
        if state.entries.is_empty() {
            state = shared.changed.wait(state).map_err(lock_io_error)?;
            continue;
        }
        let wall = unix_millis().unwrap_or(u64::MAX);
        let mut retry = false;
        state.entries.retain(|id, entry| {
            let Some(machine) = entry.machine.upgrade() else {
                return false;
            };
            if !entry.due(wall) {
                return true;
            }
            machine.lease_expired.store(true, Ordering::Release);
            if let Err(error) = signal_exit(&entry.pidfd) {
                tracing::error!(sandbox = %id, %error, "could not stop expired Firecracker");
                retry = true;
                return true;
            }
            false
        });
        let delay = state
            .entries
            .values()
            .map(|entry| entry.deadline.saturating_duration_since(Instant::now()))
            .min()
            // Check absolute time on forward wall-clock steps. The monotonic
            // deadline prevents a backward step from lengthening a lease.
            .map(|wait| wait.min(Duration::from_millis(100)));
        if let Some(delay) = delay {
            let delay = if retry {
                delay.max(Duration::from_millis(10))
            } else {
                delay
            };
            (state, _) = shared
                .changed
                .wait_timeout(state, delay)
                .map_err(lock_io_error)?;
        }
    }
    Ok(())
}

fn signal_exit(pidfd: &OwnedFd) -> io::Result<()> {
    let result = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            pidfd.as_raw_fd(),
            libc::SIGKILL,
            std::ptr::null::<libc::siginfo_t>(),
            0,
        )
    };
    if result < 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ESRCH) {
            return Err(error);
        }
    }
    Ok(())
}
