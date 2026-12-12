//! Prove byte identity between two private, immutable XFS reflinks.

use std::fs::File;

#[cfg(target_os = "linux")]
pub(super) use linux::{changed_chunks, supported};

#[cfg(not(target_os = "linux"))]
pub(super) fn supported(_file: &File) -> bool {
    false
}

#[cfg(not(target_os = "linux"))]
pub(super) fn changed_chunks(_base: &File, _current: &File, _bytes: u64) -> Option<Vec<bool>> {
    None
}

#[cfg(target_os = "linux")]
mod linux {
    use super::super::CHUNK;
    use super::*;
    use std::{mem::MaybeUninit, os::fd::AsRawFd, os::unix::fs::MetadataExt};

    // Linux UAPI: linux/fs.h and linux/fiemap.h.
    const SYNC: u32 = 1;
    const LAST: u32 = 1;
    const SHARED: u32 = 0x2000;
    const REALTIME: u32 = 1;
    const PAGE_EXTENTS: usize = 256;
    const MAX_EXTENTS: usize = 65_536;

    #[repr(C)]
    struct FsXattr {
        flags: u32,
        extent_size: u32,
        extents: u32,
        project: u32,
        cow_extent_size: u32,
        padding: [u8; 8],
    }

    #[repr(C)]
    struct Header {
        start: u64,
        length: u64,
        flags: u32,
        mapped: u32,
        capacity: u32,
        reserved: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct FiemapExtent {
        logical: u64,
        physical: u64,
        length: u64,
        reserved64: [u64; 2],
        flags: u32,
        reserved: [u32; 3],
    }

    #[repr(C)]
    struct Fiemap {
        header: Header,
        extents: [FiemapExtent; PAGE_EXTENTS],
    }

    pub(in super::super) fn supported(file: &File) -> bool {
        let fd = file.as_raw_fd();
        let mut stat = MaybeUninit::<libc::statfs>::uninit();
        if unsafe { libc::fstatfs(fd, stat.as_mut_ptr()) } != 0 {
            return false;
        }
        // glibc and musl use different signedness for f_type.
        if i128::from(unsafe { stat.assume_init() }.f_type) != i128::from(libc::XFS_SUPER_MAGIC) {
            return false;
        }
        let mut attr = MaybeUninit::<FsXattr>::zeroed();
        let request = libc::_IOR::<FsXattr>(u32::from(b'X'), 31);
        // Realtime inodes may use a separate device with the same addresses.
        unsafe {
            libc::ioctl(fd, request, attr.as_mut_ptr()) == 0
                && attr.assume_init().flags & REALTIME == 0
        }
    }

    struct Extent {
        start: u64,
        end: u64,
        shared_physical: Option<u64>,
    }

    fn map(file: &File, bytes: u64) -> Option<Vec<Extent>> {
        let mut extents = Vec::new();
        let mut end = 0;
        while end < bytes {
            let mut page = Fiemap {
                header: Header {
                    start: end,
                    length: bytes - end,
                    flags: SYNC,
                    mapped: 0,
                    capacity: PAGE_EXTENTS as u32,
                    reserved: 0,
                },
                extents: [FiemapExtent::default(); PAGE_EXTENTS],
            };
            let request = libc::_IOWR::<Header>(u32::from(b'f'), 11);
            if unsafe { libc::ioctl(file.as_raw_fd(), request, &mut page) } != 0 {
                return None;
            }
            let batch = page.extents.get(..page.header.mapped as usize)?;
            if batch.is_empty() {
                break;
            }
            if extents.len() + batch.len() > MAX_EXTENTS {
                return None;
            }
            for raw in batch {
                if raw.logical < end || raw.logical >= bytes || raw.length == 0 {
                    return None;
                }
                end = raw.logical.checked_add(raw.length)?.min(bytes);
                let shared_physical = (raw.flags & !LAST == SHARED
                    && raw.physical != 0
                    && raw.physical.checked_add(raw.length).is_some())
                .then_some(raw.physical);
                extents.push(Extent {
                    start: raw.logical,
                    end,
                    shared_physical,
                });
            }
            if batch.last()?.flags & LAST != 0 {
                break;
            }
        }
        Some(extents)
    }

    pub(in super::super) fn changed_chunks(
        base: &File,
        current: &File,
        bytes: u64,
    ) -> Option<Vec<bool>> {
        let previous = base.metadata().ok()?;
        let next = current.metadata().ok()?;
        if previous.dev() != next.dev()
            || previous.len() != bytes
            || next.len() != bytes
            || !supported(base)
            || !supported(current)
        {
            return None;
        }
        let previous = map(base, bytes)?;
        let next = map(current, bytes)?;
        Some(diff(&previous, &next, bytes))
    }

    fn diff(base: &[Extent], current: &[Extent], bytes: u64) -> Vec<bool> {
        let mut changed = vec![false; bytes.div_ceil(CHUNK) as usize];
        let mut base = base.iter().peekable();
        let mut current = current.iter().peekable();
        let mut offset = 0;
        while offset < bytes {
            // Walk the union of extent boundaries. Holes on both sides and
            // matching, normal shared physical ranges prove equality.
            let range = |extent: Option<&&Extent>| match extent {
                Some(extent) if extent.start <= offset => (
                    extent.end,
                    false,
                    extent
                        .shared_physical
                        .map(|start| start + (offset - extent.start)),
                ),
                Some(extent) => (extent.start, true, None),
                None => (bytes, true, None),
            };
            let (base_end, base_hole, base_physical) = range(base.peek());
            let (next_end, next_hole, next_physical) = range(current.peek());
            let end = base_end.min(next_end);
            let same_hole = base_hole && next_hole;
            let same_shared = base_physical.is_some() && base_physical == next_physical;
            if !same_hole && !same_shared {
                changed[(offset / CHUNK) as usize..end.div_ceil(CHUNK) as usize].fill(true);
            }
            if base.peek().is_some_and(|extent| extent.end == end) {
                base.next();
            }
            if current.peek().is_some_and(|extent| extent.end == end) {
                current.next();
            }
            offset = end;
        }
        changed
    }
}
