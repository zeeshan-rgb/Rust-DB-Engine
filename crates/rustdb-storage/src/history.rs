//! The history of changes (Phase 14 design note §4): every commit, kept for a while in
//! files of its own. From it a backup is brought forward to any moment, and copies of the
//! database on other computers are kept up to date.
//!
//! ```text
//! NAME-<history id, 16 hex digits>-<first LSN, 20 digits>.rdbh
//! header, 64 bytes
//!   0  magic "RUSTHIST"   8  version u32          12  page size u32
//!   16 history id u64     24 first LSN u64        32  time of creation u64
//!   40..60 zero           60 CRC-32 of bytes 0..60
//! record, one per commit
//!   length u32 (of the whole record) | first LSN u64 | last LSN u64 | time u64
//!   | number of pages u32 | the pages | CRC-32 of everything before it
//! page
//!   number u32 | from u8 (0: a page of zeros, 1: the page before this commit)
//!   | number of runs u16 | runs: at u16, length u16, the bytes
//! ```
//!
//! Times are milliseconds since 1970. A page made from its runs carries its own checksum
//! and LSN, which are compared: a history applied to anything but the state it follows is
//! noticed.
//!
//! The history is written after the write-ahead log and never forced to disk with a
//! commit, but always before the log is emptied. What a crash took from its end is still
//! in the log, and added when the database is opened.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use rustdb_common::{time::unix_millis, warn, Error, Result, PAGE_SIZE};

use crate::bytes::{get_u32, get_u64, put_u32, put_u64};
use crate::crc32::checksum;
use crate::fs::{FileIo, FileSystem};
use crate::page::{Lsn, Page, PageId};

const MAGIC: [u8; 8] = *b"RUSTHIST";
const VERSION: u32 = 1;
const HEADER: usize = 64;
/// length, first LSN, last LSN, time, number of pages.
const RECORD_HEAD: usize = 4 + 8 + 8 + 8 + 4;
/// No commit is larger; protects from reserving memory for a damaged length.
const MAX_RECORD: usize = 256 * 1024 * 1024;
/// A file larger than this is followed by a new one.
pub const HISTORY_FILE_BYTES: u64 = 64 * 1024 * 1024;
const ENDING: &str = "rdbh";

/// Where a database keeps its history, and for how long.
#[derive(Debug, Clone)]
pub struct HistoryOptions {
    pub dir: PathBuf,
    /// Files whose last commit is older are deleted.
    pub keep: Duration,
    /// See [`HISTORY_FILE_BYTES`].
    pub file_bytes: u64,
}

impl HistoryOptions {
    pub fn new(dir: impl Into<PathBuf>, keep: Duration) -> HistoryOptions {
        HistoryOptions {
            dir: dir.into(),
            keep,
            file_bytes: HISTORY_FILE_BYTES,
        }
    }
}

/// How one commit changed one page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageChange {
    pub id: PageId,
    /// Based on the page before the commit, or else on zeros.
    from_old: bool,
    runs: Vec<(u16, Vec<u8>)>,
}

/// One commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Commit {
    pub first_lsn: Lsn,
    pub last_lsn: Lsn,
    /// Milliseconds since 1970, by the clock of the main server.
    pub time: u64,
    pub pages: Vec<PageChange>,
}

impl PageChange {
    /// `new` must be sealed. Without `old`, the change holds the whole page.
    pub(crate) fn between(old: Option<&Page>, new: &Page) -> PageChange {
        /// Runs closer to each other than this are written as one.
        const GAP: usize = 8;
        let zeros = [0u8; PAGE_SIZE];
        let from = old.map_or(&zeros, Page::bytes);
        let to = new.bytes();
        let mut runs: Vec<(u16, Vec<u8>)> = Vec::new();
        let mut last = 0; // End of the last run.
        let mut at = 0;
        while at < PAGE_SIZE {
            // Equal stretches are long: compare them in large steps.
            if at + 32 <= PAGE_SIZE && from[at..at + 32] == to[at..at + 32] {
                at += 32;
                continue;
            }
            if from[at] == to[at] {
                at += 1;
                continue;
            }
            let start = at;
            while at < PAGE_SIZE && from[at] != to[at] {
                at += 1;
            }
            match runs.last_mut() {
                Some((_, bytes)) if start - last < GAP => bytes.extend(&to[last..at]),
                _ => runs.push((start as u16, to[start..at].to_vec())),
            }
            last = at;
        }
        PageChange {
            id: new.id(),
            from_old: old.is_some(),
            runs,
        }
    }

    /// Whether [`PageChange::apply`] needs the page as it was before.
    pub fn needs_old(&self) -> bool {
        self.from_old
    }

    /// The page after the commit.
    pub(crate) fn apply(&self, old: Option<&Page>) -> Result<Page> {
        let mut bytes = Box::new([0u8; PAGE_SIZE]);
        if self.from_old {
            let old = old.ok_or_else(|| {
                Error::Corrupt(format!(
                    "the history changes page {}, which is missing",
                    self.id
                ))
            })?;
            bytes.copy_from_slice(old.bytes());
        }
        for (at, run) in &self.runs {
            let at = usize::from(*at);
            let place = bytes.get_mut(at..at + run.len());
            place
                .ok_or_else(|| damaged("a change reaches beyond its page"))?
                .copy_from_slice(run);
        }
        Page::from_bytes(self.id, bytes).map_err(|e| {
            Error::Corrupt(format!(
                "the history does not fit this database, or is damaged: {e}"
            ))
        })
    }
}

fn damaged(what: &str) -> Error {
    Error::Corrupt(format!("damaged history: {what}"))
}

impl Commit {
    /// `pages` are sealed, with their LSNs.
    pub(crate) fn new(
        last_lsn: Lsn,
        time: u64,
        pages: &[Page],
        mut old: impl FnMut(PageId) -> Option<Page>,
    ) -> Commit {
        Commit {
            first_lsn: last_lsn - pages.len() as u64,
            last_lsn,
            time,
            pages: pages
                .iter()
                .map(|new| PageChange::between(old(new.id()).as_ref(), new))
                .collect(),
        }
    }

    pub fn encode(&self, out: &mut Vec<u8>) {
        let start = out.len();
        out.extend([0; 4]);
        out.extend(self.first_lsn.to_le_bytes());
        out.extend(self.last_lsn.to_le_bytes());
        out.extend(self.time.to_le_bytes());
        out.extend((self.pages.len() as u32).to_le_bytes());
        for page in &self.pages {
            out.extend(page.id.0.to_le_bytes());
            out.push(u8::from(page.from_old));
            out.extend((page.runs.len() as u16).to_le_bytes());
            for (at, bytes) in &page.runs {
                out.extend(at.to_le_bytes());
                out.extend((bytes.len() as u16).to_le_bytes());
                out.extend(bytes);
            }
        }
        let len = (out.len() - start + 4) as u32;
        out[start..start + 4].copy_from_slice(&len.to_le_bytes());
        let crc = checksum(&out[start..]);
        out.extend(crc.to_le_bytes());
    }

    /// Reads the commit that `bytes` begin with, and says how many bytes it takes.
    /// `None` if they end before the commit does.
    pub fn decode(bytes: &[u8]) -> Result<Option<(Commit, usize)>> {
        let Some(len) = record_length(bytes)? else {
            return Ok(None);
        };
        let Some(record) = bytes.get(..len) else {
            return Ok(None);
        };
        let (body, crc) = record.split_at(len - 4);
        if get_u32(crc, 0) != checksum(body) {
            return Err(damaged("checksum mismatch"));
        }
        let short = || damaged("a commit is shorter than it says");
        let mut rest = &body[RECORD_HEAD..];
        let mut take = |n: usize| -> Result<&[u8]> {
            if rest.len() < n {
                return Err(short());
            }
            let (taken, left) = rest.split_at(n);
            rest = left;
            Ok(taken)
        };
        let count = get_u32(body, 28);
        let (first_lsn, last_lsn) = (get_u64(body, 4), get_u64(body, 12));
        if first_lsn == 0 || first_lsn.checked_add(u64::from(count)) != Some(last_lsn) {
            return Err(damaged("a commit has impossible LSNs"));
        }
        let mut pages = Vec::new();
        for _ in 0..count {
            let head = take(7)?;
            let id = PageId(get_u32(head, 0));
            let from_old = match head[4] {
                0 => false,
                1 => true,
                other => return Err(damaged(&format!("a page made from {other}"))),
            };
            let runs = u16::from_le_bytes([head[5], head[6]]);
            let mut found = Vec::new();
            for _ in 0..runs {
                let head = take(4)?;
                let at = u16::from_le_bytes([head[0], head[1]]);
                let len = u16::from_le_bytes([head[2], head[3]]);
                found.push((at, take(usize::from(len))?.to_vec()));
            }
            pages.push(PageChange {
                id,
                from_old,
                runs: found,
            });
        }
        if !rest.is_empty() {
            return Err(damaged("a commit is longer than it says"));
        }
        let commit = Commit {
            first_lsn,
            last_lsn,
            time: get_u64(body, 20),
            pages,
        };
        Ok(Some((commit, len)))
    }
}

/// The length of the record that `bytes` begin with, if they hold that much.
fn record_length(bytes: &[u8]) -> Result<Option<usize>> {
    let Some(head) = bytes.get(..4) else {
        return Ok(None);
    };
    let len = get_u32(head, 0) as usize;
    if !(RECORD_HEAD + 4..=MAX_RECORD).contains(&len) {
        return Err(damaged(&format!("a commit of {len} bytes")));
    }
    Ok(Some(len))
}

/// A file of the history, by its name.
#[derive(Debug, Clone)]
struct Part {
    path: PathBuf,
    id: u64,
    first_lsn: Lsn,
}

/// The name of `database` that its history files begin with.
fn stem(database: &Path) -> String {
    let stem = database.file_stem().unwrap_or_default();
    stem.to_string_lossy().into_owned()
}

/// Splits a history file's name into the database's name, history id and first LSN.
fn parse_name(path: &Path) -> Option<(String, Part)> {
    let name = path.file_name()?.to_str()?;
    let name = name.strip_suffix(ENDING)?.strip_suffix('.')?;
    let (rest, lsn) = name.rsplit_once('-')?;
    let (stem, id) = rest.rsplit_once('-')?;
    let digits = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_hexdigit());
    if !digits(id, 16) || !digits(lsn, 20) {
        return None;
    }
    let part = Part {
        path: path.to_path_buf(),
        id: u64::from_str_radix(id, 16).ok()?,
        first_lsn: lsn.parse().ok()?,
    };
    Some((stem.to_string(), part))
}

/// The files of history `id` in `dir`, in order.
fn parts(fs: &dyn FileSystem, dir: &Path, id: u64) -> Result<Vec<Part>> {
    let files = fs.list(dir)?;
    let mut parts: Vec<Part> = files
        .iter()
        .filter_map(|f| Some(parse_name(f)?.1))
        .collect();
    parts.retain(|p| p.id == id);
    parts.sort_by_key(|p| p.first_lsn);
    Ok(parts)
}

/// Checks a file's header and returns when the file was begun.
fn read_header(file: &mut dyn FileIo, part: &Part) -> Result<u64> {
    let wrong = |what: &str| damaged(&format!("{}: {what}", part.path.display()));
    let mut h = [0u8; HEADER];
    match file.read_exact_at(0, &mut h) {
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
            return Err(wrong("shorter than its header"))
        }
        other => other?,
    }
    if h[..8] != MAGIC || get_u32(&h, 60) != checksum(&h[..60]) {
        return Err(wrong("not a history file, or its header is damaged"));
    }
    if (get_u32(&h, 8), get_u32(&h, 12)) != (VERSION, PAGE_SIZE as u32) {
        return Err(wrong("written by another version of RustDB"));
    }
    if (get_u64(&h, 16), get_u64(&h, 24)) != (part.id, part.first_lsn) {
        return Err(wrong("its name and its header do not agree"));
    }
    Ok(get_u64(&h, 32))
}

/// The history of an open database: written by its commits, read by whoever sends it to
/// copies.
#[derive(Debug)]
pub struct History {
    fs: Arc<dyn FileSystem>,
    options: HistoryOptions,
    stem: String,
    id: u64,
    inner: Mutex<Inner>,
    more: Condvar,
}

#[derive(Debug)]
struct Inner {
    /// The file being written, if one was begun.
    file: Option<Box<dyn FileIo>>,
    end: u64,
    /// The last commit in the history, or the one it begins after.
    last_lsn: Lsn,
    /// Its time; 0 if there is none yet.
    last_time: u64,
    /// Records the disk did not take.
    pending: Vec<u8>,
    unsynced: bool,
    /// Why the disk did not take them.
    failed: Option<String>,
    /// Forcing it to disk failed. The operating system may have dropped what it did not
    /// write, and say yes the next time: only the write-ahead log is known to have it.
    lost: bool,
}

impl Inner {
    fn sync_file(&mut self) -> Result<()> {
        if self.lost {
            return Err(Error::Io(std::io::Error::other(
                "it could not be forced to disk: start RustDB again when the disk works",
            )));
        }
        if let Some(file) = &mut self.file {
            if let Err(e) = file.sync() {
                self.lost = true;
                self.failed = Some(e.to_string());
                return Err(e.into());
            }
        }
        Ok(())
    }
}

/// What [`History::open`] found.
pub(crate) enum Opened {
    Ready(Arc<History>),
    /// The history has commits that the database does not: the file is an older state.
    Ahead,
}

impl History {
    /// Opens history `id` of a database whose last commit is `last_lsn`, adding the
    /// commits of its write-ahead log that are missing. Everything is on disk afterwards.
    pub(crate) fn open(
        fs: Arc<dyn FileSystem>,
        options: HistoryOptions,
        database: &Path,
        id: u64,
        last_lsn: Lsn,
        log: &[Vec<Page>],
    ) -> Result<Opened> {
        fs.create_dir(&options.dir)?;
        let now = unix_millis();
        let mut inner = Inner {
            file: None,
            end: 0,
            last_lsn,
            last_time: 0,
            pending: Vec::new(),
            unsynced: false,
            failed: None,
            lost: false,
        };
        let mut found = parts(fs.as_ref(), &options.dir, id)?;
        // A crash can leave a file whose header never reached the disk: it holds nothing.
        while let Some(part) = found.last() {
            let mut file = fs.open_shared(&part.path, false)?;
            let begun = match read_header(file.as_mut(), part) {
                Ok(begun) => begun,
                Err(_) if file.len()? <= HEADER as u64 => {
                    drop(file);
                    fs.remove(&part.path)?;
                    found.pop();
                    continue;
                }
                Err(e) => return Err(e),
            };
            let (end, last, time) = read_to_end(file.as_mut(), part)?;
            if last > last_lsn {
                return Ok(Opened::Ahead);
            }
            if end < file.len()? {
                file.set_len(end)?;
            }
            inner = Inner {
                file: Some(file),
                end,
                last_lsn: last,
                last_time: time.unwrap_or(begun),
                unsynced: true,
                ..inner
            };
            break;
        }
        let history = History {
            fs,
            options,
            stem: stem(database),
            id,
            more: Condvar::new(),
            inner: Mutex::new(inner),
        };
        {
            let mut inner = history.lock();
            let missing = log.iter().filter_map(|pages| {
                let last = pages.last()?.lsn() + 1;
                (last > inner.last_lsn).then_some((last, pages))
            });
            let missing: Vec<_> = missing.collect();
            for (last, pages) in missing {
                let commit = Commit::new(last, now.max(inner.last_time), pages, |_| None);
                history.follow_on(&mut inner, commit.first_lsn)?;
                history.write(&mut inner, &commit);
            }
            history.follow_on(&mut inner, last_lsn + 1)?;
        }
        history.sync()?;
        Ok(Opened::Ready(Arc::new(history)))
    }

    /// Makes the next commit one that begins at `first_lsn`: in a new file if commits
    /// before it are missing.
    fn follow_on(&self, inner: &mut Inner, first_lsn: Lsn) -> Result<()> {
        if inner.file.is_some() && inner.last_lsn + 1 == first_lsn {
            return Ok(());
        }
        if inner.file.is_some() {
            warn!(
                "the history of {} has a gap: the database was changed without it (LSN {} \
                 to {})",
                self.stem,
                inner.last_lsn + 1,
                first_lsn - 1
            );
        }
        self.begin_file(inner, first_lsn)?;
        inner.last_lsn = first_lsn - 1;
        Ok(())
    }

    fn begin_file(&self, inner: &mut Inner, first_lsn: Lsn) -> Result<()> {
        inner.sync_file()?;
        let name = format!("{}-{:016x}-{first_lsn:020}.{ENDING}", self.stem, self.id);
        let mut h = [0u8; HEADER];
        h[..8].copy_from_slice(&MAGIC);
        put_u32(&mut h, 8, VERSION);
        put_u32(&mut h, 12, PAGE_SIZE as u32);
        put_u64(&mut h, 16, self.id);
        put_u64(&mut h, 24, first_lsn);
        put_u64(&mut h, 32, unix_millis().max(inner.last_time));
        let crc = checksum(&h[..60]);
        put_u32(&mut h, 60, crc);
        let mut file = self.fs.open_shared(&self.options.dir.join(name), true)?;
        file.set_len(0)?;
        file.write_all_at(0, &h)?;
        file.sync()?;
        inner.file = Some(file);
        inner.end = HEADER as u64;
        Ok(())
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn dir(&self) -> &Path {
        &self.options.dir
    }

    /// The last commit in the history and its time (0: none yet).
    pub fn position(&self) -> (Lsn, u64) {
        let inner = self.lock();
        (inner.last_lsn, inner.last_time)
    }

    /// Why the history cannot be written, if so.
    pub fn failure(&self) -> Option<String> {
        self.lock().failed.clone()
    }

    /// Waits until there is a commit after `lsn`, or the time is up. Returns the position.
    pub fn wait_beyond(&self, lsn: Lsn, timeout: Duration) -> (Lsn, u64) {
        let inner = self.lock();
        let result = self
            .more
            .wait_timeout_while(inner, timeout, |inner| inner.last_lsn <= lsn);
        let (inner, _) = result.unwrap_or_else(|e| e.into_inner());
        (inner.last_lsn, inner.last_time)
    }

    /// Before a commit: fails if an earlier one could not be written here, and still
    /// cannot. Then nothing more may be committed, or the history would have a gap.
    pub(crate) fn ready(&self) -> Result<()> {
        let mut inner = self.lock();
        if inner.failed.is_some() && !inner.lost {
            let pending = std::mem::take(&mut inner.pending);
            self.put(&mut inner, pending);
        }
        if let (true, Err(e)) = (inner.lost, inner.sync_file()) {
            inner.failed = Some(e.to_string());
        }
        match &inner.failed {
            None => Ok(()),
            Some(why) => Err(Error::Io(std::io::Error::other(format!(
                "nothing can be changed, because the history in {} cannot be written ({why})",
                self.options.dir.display()
            )))),
        }
    }

    /// After a commit. If the disk does not take it, it is kept in memory (and in the
    /// write-ahead log), and [`History::ready`] fails until the disk does.
    pub(crate) fn append(&self, commit: &Commit) {
        let mut inner = self.lock();
        self.write(&mut inner, commit);
        drop(inner);
        self.more.notify_all();
    }

    fn write(&self, inner: &mut Inner, commit: &Commit) {
        let mut bytes = Vec::new();
        commit.encode(&mut bytes);
        self.put(inner, bytes);
        inner.last_lsn = commit.last_lsn;
        inner.last_time = commit.time;
    }

    fn put(&self, inner: &mut Inner, bytes: Vec<u8>) {
        let result = self.make_room(inner, get_u64(&bytes, 4)).and_then(|()| {
            let end = inner.end;
            let file = inner.file.as_mut().expect("a file was begun");
            Ok(file.write_all_at(end, &bytes)?)
        });
        inner.unsynced = true;
        match result {
            Ok(()) => {
                inner.end += bytes.len() as u64;
                inner.failed = None;
            }
            Err(e) => {
                warn!("the history cannot be written: {e}");
                inner.failed = Some(e.to_string());
                inner.pending.extend(bytes);
            }
        }
    }

    /// Begins a new file if this one is full. The next commit begins with `first_lsn`.
    fn make_room(&self, inner: &mut Inner, first_lsn: Lsn) -> Result<()> {
        if inner.end < self.options.file_bytes.max(HEADER as u64 + 1) {
            return Ok(());
        }
        self.begin_file(inner, first_lsn)
    }

    /// Forces everything written to disk.
    pub(crate) fn sync(&self) -> Result<()> {
        self.ready()?;
        let mut inner = self.lock();
        if inner.unsynced {
            inner.sync_file()?;
            inner.unsynced = false;
        }
        Ok(())
    }

    /// Deletes the files that hold only commits older than the options say. Only files of
    /// this database, by their names. Returns how many.
    pub fn delete_old(&self, now: u64) -> Result<usize> {
        let oldest = now.saturating_sub(self.options.keep.as_millis() as u64);
        let mut found = Vec::new();
        for path in self.fs.list(&self.options.dir)? {
            if let Some((stem, part)) = parse_name(&path) {
                if stem == self.stem {
                    found.push(part);
                }
            }
        }
        found.sort_by_key(|p| (p.id, p.first_lsn));
        let mut deleted = 0;
        for (n, part) in found.iter().enumerate() {
            let next = found.get(n + 1).filter(|next| next.id == part.id);
            // The last file of this history is in use.
            if next.is_none() && part.id == self.id {
                continue;
            }
            // A file ends when the next one begins; the last one with its last commit.
            let ended = match next {
                Some(next) => read_header(self.fs.open_shared(&next.path, false)?.as_mut(), next)?,
                None => {
                    let mut file = self.fs.open_shared(&part.path, false)?;
                    let begun = read_header(file.as_mut(), part)?;
                    read_to_end(file.as_mut(), part)?.2.unwrap_or(begun)
                }
            };
            if ended < oldest {
                self.fs.remove(&part.path)?;
                deleted += 1;
            }
        }
        Ok(deleted)
    }

    /// Reads this history from the commit after `lsn`.
    pub fn read_after(&self, lsn: Lsn) -> Result<HistoryReader> {
        HistoryReader::new(Arc::clone(&self.fs), &self.options.dir, self.id, lsn)
    }
}

/// Reads all whole commits of a file: where they end, the last LSN, and its time.
fn read_to_end(file: &mut dyn FileIo, part: &Part) -> Result<(u64, Lsn, Option<u64>)> {
    let mut buffer = Buffer::default();
    let (mut at, mut last, mut time) = (HEADER as u64, part.first_lsn - 1, None);
    // Whatever cannot be read is the torn end of what a crash interrupted.
    while let Ok(Some((commit, len))) = buffer.commit(file, at) {
        if commit.first_lsn != last + 1 {
            break;
        }
        (last, time) = (commit.last_lsn, Some(commit.time));
        at += len as u64;
    }
    Ok((at, last, time))
}

/// Reads a file in larger pieces.
#[derive(Debug, Default)]
struct Buffer {
    start: u64,
    bytes: Vec<u8>,
}

impl Buffer {
    const PIECE: u64 = 1024 * 1024;

    /// The commit at `at`, or `None` if the file ends before it does.
    fn commit(&mut self, file: &mut dyn FileIo, at: u64) -> Result<Option<(Commit, usize)>> {
        let mut wanted = 4;
        loop {
            let held = at
                .checked_sub(self.start)
                .and_then(|skip| self.bytes.get(skip as usize..))
                .unwrap_or_default();
            if held.len() as u64 >= wanted {
                match Commit::decode(held)? {
                    Some(found) => return Ok(Some(found)),
                    None => wanted = record_length(held)?.map_or(4, |n| n as u64),
                }
            }
            let len = file.len()?;
            if at + wanted > len {
                return Ok(None);
            }
            let size = wanted.max(Buffer::PIECE).min(len - at);
            self.bytes.resize(size as usize, 0);
            self.start = at;
            file.read_exact_at(at, &mut self.bytes)?;
        }
    }
}

/// Reads a history in order, also while it is being written.
#[derive(Debug)]
pub struct HistoryReader {
    fs: Arc<dyn FileSystem>,
    dir: PathBuf,
    id: u64,
    /// The last commit that was read.
    lsn: Lsn,
    part: Part,
    file: Box<dyn FileIo>,
    at: u64,
    buffer: Buffer,
}

impl HistoryReader {
    /// Fails if the commit after `lsn` was deleted already, or never was in the history.
    pub fn new(fs: Arc<dyn FileSystem>, dir: &Path, id: u64, lsn: Lsn) -> Result<HistoryReader> {
        let found = parts(fs.as_ref(), dir, id)?;
        let Some(part) = found.iter().rev().find(|p| p.first_lsn <= lsn + 1) else {
            return Err(Error::InvalidInput(match found.first() {
                Some(first) => format!(
                    "the history in {} begins with LSN {}, and LSN {} is needed",
                    dir.display(),
                    first.first_lsn,
                    lsn + 1
                ),
                None => format!("{} holds no history of this database", dir.display()),
            }));
        };
        let mut file = fs.open_shared(&part.path, false)?;
        read_header(file.as_mut(), part)?;
        let mut reader = HistoryReader {
            dir: dir.to_path_buf(),
            id,
            lsn: part.first_lsn - 1,
            part: part.clone(),
            file,
            at: HEADER as u64,
            buffer: Buffer::default(),
            fs,
        };
        while reader.lsn < lsn {
            let Some(commit) = reader.next()? else {
                break;
            };
            if commit.last_lsn > lsn && commit.first_lsn <= lsn {
                return Err(damaged("the database ends in the middle of a commit"));
            }
        }
        if reader.lsn != lsn {
            return Err(Error::InvalidInput(format!(
                "the history in {} has a gap: it goes to LSN {}, and LSN {} is needed",
                dir.display(),
                reader.lsn,
                lsn + 1
            )));
        }
        Ok(reader)
    }

    /// The last commit read, or the one that reading began after.
    pub fn lsn(&self) -> Lsn {
        self.lsn
    }

    /// The next commit; `None` if there is none yet.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<Option<Commit>> {
        loop {
            match self.buffer.commit(self.file.as_mut(), self.at) {
                Ok(Some((commit, len))) => {
                    if commit.first_lsn != self.lsn + 1 {
                        return Err(damaged("its commits are out of order"));
                    }
                    self.lsn = commit.last_lsn;
                    self.at += len as u64;
                    return Ok(Some(commit));
                }
                // The end, or a commit just being written.
                Ok(None) | Err(Error::Corrupt(_)) if self.is_last()? => return Ok(None),
                Ok(None) if self.at == self.file.len()? => {}
                Ok(None) => return Err(damaged("a file ends in the middle of a commit")),
                Err(e) => return Err(e),
            }
            // Look once more: the last commits may have come after the first look.
            if let Ok(Some(_)) = self.buffer.commit(self.file.as_mut(), self.at) {
                continue;
            }
            let found = parts(self.fs.as_ref(), &self.dir, self.id)?;
            let next = found
                .into_iter()
                .find(|p| p.first_lsn > self.part.first_lsn);
            let Some(next) = next else { return Ok(None) };
            if next.first_lsn != self.lsn + 1 {
                return Err(Error::InvalidInput(format!(
                    "the history in {} has a gap: LSN {} to {} are missing",
                    self.dir.display(),
                    self.lsn + 1,
                    next.first_lsn - 1
                )));
            }
            let mut file = self.fs.open_shared(&next.path, false)?;
            read_header(file.as_mut(), &next)?;
            self.file = file;
            self.part = next;
            self.at = HEADER as u64;
            self.buffer = Buffer::default();
        }
    }

    fn is_last(&self) -> Result<bool> {
        let found = parts(self.fs.as_ref(), &self.dir, self.id)?;
        Ok(found.iter().all(|p| p.first_lsn <= self.part.first_lsn))
    }

    /// Bytes after the last commit read that are no whole commit.
    pub fn rest(&mut self) -> Result<u64> {
        Ok(self.file.len()?.saturating_sub(self.at))
    }
}
