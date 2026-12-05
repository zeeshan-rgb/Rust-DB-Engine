//! Table heap: one table's records in a singly linked chain of slotted pages.
//!
//! The same code stores table rows (Table pages, owner = table id) and catalog records
//! (Metadata pages, owner = 0). A [`Chain`] says which kind of page and which owner to
//! expect; every page read is checked against it.

use std::collections::HashSet;
use std::fmt;

use rustdb_common::{Error, Result};
use rustdb_storage::{BufferPool, Page, PageId, PageType};

use crate::slotted::{self, UpdateOutcome, MAX_RECORD_SIZE};

/// Where a row lives: page number and slot number.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RowId {
    pub page: PageId,
    pub slot: u16,
}

impl fmt::Display for RowId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "({}, {})", self.page, self.slot)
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
    pub fn insert(
        &self,
        pool: &mut BufferPool,
        last: PageId,
        rec: &[u8],
    ) -> Result<(RowId, PageId)> {
        check_record_size(rec)?;
        if let Some(slot) = self.write(pool, last, Source::Chain, |c, id| {
            slotted::insert(c, id, rec)
        })? {
            return Ok((RowId { page: last, slot }, last));
        }
        // Order matters for crashes: the new page is complete before anything points
        // to it, so a crash leaves at worst an unused page, never a broken chain.
        let new = self.create_page(pool)?;
        let slot = self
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
        Ok((RowId { page: new, slot }, new))
    }

    /// The record at `rid`, or `None` if that slot is empty.
    pub fn get(&self, pool: &mut BufferPool, rid: RowId) -> Result<Option<Vec<u8>>> {
        self.read(pool, rid.page, Source::Caller, |c, id| {
            Ok(slotted::record(c, id, rid.slot)?.map(<[u8]>::to_vec))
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
            slotted::update(c, id, rid.slot, rec)
        })?;
        match outcome {
            UpdateOutcome::Updated => Ok(Some((rid, last))),
            UpdateOutcome::NotFound => Ok(None),
            UpdateOutcome::NoRoom => {
                // Insert the new copy first, then delete the old one: a crash in
                // between leaves two copies rather than none.
                let (new_rid, new_last) = self.insert(pool, last, rec)?;
                self.delete(pool, rid)?;
                Ok(Some((new_rid, new_last)))
            }
        }
    }

    /// Deletes the record at `rid`. Returns `false` if there was none.
    pub fn delete(&self, pool: &mut BufferPool, rid: RowId) -> Result<bool> {
        self.write(pool, rid.page, Source::Caller, |c, id| {
            slotted::delete(c, id, rid.slot)
        })
    }

    /// Every page of the chain, in order.
    pub fn pages(&self, pool: &mut BufferPool, first: PageId) -> Result<Vec<PageId>> {
        let mut pages = Vec::new();
        let mut seen = HashSet::new();
        let mut current = Some(first);
        while let Some(id) = current {
            if !seen.insert(id) {
                return Err(Error::Corrupt(format!(
                    "page chain starting at page {first} reaches page {id} twice"
                )));
            }
            pages.push(id);
            current = self.read(pool, id, Source::Chain, |c, id| {
                Ok(slotted::check(c, id)?.next)
            })?;
        }
        Ok(pages)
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
        pool.read(page, |p| {
            self.check_page(p, source)?;
            f(p.content(), page)
        })?
    }

    fn write<R>(
        &self,
        pool: &mut BufferPool,
        page: PageId,
        source: Source,
        f: impl FnOnce(&mut [u8], PageId) -> Result<R>,
    ) -> Result<R> {
        pool.write(page, |p| {
            self.check_page(p, source)?;
            f(p.content_mut(), page)
        })?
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
/// buffer pool's closure API.
#[derive(Debug, Clone)]
pub struct Cursor {
    chain: Chain,
    page: Option<PageId>,
    slot: u16,
    pages_visited: u32,
}

enum Step {
    Found(u16, Vec<u8>),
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
            let step = self.chain.read(pool, page, Source::Chain, |c, id| {
                let h = slotted::check(c, id)?;
                for slot in start..h.slot_count {
                    if let Some(rec) = slotted::record(c, id, slot)? {
                        return Ok(Step::Found(slot, rec.to_vec()));
                    }
                }
                Ok(Step::PageDone(h.next))
            })?;
            match step {
                Step::Found(slot, rec) => {
                    self.slot = slot + 1;
                    return Ok(Some((RowId { page, slot }, rec)));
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
        assert_ne!(moved, rids[0]);
        assert_ne!(new_last, first);
        assert_eq!(
            chain.get(&mut pool, rids[0]).unwrap(),
            None,
            "old copy deleted"
        );
        assert_eq!(chain.get(&mut pool, moved).unwrap(), Some(rec(9, 2000)));
        assert_eq!(collect(&mut pool, chain, first).len(), 3);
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
        };
        assert_eq!(chain.get(&mut pool, far).unwrap(), None);
        assert!(collect(&mut pool, chain, first).is_empty());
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
        assert!(Chain::CATALOG
            .get(
                &mut pool,
                RowId {
                    page: first,
                    slot: 0
                }
            )
            .is_err());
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

    #[test]
    fn chain_loop_is_detected() {
        let dir = TempDir::new();
        let (mut pool, chain, first) = setup(&dir);
        let mut last = first;
        for n in 0..60 {
            last = chain.insert(&mut pool, last, &rec(n, 200)).unwrap().1;
        }
        pool.write(last, |p| slotted::set_next(p.content_mut(), Some(first)))
            .unwrap();
        let err = chain.pages(&mut pool, first).unwrap_err();
        assert!(err.to_string().contains("twice"), "{err}");
        let mut cursor = Cursor::new(chain, first);
        let err = loop {
            match cursor.next(&mut pool) {
                Ok(Some(_)) => continue,
                Ok(None) => panic!("loop not detected"),
                Err(e) => break e,
            }
        };
        assert!(err.to_string().contains("loop"), "{err}");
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
        let err = chain.pages(&mut pool, first).unwrap_err();
        assert!(matches!(err, Error::Corrupt(_)), "{err}");
    }
}
