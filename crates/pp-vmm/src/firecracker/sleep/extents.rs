use sha2::{Digest, Sha256};
use std::fs::File;
use std::io;
use std::ops::Range;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;

const BLOCK: usize = 4096;
pub(super) const BUFFER: usize = 256 * 1024;
const EXTENTS: usize = 64;
/// The smallest average piece in which a repeat sleep may store its image.
pub(super) const PIECE: u64 = 64 * 1024;
const FIRST_SYNC: u64 = 4 * 1024 * 1024;
const SYNC_EVERY: u64 = 8 * 1024 * 1024;

// Linux's FIEMAP ABI. Unlike SEEK_DATA, this reports allocated but unwritten
// blocks and does not depend on whether the page cache holds those blocks.
#[repr(C)]
#[derive(Default)]
struct Extent {
    logical: u64,
    physical: u64,
    length: u64,
    reserved64: [u64; 2],
    flags: u32,
    reserved: [u32; 3],
}

#[repr(C)]
struct Fiemap {
    start: u64,
    length: u64,
    flags: u32,
    mapped: u32,
    capacity: u32,
    reserved: u32,
    extents: [Extent; EXTENTS],
}

impl Fiemap {
    fn at(file: &File, start: u64) -> io::Result<Self> {
        const SYNC: u32 = 1;
        const GET_EXTENTS: libc::Ioctl = libc::_IOWR::<[u64; 4]>(b'f' as u32, 11);
        let mut map = Self {
            start,
            length: u64::MAX - start,
            flags: if start == 0 { SYNC } else { 0 },
            mapped: 0,
            capacity: EXTENTS as u32,
            reserved: 0,
            extents: std::array::from_fn(|_| Extent::default()),
        };
        // SAFETY: FIEMAP describes the array immediately after its 32-byte
        // header. The declared capacity is the length of that writable array.
        let result = unsafe { libc::ioctl(file.as_raw_fd(), GET_EXTENTS, &mut map) };
        if result == -1 {
            return Err(io::Error::last_os_error());
        }
        if map.mapped > map.capacity {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(map)
    }

    // Visits each extent as the filesystem stores it, with its flags.
    fn each<E>(
        file: &File,
        len: u64,
        first: Self,
        map_error: &impl Fn(io::Error) -> E,
        mut visit: impl FnMut(Range<u64>, u32) -> Result<(), E>,
    ) -> Result<(), E> {
        const LAST: u32 = 1;
        let mut batch = first;
        let mut offset = 0;
        loop {
            for extent in &batch.extents[..batch.mapped as usize] {
                if extent.logical >= len {
                    break;
                }
                let end = extent
                    .logical
                    .checked_add(extent.length)
                    .filter(|end| *end > extent.logical && extent.logical >= offset)
                    .ok_or_else(|| map_error(io::ErrorKind::InvalidData.into()))?
                    .min(len);
                offset = end;
                visit(extent.logical..end, extent.flags)?;
            }
            if offset >= len
                || batch.mapped == 0
                || batch.extents[batch.mapped as usize - 1].flags & LAST != 0
            {
                return Ok(());
            }
            // A batch can include speculative allocation past EOF.
            if batch.extents[batch.mapped as usize - 1].logical >= len {
                return Ok(());
            }
            batch = Self::at(file, offset).map_err(map_error)?;
        }
    }

    // Visits data ranges, joining those that follow each other in the file.
    fn walk<E>(
        file: &File,
        len: u64,
        first: Self,
        map_error: &impl Fn(io::Error) -> E,
        mut visit: impl FnMut(Range<u64>) -> Result<(), E>,
    ) -> Result<Written, E> {
        const UNWRITTEN: u32 = 0x800;
        let mut written = Written::default();
        let mut merged: Option<Range<u64>> = None;
        Self::each(file, len, first, map_error, |range, flags| {
            if flags & UNWRITTEN == 0 {
                written.bytes += range.end - range.start;
                if flags & SHARED == 0 {
                    written.unshared += range.end - range.start;
                    written.unshared_pieces += 1;
                }
            }
            if let Some(previous) = &mut merged
                && previous.end == range.start
            {
                previous.end = range.end;
            } else if let Some(previous) = merged.replace(range) {
                visit(previous)?;
            }
            Ok(())
        })?;
        if let Some(last) = merged {
            visit(last)?;
        }
        Ok(written)
    }
}

const SHARED: u32 = 0x2000;

#[derive(Default)]
struct Written {
    bytes: u64,
    unshared: u64,
    unshared_pieces: u64,
}

#[repr(C)]
#[derive(Default)]
struct Attributes {
    flags: u32,
    extent_size: u32,
    extents: u32,
    project: u32,
    cow_extent_size: u32,
    padding: [u8; 8],
}

/// Copy only the blocks that a write into a reflink copy changes. XFS otherwise
/// sets aside 128 KiB for each one and counts it as stored for up to 30 minutes.
/// Other filesystems have no such setting.
pub(super) fn copy_single_blocks(file: &File) -> io::Result<()> {
    const GET: libc::Ioctl = libc::_IOR::<Attributes>(b'X' as u32, 31);
    const SET: libc::Ioctl = libc::_IOW::<Attributes>(b'X' as u32, 32);
    const COW_EXTENT_SIZE: u32 = 0x10000;
    let mut attributes = Attributes::default();
    // SAFETY: both requests use this structure, which matches struct fsxattr.
    if unsafe { libc::ioctl(file.as_raw_fd(), GET, &mut attributes) } == -1 {
        return Err(io::Error::last_os_error());
    }
    attributes.flags |= COW_EXTENT_SIZE;
    attributes.cow_extent_size = BLOCK as u32;
    if unsafe { libc::ioctl(file.as_raw_fd(), SET, &attributes) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Bytes stored in blocks that belong to this file alone, and in how many
/// pieces. For a new reflink copy, that is what was written into it. None means
/// the filesystem cannot tell.
pub(super) fn unshared_bytes(file: &File) -> io::Result<Option<(u64, u64)>> {
    let first = match Fiemap::at(file, 0) {
        Ok(first) => first,
        Err(error) if unsupported(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    let written = Fiemap::walk(file, u64::MAX, first, &std::convert::identity, |_| Ok(()))?;
    Ok(Some((written.unshared, written.unshared_pieces)))
}

/// How many pieces the filesystem stores this file in.
pub(super) fn pieces(file: &File) -> io::Result<u64> {
    let mut pieces = 0;
    let first = Fiemap::at(file, 0)?;
    Fiemap::each(file, u64::MAX, first, &std::convert::identity, |_, _| {
        pieces += 1;
        Ok(())
    })?;
    Ok(pieces)
}

/// Every range of a reflink copy, holes included, that no longer shares its
/// blocks with another file. A filesystem that cannot tell reports all of it.
pub(super) fn unshared_ranges(file: &File, len: u64) -> io::Result<Vec<Range<u64>>> {
    let first = match Fiemap::at(file, 0) {
        Ok(first) => first,
        Err(error) if unsupported(&error) => return Ok(vec![Range { start: 0, end: len }]),
        Err(error) => return Err(error),
    };
    let mut ranges = Vec::new();
    let mut offset = 0;
    Fiemap::each(file, len, first, &std::convert::identity, |range, flags| {
        if flags & SHARED != 0 {
            if range.start > offset {
                ranges.push(offset..range.start);
            }
            offset = range.end;
        }
        Ok(())
    })?;
    if offset < len {
        ranges.push(offset..len);
    }
    Ok(ranges)
}

// How part of a file is stored.
#[derive(Default)]
struct Layout {
    pieces: u64,
    bytes: u64,
    // Each `PIECE` block that is stored in several pieces, and in how many.
    split: Vec<(u64, u64)>,
}

fn layout<E>(
    file: &File,
    part: Range<u64>,
    first: Fiemap,
    map_error: &impl Fn(io::Error) -> E,
) -> Result<Layout, E> {
    let mut layout = Layout::default();
    let split = &mut layout.split;
    Fiemap::each(file, part.end, first, map_error, |range, _| {
        let start = range.start.max(part.start);
        if start >= range.end {
            return Ok(());
        }
        layout.pieces += 1;
        layout.bytes += range.end - start;
        let (from, to) = (start / PIECE, (range.end - 1) / PIECE);
        for block in std::iter::once(from).chain((to != from).then_some(to)) {
            match split.last_mut() {
                Some((last, pieces)) if *last == block => *pieces += 1,
                Some(last) if last.1 == 1 => *last = (block, 1),
                _ => split.push((block, 1)),
            }
        }
        Ok(())
    })?;
    split.pop_if(|last| last.1 == 1);
    Ok(layout)
}

/// Rewrites each `PIECE` of the file that is stored in several pieces, unless the
/// pieces are large enough on average. Free space can be so broken up that a
/// rewritten block is stored in several pieces again. It then leaves out blocks
/// that already have as few. It stops early, with the same contents, when
/// `out_of_time` says so for the bytes written so far. Returns the bytes written.
pub(super) fn join_pieces<E>(
    file: &File,
    len: u64,
    out_of_time: &impl Fn(u64) -> bool,
    check: &impl Fn() -> Result<(), E>,
    map_error: &impl Fn(io::Error) -> E,
) -> Result<u64, E> {
    let first = match Fiemap::at(file, 0) {
        Ok(first) => first,
        Err(error) if unsupported(&error) => return Ok(0),
        Err(error) => return Err(map_error(error)),
    };
    let Layout {
        pieces,
        bytes,
        split,
    } = layout(file, 0..len, first, map_error)?;
    if pieces * PIECE <= bytes {
        return Ok(0);
    }
    let mut buffer = vec![0; BUFFER];
    let (mut written, mut next_sync) = (0, FIRST_SYNC);
    // Blocks rewritten since the last sync, and in how many pieces such a block
    // ends up.
    let (mut rewritten, mut expected) = (Vec::new(), 1);
    let mut rest = &split[..];
    while let Some(&(block, pieces)) = rest.first() {
        if pieces <= expected {
            rest = &rest[1..];
            continue;
        }
        check()?;
        if out_of_time(written) {
            break;
        }
        let count = (block..)
            .zip(rest)
            .take(BUFFER / PIECE as usize)
            .take_while(|(next, (block, pieces))| next == block && *pieces > expected)
            .count();
        rest = &rest[count..];
        let start = block * PIECE;
        let end = (start + count as u64 * PIECE).min(len);
        let data = &mut buffer[..(end - start) as usize];
        file.read_exact_at(data, start).map_err(map_error)?;
        // Overwriting blocks in place would keep the pieces apart.
        if !punch(file, start, end).map_err(map_error)? {
            return Ok(written);
        }
        for (index, piece) in data.chunks(PIECE as usize).enumerate() {
            if piece.iter().any(|byte| *byte != 0) {
                file.write_all_at(piece, start + index as u64 * PIECE)
                    .map_err(map_error)?;
                written += piece.len() as u64;
                rewritten.push(block + index as u64);
            }
        }
        // A request that cancels the sleep waits for one sync at most.
        if written >= next_sync {
            file.sync_data().map_err(map_error)?;
            next_sync = written + SYNC_EVERY;
            expected = average_pieces(file, len, &rewritten, map_error)?;
            rewritten.clear();
        }
    }
    file.sync_all().map_err(map_error)?;
    Ok(written)
}

// In how many pieces these blocks are stored, on average and rounded.
fn average_pieces<E>(
    file: &File,
    len: u64,
    blocks: &[u64],
    map_error: &impl Fn(io::Error) -> E,
) -> Result<u64, E> {
    let (Some(first), Some(last)) = (blocks.first(), blocks.last()) else {
        return Ok(1);
    };
    let part = first * PIECE..((last + 1) * PIECE).min(len);
    let start = Fiemap::at(file, part.start).map_err(map_error)?;
    let extra: u64 = layout(file, part, start, map_error)?
        .split
        .iter()
        .filter(|(block, _)| blocks.binary_search(block).is_ok())
        .map(|(_, pieces)| pieces - 1)
        .sum();
    let count = blocks.len() as u64;
    Ok(1 + (2 * extra + count) / (2 * count))
}

// Deallocates a block-aligned range. False means the filesystem cannot.
fn punch(file: &File, start: u64, end: u64) -> io::Result<bool> {
    // SAFETY: the descriptor stays open for this call. KEEP_SIZE preserves the
    // mmap layout.
    let result = unsafe {
        libc::fallocate(
            file.as_raw_fd(),
            libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
            start as libc::off_t,
            (end - start) as libc::off_t,
        )
    };
    if result == 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    if unsupported(&error) {
        Ok(false)
    } else {
        Err(error)
    }
}

fn unsupported(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::EOPNOTSUPP | libc::ENOTTY | libc::ENOSYS)
    )
}

/// Deallocates runs of zero blocks that are at least `shortest` bytes long.
pub(super) fn remove_zero_blocks<E>(
    file: &File,
    len: u64,
    shortest: u64,
    out_of_time: &impl Fn() -> bool,
    check: &impl Fn() -> Result<(), E>,
    map_error: &impl Fn(io::Error) -> E,
) -> Result<Option<u64>, E> {
    let first = match Fiemap::at(file, 0) {
        Ok(first) => first,
        // The logical file remains a valid format-1 snapshot on filesystems
        // that cannot report physical allocation.
        Err(error) if unsupported(&error) => return Ok(None),
        Err(error) => return Err(map_error(error)),
    };
    let mut buffer = vec![0; BUFFER];
    let mut can_punch = true;
    let written = Fiemap::walk(file, len, first, map_error, |range| {
        if !can_punch {
            return Ok(());
        }
        let mut offset = range.start.next_multiple_of(BLOCK as u64);
        let end = range.end / BLOCK as u64 * BLOCK as u64;
        let mut zero_start = None;
        let punch = |start, end| -> Result<bool, E> {
            if end - start < shortest {
                return Ok(true);
            }
            check()?;
            punch(file, start, end).map_err(map_error)
        };
        while offset < end {
            check()?;
            // Allocated zeroes are valid too, so stopping early is safe.
            if out_of_time() {
                can_punch = false;
                return Ok(());
            }
            let size = (end - offset).min(buffer.len() as u64) as usize;
            file.read_exact_at(&mut buffer[..size], offset)
                .map_err(map_error)?;
            for block in buffer[..size].as_chunks::<BLOCK>().0 {
                if *block == [0; BLOCK] {
                    zero_start.get_or_insert(offset);
                } else if let Some(start) = zero_start.take()
                    && !punch(start, offset)?
                {
                    can_punch = false;
                    return Ok(());
                }
                offset += BLOCK as u64;
            }
        }
        if let Some(start) = zero_start {
            can_punch = punch(start, offset)?;
        }
        Ok(())
    })?;
    file.sync_all().map_err(map_error)?;
    Ok(Some(written.bytes))
}

pub(super) fn digest<E>(
    file: &File,
    check: &impl Fn() -> Result<(), E>,
    map_error: &impl Fn(io::Error) -> E,
) -> Result<(String, u64), E> {
    digest_visiting(file, &mut |_| check(), &mut |_, _| Ok(()), map_error)
}

/// Receives an offset and the data there.
type Visit<'a, E> = dyn FnMut(u64, &[u8]) -> Result<(), E> + 'a;

/// The same digest. It also hands over the data that it covers, in order, and says
/// before each read how much it will read.
pub(super) fn digest_visiting<E>(
    file: &File,
    before: &mut dyn FnMut(usize) -> Result<(), E>,
    visit: &mut Visit<'_, E>,
    map_error: &impl Fn(io::Error) -> E,
) -> Result<(String, u64), E> {
    let len = file.metadata().map_err(map_error)?.len();
    let first = Fiemap::at(file, 0).map_err(map_error)?;
    let mut hash = Sha256::new();
    hash.update(b"paperplanes sleep memory extents v2\0");
    hash.update(len.to_le_bytes());
    let mut bytes_read = 0;
    let mut buffer = vec![0; BUFFER];
    Fiemap::walk(file, len, first, map_error, |range| {
        let length = range.end - range.start;
        hash.update(range.start.to_le_bytes());
        hash.update(length.to_le_bytes());
        bytes_read += length;
        let mut offset = range.start;
        while offset < range.end {
            let size = (range.end - offset).min(buffer.len() as u64) as usize;
            before(size)?;
            file.read_exact_at(&mut buffer[..size], offset)
                .map_err(map_error)?;
            hash.update(&buffer[..size]);
            visit(offset, &buffer[..size])?;
            offset += size as u64;
        }
        Ok(())
    })?;
    Ok((format!("{:x}", hash.finalize()), bytes_read))
}

#[cfg(test)]
mod tests {
    use super::*;

    // The default temporary directory can be tmpfs, which has no extents.
    fn disk_file() -> File {
        let test_binary = std::env::current_exe().unwrap();
        tempfile::tempfile_in(test_binary.parent().unwrap()).unwrap()
    }

    fn digest_file(file: &File) -> (String, u64) {
        digest(file, &|| Ok(()), &std::convert::identity).unwrap()
    }

    #[test]
    fn joined_pieces_keep_their_bytes_and_stay_few() {
        let file = disk_file();
        let len = 64 * PIECE;
        file.set_len(len).unwrap();
        let mut expected = vec![0; len as usize];
        // Every other block, except in one empty piece.
        for (i, block) in expected.as_chunks_mut::<BLOCK>().0.iter_mut().enumerate() {
            if i % 2 == 1 && i / 16 != 5 {
                block.fill(i as u8 | 1);
                file.write_all_at(block, (i * BLOCK) as u64).unwrap();
            }
        }
        file.sync_all().unwrap();
        assert_eq!(pieces(&file).unwrap(), 63 * 8);
        let stopped = join_pieces(&file, len, &|_| false, &|| Err(42), &|error| {
            panic!("{error}")
        });
        assert_eq!(stopped, Err(42));
        let join =
            || join_pieces(&file, len, &|_| false, &|| Ok(()), &std::convert::identity).unwrap();
        let split = pieces(&file).unwrap();
        let none = join_pieces(&file, len, &|_| true, &|| Ok(()), &std::convert::identity);
        assert_eq!((none.unwrap(), pieces(&file).unwrap()), (0, split));
        assert_eq!(join(), 63 * PIECE);
        assert!(pieces(&file).unwrap() <= 63);
        assert_eq!(join(), 0);
        let mut actual = vec![1; len as usize];
        file.read_exact_at(&mut actual, 0).unwrap();
        assert!(actual == expected);
        // Short zero runs would split it again, so a repeat sleep keeps them.
        let remove = |shortest| {
            let ok = || Ok(());
            remove_zero_blocks(
                &file,
                len,
                shortest,
                &|| false,
                &ok,
                &std::convert::identity,
            )
            .unwrap();
            pieces(&file).unwrap()
        };
        assert!(remove(PIECE) <= 63);
        assert!(remove(BLOCK as u64) > 63);
    }

    #[test]
    fn holes_preserve_bytes_and_the_digest_reads_only_data() {
        let file = disk_file();
        let len = 4 * BUFFER;
        file.set_len(len as u64).unwrap();
        let mut expected = vec![0; len];
        // More than one FIEMAP batch after punching. Include leading,
        // interior and trailing holes and zero runs across read buffers.
        for (i, block) in expected.as_chunks_mut::<BLOCK>().0.iter_mut().enumerate() {
            if i < 145 && i % 2 == 1 {
                for (j, byte) in block.iter_mut().enumerate() {
                    *byte = (73 * i + 127 * j) as u8;
                }
            }
        }
        file.write_all_at(&expected, 0).unwrap();
        assert_eq!(
            remove_zero_blocks(
                &file,
                len as u64,
                BLOCK as u64,
                &|| false,
                &|| Ok(()),
                &std::convert::identity
            )
            .unwrap(),
            Some(len as u64)
        );
        let (_, bytes_read) = digest_file(&file);
        assert_eq!(bytes_read, 72 * BLOCK as u64);
        let mut actual = vec![1; len];
        file.read_exact_at(&mut actual, 0).unwrap();
        assert_eq!(actual, expected);
    }

    #[test]
    fn allocation_content_and_length_are_all_covered() {
        let file = disk_file();
        file.set_len(3 * BLOCK as u64).unwrap();
        file.write_all_at(&[0; BLOCK], 0).unwrap();
        file.write_all_at(&[11; BLOCK], BLOCK as u64).unwrap();
        let (original, bytes_read) = digest_file(&file);
        assert_eq!(bytes_read, 2 * BLOCK as u64);

        // Changing a hole to allocated zeros changes the digest even
        // though the logical byte stream is identical.
        file.write_all_at(&[0; BLOCK], 2 * BLOCK as u64).unwrap();
        assert_ne!(digest_file(&file).0, original);
        remove_zero_blocks(
            &file,
            3 * BLOCK as u64,
            BLOCK as u64,
            &|| false,
            &|| Ok(()),
            &std::convert::identity,
        )
        .unwrap();
        let (sparse, bytes_read) = digest_file(&file);
        assert_ne!(sparse, original);
        assert_eq!(bytes_read, BLOCK as u64);

        file.write_all_at(&[77; 1], BLOCK as u64 + 42).unwrap();
        assert_ne!(digest_file(&file).0, sparse);
        file.write_all_at(&[11; 1], BLOCK as u64 + 42).unwrap();
        assert_eq!(digest_file(&file).0, sparse);
        file.set_len(2 * BLOCK as u64).unwrap();
        assert_ne!(digest_file(&file).0, sparse);
    }

    #[test]
    fn an_all_zero_image_keeps_its_logical_length_but_reads_no_memory() {
        let file = disk_file();
        let len = 2 * BUFFER;
        file.write_all_at(&vec![0; len], 0).unwrap();
        remove_zero_blocks(
            &file,
            len as u64,
            BLOCK as u64,
            &|| false,
            &|| Ok(()),
            &std::convert::identity,
        )
        .unwrap();
        assert_eq!(file.metadata().unwrap().len(), len as u64);
        assert_eq!(digest_file(&file).1, 0);
    }

    #[test]
    fn the_digest_covers_where_the_data_is() {
        let digest_at = |block: usize| {
            let file = disk_file();
            file.set_len(4 * BLOCK as u64).unwrap();
            file.write_all_at(&[7; BLOCK], (block * BLOCK) as u64)
                .unwrap();
            digest_file(&file)
        };
        let (first, first_bytes) = digest_at(1);
        let (moved, moved_bytes) = digest_at(2);
        assert_eq!(first_bytes, BLOCK as u64);
        assert_eq!(moved_bytes, BLOCK as u64);
        assert_ne!(first, moved);
        assert_eq!(first, digest_at(1).0);
    }

    #[test]
    fn extents_are_read_after_delayed_allocation_settles() {
        const UNKNOWN_OR_DELAYED: u32 = 2 | 4;
        let file = disk_file();
        file.write_all_at(&vec![9; BUFFER], 0).unwrap();
        let map = Fiemap::at(&file, 0).unwrap();
        assert!(map.mapped > 0);
        for extent in &map.extents[..map.mapped as usize] {
            assert_eq!(extent.flags & UNKNOWN_OR_DELAYED, 0);
        }
    }

    #[test]
    fn running_out_of_time_keeps_a_valid_partly_sparse_image() {
        let file = disk_file();
        let len = 4 * BUFFER;
        file.write_all_at(&vec![0; len], 0).unwrap();
        file.write_all_at(&[5; BLOCK], BLOCK as u64).unwrap();
        file.write_all_at(&[6; BLOCK], (len - BLOCK) as u64)
            .unwrap();
        let mut expected = vec![0; len];
        file.read_exact_at(&mut expected, 0).unwrap();
        let scans = std::cell::Cell::new(0);
        let out_of_time = || {
            scans.set(scans.get() + 1);
            scans.get() > 1
        };
        remove_zero_blocks(
            &file,
            len as u64,
            BLOCK as u64,
            &out_of_time,
            &|| Ok(()),
            &std::convert::identity,
        )
        .unwrap();
        let mut actual = vec![1; len];
        file.read_exact_at(&mut actual, 0).unwrap();
        assert_eq!(actual, expected);
        let (first, bytes_read) = digest_file(&file);
        assert!(bytes_read > 3 * BUFFER as u64 && bytes_read < len as u64);
        assert_eq!(digest_file(&file).0, first);
    }

    #[test]
    #[ignore = "requires an empty XFS volume of its own"]
    fn a_rewrite_stops_when_free_space_is_in_small_pieces() {
        let dir = std::path::PathBuf::from(std::env::var("PP_WARM_POOL_TEST_DIR").unwrap());
        let new = || tempfile::tempfile_in(dir.join("s")).unwrap();
        let len = 64_u64 << 20;
        let base = new();
        base.write_all_at(&vec![1; len as usize], 0).unwrap();
        base.sync_all().unwrap();
        let mut files: Vec<File> = (0..20).map(|_| new()).collect();
        // Take all free space, then give back every other block of a large part.
        let allocate = |file: &File, mode, at: u64, len: u64| {
            // SAFETY: the descriptor is open for writing.
            unsafe { libc::fallocate(file.as_raw_fd(), mode, at as i64, len as i64) == 0 }
        };
        let (mut full, mut step) = (Vec::new(), 1_u64 << 30);
        while step >= BLOCK as u64 {
            let file = files.pop().unwrap();
            let mut at = 0;
            while allocate(&file, 0, at, step) {
                at += step;
            }
            full.push(file);
            step /= 4;
        }
        for hole in 0..60_000 {
            let mode = libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE;
            assert!(allocate(&full[0], mode, hole * 8192, 4096));
        }
        full[0].sync_all().unwrap();
        // The first copies use up what larger areas are left. Old copies stay.
        let mut copies = vec![base];
        let mut stopped = 0;
        for value in 2..8 {
            let image = files.pop().unwrap();
            copy_single_blocks(&image).unwrap();
            assert!(crate::firecracker::host::reflink(copies.last().unwrap(), &image).unwrap());
            let blocks = (u64::from(value)..len / BLOCK as u64).step_by(11);
            for block in blocks.clone() {
                image
                    .write_all_at(&[value; BLOCK], block * BLOCK as u64)
                    .unwrap();
            }
            image.sync_all().unwrap();
            let before = pieces(&image).unwrap();
            let ok = || Ok(());
            let written =
                join_pieces(&image, len, &|_| false, &ok, &std::convert::identity).unwrap();
            let after = pieces(&image).unwrap();
            eprintln!("copy={value} before={before} after={after} written={written}");
            // The last blocks before it stops can still add some pieces.
            assert!(
                after < before + SYNC_EVERY / BLOCK as u64,
                "{before} {after}"
            );
            stopped += u32::from(written < len);
            for block in blocks {
                let mut data = [0; BLOCK];
                image
                    .read_exact_at(&mut data, block * BLOCK as u64)
                    .unwrap();
                assert_eq!(data, [value; BLOCK]);
            }
            copies.push(image);
        }
        assert!(stopped > 2, "{stopped}");
    }

    #[test]
    #[ignore = "requires an XFS filesystem in a test fixture"]
    fn a_rewrite_reaches_dense_changes_behind_isolated_ones() {
        let dir = std::path::PathBuf::from(std::env::var("PP_WARM_POOL_TEST_DIR").unwrap());
        let new = || tempfile::tempfile_in(dir.join("s")).unwrap();
        let (len, isolated) = (128_u64 << 20, 32_u64 << 20);
        let mut base = new();
        base.write_all_at(&vec![1; len as usize], 0).unwrap();
        base.sync_all().unwrap();
        for value in 2..7 {
            let image = new();
            copy_single_blocks(&image).unwrap();
            assert!(crate::firecracker::host::reflink(&base, &image).unwrap());
            // Joining one changed page with its block leaves as many pieces.
            let single = (5 * BLOCK as u64..isolated).step_by(2 * PIECE as usize);
            let dense = (isolated + u64::from(value) * BLOCK as u64..len).step_by(5 * BLOCK);
            for at in single.chain(dense) {
                image.write_all_at(&[value; BLOCK], at).unwrap();
            }
            image.sync_all().unwrap();
            let before = pieces(&image).unwrap();
            let read = || {
                let mut data = vec![0; len as usize];
                image.read_exact_at(&mut data, 0).unwrap();
                data
            };
            let data = read();
            let ok = || Ok(());
            join_pieces(&image, len, &|_| false, &ok, &std::convert::identity).unwrap();
            let after = pieces(&image).unwrap();
            assert!(before > 5000 && after <= len / PIECE, "{before} {after}");
            assert!(read() == data);
            base = image;
        }
    }
}
