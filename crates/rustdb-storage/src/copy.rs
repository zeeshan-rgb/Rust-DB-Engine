//! Writing a copy of a database, page by page (Phase 11). The pages come from
//! [`crate::BufferPool::copy_page`]; which ones are needed is the caller's business.

use std::path::Path;

use rustdb_common::{Error, Result, PAGE_SIZE};

use crate::fs::{FileIo, FileSystem, OpenMode};
use crate::header::{DatabaseHeader, FileKind};
use crate::page::{Page, PageId};

/// A page as another computer sent it.
pub fn page_from(id: PageId, bytes: &[u8]) -> Result<Page> {
    let bytes: Box<[u8; PAGE_SIZE]> = bytes
        .to_vec()
        .try_into()
        .map_err(|_| Error::Corrupt(format!("page {id} has not {PAGE_SIZE} bytes")))?;
    Page::from_bytes(id, bytes)
}

/// Page 0 of a copy that will follow the database whose page 0 (from
/// [`crate::BufferPool::copy_header`]) is given.
pub fn header_of_follower(page: &Page) -> Result<Page> {
    let mut header = DatabaseHeader::from_page(page)?;
    header.kind = FileKind::Copy;
    header.backup_time = 0;
    let mut own = header.to_page();
    own.set_lsn(page.lsn());
    Ok(own)
}

/// The file of a copy while it is written.
#[derive(Debug)]
pub struct CopyFile(Box<dyn FileIo>);

impl CopyFile {
    /// Starts a new file, or an existing one from nothing.
    pub fn create(fs: &dyn FileSystem, path: &Path) -> Result<CopyFile> {
        Ok(CopyFile(fs.open(path, OpenMode::CreateOrTruncate)?))
    }

    /// Writes a page to its place, again if need be.
    pub fn write(&mut self, page: &mut Page) -> Result<()> {
        let offset = page.id().file_offset();
        self.0.write_all_at(offset, page.seal())?;
        Ok(())
    }

    /// Forces everything to disk, and closes the file.
    pub fn finish(mut self) -> Result<()> {
        self.0.sync()?;
        Ok(())
    }
}
