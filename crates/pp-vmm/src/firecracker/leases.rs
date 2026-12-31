use super::*;
use crate::unix_millis;
use std::sync::Condvar;

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub(super) struct LeaseWindow {
    pub wall_ms: u64,
    boot_ms: u64,
    maximum_seconds: u32,
}

impl LeaseWindow {
    pub(super) fn new(maximum_seconds: u32) -> io::Result<Self> {
        Ok(Self {
            boot_ms: boot_millis()?,
            wall_ms: unix_millis().map_err(io::Error::other)?,
            maximum_seconds,
        })
    }

    /// The window of a sandbox that was awake when the machine went down. Only
    /// its lease was on disk, so the window ends with it for now.
    pub(super) fn before_reboot(started_ms: u64, lease: VmLease) -> io::Result<Self> {
        Ok(Self {
            boot_ms: 0,
            wall_ms: started_ms,
            maximum_seconds: whole_seconds(lease.expires_at_ms.saturating_sub(started_ms))?,
        })
    }

    /// The rest of this window after a reboot, which restarted the boot clock.
    /// `maximum_ms` is the owner's own limit, if it is later. The window starts
    /// with this boot, so a clock that is corrected right after it ends no lease.
    /// Rounds up to a second so a lease that ends with the window still fits.
    pub(super) fn after_reboot(self, maximum_ms: Option<u64>) -> io::Result<Self> {
        let end = self
            .wall_ms
            .saturating_add(u64::from(self.maximum_seconds) * 1000)
            .max(maximum_ms.unwrap_or_default());
        let now = Self::new(0)?;
        let earlier = now.boot_ms.min(now.wall_ms.saturating_sub(self.wall_ms));
        let wall_ms = now.wall_ms - earlier;
        Ok(Self {
            boot_ms: now.boot_ms - earlier,
            wall_ms,
            maximum_seconds: whole_seconds(end.saturating_sub(wall_ms))?,
        })
    }

    pub(super) fn deadline(self, lease: VmLease) -> Option<u64> {
        let duration = lease.expires_at_ms.checked_sub(self.wall_ms)?;
        (duration <= u64::from(self.maximum_seconds) * 1000).then_some(self.boot_ms + duration)
    }
}

fn whole_seconds(ms: u64) -> io::Result<u32> {
    ms.div_ceil(1000).try_into().map_err(io::Error::other)
}

#[derive(Clone, Copy)]
struct Cutoff {
    lease: VmLease,
    boot_ms: u64,
}

impl Cutoff {
    fn permits(self, proposal: Self, wall_ms: u64, boot_ms: u64) -> bool {
        self.lease.revision < proposal.lease.revision
            && !self.due(wall_ms, boot_ms)
            && !proposal.due(wall_ms, boot_ms)
    }

    fn due(self, wall_ms: u64, boot_ms: u64) -> bool {
        wall_ms >= self.lease.expires_at_ms || boot_ms >= self.boot_ms
    }
}

struct Entry {
    machine: std::sync::Weak<Machine>,
    pidfd: OwnedFd,
    _owner: Watchdog,
    window: LeaseWindow,
    cutoff: Cutoff,
    signalled: bool,
}

impl Entry {
    fn proposal(&self, lease: VmLease, wall_ms: u64, boot_ms: u64) -> Option<Cutoff> {
        let proposal = Cutoff {
            lease,
            boot_ms: self.window.deadline(lease)?,
        };
        (!self.signalled && self.cutoff.permits(proposal, wall_ms, boot_ms)).then_some(proposal)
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
    owner: OwnedFd,
    worker: Option<thread::JoinHandle<()>>,
}

impl LeaseMonitor {
    pub(super) fn start() -> io::Result<Self> {
        let owner = Process::open(std::process::id())?;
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
            owner,
            worker: Some(worker),
        })
    }

    pub(super) fn install(
        &self,
        id: Uuid,
        machine: &Arc<Machine>,
        window: LeaseWindow,
        lease: VmLease,
    ) -> io::Result<bool> {
        let Some(boot_ms) = window.deadline(lease) else {
            return Ok(false);
        };
        let cutoff = Cutoff { lease, boot_ms };
        let pidfd = {
            let process = machine.process.lock().map_err(lock_io_error)?;
            let Some(process) = process.as_ref() else {
                return Ok(false);
            };
            process.pidfd.try_clone()?
        };
        let owner = Watchdog::start(&self.owner, &pidfd)?;
        let mut state = self.shared.state.lock().map_err(lock_io_error)?;
        if state.entries.contains_key(&id)
            || cutoff.due(wall_millis(), boot_millis()?)
            || pidfd_exited(&pidfd)?
        {
            return Ok(false);
        }
        state.entries.insert(
            id,
            Entry {
                machine: Arc::downgrade(machine),
                pidfd,
                _owner: owner,
                window,
                cutoff,
                signalled: false,
            },
        );
        self.shared.changed.notify_one();
        Ok(true)
    }

    pub(super) fn sleep_window(&self, id: Uuid) -> io::Result<Option<(VmLease, LeaseWindow, u64)>> {
        let state = self.shared.state.lock().map_err(lock_io_error)?;
        Ok(state
            .entries
            .get(&id)
            .filter(|entry| !entry.signalled)
            .map(|entry| (entry.cutoff.lease, entry.window, entry.cutoff.boot_ms)))
    }

    pub(super) fn current(&self, id: Uuid) -> io::Result<Option<(VmLease, u64)>> {
        let state = self.shared.state.lock().map_err(lock_io_error)?;
        Ok(state
            .entries
            .get(&id)
            .map(|entry| (entry.cutoff.lease, entry.cutoff.boot_ms)))
    }

    pub(super) fn proposed_deadline(&self, id: Uuid, lease: VmLease) -> io::Result<Option<u64>> {
        let state = self.shared.state.lock().map_err(lock_io_error)?;
        let wall = wall_millis();
        let boot = boot_millis()?;
        Ok(state.entries.get(&id).and_then(|entry| {
            entry
                .proposal(lease, wall, boot)
                .map(|cutoff| cutoff.boot_ms)
        }))
    }

    pub(super) fn update(&self, id: Uuid, lease: VmLease) -> io::Result<bool> {
        let mut state = self.shared.state.lock().map_err(lock_io_error)?;
        let Some(entry) = state.entries.get_mut(&id) else {
            return Ok(false);
        };
        let Some(cutoff) = entry.proposal(lease, wall_millis(), boot_millis()?) else {
            return Ok(false);
        };
        if pidfd_exited(&entry.pidfd)? {
            return Ok(false);
        }
        entry.cutoff = cutoff;
        self.shared.changed.notify_one();
        Ok(true)
    }

    pub(super) fn remove(&self, id: Uuid) {
        let removed = if let Ok(mut state) = self.shared.state.lock() {
            let removed = state.entries.remove(&id);
            self.shared.changed.notify_one();
            removed
        } else {
            None
        };
        drop(removed);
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
            for entry in state.entries.values() {
                let _ = signal_exit(&entry.pidfd);
            }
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
        let wall = wall_millis();
        let boot = boot_millis().unwrap_or(u64::MAX);
        let mut retry = false;
        for (id, entry) in &mut state.entries {
            if entry.signalled || !entry.cutoff.due(wall, boot) {
                continue;
            }
            if pidfd_exited(&entry.pidfd).unwrap_or(false) {
                entry.signalled = true;
                continue;
            }
            if let Some(machine) = entry.machine.upgrade() {
                machine.lease_expired.store(true, Ordering::Release);
            }
            match signal_exit(&entry.pidfd) {
                Ok(()) => entry.signalled = true,
                Err(error) => {
                    tracing::error!(sandbox = %id, %error, "could not stop expired Firecracker");
                    retry = true;
                }
            }
        }
        let delay = state
            .entries
            .values()
            .filter(|entry| !entry.signalled)
            .map(|entry| entry.cutoff.boot_ms.saturating_sub(boot))
            .min()
            // Also check for forward wall-clock steps.
            .map(|wait| Duration::from_millis(wait.min(100)));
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
        } else {
            state = shared.changed.wait(state).map_err(lock_io_error)?;
        }
    }
    Ok(())
}

pub(super) fn signal_exit(pidfd: &OwnedFd) -> io::Result<()> {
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

fn wall_millis() -> u64 {
    unix_millis().unwrap_or(u64::MAX)
}

pub(super) fn boot_millis() -> io::Result<u64> {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    if unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut time) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(time.tv_sec as u64 * 1000 + time.tv_nsec as u64 / 1_000_000)
}

fn pidfd_exited(pidfd: &OwnedFd) -> io::Result<bool> {
    let mut fd = libc::pollfd {
        fd: pidfd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    match unsafe { libc::poll(&mut fd, 1, 0) } {
        -1 => Err(io::Error::last_os_error()),
        result => Ok(result != 0),
    }
}

/// The jailer clears PDEATHSIG when it switches to the guest UID. Watch the
/// actual node and VM using pidfds so a node crash fences hosted compute.
struct Watchdog(libc::pid_t);

impl Watchdog {
    fn start(owner: &OwnedFd, vm: &OwnedFd) -> io::Result<Self> {
        let owner = owner.as_raw_fd();
        let vm = vm.as_raw_fd();
        // systemd signals this process together with the node. Only the end of the
        // node may end the VM: while the node still runs, it would take that for a
        // VM that exited by itself. The mask is in place before the fork.
        let mut ignored = std::mem::MaybeUninit::<libc::sigset_t>::uninit();
        let mut before = std::mem::MaybeUninit::<libc::sigset_t>::uninit();
        let set_mask = |set: *const libc::sigset_t, previous: *mut libc::sigset_t| match unsafe {
            libc::pthread_sigmask(libc::SIG_SETMASK, set, previous)
        } {
            0 => Ok(()),
            error => Err(io::Error::from_raw_os_error(error)),
        };
        unsafe { libc::sigfillset(ignored.as_mut_ptr()) };
        set_mask(ignored.as_ptr(), before.as_mut_ptr())?;
        let child = unsafe { libc::fork() };
        if child == 0 {
            watch_owner(owner, vm);
        }
        let forked = if child == -1 {
            Err(io::Error::last_os_error())
        } else {
            Ok(Self(child))
        };
        set_mask(before.as_ptr(), std::ptr::null_mut())?;
        forked
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        // The caller already stopped the VM. Reap the watchdog even if it has
        // not yet been scheduled to observe the VM pidfd becoming readable.
        unsafe {
            libc::kill(self.0, libc::SIGKILL);
            while libc::waitpid(self.0, std::ptr::null_mut(), 0) == -1 {
                if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                    break;
                }
            }
        }
    }
}

fn watch_owner(owner: libc::c_int, vm: libc::c_int) -> ! {
    let first = owner.min(vm) as libc::c_uint;
    let second = owner.max(vm) as libc::c_uint;
    let mut fds = [
        libc::pollfd {
            fd: owner,
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: vm,
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    // This is the forked side of a multithreaded daemon. Use only syscalls and
    // _exit. In particular do not hold the node lock or its listening sockets.
    unsafe {
        let closed = (first == 0
            || libc::syscall(libc::SYS_close_range, 0u32, first - 1, 0u32) == 0)
            && (second == first + 1
                || libc::syscall(libc::SYS_close_range, first + 1, second - 1, 0u32) == 0)
            && libc::syscall(libc::SYS_close_range, second + 1, u32::MAX, 0u32) == 0;
        if !closed
            || libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) < 0
            || fds[0].revents != 0
        {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                vm,
                libc::SIGKILL,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            );
        }
        libc::_exit(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reboot_keeps_the_end_of_the_window() {
        let now = unix_millis().unwrap();
        let window = LeaseWindow {
            wall_ms: now - 4_500,
            boot_ms: 500,
            maximum_seconds: 10,
        };
        let moved = window.after_reboot(None).unwrap();
        // A clock that is set back after the start of this boot ends nothing.
        assert!(moved.wall_ms <= now - boot_millis().unwrap().min(4_500) + 100);
        let lease = |expires_at_ms| VmLease {
            revision: 1,
            expires_at_ms,
        };
        let last = moved.deadline(lease(now + 5_500)).unwrap();
        assert!(last <= boot_millis().unwrap() + 5_500);
        assert_eq!(moved.deadline(lease(now + 9_000)), None);
        // The owner knows a later limit than the lease on disk.
        let longer = window.after_reboot(Some(now + 9_000)).unwrap();
        assert!(longer.deadline(lease(now + 9_000)).is_some());
        assert_eq!(longer.deadline(lease(now + 12_000)), None);
        let earlier = window.after_reboot(Some(now)).unwrap();
        assert!(earlier.deadline(lease(now + 5_500)).is_some());
        let over = LeaseWindow {
            wall_ms: now - 20_000,
            ..window
        };
        let over = over.after_reboot(None).unwrap();
        assert_eq!(over.deadline(lease(now + 2_000)), None);
    }

    #[test]
    fn a_sandbox_that_was_awake_keeps_the_rest_of_its_lease() {
        let now = unix_millis().unwrap();
        let lease = VmLease {
            revision: 3,
            expires_at_ms: now + 60_000,
        };
        let window = LeaseWindow::before_reboot(now - 600_000, lease).unwrap();
        let moved = window.after_reboot(None).unwrap();
        let left = moved.deadline(lease).unwrap() - boot_millis().unwrap();
        assert!((59_000..=60_000).contains(&left), "{left}");
    }

    #[test]
    fn lease_cutoffs_use_the_original_clock_anchor_and_maximum() {
        let window = LeaseWindow {
            wall_ms: 100_000,
            boot_ms: 500,
            maximum_seconds: 10,
        };
        let lease = VmLease {
            revision: 7,
            expires_at_ms: 108_000,
        };
        let cutoff = Cutoff {
            lease,
            boot_ms: window.deadline(lease).unwrap(),
        };
        assert_eq!(cutoff.boot_ms, 8_500);
        assert!(!cutoff.due(101_000, 8_499));
        assert!(cutoff.due(101_000, 8_500));
        assert!(cutoff.due(108_001, 6_000));
        let extension = VmLease {
            revision: 8,
            expires_at_ms: 110_000,
        };
        let proposal = Cutoff {
            lease: extension,
            boot_ms: window.deadline(extension).unwrap(),
        };
        assert!(cutoff.permits(proposal, 101_000, 8_499));
        assert!(!cutoff.permits(proposal, 101_000, 8_500));
        assert!(!proposal.permits(cutoff, 101_000, 3_500));
        assert!(!proposal.permits(proposal, 101_000, 3_500));
        assert!(
            window
                .deadline(VmLease {
                    expires_at_ms: 110_001,
                    ..lease
                })
                .is_none()
        );
    }

    #[test]
    fn a_stop_signal_for_the_whole_service_does_not_end_the_vm_before_the_node() {
        let mut node = Command::new("sleep").arg("30").spawn().unwrap();
        let mut vm = Process::new(Command::new("sleep").arg("30").spawn().unwrap()).unwrap();
        let node_fd = Process::open(node.id()).unwrap();
        let watchdog = Watchdog::start(&node_fd, &vm.pidfd).unwrap();
        for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            assert_eq!(unsafe { libc::kill(watchdog.0, signal) }, 0);
        }
        let early = vm.wait_exit(300);
        node.kill().and_then(|()| node.wait()).unwrap();
        let stopped = vm.wait_exit(5_000);
        vm.terminate().unwrap();
        assert!(!early.unwrap());
        assert!(stopped.unwrap());
        // This thread takes signals as before.
        let mut mask = std::mem::MaybeUninit::<libc::sigset_t>::uninit();
        unsafe {
            libc::pthread_sigmask(libc::SIG_SETMASK, std::ptr::null(), mask.as_mut_ptr());
            assert_eq!(libc::sigismember(mask.as_ptr(), libc::SIGTERM), 0);
        }
    }

    #[test]
    fn hosted_process_is_stopped_when_the_node_dies() {
        let mut node = Command::new("sleep").arg("30").spawn().unwrap();
        let vm = Process::new(Command::new("sleep").arg("30").spawn().unwrap()).unwrap();
        let node_fd = Process::open(node.id()).unwrap();
        let _watchdog = Watchdog::start(&node_fd, &vm.pidfd).unwrap();
        let terminating = node.kill().and_then(|()| node.wait());
        let stopped = vm.wait_exit(1000);
        let mut vm = vm;
        vm.terminate().unwrap();
        assert!(terminating.is_ok());
        assert!(stopped.unwrap());
    }
}
