//! The database file: creating and opening it, and reading and writing pages.
//!
//! Since Phase 6 the disk manager only moves pages between memory and the file. Which
//! pages are allocated or free, and when page 0 changes, is decided by the buffer
//! pool's transactions; their changes reach this file only after the write-ahead log
//! holds them (Phase 6 design note §3). In memory, [`DiskManager::header`] is the
//! header of the last committed transaction; page 0 on disk is rewritten at each
//! checkpoint.

use std::path::{Path, PathBuf};

use rustdb_common::{debug, warn, Error, Result, FORMAT_VERSION, PAGE_SIZE};

use crate::bytes::get_u32;
use crate::fs::{FileIo, FileSystem, OpenMode, OsFs};
use crate::header::{DatabaseHeader, FileKind};
use crate::page::{Lsn, Page, PageId, PageType};

/// Content offset of the "next free page" pointer in a free page.
pub(crate) const NEXT_FREE_AT: usize = 0;

/// Owns one open database file. The file is locked for exclusive use while open.
#[derive(Debug)]
pub struct DiskManager {
    file: Box<dyn FileIo>,
    path: PathBuf,
    header: DatabaseHeader,
    /// Page LSN of page 0 as it is on disk.
    header_lsn: Lsn,
}

/// Result of [`crate::BufferPool::verify`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageReport {
    pub page_count: u32,
    pub pages_by_type: std::collections::HashMap<PageType, u32>,
    pub free_list_length: u32,
    /// Pages marked free that are not on the free list. Before Phase 6 an interrupted
    /// `free` or `allocate` could leave these behind. They are harmless (nothing uses
    /// them and they are never handed out) but their space is not reused.
    pub orphaned_free_pages: Vec<PageId>,
}

/// The file of a [`DiskManager`] that has none.
#[derive(Debug)]
struct NoFile;

fn no_file<T>() -> std::io::Result<T> {
    Err(std::io::Error::other("the database is in use elsewhere"))
}

impl FileIo for NoFile {
    fn read_exact_at(&mut self, _: u64, _: &mut [u8]) -> std::io::Result<()> {
        no_file()
    }
    fn write_all_at(&mut self, _: u64, _: &[u8]) -> std::io::Result<()> {
        no_file()
    }
    fn len(&mut self) -> std::io::Result<u64> {
        no_file()
    }
    fn set_len(&mut self, _: u64) -> std::io::Result<()> {
        no_file()
    }
    fn sync(&mut self) -> std::io::Result<()> {
        no_file()
    }
}

impl DiskManager {
    /// Stands in for a disk manager that was handed on; has no pages and no file.
    pub(crate) fn hollow() -> DiskManager {
        DiskManager {
            file: Box::new(NoFile),
            path: PathBuf::new(),
            header: DatabaseHeader {
                format_version: FORMAT_VERSION,
                page_count: 0,
                first_free: None,
                catalog_root: None,
                database_id: 0,
                checkpoint_lsn: 0,
                history_id: 0,
                kind: FileKind::Main,
                backup_time: 0,
            },
            header_lsn: 0,
        }
    }

    /// Creates a new database file containing only the header page, with a new
    /// database id. Fails if the file already exists.
    pub fn create(path: impl AsRef<Path>) -> Result<DiskManager> {
        DiskManager::create_in(&OsFs, path.as_ref())
    }

    pub fn create_in(fs: &dyn FileSystem, path: &Path) -> Result<DiskManager> {
        let file = fs.open(path, OpenMode::CreateNew)?;
        let mut disk = DiskManager {
            file,
            path: path.to_path_buf(),
            header: DatabaseHeader::new(),
            header_lsn: 0,
        };
        disk.write_header(0)?;
        disk.sync()?;
        debug!("created {}", disk.path.display());
        Ok(disk)
    }

    /// Opens an existing database file after checking that it is a valid RustDB file.
    ///
    /// A file of an older format version that `rustdb upgrade` converts is refused
    /// with a hint, and nothing is written to it.
    pub fn open(path: impl AsRef<Path>) -> Result<DiskManager> {
        DiskManager::open_in(&OsFs, path.as_ref())
    }

    pub fn open_in(fs: &dyn FileSystem, path: &Path) -> Result<DiskManager> {
        DiskManager::open_file(fs, path, false)
    }

    /// Opens a file of the current format version or an older one. The upgrade and
    /// the read-only tools use this.
    pub fn open_any_version(fs: &dyn FileSystem, path: &Path) -> Result<DiskManager> {
        DiskManager::open_file(fs, path, true)
    }

    fn open_file(fs: &dyn FileSystem, path: &Path, allow_older: bool) -> Result<DiskManager> {
        let mut file = fs.open(path, OpenMode::Existing)?;
        let len = file.len()?;
        if len < PAGE_SIZE as u64 {
            return Err(Error::Corrupt(format!(
                "file is {len} bytes, smaller than one page"
            )));
        }
        let page0 = read_raw(file.as_mut(), PageId::HEADER)?;
        let header = DatabaseHeader::from_page(&page0)?;
        // Format 3: a crash can tear a write that grows the file; recovery rewrites the
        // page from the log, and the length is checked after that.
        if len % PAGE_SIZE as u64 != 0 && header.format_version < 3 {
            return Err(Error::Corrupt(format!(
                "file length {len} is not a multiple of the page size {PAGE_SIZE}"
            )));
        }
        // Before anything below writes to the file.
        if header.format_version != FORMAT_VERSION && !allow_older {
            let shown = path.display();
            return Err(Error::InvalidInput(format!(
                "{shown} uses file format {}; run `rustdb upgrade {shown}` to convert it \
                 to format {FORMAT_VERSION}",
                header.format_version
            )));
        }
        if header.format_version < 3 {
            // Formats 1 and 2 wrote page 0 at every allocation (Phase 2 write order).
            let expected = header.page_count as u64 * PAGE_SIZE as u64;
            if len == expected + PAGE_SIZE as u64 && header.page_count < u32::MAX {
                remove_interrupted_allocation(file.as_mut(), path, header.page_count)?;
            } else if len != expected {
                return Err(length_mismatch(header.page_count, len));
            }
        }
        // Format 3: page 0 on disk can be older than the log; the buffer pool checks
        // the length after recovery (`check_length`).
        debug!("opened {} ({} pages)", path.display(), header.page_count);
        Ok(DiskManager {
            file,
            path: path.to_path_buf(),
            header,
            header_lsn: page0.lsn(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The header of the last committed transaction.
    pub fn header(&self) -> &DatabaseHeader {
        &self.header
    }

    pub fn page_count(&self) -> u32 {
        self.header.page_count
    }

    /// Page LSN of page 0 on disk.
    pub(crate) fn header_lsn(&self) -> Lsn {
        self.header_lsn
    }

    /// Replaces the in-memory header (a commit, or recovery). Page 0 on disk changes
    /// at the next [`DiskManager::write_header`].
    pub(crate) fn set_header(&mut self, header: DatabaseHeader) {
        self.header = header;
    }

    /// Checks that the file holds exactly the pages the header counts.
    pub(crate) fn check_length(&mut self) -> Result<()> {
        let len = self.file.len()?;
        if len != self.header.page_count as u64 * PAGE_SIZE as u64 {
            return Err(length_mismatch(self.header.page_count, len));
        }
        Ok(())
    }

    /// Reads and validates one page.
    pub fn read_page(&mut self, id: PageId) -> Result<Page> {
        self.check_in_file(id)?;
        let page = read_raw(self.file.as_mut(), id)?;
        let is_header = page.page_type() == PageType::Header;
        if is_header != (id == PageId::HEADER) {
            return Err(Error::Corrupt(format!(
                "page {id} has type {:?}; only page 0 may be the header",
                page.page_type()
            )));
        }
        Ok(page)
    }

    /// For recovery: the page as it is on disk, or `None` if it lies past the end of
    /// the file or is damaged (a write torn by a crash). The log holds a whole image
    /// of every such page.
    pub(crate) fn read_page_for_recovery(&mut self, id: PageId) -> Result<Option<Page>> {
        let mut bytes = Box::new([0u8; PAGE_SIZE]);
        match self.file.read_exact_at(id.file_offset(), &mut bytes[..]) {
            Ok(()) => Ok(Page::from_bytes(id, bytes).ok()),
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => Ok(None),
            Err(e) => Err(Error::Io(e)),
        }
    }

    /// Writes one page (never page 0) inside the file the header describes.
    pub(crate) fn write_page(&mut self, page: &mut Page) -> Result<()> {
        let id = page.id();
        if id == PageId::HEADER || page.page_type() == PageType::Header {
            return Err(Error::InvalidInput(
                "page 0 is the database header and cannot be written as a page".into(),
            ));
        }
        self.check_in_file(id)?;
        self.write_raw(page)
    }

    /// Writes the in-memory header to page 0, with Page LSN `lsn`.
    pub(crate) fn write_header(&mut self, lsn: Lsn) -> Result<()> {
        let mut page = self.header.to_page();
        page.set_lsn(lsn);
        self.write_raw(&mut page)?;
        self.header_lsn = lsn;
        Ok(())
    }

    /// Forces everything written so far onto the disk (fsync).
    pub fn sync(&mut self) -> Result<()> {
        self.file.sync()?;
        Ok(())
    }

    fn check_in_file(&self, id: PageId) -> Result<()> {
        if id.0 >= self.header.page_count {
            return Err(Error::InvalidInput(format!(
                "page {id} does not exist (the file has {} pages)",
                self.header.page_count
            )));
        }
        Ok(())
    }

    fn write_raw(&mut self, page: &mut Page) -> Result<()> {
        let offset = page.id().file_offset();
        self.file.write_all_at(offset, page.seal())?;
        Ok(())
    }

    /// Test-only: write any page with no checks, to build damaged files.
    #[cfg(test)]
    pub(crate) fn write_unchecked(&mut self, page: &mut Page) -> Result<()> {
        self.write_raw(page)
    }
}

/// The next page of the free list after free page `free`.
pub(crate) fn next_free(free: &Page, page_count: u32) -> Result<Option<PageId>> {
    match get_u32(free.content(), NEXT_FREE_AT) {
        0 => Ok(None),
        n if n < page_count => Ok(Some(PageId(n))),
        n => Err(Error::Corrupt(format!(
            "free page {} points to page {n}, outside the file",
            free.id()
        ))),
    }
}

/// The number the next page added to the file gets, if there is one.
pub(crate) fn next_page_id(page_count: u32) -> Result<PageId> {
    if page_count == u32::MAX {
        return Err(Error::InvalidInput(format!(
            "database file is full: page numbers are 32-bit, so a file holds at most {} pages",
            u32::MAX
        )));
    }
    Ok(PageId(page_count))
}

fn length_mismatch(page_count: u32, len: u64) -> Error {
    Error::Corrupt(format!(
        "header says {page_count} pages ({} bytes) but the file is {len} bytes",
        page_count as u64 * PAGE_SIZE as u64
    ))
}

/// Removes the one page past the end that an interrupted allocation could leave in a
/// format 1 or 2 file. Only a complete, valid page numbered `page_count` is removed;
/// anything else is reported as damage.
fn remove_interrupted_allocation(
    file: &mut dyn FileIo,
    path: &Path,
    page_count: u32,
) -> Result<()> {
    let extra = PageId(page_count);
    read_raw(file, extra).map_err(|e| {
        Error::Corrupt(format!(
            "file has one page more than the header says, and that page is not valid: {e}"
        ))
    })?;
    warn!(
        "{}: removing page {extra} left by an interrupted allocation",
        path.display()
    );
    file.set_len(extra.file_offset())?;
    file.sync()?;
    Ok(())
}

fn read_raw(file: &mut dyn FileIo, id: PageId) -> Result<Page> {
    let mut bytes = Box::new([0u8; PAGE_SIZE]);
    file.read_exact_at(id.file_offset(), &mut bytes[..])
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::UnexpectedEof {
                Error::Corrupt(format!("page {id} is cut short (file truncated)"))
            } else {
                Error::Io(e)
            }
        })?;
    Page::from_bytes(id, bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::MemFs;
    use crate::testutil::TempDir;

    #[test]
    fn create_then_open() {
        let dir = TempDir::new();
        let path = dir.file("a.rdb");
        let created = *DiskManager::create(&path).unwrap().header();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), PAGE_SIZE as u64);
        let disk = DiskManager::open(&path).unwrap();
        assert_eq!(disk.page_count(), 1);
        assert_eq!(*disk.header(), created);
        assert_eq!(created.format_version, FORMAT_VERSION);
        assert_ne!(created.database_id, 0);
    }

    #[test]
    fn create_refuses_existing_file() {
        let dir = TempDir::new();
        let path = dir.file("a.rdb");
        DiskManager::create(&path).unwrap();
        let err = DiskManager::create(&path).unwrap_err();
        assert!(err.to_string().contains("already exists"), "{err}");
    }

    #[test]
    fn second_handle_is_refused_while_open() {
        let dir = TempDir::new();
        let path = dir.file("a.rdb");
        let first = DiskManager::create(&path).unwrap();
        let err = DiskManager::open(&path).unwrap_err();
        assert!(matches!(err, Error::Locked(_)), "{err}");
        drop(first);
        DiskManager::open(&path).unwrap();
    }

    #[test]
    fn next_page_id_overflow_is_refused() {
        assert_eq!(next_page_id(1).unwrap(), PageId(1));
        assert_eq!(next_page_id(u32::MAX - 1).unwrap(), PageId(u32::MAX - 1));
        let err = next_page_id(u32::MAX).unwrap_err();
        assert!(err.to_string().contains("database file is full"), "{err}");
    }

    /// A disk with `n` table pages, as a commit would leave them.
    fn disk_with_pages(fs: &MemFs, n: u32) -> DiskManager {
        let mut disk = DiskManager::create_in(fs, Path::new("a.rdb")).unwrap();
        let mut header = *disk.header();
        header.page_count = n + 1;
        disk.set_header(header);
        for id in 1..=n {
            disk.write_page(&mut Page::new(PageId(id), PageType::Table))
                .unwrap();
        }
        disk.write_header(0).unwrap();
        disk
    }

    #[test]
    fn pages_outside_the_header_and_page_zero_are_refused() {
        let fs = MemFs::new();
        let mut disk = disk_with_pages(&fs, 1);
        assert!(disk.read_page(PageId(2)).is_err());
        assert!(disk
            .write_page(&mut Page::new(PageId(2), PageType::Table))
            .is_err());
        let err = disk
            .write_page(&mut Page::new(PageId(0), PageType::Table))
            .unwrap_err();
        assert!(err.to_string().contains("page 0"), "{err}");
        assert!(disk
            .write_page(&mut Page::new(PageId(1), PageType::Header))
            .is_err());
    }

    #[test]
    fn second_header_page_is_rejected_on_read() {
        let fs = MemFs::new();
        let mut disk = disk_with_pages(&fs, 2);
        disk.write_unchecked(&mut Page::new(PageId(2), PageType::Header))
            .unwrap();
        let err = disk.read_page(PageId(2)).unwrap_err();
        assert!(err.to_string().contains("only page 0"), "{err}");
    }

    #[test]
    fn recovery_reads_treat_missing_and_torn_pages_as_absent() {
        let fs = MemFs::new();
        let mut disk = disk_with_pages(&fs, 2);
        assert!(disk.read_page_for_recovery(PageId(2)).unwrap().is_some());
        assert!(disk.read_page_for_recovery(PageId(3)).unwrap().is_none());
        drop(disk);
        let mut bytes = fs.read("a.rdb").unwrap();
        bytes[2 * PAGE_SIZE + 100] ^= 1;
        fs.write("a.rdb", bytes);
        let mut disk = DiskManager::open_in(&fs, Path::new("a.rdb")).unwrap();
        assert!(disk.read_page_for_recovery(PageId(2)).unwrap().is_none());
        assert!(disk.read_page(PageId(2)).is_err());
    }

    #[test]
    fn the_length_is_checked_on_request() {
        let fs = MemFs::new();
        let mut disk = disk_with_pages(&fs, 2);
        disk.check_length().unwrap();
        let mut header = *disk.header();
        header.page_count = 4;
        disk.set_header(header);
        let err = disk.check_length().unwrap_err();
        assert!(err.to_string().contains("header says 4 pages"), "{err}");
    }

    #[test]
    fn page_zero_keeps_its_lsn() {
        let fs = MemFs::new();
        let mut disk = disk_with_pages(&fs, 1);
        disk.write_header(42).unwrap();
        drop(disk);
        let disk = DiskManager::open_in(&fs, Path::new("a.rdb")).unwrap();
        assert_eq!(disk.header_lsn(), 42);
    }

    /// A format 2 file: the same bytes, with the version set back and no id.
    fn format_2_file(fs: &MemFs, pages: u32) {
        let mut disk = disk_with_pages(fs, pages);
        let mut header = *disk.header();
        header.format_version = 2;
        header.history_id = 0;
        header.database_id = 0;
        disk.set_header(header);
        disk.write_header(0).unwrap();
    }

    #[test]
    fn an_older_format_is_refused_with_a_hint_and_left_unchanged() {
        let fs = MemFs::new();
        format_2_file(&fs, 1);
        let before = fs.read("a.rdb").unwrap();
        let err = DiskManager::open_in(&fs, Path::new("a.rdb")).unwrap_err();
        assert!(err.to_string().contains("run `rustdb upgrade"), "{err}");
        assert_eq!(fs.read("a.rdb").unwrap(), before);
        let disk = DiskManager::open_any_version(&fs, Path::new("a.rdb")).unwrap();
        assert_eq!(disk.header().format_version, 2);
    }

    #[test]
    fn extra_page_from_an_interrupted_format_2_allocation_is_removed() {
        let fs = MemFs::new();
        format_2_file(&fs, 1);
        let mut bytes = fs.read("a.rdb").unwrap();
        let mut extra = Page::new(PageId(2), PageType::Table);
        bytes.extend_from_slice(extra.seal());
        fs.write("a.rdb", bytes.clone());
        let disk = DiskManager::open_any_version(&fs, Path::new("a.rdb")).unwrap();
        assert_eq!(disk.page_count(), 2);
        drop(disk);
        assert_eq!(fs.read("a.rdb").unwrap().len(), 2 * PAGE_SIZE);

        // An invalid extra page, or two, are damage and the file is left alone.
        let mut bad = bytes[..2 * PAGE_SIZE].to_vec();
        bad.extend_from_slice(&[0u8; PAGE_SIZE]);
        fs.write("a.rdb", bad.clone());
        let err = DiskManager::open_any_version(&fs, Path::new("a.rdb")).unwrap_err();
        assert!(err.to_string().contains("one page more"), "{err}");
        assert_eq!(fs.read("a.rdb").unwrap(), bad);
        let mut two = bytes.clone();
        two.extend_from_slice(extra.seal());
        fs.write("a.rdb", two);
        let err = DiskManager::open_any_version(&fs, Path::new("a.rdb")).unwrap_err();
        assert!(err.to_string().contains("header says 2 pages"), "{err}");
    }
}
