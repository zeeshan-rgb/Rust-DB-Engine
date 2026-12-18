//! Buffer pool: keeps recently used pages in memory and writes changed pages back.
//!
//! Pages are used through closures (`read` / `write`) so no reference into the cache
//! can outlive a call. That lets the pool evict any page between calls without
//! "pinning". Pinning arrives when the pool is shared between threads (Phase 7).

use std::collections::HashMap;
use std::path::Path;

use rustdb_common::{debug, warn, Error, Result};

use crate::disk::{DiskManager, StorageReport};
use crate::header::DatabaseHeader;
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

    /// Opens a file of the current format or an older one that can be upgraded
    /// (see [`DiskManager::open_for_upgrade`]).
    pub fn open_for_upgrade(path: impl AsRef<Path>, capacity: usize) -> Result<BufferPool> {
        BufferPool::new(DiskManager::open_for_upgrade(path)?, capacity)
    }

    /// The last step of an upgrade: writes every changed page, then the current
    /// format version into page 0.
    pub fn finish_upgrade(&mut self) -> Result<()> {
        self.flush()?;
        self.disk.set_current_format_version()
    }

    /// Runs `f` with read access to a data page.
    ///
    /// Page 0 is refused (use [`BufferPool::header`]): the disk manager updates it on
    /// every allocation, so a cached copy would go out of date. Free pages are refused
    /// because reading one is always a bug in the caller (use after free).
    pub fn read<R>(&mut self, id: PageId, f: impl FnOnce(&Page) -> R) -> Result<R> {
        if id == PageId::HEADER {
            return Err(Error::InvalidInput(
                "page 0 is the database header; use BufferPool::header()".into(),
            ));
        }
        let slot = self.fetch(id)?;
        Ok(f(&self.frames[slot].page))
    }

    /// The current database header (always up to date, never cached separately).
    pub fn header(&self) -> &DatabaseHeader {
        self.disk.header()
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
    ///
    /// Room in the cache is made *before* the page is allocated on disk, so a failed
    /// eviction cannot leave an allocated page whose number the caller never received.
    pub fn allocate(&mut self, page_type: PageType) -> Result<PageId> {
        self.make_room()?;
        let page = self.disk.allocate_page(page_type)?;
        let id = page.id();
        // Defensive: a reused page number must not have an older frame in the cache.
        self.remove_frame(id);
        self.clock += 1;
        self.place(page);
        Ok(id)
    }

    /// Frees a page. Any cached copy is dropped without being written.
    pub fn free(&mut self, id: PageId) -> Result<()> {
        self.remove_frame(id);
        self.disk.free_page(id)
    }

    /// Writes every changed page to disk and forces it onto the disk (fsync).
    ///
    /// If a write fails, pages already written are marked clean and the rest stay
    /// changed in memory, so calling `flush` again retries only what is missing.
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
        if page.page_type() == PageType::Free {
            return Err(Error::InvalidInput(format!(
                "page {id} is free; allocate it before using it"
            )));
        }
        self.make_room()?;
        Ok(self.place(page))
    }

    /// If the cache is full, evicts the least recently used page, writing it first if
    /// it was changed. On a failed write nothing is evicted and the cache is unchanged.
    fn make_room(&mut self) -> Result<()> {
        if self.frames.len() < self.capacity {
            return Ok(());
        }
        let victim = self.least_recently_used();
        let old = &mut self.frames[victim];
        if old.dirty {
            self.disk.write_page(&mut old.page)?;
            old.dirty = false;
            self.stats.writes += 1;
        }
        debug!("evicting page {}", old.page.id());
        let id = old.page.id();
        self.remove_frame(id);
        self.stats.evictions += 1;
        Ok(())
    }

    /// Adds a clean page to the cache. The caller must have made room.
    fn place(&mut self, page: Page) -> usize {
        debug_assert!(self.frames.len() < self.capacity);
        debug_assert!(!self.index.contains_key(&page.id()));
        self.index.insert(page.id(), self.frames.len());
        self.frames.push(Frame {
            page,
            dirty: false,
            last_used: self.clock,
        });
        self.frames.len() - 1
    }

    /// Drops a page from the cache without writing it.
    fn remove_frame(&mut self, id: PageId) {
        if let Some(slot) = self.index.remove(&id) {
            self.frames.swap_remove(slot);
            if let Some(moved) = self.frames.get(slot) {
                self.index.insert(moved.page.id(), slot);
            }
        }
    }

    /// Test-only: access to the disk manager, for fault injection.
    #[cfg(test)]
    pub(crate) fn disk_mut(&mut self) -> &mut DiskManager {
        &mut self.disk
    }

    /// Test-only: checks that the cache's internal tables agree with each other.
    #[cfg(test)]
    pub(crate) fn check_consistency(&self) {
        assert!(self.frames.len() <= self.capacity, "over capacity");
        assert_eq!(self.index.len(), self.frames.len(), "index size");
        for (id, &slot) in &self.index {
            assert_eq!(
                self.frames[slot].page.id(),
                *id,
                "index points to wrong frame"
            );
        }
        for frame in &self.frames {
            let t = frame.page.page_type();
            assert!(
                t != PageType::Free && t != PageType::Header,
                "page {} of type {t:?} is cached",
                frame.page.id()
            );
        }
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

    // ---- Added in the Phase 2 audit ----

    #[test]
    fn zero_capacity_is_rejected_on_open_too() {
        let dir = TempDir::new();
        let path = dir.file("a.rdb");
        BufferPool::create(&path, 1).unwrap().close().unwrap();
        let err = BufferPool::open(&path, 0).err().unwrap();
        assert!(matches!(err, Error::InvalidInput(_)), "{err}");
    }

    #[test]
    fn header_is_read_through_header_not_cached() {
        let dir = TempDir::new();
        let mut pool = BufferPool::create(dir.file("a.rdb"), 4).unwrap();
        assert!(pool.read(PageId::HEADER, |_| ()).is_err());
        assert_eq!(pool.header().page_count, 1);
        pool.allocate(PageType::Table).unwrap();
        assert_eq!(
            pool.header().page_count,
            2,
            "header is current after allocate"
        );
    }

    #[test]
    fn freed_page_cannot_be_read_or_written() {
        let dir = TempDir::new();
        let mut pool = BufferPool::create(dir.file("a.rdb"), 4).unwrap();
        let a = pool.allocate(PageType::Table).unwrap();
        pool.free(a).unwrap();
        assert!(matches!(pool.read(a, |_| ()), Err(Error::InvalidInput(_))));
        assert!(matches!(pool.write(a, |_| ()), Err(Error::InvalidInput(_))));
        pool.check_consistency();
        assert_eq!(pool.cached_pages(), 0, "free page was not cached");
        // The free list is intact: the page is handed out again, empty.
        assert_eq!(pool.allocate(PageType::Table).unwrap(), a);
        assert_eq!(read_tag(&mut pool, a), 0);
        pool.check_consistency();
    }

    #[test]
    fn flush_writes_each_changed_page_once() {
        let dir = TempDir::new();
        let mut pool = BufferPool::create(dir.file("a.rdb"), 8).unwrap();
        let ids: Vec<_> = (0..3)
            .map(|_| pool.allocate(PageType::Table).unwrap())
            .collect();
        for (n, id) in ids.iter().enumerate() {
            write_tag(&mut pool, *id, n as u8 + 1);
        }
        pool.flush().unwrap();
        assert_eq!(pool.stats().writes, 3);
        pool.flush().unwrap();
        assert_eq!(pool.stats().writes, 3, "nothing left to write");
        read_tag(&mut pool, ids[0]);
        pool.flush().unwrap();
        assert_eq!(pool.stats().writes, 3, "reading does not make a page dirty");
    }

    #[test]
    fn failed_flush_keeps_changes_and_can_be_retried() {
        let dir = TempDir::new();
        let path = dir.file("a.rdb");
        let mut pool = BufferPool::create(&path, 8).unwrap();
        let ids: Vec<_> = (0..3)
            .map(|_| pool.allocate(PageType::Table).unwrap())
            .collect();
        for id in &ids {
            write_tag(&mut pool, *id, 0x55);
        }
        pool.disk.inject_fault(1, false); // first page write succeeds, the rest fail
        assert!(pool.flush().is_err());
        assert_eq!(pool.frames.iter().filter(|f| f.dirty).count(), 2);
        pool.disk.clear_fault();
        pool.flush().unwrap();
        pool.close().unwrap();

        let mut pool = BufferPool::open(&path, 8).unwrap();
        for id in &ids {
            assert_eq!(read_tag(&mut pool, *id), 0x55);
        }
    }

    #[test]
    fn close_reports_write_errors() {
        let dir = TempDir::new();
        let mut pool = BufferPool::create(dir.file("a.rdb"), 4).unwrap();
        let a = pool.allocate(PageType::Table).unwrap();
        write_tag(&mut pool, a, 1);
        pool.disk.inject_fault(0, false);
        let err = pool.close().unwrap_err();
        assert!(err.to_string().contains("simulated crash"), "{err}");
    }

    #[test]
    fn failed_eviction_leaves_cache_unchanged() {
        let dir = TempDir::new();
        let path = dir.file("a.rdb");
        let mut pool = BufferPool::create(&path, 1).unwrap();
        let a = pool.allocate(PageType::Table).unwrap();
        let b = pool.allocate(PageType::Table).unwrap(); // a evicted (clean)
        write_tag(&mut pool, b, 9); // b cached and dirty

        pool.disk.inject_fault(0, false);
        assert!(pool.read(a, |_| ()).is_err(), "evicting dirty b fails");
        pool.check_consistency();
        assert_eq!(pool.cached_pages(), 1);
        assert!(pool.frames[0].dirty && pool.frames[0].page.id() == b);

        pool.disk.clear_fault();
        assert_eq!(read_tag(&mut pool, a), 0);
        pool.close().unwrap();
        let mut pool = BufferPool::open(&path, 1).unwrap();
        assert_eq!(read_tag(&mut pool, b), 9, "b's change was not lost");
    }

    #[test]
    fn failed_eviction_during_allocate_allocates_nothing() {
        let dir = TempDir::new();
        let mut pool = BufferPool::create(dir.file("a.rdb"), 1).unwrap();
        let a = pool.allocate(PageType::Table).unwrap();
        write_tag(&mut pool, a, 3);
        pool.disk.inject_fault(0, false);
        assert!(pool.allocate(PageType::Table).is_err());
        pool.disk.clear_fault();
        assert_eq!(pool.page_count(), 2, "no page was allocated and lost");
        pool.check_consistency();
        assert_eq!(pool.allocate(PageType::Table).unwrap(), PageId(2));
    }

    /// Small deterministic random-number generator (xorshift), so the test needs no
    /// library and always runs the same sequence.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    #[test]
    fn random_operations_match_a_simple_model() {
        // The model is a map of page number -> expected content. After every random
        // operation the pool must agree with it and stay internally consistent.
        let dir = TempDir::new();
        let path = dir.file("a.rdb");
        let mut pool = BufferPool::create(&path, 3).unwrap();
        let mut model: HashMap<PageId, Vec<u8>> = HashMap::new();
        let mut rng = Rng(0x2545_F491_4F6C_DD1D);

        for step in 0..2000 {
            let live: Vec<PageId> = {
                let mut v: Vec<_> = model.keys().copied().collect();
                v.sort();
                v
            };
            match rng.below(10) {
                0..=1 => {
                    let id = pool.allocate(PageType::Table).unwrap();
                    assert!(
                        !model.contains_key(&id),
                        "step {step}: {id} handed out twice"
                    );
                    model.insert(id, vec![0; crate::PAGE_CONTENT_SIZE]);
                }
                2..=4 if !live.is_empty() => {
                    let id = live[rng.below(live.len())];
                    let at = rng.below(crate::PAGE_CONTENT_SIZE);
                    let value = rng.next() as u8;
                    pool.write(id, |p| p.content_mut()[at] = value).unwrap();
                    model.get_mut(&id).unwrap()[at] = value;
                }
                5..=7 if !live.is_empty() => {
                    let id = live[rng.below(live.len())];
                    let content = pool.read(id, |p| p.content().to_vec()).unwrap();
                    assert!(content == model[&id], "step {step}: page {id} differs");
                }
                8 if !live.is_empty() => {
                    let id = live[rng.below(live.len())];
                    pool.free(id).unwrap();
                    model.remove(&id);
                }
                9 => {
                    pool.close().unwrap();
                    pool = BufferPool::open(&path, 3).unwrap();
                }
                _ => {}
            }
            pool.check_consistency();
        }

        pool.close().unwrap();
        let mut pool = BufferPool::open(&path, 3).unwrap();
        for (id, expected) in &model {
            let content = pool.read(*id, |p| p.content().to_vec()).unwrap();
            assert!(&content == expected, "page {id} differs after reopen");
        }
        let report = pool.verify().unwrap();
        assert_eq!(
            report
                .pages_by_type
                .get(&PageType::Table)
                .copied()
                .unwrap_or(0) as usize,
            model.len()
        );
        assert!(report.orphaned_free_pages.is_empty());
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
