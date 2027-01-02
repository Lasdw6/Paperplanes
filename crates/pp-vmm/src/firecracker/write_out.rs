//! Writes a large file to the disk in small steps.
//!
//! A single sync can hand the kernel one write of 1 GiB or more. The write limit of
//! the sandboxes lets such a write through only as a whole, and meanwhile every
//! other sandbox waits behind it.
use super::{MIB, launch_assets::file_path};
use std::{
    fs::File,
    io,
    ops::Range,
    os::fd::AsRawFd,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::Duration,
};

/// How much is handed to the disk at once. The step before it may still be on its way.
pub(super) const STEP: u64 = 4 * MIB;

/// Saves `file` like `sync_all`. Calls `check` before each step.
pub(super) fn write_out(file: &File, check: impl Fn() -> io::Result<()>) -> io::Result<()> {
    let len = file.metadata()?.len();
    let mut last = 0..0;
    for start in (0..len).step_by(STEP as usize) {
        check()?;
        let next = start..(start + STEP).min(len);
        start_writing(file, &next)?;
        finish_writing(file, &last)?;
        last = next;
    }
    finish_writing(file, &last)?;
    check()?;
    // Nothing large is left. This adds what the ranges leave out, such as the size.
    file.sync_all()
}

/// Runs `work`, in which Firecracker fills `file`, an image that already has its size.
///
/// Firecracker sets that size once more before it writes. XFS takes this for a file
/// that was cut short, and starts to write out all of it at the next close. That would
/// be Firecracker's own, when the image is complete. So the file is closed again and
/// again meanwhile, which uses this up while there is little to write.
pub(super) fn without_flush_on_close<T>(file: &File, work: impl FnOnce() -> T) -> T {
    struct Stop<'a>(&'a AtomicBool, thread::Thread);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
            self.1.unpark();
        }
    }
    let done = AtomicBool::new(false);
    thread::scope(|scope| {
        let closer = scope.spawn(|| {
            let path = file_path(file);
            while !done.load(Ordering::Acquire) {
                // Without this the image is still right, only written in one piece.
                drop(File::open(&path));
                thread::park_timeout(Duration::from_millis(2));
            }
        });
        let _stop = Stop(&done, closer.thread().clone());
        work()
    })
}

pub(super) fn start_writing(file: &File, range: &Range<u64>) -> io::Result<()> {
    flush(file, range, libc::SYNC_FILE_RANGE_WRITE)
}

pub(super) fn finish_writing(file: &File, range: &Range<u64>) -> io::Result<()> {
    flush(
        file,
        range,
        libc::SYNC_FILE_RANGE_WAIT_BEFORE
            | libc::SYNC_FILE_RANGE_WRITE
            | libc::SYNC_FILE_RANGE_WAIT_AFTER,
    )
}

fn flush(file: &File, range: &Range<u64>, flags: libc::c_uint) -> io::Result<()> {
    // A length of zero would mean the rest of the file.
    if range.is_empty() {
        return Ok(());
    }
    // SAFETY: the descriptor stays open for this call.
    let result = unsafe {
        libc::sync_file_range(
            file.as_raw_fd(),
            range.start as i64,
            (range.end - range.start) as i64,
            flags,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, os::unix::fs::FileExt};

    #[test]
    fn it_checks_before_every_step_and_stops_at_once() {
        let file = tempfile::tempfile().unwrap();
        let steps = Cell::new(0);
        let count = || {
            steps.set(steps.get() + 1);
            Ok(())
        };
        write_out(&file, count).unwrap();
        assert_eq!(steps.take(), 1);
        file.set_len(5 * STEP + 1).unwrap();
        file.write_all_at(&[7; 5000], 3 * STEP - 100).unwrap();
        write_out(&file, count).unwrap();
        assert_eq!(steps.take(), 7);
        let error = write_out(&file, || {
            count()?;
            if steps.get() == 3 {
                return Err(io::ErrorKind::TimedOut.into());
            }
            Ok(())
        });
        assert_eq!(error.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert_eq!(steps.take(), 3);
    }
}
