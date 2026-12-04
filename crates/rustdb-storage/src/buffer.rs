//! Buffer pool: keeps recently used pages in memory and writes changed pages back.
//!
//! Pages are used through closures (`read` / `write`) so no reference into the cache
//! can outlive a call. That lets the pool evict any page between calls without
//! "pinning". Pinning arrives when the pool is shared between threads (Phase 7).

use std::collections::HashMap;
use std::path::Path;

use rustdb_common::{debug, warn, Error, Result};

use crate::disk::{DiskManager, StorageReport};
use crate::page::{Page, PageId, PageType};

/// Counters for tests and, later, monitoring.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct BufferStats {
    /// Page found in memory.
    pub hits: u64,
    /// Page read from disk.
    pub misses: u64,
    /// Page removed from memory to make room.
    pub evictions: u64,
    /// Changed page written to disk.
    pub writes: u64,
}

struct Frame {
    page: Page,
    dirty: bool,
    last_used: u64,
}

/// In-memory page cache in front of a [`DiskManager`].
pub struct BufferPool {
    disk: DiskManager,
    capacity: usize,
    frames: Vec<Frame>,
    /// Which frame holds which page.
    index: HashMap<PageId, usize>,
    /// Increases on every page access; used to find the least recently used page.
    clock: u64,
    stats: BufferStats,
}

impl BufferPool {
    /// Wraps an open disk manager. `capacity` is the number of pages kept in memory.
    pub fn new(disk: DiskManager, capacity: usize) -> Result<BufferPool> {
        if capacity == 0 {
            return Err(Error::InvalidInput(
                "buffer pool capacity must be at least 1".into(),
            ));
        }
        Ok(BufferPool {
            disk,
            capacity,
            frames: Vec::with_capacity(capacity),
            index: HashMap::with_capacity(capacity),
            clock: 0,
            stats: BufferStats::default(),
        })
    }

    /// Creates a new database file and a pool for it.
    pub fn create(path: impl AsRef<Path>, capacity: usize) -> Result<BufferPool> {
        BufferPool::new(DiskManager::create(path)?, capacity)
    }

    /// Opens an existing database file and a pool for it.
    pub fn open(path: impl AsRef<Path>, capacity: usize) -> Result<BufferPool> {
        BufferPool::new(DiskManager::open(path)?, capacity)
    }

    /// Runs `f` with read access to a page.
    pub fn read<R>(&mut self, id: PageId, f: impl FnOnce(&Page) -> R) -> Result<R> {
        let slot = self.fetch(id)?;
        Ok(f(&self.frames[slot].page))
    }

    /// Runs `f` with write access to a page and marks it changed.
    pub fn write<R>(&mut self, id: PageId, f: impl FnOnce(&mut Page) -> R) -> Result<R> {
        if id == PageId::HEADER {
            return Err(Error::InvalidInput(
                "page 0 is the database header and cannot be written directly".into(),
            ));
        }
        let slot = self.fetch(id)?;
        let frame = &mut self.frames[slot];
        frame.dirty = true;
        Ok(f(&mut frame.page))
    }

    /// Allocates a new zeroed page and returns its number.
    pub fn allocate(&mut self, page_type: PageType) -> Result<PageId> {
        let page = self.disk.allocate_page(page_type)?;
        let id = page.id();
        self.clock += 1;
        self.insert(page)?;
        Ok(id)
    }

    /// Frees a page. Any cached copy is dropped without being written.
    pub fn free(&mut self, id: PageId) -> Result<()> {
        if let Some(slot) = self.index.remove(&id) {
            self.frames.swap_remove(slot);
            if let Some(moved) = self.frames.get(slot) {
                self.index.insert(moved.page.id(), slot);
            }
        }
        self.disk.free_page(id)
    }

    /// Writes every changed page to disk and forces it onto the disk (fsync).
    pub fn flush(&mut self) -> Result<()> {
        for frame in self.frames.iter_mut().filter(|f| f.dirty) {
            self.disk.write_page(&mut frame.page)?;
            frame.dirty = false;
            self.stats.writes += 1;
        }
        self.disk.sync()
    }

    /// Flushes and closes the database. Prefer this to dropping the pool, because
    /// errors during the final flush can only be reported here.
    pub fn close(mut self) -> Result<()> {
        self.flush()
    }

    pub fn catalog_root(&self) -> Option<PageId> {
        self.disk.header().catalog_root
    }

    pub fn set_catalog_root(&mut self, root: Option<PageId>) -> Result<()> {
        self.disk.set_catalog_root(root)
    }

    pub fn page_count(&self) -> u32 {
        self.disk.page_count()
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Number of pages currently held in memory.
    pub fn cached_pages(&self) -> usize {
        self.frames.len()
    }

    pub fn stats(&self) -> BufferStats {
        self.stats
    }

    /// Flushes, then checks every page on disk.
    pub fn verify(&mut self) -> Result<StorageReport> {
        self.flush()?;
        self.disk.verify()
    }

    /// Returns the frame holding `id`, reading it from disk if needed.
    fn fetch(&mut self, id: PageId) -> Result<usize> {
        self.clock += 1;
        if let Some(&slot) = self.index.get(&id) {
            self.stats.hits += 1;
            self.frames[slot].last_used = self.clock;
            return Ok(slot);
        }
        self.stats.misses += 1;
        let page = self.disk.read_page(id)?;
        self.insert(page)
    }

    /// Puts a clean page into the cache, evicting the least recently used one if full.
    fn insert(&mut self, page: Page) -> Result<usize> {
        let id = page.id();
        let frame = Frame {
            page,
            dirty: false,
            last_used: self.clock,
        };
        let slot = if self.frames.len() < self.capacity {
            self.frames.push(frame);
            self.frames.len() - 1
        } else {
            let victim = self.least_recently_used();
            let old = &mut self.frames[victim];
            if old.dirty {
                self.disk.write_page(&mut old.page)?;
                self.stats.writes += 1;
            }
            debug!("evicting page {}", old.page.id());
            self.index.remove(&old.page.id());
            self.stats.evictions += 1;
            self.frames[victim] = frame;
            victim
        };
        self.index.insert(id, slot);
        Ok(slot)
    }

    fn least_recently_used(&self) -> usize {
        self.frames
            .iter()
            .enumerate()
            .min_by_key(|(_, f)| f.last_used)
            .map(|(slot, _)| slot)
            .expect("called only when the pool is full")
    }
}

impl Drop for BufferPool {
    fn drop(&mut self) {
        if self.frames.iter().any(|f| f.dirty) {
            if let Err(e) = self.flush() {
                warn!(
                    "could not flush {} on drop: {e}",
                    self.disk.path().display()
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;

    fn write_tag(pool: &mut BufferPool, id: PageId, tag: u8) {
        pool.write(id, |p| p.content_mut()[0] = tag).unwrap();
    }

    fn read_tag(pool: &mut BufferPool, id: PageId) -> u8 {
        pool.read(id, |p| p.content()[0]).unwrap()
    }

    #[test]
    fn zero_capacity_is_rejected() {
        let dir = TempDir::new();
        assert!(BufferPool::create(dir.file("a.rdb"), 0).is_err());
    }

    #[test]
    fn repeated_reads_hit_the_cache() {
        let dir = TempDir::new();
        let mut pool = BufferPool::create(dir.file("a.rdb"), 4).unwrap();
        let id = pool.allocate(PageType::Table).unwrap();
        read_tag(&mut pool, id);
        read_tag(&mut pool, id);
        assert_eq!(pool.stats().hits, 2);
        assert_eq!(pool.stats().misses, 0);
    }

    #[test]
    fn least_recently_used_page_is_evicted() {
        let dir = TempDir::new();
        let mut pool = BufferPool::create(dir.file("a.rdb"), 2).unwrap();
        let a = pool.allocate(PageType::Table).unwrap();
        let b = pool.allocate(PageType::Table).unwrap();
        read_tag(&mut pool, a); // a is now more recent than b
        let c = pool.allocate(PageType::Table).unwrap(); // evicts b
        assert_eq!(pool.cached_pages(), 2);
        assert_eq!(pool.stats().evictions, 1);

        let misses = pool.stats().misses;
        read_tag(&mut pool, a);
        read_tag(&mut pool, c);
        assert_eq!(pool.stats().misses, misses, "a and c stay cached");
        read_tag(&mut pool, b);
        assert_eq!(pool.stats().misses, misses + 1, "b was evicted");
    }

    #[test]
    fn evicted_dirty_page_is_written_first() {
        let dir = TempDir::new();
        let mut pool = BufferPool::create(dir.file("a.rdb"), 1).unwrap();
        let a = pool.allocate(PageType::Table).unwrap();
        write_tag(&mut pool, a, 7);
        let b = pool.allocate(PageType::Table).unwrap(); // evicts a
        write_tag(&mut pool, b, 9);
        assert_eq!(read_tag(&mut pool, a), 7);
        assert_eq!(read_tag(&mut pool, b), 9);
        assert!(pool.stats().writes >= 2);
    }

    #[test]
    fn header_page_cannot_be_written() {
        let dir = TempDir::new();
        let mut pool = BufferPool::create(dir.file("a.rdb"), 2).unwrap();
        assert!(pool.write(PageId::HEADER, |_| ()).is_err());
    }

    #[test]
    fn freeing_a_cached_page_drops_it() {
        let dir = TempDir::new();
        let mut pool = BufferPool::create(dir.file("a.rdb"), 4).unwrap();
        let a = pool.allocate(PageType::Table).unwrap();
        let b = pool.allocate(PageType::Table).unwrap();
        write_tag(&mut pool, a, 1);
        write_tag(&mut pool, b, 2);
        pool.free(a).unwrap();
        assert_eq!(pool.cached_pages(), 1);
        assert_eq!(read_tag(&mut pool, b), 2);
        assert_eq!(pool.allocate(PageType::Table).unwrap(), a);
        assert_eq!(read_tag(&mut pool, a), 0, "reused page starts empty");
        let report = pool.verify().unwrap();
        assert_eq!(report.free_list_length, 0);
    }

    #[test]
    fn drop_flushes_changes() {
        let dir = TempDir::new();
        let path = dir.file("a.rdb");
        let id;
        {
            let mut pool = BufferPool::create(&path, 4).unwrap();
            id = pool.allocate(PageType::Table).unwrap();
            write_tag(&mut pool, id, 42);
        }
        let mut pool = BufferPool::open(&path, 4).unwrap();
        assert_eq!(read_tag(&mut pool, id), 42);
    }
}
