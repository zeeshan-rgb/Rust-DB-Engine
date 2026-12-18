//! The database file: creating and opening it, reading and writing pages, and the
//! free-page list.
//!
//! **Write order.** Operations that change two pages write them in an order chosen so
//! that, if the process stops between the two writes, the file still opens and no page
//! can ever be handed out twice. The worst result is an *orphaned* free page (marked
//! free but not on the free list): 4 KB of wasted space that `verify` reports.
//! See docs/phase2/STORAGE_ENGINE_DESIGN.md, "Crash behaviour".

use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use rustdb_common::{debug, warn, Error, Result, FORMAT_VERSION, PAGE_SIZE};

use crate::bytes::{get_u32, put_u32};
use crate::header::DatabaseHeader;
use crate::page::{Page, PageId, PageType};

/// Content offset of the "next free page" pointer in a free page.
const NEXT_FREE_AT: usize = 0;

/// Owns one open database file. The file is locked for exclusive use while open.
#[derive(Debug)]
pub struct DiskManager {
    file: File,
    path: PathBuf,
    header: DatabaseHeader,
    /// Test-only fault injection: simulates the process stopping mid-operation.
    #[cfg(test)]
    fault: Option<Fault>,
}

/// Test-only: after `writes_allowed` more page writes, every write fails. If `tear` is
/// set, the first failing write leaves half a page on disk (a torn write).
#[cfg(test)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct Fault {
    pub writes_allowed: usize,
    pub tear: bool,
}

/// Result of [`DiskManager::verify`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageReport {
    pub page_count: u32,
    pub pages_by_type: HashMap<PageType, u32>,
    pub free_list_length: u32,
    /// Pages marked free that are not on the free list. An interrupted `free` or
    /// `allocate` can leave these behind. They are harmless (nothing uses them and
    /// they are never handed out) but their space is not reused yet.
    pub orphaned_free_pages: Vec<PageId>,
}

impl DiskManager {
    /// Creates a new database file containing only the header page.
    /// Fails if the file already exists.
    pub fn create(path: impl AsRef<Path>) -> Result<DiskManager> {
        let path = path.as_ref().to_path_buf();
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|e| {
                if e.kind() == ErrorKind::AlreadyExists {
                    Error::InvalidInput(format!("{} already exists", path.display()))
                } else {
                    Error::Io(e)
                }
            })?;
        lock_exclusive(&file, &path)?;
        let mut disk = DiskManager::from_parts(file, path, DatabaseHeader::new());
        disk.write_header(DatabaseHeader::new())?;
        disk.sync()?;
        debug!("created {}", disk.path.display());
        Ok(disk)
    }

    /// Opens an existing database file after checking that it is a valid RustDB file.
    ///
    /// A file of an older format version that `rustdb upgrade` converts is refused
    /// with a hint, and nothing is written to it.
    pub fn open(path: impl AsRef<Path>) -> Result<DiskManager> {
        DiskManager::open_file(path.as_ref(), false)
    }

    /// Opens a file of the current format version or an older one that can be
    /// upgraded. Only the upgrade uses this; it ends with
    /// [`DiskManager::set_current_format_version`].
    pub fn open_for_upgrade(path: impl AsRef<Path>) -> Result<DiskManager> {
        DiskManager::open_file(path.as_ref(), true)
    }

    fn open_file(path: &Path, allow_older: bool) -> Result<DiskManager> {
        let path = path.to_path_buf();
        let mut file = OpenOptions::new().read(true).write(true).open(&path)?;
        lock_exclusive(&file, &path)?;
        let len = file.metadata()?.len();
        if len < PAGE_SIZE as u64 {
            return Err(Error::Corrupt(format!(
                "file is {len} bytes, smaller than one page"
            )));
        }
        if len % PAGE_SIZE as u64 != 0 {
            return Err(Error::Corrupt(format!(
                "file length {len} is not a multiple of the page size {PAGE_SIZE}"
            )));
        }
        let page0 = read_raw(&mut file, PageId::HEADER)?;
        let header = DatabaseHeader::from_page(&page0)?;
        // Before anything below writes to the file.
        if header.format_version != FORMAT_VERSION && !allow_older {
            let shown = path.display();
            return Err(Error::InvalidInput(format!(
                "{shown} uses file format {}; run `rustdb upgrade {shown}` to convert it \
                 to format {FORMAT_VERSION}",
                header.format_version
            )));
        }
        let expected = header.page_count as u64 * PAGE_SIZE as u64;
        if len == expected + PAGE_SIZE as u64 && header.page_count < u32::MAX {
            remove_interrupted_allocation(&mut file, &path, header.page_count)?;
        } else if len != expected {
            return Err(Error::Corrupt(format!(
                "header says {} pages ({expected} bytes) but the file is {len} bytes",
                header.page_count
            )));
        }
        debug!("opened {} ({} pages)", path.display(), header.page_count);
        Ok(DiskManager::from_parts(file, path, header))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn header(&self) -> &DatabaseHeader {
        &self.header
    }

    pub fn page_count(&self) -> u32 {
        self.header.page_count
    }

    /// Reads and validates one page.
    pub fn read_page(&mut self, id: PageId) -> Result<Page> {
        self.check_in_file(id)?;
        let page = read_raw(&mut self.file, id)?;
        let is_header = page.page_type() == PageType::Header;
        if is_header != (id == PageId::HEADER) {
            return Err(Error::Corrupt(format!(
                "page {id} has type {:?}; only page 0 may be the header",
                page.page_type()
            )));
        }
        Ok(page)
    }

    /// Writes one data page. The page must already be allocated: page 0 and pages of
    /// type `Header` or `Free` are managed only by the disk manager and are refused.
    pub fn write_page(&mut self, page: &mut Page) -> Result<()> {
        let id = page.id();
        if id == PageId::HEADER {
            return Err(Error::InvalidInput(
                "page 0 is the database header and cannot be written directly".into(),
            ));
        }
        self.check_in_file(id)?;
        if matches!(page.page_type(), PageType::Header | PageType::Free) {
            return Err(Error::InvalidInput(format!(
                "page {id} has type {:?}, which only the storage engine may write",
                page.page_type()
            )));
        }
        self.write_raw(page)
    }

    /// Returns a zeroed page of `page_type`, reusing a free page if there is one and
    /// growing the file otherwise. The page is already written to disk.
    pub fn allocate_page(&mut self, page_type: PageType) -> Result<Page> {
        if page_type == PageType::Header || page_type == PageType::Free {
            return Err(Error::InvalidInput(format!(
                "cannot allocate a page of type {page_type:?}"
            )));
        }
        let page = match self.header.first_free {
            Some(free_id) => {
                let free = self.read_page(free_id)?;
                if free.page_type() != PageType::Free {
                    return Err(Error::Corrupt(format!(
                        "free list points to page {free_id}, which has type {:?}",
                        free.page_type()
                    )));
                }
                let next = self.next_free(&free)?;
                // Header first. Stopping after it leaves page `free_id` marked free but
                // off the list (orphaned, harmless). Writing the page first would leave
                // the list pointing at a page in use, which could be handed out twice.
                let mut header = self.header;
                header.first_free = next;
                self.write_header(header)?;
                let mut page = Page::new(free_id, page_type);
                self.write_raw(&mut page)?;
                page
            }
            None => {
                let id = next_page_id(self.header.page_count)?;
                // Page first. Stopping after it leaves one page past the end that the
                // header does not count; `open` removes it.
                let mut page = Page::new(id, page_type);
                self.write_raw(&mut page)?;
                let mut header = self.header;
                header.page_count += 1;
                self.write_header(header)?;
                page
            }
        };
        debug!("allocated page {} as {page_type:?}", page.id());
        Ok(page)
    }

    /// Puts a page on the free list so it can be reused.
    pub fn free_page(&mut self, id: PageId) -> Result<()> {
        if id == PageId::HEADER {
            return Err(Error::InvalidInput("page 0 cannot be freed".into()));
        }
        self.check_in_file(id)?;
        if self.read_page(id)?.page_type() == PageType::Free {
            return Err(Error::InvalidInput(format!("page {id} is already free")));
        }
        // Page first. Stopping after it leaves the page orphaned (marked free but not
        // on the list); the list itself stays correct.
        let mut page = Page::new(id, PageType::Free);
        put_u32(
            page.content_mut(),
            NEXT_FREE_AT,
            self.header.first_free.map_or(0, |p| p.0),
        );
        self.write_raw(&mut page)?;
        let mut header = self.header;
        header.first_free = Some(id);
        self.write_header(header)?;
        debug!("freed page {id}");
        Ok(())
    }

    /// Records where the table catalog starts (used from Phase 3). The page must be an
    /// allocated data page.
    pub fn set_catalog_root(&mut self, root: Option<PageId>) -> Result<()> {
        if let Some(id) = root {
            if id == PageId::HEADER {
                return Err(Error::InvalidInput("catalog root cannot be page 0".into()));
            }
            self.check_in_file(id)?;
            if self.read_page(id)?.page_type() == PageType::Free {
                return Err(Error::InvalidInput(format!(
                    "catalog root cannot be page {id}, which is free"
                )));
            }
        }
        let mut header = self.header;
        header.catalog_root = root;
        self.write_header(header)
    }

    /// Writes the current format version into page 0: the last step of an upgrade,
    /// after everything the new version needs is on disk.
    pub fn set_current_format_version(&mut self) -> Result<()> {
        let mut header = self.header;
        header.format_version = FORMAT_VERSION;
        self.write_header(header)?;
        self.sync()
    }

    /// Forces everything written so far onto the disk (fsync).
    pub fn sync(&mut self) -> Result<()> {
        self.file.sync_all()?;
        Ok(())
    }

    /// Reads every page and checks the free list. Returns the first problem found.
    pub fn verify(&mut self) -> Result<StorageReport> {
        let mut pages_by_type = HashMap::new();
        let mut marked_free = Vec::new();
        for n in 0..self.header.page_count {
            let page = self.read_page(PageId(n))?;
            if page.page_type() == PageType::Free {
                marked_free.push(page.id());
            }
            *pages_by_type.entry(page.page_type()).or_insert(0) += 1;
        }

        let mut on_list = HashSet::new();
        let mut current = self.header.first_free;
        while let Some(id) = current {
            if !on_list.insert(id) {
                return Err(Error::Corrupt(format!(
                    "free list reaches page {id} twice (the list loops)"
                )));
            }
            let page = self.read_page(id)?;
            if page.page_type() != PageType::Free {
                return Err(Error::Corrupt(format!(
                    "free list contains page {id}, which has type {:?}",
                    page.page_type()
                )));
            }
            current = self.next_free(&page)?;
        }

        if let Some(root) = self.header.catalog_root {
            if marked_free.contains(&root) {
                return Err(Error::Corrupt(format!(
                    "catalog root is page {root}, which is free"
                )));
            }
        }

        let orphaned_free_pages: Vec<PageId> = marked_free
            .into_iter()
            .filter(|id| !on_list.contains(id))
            .collect();
        if !orphaned_free_pages.is_empty() {
            warn!(
                "{} free pages are not on the free list: {orphaned_free_pages:?}",
                orphaned_free_pages.len()
            );
        }

        Ok(StorageReport {
            page_count: self.header.page_count,
            pages_by_type,
            free_list_length: on_list.len() as u32,
            orphaned_free_pages,
        })
    }

    fn from_parts(file: File, path: PathBuf, header: DatabaseHeader) -> DiskManager {
        DiskManager {
            file,
            path,
            header,
            #[cfg(test)]
            fault: None,
        }
    }

    fn next_free(&self, free: &Page) -> Result<Option<PageId>> {
        match get_u32(free.content(), NEXT_FREE_AT) {
            0 => Ok(None),
            n if n < self.header.page_count => Ok(Some(PageId(n))),
            n => Err(Error::Corrupt(format!(
                "free page {} points to page {n}, outside the file",
                free.id()
            ))),
        }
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

    /// Writes `header` to page 0, and only then makes it the in-memory header, so the
    /// two never disagree after a failed write.
    fn write_header(&mut self, header: DatabaseHeader) -> Result<()> {
        let mut page = header.to_page();
        self.write_raw(&mut page)?;
        self.header = header;
        Ok(())
    }

    fn write_raw(&mut self, page: &mut Page) -> Result<()> {
        let offset = page.id().file_offset();
        let bytes = page.seal();
        #[cfg(test)]
        if let Some(fault) = self.fault.as_mut() {
            if fault.writes_allowed == 0 {
                if fault.tear {
                    fault.tear = false;
                    self.file.seek(SeekFrom::Start(offset))?;
                    self.file.write_all(&bytes[..PAGE_SIZE / 2])?;
                }
                return Err(Error::Io(std::io::Error::other("simulated crash")));
            }
            fault.writes_allowed -= 1;
        }
        self.file.seek(SeekFrom::Start(offset))?;
        self.file.write_all(bytes)?;
        Ok(())
    }

    /// Test-only: make page writes fail after `writes_allowed` more writes.
    #[cfg(test)]
    pub(crate) fn inject_fault(&mut self, writes_allowed: usize, tear: bool) {
        self.fault = Some(Fault {
            writes_allowed,
            tear,
        });
    }

    #[cfg(test)]
    pub(crate) fn clear_fault(&mut self) {
        self.fault = None;
    }

    /// Test-only: write any page with no checks, to build damaged files.
    #[cfg(test)]
    pub(crate) fn write_unchecked(&mut self, page: &mut Page) -> Result<()> {
        self.write_raw(page)
    }
}

/// The number the next page added to the file gets, if there is one.
fn next_page_id(page_count: u32) -> Result<PageId> {
    if page_count == u32::MAX {
        return Err(Error::InvalidInput(format!(
            "database file is full: page numbers are 32-bit, so a file holds at most {} pages",
            u32::MAX
        )));
    }
    Ok(PageId(page_count))
}

/// Takes the OS lock that stops a second handle from opening the same file.
fn lock_exclusive(file: &File, path: &Path) -> Result<()> {
    match file.try_lock() {
        Ok(()) => Ok(()),
        Err(TryLockError::WouldBlock) => Err(Error::Locked(format!(
            "{} is already open in another RustDB handle or process",
            path.display()
        ))),
        Err(TryLockError::Error(e)) => Err(Error::Io(e)),
    }
}

/// Removes the one page past the end that an interrupted allocation can leave
/// (see `allocate_page`). Only a complete, valid page numbered `page_count` is
/// removed; anything else is reported as damage.
fn remove_interrupted_allocation(file: &mut File, path: &Path, page_count: u32) -> Result<()> {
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
    file.sync_all()?;
    Ok(())
}

fn read_raw(file: &mut File, id: PageId) -> Result<Page> {
    let mut bytes = Box::new([0u8; PAGE_SIZE]);
    file.seek(SeekFrom::Start(id.file_offset()))?;
    file.read_exact(&mut bytes[..]).map_err(|e| {
        if e.kind() == ErrorKind::UnexpectedEof {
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
    use crate::testutil::TempDir;

    #[test]
    fn create_then_open() {
        let dir = TempDir::new();
        let path = dir.file("a.rdb");
        DiskManager::create(&path).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), PAGE_SIZE as u64);
        let disk = DiskManager::open(&path).unwrap();
        assert_eq!(disk.page_count(), 1);
        assert_eq!(*disk.header(), DatabaseHeader::new());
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
    fn page_zero_cannot_be_written_or_freed() {
        let dir = TempDir::new();
        let mut disk = DiskManager::create(dir.file("a.rdb")).unwrap();
        let mut page = Page::new(PageId::HEADER, PageType::Table);
        assert!(disk.write_page(&mut page).is_err());
        assert!(disk.free_page(PageId::HEADER).is_err());
    }

    #[test]
    fn pages_beyond_the_end_are_rejected() {
        let dir = TempDir::new();
        let mut disk = DiskManager::create(dir.file("a.rdb")).unwrap();
        assert!(matches!(
            disk.read_page(PageId(1)),
            Err(Error::InvalidInput(_))
        ));
        let mut page = Page::new(PageId(5), PageType::Table);
        assert!(disk.write_page(&mut page).is_err());
    }

    #[test]
    fn allocate_grows_the_file() {
        let dir = TempDir::new();
        let path = dir.file("a.rdb");
        let mut disk = DiskManager::create(&path).unwrap();
        let a = disk.allocate_page(PageType::Table).unwrap();
        let b = disk.allocate_page(PageType::Table).unwrap();
        assert_eq!((a.id(), b.id()), (PageId(1), PageId(2)));
        assert_eq!(disk.page_count(), 3);
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            3 * PAGE_SIZE as u64
        );
    }

    #[test]
    fn freed_pages_are_reused_newest_first() {
        let dir = TempDir::new();
        let mut disk = DiskManager::create(dir.file("a.rdb")).unwrap();
        for _ in 0..4 {
            disk.allocate_page(PageType::Table).unwrap();
        }
        disk.free_page(PageId(2)).unwrap();
        disk.free_page(PageId(3)).unwrap();
        assert_eq!(disk.verify().unwrap().free_list_length, 2);

        assert_eq!(disk.allocate_page(PageType::Table).unwrap().id(), PageId(3));
        assert_eq!(disk.allocate_page(PageType::Table).unwrap().id(), PageId(2));
        assert_eq!(disk.allocate_page(PageType::Table).unwrap().id(), PageId(5));
        assert_eq!(disk.verify().unwrap().free_list_length, 0);
    }

    #[test]
    fn reused_page_is_zeroed() {
        let dir = TempDir::new();
        let mut disk = DiskManager::create(dir.file("a.rdb")).unwrap();
        let mut page = disk.allocate_page(PageType::Table).unwrap();
        page.content_mut()[100] = 0xAB;
        disk.write_page(&mut page).unwrap();
        disk.free_page(page.id()).unwrap();
        let again = disk.allocate_page(PageType::Metadata).unwrap();
        assert_eq!(again.id(), page.id());
        let read = disk.read_page(again.id()).unwrap();
        assert_eq!(read.page_type(), PageType::Metadata);
        assert!(read.content().iter().all(|&b| b == 0));
    }

    #[test]
    fn double_free_is_rejected() {
        let dir = TempDir::new();
        let mut disk = DiskManager::create(dir.file("a.rdb")).unwrap();
        let id = disk.allocate_page(PageType::Table).unwrap().id();
        disk.free_page(id).unwrap();
        let err = disk.free_page(id).unwrap_err();
        assert!(err.to_string().contains("already free"), "{err}");
    }

    #[test]
    fn free_list_survives_reopen() {
        let dir = TempDir::new();
        let path = dir.file("a.rdb");
        {
            let mut disk = DiskManager::create(&path).unwrap();
            for _ in 0..3 {
                disk.allocate_page(PageType::Table).unwrap();
            }
            disk.free_page(PageId(2)).unwrap();
            disk.sync().unwrap();
        }
        let mut disk = DiskManager::open(&path).unwrap();
        assert_eq!(disk.header().first_free, Some(PageId(2)));
        assert_eq!(disk.allocate_page(PageType::Table).unwrap().id(), PageId(2));
    }

    #[test]
    fn catalog_root_is_stored() {
        let dir = TempDir::new();
        let path = dir.file("a.rdb");
        {
            let mut disk = DiskManager::create(&path).unwrap();
            let id = disk.allocate_page(PageType::Metadata).unwrap().id();
            disk.set_catalog_root(Some(id)).unwrap();
        }
        let disk = DiskManager::open(&path).unwrap();
        assert_eq!(disk.header().catalog_root, Some(PageId(1)));
    }

    #[test]
    fn verify_counts_page_types() {
        let dir = TempDir::new();
        let mut disk = DiskManager::create(dir.file("a.rdb")).unwrap();
        disk.allocate_page(PageType::Metadata).unwrap();
        disk.allocate_page(PageType::Table).unwrap();
        disk.allocate_page(PageType::Table).unwrap();
        let report = disk.verify().unwrap();
        assert_eq!(report.page_count, 4);
        assert_eq!(report.pages_by_type[&PageType::Header], 1);
        assert_eq!(report.pages_by_type[&PageType::Metadata], 1);
        assert_eq!(report.pages_by_type[&PageType::Table], 2);
    }

    #[test]
    fn cannot_allocate_header_or_free_pages() {
        let dir = TempDir::new();
        let mut disk = DiskManager::create(dir.file("a.rdb")).unwrap();
        assert!(disk.allocate_page(PageType::Header).is_err());
        assert!(disk.allocate_page(PageType::Free).is_err());
    }

    // ---- Added in the Phase 2 audit ----

    /// A free page whose "next" pointer is `next` (0 = end of list).
    fn free_page_pointing_to(id: u32, next: u32) -> Page {
        let mut page = Page::new(PageId(id), PageType::Free);
        put_u32(page.content_mut(), NEXT_FREE_AT, next);
        page
    }

    /// A database with `n` allocated table pages (pages 1..=n).
    fn disk_with_pages(dir: &TempDir, n: u32) -> DiskManager {
        let mut disk = DiskManager::create(dir.file("a.rdb")).unwrap();
        for _ in 0..n {
            disk.allocate_page(PageType::Table).unwrap();
        }
        disk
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

    #[test]
    fn page_count_matches_file_length_after_every_operation() {
        let dir = TempDir::new();
        let path = dir.file("a.rdb");
        let mut disk = DiskManager::create(&path).unwrap();
        let len = |p: &Path| std::fs::metadata(p).unwrap().len();
        for i in 0..10u32 {
            let id = disk.allocate_page(PageType::Table).unwrap().id();
            if i % 3 == 0 {
                disk.free_page(id).unwrap();
            }
            assert_eq!(
                len(&path),
                disk.page_count() as u64 * PAGE_SIZE as u64,
                "after step {i}"
            );
        }
        let report = disk.verify().unwrap();
        assert!(report.orphaned_free_pages.is_empty());
    }

    #[test]
    fn write_page_refuses_free_and_header_types() {
        let dir = TempDir::new();
        let mut disk = disk_with_pages(&dir, 1);
        let mut free = Page::new(PageId(1), PageType::Free);
        assert!(matches!(
            disk.write_page(&mut free),
            Err(Error::InvalidInput(_))
        ));
        let mut header = Page::new(PageId(1), PageType::Header);
        assert!(disk.write_page(&mut header).is_err());
        assert_eq!(
            disk.read_page(PageId(1)).unwrap().page_type(),
            PageType::Table
        );
    }

    #[test]
    fn second_header_page_is_rejected_on_read() {
        let dir = TempDir::new();
        let mut disk = disk_with_pages(&dir, 2);
        disk.write_unchecked(&mut Page::new(PageId(2), PageType::Header))
            .unwrap();
        let err = disk.read_page(PageId(2)).unwrap_err();
        assert!(err.to_string().contains("only page 0"), "{err}");
        assert!(disk.verify().is_err());
    }

    #[test]
    fn catalog_root_must_be_an_allocated_page() {
        let dir = TempDir::new();
        let mut disk = disk_with_pages(&dir, 2);
        disk.free_page(PageId(2)).unwrap();
        assert!(disk.set_catalog_root(Some(PageId(2))).is_err());
        assert!(disk.set_catalog_root(Some(PageId(9))).is_err());
        assert!(disk.set_catalog_root(Some(PageId::HEADER)).is_err());
        disk.set_catalog_root(Some(PageId(1))).unwrap();
        disk.set_catalog_root(None).unwrap();
        assert_eq!(disk.header().catalog_root, None);
    }

    #[test]
    fn free_list_loop_is_detected_and_never_double_allocates() {
        let dir = TempDir::new();
        let mut disk = disk_with_pages(&dir, 3);
        // Build the damaged list 2 -> 3 -> 2.
        disk.write_unchecked(&mut free_page_pointing_to(2, 3))
            .unwrap();
        disk.write_unchecked(&mut free_page_pointing_to(3, 2))
            .unwrap();
        let mut header = *disk.header();
        header.first_free = Some(PageId(2));
        disk.write_header(header).unwrap();

        let err = disk.verify().unwrap_err();
        assert!(err.to_string().contains("twice"), "{err}");

        // Allocation hands out 2 and 3 once each, then reports the damage instead of
        // handing out page 2 again.
        let a = disk.allocate_page(PageType::Table).unwrap().id();
        let b = disk.allocate_page(PageType::Table).unwrap().id();
        assert_eq!((a, b), (PageId(2), PageId(3)));
        assert!(matches!(
            disk.allocate_page(PageType::Table),
            Err(Error::Corrupt(_))
        ));
    }

    #[test]
    fn free_list_pointing_at_page_in_use_is_refused() {
        let dir = TempDir::new();
        let mut disk = disk_with_pages(&dir, 2);
        let mut header = *disk.header();
        header.first_free = Some(PageId(1)); // page 1 is a Table page
        disk.write_header(header).unwrap();

        let err = disk.allocate_page(PageType::Table).unwrap_err();
        assert!(err.to_string().contains("which has type Table"), "{err}");
        assert_eq!(
            disk.header().first_free,
            Some(PageId(1)),
            "header unchanged"
        );
        assert_eq!(disk.page_count(), 3, "nothing allocated");
        assert!(disk.verify().is_err());
    }

    #[test]
    fn free_page_pointing_outside_file_is_rejected() {
        let dir = TempDir::new();
        let mut disk = disk_with_pages(&dir, 2);
        disk.write_unchecked(&mut free_page_pointing_to(2, 99))
            .unwrap();
        let mut header = *disk.header();
        header.first_free = Some(PageId(2));
        disk.write_header(header).unwrap();
        let err = disk.verify().unwrap_err();
        assert!(err.to_string().contains("outside the file"), "{err}");
        assert!(disk.allocate_page(PageType::Table).is_err());
    }

    #[test]
    fn orphaned_free_page_is_reported_not_fatal() {
        let dir = TempDir::new();
        let mut disk = disk_with_pages(&dir, 3);
        // Page 2 marked free but not linked from the header.
        disk.write_unchecked(&mut free_page_pointing_to(2, 0))
            .unwrap();
        let report = disk.verify().unwrap();
        assert_eq!(report.orphaned_free_pages, vec![PageId(2)]);
        assert_eq!(report.free_list_length, 0);
        // The orphan is never handed out.
        assert_eq!(disk.allocate_page(PageType::Table).unwrap().id(), PageId(4));
    }

    #[test]
    fn free_catalog_root_is_reported_by_verify() {
        let dir = TempDir::new();
        let mut disk = disk_with_pages(&dir, 2);
        disk.set_catalog_root(Some(PageId(1))).unwrap();
        disk.write_unchecked(&mut free_page_pointing_to(1, 0))
            .unwrap();
        let err = disk.verify().unwrap_err();
        assert!(err.to_string().contains("catalog root"), "{err}");
    }

    #[test]
    fn failed_header_write_keeps_memory_and_disk_in_step() {
        let dir = TempDir::new();
        let path = dir.file("a.rdb");
        let mut disk = disk_with_pages(&dir, 1);
        disk.inject_fault(0, false);
        assert!(disk.set_catalog_root(Some(PageId(1))).is_err());
        assert_eq!(disk.header().catalog_root, None);
        disk.clear_fault();
        drop(disk);
        assert_eq!(
            DiskManager::open(&path).unwrap().header().catalog_root,
            None
        );
    }

    #[test]
    fn extra_page_from_interrupted_allocation_is_removed_on_open() {
        let dir = TempDir::new();
        let path = dir.file("a.rdb");
        {
            let mut disk = disk_with_pages(&dir, 1);
            // The first of the two writes of a file-growing allocation.
            disk.write_unchecked(&mut Page::new(PageId(2), PageType::Table))
                .unwrap();
        }
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            3 * PAGE_SIZE as u64
        );
        let mut disk = DiskManager::open(&path).unwrap();
        assert_eq!(disk.page_count(), 2);
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            2 * PAGE_SIZE as u64
        );
        assert_eq!(disk.allocate_page(PageType::Table).unwrap().id(), PageId(2));
        disk.verify().unwrap();
    }

    #[test]
    fn invalid_extra_page_is_not_removed() {
        let dir = TempDir::new();
        let path = dir.file("a.rdb");
        drop(disk_with_pages(&dir, 1));
        let mut bytes = std::fs::read(&path).unwrap();
        bytes.extend_from_slice(&[0u8; PAGE_SIZE]);
        std::fs::write(&path, &bytes).unwrap();
        let err = DiskManager::open(&path).unwrap_err();
        assert!(err.to_string().contains("one page more"), "{err}");
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            3 * PAGE_SIZE as u64,
            "file left untouched"
        );
    }

    #[test]
    fn two_extra_pages_are_rejected() {
        let dir = TempDir::new();
        let path = dir.file("a.rdb");
        {
            let mut disk = disk_with_pages(&dir, 1);
            disk.write_unchecked(&mut Page::new(PageId(2), PageType::Table))
                .unwrap();
            disk.write_unchecked(&mut Page::new(PageId(3), PageType::Table))
                .unwrap();
        }
        let err = DiskManager::open(&path).unwrap_err();
        assert!(err.to_string().contains("header says 2 pages"), "{err}");
    }
}
