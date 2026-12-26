//! A backup brought forward to a later moment with the history of changes, and copies that
//! follow another database (docs/phase14/PRODUCTION_DESIGN.md §5 and §6).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use rustdb_common::time::utc;
use rustdb_common::{Error, Result, StopSignal};
use rustdb_storage::{
    header_of_follower, wal_path, BufferPool, Commit, CopyFile, FileKind, FileSystem, History,
    HistoryOptions, HistoryReader, Page, PageId,
};

use crate::backup::{check_copy, copy_file, refuse_existing, with_ending, BackupReport};
use crate::catalog::Catalog;
use crate::database::{Database, DEFAULT_CACHE_PAGES};

/// What [`restore`] made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreReport {
    pub database: BackupReport,
    /// Commits of the history that were repeated.
    pub commits: u64,
    /// The time of the last one, or of the backup, in milliseconds since 1970.
    pub time: u64,
    /// The history went on after that.
    pub more: bool,
    /// Bytes at the end of the history that are no whole commit.
    pub unread: u64,
}

impl std::fmt::Display for RestoreReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let last = if self.commits > 0 {
            "the last commit"
        } else {
            "the backup"
        };
        write!(
            f,
            "{}\n{} commits repeated; {last} is from {}{}",
            self.database,
            self.commits,
            utc(self.time / 1000),
            if self.more {
                ", and later ones were left out"
            } else {
                ""
            }
        )?;
        if self.unread > 0 {
            write!(
                f,
                "\nwarning: the history ends with {} bytes that are no whole commit: a commit just \
                 being written, or damage that hides what came after",
                self.unread
            )?;
        }
        Ok(())
    }
}

impl Database {
    /// Opens a database and keeps a history of all its commits from now on.
    pub fn open_with_history(
        fs: &dyn FileSystem,
        path: &Path,
        options: HistoryOptions,
    ) -> Result<Database> {
        let mut pool = BufferPool::open_with_history(fs, path, DEFAULT_CACHE_PAGES, options)?;
        let catalog = Catalog::load(&mut pool)?;
        let db = Database::new(pool, catalog);
        db.check_primary_indexes()?;
        Ok(db)
    }

    /// The history that commits are written to, if any.
    pub fn history(&self) -> Option<&Arc<History>> {
        self.pool.history()
    }

    /// Repeats a commit of the database that this one is a copy or a backup of. On disk
    /// only after [`Database::sync`].
    pub fn apply(&mut self, commit: &Commit) -> Result<()> {
        if self.pool.apply(commit)? {
            self.catalog = Catalog::load(&mut self.pool)?;
        }
        Ok(())
    }

    /// Forces the commits of [`Database::apply`] to disk.
    pub fn sync(&mut self) -> Result<()> {
        self.pool.sync_log()
    }

    /// Makes a copy a database of its own, which can be changed.
    pub fn promote(&mut self) -> Result<()> {
        if self.header().kind != FileKind::Copy {
            return Err(Error::InvalidInput(
                "this database is not a copy that follows another: nothing to promote".into(),
            ));
        }
        self.pool.begin_history()?;
        // What the copied commits changed without changing the catalog's pages.
        self.catalog = Catalog::load(&mut self.pool)?;
        Ok(())
    }
}

/// Makes the new database `target` from a backup and the history in `history`: as it was
/// at `until` (milliseconds since 1970), or at the end of the history. Changes neither the
/// backup nor the history, which a server may be writing.
pub fn restore(
    fs: &dyn FileSystem,
    backup: &Path,
    target: &Path,
    history: &Path,
    until: Option<u64>,
) -> Result<RestoreReport> {
    refuse_existing(fs, target)?;
    // Looked up here: the working copy of whatever file is a backup.
    let header = *Database::open_read_only_in(fs, backup, DEFAULT_CACHE_PAGES)?.header();
    if header.kind != FileKind::Backup {
        return Err(Error::InvalidInput(format!(
            "{} is no backup made by RustDB, so it does not say of which moment it is",
            backup.display()
        )));
    }
    let partial = with_ending(target, "partial");
    let log = wal_path(&partial);
    let clean = || {
        for file in [&partial, &log] {
            if fs.exists(file) {
                let _ = fs.remove(file);
            }
        }
    };
    clean(); // What a crash left.
    let result = (|| {
        copy_file(fs, backup, &partial)?;
        let (commits, time, more, unread) = bring_forward(fs, &partial, history, until)?;
        // Complete without its log now.
        fs.remove(&log)?;
        let database = check_copy(fs, &partial, &StopSignal::new())?;
        refuse_existing(fs, target)?;
        fs.rename(&partial, target)?;
        Ok(RestoreReport {
            database: BackupReport {
                path: target.to_path_buf(),
                ..database
            },
            commits,
            time,
            more,
            unread,
        })
    })();
    if result.is_err() {
        clean();
    }
    result
}

fn bring_forward(
    fs: &dyn FileSystem,
    file: &Path,
    history: &Path,
    until: Option<u64>,
) -> Result<(u64, u64, bool, u64)> {
    let mut db = Database::open_in(fs, file, DEFAULT_CACHE_PAGES)?;
    let header = *db.header();
    let made = header.backup_time;
    if let Some(until) = until.filter(|&until| until < made) {
        return Err(Error::InvalidInput(format!(
            "the backup is from {}, after {}: take an older one",
            utc(made / 1000),
            utc(until / 1000)
        )));
    }
    let lsn = db.pool.last_lsn();
    let mut reader = HistoryReader::new(fs.share(), history, header.history_id, lsn)?;
    let (mut commits, mut time) = (0, made);
    let reachable = |time: u64, e: Error| {
        let what = format!(
            "{e}. The history can be followed up to {}",
            utc(time / 1000)
        );
        match e {
            Error::Corrupt(_) => Error::Corrupt(what),
            _ => Error::InvalidInput(what),
        }
    };
    let mut more = false;
    while let Some(commit) = reader.next().map_err(|e| reachable(time, e))? {
        if until.is_some_and(|until| commit.time > until) {
            more = true;
            break;
        }
        db.apply(&commit).map_err(|e| reachable(time, e))?;
        (commits, time) = (commits + 1, commit.time.max(made));
    }
    let unread = if more { 0 } else { reader.rest()? };
    // From here on it is another database than the one the history is of.
    db.pool.begin_history()?;
    db.close()?;
    Ok((commits, time, more, unread))
}

/// The file of a copy while another server sends it.
pub struct IncomingCopy<'a> {
    fs: &'a dyn FileSystem,
    target: PathBuf,
    partial: PathBuf,
    file: Option<CopyFile>,
    done: bool,
}

impl<'a> IncomingCopy<'a> {
    pub fn create(fs: &'a dyn FileSystem, target: &Path) -> Result<IncomingCopy<'a>> {
        refuse_existing(fs, target)?;
        let partial = with_ending(target, "partial");
        Ok(IncomingCopy {
            fs,
            target: target.to_path_buf(),
            file: Some(CopyFile::create(fs, &partial)?),
            partial,
            done: false,
        })
    }

    /// Page 0 comes last.
    pub fn write(&mut self, mut page: Page) -> Result<()> {
        if page.id() == PageId::HEADER {
            page = header_of_follower(&page)?;
        }
        let file = self.file.as_mut().expect("not finished");
        file.write(&mut page)
    }

    /// Checks everything, and gives the file its name.
    pub fn finish(mut self) -> Result<BackupReport> {
        self.file.take().expect("not finished").finish()?;
        let report = check_copy(self.fs, &self.partial, &StopSignal::new())?;
        refuse_existing(self.fs, &self.target)?;
        self.fs.rename(&self.partial, &self.target)?;
        self.done = true;
        Ok(BackupReport {
            path: self.target.clone(),
            ..report
        })
    }
}

impl Drop for IncomingCopy<'_> {
    fn drop(&mut self) {
        if !self.done {
            self.file = None;
            let _ = self.fs.remove(&self.partial);
        }
    }
}
