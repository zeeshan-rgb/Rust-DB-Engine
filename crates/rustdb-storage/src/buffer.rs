//! Buffer pool: keeps recently used pages in memory, and runs transactions (Phase 6).
//!
//! Pages are used through closures (`read` / `write`) so no reference into the cache
//! can outlive a call. That lets the pool evict any page between calls without
//! "pinning". Phase 7 kept that: statements of different sessions take turns
//! (Phase 7 decision D3), so the pool is still used by one thread at a time.
//!
//! **Transactions** (Phase 6 design note §3). Every change happens inside one: the
//! changed pages, and page 0, are private copies until [`BufferPool::commit`] writes
//! them to the write-ahead log and forces it to disk; only then do they enter the
//! cache. The cache therefore holds only committed pages, and whatever it writes to
//! the data file, whenever it evicts a page, has already been logged (no steal, the
//! write-ahead rule). [`BufferPool::rollback`] drops the copies. A change made with
//! no transaction open is a transaction of its own, unless
//! [`BufferPool::set_explicit_transactions`] says that is a mistake.
//!
//! **Statement marks** (Phase 7 §6): inside a transaction, [`BufferPool::mark_statement`]
//! remembers the transaction as it is; [`BufferPool::undo_statement`] puts it back,
//! so a failed statement leaves the transaction exactly as before it.
//!
//! **The committed view** (Phase 7 §3): [`BufferPool::set_committed_view`] makes reads
//! ignore the open transaction, so another session sees only committed pages.
//!
//! **Recovery** runs when the file is opened: the committed transactions of the log
//! are written into the data file, then a checkpoint empties the log.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex, Weak};

use rustdb_common::{debug, time::unix_millis, warn, Error, Result, FORMAT_VERSION};

use crate::bytes::put_u32;
use crate::disk::{next_free, next_page_id, DiskManager, StorageReport, NEXT_FREE_AT};
use crate::fs::{FileSystem, OsFs};
use crate::header::{new_database_id, DatabaseHeader, FileKind};
use crate::history::{self, Commit, History, HistoryOptions};
use crate::page::{Lsn, Page, PageId, PageType};
use crate::wal::{wal_path, Recovered, Wal};

/// The most pages one transaction may change (decision D5): 64 MiB.
pub const DEFAULT_MAX_TRANSACTION_PAGES: usize = 16_384;
/// A commit that leaves the log larger than this is followed by a checkpoint (D6).
pub const CHECKPOINT_LOG_BYTES: u64 = 16 * 1024 * 1024;

/// Counters for tests and, later, monitoring.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct BufferStats {
    /// Page found in memory.
    pub hits: u64,
    /// Page read from disk.
    pub misses: u64,
    /// Page removed from memory to make room.
    pub evictions: u64,
    /// Changed page written to the data file.
    pub writes: u64,
    /// Transactions that changed something and committed.
    pub commits: u64,
    /// Checkpoints: the cache written to the data file and the log emptied.
    pub checkpoints: u64,
}

/// What the log held when the file was opened.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LogReport {
    /// Committed transactions found: replayed by a normal open, applied in memory
    /// only by a read-only one.
    pub transactions: u64,
    /// Page images in them.
    pub page_images: u64,
    /// Pages whose newest image was newer than the page in the data file.
    pub pages_replayed: u64,
    /// Bytes after the last commit record (an unfinished transaction or a torn tail).
    pub ignored_bytes: u64,
    /// Why reading the log stopped early, if it did.
    pub stopped_because: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// The data file and its log, read and written.
    Normal,
    /// Nothing is written; the log is applied in memory (decision D8).
    ReadOnly,
    /// A format 1 or 2 file being converted: no log yet.
    Upgrade,
}

struct Frame {
    page: Page,
    dirty: bool,
    last_used: u64,
}

struct Transaction {
    /// Private copies of the pages this transaction changed.
    pages: HashMap<PageId, Page>,
    /// Its copy of page 0.
    header: DatabaseHeader,
    /// The statement running inside it, if a mark was set.
    mark: Option<Mark>,
}

/// What a statement changed inside a transaction, to undo it.
struct Mark {
    /// For each page the statement changed: the transaction's copy before the
    /// statement, or `None` if the transaction had not changed the page before.
    before: HashMap<PageId, Option<Page>>,
    /// The transaction's page 0 before the statement.
    header: DatabaseHeader,
}

/// In-memory page cache in front of a [`DiskManager`], with transactions and a log.
pub struct BufferPool {
    disk: DiskManager,
    wal: Option<Wal>,
    mode: Mode,
    capacity: usize,
    frames: Vec<Frame>,
    /// Which frame holds which page.
    index: HashMap<PageId, usize>,
    /// Increases on every page access; used to find the least recently used page.
    clock: u64,
    stats: BufferStats,
    txn: Option<Transaction>,
    /// Reads ignore the open transaction (another session is reading).
    committed_view: bool,
    explicit_only: bool,
    /// Page 0 changed since the last checkpoint.
    header_dirty: bool,
    /// Read-only mode: the log's newest page images, used instead of the file's.
    overlay: HashMap<PageId, Page>,
    /// The highest LSN the log (or the last checkpoint) holds. A page with a higher
    /// Page LSN holds a change that was never logged.
    durable_lsn: Lsn,
    /// Set when a commit failed half way: the pool refuses all work until reopened.
    broken: Option<String>,
    max_txn_pages: usize,
    checkpoint_bytes: u64,
    log_report: LogReport,
    /// The copy being made, if there is one.
    copy: Weak<Changed>,
    /// The views of statements that let others go on.
    views: Vec<OpenView>,
    /// The one that reads in the committed view use now.
    view: Option<View>,
    /// Where commits are kept beyond the log, if they are (Phase 14).
    history: Option<Arc<History>>,
}

/// The state after one commit, kept readable for a statement that lets others go on
/// while it runs (Phase 14 design note §3). Commits put the pages they replace aside
/// for it. Dropping it gives them up.
#[derive(Debug)]
pub struct View {
    header: DatabaseHeader,
    kept: Arc<Mutex<Kept>>,
}

#[derive(Debug, Default)]
struct Kept {
    /// Pages as the view sees them, where a later commit changed them.
    pages: HashMap<PageId, Arc<Page>>,
    /// Why a page could not be put aside: the view cannot be read any more.
    failed: Option<String>,
}

/// A [`View`] as the pool knows it: how many pages the file had, and what is kept.
type OpenView = (u32, Weak<Mutex<Kept>>);

fn lock(kept: &Mutex<Kept>) -> std::sync::MutexGuard<'_, Kept> {
    kept.lock().unwrap_or_else(|e| e.into_inner())
}

/// Pages that commits changed since somebody started to copy the database (Phase 11).
#[derive(Debug, Default)]
struct Changed(Mutex<BTreeSet<PageId>>);

/// A copy of the database being made while others change it: see
/// [`BufferPool::start_copy`]. Dropping it ends the copy.
#[derive(Debug)]
pub struct CopyInProgress(Arc<Changed>);

impl CopyInProgress {
    /// The pages changed since the start or the last call.
    pub fn take_changed(&self) -> BTreeSet<PageId> {
        std::mem::take(&mut *self.0 .0.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// How many [`CopyInProgress::take_changed`] would give now.
    pub fn changed(&self) -> usize {
        self.0 .0.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

impl BufferPool {
    fn new(disk: DiskManager, wal: Option<Wal>, mode: Mode, capacity: usize) -> BufferPool {
        BufferPool {
            disk,
            wal,
            mode,
            capacity,
            frames: Vec::with_capacity(capacity),
            index: HashMap::with_capacity(capacity),
            clock: 0,
            stats: BufferStats::default(),
            txn: None,
            committed_view: false,
            explicit_only: false,
            header_dirty: false,
            overlay: HashMap::new(),
            durable_lsn: 0,
            broken: None,
            max_txn_pages: DEFAULT_MAX_TRANSACTION_PAGES,
            checkpoint_bytes: CHECKPOINT_LOG_BYTES,
            log_report: LogReport::default(),
            copy: Weak::new(),
            views: Vec::new(),
            view: None,
            history: None,
        }
    }

    /// Stands in for a pool that was handed on: everything it is asked fails.
    pub fn hollow() -> BufferPool {
        let mut pool = BufferPool::new(DiskManager::hollow(), None, Mode::ReadOnly, 0);
        pool.broken = Some("the database is in use elsewhere".into());
        pool
    }

    /// Keeps the state of the last commit readable, also after further commits.
    pub fn open_view(&mut self) -> View {
        let header = *self.disk.header();
        let kept = Arc::default();
        self.views.push((header.page_count, Arc::downgrade(&kept)));
        View { header, kept }
    }

    /// Reads in the committed view see `view` from now on, or the last commit again.
    /// Returns the view they saw until now.
    pub fn set_view(&mut self, view: Option<View>) -> Option<View> {
        std::mem::replace(&mut self.view, view)
    }

    /// How many pages are put aside for the view that reads use now.
    pub fn kept_pages(&self) -> usize {
        self.view.as_ref().map_or(0, |v| lock(&v.kept).pages.len())
    }

    /// Before a commit replaces `pages`: puts the old ones aside for the open views.
    fn keep_for_views(&mut self, pages: &[Page]) {
        self.views.retain(|(_, kept)| kept.strong_count() > 0);
        if self.views.is_empty() {
            return;
        }
        let views = std::mem::take(&mut self.views);
        for id in pages.iter().map(Page::id) {
            if id == PageId::HEADER {
                continue; // Every view has its own.
            }
            let mut old: Option<std::result::Result<Arc<Page>, String>> = None;
            for (page_count, kept) in &views {
                let Some(kept) = kept.upgrade().filter(|_| id.0 < *page_count) else {
                    continue;
                };
                let mut kept = lock(&kept);
                if kept.pages.contains_key(&id) {
                    continue;
                }
                let old = old.get_or_insert_with(|| match self.peek(id) {
                    Ok(page) => Ok(Arc::new(page)),
                    Err(e) => Err(e.to_string()),
                });
                match old {
                    Ok(page) => {
                        kept.pages.insert(id, Arc::clone(page));
                    }
                    Err(e) => kept.failed = Some(e.clone()),
                }
            }
        }
        self.views = views;
    }

    /// The page as the current view sees it, if a later commit changed it.
    fn kept(&self, id: PageId) -> Result<Option<Arc<Page>>> {
        let Some(view) = self.view.as_ref().filter(|_| self.committed_view) else {
            return Ok(None);
        };
        let kept = lock(&view.kept);
        match &kept.failed {
            Some(why) => Err(Error::Io(std::io::Error::other(format!(
                "an older state of the database could not be kept: {why}"
            )))),
            None => Ok(kept.pages.get(&id).cloned()),
        }
    }

    fn check_capacity(capacity: usize) -> Result<()> {
        if capacity == 0 {
            return Err(Error::InvalidInput(
                "buffer pool capacity must be at least 1".into(),
            ));
        }
        Ok(())
    }

    /// Creates a database file and its log. `capacity` is the number of pages kept in
    /// memory.
    pub fn create(path: impl AsRef<Path>, capacity: usize) -> Result<BufferPool> {
        BufferPool::create_in(&OsFs, path.as_ref(), capacity)
    }

    pub fn create_in(fs: &dyn FileSystem, path: &Path, capacity: usize) -> Result<BufferPool> {
        BufferPool::check_capacity(capacity)?;
        let disk = DiskManager::create_in(fs, path)?;
        let wal = Wal::create(fs, &wal_path(path), disk.header().database_id, 1)?;
        Ok(BufferPool::new(disk, Some(wal), Mode::Normal, capacity))
    }

    /// Opens a database file, replaying its log if a crash left committed
    /// transactions in it.
    pub fn open(path: impl AsRef<Path>, capacity: usize) -> Result<BufferPool> {
        BufferPool::open_in(&OsFs, path.as_ref(), capacity)
    }

    pub fn open_in(fs: &dyn FileSystem, path: &Path, capacity: usize) -> Result<BufferPool> {
        BufferPool::check_capacity(capacity)?;
        BufferPool::open_logged(fs, path, DiskManager::open_in(fs, path)?, capacity, None)
    }

    /// [`BufferPool::open_in`], keeping a history of all commits from now on. What the log
    /// holds and the history does not is added to it.
    pub fn open_with_history(
        fs: &dyn FileSystem,
        path: &Path,
        capacity: usize,
        options: HistoryOptions,
    ) -> Result<BufferPool> {
        BufferPool::check_capacity(capacity)?;
        let disk = DiskManager::open_in(fs, path)?;
        BufferPool::open_logged(fs, path, disk, capacity, Some(options))
    }

    /// Opens a file that has a log (format 3 or later), replaying the log if needed.
    fn open_logged(
        fs: &dyn FileSystem,
        path: &Path,
        disk: DiskManager,
        capacity: usize,
        history: Option<HistoryOptions>,
    ) -> Result<BufferPool> {
        let header = *disk.header();
        let log = wal_path(path);
        let (wal, recovered) = if fs.exists(&log) {
            Wal::open(fs, &log, header.database_id, history.is_some())?
        } else {
            // A copy of a cleanly closed database needs no log (design note D7). Had
            // the lost log held changes, pages newer than it would show it (below).
            warn!("{} is missing; starting an empty log", log.display());
            let wal = Wal::create(fs, &log, header.database_id, header.checkpoint_lsn + 1)?;
            let recovered = Recovered {
                last_lsn: header.checkpoint_lsn,
                ..Recovered::default()
            };
            (wal, recovered)
        };
        check_log_start(&log, wal.first_lsn(), &header)?;
        let mut pool = BufferPool::new(disk, Some(wal), Mode::Normal, capacity);
        let Some(options) = history else {
            pool.recover(recovered)?;
            return Ok(pool);
        };
        // Page 0 as it will be once the log is replayed.
        let header = match recovered.images.get(&PageId::HEADER) {
            Some(page0) => DatabaseHeader::from_page(page0)?,
            None => header,
        };
        let opened = match header.kind {
            FileKind::Copy => {
                return Err(Error::InvalidInput(format!(
                    "{} is a copy that follows another server, which keeps the history",
                    path.display()
                )))
            }
            // Its history is the original's; it gets its own below.
            FileKind::Backup => history::Opened::Ahead,
            // Before recovery, which empties the log.
            FileKind::Main => {
                let last = recovered.last_lsn.max(header.checkpoint_lsn);
                let id = header.history_id;
                let log = &recovered.commits;
                History::open(fs.share(), options.clone(), path, id, last, log)?
            }
        };
        pool.recover(recovered)?;
        pool.history = Some(match opened {
            history::Opened::Ready(history) => history,
            history::Opened::Ahead => {
                if header.kind == FileKind::Main {
                    warn!(
                        "{} is older than its history in {}; a new history begins",
                        path.display(),
                        options.dir.display()
                    );
                }
                pool.begin_history()?;
                let (id, last) = (pool.disk.header().history_id, pool.durable_lsn);
                match History::open(fs.share(), options, path, id, last, &[])? {
                    history::Opened::Ready(history) => history,
                    history::Opened::Ahead => {
                        return Err(Error::Corrupt("a new history is not empty".into()))
                    }
                }
            }
        });
        Ok(pool)
    }

    /// Makes this a main database whose history is its own: what it holds from now on
    /// is not what others with the old history id hold. One logged transaction.
    pub fn begin_history(&mut self) -> Result<()> {
        self.usable()?;
        self.not_in_committed_view()?;
        if self.txn.is_some() || self.history.is_some() {
            return Err(Error::InvalidInput(
                "a new history cannot begin while a transaction is open or a history is \
                 being written"
                    .into(),
            ));
        }
        let mut txn = self.new_transaction();
        txn.header.set_own_history();
        self.finish_commit(txn, false, true)
    }

    /// The history that commits are written to, if any.
    pub fn history(&self) -> Option<&Arc<History>> {
        self.history.as_ref()
    }

    /// The last commit, by the LSN of its commit record.
    pub fn last_lsn(&self) -> Lsn {
        self.durable_lsn
    }

    fn new_transaction(&self) -> Transaction {
        Transaction {
            pages: HashMap::new(),
            header: *self.disk.header(),
            mark: None,
        }
    }

    /// Repeats a commit of the database that this file is a copy or a backup of. Commits
    /// must come in order, without gaps. They are on disk only after
    /// [`BufferPool::sync_log`]; a crash before can take the last ones back. Returns
    /// whether the catalog may have changed.
    pub fn apply(&mut self, commit: &Commit) -> Result<bool> {
        self.usable()?;
        self.not_in_committed_view()?;
        let own = *self.disk.header();
        if own.kind == FileKind::Main || self.txn.is_some() || self.wal.is_none() {
            return Err(Error::InvalidInput(
                "only a copy or a backup can repeat the commits of another database".into(),
            ));
        }
        if commit.first_lsn != self.durable_lsn + 1 {
            return Err(Error::Corrupt(format!(
                "a commit beginning with LSN {} cannot follow LSN {}",
                commit.first_lsn, self.durable_lsn
            )));
        }
        let mut txn = self.new_transaction();
        let (mut has_header, mut catalog) = (false, false);
        for (change, lsn) in commit.pages.iter().zip(commit.first_lsn..) {
            let id = change.id;
            let old =
                if change.needs_old() {
                    Some(self.peek(id).map_err(|e| {
                        Error::Corrupt(format!("the history changes page {id}: {e}"))
                    })?)
                } else {
                    None
                };
            let page = change.apply(old.as_ref())?;
            if page.lsn() != lsn {
                return Err(Error::Corrupt(format!(
                    "the history gives page {id} LSN {}, expected {lsn}",
                    page.lsn()
                )));
            }
            if id == PageId::HEADER {
                let header = DatabaseHeader::from_page(&page)?;
                if header.history_id != own.history_id {
                    return Err(Error::Corrupt("the history belongs to another".into()));
                }
                txn.header = DatabaseHeader {
                    database_id: own.database_id,
                    checkpoint_lsn: own.checkpoint_lsn,
                    kind: own.kind,
                    backup_time: own.backup_time,
                    ..header
                };
                has_header = true;
                continue;
            }
            if id.0 >= txn.header.page_count {
                return Err(Error::Corrupt(format!(
                    "the history changes page {id} beyond the end of the file"
                )));
            }
            let types = [Some(page.page_type()), old.map(|p| p.page_type())];
            catalog |= types.contains(&Some(PageType::Metadata));
            txn.pages.insert(id, page);
        }
        catalog |= txn.header.catalog_root != own.catalog_root;
        self.finish_commit(txn, has_header, false)?;
        if self.durable_lsn != commit.last_lsn {
            self.broken = Some("a repeated commit got other LSNs".into());
            return self.usable().map(|()| catalog);
        }
        Ok(catalog)
    }

    /// Forces the commits of [`BufferPool::apply`] to disk.
    pub fn sync_log(&mut self) -> Result<()> {
        self.usable()?;
        if let Some(wal) = self.wal.as_mut() {
            if let Err(e) = wal.sync() {
                self.broken = Some(format!("the log could not be written ({e})"));
                return Err(e);
            }
        }
        Ok(())
    }

    /// Opens a file without writing to it or to its log (decision D8). Committed
    /// transactions in the log are applied in memory only. Files of older formats are
    /// read too, so the tools can show them.
    pub fn open_read_only(path: impl AsRef<Path>, capacity: usize) -> Result<BufferPool> {
        BufferPool::open_read_only_in(&OsFs, path.as_ref(), capacity)
    }

    pub fn open_read_only_in(
        fs: &dyn FileSystem,
        path: &Path,
        capacity: usize,
    ) -> Result<BufferPool> {
        BufferPool::check_capacity(capacity)?;
        let disk = DiskManager::open_any_version(fs, path)?;
        let header = *disk.header();
        let mut pool = BufferPool::new(disk, None, Mode::ReadOnly, capacity);
        if header.format_version >= 3 {
            let log = wal_path(path);
            let (first_lsn, recovered) = Wal::read(fs, &log, header.database_id)?;
            if first_lsn != 0 {
                check_log_start(&log, first_lsn, &header)?;
            }
            pool.durable_lsn = recovered.last_lsn.max(header.checkpoint_lsn);
            pool.log_report = report_of(&recovered);
            let mut images = recovered.images;
            if let Some(page0) = images.remove(&PageId::HEADER) {
                if page0.lsn() > pool.disk.header_lsn() {
                    pool.disk.set_header(DatabaseHeader::from_page(&page0)?);
                }
            }
            for (id, image) in images {
                let on_disk = pool.disk.read_page_for_recovery(id)?;
                if image.lsn() > on_disk.map_or(0, |p| p.lsn()) {
                    pool.overlay.insert(id, image);
                }
            }
            pool.log_report.pages_replayed = pool.overlay.len() as u64;
        }
        Ok(pool)
    }

    /// Opens a file of the current format or an older one, for `rustdb upgrade`.
    ///
    /// A file of format 3 has a log: it is replayed first, and the upgrade is logged
    /// like any other change, so a crash leaves the old file or the upgraded one.
    /// Before format 3 there is no log until [`BufferPool::finish_upgrade`] makes one;
    /// transactions commit into the cache without being logged, so that upgrade is not
    /// crash safe (back the file up first, as the upgrade's help says).
    pub fn open_for_upgrade(path: impl AsRef<Path>, capacity: usize) -> Result<BufferPool> {
        BufferPool::open_for_upgrade_in(&OsFs, path.as_ref(), capacity)
    }

    pub fn open_for_upgrade_in(
        fs: &dyn FileSystem,
        path: &Path,
        capacity: usize,
    ) -> Result<BufferPool> {
        BufferPool::check_capacity(capacity)?;
        let disk = DiskManager::open_any_version(fs, path)?;
        if disk.header().format_version >= 3 {
            return BufferPool::open_logged(fs, path, disk, capacity, None);
        }
        let mut pool = BufferPool::new(disk, None, Mode::Upgrade, capacity);
        pool.max_txn_pages = usize::MAX;
        Ok(pool)
    }

    /// The last step of an upgrade. From format 3: one logged transaction that writes
    /// the current format version into page 0. From an older format: writes every page,
    /// creates the log with a new database id, and only then writes the version.
    pub fn finish_upgrade(&mut self, fs: &dyn FileSystem) -> Result<()> {
        if self.mode == Mode::Normal && self.disk.header().format_version < FORMAT_VERSION {
            self.begin()?;
            let header = &mut self.txn_mut().header;
            header.format_version = FORMAT_VERSION;
            header.set_own_history();
            self.commit()?;
            return self.flush();
        }
        if self.mode != Mode::Upgrade {
            return Err(Error::InvalidInput("not opened for an upgrade".into()));
        }
        self.flush()?;
        let id = new_database_id();
        let wal = Wal::create(fs, &wal_path(self.disk.path()), id, 1)?;
        let mut header = *self.disk.header();
        header.format_version = FORMAT_VERSION;
        header.database_id = id;
        header.checkpoint_lsn = 0;
        header.set_own_history();
        self.disk.set_header(header);
        self.disk.write_header(0)?;
        self.disk.sync()?;
        self.wal = Some(wal);
        self.mode = Mode::Normal;
        self.max_txn_pages = DEFAULT_MAX_TRANSACTION_PAGES;
        Ok(())
    }

    /// Writes the log's committed transactions into the data file, then checkpoints.
    fn recover(&mut self, recovered: Recovered) -> Result<()> {
        let checkpoint = self.disk.header().checkpoint_lsn;
        self.durable_lsn = recovered.last_lsn.max(checkpoint);
        self.log_report = report_of(&recovered);
        // Nothing to do only if the log is empty and continues right after the
        // checkpoint. A crash in the middle of a checkpoint can leave an empty log
        // that still starts at an older LSN: the checkpoint below restarts it after
        // the data file's, so no LSN is ever used twice (format §5, rule 1).
        let log_current = self
            .wal
            .as_ref()
            .is_none_or(|w| w.is_empty() && w.first_lsn() == checkpoint + 1);
        if recovered.images.is_empty() && recovered.ignored_bytes == 0 && log_current {
            return self.disk.check_length();
        }
        let mut images = recovered.images;
        // Page 0 first: it says how many pages the file has.
        if let Some(page0) = images.remove(&PageId::HEADER) {
            if page0.lsn() > self.disk.header_lsn() {
                self.disk.set_header(DatabaseHeader::from_page(&page0)?);
            }
        }
        for (id, mut image) in images {
            let on_disk = self.disk.read_page_for_recovery(id)?;
            // The redo test (format §5): replaying twice changes nothing.
            if image.lsn() > on_disk.map_or(0, |p| p.lsn()) {
                self.disk.write_page(&mut image)?;
                self.log_report.pages_replayed += 1;
            }
        }
        debug!(
            "recovered {} transactions, {} pages",
            self.log_report.transactions, self.log_report.pages_replayed
        );
        self.header_dirty = true;
        self.checkpoint()?;
        self.disk.check_length()
    }

    /// Starts a transaction. There is at most one at a time (one writer).
    pub fn begin(&mut self) -> Result<()> {
        self.usable()?;
        if self.mode == Mode::ReadOnly {
            return Err(Error::InvalidInput(format!(
                "{} is open read-only",
                self.disk.path().display()
            )));
        }
        self.not_in_committed_view()?;
        if self.txn.is_some() {
            return Err(Error::InvalidInput("a transaction is already open".into()));
        }
        if self.disk.header().kind == FileKind::Copy {
            return Err(Error::InvalidInput(
                "this database is a copy that follows another server: make the change there, \
                 or end the copying with PROMOTE"
                    .into(),
            ));
        }
        self.txn = Some(self.new_transaction());
        Ok(())
    }

    /// Starts a statement inside the open transaction: what it changes from now on
    /// can be undone with [`BufferPool::undo_statement`]. Replaces an earlier mark.
    pub fn mark_statement(&mut self) -> Result<()> {
        self.usable()?;
        self.not_in_committed_view()?;
        let Some(txn) = self.txn.as_mut() else {
            return Err(Error::InvalidInput("no transaction is open".into()));
        };
        txn.mark = Some(Mark {
            before: HashMap::new(),
            header: txn.header,
        });
        Ok(())
    }

    /// Whether a statement mark is set.
    pub fn statement_marked(&self) -> bool {
        self.txn.as_ref().is_some_and(|t| t.mark.is_some())
    }

    /// Ends the marked statement, keeping its changes in the transaction.
    pub fn release_statement(&mut self) {
        if let Some(txn) = self.txn.as_mut() {
            txn.mark = None;
        }
    }

    /// Undoes everything the marked statement changed; the transaction stays open,
    /// as it was when the mark was set. Does nothing without a mark.
    pub fn undo_statement(&mut self) {
        let Some(txn) = self.txn.as_mut() else {
            return;
        };
        let Some(mark) = txn.mark.take() else {
            return;
        };
        for (id, before) in mark.before {
            match before {
                Some(page) => {
                    txn.pages.insert(id, page);
                }
                None => {
                    txn.pages.remove(&id);
                }
            }
        }
        txn.header = mark.header;
    }

    /// With `true`, reads see only committed pages and page 0, as if no transaction
    /// were open, and every change is refused. For a session that is not the writer.
    pub fn set_committed_view(&mut self, on: bool) {
        self.committed_view = on;
    }

    /// Whether reads see only committed data.
    pub fn in_committed_view(&self) -> bool {
        self.committed_view
    }

    fn not_in_committed_view(&self) -> Result<()> {
        if self.committed_view {
            return Err(Error::InvalidInput(
                "internal error: a change was attempted in the committed view".into(),
            ));
        }
        Ok(())
    }

    /// The open transaction as reads see it: none in the committed view.
    fn visible(&self) -> Option<&Transaction> {
        if self.committed_view {
            None
        } else {
            self.txn.as_ref()
        }
    }

    /// Whether a transaction is open.
    pub fn in_transaction(&self) -> bool {
        self.txn.is_some()
    }

    /// Commits the open transaction: logs its pages and forces the log to disk, then
    /// puts them in the cache. After this returns the changes survive any crash. If it
    /// fails, the transaction is gone; if the failure came after the log was written,
    /// the pool refuses further work until the database is opened again, which
    /// recovers the transaction from the log if it reached the disk.
    pub fn commit(&mut self) -> Result<()> {
        self.usable()?;
        self.not_in_committed_view()?;
        let Some(mut txn) = self.txn.take() else {
            return Err(Error::InvalidInput("no transaction is open".into()));
        };
        if txn.pages.is_empty() && txn.header == *self.disk.header() {
            return Ok(());
        }
        if let Some(history) = &self.history {
            history.ready()?;
        }
        if txn.header.kind == FileKind::Backup && txn.header.format_version >= 7 {
            txn.header.set_own_history();
        }
        self.finish_commit(txn, false, true)
    }

    /// Logs a transaction and puts its pages into the cache. With `has_header`, page 0 is
    /// logged also if it is unchanged.
    fn finish_commit(&mut self, txn: Transaction, has_header: bool, sync: bool) -> Result<()> {
        let header_changed = has_header || txn.header != *self.disk.header();
        let mut pages: Vec<Page> = txn.pages.into_values().collect();
        pages.sort_by_key(Page::id);
        if header_changed {
            pages.insert(0, txn.header.to_page());
        }
        if let Some(wal) = self.wal.as_mut() {
            if let Err(e) = wal.append(&mut pages, sync) {
                self.broken = Some(format!("the log could not be written ({e})"));
                return Err(e);
            }
            self.durable_lsn = wal.last_lsn();
        }
        self.stats.commits += 1;
        if let Some(history) = self.history.clone() {
            let count = self.disk.header().page_count;
            let time = unix_millis().max(history.position().1);
            let commit = Commit::new(self.durable_lsn, time, &pages, |id| {
                // Page 0 on disk is not what the last commit left; write all of it.
                let known = id != PageId::HEADER && id.0 < count;
                known.then(|| self.peek(id).ok()).flatten()
            });
            history.append(&commit);
        }
        if let Some(copy) = self.copy.upgrade() {
            let mut changed = copy.0.lock().unwrap_or_else(|e| e.into_inner());
            changed.extend(
                pages
                    .iter()
                    .map(Page::id)
                    .filter(|&id| id != PageId::HEADER),
            );
        }
        self.keep_for_views(&pages);
        for page in pages {
            if page.id() == PageId::HEADER {
                self.disk.set_header(txn.header);
                self.header_dirty = true;
            } else if let Err(e) = self.install(page) {
                self.broken = Some(format!("a committed page could not be cached ({e})"));
                return Err(e);
            }
        }
        if self
            .wal
            .as_ref()
            .is_some_and(|w| w.size() > self.checkpoint_bytes)
        {
            self.checkpoint()?;
        }
        Ok(())
    }

    /// Drops the open transaction's changes, if one is open.
    pub fn rollback(&mut self) {
        if !self.committed_view {
            self.txn = None;
        }
    }

    /// With `true`, a change made with no transaction open is refused instead of
    /// becoming a transaction of its own. `Database` sets this, so that a change it
    /// forgot to put in a transaction shows up as an error.
    pub fn set_explicit_transactions(&mut self, on: bool) {
        self.explicit_only = on;
    }

    /// Changes the most pages one transaction may change (default 16,384).
    pub fn set_max_transaction_pages(&mut self, pages: usize) {
        self.max_txn_pages = pages.max(1);
    }

    /// Changes the log size after which a commit checkpoints (default 16 MiB).
    pub fn set_checkpoint_bytes(&mut self, bytes: u64) {
        self.checkpoint_bytes = bytes;
    }

    /// Runs `f` inside the open transaction, or inside one of its own.
    fn mutate<R>(&mut self, f: impl FnOnce(&mut BufferPool) -> Result<R>) -> Result<R> {
        self.usable()?;
        self.not_in_committed_view()?;
        if self.txn.is_some() {
            return f(self);
        }
        if self.explicit_only {
            return Err(Error::InvalidInput(
                "no transaction is open: changes must be made inside one".into(),
            ));
        }
        self.begin()?;
        match f(self) {
            Ok(r) => {
                self.commit()?;
                Ok(r)
            }
            Err(e) => {
                self.rollback();
                Err(e)
            }
        }
    }

    /// Runs `f` with read access to a data page, as the open transaction sees it.
    ///
    /// Page 0 is refused (use [`BufferPool::header`]). Free pages are refused because
    /// reading one is always a bug in the caller (use after free).
    pub fn read<R>(&mut self, id: PageId, f: impl FnOnce(&Page) -> R) -> Result<R> {
        self.usable()?;
        if id == PageId::HEADER {
            return Err(Error::InvalidInput(
                "page 0 is the database header; use BufferPool::header()".into(),
            ));
        }
        if let Some(page) = self.visible().and_then(|t| t.pages.get(&id)) {
            refuse_free(page)?;
            return Ok(f(page));
        }
        if let Some(page) = self.kept(id)? {
            refuse_free(&page)?;
            return Ok(f(&page));
        }
        let slot = self.fetch(id)?;
        let page = &self.frames[slot].page;
        refuse_free(page)?;
        Ok(f(page))
    }

    /// The current database header: the open transaction's, else (and in the
    /// committed view) the last committed.
    pub fn header(&self) -> &DatabaseHeader {
        match (self.visible(), &self.view) {
            (Some(t), _) => &t.header,
            (None, Some(view)) if self.committed_view => &view.header,
            _ => self.disk.header(),
        }
    }

    /// Runs `f` with write access to a page, in the open transaction.
    pub fn write<R>(&mut self, id: PageId, f: impl FnOnce(&mut Page) -> R) -> Result<R> {
        self.mutate(|pool| {
            if id == PageId::HEADER {
                return Err(Error::InvalidInput(
                    "page 0 is the database header and cannot be written directly".into(),
                ));
            }
            let page = pool.stage(id)?;
            Ok(f(page))
        })
    }

    /// Allocates a zeroed page, reusing a free page if there is one and growing the
    /// file otherwise, and returns its number.
    pub fn allocate(&mut self, page_type: PageType) -> Result<PageId> {
        if matches!(page_type, PageType::Header | PageType::Free) {
            return Err(Error::InvalidInput(format!(
                "cannot allocate a page of type {page_type:?}"
            )));
        }
        self.mutate(|pool| {
            let mut header = *pool.header();
            let id = match header.first_free {
                Some(free_id) => {
                    let free = pool.current(free_id)?;
                    if free.page_type() != PageType::Free {
                        return Err(Error::Corrupt(format!(
                            "free list points to page {free_id}, which has type {:?}",
                            free.page_type()
                        )));
                    }
                    header.first_free = next_free(&free, header.page_count)?;
                    free_id
                }
                None => {
                    let id = next_page_id(header.page_count)?;
                    header.page_count += 1;
                    id
                }
            };
            pool.put(Page::new(id, page_type))?;
            pool.txn_mut().header = header;
            debug!("allocated page {id} as {page_type:?}");
            Ok(id)
        })
    }

    /// Frees a page: it goes on the free list and is handed out again later.
    pub fn free(&mut self, id: PageId) -> Result<()> {
        self.mutate(|pool| {
            if id == PageId::HEADER {
                return Err(Error::InvalidInput("page 0 cannot be freed".into()));
            }
            pool.check_exists(id)?;
            if pool.current(id)?.page_type() == PageType::Free {
                return Err(Error::InvalidInput(format!("page {id} is already free")));
            }
            let mut header = *pool.header();
            let mut page = Page::new(id, PageType::Free);
            put_u32(
                page.content_mut(),
                NEXT_FREE_AT,
                header.first_free.map_or(0, |p| p.0),
            );
            pool.put(page)?;
            header.first_free = Some(id);
            pool.txn_mut().header = header;
            debug!("freed page {id}");
            Ok(())
        })
    }

    pub fn catalog_root(&self) -> Option<PageId> {
        self.header().catalog_root
    }

    /// Records where the table catalog starts. The page must be an allocated data
    /// page.
    pub fn set_catalog_root(&mut self, root: Option<PageId>) -> Result<()> {
        self.mutate(|pool| {
            if let Some(id) = root {
                if id == PageId::HEADER {
                    return Err(Error::InvalidInput("catalog root cannot be page 0".into()));
                }
                pool.check_exists(id)?;
                if pool.current(id)?.page_type() == PageType::Free {
                    return Err(Error::InvalidInput(format!(
                        "catalog root cannot be page {id}, which is free"
                    )));
                }
            }
            pool.txn_mut().header.catalog_root = root;
            Ok(())
        })
    }

    /// A checkpoint: writes every changed page and page 0 to the data file, forces it
    /// to disk, then empties the log. Refused while a transaction is open. A read-only
    /// pool has nothing to write.
    ///
    /// If a write fails, pages already written are marked clean and the rest stay
    /// changed in memory, so calling `flush` again retries only what is missing.
    pub fn flush(&mut self) -> Result<()> {
        self.usable()?;
        if self.txn.is_some() || self.committed_view {
            return Err(Error::InvalidInput(
                "cannot write the cache to the file while a transaction is open".into(),
            ));
        }
        if self.mode == Mode::ReadOnly {
            return Ok(());
        }
        self.checkpoint()
    }

    fn checkpoint(&mut self) -> Result<()> {
        self.sync_log()?;
        for slot in 0..self.frames.len() {
            if self.frames[slot].dirty {
                self.write_back(slot)?;
            }
        }
        if let Some(history) = &self.history {
            if let Err(e) = history.sync() {
                // The log stays until the history has everything that is in it.
                warn!("no checkpoint, because the history is not written: {e}");
                return Ok(());
            }
        }
        let log_has_records = self.wal.as_ref().is_some_and(|w| !w.is_empty());
        if self.header_dirty || log_has_records {
            let mut header = *self.disk.header();
            if self.wal.is_some() {
                header.checkpoint_lsn = self.durable_lsn;
            }
            self.disk.set_header(header);
            self.disk.write_header(self.durable_lsn)?;
            self.header_dirty = false;
        }
        self.disk.sync()?;
        let next = self.durable_lsn + 1;
        if let Some(wal) = self.wal.as_mut() {
            if !wal.is_empty() || wal.first_lsn() != next {
                wal.reset(next)?;
            }
        }
        self.stats.checkpoints += 1;
        Ok(())
    }

    /// Checkpoints and closes the database. An open transaction is rolled back.
    /// Prefer this to dropping the pool, because errors can only be reported here.
    pub fn close(mut self) -> Result<()> {
        self.txn = None;
        self.committed_view = false;
        if self.mode == Mode::ReadOnly {
            return Ok(());
        }
        self.usable()?;
        self.checkpoint()
    }

    pub fn page_count(&self) -> u32 {
        self.header().page_count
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

    /// The database file's path.
    pub fn path(&self) -> &Path {
        self.disk.path()
    }

    /// Whether the pool was opened read-only.
    pub fn is_read_only(&self) -> bool {
        self.mode == Mode::ReadOnly
    }

    /// What the log held when the file was opened.
    pub fn log_report(&self) -> &LogReport {
        &self.log_report
    }

    /// Starts copying the database, page by page, while transactions go on. From now on
    /// the ids of all pages that commits change are kept for the copy, which must read
    /// them (again). Copies of all pages as of one moment, and [`BufferPool::copy_header`]
    /// of the same moment, are a complete database. One copy at a time.
    pub fn start_copy(&mut self) -> Result<CopyInProgress> {
        self.usable()?;
        if self.copy.strong_count() > 0 {
            return Err(Error::Busy("another backup is running".into()));
        }
        let changed = Arc::new(Changed::default());
        self.copy = Arc::downgrade(&changed);
        Ok(CopyInProgress(changed))
    }

    /// Page `id` as of the last commit, free pages included. Does not touch the cache.
    pub fn copy_page(&mut self, id: PageId) -> Result<Page> {
        self.usable()?;
        self.peek(id)
    }

    /// Page 0 for a copy of the database as of the last commit, under database id `id`
    /// of its own. It needs no log.
    pub fn copy_header(&self, id: u64) -> Result<Page> {
        self.usable()?;
        let mut header = *self.disk.header();
        if header.format_version < 3 {
            return Err(Error::InvalidInput(format!(
                "file format {} is too old to copy like this",
                header.format_version
            )));
        }
        header.database_id = id;
        header.checkpoint_lsn = self.durable_lsn;
        if header.format_version >= 7 {
            if header.kind != FileKind::Backup {
                header.backup_time = unix_millis(); // Otherwise a copy of a backup.
            }
            header.kind = FileKind::Backup;
        }
        let mut page = header.to_page();
        page.set_lsn(self.durable_lsn);
        Ok(page)
    }

    /// Bytes in the log now.
    pub fn log_bytes(&self) -> u64 {
        self.wal.as_ref().map_or(0, Wal::size)
    }

    /// How many pages the last commit left.
    pub fn committed_page_count(&self) -> u32 {
        self.disk.header().page_count
    }

    /// Checks every page: checkpoints first (unless read-only), then reads each page
    /// as the database sees it and walks the free list.
    pub fn verify(&mut self) -> Result<StorageReport> {
        self.flush()?;
        let header = *self.header();
        let mut pages_by_type = HashMap::new();
        let mut marked_free = Vec::new();
        for n in 0..header.page_count {
            let id = PageId(n);
            let page_type = if id == PageId::HEADER {
                self.disk.read_page(id)?.page_type()
            } else {
                self.peek(id)?.page_type()
            };
            if page_type == PageType::Free {
                marked_free.push(id);
            }
            *pages_by_type.entry(page_type).or_insert(0) += 1;
        }

        let mut on_list = std::collections::HashSet::new();
        let mut current = header.first_free;
        while let Some(id) = current {
            if !on_list.insert(id) {
                return Err(Error::Corrupt(format!(
                    "free list reaches page {id} twice (the list loops)"
                )));
            }
            let page = self.peek(id)?;
            if page.page_type() != PageType::Free {
                return Err(Error::Corrupt(format!(
                    "free list contains page {id}, which has type {:?}",
                    page.page_type()
                )));
            }
            current = next_free(&page, header.page_count)?;
        }

        if let Some(root) = header.catalog_root {
            if marked_free.contains(&root) {
                return Err(Error::Corrupt(format!(
                    "catalog root is page {root}, which is free"
                )));
            }
        }
        let orphaned_free_pages: Vec<PageId> = marked_free
            .into_iter()
            .filter(|id| !on_list.contains(id))
            .collect();
        if !orphaned_free_pages.is_empty() {
            warn!(
                "{} free pages are not on the free list: {orphaned_free_pages:?}",
                orphaned_free_pages.len()
            );
        }
        Ok(StorageReport {
            page_count: header.page_count,
            pages_by_type,
            free_list_length: on_list.len() as u32,
            orphaned_free_pages,
        })
    }

    fn usable(&self) -> Result<()> {
        match &self.broken {
            None => Ok(()),
            Some(why) => Err(Error::Io(std::io::Error::other(format!(
                "{why}; close the database and open it again to recover"
            )))),
        }
    }

    fn txn_mut(&mut self) -> &mut Transaction {
        self.txn.as_mut().expect("called inside a transaction")
    }

    fn check_exists(&self, id: PageId) -> Result<()> {
        let count = self.header().page_count;
        if id.0 >= count {
            return Err(Error::InvalidInput(format!(
                "page {id} does not exist (the file has {count} pages)"
            )));
        }
        Ok(())
    }

    /// A copy of a page as the open transaction sees it (free pages included).
    fn current(&mut self, id: PageId) -> Result<Page> {
        if let Some(page) = self.visible().and_then(|t| t.pages.get(&id)) {
            return Ok(page.clone());
        }
        let slot = self.fetch(id)?;
        Ok(self.frames[slot].page.clone())
    }

    /// The transaction's copy of a data page, made on first use.
    fn stage(&mut self, id: PageId) -> Result<&mut Page> {
        self.remember(id);
        if !self.txn_mut().pages.contains_key(&id) {
            let page = self.current(id)?;
            refuse_free(&page)?;
            self.put(page)?;
        }
        let page = self.txn_mut().pages.get_mut(&id).expect("just staged");
        refuse_free(page)?;
        Ok(page)
    }

    /// Puts a page into the transaction, counting it against the size limit.
    fn put(&mut self, page: Page) -> Result<()> {
        let limit = self.max_txn_pages;
        self.remember(page.id());
        let txn = self.txn_mut();
        if !txn.pages.contains_key(&page.id()) && txn.pages.len() >= limit {
            return Err(Error::InvalidInput(format!(
                "the statement changes more than {limit} pages ({} MiB), the most one \
                 transaction may change; split it",
                limit * rustdb_common::PAGE_SIZE / (1024 * 1024)
            )));
        }
        txn.pages.insert(page.id(), page);
        Ok(())
    }

    /// Before a marked statement first changes page `id`: remembers the transaction's
    /// copy (or that it had none), so the statement can be undone.
    fn remember(&mut self, id: PageId) {
        let txn = self.txn_mut();
        if let Some(mark) = txn.mark.as_mut() {
            mark.before
                .entry(id)
                .or_insert_with(|| txn.pages.get(&id).cloned());
        }
    }

    /// Puts a committed page into the cache as changed.
    fn install(&mut self, page: Page) -> Result<()> {
        self.remove_frame(page.id());
        self.make_room()?;
        self.clock += 1;
        let slot = self.place(page);
        self.frames[slot].dirty = true;
        Ok(())
    }

    /// A page as the database sees it, without caching it (for `verify`).
    fn peek(&mut self, id: PageId) -> Result<Page> {
        if let Some(&slot) = self.index.get(&id) {
            return Ok(self.frames[slot].page.clone());
        }
        self.load(id)
    }

    /// Reads a committed page from the read-only overlay or the file.
    fn load(&mut self, id: PageId) -> Result<Page> {
        if let Some(page) = self.overlay.get(&id) {
            return Ok(page.clone());
        }
        let page = self.disk.read_page(id)?;
        // Formats 1 and 2 had no log, so their Page LSNs mean nothing (they are 0).
        let logged_format = self.disk.header().format_version >= 3;
        if logged_format && page.lsn() > self.durable_lsn {
            return Err(Error::Corrupt(format!(
                "page {id} has LSN {}, but the log and the last checkpoint end at LSN {}: \
                 the file holds a change the log never had",
                page.lsn(),
                self.durable_lsn
            )));
        }
        Ok(page)
    }

    /// Returns the frame holding committed page `id`, reading it if needed.
    fn fetch(&mut self, id: PageId) -> Result<usize> {
        self.clock += 1;
        if let Some(&slot) = self.index.get(&id) {
            self.stats.hits += 1;
            self.frames[slot].last_used = self.clock;
            return Ok(slot);
        }
        self.stats.misses += 1;
        let page = self.load(id)?;
        self.make_room()?;
        Ok(self.place(page))
    }

    /// Writes a changed frame to the data file, checking the write-ahead rule first.
    fn write_back(&mut self, slot: usize) -> Result<()> {
        self.sync_log()?;
        let durable = self.durable_lsn;
        let frame = &mut self.frames[slot];
        if frame.page.lsn() > durable {
            return Err(Error::Corrupt(format!(
                "internal error: page {} (LSN {}) would reach the file before the log \
                 holds it (log ends at LSN {durable})",
                frame.page.id(),
                frame.page.lsn()
            )));
        }
        self.disk.write_page(&mut frame.page)?;
        frame.dirty = false;
        self.stats.writes += 1;
        Ok(())
    }

    /// If the cache is full, evicts the least recently used page, writing it first if
    /// it was changed. On a failed write nothing is evicted and the cache is unchanged.
    fn make_room(&mut self) -> Result<()> {
        if self.frames.len() < self.capacity {
            return Ok(());
        }
        let victim = self.least_recently_used();
        if self.frames[victim].dirty {
            self.write_back(victim)?;
        }
        let id = self.frames[victim].page.id();
        debug!("evicting page {id}");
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

    /// Test-only: the process dies here. Nothing more is written, and the files are
    /// closed (unlike `mem::forget`, which would keep the lock of a real file).
    #[cfg(test)]
    pub(crate) fn die(mut self) {
        self.broken = Some("the process died".into());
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
            assert!(
                frame.page.page_type() != PageType::Header,
                "page {} of type Header is cached",
                frame.page.id()
            );
            assert!(
                frame.page.lsn() <= self.durable_lsn,
                "page {} holds a change the log does not",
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
        self.txn = None;
        if self.broken.is_some() || self.mode == Mode::ReadOnly {
            return;
        }
        let needed = self.header_dirty
            || self.frames.iter().any(|f| f.dirty)
            || self.wal.as_ref().is_some_and(|w| !w.is_empty());
        if needed {
            if let Err(e) = self.checkpoint() {
                warn!(
                    "could not checkpoint {} on drop: {e}",
                    self.disk.path().display()
                );
            }
        }
    }
}

fn refuse_free(page: &Page) -> Result<()> {
    if page.page_type() == PageType::Free {
        return Err(Error::InvalidInput(format!(
            "page {} is free; allocate it before using it",
            page.id()
        )));
    }
    Ok(())
}

/// A log must start right after the data file's checkpoint, or earlier (a crash
/// between a checkpoint's two steps leaves records the file already holds).
fn check_log_start(log: &Path, first_lsn: Lsn, header: &DatabaseHeader) -> Result<()> {
    if first_lsn > header.checkpoint_lsn + 1 {
        return Err(Error::Corrupt(format!(
            "log {} starts at LSN {first_lsn}, but the data file holds changes only up to \
             LSN {}: the records in between are missing",
            log.display(),
            header.checkpoint_lsn
        )));
    }
    Ok(())
}

fn report_of(recovered: &Recovered) -> LogReport {
    LogReport {
        transactions: recovered.transactions,
        page_images: recovered.page_images,
        pages_replayed: 0,
        ignored_bytes: recovered.ignored_bytes,
        stopped_because: recovered.stopped_because.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::{Crash, MemFs};
    use crate::testutil::TempDir;

    const DB: &str = "a.rdb";

    fn mem_pool(fs: &MemFs, capacity: usize) -> BufferPool {
        BufferPool::create_in(fs, Path::new(DB), capacity).unwrap()
    }

    fn reopen(fs: &MemFs, capacity: usize) -> BufferPool {
        BufferPool::open_in(fs, Path::new(DB), capacity).unwrap()
    }

    fn write_tag(pool: &mut BufferPool, id: PageId, tag: u8) {
        pool.write(id, |p| p.content_mut()[0] = tag).unwrap();
    }

    fn read_tag(pool: &mut BufferPool, id: PageId) -> u8 {
        pool.read(id, |p| p.content()[0]).unwrap()
    }

    #[test]
    fn zero_capacity_is_rejected() {
        let fs = MemFs::new();
        assert!(BufferPool::create_in(&fs, Path::new(DB), 0).is_err());
        mem_pool(&fs, 1).close().unwrap();
        let err = BufferPool::open_in(&fs, Path::new(DB), 0).err().unwrap();
        assert!(matches!(err, Error::InvalidInput(_)), "{err}");
    }

    #[test]
    fn header_is_read_through_header_not_cached() {
        let fs = MemFs::new();
        let mut pool = mem_pool(&fs, 4);
        assert!(pool.read(PageId::HEADER, |_| ()).is_err());
        assert!(pool.write(PageId::HEADER, |_| ()).is_err());
        assert_eq!(pool.header().page_count, 1);
        pool.allocate(PageType::Table).unwrap();
        assert_eq!(pool.header().page_count, 2, "current after allocate");
    }

    #[test]
    fn freed_page_cannot_be_read_or_written() {
        let fs = MemFs::new();
        let mut pool = mem_pool(&fs, 4);
        let a = pool.allocate(PageType::Table).unwrap();
        write_tag(&mut pool, a, 5);
        pool.free(a).unwrap();
        assert!(matches!(pool.read(a, |_| ()), Err(Error::InvalidInput(_))));
        assert!(matches!(pool.write(a, |_| ()), Err(Error::InvalidInput(_))));
        assert!(pool
            .free(a)
            .unwrap_err()
            .to_string()
            .contains("already free"));
        pool.check_consistency();
        // The free list is intact: the page is handed out again, empty.
        assert_eq!(pool.allocate(PageType::Table).unwrap(), a);
        assert_eq!(read_tag(&mut pool, a), 0);
        let report = pool.verify().unwrap();
        assert_eq!(report.free_list_length, 0);
    }

    #[test]
    fn a_transaction_sees_its_changes_and_a_rollback_forgets_them() {
        let fs = MemFs::new();
        let mut pool = mem_pool(&fs, 4);
        let a = pool.allocate(PageType::Table).unwrap();
        write_tag(&mut pool, a, 1);
        pool.begin().unwrap();
        write_tag(&mut pool, a, 2);
        let b = pool.allocate(PageType::Table).unwrap();
        pool.set_catalog_root(Some(b)).unwrap();
        assert_eq!(read_tag(&mut pool, a), 2);
        assert_eq!(pool.page_count(), 3);
        pool.rollback();
        assert_eq!(read_tag(&mut pool, a), 1);
        assert_eq!(pool.page_count(), 2);
        assert_eq!(pool.catalog_root(), None);
        assert!(pool.read(b, |_| ()).is_err(), "b was never allocated");
        // Nothing was logged for the rolled-back transaction.
        let commits = pool.stats().commits;
        pool.begin().unwrap();
        pool.commit().unwrap();
        assert_eq!(
            pool.stats().commits,
            commits,
            "an empty commit logs nothing"
        );
    }

    #[test]
    fn transactions_do_not_nest_and_need_beginning() {
        let fs = MemFs::new();
        let mut pool = mem_pool(&fs, 4);
        pool.begin().unwrap();
        assert!(pool
            .begin()
            .unwrap_err()
            .to_string()
            .contains("already open"));
        assert!(pool
            .flush()
            .unwrap_err()
            .to_string()
            .contains("transaction is open"));
        pool.commit().unwrap();
        assert!(pool
            .commit()
            .unwrap_err()
            .to_string()
            .contains("no transaction"));
        pool.set_explicit_transactions(true);
        let err = pool.allocate(PageType::Table).unwrap_err();
        assert!(err.to_string().contains("must be made inside one"), "{err}");
        pool.begin().unwrap();
        pool.allocate(PageType::Table).unwrap();
        pool.commit().unwrap();
    }

    #[test]
    fn a_committed_transaction_survives_power_loss() {
        let fs = MemFs::new();
        let mut pool = mem_pool(&fs, 4);
        pool.begin().unwrap();
        let a = pool.allocate(PageType::Table).unwrap();
        let b = pool.allocate(PageType::Index).unwrap();
        write_tag(&mut pool, a, 7);
        write_tag(&mut pool, b, 8);
        pool.set_catalog_root(Some(a)).unwrap();
        pool.commit().unwrap();
        // Only the log was forced to disk; the data file still has page 0 alone.
        assert_eq!(fs.read(DB).unwrap().len(), rustdb_common::PAGE_SIZE);
        std::mem::forget(pool); // the process dies: no drop, no checkpoint
        fs.crash(Crash::LoseAll);

        let mut pool = reopen(&fs, 4);
        let log = pool.log_report().clone();
        assert_eq!((log.transactions, log.page_images), (1, 3));
        assert_eq!(log.pages_replayed, 2);
        assert_eq!(read_tag(&mut pool, a), 7);
        assert_eq!(read_tag(&mut pool, b), 8);
        assert_eq!(pool.catalog_root(), Some(a));
        pool.verify().unwrap();
        // Recovery checkpointed: the log is empty and the next open replays nothing.
        drop(pool);
        let pool = reopen(&fs, 4);
        assert_eq!(pool.log_report().transactions, 0);
    }

    #[test]
    fn an_uncommitted_transaction_leaves_no_trace() {
        let fs = MemFs::new();
        let mut pool = mem_pool(&fs, 1);
        let a = pool.allocate(PageType::Table).unwrap();
        write_tag(&mut pool, a, 1);
        pool.flush().unwrap();
        let before = fs.read(DB).unwrap();
        pool.begin().unwrap();
        write_tag(&mut pool, a, 2);
        for _ in 0..10 {
            let p = pool.allocate(PageType::Table).unwrap();
            write_tag(&mut pool, p, 9);
        }
        // The cache holds one page, but no staged page was evicted to the file.
        assert_eq!(fs.read(DB).unwrap(), before);
        std::mem::forget(pool);
        fs.crash(Crash::KeepAll);
        let mut pool = reopen(&fs, 1);
        assert_eq!(read_tag(&mut pool, a), 1);
        assert_eq!(pool.page_count(), 2);
    }

    #[test]
    fn a_transaction_larger_than_the_limit_is_refused_and_changes_nothing() {
        let fs = MemFs::new();
        let mut pool = mem_pool(&fs, 8);
        let pages: Vec<PageId> = (0..4)
            .map(|_| pool.allocate(PageType::Table).unwrap())
            .collect();
        pool.set_max_transaction_pages(3);
        pool.begin().unwrap();
        for &p in &pages[..3] {
            write_tag(&mut pool, p, 1);
        }
        write_tag(&mut pool, pages[0], 2); // the same page again does not count
        let err = pool.write(pages[3], |_| ()).unwrap_err();
        assert!(err.to_string().contains("more than 3 pages"), "{err}");
        pool.rollback();
        assert!(pages.iter().all(|&p| read_tag(&mut pool, p) == 0));
        // As a transaction of its own, the failed change rolls itself back.
        assert!(pool.allocate(PageType::Table).is_ok());
    }

    #[test]
    fn a_large_log_triggers_a_checkpoint() {
        let fs = MemFs::new();
        let mut pool = mem_pool(&fs, 4);
        pool.set_checkpoint_bytes(3 * 4200);
        let a = pool.allocate(PageType::Table).unwrap();
        for tag in 0..10 {
            write_tag(&mut pool, a, tag);
        }
        assert!(pool.stats().checkpoints >= 3, "{:?}", pool.stats());
        assert!(pool.wal.as_ref().unwrap().size() <= 3 * 4200);
        std::mem::forget(pool);
        fs.crash(Crash::LoseAll);
        assert_eq!(read_tag(&mut reopen(&fs, 4), a), 9);
    }

    #[test]
    fn flush_writes_each_changed_page_once() {
        let fs = MemFs::new();
        let mut pool = mem_pool(&fs, 8);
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
        let fs = MemFs::new();
        let mut pool = mem_pool(&fs, 8);
        let ids: Vec<_> = (0..3)
            .map(|_| pool.allocate(PageType::Table).unwrap())
            .collect();
        for id in &ids {
            write_tag(&mut pool, *id, 0x55);
        }
        fs.fail_after(1); // the first page write succeeds, the rest fail
        assert!(pool.flush().is_err());
        assert_eq!(pool.frames.iter().filter(|f| f.dirty).count(), 2);
        fs.fail_never();
        pool.flush().unwrap();
        pool.close().unwrap();
        let mut pool = reopen(&fs, 8);
        for id in &ids {
            assert_eq!(read_tag(&mut pool, *id), 0x55);
        }
    }

    #[test]
    fn close_reports_write_errors() {
        let fs = MemFs::new();
        let mut pool = mem_pool(&fs, 4);
        let a = pool.allocate(PageType::Table).unwrap();
        write_tag(&mut pool, a, 1);
        fs.fail_after(0);
        let err = pool.close().unwrap_err();
        assert!(err.to_string().contains("simulated crash"), "{err}");
    }

    #[test]
    fn failed_eviction_leaves_cache_unchanged() {
        let fs = MemFs::new();
        let mut pool = mem_pool(&fs, 1);
        let a = pool.allocate(PageType::Table).unwrap();
        let b = pool.allocate(PageType::Table).unwrap(); // a evicted
        write_tag(&mut pool, b, 9); // b cached and dirty

        fs.fail_after(0);
        assert!(pool.read(a, |_| ()).is_err(), "evicting dirty b fails");
        pool.check_consistency();
        assert_eq!(pool.cached_pages(), 1);
        assert!(pool.frames[0].dirty && pool.frames[0].page.id() == b);

        fs.fail_never();
        assert_eq!(read_tag(&mut pool, a), 0);
        pool.close().unwrap();
        let mut pool = reopen(&fs, 1);
        assert_eq!(read_tag(&mut pool, b), 9, "b's change was not lost");
    }

    #[test]
    fn a_failure_after_the_log_write_stops_the_pool_and_reopening_recovers() {
        let fs = MemFs::new();
        let mut pool = mem_pool(&fs, 1);
        let a = pool.allocate(PageType::Table).unwrap();
        write_tag(&mut pool, a, 3);
        pool.begin().unwrap();
        let b = pool.allocate(PageType::Table).unwrap();
        write_tag(&mut pool, b, 4);
        // Log write and sync succeed; evicting dirty page a to make room fails.
        fs.fail_after(2);
        let err = pool.commit().unwrap_err();
        assert!(err.to_string().contains("simulated crash"), "{err}");
        fs.fail_never();
        let err = pool.read(a, |_| ()).unwrap_err();
        assert!(err.to_string().contains("open it again"), "{err}");
        drop(pool); // a stopped pool does not checkpoint
        let mut pool = reopen(&fs, 1);
        assert_eq!(read_tag(&mut pool, a), 3);
        assert_eq!(
            read_tag(&mut pool, b),
            4,
            "the committed transaction is back"
        );
    }

    #[test]
    fn a_page_newer_than_the_log_is_damage() {
        let fs = MemFs::new();
        let mut pool = mem_pool(&fs, 4);
        let a = pool.allocate(PageType::Table).unwrap();
        pool.close().unwrap();
        let mut disk = DiskManager::open_in(&fs, Path::new(DB)).unwrap();
        let mut page = disk.read_page(a).unwrap();
        page.set_lsn(1000);
        disk.write_page(&mut page).unwrap();
        drop(disk);
        let mut pool = reopen(&fs, 4);
        let err = pool.read(a, |_| ()).unwrap_err();
        assert!(
            err.to_string().contains("a change the log never had"),
            "{err}"
        );
    }

    #[test]
    fn the_log_must_belong_to_the_file_and_start_after_its_checkpoint() {
        let fs = MemFs::new();
        let mut pool = mem_pool(&fs, 4);
        let a = pool.allocate(PageType::Table).unwrap();
        write_tag(&mut pool, a, 1);
        pool.close().unwrap();
        let log = wal_path(Path::new(DB));
        let good = fs.read(&log).unwrap();

        // A cleanly closed database opens without its log, and makes a new one.
        fs.lose(&log);
        assert_eq!(read_tag(&mut reopen(&fs, 4), a), 1);
        // Another database's log is refused.
        let other = MemFs::new();
        mem_pool(&other, 4).close().unwrap();
        fs.write(&log, other.read(&log).unwrap());
        let err = BufferPool::open_in(&fs, Path::new(DB), 4).err().unwrap();
        assert!(err.to_string().contains("another database"), "{err}");
        // A log that starts after records the file lacks.
        let mut gap = good.clone();
        gap[24..32].copy_from_slice(&99u64.to_le_bytes());
        let crc = crate::crc32::checksum(&gap[..60]);
        gap[60..64].copy_from_slice(&crc.to_le_bytes());
        fs.write(&log, gap);
        let err = BufferPool::open_in(&fs, Path::new(DB), 4).err().unwrap();
        assert!(
            err.to_string().contains("records in between are missing"),
            "{err}"
        );
    }

    #[test]
    fn an_empty_log_left_behind_by_a_checkpoint_does_not_reuse_lsns() {
        // A checkpoint empties the log by rewriting its header and cutting it short.
        // A crash can keep the cut and lose the header: an empty log whose first LSN
        // is older than the data file's checkpoint. New commits must still get LSNs
        // after the checkpoint, or recovery would skip them as older than the pages.
        let fs = MemFs::new();
        let mut pool = mem_pool(&fs, 4);
        let a = pool.allocate(PageType::Table).unwrap();
        for tag in 1..=5 {
            write_tag(&mut pool, a, tag);
        }
        pool.close().unwrap();
        let log = wal_path(Path::new(DB));
        let mut stale = fs.read(&log).unwrap();
        assert_eq!(stale.len(), 64, "the checkpoint emptied the log");
        stale[24..32].copy_from_slice(&1u64.to_le_bytes()); // the old first LSN
        let crc = crate::crc32::checksum(&stale[..60]);
        stale[60..64].copy_from_slice(&crc.to_le_bytes());
        fs.write(&log, stale);

        let mut pool = reopen(&fs, 4);
        let checkpoint = pool.header().checkpoint_lsn;
        assert!(checkpoint > 5);
        write_tag(&mut pool, a, 6);
        assert!(pool.read(a, |p| p.lsn()).unwrap() > checkpoint);
        pool.die();
        fs.crash(Crash::LoseAll);
        let mut pool = reopen(&fs, 4);
        assert_eq!(read_tag(&mut pool, a), 6, "the committed change was lost");
        pool.verify().unwrap();
    }

    #[test]
    fn read_only_opening_applies_the_log_in_memory_and_writes_nothing() {
        let fs = MemFs::new();
        let mut pool = mem_pool(&fs, 4);
        let a = pool.allocate(PageType::Table).unwrap();
        write_tag(&mut pool, a, 1);
        pool.flush().unwrap();
        write_tag(&mut pool, a, 2);
        let b = pool.allocate(PageType::Table).unwrap();
        std::mem::forget(pool);
        fs.crash(Crash::LoseAll);
        let log = wal_path(Path::new(DB));
        let (data, log_bytes) = (fs.read(DB).unwrap(), fs.read(&log).unwrap());

        let mut pool = BufferPool::open_read_only_in(&fs, Path::new(DB), 4).unwrap();
        assert!(pool.is_read_only());
        assert_eq!(pool.log_report().transactions, 2);
        assert_eq!(read_tag(&mut pool, a), 2);
        assert_eq!(pool.page_count(), 3);
        assert_eq!(read_tag(&mut pool, b), 0);
        assert_eq!(pool.verify().unwrap().page_count, 3);
        assert!(pool.begin().unwrap_err().to_string().contains("read-only"));
        assert!(pool.write(a, |_| ()).is_err());
        pool.close().unwrap();
        assert_eq!(fs.read(DB).unwrap(), data);
        assert_eq!(fs.read(&log).unwrap(), log_bytes);
        // A normal open then replays the same.
        assert_eq!(read_tag(&mut reopen(&fs, 4), a), 2);
    }

    #[test]
    fn an_upgrade_adds_the_log_and_the_id_last() {
        let fs = MemFs::new();
        let mut pool = mem_pool(&fs, 4);
        let a = pool.allocate(PageType::Table).unwrap();
        write_tag(&mut pool, a, 6);
        pool.close().unwrap();
        // Turn it into a format 2 file: version 2, no id, no log, no page LSNs.
        let mut disk = DiskManager::open_in(&fs, Path::new(DB)).unwrap();
        let mut page = disk.read_page(a).unwrap();
        page.set_lsn(0);
        disk.write_page(&mut page).unwrap();
        let mut header = *disk.header();
        header.format_version = 2;
        header.history_id = 0;
        header.database_id = 0;
        header.checkpoint_lsn = 0;
        disk.set_header(header);
        disk.write_header(0).unwrap();
        drop(disk);
        fs.lose(wal_path(Path::new(DB)));
        let err = BufferPool::open_in(&fs, Path::new(DB), 4).err().unwrap();
        assert!(err.to_string().contains("rustdb upgrade"), "{err}");

        let mut pool = BufferPool::open_for_upgrade_in(&fs, Path::new(DB), 4).unwrap();
        let b = pool.allocate(PageType::Table).unwrap(); // not logged: no log yet
        write_tag(&mut pool, b, 7);
        pool.finish_upgrade(&fs).unwrap();
        assert_ne!(pool.header().database_id, 0);
        write_tag(&mut pool, b, 8); // logged now
        std::mem::forget(pool);
        fs.crash(Crash::LoseAll);
        let mut pool = reopen(&fs, 4);
        assert_eq!(pool.header().format_version, FORMAT_VERSION);
        assert_eq!((read_tag(&mut pool, a), read_tag(&mut pool, b)), (6, 8));
    }

    /// A format 3 file whose last change is only in the log, and the upgrade crashing
    /// at every write: afterwards the file is either still format 3 or upgraded, and
    /// upgrading (again) ends with both changes there.
    #[test]
    fn an_upgrade_from_format_3_is_crash_safe() {
        for writes in 0..12 {
            let fs = MemFs::new();
            let mut pool = mem_pool(&fs, 4);
            let a = pool.allocate(PageType::Table).unwrap();
            write_tag(&mut pool, a, 6);
            pool.begin().unwrap();
            pool.txn_mut().header.format_version = 3;
            pool.txn_mut().header.history_id = 0;
            pool.commit().unwrap();
            pool.flush().unwrap();
            write_tag(&mut pool, a, 7); // only in the log
            std::mem::forget(pool);
            fs.crash(Crash::LoseAll);
            assert!(BufferPool::open_in(&fs, Path::new(DB), 4).is_err());

            fs.fail_after(writes);
            let result = BufferPool::open_for_upgrade_in(&fs, Path::new(DB), 4)
                .and_then(|mut p| p.finish_upgrade(&fs).map(|()| p));
            let finished = result.is_ok();
            std::mem::forget(result);
            fs.crash(Crash::LoseAll);
            if !finished {
                let mut pool = BufferPool::open_for_upgrade_in(&fs, Path::new(DB), 4).unwrap();
                if pool.header().format_version < FORMAT_VERSION {
                    pool.finish_upgrade(&fs).unwrap();
                }
                pool.close().unwrap();
            }
            let mut pool = reopen(&fs, 4);
            assert_eq!(pool.header().format_version, FORMAT_VERSION);
            assert_eq!(read_tag(&mut pool, a), 7, "after {writes} writes");
        }
    }

    /// Writes damage around the pool, as a bug or a bad disk could.
    fn damage(fs: &MemFs, pages: u32, f: impl FnOnce(&mut DiskManager)) {
        let mut pool = mem_pool(fs, 8);
        for _ in 0..pages {
            pool.allocate(PageType::Table).unwrap();
        }
        pool.close().unwrap();
        let mut disk = DiskManager::open_in(fs, Path::new(DB)).unwrap();
        f(&mut disk);
        let lsn = disk.header_lsn();
        disk.write_header(lsn).unwrap();
    }

    fn free_page_pointing_to(id: u32, next: u32) -> Page {
        let mut page = Page::new(PageId(id), PageType::Free);
        put_u32(page.content_mut(), NEXT_FREE_AT, next);
        page
    }

    fn set_first_free(disk: &mut DiskManager, first: u32) {
        let mut header = *disk.header();
        header.first_free = Some(PageId(first));
        disk.set_header(header);
    }

    #[test]
    fn a_looping_free_list_is_reported_and_never_hands_a_page_out_twice() {
        let fs = MemFs::new();
        damage(&fs, 3, |disk| {
            disk.write_unchecked(&mut free_page_pointing_to(2, 3))
                .unwrap();
            disk.write_unchecked(&mut free_page_pointing_to(3, 2))
                .unwrap();
            set_first_free(disk, 2);
        });
        let mut pool = reopen(&fs, 8);
        let err = pool.verify().unwrap_err();
        assert!(err.to_string().contains("twice"), "{err}");
        let a = pool.allocate(PageType::Table).unwrap();
        let b = pool.allocate(PageType::Table).unwrap();
        assert_eq!((a, b), (PageId(2), PageId(3)));
        assert!(matches!(
            pool.allocate(PageType::Table),
            Err(Error::Corrupt(_))
        ));
    }

    #[test]
    fn a_free_list_pointing_at_a_page_in_use_is_refused() {
        let fs = MemFs::new();
        damage(&fs, 2, |disk| set_first_free(disk, 1));
        let mut pool = reopen(&fs, 8);
        let err = pool.allocate(PageType::Table).unwrap_err();
        assert!(err.to_string().contains("which has type Table"), "{err}");
        assert_eq!(pool.header().first_free, Some(PageId(1)), "unchanged");
        assert_eq!(pool.page_count(), 3, "nothing allocated");
        assert!(pool.verify().is_err());
    }

    #[test]
    fn a_free_page_pointing_outside_the_file_is_refused() {
        let fs = MemFs::new();
        damage(&fs, 2, |disk| {
            disk.write_unchecked(&mut free_page_pointing_to(2, 99))
                .unwrap();
            set_first_free(disk, 2);
        });
        let mut pool = reopen(&fs, 8);
        let err = pool.verify().unwrap_err();
        assert!(err.to_string().contains("outside the file"), "{err}");
        assert!(pool.allocate(PageType::Table).is_err());
    }

    #[test]
    fn an_orphaned_free_page_is_reported_not_fatal() {
        let fs = MemFs::new();
        damage(&fs, 3, |disk| {
            disk.write_unchecked(&mut free_page_pointing_to(2, 0))
                .unwrap();
        });
        let mut pool = reopen(&fs, 8);
        let report = pool.verify().unwrap();
        assert_eq!(report.orphaned_free_pages, vec![PageId(2)]);
        assert_eq!(report.free_list_length, 0);
        assert_eq!(pool.allocate(PageType::Table).unwrap(), PageId(4));
    }

    #[test]
    fn a_free_catalog_root_is_refused_and_reported() {
        let fs = MemFs::new();
        let mut pool = mem_pool(&fs, 8);
        let a = pool.allocate(PageType::Table).unwrap();
        let b = pool.allocate(PageType::Table).unwrap();
        pool.free(b).unwrap();
        assert!(pool.set_catalog_root(Some(b)).is_err());
        assert!(pool.set_catalog_root(Some(PageId(9))).is_err());
        assert!(pool.set_catalog_root(Some(PageId::HEADER)).is_err());
        pool.set_catalog_root(Some(a)).unwrap();
        pool.close().unwrap();
        let mut disk = DiskManager::open_in(&fs, Path::new(DB)).unwrap();
        disk.write_unchecked(&mut free_page_pointing_to(1, 0))
            .unwrap();
        drop(disk);
        let err = reopen(&fs, 8).verify().unwrap_err();
        assert!(err.to_string().contains("catalog root"), "{err}");
    }

    #[test]
    fn undoing_a_statement_restores_the_transaction_as_it_was() {
        let fs = MemFs::new();
        let mut pool = mem_pool(&fs, 4);
        let a = pool.allocate(PageType::Table).unwrap();
        write_tag(&mut pool, a, 1);
        pool.begin().unwrap();
        write_tag(&mut pool, a, 2); // staged before the statement
        pool.mark_statement().unwrap();
        assert!(pool.statement_marked());
        write_tag(&mut pool, a, 3); // changed again by the statement
        let b = pool.allocate(PageType::Table).unwrap(); // new in the statement
        pool.set_catalog_root(Some(b)).unwrap();
        assert_eq!(pool.page_count(), 3);
        pool.undo_statement();
        assert!(!pool.statement_marked());
        assert_eq!(read_tag(&mut pool, a), 2, "the transaction's copy is back");
        assert_eq!(pool.page_count(), 2, "page 0 is back");
        assert_eq!(pool.catalog_root(), None);
        // The transaction is still open and commits what came before the statement.
        assert!(pool.in_transaction());
        pool.commit().unwrap();
        drop(pool);
        let mut pool = reopen(&fs, 4);
        assert_eq!(read_tag(&mut pool, a), 2);
        assert_eq!(pool.page_count(), 2);
    }

    #[test]
    fn a_released_statement_keeps_its_changes_and_marks_need_a_transaction() {
        let fs = MemFs::new();
        let mut pool = mem_pool(&fs, 4);
        let a = pool.allocate(PageType::Table).unwrap();
        assert!(pool.mark_statement().is_err(), "no transaction");
        pool.begin().unwrap();
        pool.mark_statement().unwrap();
        write_tag(&mut pool, a, 7);
        pool.release_statement();
        pool.undo_statement(); // no mark: nothing happens
        assert_eq!(read_tag(&mut pool, a), 7);
        // A second statement is undone on its own.
        pool.mark_statement().unwrap();
        write_tag(&mut pool, a, 8);
        pool.free(a).unwrap();
        pool.undo_statement();
        assert_eq!(read_tag(&mut pool, a), 7);
        pool.commit().unwrap();
        assert_eq!(read_tag(&mut pool, a), 7);
    }

    #[test]
    fn an_undone_statement_gives_its_pages_back_to_the_size_limit() {
        let fs = MemFs::new();
        let mut pool = mem_pool(&fs, 8);
        let pages: Vec<PageId> = (0..4)
            .map(|_| pool.allocate(PageType::Table).unwrap())
            .collect();
        pool.set_max_transaction_pages(3);
        pool.begin().unwrap();
        write_tag(&mut pool, pages[0], 1);
        pool.mark_statement().unwrap();
        write_tag(&mut pool, pages[1], 1);
        write_tag(&mut pool, pages[2], 1);
        let err = pool
            .write(pages[3], |p| p.content_mut()[0] = 1)
            .unwrap_err();
        assert!(err.to_string().contains("more than 3 pages"), "{err}");
        pool.undo_statement();
        // Only one page is staged again, so two more fit.
        write_tag(&mut pool, pages[2], 2);
        write_tag(&mut pool, pages[3], 2);
        pool.commit().unwrap();
        assert_eq!(read_tag(&mut pool, pages[1]), 0);
        assert_eq!(read_tag(&mut pool, pages[3]), 2);
    }

    #[test]
    fn the_committed_view_hides_the_open_transaction_and_refuses_changes() {
        let fs = MemFs::new();
        let mut pool = mem_pool(&fs, 4);
        let a = pool.allocate(PageType::Table).unwrap();
        write_tag(&mut pool, a, 1);
        pool.begin().unwrap();
        write_tag(&mut pool, a, 2);
        let b = pool.allocate(PageType::Table).unwrap();
        pool.set_catalog_root(Some(b)).unwrap();
        pool.set_committed_view(true);
        assert!(pool.in_committed_view());
        assert_eq!(read_tag(&mut pool, a), 1, "the committed page");
        assert_eq!(pool.page_count(), 2, "the committed page 0");
        assert_eq!(pool.catalog_root(), None);
        // Page b exists only in the transaction: past the end of the committed file.
        assert!(pool.read(b, |_| ()).is_err());
        for (what, result) in [
            ("write", pool.write(a, |_| ()).map(|_| ())),
            ("allocate", pool.allocate(PageType::Table).map(|_| ())),
            ("free", pool.free(a)),
            ("catalog root", pool.set_catalog_root(None)),
            ("commit", pool.commit()),
            ("begin", pool.begin()),
            ("mark", pool.mark_statement()),
            ("flush", pool.flush()),
        ] {
            assert!(result.is_err(), "{what} was allowed in the committed view");
        }
        pool.rollback(); // ignored in the committed view
        pool.set_committed_view(false);
        assert!(pool.in_transaction(), "the writer's transaction survived");
        assert_eq!(
            read_tag(&mut pool, a),
            2,
            "the writer still sees its change"
        );
        pool.commit().unwrap();
        pool.set_committed_view(true);
        assert_eq!(read_tag(&mut pool, a), 2, "committed now");
        assert_eq!(pool.page_count(), 3);
        pool.set_committed_view(false);
        pool.check_consistency();
    }

    #[test]
    fn reads_in_the_committed_view_never_put_staged_pages_in_the_cache() {
        // A reader filling the cache while the writer's transaction is open must not
        // make the writer's later commit or reads see stale or mixed pages.
        let fs = MemFs::new();
        let mut pool = mem_pool(&fs, 2);
        let pages: Vec<PageId> = (0..5)
            .map(|n| {
                let id = pool.allocate(PageType::Table).unwrap();
                write_tag(&mut pool, id, n as u8);
                id
            })
            .collect();
        pool.begin().unwrap();
        for &id in &pages {
            write_tag(&mut pool, id, 100);
        }
        pool.set_committed_view(true);
        for (n, &id) in pages.iter().enumerate() {
            assert_eq!(read_tag(&mut pool, id), n as u8);
        }
        pool.set_committed_view(false);
        for &id in &pages {
            assert_eq!(read_tag(&mut pool, id), 100);
        }
        pool.commit().unwrap();
        pool.set_committed_view(true);
        for &id in &pages {
            assert_eq!(read_tag(&mut pool, id), 100);
        }
        pool.set_committed_view(false);
        pool.check_consistency();
        drop(pool);
        let mut pool = reopen(&fs, 2);
        for &id in &pages {
            assert_eq!(read_tag(&mut pool, id), 100);
        }
    }

    #[test]
    fn random_statements_inside_transactions_match_a_model() {
        // Model: committed contents, the transaction's contents, and the contents at
        // the statement mark. Statements write, allocate and free; each is released or
        // undone; transactions commit or roll back; a reader in the committed view
        // checks the committed contents in between.
        let fs = MemFs::new();
        let mut pool = mem_pool(&fs, 3);
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        let mut committed: HashMap<PageId, u8> = HashMap::new();
        let mut txn: Option<HashMap<PageId, u8>> = None;
        let mut mark: Option<HashMap<PageId, u8>> = None;
        let mut committed_count = pool.page_count();
        for step in 0..2000 {
            match rng.below(10) {
                0 => {
                    if txn.is_none() {
                        pool.begin().unwrap();
                        txn = Some(committed.clone());
                    }
                }
                1 => {
                    if let Some(t) = txn.take() {
                        mark = None;
                        if rng.below(3) == 0 {
                            pool.rollback();
                        } else {
                            pool.commit().unwrap();
                            committed = t;
                            committed_count = pool.page_count();
                        }
                    }
                }
                2 => {
                    if let Some(t) = &txn {
                        if mark.is_none() {
                            pool.mark_statement().unwrap();
                            mark = Some(t.clone());
                        } else if rng.below(2) == 0 {
                            pool.release_statement();
                            mark = None;
                        } else {
                            pool.undo_statement();
                            txn = mark.take();
                        }
                    }
                }
                3 => {
                    // Another session reads: only committed data.
                    pool.set_committed_view(true);
                    assert_eq!(pool.page_count(), committed_count, "step {step}");
                    for (&id, &tag) in &committed {
                        assert_eq!(read_tag(&mut pool, id), tag, "step {step}: reader, {id}");
                    }
                    pool.set_committed_view(false);
                }
                4 => {
                    if let Some(t) = txn.as_mut() {
                        let id = pool.allocate(PageType::Table).unwrap();
                        t.insert(id, 0);
                    }
                }
                5 => {
                    if let Some(t) = txn.as_mut() {
                        if let Some(&id) = t.keys().nth(rng.below(t.len().max(1))) {
                            pool.free(id).unwrap();
                            t.remove(&id);
                        }
                    }
                }
                _ => {
                    if let Some(t) = txn.as_mut() {
                        if let Some(&id) = t.keys().nth(rng.below(t.len().max(1))) {
                            let tag = rng.below(250) as u8 + 1;
                            write_tag(&mut pool, id, tag);
                            t.insert(id, tag);
                        }
                    }
                }
            }
            if let Some(t) = &txn {
                for (&id, &tag) in t {
                    assert_eq!(read_tag(&mut pool, id), tag, "step {step}: writer, {id}");
                }
            }
        }
        if txn.is_some() {
            pool.rollback();
        }
        pool.verify().unwrap();
        drop(pool);
        let mut pool = reopen(&fs, 3);
        for (&id, &tag) in &committed {
            assert_eq!(read_tag(&mut pool, id), tag);
        }
        pool.verify().unwrap();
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
    fn random_transactions_match_a_simple_model() {
        // The model is a map of page number -> content, for committed data. Random
        // transactions commit or roll back; restarts are clean or crashes.
        let fs = MemFs::new();
        let mut pool = mem_pool(&fs, 3);
        let mut model: HashMap<PageId, Vec<u8>> = HashMap::new();
        let mut rng = Rng(0x2545_F491_4F6C_DD1D);
        for step in 0..1500 {
            let mut changed = model.clone();
            pool.begin().unwrap();
            for _ in 0..1 + rng.below(4) {
                let mut live: Vec<PageId> = changed.keys().copied().collect();
                live.sort();
                match rng.below(10) {
                    0..=1 => {
                        let id = pool.allocate(PageType::Table).unwrap();
                        assert!(!changed.contains_key(&id), "step {step}: {id} twice");
                        changed.insert(id, vec![0; crate::PAGE_CONTENT_SIZE]);
                    }
                    2..=5 if !live.is_empty() => {
                        let id = live[rng.below(live.len())];
                        let at = rng.below(crate::PAGE_CONTENT_SIZE);
                        let value = rng.next() as u8;
                        pool.write(id, |p| p.content_mut()[at] = value).unwrap();
                        changed.get_mut(&id).unwrap()[at] = value;
                    }
                    6..=7 if !live.is_empty() => {
                        let id = live[rng.below(live.len())];
                        let content = pool.read(id, |p| p.content().to_vec()).unwrap();
                        assert!(content == changed[&id], "step {step}: page {id} differs");
                    }
                    8 if !live.is_empty() => {
                        let id = live[rng.below(live.len())];
                        pool.free(id).unwrap();
                        changed.remove(&id);
                    }
                    _ => {}
                }
            }
            if rng.below(5) == 0 {
                pool.rollback();
            } else {
                pool.commit().unwrap();
                model = changed;
            }
            match rng.below(40) {
                0 => {
                    pool.close().unwrap();
                    pool = reopen(&fs, 3);
                }
                1 => {
                    std::mem::forget(pool);
                    fs.crash(Crash::Random(step));
                    pool = reopen(&fs, 3);
                }
                _ => {}
            }
            pool.check_consistency();
        }
        pool.close().unwrap();
        let mut pool = reopen(&fs, 3);
        for (id, expected) in &model {
            let content = pool.read(*id, |p| p.content().to_vec()).unwrap();
            assert!(&content == expected, "page {id} differs after reopen");
        }
        let report = pool.verify().unwrap();
        let tables = report
            .pages_by_type
            .get(&PageType::Table)
            .copied()
            .unwrap_or(0);
        assert_eq!(tables as usize, model.len());
        assert!(report.orphaned_free_pages.is_empty());
    }

    #[test]
    fn repeated_reads_hit_the_cache() {
        let fs = MemFs::new();
        let mut pool = mem_pool(&fs, 4);
        let id = pool.allocate(PageType::Table).unwrap();
        let before = pool.stats();
        read_tag(&mut pool, id);
        read_tag(&mut pool, id);
        assert_eq!(pool.stats().hits, before.hits + 2);
        assert_eq!(pool.stats().misses, before.misses);
    }

    #[test]
    fn least_recently_used_page_is_evicted() {
        let fs = MemFs::new();
        let mut pool = mem_pool(&fs, 2);
        let a = pool.allocate(PageType::Table).unwrap();
        let b = pool.allocate(PageType::Table).unwrap();
        read_tag(&mut pool, a); // a is now more recent than b
        let c = pool.allocate(PageType::Table).unwrap(); // evicts b
        assert_eq!(pool.cached_pages(), 2);
        let misses = pool.stats().misses;
        read_tag(&mut pool, a);
        read_tag(&mut pool, c);
        assert_eq!(pool.stats().misses, misses, "a and c stay cached");
        read_tag(&mut pool, b);
        assert_eq!(pool.stats().misses, misses + 1, "b was evicted");
    }

    #[test]
    fn evicted_dirty_page_is_written_first() {
        let fs = MemFs::new();
        let mut pool = mem_pool(&fs, 1);
        let a = pool.allocate(PageType::Table).unwrap();
        write_tag(&mut pool, a, 7);
        let b = pool.allocate(PageType::Table).unwrap(); // evicts a
        write_tag(&mut pool, b, 9);
        assert_eq!(read_tag(&mut pool, a), 7);
        assert_eq!(read_tag(&mut pool, b), 9);
        assert!(pool.stats().writes >= 2);
    }

    #[test]
    fn drop_checkpoints() {
        let fs = MemFs::new();
        let id;
        {
            let mut pool = mem_pool(&fs, 4);
            id = pool.allocate(PageType::Table).unwrap();
            write_tag(&mut pool, id, 42);
        }
        let mut pool = reopen(&fs, 4);
        assert_eq!(pool.log_report().transactions, 0, "nothing left to replay");
        assert_eq!(read_tag(&mut pool, id), 42);
    }

    #[test]
    fn real_files_work_the_same() {
        let dir = TempDir::new();
        let path = dir.file("a.rdb");
        let mut pool = BufferPool::create(&path, 4).unwrap();
        let a = pool.allocate(PageType::Table).unwrap();
        write_tag(&mut pool, a, 3);
        assert!(wal_path(&path).exists());
        pool.die(); // no checkpoint: the data is only in the log
        let mut pool = BufferPool::open(&path, 4).unwrap();
        assert_eq!(pool.log_report().transactions, 2);
        assert_eq!(read_tag(&mut pool, a), 3);
    }
}
