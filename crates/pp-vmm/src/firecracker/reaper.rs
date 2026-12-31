use super::{Firecracker, Machine, driver_error, lock_error};
use crate::VmmError;
use std::{
    io::{self, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::net::UnixStream,
    },
    sync::{Arc, TryLockError, atomic::Ordering},
    thread::{self, JoinHandle},
};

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

    fn reap_exits(&self) -> Result<bool, VmmError> {
        let machines: Vec<_> = self.machines()?.values().cloned().collect();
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
    use crate::firecracker::Process;
    use std::process::Command;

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
