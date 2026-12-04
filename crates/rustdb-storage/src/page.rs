//! A page: the unit RustDB reads from and writes to disk.
//!
//! Layout of the 24-byte page header (see docs/RUSTDB_STORAGE_FORMAT.md):
//!
//! | offset | size | field                         |
//! |--------|------|-------------------------------|
//! | 0      | 4    | CRC-32 checksum               |
//! | 4      | 4    | page number                   |
//! | 8      | 1    | page type                     |
//! | 9      | 7    | reserved, zero                |
//! | 16     | 8    | log sequence number (Phase 6) |

use std::fmt;

use rustdb_common::{Error, Result, PAGE_HEADER_SIZE, PAGE_SIZE};

use crate::bytes::{get_u32, get_u64, put_u32, put_u64};
use crate::crc32::Crc32;

const OFFSET_CHECKSUM: usize = 0;
const OFFSET_PAGE_ID: usize = 4;
const OFFSET_PAGE_TYPE: usize = 8;
const OFFSET_LSN: usize = 16;

/// Page number within the database file. Page 0 is the database header.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PageId(pub u32);

impl PageId {
    /// The database header page.
    pub const HEADER: PageId = PageId(0);

    /// Byte position of this page in the file.
    pub fn file_offset(self) -> u64 {
        self.0 as u64 * PAGE_SIZE as u64
    }
}

impl fmt::Display for PageId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// What a page is used for. Stored as one byte in the page header.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum PageType {
    Header = 1,
    Metadata = 2,
    Table = 3,
    Free = 4,
}

impl PageType {
    pub fn from_byte(value: u8) -> Option<PageType> {
        match value {
            1 => Some(PageType::Header),
            2 => Some(PageType::Metadata),
            3 => Some(PageType::Table),
            4 => Some(PageType::Free),
            _ => None,
        }
    }
}

/// One 4096-byte page held in memory.
#[derive(Clone)]
pub struct Page {
    id: PageId,
    bytes: Box<[u8; PAGE_SIZE]>,
}

impl Page {
    /// A new, empty page of the given type.
    pub fn new(id: PageId, page_type: PageType) -> Page {
        let mut page = Page {
            id,
            bytes: Box::new([0u8; PAGE_SIZE]),
        };
        put_u32(&mut page.bytes[..], OFFSET_PAGE_ID, id.0);
        page.bytes[OFFSET_PAGE_TYPE] = page_type as u8;
        page
    }

    /// Turns bytes read from disk into a page, checking that they are intact and that
    /// they really are page `expected_id`.
    pub fn from_bytes(expected_id: PageId, bytes: Box<[u8; PAGE_SIZE]>) -> Result<Page> {
        let stored = get_u32(&bytes[..], OFFSET_CHECKSUM);
        let computed = compute_checksum(&bytes);
        if stored != computed {
            return Err(Error::Corrupt(format!(
                "page {expected_id}: checksum mismatch (stored {stored:#010x}, computed {computed:#010x})"
            )));
        }
        let stored_id = get_u32(&bytes[..], OFFSET_PAGE_ID);
        if stored_id != expected_id.0 {
            return Err(Error::Corrupt(format!(
                "page {expected_id}: page header says it is page {stored_id}"
            )));
        }
        let type_byte = bytes[OFFSET_PAGE_TYPE];
        if PageType::from_byte(type_byte).is_none() {
            return Err(Error::Corrupt(format!(
                "page {expected_id}: unknown page type {type_byte}"
            )));
        }
        Ok(Page {
            id: expected_id,
            bytes,
        })
    }

    pub fn id(&self) -> PageId {
        self.id
    }

    pub fn page_type(&self) -> PageType {
        // Valid by construction: set by `new`/`set_page_type` or checked in `from_bytes`.
        PageType::from_byte(self.bytes[OFFSET_PAGE_TYPE]).expect("page type checked on load")
    }

    pub fn set_page_type(&mut self, page_type: PageType) {
        self.bytes[OFFSET_PAGE_TYPE] = page_type as u8;
    }

    /// Log sequence number of the last change (always 0 until Phase 6).
    pub fn lsn(&self) -> u64 {
        get_u64(&self.bytes[..], OFFSET_LSN)
    }

    pub fn set_lsn(&mut self, lsn: u64) {
        put_u64(&mut self.bytes[..], OFFSET_LSN, lsn);
    }

    /// The page content after the header (4072 bytes).
    pub fn content(&self) -> &[u8] {
        &self.bytes[PAGE_HEADER_SIZE..]
    }

    pub fn content_mut(&mut self) -> &mut [u8] {
        &mut self.bytes[PAGE_HEADER_SIZE..]
    }

    /// Stores the checksum and returns the bytes to write to disk.
    pub(crate) fn seal(&mut self) -> &[u8; PAGE_SIZE] {
        let checksum = compute_checksum(&self.bytes);
        put_u32(&mut self.bytes[..], OFFSET_CHECKSUM, checksum);
        &self.bytes
    }
}

impl fmt::Debug for Page {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Page")
            .field("id", &self.id)
            .field("type", &self.page_type())
            .field("lsn", &self.lsn())
            .finish_non_exhaustive()
    }
}

/// CRC-32 of the whole page, with the checksum field counted as zero.
fn compute_checksum(bytes: &[u8; PAGE_SIZE]) -> u32 {
    let mut crc = Crc32::new();
    crc.update(&[0u8; 4]);
    crc.update(&bytes[OFFSET_CHECKSUM + 4..]);
    crc.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sealed_bytes(page: &mut Page) -> Box<[u8; PAGE_SIZE]> {
        Box::new(*page.seal())
    }

    #[test]
    fn new_page_has_header_fields() {
        let page = Page::new(PageId(7), PageType::Table);
        assert_eq!(page.id(), PageId(7));
        assert_eq!(page.page_type(), PageType::Table);
        assert_eq!(page.lsn(), 0);
        assert_eq!(page.content().len(), PAGE_SIZE - PAGE_HEADER_SIZE);
        assert!(page.content().iter().all(|&b| b == 0));
    }

    #[test]
    fn sealed_page_round_trips() {
        let mut page = Page::new(PageId(3), PageType::Table);
        page.content_mut()[..5].copy_from_slice(b"hello");
        page.set_lsn(42);
        let loaded = Page::from_bytes(PageId(3), sealed_bytes(&mut page)).unwrap();
        assert_eq!(&loaded.content()[..5], b"hello");
        assert_eq!(loaded.lsn(), 42);
        assert_eq!(loaded.page_type(), PageType::Table);
    }

    #[test]
    fn flipped_content_bit_is_rejected() {
        let mut page = Page::new(PageId(3), PageType::Table);
        let mut bytes = sealed_bytes(&mut page);
        bytes[PAGE_SIZE - 1] ^= 0x80;
        let err = Page::from_bytes(PageId(3), bytes).unwrap_err();
        assert!(err.to_string().contains("checksum mismatch"), "{err}");
    }

    #[test]
    fn flipped_checksum_is_rejected() {
        let mut page = Page::new(PageId(3), PageType::Table);
        let mut bytes = sealed_bytes(&mut page);
        bytes[0] ^= 0x01;
        assert!(matches!(
            Page::from_bytes(PageId(3), bytes),
            Err(Error::Corrupt(_))
        ));
    }

    #[test]
    fn all_zero_page_is_rejected() {
        let bytes = Box::new([0u8; PAGE_SIZE]);
        assert!(matches!(
            Page::from_bytes(PageId(1), bytes),
            Err(Error::Corrupt(_))
        ));
    }

    #[test]
    fn page_in_wrong_place_is_rejected() {
        let mut page = Page::new(PageId(5), PageType::Table);
        let err = Page::from_bytes(PageId(6), sealed_bytes(&mut page)).unwrap_err();
        assert!(err.to_string().contains("says it is page 5"), "{err}");
    }

    #[test]
    fn unknown_page_type_is_rejected() {
        let mut page = Page::new(PageId(2), PageType::Table);
        page.bytes[OFFSET_PAGE_TYPE] = 99;
        let err = Page::from_bytes(PageId(2), sealed_bytes(&mut page)).unwrap_err();
        assert!(err.to_string().contains("unknown page type 99"), "{err}");
    }
}
