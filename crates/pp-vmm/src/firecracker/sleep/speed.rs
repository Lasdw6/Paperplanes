//! A short measurement of the sandbox disk, made while no guest waits for it.
use super::MIB;
use std::{
    fs::{File, OpenOptions},
    io,
    os::{
        fd::AsRawFd,
        unix::fs::{FileExt, OpenOptionsExt},
    },
    path::Path,
    thread,
    time::{Duration, Instant},
};

pub(super) const FILE_MIB: u64 = 64;
const STEP_TIME: Duration = Duration::from_millis(500);
const PAUSE: Duration = Duration::from_millis(40);
const PAGE: usize = 4096;

#[derive(Clone, Copy, Debug)]
pub(super) struct DiskSpeed {
    pub(super) mib_per_sec: u64,
    pub(super) iops: u64,
}

// Writes past the page cache, first in large blocks and then in single pages. A
// busy guest may share the disk, so each step writes little at a time and then
// leaves the disk alone. Only the time spent writing counts.
pub(super) fn measure(directory: &Path) -> io::Result<DiskSpeed> {
    let file = tempfile::tempfile_in(directory)?;
    if unsafe { libc::fallocate(file.as_raw_fd(), 0, 0, (FILE_MIB * MIB) as i64) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let file = OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_DIRECT)
        .open(format!("/proc/self/fd/{}", file.as_raw_fd()))?;
    Ok(DiskSpeed {
        mib_per_sec: writes_per_second(&file, 256 * 1024, 2, 4)? / 4,
        iops: writes_per_second(&file, PAGE, 8, 32)?,
    })
}

// Makes `burst` writes at a time, from `writers` threads.
fn writes_per_second(file: &File, size: usize, writers: u64, burst: u64) -> io::Result<u64> {
    let blocks = FILE_MIB * MIB / size as u64;
    let mut buffer = vec![0; size + PAGE];
    let aligned = buffer.as_ptr().align_offset(PAGE);
    for chunk in buffer.chunks_mut(16) {
        chunk.copy_from_slice(&uuid::Uuid::new_v4().as_bytes()[..chunk.len()]);
    }
    let data = &buffer[aligned..aligned + size];
    let start = Instant::now();
    let mut writing = Duration::ZERO;
    let mut written = 0;
    while start.elapsed() < STEP_TIME {
        let begun = Instant::now();
        thread::scope(|scope| {
            let writers: Vec<_> = (0..writers)
                .map(|writer| {
                    scope.spawn(move || {
                        for index in (writer..burst).step_by(writers as usize) {
                            // The odd factor visits every block once, far apart.
                            let block = (written + index) * 7919 % blocks;
                            file.write_all_at(data, block * size as u64)?;
                        }
                        Ok(())
                    })
                })
                .collect();
            writers.into_iter().try_for_each(|writer| {
                writer
                    .join()
                    .unwrap_or_else(|_| Err(io::Error::other("disk measurement panicked")))
            })
        })?;
        let took = begun.elapsed();
        writing += took;
        written += burst;
        thread::sleep(PAUSE.max(took));
    }
    let begun = Instant::now();
    file.sync_data()?;
    writing += begun.elapsed();
    Ok((written as f64 / writing.as_secs_f64().max(0.001)) as u64)
}
