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
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant},
};

pub(super) const FILE_MIB: u64 = 64;
const STEP_TIME: Duration = Duration::from_millis(250);
const PAGE: usize = 4096;

#[derive(Clone, Copy, Debug)]
pub(super) struct DiskSpeed {
    pub(super) mib_per_sec: u64,
    pub(super) iops: u64,
}

// Writes past the page cache, first in large blocks and then in single pages.
// Each step starts no write after a quarter of a second. Few writes wait at the
// same time, so that another guest's write is not stuck behind many of them.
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
        mib_per_sec: writes_per_second(&file, 256 * 1024, 2)?,
        iops: writes_per_second(&file, PAGE, 8)?,
    })
}

fn writes_per_second(file: &File, size: usize, writers: usize) -> io::Result<u64> {
    let blocks = FILE_MIB * MIB / size as u64;
    let next = AtomicU64::new(0);
    let start = Instant::now();
    thread::scope(|scope| {
        let writers: Vec<_> = (0..writers)
            .map(|_| {
                scope.spawn(|| {
                    let mut buffer = vec![0; size + PAGE];
                    let aligned = buffer.as_ptr().align_offset(PAGE);
                    let data = &mut buffer[aligned..aligned + size];
                    for chunk in data.chunks_mut(16) {
                        chunk.copy_from_slice(uuid::Uuid::new_v4().as_bytes());
                    }
                    while start.elapsed() < STEP_TIME {
                        // The odd factor visits every block once, far apart.
                        let block = next.fetch_add(1, Ordering::Relaxed) * 7919 % blocks;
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
    file.sync_data()?;
    let millis = start.elapsed().as_millis().max(1) as u64;
    Ok(next.into_inner() * 1000 / millis)
}
