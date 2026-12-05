//! Slotted page: many variable-length records inside one page's content.
//!
//! Content layout (offsets inside the 4072-byte page content):
//!
//! | offset | size | field                                                       |
//! |--------|------|-------------------------------------------------------------|
//! | 0      | 4    | next page in the chain (0 = last)                           |
//! | 4      | 2    | slot count                                                  |
//! | 6      | 2    | start of the record area                                    |
//! | 8      | 4    | owner: table id, or 0 for catalog pages                     |
//! | 12     | 4    | next generation: the generation the next new record gets    |
//! | 16     | 8×n  | slots: offset u16, length u16, generation u32               |
//!
//! Records are packed from the end of the content towards the slot array. An all-zero
//! slot is empty (its row was deleted) and can be reused.
//!
//! **Generations.** Every record placed in a slot by `insert` gets the page's next
//! generation, and the counter only ever goes up. A row id carries the generation, so a
//! row id kept after its row was deleted never matches a new row placed in the same
//! slot. Updates keep the generation (it is the same row).

use rustdb_common::{Error, Result};
use rustdb_storage::bytes::{get_u32, put_u32};
use rustdb_storage::{PageId, PAGE_CONTENT_SIZE};

pub const HEADER_SIZE: usize = 16;
pub const SLOT_SIZE: usize = 8;
/// Largest record that fits in an empty page (decision D3: no overflow pages yet).
pub const MAX_RECORD_SIZE: usize = PAGE_CONTENT_SIZE - HEADER_SIZE - SLOT_SIZE;
/// Generation of the first record of a new page. 0 is never a valid generation.
pub const FIRST_GENERATION: u32 = 1;

const NEXT_AT: usize = 0;
const SLOT_COUNT_AT: usize = 4;
const RECORD_START_AT: usize = 6;
const OWNER_AT: usize = 8;
const GENERATION_AT: usize = 12;

/// The checked header of a slotted page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub next: Option<PageId>,
    pub slot_count: u16,
    pub record_start: usize,
    pub owner: u32,
    pub next_generation: u32,
    /// Bytes used by live records.
    pub live_bytes: usize,
    /// Number of live records.
    pub live_records: usize,
}

impl Header {
    fn slots_end(&self) -> usize {
        HEADER_SIZE + SLOT_SIZE * self.slot_count as usize
    }

    /// Free bytes in one piece, between the slot array and the records.
    pub fn contiguous_free(&self) -> usize {
        self.record_start - self.slots_end()
    }

    /// All free bytes, including space left by deleted or shrunk records.
    pub fn total_free(&self) -> usize {
        PAGE_CONTENT_SIZE - self.slots_end() - self.live_bytes
    }
}

/// One slot-array entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Slot {
    offset: usize,
    len: usize,
    generation: u32,
}

impl Slot {
    const EMPTY: Slot = Slot {
        offset: 0,
        len: 0,
        generation: 0,
    };

    fn is_empty(&self) -> bool {
        self.offset == 0 && self.len == 0
    }
}

/// Result of [`update`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateOutcome {
    Updated,
    /// No record with this slot and generation.
    NotFound,
    /// The new record does not fit in this page; nothing was changed.
    NoRoom,
}

/// Formats empty page content for a new chain page.
pub fn init(c: &mut [u8], owner: u32) {
    c.fill(0);
    put_u16(c, RECORD_START_AT, c.len() as u16);
    put_u32(c, OWNER_AT, owner);
    put_u32(c, GENERATION_AT, FIRST_GENERATION);
}

/// Reads and checks the header and the whole slot array. `page` is only used in
/// messages. Every function below calls this first, so a damaged page gives a
/// `Corrupt` error instead of wrong data.
///
/// Checks: content size; generation counter not 0; the slot array ends at or before
/// the record area, which ends at or before the page end; every empty slot is all
/// zero and is not the last slot; every live slot has length > 0, lies inside the
/// record area and has a generation that was already handed out; no two live records
/// overlap.
pub fn check(c: &[u8], page: PageId) -> Result<Header> {
    let bad = |msg: String| Error::Corrupt(format!("page {page}: {msg}"));
    if c.len() != PAGE_CONTENT_SIZE {
        return Err(bad(format!("content is {} bytes", c.len())));
    }
    let next_generation = get_u32(c, GENERATION_AT);
    if next_generation < FIRST_GENERATION {
        return Err(bad("generation counter is 0".into()));
    }
    let slot_count = get_u16(c, SLOT_COUNT_AT);
    let record_start = get_u16(c, RECORD_START_AT) as usize;
    let slots_end = HEADER_SIZE + SLOT_SIZE * slot_count as usize;
    if slots_end > record_start || record_start > c.len() {
        return Err(bad(format!(
            "slot array ends at {slots_end} but records start at {record_start}"
        )));
    }
    let mut live: Vec<(usize, usize, u16)> = Vec::with_capacity(slot_count as usize);
    for slot in 0..slot_count {
        let s = slot_entry(c, slot);
        if s.is_empty() {
            if s.generation != 0 {
                return Err(bad(format!("empty slot {slot} has a generation")));
            }
            if slot + 1 == slot_count {
                return Err(bad(format!("last slot {slot} is empty")));
            }
            continue;
        }
        if s.len == 0 || s.offset < record_start || s.offset + s.len > c.len() {
            return Err(bad(format!(
                "slot {slot} points outside the record area ({}, {})",
                s.offset, s.len
            )));
        }
        if s.generation < FIRST_GENERATION || s.generation >= next_generation {
            return Err(bad(format!(
                "slot {slot} has generation {}, which was never handed out",
                s.generation
            )));
        }
        live.push((s.offset, s.len, slot));
    }
    live.sort_unstable();
    for pair in live.windows(2) {
        let ((a_off, a_len, a), (b_off, _, b)) = (pair[0], pair[1]);
        if a_off + a_len > b_off {
            return Err(bad(format!("records of slots {a} and {b} overlap")));
        }
    }
    Ok(Header {
        next: match get_u32(c, NEXT_AT) {
            0 => None,
            n => Some(PageId(n)),
        },
        slot_count,
        record_start,
        owner: get_u32(c, OWNER_AT),
        next_generation,
        live_bytes: live.iter().map(|&(_, len, _)| len).sum(),
        live_records: live.len(),
    })
}

/// The owner field, without checking the rest of the page.
pub fn owner(c: &[u8]) -> u32 {
    get_u32(c, OWNER_AT)
}

pub fn set_next(c: &mut [u8], next: Option<PageId>) {
    put_u32(c, NEXT_AT, next.map_or(0, |p| p.0));
}

/// The record in `slot` if it holds generation `generation`; `None` if the slot is
/// empty, does not exist, or now holds a different (newer) record.
pub fn record(c: &[u8], page: PageId, slot: u16, generation: u32) -> Result<Option<&[u8]>> {
    let h = check(c, page)?;
    Ok(record_in(c, &h, slot, generation))
}

/// Live records of a page already checked with [`check`], from `first_slot` on:
/// `(slot, generation, bytes)`, in slot order.
pub fn live_records<'a>(
    c: &'a [u8],
    h: &Header,
    first_slot: u16,
) -> impl Iterator<Item = (u16, u32, &'a [u8])> + 'a {
    (first_slot..h.slot_count).filter_map(move |slot| {
        let s = slot_entry(c, slot);
        (!s.is_empty()).then(|| (slot, s.generation, &c[s.offset..s.offset + s.len]))
    })
}

fn record_in<'a>(c: &'a [u8], h: &Header, slot: u16, generation: u32) -> Option<&'a [u8]> {
    if slot >= h.slot_count {
        return None;
    }
    let s = slot_entry(c, slot);
    if s.is_empty() || s.generation != generation {
        return None;
    }
    Some(&c[s.offset..s.offset + s.len])
}

/// Adds a record. Returns its slot and generation, or `None` if the page has no room
/// (or has handed out every generation, which retires the page for inserts).
pub fn insert(c: &mut [u8], page: PageId, rec: &[u8]) -> Result<Option<(u16, u32)>> {
    check_size(rec)?;
    let mut h = check(c, page)?;
    let generation = h.next_generation;
    if generation == u32::MAX {
        return Ok(None);
    }
    let reuse = (0..h.slot_count).find(|&s| slot_entry(c, s).is_empty());
    let needed = rec.len() + if reuse.is_some() { 0 } else { SLOT_SIZE };
    if h.total_free() < needed {
        return Ok(None);
    }
    if h.contiguous_free() < needed {
        h.record_start = compact(c, &h, None);
    }
    let slot = match reuse {
        Some(slot) => slot,
        None => {
            put_u16(c, SLOT_COUNT_AT, h.slot_count + 1);
            h.slot_count
        }
    };
    let start = h.record_start - rec.len();
    c[start..start + rec.len()].copy_from_slice(rec);
    set_slot(
        c,
        slot,
        Slot {
            offset: start,
            len: rec.len(),
            generation,
        },
    );
    put_u16(c, RECORD_START_AT, start as u16);
    put_u32(c, GENERATION_AT, generation + 1);
    Ok(Some((slot, generation)))
}

/// Replaces the record in `slot` (generation `generation`), keeping slot and
/// generation.
pub fn update(
    c: &mut [u8],
    page: PageId,
    slot: u16,
    generation: u32,
    rec: &[u8],
) -> Result<UpdateOutcome> {
    check_size(rec)?;
    let h = check(c, page)?;
    let Some(old) = record_in(c, &h, slot, generation) else {
        return Ok(UpdateOutcome::NotFound);
    };
    let old_len = old.len();
    let offset = slot_entry(c, slot).offset;
    let new_slot = |offset| Slot {
        offset,
        len: rec.len(),
        generation,
    };
    if rec.len() <= old_len {
        // Shrinking or same size: overwrite in place. Left-over bytes become free
        // space that compaction reclaims.
        c[offset..offset + rec.len()].copy_from_slice(rec);
        set_slot(c, slot, new_slot(offset));
        return Ok(UpdateOutcome::Updated);
    }
    if h.total_free() + old_len < rec.len() {
        return Ok(UpdateOutcome::NoRoom);
    }
    // Growing: place the new copy below the record area; if there is not enough room
    // in one piece, first compact every other record (the old copy is dropped).
    let record_start = if h.contiguous_free() >= rec.len() {
        h.record_start
    } else {
        compact(c, &h, Some(slot))
    };
    let start = record_start - rec.len();
    c[start..start + rec.len()].copy_from_slice(rec);
    set_slot(c, slot, new_slot(start));
    put_u16(c, RECORD_START_AT, start as u16);
    Ok(UpdateOutcome::Updated)
}

/// Empties a slot. Returns `false` if it did not hold generation `generation`.
pub fn delete(c: &mut [u8], page: PageId, slot: u16, generation: u32) -> Result<bool> {
    let h = check(c, page)?;
    if record_in(c, &h, slot, generation).is_none() {
        return Ok(false);
    }
    set_slot(c, slot, Slot::EMPTY);
    // Drop empty slots at the end of the array; other slot numbers do not change.
    // The page's generation counter is kept, so a trimmed slot that is used again
    // gets a new generation.
    let mut count = h.slot_count;
    while count > 0 && slot_entry(c, count - 1).is_empty() {
        count -= 1;
    }
    put_u16(c, SLOT_COUNT_AT, count);
    if count == 0 {
        put_u16(c, RECORD_START_AT, c.len() as u16);
    }
    Ok(true)
}

/// Moves all records (except `skip`'s) together at the end of the page and returns
/// the new start of the record area. Slot numbers and generations do not change.
/// `skip`'s slot entry is left stale; the caller overwrites it.
fn compact(c: &mut [u8], h: &Header, skip: Option<u16>) -> usize {
    let live: Vec<(u16, u32, Vec<u8>)> = live_records(c, h, 0)
        .filter(|&(slot, _, _)| Some(slot) != skip)
        .map(|(slot, generation, rec)| (slot, generation, rec.to_vec()))
        .collect();
    let mut pos = c.len();
    for (slot, generation, rec) in &live {
        pos -= rec.len();
        c[pos..pos + rec.len()].copy_from_slice(rec);
        set_slot(
            c,
            *slot,
            Slot {
                offset: pos,
                len: rec.len(),
                generation: *generation,
            },
        );
    }
    let slots_end = h.slots_end();
    c[slots_end..pos].fill(0);
    put_u16(c, RECORD_START_AT, pos as u16);
    pos
}

fn check_size(rec: &[u8]) -> Result<()> {
    if rec.is_empty() || rec.len() > MAX_RECORD_SIZE {
        return Err(Error::InvalidInput(format!(
            "record is {} bytes; records must be 1 to {MAX_RECORD_SIZE} bytes \
             (rows larger than one page are not supported yet)",
            rec.len()
        )));
    }
    Ok(())
}

fn slot_entry(c: &[u8], slot: u16) -> Slot {
    let at = HEADER_SIZE + SLOT_SIZE * slot as usize;
    Slot {
        offset: get_u16(c, at) as usize,
        len: get_u16(c, at + 2) as usize,
        generation: get_u32(c, at + 4),
    }
}

fn set_slot(c: &mut [u8], slot: u16, s: Slot) {
    let at = HEADER_SIZE + SLOT_SIZE * slot as usize;
    put_u16(c, at, s.offset as u16);
    put_u16(c, at + 2, s.len as u16);
    put_u32(c, at + 4, s.generation);
}

fn get_u16(c: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([c[at], c[at + 1]])
}

fn put_u16(c: &mut [u8], at: usize, v: u16) {
    c[at..at + 2].copy_from_slice(&v.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    const P: PageId = PageId(7);

    fn empty() -> Vec<u8> {
        let mut c = vec![0u8; PAGE_CONTENT_SIZE];
        init(&mut c, 3);
        c
    }

    fn rec(tag: u8, len: usize) -> Vec<u8> {
        vec![tag; len]
    }

    /// Inserts and returns (slot, generation).
    fn ins(c: &mut [u8], r: &[u8]) -> (u16, u32) {
        insert(c, P, r).unwrap().unwrap()
    }

    fn get(c: &[u8], (slot, generation): (u16, u32)) -> Option<&[u8]> {
        record(c, P, slot, generation).unwrap()
    }

    fn corrupt_message(c: &[u8]) -> String {
        let err = check(c, P).unwrap_err();
        assert!(matches!(err, Error::Corrupt(_)), "{err}");
        err.to_string()
    }

    #[test]
    fn new_page_is_empty_and_valid() {
        let c = empty();
        let h = check(&c, P).unwrap();
        assert_eq!(h.slot_count, 0);
        assert_eq!(h.next, None);
        assert_eq!(h.owner, 3);
        assert_eq!(h.next_generation, FIRST_GENERATION);
        assert_eq!(h.total_free(), PAGE_CONTENT_SIZE - HEADER_SIZE);
        assert_eq!(get(&c, (0, 1)), None);
    }

    #[test]
    fn insert_and_read_back() {
        let mut c = empty();
        let a = ins(&mut c, b"alpha");
        let b = ins(&mut c, b"beta");
        assert_eq!((a, b), ((0, 1), (1, 2)));
        assert_eq!(get(&c, a), Some(&b"alpha"[..]));
        assert_eq!(get(&c, b), Some(&b"beta"[..]));
        assert_eq!(get(&c, (2, 3)), None);
        assert_eq!(get(&c, (0, 2)), None, "wrong generation");
        let h = check(&c, P).unwrap();
        assert_eq!((h.live_records, h.live_bytes), (2, 9));
    }

    #[test]
    fn fills_up_then_reports_no_room() {
        let mut c = empty();
        let mut n = 0;
        while insert(&mut c, P, &rec(1, 100)).unwrap().is_some() {
            n += 1;
        }
        // Each record costs 100 bytes plus an 8-byte slot.
        assert_eq!(n, (PAGE_CONTENT_SIZE - HEADER_SIZE) / 108);
        check(&c, P).unwrap();
    }

    #[test]
    fn largest_record_fits_in_an_empty_page() {
        let mut c = empty();
        assert_eq!(ins(&mut c, &rec(9, MAX_RECORD_SIZE)), (0, 1));
        assert_eq!(check(&c, P).unwrap().total_free(), 0);
        assert!(insert(&mut empty(), P, &rec(9, MAX_RECORD_SIZE + 1)).is_err());
        assert!(insert(&mut empty(), P, &[]).is_err());
    }

    #[test]
    fn reused_slot_gets_a_new_generation_and_old_ids_stop_working() {
        let mut c = empty();
        let ids: Vec<_> = (0..3).map(|tag| ins(&mut c, &rec(tag, 10))).collect();
        assert!(delete(&mut c, P, ids[1].0, ids[1].1).unwrap());
        assert!(
            !delete(&mut c, P, ids[1].0, ids[1].1).unwrap(),
            "already deleted"
        );
        assert_eq!(get(&c, ids[1]), None);
        assert_eq!(get(&c, ids[2]), Some(&rec(2, 10)[..]));
        let new = ins(&mut c, &rec(7, 10));
        assert_eq!(new, (1, 4), "same slot, new generation");
        assert_eq!(get(&c, new), Some(&rec(7, 10)[..]));
        // The old row id names a row that no longer exists.
        assert_eq!(get(&c, ids[1]), None);
        assert!(!delete(&mut c, P, ids[1].0, ids[1].1).unwrap());
        assert_eq!(
            update(&mut c, P, ids[1].0, ids[1].1, b"x").unwrap(),
            UpdateOutcome::NotFound
        );
        assert_eq!(get(&c, new), Some(&rec(7, 10)[..]), "new row untouched");
    }

    #[test]
    fn trimmed_slot_reused_later_still_gets_a_new_generation() {
        let mut c = empty();
        let a = ins(&mut c, b"a");
        let b = ins(&mut c, b"b");
        delete(&mut c, P, b.0, b.1).unwrap();
        delete(&mut c, P, a.0, a.1).unwrap();
        assert_eq!(check(&c, P).unwrap().slot_count, 0);
        let again = ins(&mut c, b"c");
        assert_eq!(again, (0, 3));
        assert_eq!(get(&c, a), None);
    }

    #[test]
    fn exhausted_generations_retire_the_page_for_inserts() {
        let mut c = empty();
        let a = ins(&mut c, b"a");
        put_u32(&mut c, GENERATION_AT, u32::MAX);
        assert_eq!(insert(&mut c, P, b"b").unwrap(), None);
        // Existing rows can still be read, updated and deleted.
        assert_eq!(
            update(&mut c, P, a.0, a.1, b"aa").unwrap(),
            UpdateOutcome::Updated
        );
        assert!(delete(&mut c, P, a.0, a.1).unwrap());
    }

    #[test]
    fn trailing_empty_slots_are_dropped() {
        let mut c = empty();
        let ids: Vec<_> = (0..3).map(|tag| ins(&mut c, &rec(tag, 10))).collect();
        delete(&mut c, P, ids[1].0, ids[1].1).unwrap();
        delete(&mut c, P, ids[2].0, ids[2].1).unwrap();
        assert_eq!(check(&c, P).unwrap().slot_count, 1);
        delete(&mut c, P, ids[0].0, ids[0].1).unwrap();
        let h = check(&c, P).unwrap();
        assert_eq!(h.slot_count, 0);
        assert_eq!(h.record_start, PAGE_CONTENT_SIZE);
    }

    #[test]
    fn compaction_reclaims_holes_and_keeps_slots_and_generations() {
        let mut c = empty();
        let mut ids = Vec::new();
        while let Some(id) = insert(&mut c, P, &rec(ids.len() as u8, 200)).unwrap() {
            ids.push(id);
        }
        // Free every other record: lots of free space, but not in one piece.
        for &(s, g) in ids.iter().step_by(2) {
            delete(&mut c, P, s, g).unwrap();
        }
        let big = rec(0xEE, 380);
        let h = check(&c, P).unwrap();
        assert!(h.contiguous_free() < big.len() && h.total_free() >= big.len());
        let id = insert(&mut c, P, &big)
            .unwrap()
            .expect("fits after compaction");
        assert_eq!(get(&c, id), Some(&big[..]));
        for (n, &id) in ids.iter().enumerate().skip(1).step_by(2) {
            assert_eq!(get(&c, id), Some(&rec(n as u8, 200)[..]), "{id:?} kept");
        }
    }

    #[test]
    fn update_in_place_grow_and_no_room() {
        let mut c = empty();
        let a = ins(&mut c, &rec(1, 50));
        let b = ins(&mut c, &rec(2, 50));
        assert_eq!(
            update(&mut c, P, a.0, a.1, &rec(3, 20)).unwrap(),
            UpdateOutcome::Updated
        );
        assert_eq!(get(&c, a), Some(&rec(3, 20)[..]));
        assert_eq!(
            update(&mut c, P, a.0, a.1, &rec(4, 900)).unwrap(),
            UpdateOutcome::Updated
        );
        assert_eq!(
            get(&c, a),
            Some(&rec(4, 900)[..]),
            "same slot and generation"
        );
        assert_eq!(get(&c, b), Some(&rec(2, 50)[..]));
        assert_eq!(
            update(&mut c, P, 9, 1, &rec(1, 5)).unwrap(),
            UpdateOutcome::NotFound
        );
        let before = c.clone();
        assert_eq!(
            update(&mut c, P, b.0, b.1, &rec(5, MAX_RECORD_SIZE)).unwrap(),
            UpdateOutcome::NoRoom
        );
        assert_eq!(c, before, "nothing changed");
    }

    #[test]
    fn growing_update_uses_compaction() {
        let mut c = empty();
        let mut ids = Vec::new();
        while let Some(id) = insert(&mut c, P, &rec(ids.len() as u8, 300)).unwrap() {
            ids.push(id);
        }
        delete(&mut c, P, ids[0].0, ids[0].1).unwrap();
        delete(&mut c, P, ids[2].0, ids[2].1).unwrap();
        // ids[1] grows by more than any single hole.
        assert_eq!(
            update(&mut c, P, ids[1].0, ids[1].1, &rec(0xAB, 800)).unwrap(),
            UpdateOutcome::Updated
        );
        assert_eq!(get(&c, ids[1]), Some(&rec(0xAB, 800)[..]));
        assert_eq!(get(&c, ids[3]), Some(&rec(3, 300)[..]));
        check(&c, P).unwrap();
    }

    #[test]
    fn growing_update_of_the_last_slot_works() {
        // Regression guard: the grown record's old copy must not trip the checks.
        let mut c = empty();
        let a = ins(&mut c, &rec(1, 100));
        let b = ins(&mut c, &rec(2, 100));
        assert_eq!(
            update(&mut c, P, b.0, b.1, &rec(3, 3000)).unwrap(),
            UpdateOutcome::Updated
        );
        assert_eq!(get(&c, b), Some(&rec(3, 3000)[..]));
        assert_eq!(get(&c, a), Some(&rec(1, 100)[..]));
    }

    #[test]
    fn damaged_headers_and_slots_are_rejected() {
        let mut c = empty();
        ins(&mut c, b"abc");
        ins(&mut c, b"defg");

        let zeroed = vec![0u8; PAGE_CONTENT_SIZE];
        assert!(corrupt_message(&zeroed).contains("generation counter"));

        let mut bad = c.clone();
        put_u16(&mut bad, SLOT_COUNT_AT, 2000);
        assert!(corrupt_message(&bad).contains("slot array"));

        let mut bad = c.clone();
        put_u16(&mut bad, RECORD_START_AT, PAGE_CONTENT_SIZE as u16 + 1);
        assert!(corrupt_message(&bad).contains("slot array"));

        let mut bad = c.clone();
        set_slot(
            &mut bad,
            0,
            Slot {
                offset: 10,
                len: 3,
                generation: 1,
            },
        ); // in the header
        assert!(corrupt_message(&bad).contains("slot 0 points outside"));

        let mut bad = c.clone();
        set_slot(
            &mut bad,
            0,
            Slot {
                offset: PAGE_CONTENT_SIZE - 2,
                len: 3,
                generation: 1,
            },
        ); // past the end
        assert!(corrupt_message(&bad).contains("slot 0 points outside"));

        let mut bad = c.clone();
        set_slot(
            &mut bad,
            0,
            Slot {
                offset: PAGE_CONTENT_SIZE - 3,
                len: 0,
                generation: 1,
            },
        );
        assert!(corrupt_message(&bad).contains("slot 0 points outside"));

        let mut bad = c.clone();
        let s1 = slot_entry(&c, 1);
        // Slot 0's record now starts inside slot 1's record.
        set_slot(
            &mut bad,
            0,
            Slot {
                offset: s1.offset + 1,
                len: 3,
                generation: 1,
            },
        );
        assert!(corrupt_message(&bad).contains("overlap"));

        let mut bad = c.clone();
        set_slot(
            &mut bad,
            0,
            Slot {
                generation: 9,
                ..slot_entry(&c, 0)
            },
        );
        assert!(corrupt_message(&bad).contains("never handed out"));

        let mut bad = c.clone();
        set_slot(
            &mut bad,
            0,
            Slot {
                generation: 0,
                ..slot_entry(&c, 0)
            },
        );
        assert!(corrupt_message(&bad).contains("never handed out"));

        let mut bad = c.clone();
        set_slot(
            &mut bad,
            0,
            Slot {
                generation: 1,
                ..Slot::EMPTY
            },
        );
        assert!(corrupt_message(&bad).contains("empty slot 0 has a generation"));

        let mut bad = c.clone();
        set_slot(&mut bad, 1, Slot::EMPTY);
        assert!(corrupt_message(&bad).contains("last slot 1 is empty"));

        // Damage is reported by every operation, not only by check().
        let mut bad = c.clone();
        set_slot(&mut bad, 1, Slot::EMPTY);
        assert!(record(&bad, P, 0, 1).is_err());
        assert!(insert(&mut bad.clone(), P, b"x").is_err());
        assert!(update(&mut bad.clone(), P, 0, 1, b"x").is_err());
        assert!(delete(&mut bad, P, 0, 1).is_err());
    }

    #[test]
    fn next_pointer_round_trips() {
        let mut c = empty();
        set_next(&mut c, Some(PageId(42)));
        assert_eq!(check(&c, P).unwrap().next, Some(PageId(42)));
        set_next(&mut c, None);
        assert_eq!(check(&c, P).unwrap().next, None);
    }

    #[test]
    fn live_records_lists_slots_in_order() {
        let mut c = empty();
        let ids: Vec<_> = (0..4).map(|t| ins(&mut c, &rec(t, 5))).collect();
        delete(&mut c, P, ids[1].0, ids[1].1).unwrap();
        let h = check(&c, P).unwrap();
        let listed: Vec<_> = live_records(&c, &h, 0).map(|(s, g, _)| (s, g)).collect();
        assert_eq!(listed, vec![ids[0], ids[2], ids[3]]);
        let from_2: Vec<_> = live_records(&c, &h, 2).map(|(s, _, _)| s).collect();
        assert_eq!(from_2, vec![2, 3]);
    }
}
