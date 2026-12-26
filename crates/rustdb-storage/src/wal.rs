//! The write-ahead log, `<database>-wal` (Phase 6 design note Â§5 and Â§6).
//!
//! The log holds the pages of committed transactions that may not be in the data file
//! yet. Each transaction is a run of page images (the whole page after the change)
//! followed by a commit record. A transaction counts only once its commit record has
//! been forced to disk; anything after the last complete commit record is a torn tail
//! and ignored.
//!
//! ```text
//! header, 64 bytes
//!   0  magic "RUSTWAL\0"      8  log version u32     12  page size u32
//!   16 database id u64        24 first LSN u64       32..60 zero
//!   60 CRC-32 of bytes 0..60
//! record
//!   length u32 (of the whole record) | type u8 | LSN u64 | body | CRC-32 of the rest
//!   type 1, page image: page number u32, then the 4096 bytes of the page
//!   type 2, commit:     number of page images in the transaction u32
//! ```
//!
//! LSNs start at 1 and grow by one per record for the life of the database. A page
//! image carries its LSN in the page header too (the Page LSN).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use rustdb_common::{Error, Result, PAGE_SIZE};

use crate::bytes::{get_u32, get_u64, put_u32, put_u64};
use crate::crc32::checksum;
use crate::fs::{FileIo, FileSystem, OpenMode};
use crate::page::{Lsn, Page, PageId};

pub const WAL_MAGIC: [u8; 8] = *b"RUSTWAL\0";
pub const WAL_VERSION: u32 = 1;
pub const WAL_HEADER_SIZE: u64 = 64;

const TYPE_PAGE: u8 = 1;
const TYPE_COMMIT: u8 = 2;
/// length, type, LSN.
const RECORD_HEAD: usize = 4 + 1 + 8;
const PAGE_RECORD_SIZE: usize = RECORD_HEAD + 4 + PAGE_SIZE + 4;
const COMMIT_RECORD_SIZE: usize = RECORD_HEAD + 4 + 4;

/// The log file next to a database file: `shop.rdb` â†’ `shop.rdb-wal`.
pub fn wal_path(database: &Path) -> PathBuf {
    let mut name = database.as_os_str().to_owned();
    name.push("-wal");
    PathBuf::from(name)
}

/// What reading a log found.
#[derive(Debug, Default)]
pub struct Recovered {
    /// The newest committed image of each page.
    pub images: BTreeMap<PageId, Page>,
    /// Committed transactions in the log.
    pub transactions: u64,
    /// Page images in those transactions (a page changed twice counts twice).
    pub page_images: u64,
    /// LSN of the last commit record, or `first_lsn - 1` if there is none.
    pub last_lsn: Lsn,
    /// Bytes after the last commit record: a transaction that never committed, or a
    /// torn or damaged tail.
    pub ignored_bytes: u64,
    /// Why reading stopped before the end of the file, if it did.
    pub stopped_because: Option<String>,
    /// The pages of each transaction in order, if [`Wal::open`] was asked for them.
    pub commits: Vec<Vec<Page>>,
}

/// An open log, positioned to append after its last committed transaction.
#[derive(Debug)]
pub struct Wal {
    file: Box<dyn FileIo>,
    path: PathBuf,
    database_id: u64,
    first_lsn: Lsn,
    /// LSN of the last record written and synced.
    last_lsn: Lsn,
    /// Where the next record goes.
    end: u64,
    /// Something was written and not yet forced to disk.
    unsynced: bool,
}

impl Wal {
    /// Creates (or empties) the log of database `database_id`, starting at `first_lsn`.
    pub fn create(
        fs: &dyn FileSystem,
        path: &Path,
        database_id: u64,
        first_lsn: Lsn,
    ) -> Result<Wal> {
        let file = fs.open(path, OpenMode::CreateOrTruncate)?;
        let mut wal = Wal {
            file,
            path: path.to_path_buf(),
            database_id,
            first_lsn,
            last_lsn: first_lsn - 1,
            end: WAL_HEADER_SIZE,
            unsynced: false,
        };
        wal.reset(first_lsn)?;
        Ok(wal)
    }

    /// Opens the log of database `database_id` and reads it. Writing starts after the
    /// last committed transaction; the caller replays what was read and then calls
    /// [`Wal::reset`] (a checkpoint) before the first append if anything was found.
    ///
    /// With `commits`, also returns every transaction, not only the newest images.
    pub fn open(
        fs: &dyn FileSystem,
        path: &Path,
        database_id: u64,
        commits: bool,
    ) -> Result<(Wal, Recovered)> {
        let mut file = fs.open(path, OpenMode::Existing)?;
        let len = file.len()?;
        let mut bytes = vec![0u8; len as usize];
        file.read_exact_at(0, &mut bytes)?;
        let (first_lsn, recovered) = read_log(&bytes, path, database_id, commits)?;
        let end = len - recovered.ignored_bytes;
        let wal = Wal {
            file,
            path: path.to_path_buf(),
            database_id,
            first_lsn,
            last_lsn: recovered.last_lsn,
            end,
            unsynced: false,
        };
        Ok((wal, recovered))
    }

    /// Reads a log without keeping it open for writing (read-only tools). A missing
    /// file reads as an empty log.
    pub fn read(fs: &dyn FileSystem, path: &Path, database_id: u64) -> Result<(Lsn, Recovered)> {
        if !fs.exists(path) {
            return Ok((0, Recovered::default()));
        }
        let (wal, recovered) = Wal::open(fs, path, database_id, false)?;
        Ok((wal.first_lsn, recovered))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn first_lsn(&self) -> Lsn {
        self.first_lsn
    }

    /// LSN of the last record that is on disk (`first_lsn - 1` for an empty log).
    pub fn last_lsn(&self) -> Lsn {
        self.last_lsn
    }

    /// Size of the log in bytes, header included.
    pub fn size(&self) -> u64 {
        self.end
    }

    /// Whether the log holds no record.
    pub fn is_empty(&self) -> bool {
        self.end == WAL_HEADER_SIZE
    }

    /// Writes one transaction: an image of each page, then a commit record, then
    /// forces the log to disk. Each page gets its LSN set (and its checksum sealed)
    /// before it is written. Returns the LSN of the commit record. Once this returns,
    /// the transaction survives any crash.
    ///
    /// Without `sync` it does so only after [`Wal::sync`]: for commits that can be had
    /// again from elsewhere.
    pub fn append(&mut self, pages: &mut [Page], sync: bool) -> Result<Lsn> {
        let mut buf = Vec::with_capacity(pages.len() * PAGE_RECORD_SIZE + COMMIT_RECORD_SIZE);
        let mut lsn = self.last_lsn;
        for page in pages.iter_mut() {
            lsn += 1;
            page.set_lsn(lsn);
            let mut body = Vec::with_capacity(4 + PAGE_SIZE);
            body.extend_from_slice(&page.id().0.to_le_bytes());
            body.extend_from_slice(page.seal());
            push_record(&mut buf, TYPE_PAGE, lsn, &body);
        }
        lsn += 1;
        push_record(
            &mut buf,
            TYPE_COMMIT,
            lsn,
            &(pages.len() as u32).to_le_bytes(),
        );
        self.file.write_all_at(self.end, &buf)?;
        self.unsynced = true;
        if sync {
            self.sync()?;
        }
        self.end += buf.len() as u64;
        self.last_lsn = lsn;
        Ok(lsn)
    }

    /// Forces what was appended to disk, if it is not there yet.
    pub fn sync(&mut self) -> Result<()> {
        if self.unsynced {
            self.file.sync()?;
            self.unsynced = false;
        }
        Ok(())
    }

    /// Empties the log, which then starts at `first_lsn` (after a checkpoint: the data
    /// file holds everything up to `first_lsn - 1`).
    pub fn reset(&mut self, first_lsn: Lsn) -> Result<()> {
        let header = header_bytes(self.database_id, first_lsn);
        self.file.write_all_at(0, &header)?;
        self.file.set_len(WAL_HEADER_SIZE)?;
        self.file.sync()?;
        self.first_lsn = first_lsn;
        self.last_lsn = first_lsn - 1;
        self.end = WAL_HEADER_SIZE;
        self.unsynced = false;
        Ok(())
    }
}

fn header_bytes(database_id: u64, first_lsn: Lsn) -> [u8; WAL_HEADER_SIZE as usize] {
    let mut h = [0u8; WAL_HEADER_SIZE as usize];
    h[..8].copy_from_slice(&WAL_MAGIC);
    put_u32(&mut h, 8, WAL_VERSION);
    put_u32(&mut h, 12, PAGE_SIZE as u32);
    put_u64(&mut h, 16, database_id);
    put_u64(&mut h, 24, first_lsn);
    let crc = checksum(&h[..60]);
    put_u32(&mut h, 60, crc);
    h
}

fn push_record(buf: &mut Vec<u8>, kind: u8, lsn: Lsn, body: &[u8]) {
    let start = buf.len();
    let len = (RECORD_HEAD + body.len() + 4) as u32;
    buf.extend_from_slice(&len.to_le_bytes());
    buf.push(kind);
    buf.extend_from_slice(&lsn.to_le_bytes());
    buf.extend_from_slice(body);
    let crc = checksum(&buf[start..]);
    buf.extend_from_slice(&crc.to_le_bytes());
}

/// Checks the header, then reads records until the end or the first one that is not
/// whole and right. Returns the first LSN and what the committed transactions hold.
fn read_log(bytes: &[u8], path: &Path, database_id: u64, keep: bool) -> Result<(Lsn, Recovered)> {
    let shown = path.display();
    let corrupt = |what: String| Error::Corrupt(format!("log {shown}: {what}"));
    if bytes.len() < WAL_HEADER_SIZE as usize {
        return Err(corrupt(format!(
            "{} bytes, shorter than its 64-byte header",
            bytes.len()
        )));
    }
    let h = &bytes[..WAL_HEADER_SIZE as usize];
    if h[..8] != WAL_MAGIC {
        return Err(corrupt("not a RustDB log (wrong magic bytes)".into()));
    }
    if get_u32(h, 60) != checksum(&h[..60]) {
        return Err(corrupt("header checksum mismatch".into()));
    }
    let version = get_u32(h, 8);
    if version != WAL_VERSION {
        return Err(corrupt(format!("unsupported log version {version}")));
    }
    let page_size = get_u32(h, 12);
    if page_size as usize != PAGE_SIZE {
        return Err(corrupt(format!("unsupported page size {page_size}")));
    }
    if h[32..60].iter().any(|&b| b != 0) {
        return Err(corrupt("reserved header bytes are not zero".into()));
    }
    let id = get_u64(h, 16);
    if id != database_id {
        return Err(corrupt(format!(
            "belongs to another database (log id {id:016x}, database id \
             {database_id:016x}); it must not be replayed into this file"
        )));
    }
    let first_lsn = get_u64(h, 24);
    if first_lsn == 0 {
        return Err(corrupt("first LSN is 0".into()));
    }

    let mut rec = Recovered {
        last_lsn: first_lsn - 1,
        ..Recovered::default()
    };
    let mut at = WAL_HEADER_SIZE as usize;
    let mut committed_end = at;
    let mut expected = first_lsn;
    let mut open: Vec<Page> = Vec::new();
    let stop = loop {
        if at == bytes.len() {
            break None;
        }
        let Some(head) = bytes.get(at..at + RECORD_HEAD) else {
            break Some("a record is cut short".to_string());
        };
        let len = get_u32(head, 0) as usize;
        let kind = head[4];
        let lsn = get_u64(head, 5);
        let wanted = match kind {
            TYPE_PAGE => PAGE_RECORD_SIZE,
            TYPE_COMMIT => COMMIT_RECORD_SIZE,
            _ => break Some(format!("record type {kind} at byte {at} is unknown")),
        };
        if len != wanted {
            break Some(format!("record at byte {at} has length {len}"));
        }
        let Some(record) = bytes.get(at..at + len) else {
            break Some("a record is cut short".to_string());
        };
        if get_u32(record, len - 4) != checksum(&record[..len - 4]) {
            break Some(format!("record at byte {at}: checksum mismatch"));
        }
        if lsn != expected {
            break Some(format!(
                "record at byte {at} has LSN {lsn}, expected {expected}"
            ));
        }
        let body = &record[RECORD_HEAD..len - 4];
        if kind == TYPE_PAGE {
            let id = PageId(get_u32(body, 0));
            let mut page_bytes = Box::new([0u8; PAGE_SIZE]);
            page_bytes.copy_from_slice(&body[4..]);
            match Page::from_bytes(id, page_bytes) {
                Ok(page) if page.lsn() == lsn => open.push(page),
                Ok(page) => {
                    break Some(format!(
                        "image of page {id} carries LSN {}, its record {lsn}",
                        page.lsn()
                    ))
                }
                Err(e) => break Some(format!("image of page {id}: {e}")),
            }
        } else {
            let count = get_u32(body, 0) as usize;
            if count != open.len() {
                break Some(format!(
                    "commit record at byte {at} counts {count} pages, the transaction has {}",
                    open.len()
                ));
            }
            rec.transactions += 1;
            rec.page_images += count as u64;
            if keep {
                rec.commits.push(open.clone());
            }
            for page in open.drain(..) {
                rec.images.insert(page.id(), page);
            }
            rec.last_lsn = lsn;
            committed_end = at + len;
        }
        expected += 1;
        at += len;
    };
    rec.ignored_bytes = (bytes.len() - committed_end) as u64;
    rec.stopped_because = match stop {
        Some(why) => Some(why),
        None if !open.is_empty() => Some("the last transaction has no commit record".into()),
        None => None,
    };
    Ok((first_lsn, rec))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::{Crash, MemFs};
    use crate::page::PageType;

    const ID: u64 = 0x1234_5678_9abc_def0;

    fn page(id: u32, tag: u8) -> Page {
        let mut p = Page::new(PageId(id), PageType::Table);
        p.content_mut()[0] = tag;
        p
    }

    fn tags(rec: &Recovered) -> Vec<(u32, u8, Lsn)> {
        rec.images
            .values()
            .map(|p| (p.id().0, p.content()[0], p.lsn()))
            .collect()
    }

    fn reopen(fs: &MemFs) -> Recovered {
        Wal::open(fs, Path::new("w"), ID, false).unwrap().1
    }

    #[test]
    fn committed_transactions_come_back() {
        let fs = MemFs::new();
        let mut wal = Wal::create(&fs, Path::new("w"), ID, 1).unwrap();
        assert!(wal.is_empty());
        assert_eq!(wal.append(&mut [page(3, 1), page(4, 1)], true).unwrap(), 3);
        assert_eq!(wal.append(&mut [page(3, 2)], true).unwrap(), 5);
        assert_eq!(wal.last_lsn(), 5);
        drop(wal);
        fs.crash(Crash::LoseAll); // all of it was synced
        let rec = reopen(&fs);
        assert_eq!(rec.transactions, 2);
        assert_eq!(rec.page_images, 3);
        assert_eq!(rec.last_lsn, 5);
        assert_eq!(rec.ignored_bytes, 0);
        assert!(rec.stopped_because.is_none());
        // The newest image of each page, with the LSN of its record.
        assert_eq!(tags(&rec), [(3, 2, 4), (4, 1, 2)]);
    }

    #[test]
    fn a_tail_cut_at_any_byte_keeps_exactly_the_complete_transactions() {
        let fs = MemFs::new();
        let mut wal = Wal::create(&fs, Path::new("w"), ID, 7).unwrap();
        wal.append(&mut [page(1, 1)], true).unwrap();
        let first_end = wal.size();
        wal.append(&mut [page(2, 2), page(1, 3)], true).unwrap();
        let full = fs.read("w").unwrap();
        drop(wal);
        for cut in WAL_HEADER_SIZE as usize..full.len() {
            fs.write("w", full[..cut].to_vec());
            let rec = reopen(&fs);
            if cut < first_end as usize {
                assert_eq!(rec.transactions, 0, "cut {cut}");
                assert_eq!(rec.last_lsn, 6);
            } else {
                assert_eq!(rec.transactions, 1, "cut {cut}");
                assert_eq!(tags(&rec), [(1, 1, 7)]);
            }
            let kept = if cut < first_end as usize {
                WAL_HEADER_SIZE as usize
            } else {
                first_end as usize
            };
            assert_eq!(rec.ignored_bytes as usize, cut - kept, "cut {cut}");
            assert_eq!(rec.stopped_because.is_some(), cut != kept, "cut {cut}");
        }
    }

    #[test]
    fn any_flipped_byte_in_a_record_ends_the_log_there() {
        let fs = MemFs::new();
        let mut wal = Wal::create(&fs, Path::new("w"), ID, 1).unwrap();
        wal.append(&mut [page(1, 1)], true).unwrap();
        let first_end = wal.size() as usize;
        wal.append(&mut [page(2, 2)], true).unwrap();
        let full = fs.read("w").unwrap();
        drop(wal);
        // Every byte of the second transaction, and a sample of the first.
        let positions = (64..first_end).step_by(97).chain(first_end..full.len());
        for at in positions {
            let mut bytes = full.clone();
            bytes[at] ^= 0x40;
            fs.write("w", bytes);
            let rec = reopen(&fs);
            let want = usize::from(at >= first_end);
            assert_eq!(rec.transactions as usize, want, "byte {at}");
            assert!(rec.stopped_because.is_some(), "byte {at}");
        }
    }

    #[test]
    fn records_out_of_sequence_or_miscounted_are_not_trusted() {
        let fs = MemFs::new();
        let mut buf = header_bytes(ID, 1).to_vec();
        let mut p = page(1, 1);
        p.set_lsn(1);
        let mut body = 1u32.to_le_bytes().to_vec();
        body.extend_from_slice(p.seal());
        push_record(&mut buf, TYPE_PAGE, 1, &body);
        // LSN 3 instead of 2.
        let mut skipped = buf.clone();
        push_record(&mut skipped, TYPE_COMMIT, 3, &1u32.to_le_bytes());
        fs.write("w", skipped);
        assert!(reopen(&fs).stopped_because.unwrap().contains("expected 2"));
        // A commit that counts two pages for one image.
        let mut miscounted = buf.clone();
        push_record(&mut miscounted, TYPE_COMMIT, 2, &2u32.to_le_bytes());
        fs.write("w", miscounted);
        let rec = reopen(&fs);
        assert_eq!(rec.transactions, 0);
        assert!(rec.stopped_because.unwrap().contains("counts 2 pages"));
        // An image whose Page LSN is not its record's.
        let mut wrong = header_bytes(ID, 1).to_vec();
        let mut p = page(1, 1);
        p.set_lsn(9);
        let mut body = 1u32.to_le_bytes().to_vec();
        body.extend_from_slice(p.seal());
        push_record(&mut wrong, TYPE_PAGE, 1, &body);
        fs.write("w", wrong);
        assert!(reopen(&fs)
            .stopped_because
            .unwrap()
            .contains("carries LSN 9"));
    }

    #[test]
    fn a_bad_header_or_another_databases_log_is_refused() {
        let fs = MemFs::new();
        drop(Wal::create(&fs, Path::new("w"), ID, 1).unwrap());
        let good = fs.read("w").unwrap();
        let err = Wal::open(&fs, Path::new("w"), ID + 1, false).unwrap_err();
        assert!(err.to_string().contains("another database"), "{err}");
        for (at, what) in [(0, "magic"), (9, "checksum"), (40, "checksum")] {
            let mut bad = good.clone();
            bad[at] ^= 1;
            fs.write("w", bad);
            let err = Wal::open(&fs, Path::new("w"), ID, false).unwrap_err();
            assert!(err.to_string().contains(what), "{at}: {err}");
        }
        fs.write("w", good[..63].to_vec());
        let err = Wal::open(&fs, Path::new("w"), ID, false).unwrap_err();
        assert!(
            err.to_string().contains("shorter than its 64-byte header"),
            "{err}"
        );
    }

    #[test]
    fn reset_empties_the_log_and_lsns_continue() {
        let fs = MemFs::new();
        let mut wal = Wal::create(&fs, Path::new("w"), ID, 1).unwrap();
        wal.append(&mut [page(1, 1)], true).unwrap();
        wal.reset(3).unwrap();
        assert!(wal.is_empty());
        assert_eq!(wal.append(&mut [page(1, 2)], true).unwrap(), 4);
        drop(wal);
        let (wal, rec) = Wal::open(&fs, Path::new("w"), ID, false).unwrap();
        assert_eq!(wal.first_lsn(), 3);
        assert_eq!(tags(&rec), [(1, 2, 3)]);
    }

    #[test]
    fn a_missing_log_reads_as_empty_for_read_only_use() {
        let fs = MemFs::new();
        let (first, rec) = Wal::read(&fs, Path::new("none"), ID).unwrap();
        assert_eq!((first, rec.transactions), (0, 0));
        assert_eq!(
            wal_path(Path::new("dir/shop.rdb")),
            Path::new("dir/shop.rdb-wal")
        );
    }
}
