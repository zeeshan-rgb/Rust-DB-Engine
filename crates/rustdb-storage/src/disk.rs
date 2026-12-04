//! The database file: creating and opening it, reading and writing pages, and the
//! free-page list.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use rustdb_common::{debug, Error, Result, PAGE_SIZE};

use crate::bytes::{get_u32, put_u32};
use crate::header::DatabaseHeader;
use crate::page::{Page, PageId, PageType};

/// Content offset of the "next free page" pointer in a free page.
const NEXT_FREE_AT: usize = 0;

/// Owns one open database file.
#[derive(Debug)]
pub struct DiskManager {
    file: File,
    path: PathBuf,
    header: DatabaseHeader,
}

/// Result of [`DiskManager::verify`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageReport {
    pub page_count: u32,
    pub pages_by_type: HashMap<PageType, u32>,
    pub free_list_length: u32,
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
        let mut disk = DiskManager {
            file,
            path,
            header: DatabaseHeader::new(),
        };
        disk.write_header()?;
        disk.sync()?;
        debug!("created {}", disk.path.display());
        Ok(disk)
    }

    /// Opens an existing database file after checking that it is a valid RustDB file.
    pub fn open(path: impl AsRef<Path>) -> Result<DiskManager> {
        let path = path.as_ref().to_path_buf();
        let mut file = OpenOptions::new().read(true).write(true).open(&path)?;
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
        let expected = header.page_count as u64 * PAGE_SIZE as u64;
        if expected != len {
            return Err(Error::Corrupt(format!(
                "header says {} pages ({expected} bytes) but the file is {len} bytes",
                header.page_count
            )));
        }
        debug!("opened {} ({} pages)", path.display(), header.page_count);
        Ok(DiskManager { file, path, header })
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
        read_raw(&mut self.file, id)
    }

    /// Writes one page (not page 0, which only the disk manager writes).
    pub fn write_page(&mut self, page: &mut Page) -> Result<()> {
        let id = page.id();
        if id == PageId::HEADER {
            return Err(Error::InvalidInput(
                "page 0 is the database header and cannot be written directly".into(),
            ));
        }
        self.check_in_file(id)?;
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
        let id = match self.header.first_free {
            Some(free_id) => {
                let free = self.read_page(free_id)?;
                if free.page_type() != PageType::Free {
                    return Err(Error::Corrupt(format!(
                        "free list points to page {free_id}, which has type {:?}",
                        free.page_type()
                    )));
                }
                self.header.first_free = self.next_free(&free)?;
                free_id
            }
            None => {
                let id = self.header.page_count;
                if id == u32::MAX {
                    return Err(Error::InvalidInput("database file is full".into()));
                }
                self.header.page_count += 1;
                PageId(id)
            }
        };
        let mut page = Page::new(id, page_type);
        self.write_raw(&mut page)?;
        self.write_header()?;
        debug!("allocated page {id} as {page_type:?}");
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
        let mut page = Page::new(id, PageType::Free);
        put_u32(
            page.content_mut(),
            NEXT_FREE_AT,
            self.header.first_free.map_or(0, |p| p.0),
        );
        self.write_raw(&mut page)?;
        self.header.first_free = Some(id);
        self.write_header()?;
        debug!("freed page {id}");
        Ok(())
    }

    /// Records where the table catalog starts (used from Phase 3).
    pub fn set_catalog_root(&mut self, root: Option<PageId>) -> Result<()> {
        if let Some(id) = root {
            if id == PageId::HEADER {
                return Err(Error::InvalidInput("catalog root cannot be page 0".into()));
            }
            self.check_in_file(id)?;
        }
        self.header.catalog_root = root;
        self.write_header()
    }

    /// Forces everything written so far onto the disk (fsync).
    pub fn sync(&mut self) -> Result<()> {
        self.file.sync_all()?;
        Ok(())
    }

    /// Reads every page and checks the free list. Returns the first problem found.
    pub fn verify(&mut self) -> Result<StorageReport> {
        let mut pages_by_type = HashMap::new();
        for n in 0..self.header.page_count {
            let page = self.read_page(PageId(n))?;
            if n > 0 && page.page_type() == PageType::Header {
                return Err(Error::Corrupt(format!("page {n} is a second header page")));
            }
            *pages_by_type.entry(page.page_type()).or_insert(0) += 1;
        }

        let mut free_list_length = 0u32;
        let mut current = self.header.first_free;
        while let Some(id) = current {
            free_list_length += 1;
            if free_list_length > self.header.page_count {
                return Err(Error::Corrupt("free list contains a loop".into()));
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
        let marked_free = pages_by_type.get(&PageType::Free).copied().unwrap_or(0);
        if marked_free != free_list_length {
            return Err(Error::Corrupt(format!(
                "{marked_free} pages are marked free but the free list has {free_list_length}"
            )));
        }

        Ok(StorageReport {
            page_count: self.header.page_count,
            pages_by_type,
            free_list_length,
        })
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

    fn write_header(&mut self) -> Result<()> {
        let mut page = self.header.to_page();
        self.write_raw(&mut page)
    }

    fn write_raw(&mut self, page: &mut Page) -> Result<()> {
        self.file.seek(SeekFrom::Start(page.id().file_offset()))?;
        self.file.write_all(page.seal())?;
        Ok(())
    }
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
}
