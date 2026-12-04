use super::Process;
use crate::CreateCheck;
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    os::{fd::FromRawFd, unix::process::CommandExt},
    process::{Command, Stdio},
    time::Duration,
};

const CHECK_INTERVAL: Duration = Duration::from_millis(25);

pub(super) fn run(command: &mut Command, check: CreateCheck<'_>) -> io::Result<()> {
    check.check().map_err(io::Error::other)?;
    let fd =
        unsafe { libc::memfd_create(c"paperplanes-storage-stderr".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut stderr = unsafe { File::from_raw_fd(fd) };
    let parent = std::process::id();
    // Prevent a detached helper from continuing to write if the node dies.
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::getppid() as u32 != parent {
                return Err(io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        });
    }
    let mut process = Process::new(
        command
            .process_group(0)
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(stderr.try_clone()?)
            .spawn()?,
    )?;
    let result = (|| -> io::Result<()> {
        loop {
            let wait = check.io_timeout(CHECK_INTERVAL)?;
            if process.wait_exit(wait.as_millis().max(1) as i32)? {
                return Ok(());
            }
        }
    })();
    let child = process.child.as_mut().expect("spawned storage helper");
    if result.is_err() {
        // The child is still unreaped, so the kernel cannot recycle its PID.
        // Kill the group in case a storage helper launched another process.
        unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL) };
    }
    let status = child.wait()?;
    result?;
    check.check().map_err(io::Error::other)?;
    if status.success() {
        return Ok(());
    }
    stderr.seek(SeekFrom::Start(0))?;
    let mut details = Vec::new();
    stderr.take(4096).read_to_end(&mut details)?;
    let details = String::from_utf8_lossy(&details);
    if details.contains("No space left on device") {
        return Err(io::Error::from_raw_os_error(libc::ENOSPC));
    }
    Err(io::Error::other(format!(
        "{} failed ({status}): {}",
        command.get_program().to_string_lossy(),
        details.trim()
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::create_clock_us;
    use std::{
        fs,
        sync::atomic::{AtomicBool, Ordering},
        thread,
        time::Instant,
    };

    #[test]
    fn cancellation_reaps_a_helper_that_wrote_partial_output() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("partial");
        let cancelled = AtomicBool::new(false);
        thread::scope(|scope| {
            let worker = scope.spawn(|| {
                run(
                    Command::new("sh")
                        .args(["-c", "printf '%s' \"$$\" > \"$1\"; exec sleep 30", "sh"])
                        .arg(&marker),
                    CreateCheck::new(&cancelled, create_clock_us() + 5_000_000),
                )
            });
            let started = Instant::now();
            let pid = loop {
                if let Ok(pid) = fs::read_to_string(&marker)
                    && let Ok(pid) = pid.parse::<libc::pid_t>()
                {
                    break pid;
                }
                assert!(started.elapsed() < Duration::from_secs(2));
                thread::sleep(Duration::from_millis(5));
            };
            cancelled.store(true, Ordering::Release);
            assert!(
                worker
                    .join()
                    .unwrap()
                    .unwrap_err()
                    .to_string()
                    .contains("cancelled")
            );
            assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
            assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
            assert!(started.elapsed() < Duration::from_secs(2));
        });
    }

    #[test]
    fn staging_deadline_bounds_a_slow_helper() {
        let cancelled = AtomicBool::new(false);
        let started = Instant::now();
        let error = run(
            Command::new("sleep").arg("30"),
            CreateCheck::new(&cancelled, create_clock_us() + 60_000),
        )
        .unwrap_err();
        assert!(error.to_string().contains("deadline expired"));
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn failed_allocation_preserves_capacity_error() {
        let error = run(
            Command::new("sh").args(["-c", "echo 'No space left on device' >&2; exit 1"]),
            CreateCheck::default(),
        )
        .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ENOSPC));
    }
}
