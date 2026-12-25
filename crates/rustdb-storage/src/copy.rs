//! Writing a copy of a database, page by page (Phase 11). The pages come from
//! [`crate::BufferPool::copy_page`]; which ones are needed is the caller's business.

use std::path::Path;

use rustdb_common::Result;

use crate::fs::{FileIo, FileSystem, OpenMode};
use crate::page::Page;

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
