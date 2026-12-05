//! Slotted page: many variable-length records inside one page's content.
//!
//! Content layout (offsets inside the 4072-byte page content):
//!
//! | offset | size | field                                               |
//! |--------|------|-----------------------------------------------------|
//! | 0      | 4    | next page in the chain (0 = last)                   |
//! | 4      | 2    | slot count                                          |
//! | 6      | 2    | start of the record area                            |
//! | 8      | 4    | owner: table id, or 0 for catalog pages             |
//! | 12     | 4    | reserved, zero                                      |
//! | 16     | 4×n  | slots: record offset u16, record length u16         |
//!
//! Records are packed from the end of the content towards the slot array. A slot with
//! offset 0 and length 0 is empty (its row was deleted) and can be reused.

use rustdb_common::{Error, Result};
use rustdb_storage::bytes::{get_u32, put_u32};
use rustdb_storage::{PageId, PAGE_CONTENT_SIZE};

pub const HEADER_SIZE: usize = 16;
pub const SLOT_SIZE: usize = 4;
/// Largest record that fits in an empty page (decision D3: no overflow pages yet).
pub const MAX_RECORD_SIZE: usize = PAGE_CONTENT_SIZE - HEADER_SIZE - SLOT_SIZE;

const NEXT_AT: usize = 0;
const SLOT_COUNT_AT: usize = 4;
const RECORD_START_AT: usize = 6;
const OWNER_AT: usize = 8;
const RESERVED_AT: usize = 12;

/// The checked header of a slotted page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub next: Option<PageId>,
    pub slot_count: u16,
    pub record_start: usize,
    pub owner: u32,
    /// Bytes used by live records.
    pub live_bytes: usize,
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

/// Result of [`update`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateOutcome {
    Updated,
    NotFound,
    /// The new record does not fit in this page; nothing was changed.
    NoRoom,
}

/// Formats empty page content for a new chain page.
pub fn init(c: &mut [u8], owner: u32) {
    c.fill(0);
    put_u16(c, RECORD_START_AT, c.len() as u16);
    put_u32(c, OWNER_AT, owner);
}

/// Reads and checks the header and slot array. `page` is only used in messages.
pub fn check(c: &[u8], page: PageId) -> Result<Header> {
    let bad = |msg: String| Error::Corrupt(format!("page {page}: {msg}"));
    if c.len() != PAGE_CONTENT_SIZE {
        return Err(bad(format!("content is {} bytes", c.len())));
    }
    if get_u32(c, RESERVED_AT) != 0 {
        return Err(bad("reserved slotted-page bytes are not zero".into()));
    }
    let slot_count = get_u16(c, SLOT_COUNT_AT);
    let record_start = get_u16(c, RECORD_START_AT) as usize;
    let slots_end = HEADER_SIZE + SLOT_SIZE * slot_count as usize;
    if slots_end > record_start || record_start > c.len() {
        return Err(bad(format!(
            "slot array ends at {slots_end} but records start at {record_start}"
        )));
    }
    let mut live_bytes = 0;
    for slot in 0..slot_count {
        let (offset, len) = slot_entry(c, slot);
        if (offset, len) == (0, 0) {
            continue;
        }
        if len == 0 || offset < record_start || offset + len > c.len() {
            return Err(bad(format!(
                "slot {slot} points outside the record area ({offset}, {len})"
            )));
        }
        live_bytes += len;
    }
    Ok(Header {
        next: match get_u32(c, NEXT_AT) {
            0 => None,
            n => Some(PageId(n)),
        },
        slot_count,
        record_start,
        owner: get_u32(c, OWNER_AT),
        live_bytes,
    })
}

/// The owner field, without checking the rest of the page.
pub fn owner(c: &[u8]) -> u32 {
    get_u32(c, OWNER_AT)
}

pub fn set_next(c: &mut [u8], next: Option<PageId>) {
    put_u32(c, NEXT_AT, next.map_or(0, |p| p.0));
}

/// The record in `slot`, or `None` if the slot is empty or does not exist.
pub fn record(c: &[u8], page: PageId, slot: u16) -> Result<Option<&[u8]>> {
    let h = check(c, page)?;
    Ok(record_in(c, &h, slot))
}

fn record_in<'a>(c: &'a [u8], h: &Header, slot: u16) -> Option<&'a [u8]> {
    if slot >= h.slot_count {
        return None;
    }
    match slot_entry(c, slot) {
        (0, 0) => None,
        (offset, len) => Some(&c[offset..offset + len]),
    }
}

/// Adds a record. Returns its slot, or `None` if the page has no room.
pub fn insert(c: &mut [u8], page: PageId, rec: &[u8]) -> Result<Option<u16>> {
    check_size(rec)?;
    let mut h = check(c, page)?;
    let reuse = (0..h.slot_count).find(|&s| slot_entry(c, s) == (0, 0));
    let needed = rec.len() + if reuse.is_some() { 0 } else { SLOT_SIZE };
    if h.total_free() < needed {
        return Ok(None);
    }
    if h.contiguous_free() < needed {
        compact(c, &h);
        h = check(c, page)?;
    }
    let slot = match reuse {
        Some(slot) => slot,
        None => {
            h.slot_count += 1;
            put_u16(c, SLOT_COUNT_AT, h.slot_count);
            h.slot_count - 1
        }
    };
    let start = h.record_start - rec.len();
    c[start..start + rec.len()].copy_from_slice(rec);
    set_slot(c, slot, start, rec.len());
    put_u16(c, RECORD_START_AT, start as u16);
    Ok(Some(slot))
}

/// Replaces the record in `slot`, keeping the slot number.
pub fn update(c: &mut [u8], page: PageId, slot: u16, rec: &[u8]) -> Result<UpdateOutcome> {
    check_size(rec)?;
    let h = check(c, page)?;
    let Some(old) = record_in(c, &h, slot) else {
        return Ok(UpdateOutcome::NotFound);
    };
    let old_len = old.len();
    let (offset, _) = slot_entry(c, slot);
    if rec.len() <= old_len {
        // Shrinking or same size: overwrite in place. Left-over bytes become free
        // space that compaction reclaims.
        c[offset..offset + rec.len()].copy_from_slice(rec);
        set_slot(c, slot, offset, rec.len());
        return Ok(UpdateOutcome::Updated);
    }
    if h.total_free() + old_len < rec.len() {
        return Ok(UpdateOutcome::NoRoom);
    }
    // Growing: drop the old record, then place the new one like an insert.
    set_slot(c, slot, 0, 0);
    let mut h = check(c, page)?;
    if h.contiguous_free() < rec.len() {
        compact(c, &h);
        h = check(c, page)?;
    }
    let start = h.record_start - rec.len();
    c[start..start + rec.len()].copy_from_slice(rec);
    set_slot(c, slot, start, rec.len());
    put_u16(c, RECORD_START_AT, start as u16);
    Ok(UpdateOutcome::Updated)
}

/// Empties a slot. Returns `false` if there was no record in it.
pub fn delete(c: &mut [u8], page: PageId, slot: u16) -> Result<bool> {
    let h = check(c, page)?;
    if record_in(c, &h, slot).is_none() {
        return Ok(false);
    }
    set_slot(c, slot, 0, 0);
    // Drop empty slots at the end of the array; other slot numbers do not change.
    let mut count = h.slot_count;
    while count > 0 && slot_entry(c, count - 1) == (0, 0) {
        count -= 1;
    }
    put_u16(c, SLOT_COUNT_AT, count);
    if count == 0 {
        put_u16(c, RECORD_START_AT, c.len() as u16);
    }
    Ok(true)
}

/// Moves all records together at the end of the page. Slot numbers do not change.
fn compact(c: &mut [u8], h: &Header) {
    let live: Vec<(u16, Vec<u8>)> = (0..h.slot_count)
        .filter_map(|s| record_in(c, h, s).map(|r| (s, r.to_vec())))
        .collect();
    let mut pos = c.len();
    for (slot, rec) in &live {
        pos -= rec.len();
        c[pos..pos + rec.len()].copy_from_slice(rec);
        set_slot(c, *slot, pos, rec.len());
    }
    let slots_end = h.slots_end();
    c[slots_end..pos].fill(0);
    put_u16(c, RECORD_START_AT, pos as u16);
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

fn slot_entry(c: &[u8], slot: u16) -> (usize, usize) {
    let at = HEADER_SIZE + SLOT_SIZE * slot as usize;
    (get_u16(c, at) as usize, get_u16(c, at + 2) as usize)
}

fn set_slot(c: &mut [u8], slot: u16, offset: usize, len: usize) {
    let at = HEADER_SIZE + SLOT_SIZE * slot as usize;
    put_u16(c, at, offset as u16);
    put_u16(c, at + 2, len as u16);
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

    #[test]
    fn new_page_is_empty_and_valid() {
        let c = empty();
        let h = check(&c, P).unwrap();
        assert_eq!(h.slot_count, 0);
        assert_eq!(h.next, None);
        assert_eq!(h.owner, 3);
        assert_eq!(h.total_free(), PAGE_CONTENT_SIZE - HEADER_SIZE);
        assert_eq!(record(&c, P, 0).unwrap(), None);
    }

    #[test]
    fn insert_and_read_back() {
        let mut c = empty();
        let a = insert(&mut c, P, b"alpha").unwrap().unwrap();
        let b = insert(&mut c, P, b"beta").unwrap().unwrap();
        assert_eq!((a, b), (0, 1));
        assert_eq!(record(&c, P, a).unwrap(), Some(&b"alpha"[..]));
        assert_eq!(record(&c, P, b).unwrap(), Some(&b"beta"[..]));
        assert_eq!(record(&c, P, 2).unwrap(), None);
    }

    #[test]
    fn fills_up_then_reports_no_room() {
        let mut c = empty();
        let mut n = 0;
        while insert(&mut c, P, &rec(1, 100)).unwrap().is_some() {
            n += 1;
        }
        // Each record costs 100 bytes plus a 4-byte slot.
        assert_eq!(n, (PAGE_CONTENT_SIZE - HEADER_SIZE) / 104);
        check(&c, P).unwrap();
    }

    #[test]
    fn largest_record_fits_in_an_empty_page() {
        let mut c = empty();
        assert_eq!(
            insert(&mut c, P, &rec(9, MAX_RECORD_SIZE)).unwrap(),
            Some(0)
        );
        assert_eq!(check(&c, P).unwrap().total_free(), 0);
        assert!(insert(&mut empty(), P, &rec(9, MAX_RECORD_SIZE + 1)).is_err());
        assert!(insert(&mut empty(), P, &[]).is_err());
    }

    #[test]
    fn deleted_slot_is_reused_and_others_keep_their_numbers() {
        let mut c = empty();
        for tag in 0..3 {
            insert(&mut c, P, &rec(tag, 10)).unwrap();
        }
        assert!(delete(&mut c, P, 1).unwrap());
        assert!(!delete(&mut c, P, 1).unwrap(), "already deleted");
        assert_eq!(record(&c, P, 1).unwrap(), None);
        assert_eq!(record(&c, P, 2).unwrap(), Some(&rec(2, 10)[..]));
        assert_eq!(insert(&mut c, P, &rec(7, 10)).unwrap(), Some(1));
        assert_eq!(record(&c, P, 1).unwrap(), Some(&rec(7, 10)[..]));
    }

    #[test]
    fn trailing_empty_slots_are_dropped() {
        let mut c = empty();
        for tag in 0..3 {
            insert(&mut c, P, &rec(tag, 10)).unwrap();
        }
        delete(&mut c, P, 1).unwrap();
        delete(&mut c, P, 2).unwrap();
        assert_eq!(check(&c, P).unwrap().slot_count, 1);
        delete(&mut c, P, 0).unwrap();
        let h = check(&c, P).unwrap();
        assert_eq!(h.slot_count, 0);
        assert_eq!(h.record_start, PAGE_CONTENT_SIZE);
    }

    #[test]
    fn compaction_reclaims_holes_and_keeps_slot_numbers() {
        let mut c = empty();
        let mut slots = Vec::new();
        while let Some(s) = insert(&mut c, P, &rec(slots.len() as u8, 200)).unwrap() {
            slots.push(s);
        }
        // Free every other record: lots of free space, but not in one piece.
        for s in slots.iter().step_by(2) {
            delete(&mut c, P, *s).unwrap();
        }
        let big = rec(0xEE, 380);
        let h = check(&c, P).unwrap();
        assert!(h.contiguous_free() < big.len() && h.total_free() >= big.len());
        let slot = insert(&mut c, P, &big)
            .unwrap()
            .expect("fits after compaction");
        assert_eq!(record(&c, P, slot).unwrap(), Some(&big[..]));
        for s in slots.iter().skip(1).step_by(2) {
            assert_eq!(
                record(&c, P, *s).unwrap(),
                Some(&rec(*s as u8, 200)[..]),
                "slot {s} kept its record"
            );
        }
    }

    #[test]
    fn update_in_place_grow_and_no_room() {
        let mut c = empty();
        let a = insert(&mut c, P, &rec(1, 50)).unwrap().unwrap();
        let b = insert(&mut c, P, &rec(2, 50)).unwrap().unwrap();
        assert_eq!(
            update(&mut c, P, a, &rec(3, 20)).unwrap(),
            UpdateOutcome::Updated
        );
        assert_eq!(record(&c, P, a).unwrap(), Some(&rec(3, 20)[..]));
        assert_eq!(
            update(&mut c, P, a, &rec(4, 900)).unwrap(),
            UpdateOutcome::Updated
        );
        assert_eq!(record(&c, P, a).unwrap(), Some(&rec(4, 900)[..]));
        assert_eq!(record(&c, P, b).unwrap(), Some(&rec(2, 50)[..]));
        assert_eq!(
            update(&mut c, P, 9, &rec(1, 5)).unwrap(),
            UpdateOutcome::NotFound
        );
        let before = c.clone();
        assert_eq!(
            update(&mut c, P, b, &rec(5, MAX_RECORD_SIZE)).unwrap(),
            UpdateOutcome::NoRoom
        );
        assert_eq!(c, before, "nothing changed");
    }

    #[test]
    fn growing_update_uses_compaction() {
        let mut c = empty();
        let mut slots = Vec::new();
        while let Some(s) = insert(&mut c, P, &rec(slots.len() as u8, 300)).unwrap() {
            slots.push(s);
        }
        delete(&mut c, P, slots[0]).unwrap();
        delete(&mut c, P, slots[2]).unwrap();
        // slot 1 grows by more than any single hole.
        assert_eq!(
            update(&mut c, P, slots[1], &rec(0xAB, 800)).unwrap(),
            UpdateOutcome::Updated
        );
        assert_eq!(record(&c, P, slots[1]).unwrap(), Some(&rec(0xAB, 800)[..]));
        assert_eq!(record(&c, P, slots[3]).unwrap(), Some(&rec(3, 300)[..]));
    }

    #[test]
    fn damaged_headers_are_rejected() {
        let mut c = empty();
        insert(&mut c, P, b"abc").unwrap();

        let mut zeroed = vec![0u8; PAGE_CONTENT_SIZE];
        zeroed[0] = 0;
        assert!(check(&zeroed, P).is_err(), "never initialised");

        let mut bad = c.clone();
        put_u16(&mut bad, SLOT_COUNT_AT, 2000);
        assert!(check(&bad, P)
            .unwrap_err()
            .to_string()
            .contains("slot array"));

        let mut bad = c.clone();
        set_slot(&mut bad, 0, 10, 3); // inside the header
        assert!(check(&bad, P).unwrap_err().to_string().contains("slot 0"));

        let mut bad = c.clone();
        set_slot(&mut bad, 0, PAGE_CONTENT_SIZE - 2, 3); // past the end
        assert!(check(&bad, P).is_err());

        let mut bad = c.clone();
        set_slot(&mut bad, 0, PAGE_CONTENT_SIZE - 3, 0); // length 0, offset not 0
        assert!(check(&bad, P).is_err());

        let mut bad = c;
        bad[RESERVED_AT] = 1;
        assert!(check(&bad, P).unwrap_err().to_string().contains("reserved"));
    }

    #[test]
    fn next_pointer_round_trips() {
        let mut c = empty();
        set_next(&mut c, Some(PageId(42)));
        assert_eq!(check(&c, P).unwrap().next, Some(PageId(42)));
        set_next(&mut c, None);
        assert_eq!(check(&c, P).unwrap().next, None);
    }
}
