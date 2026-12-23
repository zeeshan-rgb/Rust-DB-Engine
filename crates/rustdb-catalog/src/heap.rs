//! Table heap: one table's records in a singly linked chain of slotted pages.
//!
//! The same code stores table rows (Table pages, owner = table id) and catalog records
//! (Metadata pages, owner = 0). A [`Chain`] says which kind of page and which owner to
//! expect; every page read is checked against it.
//!
//! Every page change goes through the buffer pool's `write` closure, inside the
//! buffer pool's transaction (Phase 6), so it reaches the write-ahead log at commit;
//! nothing in this module writes to the file directly.

use std::collections::HashSet;
use std::fmt;

use rustdb_common::{Error, Result};
use rustdb_storage::{BufferPool, Page, PageId, PageType};

use crate::slotted::{self, Header, UpdateOutcome, MAX_RECORD_SIZE};

/// Where a row lives: page number, slot number, and the generation of the record in
/// that slot. The generation makes a row id of a deleted row useless even after its
/// slot is reused: such a row id finds nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RowId {
    pub page: PageId,
    pub slot: u16,
    pub generation: u32,
}

impl fmt::Display for RowId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "({}, {}, g{})", self.page, self.slot, self.generation)
    }
}

/// Which pages belong to one chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Chain {
    pub page_type: PageType,
    pub owner: u32,
}

/// How to report a page that does not belong to the chain.
#[derive(Clone, Copy)]
enum Source {
    /// Reached by following the chain: a wrong page means the chain is damaged.
    Chain,
    /// Named by a caller's row id: a wrong page is the caller's mistake.
    Caller,
}

impl Chain {
    pub fn table(id: u32) -> Chain {
        Chain {
            page_type: PageType::Table,
            owner: id,
        }
    }

    pub const CATALOG: Chain = Chain {
        page_type: PageType::Metadata,
        owner: 0,
    };

    /// Allocates and formats the first (or a new) page of the chain.
    pub fn create_page(&self, pool: &mut BufferPool) -> Result<PageId> {
        let id = pool.allocate(self.page_type)?;
        pool.write(id, |p| slotted::init(p.content_mut(), self.owner))?;
        Ok(id)
    }

    /// Adds a record after the chain's current last page. Returns its row id and the
    /// chain's last page afterwards (a new page if one was needed).
    ///
    /// The steps below are part of the caller's transaction (Phase 6): a crash keeps
    /// all of them or none.
    pub fn insert(
        &self,
        pool: &mut BufferPool,
        last: PageId,
        rec: &[u8],
    ) -> Result<(RowId, PageId)> {
        check_record_size(rec)?;
        let placed = self.write(pool, last, Source::Chain, |c, id| {
            let placed = slotted::insert(c, id, rec)?;
            let next = slotted::check(c, id)?.next;
            if placed.is_none() && next.is_some() {
                // Checked before allocating, so a damaged "last page" wastes nothing.
                return Err(Error::Corrupt(format!(
                    "page {id} is recorded as the last page of its chain but links to page {}",
                    next.map_or(0, |p| p.0)
                )));
            }
            Ok(placed)
        })?;
        if let Some((slot, generation)) = placed {
            return Ok((
                RowId {
                    page: last,
                    slot,
                    generation,
                },
                last,
            ));
        }
        // The new page is filled before the old last page points to it.
        let new = self.create_page(pool)?;
        let (slot, generation) = self
            .write(pool, new, Source::Chain, |c, id| {
                slotted::insert(c, id, rec)
            })?
            .ok_or_else(|| {
                Error::Corrupt(format!("page {new}: record does not fit an empty page"))
            })?;
        self.write(pool, last, Source::Chain, |c, _| {
            slotted::set_next(c, Some(new));
            Ok(())
        })?;
        Ok((
            RowId {
                page: new,
                slot,
                generation,
            },
            new,
        ))
    }

    /// The record at `rid`, or `None` if there is no such row (deleted, or the slot now
    /// holds a newer row).
    pub fn get(&self, pool: &mut BufferPool, rid: RowId) -> Result<Option<Vec<u8>>> {
        self.read(pool, rid.page, Source::Caller, |c, id| {
            Ok(slotted::record(c, id, rid.slot, rid.generation)?.map(<[u8]>::to_vec))
        })
    }

    /// Replaces the record at `rid`. If it no longer fits in its page it moves to the
    /// end of the chain and gets a new row id (decision D2). Returns `None` if there is
    /// no record at `rid`; otherwise the row id and the chain's last page afterwards.
    pub fn update(
        &self,
        pool: &mut BufferPool,
        last: PageId,
        rid: RowId,
        rec: &[u8],
    ) -> Result<Option<(RowId, PageId)>> {
        check_record_size(rec)?;
        let outcome = self.write(pool, rid.page, Source::Caller, |c, id| {
            slotted::update(c, id, rid.slot, rid.generation, rec)
        })?;
        match outcome {
            UpdateOutcome::Updated => Ok(Some((rid, last))),
            UpdateOutcome::NotFound => Ok(None),
            UpdateOutcome::NoRoom => {
                // New copy first, then delete the old one (one transaction).
                let (new_rid, new_last) = self.insert(pool, last, rec)?;
                self.delete(pool, rid)?;
                Ok(Some((new_rid, new_last)))
            }
        }
    }

    /// Deletes the record at `rid`. Returns `false` if there was none.
    pub fn delete(&self, pool: &mut BufferPool, rid: RowId) -> Result<bool> {
        self.write(pool, rid.page, Source::Caller, |c, id| {
            slotted::delete(c, id, rid.slot, rid.generation)
        })
    }

    /// Visits every page of the chain in order, checking each one (page type, owner,
    /// slotted-page structure) and stopping with `Corrupt` at a loop, a link outside
    /// the file, or a link to a free page. `f` gets the page, its checked header and
    /// its content; it returns `false` to stop early.
    pub fn walk(
        &self,
        pool: &mut BufferPool,
        first: PageId,
        mut f: impl FnMut(PageId, &Header, &[u8]) -> Result<bool>,
    ) -> Result<()> {
        let mut seen = HashSet::new();
        let mut current = Some(first);
        while let Some(id) = current {
            if !seen.insert(id) {
                return Err(Error::Corrupt(format!(
                    "page chain starting at page {first} reaches page {id} twice"
                )));
            }
            let (keep_going, next) = self.read(pool, id, Source::Chain, |c, id| {
                let h = slotted::check(c, id)?;
                Ok((f(id, &h, c)?, h.next))
            })?;
            if !keep_going {
                return Ok(());
            }
            current = next;
        }
        Ok(())
    }

    /// Checks the two ends of a chain cheaply: `first` and `last` are valid pages of
    /// this chain and `last` links nowhere. [`Chain::walk`] checks everything between.
    pub fn check_ends(&self, pool: &mut BufferPool, first: PageId, last: PageId) -> Result<()> {
        self.read(pool, first, Source::Chain, |c, id| {
            slotted::check(c, id).map(|_| ())
        })?;
        let next = self.read(pool, last, Source::Chain, |c, id| {
            Ok(slotted::check(c, id)?.next)
        })?;
        match next {
            None => Ok(()),
            Some(next) => Err(Error::Corrupt(format!(
                "page {last} is recorded as the last page of its chain but links to page {next}"
            ))),
        }
    }

    /// Every page of the chain, in order.
    pub fn pages(&self, pool: &mut BufferPool, first: PageId) -> Result<Vec<PageId>> {
        let mut pages = Vec::new();
        self.walk(pool, first, |id, _, _| {
            pages.push(id);
            Ok(true)
        })?;
        Ok(pages)
    }

    /// Calls `f` for every record of the chain, one page read per page. `f` returns
    /// `false` to stop.
    pub fn for_each_record(
        &self,
        pool: &mut BufferPool,
        first: PageId,
        mut f: impl FnMut(RowId, &[u8]) -> Result<bool>,
    ) -> Result<()> {
        self.walk(pool, first, |page, h, c| {
            for (slot, generation, rec) in slotted::live_records(c, h, 0) {
                let rid = RowId {
                    page,
                    slot,
                    generation,
                };
                if !f(rid, rec)? {
                    return Ok(false);
                }
            }
            Ok(true)
        })
    }

    /// Frees every page of the chain.
    pub fn free_all(&self, pool: &mut BufferPool, first: PageId) -> Result<()> {
        for id in self.pages(pool, first)? {
            pool.free(id)?;
        }
        Ok(())
    }

    fn read<R>(
        &self,
        pool: &mut BufferPool,
        page: PageId,
        source: Source,
        f: impl FnOnce(&[u8], PageId) -> Result<R>,
    ) -> Result<R> {
        self.check_page_number(pool, page, source)?;
        let result = pool.read(page, |p| {
            self.check_page(p, source)?;
            f(p.content(), page)
        });
        flatten(result, source)
    }

    fn write<R>(
        &self,
        pool: &mut BufferPool,
        page: PageId,
        source: Source,
        f: impl FnOnce(&mut [u8], PageId) -> Result<R>,
    ) -> Result<R> {
        self.check_page_number(pool, page, source)?;
        let result = pool.write(page, |p| {
            self.check_page(p, source)?;
            f(p.content_mut(), page)
        });
        flatten(result, source)
    }

    fn check_page_number(&self, pool: &BufferPool, page: PageId, source: Source) -> Result<()> {
        if page.0 != 0 && page.0 < pool.page_count() {
            return Ok(());
        }
        let what = format!(
            "page {page} is not a data page of this file ({} pages)",
            pool.page_count()
        );
        Err(match source {
            Source::Chain => Error::Corrupt(format!("broken page chain: {what}")),
            Source::Caller => Error::InvalidInput(format!("bad row id: {what}")),
        })
    }

    fn check_page(&self, page: &Page, source: Source) -> Result<()> {
        let owner = slotted::owner(page.content());
        if page.page_type() == self.page_type && owner == self.owner {
            return Ok(());
        }
        let what = format!(
            "page {} is a {:?} page of owner {owner}, expected a {:?} page of owner {}",
            page.id(),
            page.page_type(),
            self.page_type,
            self.owner
        );
        Err(match source {
            Source::Chain => Error::Corrupt(format!("broken page chain: {what}")),
            Source::Caller => {
                Error::InvalidInput(format!("row id does not belong to this table: {what}"))
            }
        })
    }
}

/// Unwraps the buffer pool's result. When following a chain, a page the pool refuses
/// (for example a free page) means the chain is damaged.
fn flatten<R>(result: Result<Result<R>>, source: Source) -> Result<R> {
    match (result, source) {
        (Ok(inner), _) => inner,
        (Err(Error::InvalidInput(msg)), Source::Chain) => {
            Err(Error::Corrupt(format!("broken page chain: {msg}")))
        }
        (Err(e), _) => Err(e),
    }
}

fn check_record_size(rec: &[u8]) -> Result<()> {
    if rec.len() > MAX_RECORD_SIZE {
        return Err(Error::InvalidInput(format!(
            "row is {} bytes; the largest row is {MAX_RECORD_SIZE} bytes \
             (rows larger than one page are not supported yet)",
            rec.len()
        )));
    }
    Ok(())
}

/// Walks a chain record by record. Holds no page between calls, so it works with the
/// buffer pool's closure API, and the chain can be changed between calls.
///
/// What a cursor sees when the chain changes during a scan (the cursor has no
/// snapshot of its own; other sessions cannot change the chain meanwhile, since
/// statements take turns, Phase 7 decision D3, but the code using the cursor can):
/// - a row inserted on a page the cursor has not finished yet is returned; rows go to
///   the last page, so most rows inserted during a scan are returned;
/// - a row deleted before the cursor reaches it is not returned;
/// - a row updated in place is returned with its new value if not yet reached;
/// - a row that moves (decision D2) can be returned twice: once before the update at
///   its old place, then again at its new place on the last page.
///
/// It stops with `Corrupt` after visiting more pages than the file has (a loop).
#[derive(Debug, Clone)]
pub struct Cursor {
    chain: Chain,
    page: Option<PageId>,
    slot: u16,
    pages_visited: u32,
}

enum Step {
    Found(u16, u32, Vec<u8>),
    PageDone(Option<PageId>),
}

impl Cursor {
    pub fn new(chain: Chain, first: PageId) -> Cursor {
        Cursor {
            chain,
            page: Some(first),
            slot: 0,
            pages_visited: 0,
        }
    }

    /// The next record, or `None` at the end of the chain.
    pub fn next(&mut self, pool: &mut BufferPool) -> Result<Option<(RowId, Vec<u8>)>> {
        while let Some(page) = self.page {
            let start = self.slot;
            // One structural check per call, then a direct look at the slots.
            let step = self.chain.read(pool, page, Source::Chain, |c, id| {
                let h = slotted::check(c, id)?;
                Ok(match slotted::live_records(c, &h, start).next() {
                    Some((slot, generation, rec)) => Step::Found(slot, generation, rec.to_vec()),
                    None => Step::PageDone(h.next),
                })
            })?;
            match step {
                Step::Found(slot, generation, rec) => {
                    self.slot = slot + 1;
                    let rid = RowId {
                        page,
                        slot,
                        generation,
                    };
                    return Ok(Some((rid, rec)));
                }
                Step::PageDone(next) => {
                    self.pages_visited += 1;
                    if self.pages_visited > pool.page_count() {
                        return Err(Error::Corrupt("page chain contains a loop".into()));
                    }
                    self.page = next;
                    self.slot = 0;
                }
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;

    fn setup(dir: &TempDir) -> (BufferPool, Chain, PageId) {
        let mut pool = BufferPool::create(dir.file("h.rdb"), 8).unwrap();
        let chain = Chain::table(5);
        let first = chain.create_page(&mut pool).unwrap();
        (pool, chain, first)
    }

    fn rec(n: u32, len: usize) -> Vec<u8> {
        let mut r = n.to_le_bytes().to_vec();
        r.resize(len, (n % 251) as u8);
        r
    }

    fn collect(pool: &mut BufferPool, chain: Chain, first: PageId) -> Vec<(RowId, Vec<u8>)> {
        let mut cursor = Cursor::new(chain, first);
        let mut out = Vec::new();
        while let Some(item) = cursor.next(pool).unwrap() {
            out.push(item);
        }
        out
    }

    #[test]
    fn inserts_span_pages_and_scan_returns_all_in_order() {
        let dir = TempDir::new();
        let (mut pool, chain, first) = setup(&dir);
        let mut last = first;
        let mut rids = Vec::new();
        for n in 0..200 {
            let (rid, new_last) = chain.insert(&mut pool, last, &rec(n, 100)).unwrap();
            last = new_last;
            rids.push(rid);
        }
        let pages = chain.pages(&mut pool, first).unwrap();
        assert!(pages.len() >= 5, "{} pages", pages.len());
        assert_eq!(*pages.last().unwrap(), last);
        let scanned = collect(&mut pool, chain, first);
        assert_eq!(scanned.len(), 200);
        for (n, (rid, bytes)) in scanned.iter().enumerate() {
            assert_eq!(*rid, rids[n]);
            assert_eq!(*bytes, rec(n as u32, 100));
        }
        for (n, rid) in rids.iter().enumerate() {
            assert_eq!(
                chain.get(&mut pool, *rid).unwrap(),
                Some(rec(n as u32, 100))
            );
        }
        // for_each_record sees the same rows, and can stop early.
        let mut seen = Vec::new();
        chain
            .for_each_record(&mut pool, first, |rid, bytes| {
                seen.push((rid, bytes.to_vec()));
                Ok(true)
            })
            .unwrap();
        assert_eq!(seen, scanned);
        let mut count = 0;
        chain
            .for_each_record(&mut pool, first, |_, _| {
                count += 1;
                Ok(count < 10)
            })
            .unwrap();
        assert_eq!(count, 10);
    }

    #[test]
    fn update_in_place_keeps_row_id() {
        let dir = TempDir::new();
        let (mut pool, chain, first) = setup(&dir);
        let (rid, last) = chain.insert(&mut pool, first, &rec(1, 50)).unwrap();
        let (rid2, last2) = chain
            .update(&mut pool, last, rid, &rec(2, 80))
            .unwrap()
            .unwrap();
        assert_eq!((rid2, last2), (rid, last));
        assert_eq!(chain.get(&mut pool, rid).unwrap(), Some(rec(2, 80)));
    }

    #[test]
    fn update_that_no_longer_fits_moves_the_row() {
        let dir = TempDir::new();
        let (mut pool, chain, first) = setup(&dir);
        let mut last = first;
        let mut rids = Vec::new();
        for n in 0..3 {
            let (rid, l) = chain.insert(&mut pool, last, &rec(n, 1300)).unwrap();
            last = l;
            rids.push(rid);
        }
        assert_eq!(last, first, "three rows fit in the first page");
        let (moved, new_last) = chain
            .update(&mut pool, last, rids[0], &rec(9, 2000))
            .unwrap()
            .unwrap();
        assert_ne!(moved.page, rids[0].page);
        assert_eq!(moved.page, new_last, "moved to the new last page");
        assert_ne!(new_last, first);
        assert_eq!(
            chain.get(&mut pool, rids[0]).unwrap(),
            None,
            "old copy deleted"
        );
        assert_eq!(chain.get(&mut pool, moved).unwrap(), Some(rec(9, 2000)));
        assert_eq!(collect(&mut pool, chain, first).len(), 3);
        // A new row in the freed slot does not answer to the old row id.
        let (reused, _) = chain.insert(&mut pool, first, &rec(7, 10)).unwrap();
        assert_eq!((reused.page, reused.slot), (rids[0].page, rids[0].slot));
        assert_ne!(reused.generation, rids[0].generation);
        assert_eq!(chain.get(&mut pool, rids[0]).unwrap(), None);
    }

    #[test]
    fn stale_row_ids_find_nothing_after_slot_reuse() {
        let dir = TempDir::new();
        let (mut pool, chain, first) = setup(&dir);
        let (old, last) = chain.insert(&mut pool, first, &rec(1, 10)).unwrap();
        assert!(chain.delete(&mut pool, old).unwrap());
        let (new, _) = chain.insert(&mut pool, last, &rec(2, 10)).unwrap();
        assert_eq!((new.page, new.slot), (old.page, old.slot), "slot reused");
        assert_eq!(chain.get(&mut pool, old).unwrap(), None);
        assert!(!chain.delete(&mut pool, old).unwrap());
        assert_eq!(
            chain.update(&mut pool, last, old, &rec(3, 10)).unwrap(),
            None
        );
        assert_eq!(chain.get(&mut pool, new).unwrap(), Some(rec(2, 10)));
    }

    #[test]
    fn generations_survive_a_restart() {
        let dir = TempDir::new();
        let path = dir.file("g.rdb");
        let chain = Chain::table(5);
        let (old, new, first) = {
            let mut pool = BufferPool::create(&path, 8).unwrap();
            let first = chain.create_page(&mut pool).unwrap();
            let (old, last) = chain.insert(&mut pool, first, &rec(1, 10)).unwrap();
            chain.delete(&mut pool, old).unwrap();
            let (new, _) = chain.insert(&mut pool, last, &rec(2, 10)).unwrap();
            pool.close().unwrap();
            (old, new, first)
        };
        let mut pool = BufferPool::open(&path, 8).unwrap();
        assert_eq!(chain.get(&mut pool, old).unwrap(), None);
        assert_eq!(chain.get(&mut pool, new).unwrap(), Some(rec(2, 10)));
        // The counter was saved too: the next row gets a generation never used before.
        chain.delete(&mut pool, new).unwrap();
        let (third, _) = chain.insert(&mut pool, first, &rec(3, 10)).unwrap();
        assert!(third.generation > new.generation);
    }

    #[test]
    fn delete_and_missing_rows() {
        let dir = TempDir::new();
        let (mut pool, chain, first) = setup(&dir);
        let (rid, last) = chain.insert(&mut pool, first, &rec(1, 10)).unwrap();
        assert!(chain.delete(&mut pool, rid).unwrap());
        assert!(!chain.delete(&mut pool, rid).unwrap());
        assert_eq!(chain.get(&mut pool, rid).unwrap(), None);
        assert_eq!(
            chain.update(&mut pool, last, rid, &rec(2, 10)).unwrap(),
            None
        );
        let far = RowId {
            page: first,
            slot: 500,
            generation: 1,
        };
        assert_eq!(chain.get(&mut pool, far).unwrap(), None);
        assert!(collect(&mut pool, chain, first).is_empty());
        let outside = RowId {
            page: PageId(9_999),
            slot: 0,
            generation: 1,
        };
        assert!(matches!(
            chain.get(&mut pool, outside).unwrap_err(),
            Error::InvalidInput(_)
        ));
    }

    #[test]
    fn row_ids_of_other_tables_are_refused() {
        let dir = TempDir::new();
        let (mut pool, chain, first) = setup(&dir);
        let other = Chain::table(6);
        let other_first = other.create_page(&mut pool).unwrap();
        let (rid, _) = other.insert(&mut pool, other_first, &rec(1, 10)).unwrap();
        let err = chain.get(&mut pool, rid).unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)), "{err}");
        assert!(chain.delete(&mut pool, rid).is_err());
        assert_eq!(other.get(&mut pool, rid).unwrap(), Some(rec(1, 10)));
        // Catalog chains reject table pages too.
        let table_rid = RowId {
            page: first,
            slot: 0,
            generation: 1,
        };
        assert!(Chain::CATALOG.get(&mut pool, table_rid).is_err());
    }

    #[test]
    fn oversized_records_are_refused() {
        let dir = TempDir::new();
        let (mut pool, chain, first) = setup(&dir);
        let err = chain
            .insert(&mut pool, first, &vec![1u8; MAX_RECORD_SIZE + 1])
            .unwrap_err();
        assert!(err.to_string().contains("larger than one page"), "{err}");
        chain
            .insert(&mut pool, first, &vec![1u8; MAX_RECORD_SIZE])
            .unwrap();
    }

    #[test]
    fn free_all_returns_every_page() {
        let dir = TempDir::new();
        let (mut pool, chain, first) = setup(&dir);
        let mut last = first;
        for n in 0..100 {
            last = chain.insert(&mut pool, last, &rec(n, 200)).unwrap().1;
        }
        let pages = chain.pages(&mut pool, first).unwrap().len() as u32;
        chain.free_all(&mut pool, first).unwrap();
        let report = pool.verify().unwrap();
        assert_eq!(report.free_list_length, pages);
        assert_eq!(report.pages_by_type.get(&PageType::Table), None);
    }

    fn long_chain(pool: &mut BufferPool, chain: Chain, first: PageId) -> PageId {
        let mut last = first;
        for n in 0..60 {
            last = chain.insert(pool, last, &rec(n, 200)).unwrap().1;
        }
        last
    }

    fn walk_error(pool: &mut BufferPool, chain: Chain, first: PageId) -> Error {
        let err = chain.pages(pool, first).unwrap_err();
        assert!(matches!(err, Error::Corrupt(_)), "{err}");
        err
    }

    #[test]
    fn chain_loop_is_detected() {
        let dir = TempDir::new();
        let (mut pool, chain, first) = setup(&dir);
        let last = long_chain(&mut pool, chain, first);
        pool.write(last, |p| slotted::set_next(p.content_mut(), Some(first)))
            .unwrap();
        assert!(walk_error(&mut pool, chain, first)
            .to_string()
            .contains("twice"));
        let mut cursor = Cursor::new(chain, first);
        let err = loop {
            match cursor.next(&mut pool) {
                Ok(Some(_)) => continue,
                Ok(None) => panic!("loop not detected"),
                Err(e) => break e,
            }
        };
        assert!(err.to_string().contains("loop"), "{err}");
        // Adding a page after a "last" page that links on is refused, before allocating.
        let pages_before = pool.page_count();
        let err = chain.insert(&mut pool, last, &rec(1, 4000)).unwrap_err();
        assert!(err.to_string().contains("links to page"), "{err}");
        assert_eq!(pool.page_count(), pages_before);
    }

    #[test]
    fn chain_into_another_table_is_corruption() {
        let dir = TempDir::new();
        let (mut pool, chain, first) = setup(&dir);
        let other_first = Chain::table(6).create_page(&mut pool).unwrap();
        pool.write(first, |p| {
            slotted::set_next(p.content_mut(), Some(other_first))
        })
        .unwrap();
        assert!(walk_error(&mut pool, chain, first)
            .to_string()
            .contains("owner 6"));
    }

    #[test]
    fn chain_outside_the_file_or_into_a_free_page_is_corruption() {
        let dir = TempDir::new();
        let (mut pool, chain, first) = setup(&dir);
        pool.write(first, |p| {
            slotted::set_next(p.content_mut(), Some(PageId(500)))
        })
        .unwrap();
        assert!(walk_error(&mut pool, chain, first)
            .to_string()
            .contains("not a data page"));

        let spare = Chain::table(6).create_page(&mut pool).unwrap();
        pool.free(spare).unwrap();
        pool.write(first, |p| slotted::set_next(p.content_mut(), Some(spare)))
            .unwrap();
        walk_error(&mut pool, chain, first);
    }

    #[test]
    fn damaged_page_in_the_chain_is_reported_by_every_reader() {
        let dir = TempDir::new();
        let (mut pool, chain, first) = setup(&dir);
        let (rid, _) = chain.insert(&mut pool, first, &rec(1, 10)).unwrap();
        // Break the slot array: record start before the end of the slot array.
        pool.write(first, |p| {
            p.content_mut()[6..8].copy_from_slice(&8u16.to_le_bytes())
        })
        .unwrap();
        assert!(matches!(
            chain.get(&mut pool, rid).unwrap_err(),
            Error::Corrupt(_)
        ));
        walk_error(&mut pool, chain, first);
        assert!(Cursor::new(chain, first).next(&mut pool).is_err());
    }
}
