//! Finds the pages a restored guest changed and checks them against an image.
//!
//! Firecracker maps the image a guest woke from as private memory. A write
//! gives the guest its own anonymous copy of the page, so a page that is neither
//! anonymous nor swapped still equals the file.
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{FileExt, MetadataExt};

const PAGE: u64 = 4096;
const ENTRIES: usize = 8192;
const BUFFER: usize = 256 * 1024;

const PRESENT: u64 = 1 << 63;
const SWAPPED: u64 = 1 << 62;
const FILE_BACKED: u64 = 1 << 61;
const FRAME: u64 = (1 << 55) - 1;

struct Mapping {
    address: u64,
    offset: u64,
    len: u64,
}

/// Guest memory of one Firecracker process. The descriptors stay bound to that
/// process, so a reused process ID cannot redirect them.
pub(super) struct GuestMemory {
    mappings: Vec<Mapping>,
    pagemap: File,
    memory: File,
}

#[derive(Debug, Default, Eq, PartialEq)]
pub(super) struct Comparison {
    pub(super) changed_pages: u64,
    /// Offset of the first changed page that the image does not hold.
    pub(super) mismatch: Option<u64>,
}

enum Stop<E> {
    Check(E),
    Read(io::Error),
}

impl<E> From<io::Error> for Stop<E> {
    fn from(error: io::Error) -> Self {
        Self::Read(error)
    }
}

// Every byte of the image must be mapped exactly once, in private memory.
fn private_mappings(maps: &str, image: &fs::Metadata) -> io::Result<Vec<Mapping>> {
    let device = format!(
        "{:02x}:{:02x}",
        libc::major(image.dev()),
        libc::minor(image.dev())
    );
    let invalid = || io::Error::other("guest memory does not map its whole sleep image");
    let mut found = Vec::new();
    for line in maps.lines() {
        let mut fields = line.split_whitespace();
        let (Some(range), Some(mode), Some(offset), Some(dev), Some(inode)) = (
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
        ) else {
            continue;
        };
        if dev != device || inode.parse() != Ok(image.ino()) {
            continue;
        }
        let hex = |value| u64::from_str_radix(value, 16).map_err(|_| invalid());
        let (start, end) = range.split_once('-').ok_or_else(invalid)?;
        let (address, end) = (hex(start)?, hex(end)?);
        if !mode.ends_with('p') || end <= address {
            return Err(invalid());
        }
        found.push(Mapping {
            address,
            offset: hex(offset)?,
            len: end - address,
        });
    }
    found.sort_by_key(|mapping| mapping.offset);
    let mut covered = 0;
    for mapping in &found {
        if mapping.offset != covered {
            return Err(invalid());
        }
        covered += mapping.len;
    }
    if covered == 0 || covered != image.len() {
        return Err(invalid());
    }
    Ok(found)
}

// Whether the guest owns this page. A mapped page without a visible frame
// means the kernel is hiding page details from this process.
fn changed(entry: u64) -> io::Result<bool> {
    if entry & SWAPPED != 0 {
        return Ok(true);
    }
    if entry & PRESENT == 0 {
        return Ok(false);
    }
    if entry & FRAME == 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(entry & FILE_BACKED == 0)
}

impl GuestMemory {
    /// The caller keeps the process from being reaped until this returns.
    pub(super) fn open(pid: u32, image: &File) -> io::Result<Self> {
        let process = |name: &str| format!("/proc/{pid}/{name}");
        Ok(Self {
            pagemap: File::open(process("pagemap"))?,
            memory: File::open(process("mem"))?,
            mappings: private_mappings(&fs::read_to_string(process("maps"))?, &image.metadata()?)?,
        })
    }

    /// Compares every page the guest changed with `image`. The outer error comes
    /// from `check`. The inner one means that some page could not be compared.
    pub(super) fn compare<E>(
        &self,
        image: &File,
        check: &impl Fn() -> Result<(), E>,
    ) -> Result<io::Result<Comparison>, E> {
        match self.compare_pages(image, check) {
            Ok(comparison) => Ok(Ok(comparison)),
            Err(Stop::Read(error)) => Ok(Err(error)),
            Err(Stop::Check(error)) => Err(error),
        }
    }

    fn compare_pages<E>(
        &self,
        image: &File,
        check: &impl Fn() -> Result<(), E>,
    ) -> Result<Comparison, Stop<E>> {
        let mut result = Comparison::default();
        let mut entries = vec![0; ENTRIES * 8];
        let (mut source, mut saved) = (vec![0; BUFFER], vec![0; BUFFER]);
        for mapping in &self.mappings {
            let pages = mapping.len / PAGE;
            for first in (0..pages).step_by(ENTRIES) {
                check().map_err(Stop::Check)?;
                let count = (pages - first).min(ENTRIES as u64) as usize;
                let entries = &mut entries[..count * 8];
                self.pagemap
                    .read_exact_at(entries, (mapping.address / PAGE + first) * 8)?;
                let mut run = 0..0;
                for (index, entry) in entries.as_chunks::<8>().0.iter().enumerate() {
                    if changed(u64::from_ne_bytes(*entry))? {
                        if run.is_empty() {
                            run = index..index;
                        }
                        run.end = index + 1;
                    }
                    let full = run.len() * PAGE as usize == BUFFER;
                    if run.is_empty() || (run.end == index + 1 && !full && index + 1 < count) {
                        continue;
                    }
                    check().map_err(Stop::Check)?;
                    let start = (first + run.start as u64) * PAGE;
                    let size = run.len() * PAGE as usize;
                    result.changed_pages += run.len() as u64;
                    run = 0..0;
                    self.memory
                        .read_exact_at(&mut source[..size], mapping.address + start)?;
                    let offset = mapping.offset + start;
                    image.read_exact_at(&mut saved[..size], offset)?;
                    if source[..size] != saved[..size] {
                        let page = source[..size]
                            .chunks(PAGE as usize)
                            .zip(saved[..size].chunks(PAGE as usize))
                            .position(|(source, saved)| source != saved)
                            .unwrap_or(0);
                        result.mismatch = Some(offset + page as u64 * PAGE);
                        return Ok(result);
                    }
                }
            }
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;

    struct Mapped {
        address: *mut u8,
        len: usize,
        file: File,
    }

    impl Mapped {
        // Page n of the image starts out filled with the byte n + 1.
        fn new(pages: usize) -> Self {
            // The default temporary directory can be tmpfs, where private
            // mappings behave the same but the device can be shared.
            let binary = std::env::current_exe().unwrap();
            let file = tempfile::tempfile_in(binary.parent().unwrap()).unwrap();
            for page in 0..pages {
                file.write_all_at(&[page as u8 + 1; PAGE as usize], page as u64 * PAGE)
                    .unwrap();
            }
            let len = pages * PAGE as usize;
            // SAFETY: a new private mapping of an open file of this length.
            let address = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE,
                    file.as_raw_fd(),
                    0,
                )
            };
            assert_ne!(address, libc::MAP_FAILED);
            Self {
                address: address.cast(),
                len,
                file,
            }
        }

        fn write(&self, page: usize, value: u8) {
            assert!(page * (PAGE as usize) < self.len);
            // SAFETY: the page is inside this writable mapping.
            unsafe {
                self.address.add(page * PAGE as usize).write_volatile(value);
            }
        }

        fn memory(&self) -> io::Result<GuestMemory> {
            GuestMemory::open(std::process::id(), &self.file)
        }
    }

    impl Drop for Mapped {
        fn drop(&mut self) {
            // SAFETY: this unmaps the range that new() mapped.
            unsafe { libc::munmap(self.address.cast(), self.len) };
        }
    }

    // Reading frames needs CAP_SYS_ADMIN, so other users only see the refusal.
    fn compare(mapped: &Mapped, image: &File) -> Option<Comparison> {
        match mapped.memory().unwrap().compare(image, &|| Ok::<_, ()>(())) {
            Ok(Ok(comparison)) => Some(comparison),
            Ok(Err(error)) => {
                assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
                assert_ne!(unsafe { libc::geteuid() }, 0);
                None
            }
            Err(()) => unreachable!(),
        }
    }

    #[test]
    fn only_changed_pages_are_compared_and_any_stale_one_is_found() {
        let mapped = Mapped::new(200);
        let image = tempfile::tempfile().unwrap();
        image.set_len(mapped.len as u64).unwrap();
        for page in [3, 4, 5, 70, 199] {
            mapped.write(page, 250);
            let mut bytes = vec![page as u8 + 1; PAGE as usize];
            bytes[0] = 250;
            image.write_all_at(&bytes, page as u64 * PAGE).unwrap();
        }
        let Some(result) = compare(&mapped, &image) else {
            return;
        };
        // The other 195 pages of this image are wrong, but were never changed.
        let expected = Comparison {
            changed_pages: 5,
            mismatch: None,
        };
        assert_eq!(result, expected);
        for page in [3, 5, 70, 199] {
            image.write_all_at(&[9], page * PAGE + 77).unwrap();
            assert_eq!(
                compare(&mapped, &image).unwrap().mismatch,
                Some(page * PAGE)
            );
            image
                .write_all_at(&[page as u8 + 1], page * PAGE + 77)
                .unwrap();
        }
        // An image that ends early cannot be compared in full.
        image.set_len(199 * PAGE).unwrap();
        let short = mapped.memory().unwrap();
        let short = short.compare(&image, &|| Ok::<_, ()>(())).unwrap();
        assert_eq!(short.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn hidden_frames_and_swapped_pages_never_pass_as_unchanged() {
        assert!(!changed(0).unwrap());
        assert!(!changed(PRESENT | FILE_BACKED | 7).unwrap());
        assert!(changed(PRESENT | 7).unwrap());
        assert!(changed(SWAPPED).unwrap());
        assert!(changed(SWAPPED | FILE_BACKED).unwrap());
        for entry in [PRESENT, PRESENT | FILE_BACKED] {
            let error = changed(entry).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        }
    }

    #[test]
    fn a_comparison_stops_when_its_check_fails() {
        let mapped = Mapped::new(1);
        let stopped = mapped.memory().unwrap().compare(&mapped.file, &|| Err(42));
        assert_eq!(stopped.unwrap_err(), 42);
    }

    #[test]
    fn a_partly_mapped_or_different_image_is_refused() {
        let mapped = Mapped::new(4);
        assert!(mapped.memory().is_ok());
        let other = Mapped::new(4);
        assert!(GuestMemory::open(std::process::id(), &tempfile::tempfile().unwrap()).is_err());
        mapped.file.set_len(5 * PAGE).unwrap();
        assert!(mapped.memory().is_err());
        // SAFETY: this unmaps one page in the middle of the test's mapping.
        unsafe { libc::munmap(other.address.add(PAGE as usize).cast(), PAGE as usize) };
        assert!(other.memory().is_err());
    }
}
