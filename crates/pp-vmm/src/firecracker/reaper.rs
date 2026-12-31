use super::{Firecracker, Machine, driver_error, lock_error};
use crate::VmmError;
use std::{
    collections::HashMap,
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::net::UnixStream,
    },
    process::{Command, Stdio},
    sync::{
        Arc, Mutex, TryLockError,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use uuid::Uuid;

/// A hosted sandbox whose VM ends by itself is archived, and nothing brings it
/// back. A VM that ends because the server goes down must not look like that, and
/// it can end before this process hears of the shutdown. So the exit waits this
/// long, and then the system says whether it is going down.
const EXIT_SETTLES_AFTER: Duration = Duration::from_secs(1);

/// Asking starts a process, so many VMs that end together share one answer.
const ASK_SYSTEM_AFTER: Duration = Duration::from_secs(1);

pub(super) struct Exits {
    /// The node itself is stopping. An exit from now on is left for the next
    /// start, which knows whether the server rebooted. Only the node sets this:
    /// it lasts, and a shutdown of the system can still be cancelled.
    node_stops: AtomicBool,
    /// When a VM that nobody stopped was first seen to be gone.
    unexpected: Mutex<HashMap<Uuid, Instant>>,
    system: Mutex<System>,
}

struct System {
    is_stopping: Box<dyn FnMut() -> bool + Send>,
    /// When it was last asked, and what it said.
    answer: Option<(Instant, bool)>,
}

impl Default for Exits {
    fn default() -> Self {
        Self {
            node_stops: AtomicBool::new(false),
            unexpected: Mutex::default(),
            system: Mutex::new(System {
                is_stopping: Box::new(system_is_stopping),
                answer: None,
            }),
        }
    }
}

impl System {
    /// Whether the system still runs normally, asked at `settled` or later. If
    /// not, or if it is too early to ask again, the caller comes back.
    fn runs_since(&mut self, settled: Instant) -> bool {
        if let Some((asked, stopping)) = self.answer {
            if asked >= settled && !stopping {
                return true;
            }
            if asked.elapsed() < ASK_SYSTEM_AFTER {
                return false;
            }
        }
        let asked = Instant::now();
        let stopping = (self.is_stopping)();
        self.answer = Some((asked, stopping));
        !stopping
    }
}

fn system_is_stopping() -> bool {
    let run = || -> io::Result<String> {
        let mut child = Command::new("systemctl")
            .arg("is-system-running")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let deadline = Instant::now() + Duration::from_secs(2);
        while child.try_wait()?.is_none() {
            if Instant::now() >= deadline {
                child.kill()?;
                child.wait()?;
                return Err(io::ErrorKind::TimedOut.into());
            }
            thread::sleep(Duration::from_millis(5));
        }
        let mut state = String::new();
        child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("missing output"))?
            .read_to_string(&mut state)?;
        Ok(state)
    };
    match run() {
        Ok(state) => state.trim() == "stopping",
        Err(error) => {
            tracing::warn!(%error, "could not ask whether the system is shutting down");
            false
        }
    }
}

pub(super) struct ExitEvents(OwnedFd);

impl ExitEvents {
    pub(super) fn new() -> io::Result<Self> {
        let fd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    fn register(&self, fd: &impl AsRawFd, data: u64) -> io::Result<()> {
        let mut event = libc::epoll_event {
            events: (libc::EPOLLIN | libc::EPOLLONESHOT) as u32,
            u64: data,
        };
        if unsafe {
            libc::epoll_ctl(
                self.0.as_raw_fd(),
                libc::EPOLL_CTL_ADD,
                fd.as_raw_fd(),
                &mut event,
            )
        } < 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub(super) fn watch(&self, pidfd: &OwnedFd) -> io::Result<()> {
        self.register(pidfd, 1)
    }

    pub(super) fn unwatch(&self, pidfd: &OwnedFd) {
        unsafe {
            libc::epoll_ctl(
                self.0.as_raw_fd(),
                libc::EPOLL_CTL_DEL,
                pidfd.as_raw_fd(),
                std::ptr::null_mut(),
            );
        }
    }

    fn wait(&self, retry: bool) -> io::Result<bool> {
        let mut events = [libc::epoll_event { events: 0, u64: 0 }; 64];
        loop {
            let count = unsafe {
                libc::epoll_wait(
                    self.0.as_raw_fd(),
                    events.as_mut_ptr(),
                    events.len() as i32,
                    if retry { 500 } else { -1 },
                )
            };
            if count >= 0 {
                return Ok(events[..count as usize].iter().all(|event| event.u64 != 0));
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }
}

pub struct ExitReaper {
    shutdown: UnixStream,
    worker: Option<JoinHandle<()>>,
}

impl Drop for ExitReaper {
    fn drop(&mut self) {
        let _ = self.shutdown.write_all(&[1]);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Firecracker {
    pub fn start_exit_reaper(self: &Arc<Self>) -> io::Result<ExitReaper> {
        let (shutdown, wake) = UnixStream::pair()?;
        self.exit_events.register(&wake, 0)?;
        self.finish_saves()?;
        let vmm = Arc::clone(self);
        let worker = thread::Builder::new()
            .name("pp-vmm-reaper".into())
            .spawn(move || {
                let _wake = wake;
                let mut retry = false;
                loop {
                    match vmm.exit_events.wait(retry || vmm.checks_sleep_expiry()) {
                        Ok(true) => match vmm.reap_exits() {
                            Ok(pending) => retry = pending,
                            Err(error) => {
                                tracing::error!(%error, "could not scan exited Firecracker processes");
                                retry = true;
                            }
                        },
                        Ok(false) => break,
                        Err(error) => {
                            tracing::error!(%error, "Firecracker exit monitor stopped");
                            break;
                        }
                    }
                }
            })?;
        Ok(ExitReaper {
            shutdown,
            worker: Some(worker),
        })
    }

    /// Call this as soon as the node is told to stop.
    pub fn keep_exits_for_next_start(&self) {
        self.exits.node_stops.store(true, Ordering::Release);
    }

    fn exit_is_final(&self, machine: &Machine) -> Result<bool, VmmError> {
        if machine.internal.load(Ordering::Acquire) || machine.lease_expired.load(Ordering::Acquire)
        {
            return Ok(true);
        }
        if self.exits.node_stops.load(Ordering::Acquire) {
            return Ok(false);
        }
        if !machine.retain_disk.load(Ordering::Acquire) {
            return Ok(true);
        }
        let first_seen = *self
            .exits
            .unexpected
            .lock()
            .map_err(lock_error)?
            .entry(machine.record.id)
            .or_insert_with(Instant::now);
        let settled = first_seen + EXIT_SETTLES_AFTER;
        if Instant::now() < settled {
            return Ok(false);
        }
        let system_runs = self
            .exits
            .system
            .lock()
            .map_err(lock_error)?
            .runs_since(settled);
        Ok(system_runs && !self.exits.node_stops.load(Ordering::Acquire))
    }

    fn reap_exits(&self) -> Result<bool, VmmError> {
        let machines: Vec<_> = self.machines()?.values().cloned().collect();
        self.exits
            .unexpected
            .lock()
            .map_err(lock_error)?
            .retain(|id, _| machines.iter().any(|machine| machine.record.id == *id));
        let mut retry = false;
        for machine in machines {
            match self.reap_or_expire_sleep(&machine) {
                Ok(pending) => retry |= pending,
                Err(error) => {
                    tracing::warn!(instance = %machine.record.id, %error, "could not reclaim exited Firecracker");
                    retry = true;
                }
            }
        }
        Ok(retry)
    }

    fn reap_or_expire_sleep(&self, machine: &Arc<Machine>) -> Result<bool, VmmError> {
        if machine.sleep_state().is_some() {
            return self.expire_sleep(machine);
        }
        let on_wake = self.retry_on_wake(machine);
        Ok(self.reap_exit(machine)? || on_wake)
    }

    fn reap_exit(&self, machine: &Arc<Machine>) -> Result<bool, VmmError> {
        if !machine.exited.load(Ordering::Acquire)
            && !machine.process_exited().map_err(driver_error)?
        {
            return Ok(false);
        }
        if !machine.exited.load(Ordering::Acquire) && !self.exit_is_final(machine)? {
            return Ok(true);
        }
        let _lifecycle = match machine.lifecycle.try_lock() {
            Ok(lock) => lock,
            Err(TryLockError::WouldBlock) => return Ok(true),
            Err(TryLockError::Poisoned(error)) => return Err(lock_error(error)),
        };
        if machine.sleep_state().is_some() {
            return Ok(false);
        }
        let id = {
            let machines = self.machines()?;
            let Some((&id, _)) = machines
                .iter()
                .find(|(_, current)| Arc::ptr_eq(current, machine))
            else {
                return Ok(false);
            };
            // Verify the exit after taking the lifecycle lock, and fence
            // adoption while resolving the VM's current logical ID.
            if !machine.exited.load(Ordering::Acquire) {
                if !machine.process_exited().map_err(driver_error)? {
                    return Ok(false);
                }
                machine.exited.store(true, Ordering::Release);
                machine.removing.store(true, Ordering::Release);
                if !machine.lease_expired.load(Ordering::Acquire) {
                    tracing::warn!(sandbox = %id, instance = %machine.record.id, "Firecracker exited unexpectedly");
                }
            }
            id
        };
        super::UpgradeHandoff::record_departure(
            &self.upgrade_state,
            self.boot_id,
            id,
            machine.record.id,
        )
        .map_err(driver_error)?;
        if machine.retain_disk.load(Ordering::Acquire) {
            self.retire_locked(id, machine)?;
        } else {
            self.remove_locked(id, machine, true)?;
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::firecracker::{
        Process,
        retained::hold_tests::{fixture_driver, seed_archive},
        tests::test_machine_with_process,
    };
    use std::{path::Path, sync::atomic::AtomicUsize};

    struct FakeSystem {
        stopping: Arc<AtomicBool>,
        asked: Arc<AtomicUsize>,
    }

    impl FakeSystem {
        fn that_stops(vmm: &Firecracker) -> Self {
            let fake = Self {
                stopping: Arc::new(AtomicBool::new(true)),
                asked: Arc::default(),
            };
            let (stopping, asked) = (Arc::clone(&fake.stopping), Arc::clone(&fake.asked));
            vmm.exits.system.lock().unwrap().is_stopping = Box::new(move || {
                asked.fetch_add(1, Ordering::AcqRel);
                stopping.load(Ordering::Acquire)
            });
            fake
        }

        fn asked(&self) -> usize {
            self.asked.load(Ordering::Acquire)
        }
    }

    fn hosted_vm_that_ended(vmm: &Firecracker, root: &Path) -> Uuid {
        let jail = root.join("jails").join(Uuid::new_v4().to_string());
        let process = Process::new(Command::new("sleep").arg("60").spawn().unwrap()).unwrap();
        let machine = test_machine_with_process(&jail, process);
        let id = machine.record.id;
        seed_archive(&jail, id);
        machine.retain_disk.store(true, Ordering::Release);
        machine
            .process
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .child
            .as_mut()
            .unwrap()
            .kill()
            .unwrap();
        vmm.machines().unwrap().insert(id, Arc::new(machine));
        id
    }

    fn reap_until(vmm: &Firecracker, done: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !done() {
            assert!(Instant::now() < deadline);
            vmm.reap_exits().unwrap();
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn a_cancelled_shutdown_archives_each_exit_once() {
        let root = tempfile::tempdir().unwrap();
        let vmm = fixture_driver(root.path());
        let system = FakeSystem::that_stops(&vmm);
        let archived = |id: Uuid| vmm.retained_dir.join(id.to_string()).exists();
        let disks = || vmm.retained_disk_mib.load(Ordering::Acquire);
        let before = disks();

        let held_back = hosted_vm_that_ended(&vmm, root.path());
        reap_until(&vmm, || system.asked() >= 3);
        assert!(!archived(held_back));
        assert!(vmm.machines().unwrap().contains_key(&held_back));

        system.stopping.store(false, Ordering::Release);
        let crashed = hosted_vm_that_ended(&vmm, root.path());
        reap_until(&vmm, || vmm.machines().unwrap().is_empty());
        for _ in 0..3 {
            assert!(!vmm.reap_exits().unwrap());
        }
        assert!(archived(held_back) && archived(crashed));
        assert_eq!(disks(), before + 2);
    }

    #[test]
    fn many_exits_in_a_shutdown_share_one_question() {
        let root = tempfile::tempdir().unwrap();
        let vmm = fixture_driver(root.path());
        let system = FakeSystem::that_stops(&vmm);
        for _ in 0..50 {
            hosted_vm_that_ended(&vmm, root.path());
        }
        let started = Instant::now();
        reap_until(&vmm, || system.asked() >= 3);
        assert!(system.asked() as u64 <= started.elapsed().as_secs() + 1);

        vmm.keep_exits_for_next_start();
        let asked = system.asked();
        let stopped = Instant::now();
        reap_until(&vmm, || stopped.elapsed() > 2 * ASK_SYSTEM_AFTER);
        assert_eq!(system.asked(), asked);
        assert_eq!(vmm.machines().unwrap().len(), 50);
        assert_eq!(std::fs::read_dir(&vmm.retained_dir).unwrap().count(), 0);
    }

    #[test]
    fn an_answer_from_before_an_exit_settled_does_not_count_for_it() {
        let asked = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&asked);
        let mut system = System {
            is_stopping: Box::new(move || count.fetch_add(1, Ordering::AcqRel) > 0),
            answer: None,
        };
        assert!(system.runs_since(Instant::now()));
        let settled = Instant::now();
        assert!(!system.runs_since(settled));
        thread::sleep(ASK_SYSTEM_AFTER);
        assert!(!system.runs_since(settled));
        assert_eq!(asked.load(Ordering::Acquire), 2);
    }

    #[test]
    fn pidfd_wakes_reaper_after_sigkill() {
        let events = Arc::new(ExitEvents::new().unwrap());
        let mut process = Process::new(Command::new("sleep").arg("30").spawn().unwrap()).unwrap();
        process.watch(Arc::clone(&events)).unwrap();
        process.child.as_mut().unwrap().kill().unwrap();
        assert!(events.wait(true).unwrap());
        assert!(process.wait_exit(0).unwrap());
        process.terminate().unwrap();
        assert_eq!(process.child.as_mut().unwrap().wait().unwrap().code(), None);
    }
}
