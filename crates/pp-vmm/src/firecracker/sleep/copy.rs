//! Saves the memory of a paused guest from outside Firecracker.
//!
//! Firecracker writes all memory in one call that nothing can stop, so a request
//! that arrives meanwhile waits for all of it. This copy checks for one between
//! small pieces. Firecracker handles no device events while a guest is paused, and
//! its devices are idle once it has saved their state, so memory stays still.
use super::{MIB, changed::next_data, extents::PIECE};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io,
    os::{fd::AsRawFd, unix::fs::FileExt},
    time::Duration,
};

const PAGE: u64 = 4096;
const BUFFER: u64 = 256 * 1024;
// How much may be on its way to the disk when a request stops the copy.
const WINDOW: u64 = 4 * MIB;
const PRESENT_OR_SWAPPED: u64 = 3 << 62;
// Above this, Firecracker gives an x86 guest a second region. The kernel can join
// the two, which hides their order.
const ONE_REGION: u64 = 3072 * MIB;
// Firecracker 1.14.1 for x86-64, as released. The copy relies on how this binary
// saves its state, so a different build with the same version does not count.
const FIRECRACKER: &str = "ef68f03e2dcaa4c07347a4b11989bedb350c982e62da7a3f74bc40f4f840e0ce";

struct Region {
    address: u64,
    offset: u64,
    len: u64,
    // Pages of this region that nobody touched read as zero.
    anonymous: bool,
}

/// Memory of one guest. The descriptors stay bound to its process.
pub(super) struct PausedMemory {
    regions: Vec<Region>,
    pagemap: File,
    memory: File,
}

/// What a copy has to write: whole pieces of 64 KiB, and in how many runs.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct CopyWork {
    pub(super) bytes: u64,
    pub(super) runs: u64,
}

// Finds the mapping that holds guest memory: private, writable and exactly as large
// as the guest. Refuses if that is not unique, rather than guess.
fn regions(maps: &str, len: u64) -> io::Result<Vec<Region>> {
    let invalid = || io::Error::other("guest memory cannot be told from other memory");
    let mut anonymous = Vec::new();
    let mut files = BTreeMap::<(&str, &str), Vec<Region>>::new();
    for line in maps.lines() {
        let fields: Vec<_> = line.split_whitespace().collect();
        let [range, "rw-p", offset, device, inode, name @ ..] = &fields[..] else {
            continue;
        };
        let hex = |value| u64::from_str_radix(value, 16).map_err(|_| invalid());
        let (start, end) = range.split_once('-').ok_or_else(invalid)?;
        let (address, end) = (hex(start)?, hex(end)?);
        let region = Region {
            address,
            offset: hex(offset)?,
            len: end.checked_sub(address).ok_or_else(invalid)?,
            anonymous: *inode == "0",
        };
        if !region.anonymous {
            files.entry((device, inode)).or_default().push(region);
        } else if name.is_empty() && region.len == len && len <= ONE_REGION {
            anonymous.push(vec![Region {
                offset: 0,
                ..region
            }]);
        }
    }
    let files = files.into_values().filter_map(|mut regions| {
        regions.sort_by_key(|region| region.offset);
        let end = regions.iter().try_fold(0, |end, region| {
            (region.offset == end).then_some(end + region.len)
        });
        (end == Some(len)).then_some(regions)
    });
    let mut found = anonymous.into_iter().chain(files);
    match (found.next(), found.next()) {
        (Some(regions), None) => Ok(regions),
        _ => Err(invalid()),
    }
}

impl PausedMemory {
    /// The guest may still run.
    pub(super) fn open(pid: u32, len: u64) -> io::Result<Self> {
        let mut hash = Sha256::new();
        io::copy(&mut File::open(format!("/proc/{pid}/exe"))?, &mut hash)?;
        if format!("{:x}", hash.finalize()) != FIRECRACKER {
            return Err(io::Error::other(
                "an unknown Firecracker build runs this VM",
            ));
        }
        Self::of_process(pid, len)
    }

    fn of_process(pid: u32, len: u64) -> io::Result<Self> {
        let process = |name: &str| format!("/proc/{pid}/{name}");
        Ok(Self {
            pagemap: File::open(process("pagemap"))?,
            memory: File::open(process("mem"))?,
            regions: regions(&fs::read_to_string(process("maps"))?, len)?,
        })
    }

    /// Whether the kernel may have to read guest memory from a file first, such as
    /// the template that a clone started from.
    pub(super) fn is_from_a_file(&self) -> bool {
        self.regions.iter().any(|region| !region.anonymous)
    }

    // Calls `each` with the address, image offset and size of all pieces that can
    // hold data, up to `BUFFER` at a time.
    fn walk<E>(
        &self,
        map_error: &impl Fn(io::Error) -> E,
        mut each: impl FnMut(u64, u64, u64, bool) -> Result<(), E>,
    ) -> Result<(), E> {
        let mut entries = vec![0; (BUFFER / PAGE * 8) as usize];
        for region in &self.regions {
            for at in (0..region.len).step_by(BUFFER as usize) {
                let size = (region.len - at).min(BUFFER);
                let mut touched = true;
                if region.anonymous {
                    let entries = &mut entries[..(size / PAGE * 8) as usize];
                    self.pagemap
                        .read_exact_at(entries, (region.address + at) / PAGE * 8)
                        .map_err(map_error)?;
                    touched = entries
                        .as_chunks::<8>()
                        .0
                        .iter()
                        .any(|entry| u64::from_ne_bytes(*entry) & PRESENT_OR_SWAPPED != 0);
                }
                each(region.address + at, region.offset + at, size, touched)?;
            }
        }
        Ok(())
    }

    /// The most that `copy` can write now. Pages with zeroes still count.
    pub(super) fn work(&self) -> io::Result<CopyWork> {
        let (mut work, mut end) = (CopyWork::default(), None);
        self.walk(&std::convert::identity, |_, offset, size, touched| {
            if touched {
                work.bytes += size;
                work.runs += u64::from(end != Some(offset));
                end = Some(offset + size);
            }
            Ok(())
        })?;
        Ok(work)
    }

    /// Writes guest memory into the empty `image` and syncs it. `pace` gives the
    /// least time that this much may take. It calls `check` at least once for each
    /// `BUFFER` and stops at its first error.
    pub(super) fn copy<E>(
        &self,
        image: &File,
        len: u64,
        written: &mut CopyWork,
        pace: &impl Fn(CopyWork) -> Duration,
        check: &impl Fn() -> Result<(), E>,
        map_error: &impl Fn(io::Error) -> E,
    ) -> Result<(), E> {
        image.set_len(len).map_err(map_error)?;
        let started = std::time::Instant::now();
        let mut buffer = vec![0; BUFFER as usize];
        let (mut end, mut unsynced) = (None, 0..0);
        self.walk(map_error, |address, offset, size, touched| {
            check()?;
            step("copy", offset).map_err(map_error)?;
            if !touched {
                return Ok(());
            }
            let data = &mut buffer[..size as usize];
            self.memory
                .read_exact_at(data, address)
                .map_err(map_error)?;
            for (index, piece) in data.chunks(PIECE as usize).enumerate() {
                if piece.iter().all(|byte| *byte == 0) {
                    continue;
                }
                let at = offset + index as u64 * PIECE;
                image.write_all_at(piece, at).map_err(map_error)?;
                written.bytes += piece.len() as u64;
                written.runs += u64::from(end != Some(at));
                end = Some(at + piece.len() as u64);
            }
            if offset + size - unsynced.end >= WINDOW {
                // Start writing this window and wait for the one before it.
                let next = unsynced.end..offset + size;
                flush(image, &next, libc::SYNC_FILE_RANGE_WRITE).map_err(map_error)?;
                flush(
                    image,
                    &unsynced,
                    libc::SYNC_FILE_RANGE_WAIT_BEFORE
                        | libc::SYNC_FILE_RANGE_WRITE
                        | libc::SYNC_FILE_RANGE_WAIT_AFTER,
                )
                .map_err(map_error)?;
                unsynced = next;
            }
            loop {
                let early = pace(*written).saturating_sub(started.elapsed());
                if early.is_zero() {
                    return Ok(());
                }
                std::thread::sleep(early.min(Duration::from_millis(20)));
                check()?;
            }
        })?;
        check()?;
        image.sync_all().map_err(map_error)
    }

    /// The first offset at which `image` differs from guest memory, if any.
    pub(super) fn difference<E>(
        &self,
        image: &File,
        check: &impl Fn() -> Result<(), E>,
        map_error: &impl Fn(io::Error) -> E,
    ) -> Result<Option<u64>, E> {
        let (mut guest, mut saved) = (vec![0; BUFFER as usize], vec![0; BUFFER as usize]);
        let mut found = None;
        self.walk(map_error, |address, offset, size, touched| {
            check()?;
            step("compare", offset).map_err(map_error)?;
            if found.is_some() {
                return Ok(());
            }
            let empty = next_data(image, offset).map_err(map_error)? >= offset + size;
            if !touched && empty {
                return Ok(());
            }
            let (guest, saved) = (&mut guest[..size as usize], &mut saved[..size as usize]);
            if touched {
                self.memory
                    .read_exact_at(guest, address)
                    .map_err(map_error)?;
            } else {
                guest.fill(0);
            }
            if empty {
                saved.fill(0);
            } else {
                image.read_exact_at(saved, offset).map_err(map_error)?;
            }
            if guest != saved {
                found = Some(offset);
            }
            Ok(())
        })?;
        Ok(found)
    }
}

fn flush(file: &File, range: &std::ops::Range<u64>, flags: libc::c_uint) -> io::Result<()> {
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
type StepHook = Box<dyn FnMut(&str, u64) -> io::Result<()>>;

#[cfg(test)]
thread_local! {
    // Called before each buffer of the copy and of the comparison.
    pub(in crate::firecracker) static COPY_STEP: std::cell::RefCell<Option<StepHook>> =
        const { std::cell::RefCell::new(None) };
}

fn step(_phase: &str, _offset: u64) -> io::Result<()> {
    #[cfg(test)]
    if let Some(hook) =
        COPY_STEP.with(|hook| hook.borrow_mut().as_mut().map(|hook| hook(_phase, _offset)))
    {
        return hook;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEN: u64 = 8 * MIB;

    fn disk_file() -> File {
        let binary = std::env::current_exe().unwrap();
        tempfile::tempfile_in(binary.parent().unwrap()).unwrap()
    }

    struct Guest(*mut u8);

    impl Guest {
        fn new(file: Option<&File>) -> Self {
            let (flags, fd) = match file {
                Some(file) => (0, file.as_raw_fd()),
                None => (libc::MAP_ANONYMOUS | libc::MAP_NORESERVE, -1),
            };
            // SAFETY: a new private mapping of this length.
            let address = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    LEN as usize,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | flags,
                    fd,
                    0,
                )
            };
            assert_ne!(address, libc::MAP_FAILED);
            Self(address.cast())
        }

        fn write(&self, at: u64, value: u8) {
            assert!(at < LEN);
            // SAFETY: the byte is inside this writable mapping.
            unsafe { self.0.add(at as usize).write_volatile(value) };
        }

        // Other tests run in this process too, so its maps are not searched.
        fn memory(&self, anonymous: bool) -> PausedMemory {
            PausedMemory {
                regions: vec![Region {
                    address: self.0 as u64,
                    offset: 0,
                    len: LEN,
                    anonymous,
                }],
                pagemap: File::open("/proc/self/pagemap").unwrap(),
                memory: File::open("/proc/self/mem").unwrap(),
            }
        }
    }

    impl Drop for Guest {
        fn drop(&mut self) {
            // SAFETY: this unmaps what new() mapped.
            unsafe { libc::munmap(self.0.cast(), LEN as usize) };
        }
    }

    fn copy(memory: &PausedMemory, image: &File) -> Result<CopyWork, io::Error> {
        let mut written = CopyWork::default();
        memory
            .copy(
                image,
                LEN,
                &mut written,
                &|_| Duration::ZERO,
                &|| Ok(()),
                &std::convert::identity,
            )
            .map(|()| written)
    }

    fn difference(memory: &PausedMemory, image: &File) -> Option<u64> {
        memory
            .difference(image, &|| Ok(()), &std::convert::identity)
            .unwrap()
    }

    #[test]
    fn only_pieces_with_data_are_written_and_any_change_is_found() {
        let template = disk_file();
        template.set_len(LEN).unwrap();
        template.write_all_at(&[7; 5000], 3 * MIB).unwrap();
        for file in [None, Some(&template)] {
            let guest = Guest::new(file);
            guest.write(5, 1);
            guest.write(LEN - 1, 2);
            // Touched, but still zero.
            guest.write(6 * MIB, 0);
            let memory = guest.memory(file.is_none());
            let image = disk_file();
            let pieces = if file.is_some() { 3 } else { 2 };
            let written = copy(&memory, &image).unwrap();
            assert_eq!(
                written,
                CopyWork {
                    bytes: pieces * PIECE,
                    runs: pieces
                }
            );
            assert!(memory.work().unwrap().bytes >= written.bytes);
            assert_eq!(image.metadata().unwrap().len(), LEN);
            assert_eq!(difference(&memory, &image), None);
            let mut byte = [0];
            image.read_exact_at(&mut byte, LEN - 1).unwrap();
            assert_eq!(byte, [2]);
            // A page that changes later, also one nobody had touched.
            for at in [6, 4 * MIB + 9] {
                guest.write(at, 9);
                assert_eq!(difference(&memory, &image), Some(at / BUFFER * BUFFER));
                guest.write(at, 0);
                assert_eq!(difference(&memory, &image), None);
            }
            // And data in the image that the guest does not have.
            image.write_all_at(&[1], 5 * MIB).unwrap();
            assert_eq!(difference(&memory, &image), Some(5 * MIB));
        }
    }

    #[test]
    fn a_copy_keeps_to_its_pace_and_stops_when_asked() {
        let guest = Guest::new(None);
        for at in (0..LEN).step_by(PAGE as usize) {
            guest.write(at, 1);
        }
        let memory = guest.memory(true);
        let calls = std::cell::Cell::new(0);
        let mut written = CopyWork::default();
        let stopped = memory.copy(
            &disk_file(),
            LEN,
            &mut written,
            // One buffer takes a minute, so only the check ends this.
            &|work| Duration::from_secs(work.bytes / BUFFER * 60),
            &|| {
                calls.set(calls.get() + 1);
                if calls.get() < 4 {
                    Ok(())
                } else {
                    Err("request")
                }
            },
            &|error| panic!("{error}"),
        );
        assert_eq!(stopped, Err("request"));
        assert_eq!(written.bytes, BUFFER);
    }

    #[test]
    fn guest_memory_is_found_only_if_nothing_else_fits() {
        let find = |maps: &str, len| {
            regions(maps, len).ok().map(|regions| {
                regions
                    .iter()
                    .map(|region| (region.address, region.offset, region.anonymous))
                    .collect::<Vec<_>>()
            })
        };
        let anonymous = "10000-20000 rw-p 00000000 00:00 0\n";
        let heap = "30000-40000 rw-p 00000000 00:00 0    [heap]\n";
        let shared = "50000-60000 rw-s 00000000 08:01 5  /vcpu\n";
        let maps = format!("{anonymous}{heap}{shared}");
        assert_eq!(find(&maps, 0x10000), Some(vec![(0x10000, 0, true)]));
        assert_eq!(find(&maps, 0x20000), None);
        let twice = format!("{maps}70000-80000 rw-p 00000000 00:00 0\n");
        assert_eq!(find(&twice, 0x10000), None);
        // The kernel lists the parts of one image by address, not by offset.
        let image = "a0000-a8000 rw-p 00008000 08:01 9 /snapshot-memory\nb0000-b8000 rw-p 00000000 08:01 9 /snapshot-memory\n";
        assert_eq!(
            find(image, 0x10000),
            Some(vec![(0xb0000, 0, false), (0xa0000, 0x8000, false)])
        );
        assert_eq!(find(&format!("{image}{anonymous}"), 0x10000), None);
        // A part is missing.
        assert_eq!(find(image.lines().next().unwrap(), 0x8000), None);
        // Two regions of a larger guest may be joined in either order.
        let large = "100000000-240000000 rw-p 00000000 00:00 0\n";
        assert_eq!(find(large, 0x140000000), None);
    }
}
