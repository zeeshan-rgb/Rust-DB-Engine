//! The database header stored in page 0.
//!
//! Offsets below are relative to the page content (which starts at file offset 24):
//!
//! | content offset | file offset | size | field                      |
//! |----------------|-------------|------|----------------------------|
//! | 0              | 24          | 8    | magic `RUSTDB\0\0`         |
//! | 8              | 32          | 4    | format version             |
//! | 12             | 36          | 4    | page size                  |
//! | 16             | 40          | 4    | page count                 |
//! | 20             | 44          | 4    | first free page (0 = none) |
//! | 24             | 48          | 4    | catalog root (0 = none)    |
//! | 28..4072       | 52..4096    |      | reserved, must be zero     |

use rustdb_common::{Error, Result, FORMAT_VERSION, OLDEST_UPGRADABLE_VERSION, PAGE_SIZE};

use crate::bytes::{get_u32, put_u32};
use crate::page::{Page, PageId, PageType};

/// Identifies a RustDB file.
pub const MAGIC: [u8; 8] = *b"RUSTDB\0\0";

const MAGIC_AT: usize = 0;
const VERSION_AT: usize = 8;
const PAGE_SIZE_AT: usize = 12;
const PAGE_COUNT_AT: usize = 16;
const FIRST_FREE_AT: usize = 20;
const CATALOG_ROOT_AT: usize = 24;
/// First byte of the reserved area; everything from here to the end must be zero.
const RESERVED_FROM: usize = 28;

/// What page 0 says about the whole file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DatabaseHeader {
    /// File format version. [`FORMAT_VERSION`] for every file this build writes; an
    /// older one only while `rustdb upgrade` converts the file.
    pub format_version: u32,
    /// Number of pages in the file, including page 0.
    pub page_count: u32,
    /// Head of the free-page list.
    pub first_free: Option<PageId>,
    /// First page of the table catalog (used from Phase 3).
    pub catalog_root: Option<PageId>,
}

impl DatabaseHeader {
    /// Header of a brand-new file that only contains page 0.
    pub fn new() -> DatabaseHeader {
        DatabaseHeader {
            format_version: FORMAT_VERSION,
            page_count: 1,
            first_free: None,
            catalog_root: None,
        }
    }

    /// Builds page 0 holding this header.
    pub fn to_page(&self) -> Page {
        let mut page = Page::new(PageId::HEADER, PageType::Header);
        let c = page.content_mut();
        c[MAGIC_AT..MAGIC_AT + 8].copy_from_slice(&MAGIC);
        put_u32(c, VERSION_AT, self.format_version);
        put_u32(c, PAGE_SIZE_AT, PAGE_SIZE as u32);
        put_u32(c, PAGE_COUNT_AT, self.page_count);
        put_u32(c, FIRST_FREE_AT, self.first_free.map_or(0, |p| p.0));
        put_u32(c, CATALOG_ROOT_AT, self.catalog_root.map_or(0, |p| p.0));
        page
    }

    /// Reads and validates the header from page 0. Accepts the current format version
    /// and the older ones `rustdb upgrade` converts; the disk manager decides whether
    /// an older version may be opened.
    pub fn from_page(page: &Page) -> Result<DatabaseHeader> {
        if page.page_type() != PageType::Header {
            return Err(Error::Corrupt(format!(
                "page 0 has type {:?}, expected Header",
                page.page_type()
            )));
        }
        let c = page.content();
        if c[MAGIC_AT..MAGIC_AT + 8] != MAGIC {
            return Err(Error::Corrupt(
                "not a RustDB file (wrong magic bytes)".into(),
            ));
        }
        let version = get_u32(c, VERSION_AT);
        if !(OLDEST_UPGRADABLE_VERSION..=FORMAT_VERSION).contains(&version) {
            return Err(Error::Corrupt(format!(
                "unsupported file format version {version} (this build reads version \
                 {FORMAT_VERSION} and upgrades versions {OLDEST_UPGRADABLE_VERSION} to {})",
                FORMAT_VERSION - 1
            )));
        }
        let page_size = get_u32(c, PAGE_SIZE_AT);
        if page_size as usize != PAGE_SIZE {
            return Err(Error::Corrupt(format!(
                "unsupported page size {page_size} (expected {PAGE_SIZE})"
            )));
        }
        let page_count = get_u32(c, PAGE_COUNT_AT);
        if page_count == 0 {
            return Err(Error::Corrupt("header says the file has 0 pages".into()));
        }
        if c[RESERVED_FROM..].iter().any(|&b| b != 0) {
            return Err(Error::Corrupt(
                "reserved bytes in the database header are not zero".into(),
            ));
        }
        let first_free = optional_page(c, FIRST_FREE_AT, page_count, "first free page")?;
        let catalog_root = optional_page(c, CATALOG_ROOT_AT, page_count, "catalog root")?;
        Ok(DatabaseHeader {
            format_version: version,
            page_count,
            first_free,
            catalog_root,
        })
    }
}

impl Default for DatabaseHeader {
    fn default() -> Self {
        Self::new()
    }
}

/// Reads a page pointer where 0 means "none", checking it is inside the file.
fn optional_page(c: &[u8], at: usize, page_count: u32, what: &str) -> Result<Option<PageId>> {
    match get_u32(c, at) {
        0 => Ok(None),
        n if n < page_count => Ok(Some(PageId(n))),
        n => Err(Error::Corrupt(format!(
            "{what} is page {n}, but the file has only {page_count} pages"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_round_trips() {
        let header = DatabaseHeader {
            format_version: FORMAT_VERSION,
            page_count: 10,
            first_free: Some(PageId(4)),
            catalog_root: Some(PageId(1)),
        };
        assert_eq!(
            DatabaseHeader::from_page(&header.to_page()).unwrap(),
            header
        );
    }

    #[test]
    fn magic_is_at_file_offset_24() {
        let mut page = DatabaseHeader::new().to_page();
        assert_eq!(&page.seal()[24..32], b"RUSTDB\0\0");
    }

    #[test]
    fn wrong_magic_is_rejected() {
        let mut page = DatabaseHeader::new().to_page();
        page.content_mut()[0] = b'X';
        let err = DatabaseHeader::from_page(&page).unwrap_err();
        assert!(err.to_string().contains("magic"), "{err}");
    }

    #[test]
    fn newer_version_is_rejected() {
        let mut page = DatabaseHeader::new().to_page();
        put_u32(page.content_mut(), VERSION_AT, FORMAT_VERSION + 1);
        let err = DatabaseHeader::from_page(&page).unwrap_err();
        assert!(
            err.to_string().contains("unsupported file format version"),
            "{err}"
        );
    }

    #[test]
    fn older_version_is_rejected() {
        let mut page = DatabaseHeader::new().to_page();
        put_u32(page.content_mut(), VERSION_AT, 0);
        let err = DatabaseHeader::from_page(&page).unwrap_err();
        assert!(err.to_string().contains("version 0"), "{err}");
    }

    #[test]
    fn upgradable_version_is_read_with_its_number() {
        let mut header = DatabaseHeader::new();
        header.format_version = OLDEST_UPGRADABLE_VERSION;
        let read = DatabaseHeader::from_page(&header.to_page()).unwrap();
        assert_eq!(read.format_version, 1);
        assert_eq!(DatabaseHeader::new().format_version, 2);
    }

    #[test]
    fn wrong_page_size_is_rejected() {
        let mut page = DatabaseHeader::new().to_page();
        put_u32(page.content_mut(), PAGE_SIZE_AT, 8192);
        let err = DatabaseHeader::from_page(&page).unwrap_err();
        assert!(err.to_string().contains("page size 8192"), "{err}");
    }

    #[test]
    fn zero_page_count_is_rejected() {
        let mut page = DatabaseHeader::new().to_page();
        put_u32(page.content_mut(), PAGE_COUNT_AT, 0);
        assert!(DatabaseHeader::from_page(&page).is_err());
    }

    #[test]
    fn largest_page_count_is_accepted() {
        let header = DatabaseHeader {
            format_version: FORMAT_VERSION,
            page_count: u32::MAX,
            first_free: Some(PageId(u32::MAX - 1)),
            catalog_root: None,
        };
        assert_eq!(
            DatabaseHeader::from_page(&header.to_page()).unwrap(),
            header
        );
    }

    #[test]
    fn nonzero_reserved_area_is_rejected() {
        for at in [RESERVED_FROM, 1000, crate::PAGE_CONTENT_SIZE - 1] {
            let mut page = DatabaseHeader::new().to_page();
            page.content_mut()[at] = 1;
            let err = DatabaseHeader::from_page(&page).unwrap_err();
            assert!(err.to_string().contains("reserved bytes"), "{err}");
        }
    }

    #[test]
    fn catalog_root_outside_file_is_rejected() {
        let mut page = DatabaseHeader::new().to_page();
        put_u32(page.content_mut(), CATALOG_ROOT_AT, 1);
        assert!(DatabaseHeader::from_page(&page).is_err());
    }

    #[test]
    fn free_pointer_outside_file_is_rejected() {
        let mut page = DatabaseHeader::new().to_page();
        put_u32(page.content_mut(), FIRST_FREE_AT, 9);
        assert!(matches!(
            DatabaseHeader::from_page(&page),
            Err(Error::Corrupt(_))
        ));
    }

    #[test]
    fn non_header_page_is_rejected() {
        let page = Page::new(PageId::HEADER, PageType::Table);
        assert!(DatabaseHeader::from_page(&page).is_err());
    }
}
