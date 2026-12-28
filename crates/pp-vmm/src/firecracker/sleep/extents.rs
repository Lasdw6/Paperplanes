use sha2::{Digest, Sha256};
use std::fs::File;
use std::io;
use std::ops::Range;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;

const BLOCK: usize = 4096;
pub(super) const BUFFER: usize = 256 * 1024;
const EXTENTS: usize = 64;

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

    fn walk<E>(
        file: &File,
        len: u64,
        first: Self,
        map_error: &impl Fn(io::Error) -> E,
        mut visit: impl FnMut(Range<u64>) -> Result<(), E>,
    ) -> Result<u64, E> {
        const LAST: u32 = 1;
        const UNWRITTEN: u32 = 0x800;
        let mut batch = first;
        let mut offset = 0;
        let mut written_bytes = 0;
        let mut merged: Option<Range<u64>> = None;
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
                if extent.flags & UNWRITTEN == 0 {
                    written_bytes += end - extent.logical;
                }
                if let Some(previous) = &mut merged
                    && previous.end == extent.logical
                {
                    previous.end = end;
                } else if let Some(previous) = merged.replace(extent.logical..end) {
                    visit(previous)?;
                }
            }
            if offset >= len
                || batch.mapped == 0
                || batch.extents[batch.mapped as usize - 1].flags & LAST != 0
            {
                break;
            }
            // A batch can include speculative allocation past EOF.
            if batch.extents[batch.mapped as usize - 1].logical >= len {
                break;
            }
            batch = Self::at(file, offset).map_err(map_error)?;
        }
        if let Some(last) = merged {
            visit(last)?;
        }
        Ok(written_bytes)
    }
}

fn unsupported(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::EOPNOTSUPP | libc::ENOTTY | libc::ENOSYS)
    )
}

pub(super) fn remove_zero_blocks<E>(
    file: &File,
    len: u64,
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
    let capture_bytes = Fiemap::walk(file, len, first, map_error, |range| {
        if !can_punch {
            return Ok(());
        }
        let mut offset = range.start.next_multiple_of(BLOCK as u64);
        let end = range.end / BLOCK as u64 * BLOCK as u64;
        let mut zero_start = None;
        let punch = |start, end| -> Result<bool, E> {
            check()?;
            // SAFETY: the file is open for writing and the aligned range was
            // read from this file. KEEP_SIZE preserves the mmap layout.
            let result = unsafe {
                libc::fallocate(
                    file.as_raw_fd(),
                    libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
                    start as libc::off_t,
                    (end - start) as libc::off_t,
                )
            };
            if result == -1 {
                let error = io::Error::last_os_error();
                if unsupported(&error) {
                    return Ok(false);
                }
                return Err(map_error(error));
            }
            Ok(true)
        };
        while offset < end {
            check()?;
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
    Ok(Some(capture_bytes))
}

pub(super) fn digest<E>(
    file: &File,
    check: &impl Fn() -> Result<(), E>,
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
            check()?;
            let size = (range.end - offset).min(buffer.len() as u64) as usize;
            file.read_exact_at(&mut buffer[..size], offset)
                .map_err(map_error)?;
            hash.update(&buffer[..size]);
            offset += size as u64;
        }
        Ok(())
    })?;
    Ok((format!("{:x}", hash.finalize()), bytes_read))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn digest_file(file: &File) -> (String, u64) {
        digest(file, &|| Ok(()), &std::convert::identity).unwrap()
    }

    #[test]
    fn holes_preserve_bytes_and_the_digest_reads_only_data() {
        let file = tempfile::tempfile().unwrap();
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
            remove_zero_blocks(&file, len as u64, &|| Ok(()), &std::convert::identity).unwrap(),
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
        let file = tempfile::tempfile().unwrap();
        file.set_len(3 * BLOCK as u64).unwrap();
        file.write_all_at(&[0; BLOCK], 0).unwrap();
        file.write_all_at(&[11; BLOCK], BLOCK as u64).unwrap();
        let (original, bytes_read) = digest_file(&file);
        assert_eq!(bytes_read, 2 * BLOCK as u64);

        // Changing a hole to allocated zeros changes the digest even
        // though the logical byte stream is identical.
        file.write_all_at(&[0; BLOCK], 2 * BLOCK as u64).unwrap();
        assert_ne!(digest_file(&file).0, original);
        remove_zero_blocks(&file, 3 * BLOCK as u64, &|| Ok(()), &std::convert::identity).unwrap();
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
        let file = tempfile::tempfile().unwrap();
        let len = 2 * BUFFER;
        file.write_all_at(&vec![0; len], 0).unwrap();
        remove_zero_blocks(&file, len as u64, &|| Ok(()), &std::convert::identity).unwrap();
        assert_eq!(file.metadata().unwrap().len(), len as u64);
        assert_eq!(digest_file(&file).1, 0);
    }
}
