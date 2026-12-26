//! Copying a database while it is used (docs/phase11/BACKUP_DESIGN.md §3).
//!
//! [`copy_database`] reads the pages in small pieces, each in a turn of its own, and
//! writes them between the turns. Pages that commits change meanwhile are read again; the
//! last of them, and page 0, in one turn. So the copy is the database as one commit left
//! it.
//!
//! The copy is written as `NAME.partial`, checked, and only then called `NAME`.

use std::path::{Path, PathBuf};

use rustdb_common::{Error, Result, StopSignal, Watch, PAGE_SIZE};
use rustdb_storage::{header::new_database_id, wal_path, CopyFile, FileSystem, Page, PageId};

use crate::database::{Database, TablesReport, DEFAULT_CACHE_PAGES};

/// Pages read in one turn: 1 MiB.
pub const PIECE: usize = 256;

/// How often the pages changed meanwhile are read again before the last turn.
const ROUNDS: usize = 5;

/// What a finished copy holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupReport {
    pub path: PathBuf,
    pub format_version: u32,
    pub bytes: u64,
    pub tables: TablesReport,
    /// Pages read more than once, because they changed.
    pub copied_again: u64,
}

impl std::fmt::Display for BackupReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "wrote and checked {}: {} tables, {} rows, {} KB",
            self.path.display(),
            self.tables.tables,
            self.tables.rows,
            self.bytes / 1024
        )
    }
}

/// `path` with `.ending` added to its name.
pub(crate) fn with_ending(path: &Path, ending: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".");
    name.push(ending);
    PathBuf::from(name)
}

/// Fails if a database `path` exists, or a log that would be taken for its.
pub(crate) fn refuse_existing(fs: &dyn FileSystem, path: &Path) -> Result<()> {
    for file in [path.to_path_buf(), wal_path(path)] {
        if fs.exists(&file) {
            return Err(Error::InvalidInput(format!(
                "{} already exists",
                file.display()
            )));
        }
    }
    Ok(())
}

/// Copies a database to the new file `target`. `turn` runs what it is given on the
/// database, each time in a turn of its own; others may change the database between two
/// calls. `stop` ends the copy early; then, as after every failure, nothing is left.
pub fn copy_database(
    fs: &dyn FileSystem,
    target: &Path,
    stop: &StopSignal,
    turn: impl FnMut(&mut dyn FnMut(&mut Database) -> Result<()>) -> Result<()>,
) -> Result<BackupReport> {
    refuse_existing(fs, target)?;
    let partial = with_ending(target, "partial");
    // One left by a crash is written over.
    let file = CopyFile::create(fs, &partial)?;
    let mut file = file;
    let copied = send_copy(stop, |page| file.write(page), turn);
    let result = copied
        .and_then(|again| file.finish().map(|()| again))
        .and_then(|copied_again| {
            let report = check_copy(fs, &partial, stop)?;
            // Somebody may have made one meanwhile.
            refuse_existing(fs, target)?;
            fs.rename(&partial, target)?;
            Ok(BackupReport {
                path: target.to_path_buf(),
                copied_again,
                ..report
            })
        });
    if result.is_err() {
        let _ = fs.remove(&partial);
    }
    result
}

/// Copies the database file `from`, which nobody has open, to the new file `to`: a backup
/// or, the other way round, restoring one. Writes nothing to `from`.
pub fn copy_file(fs: &dyn FileSystem, from: &Path, to: &Path) -> Result<BackupReport> {
    let mut db = Database::open_read_only_in(fs, from, DEFAULT_CACHE_PAGES)?;
    if db.format_version() < 3 {
        return Err(Error::InvalidInput(format!(
            "{} uses file format {}, which has no log: copy the file itself, then run \
             `rustdb upgrade` on the copy",
            from.display(),
            db.format_version()
        )));
    }
    copy_database(fs, to, &StopSignal::new(), |f| f(&mut db))
}

/// The copy of [`copy_database`], given to `put` page by page, wherever that takes it. A
/// page can come again; the last one counts. Page 0 comes last. Returns how many pages were
/// read again.
pub fn send_copy(
    stop: &StopSignal,
    mut put: impl FnMut(&mut Page) -> Result<()>,
    mut turn: impl FnMut(&mut dyn FnMut(&mut Database) -> Result<()>) -> Result<()>,
) -> Result<u64> {
    let mut start = None;
    turn(&mut |db| {
        start = Some((db.pool.start_copy()?, db.pool.committed_page_count()));
        Ok(())
    })?;
    let (copy, count) = start.expect("the turn ran");
    let mut ids: Vec<PageId> = (1..count).map(PageId).collect();
    let mut again = 0;
    let mut pages = Vec::with_capacity(PIECE);
    for round in 0..=ROUNDS {
        for piece in ids.chunks(PIECE) {
            stop.check()?;
            turn(&mut |db| {
                for &id in piece {
                    pages.push(db.pool.copy_page(id)?);
                }
                Ok(())
            })?;
            for mut page in pages.drain(..) {
                put(&mut page)?;
            }
        }
        // With few pages left, the last turn is as short as any other.
        if round == ROUNDS || copy.changed() <= PIECE {
            break;
        }
        ids = copy.take_changed().into_iter().collect();
        again += ids.len() as u64;
    }
    stop.check()?;
    let id = new_database_id();
    turn(&mut |db| {
        let left = copy.take_changed();
        again += left.len() as u64;
        for page in left {
            put(&mut db.pool.copy_page(page)?)?;
        }
        put(&mut db.pool.copy_header(id)?)
    })?;
    Ok(again)
}

/// Reads all of a new copy, as `rustdb check` does.
pub(crate) fn check_copy(
    fs: &dyn FileSystem,
    path: &Path,
    stop: &StopSignal,
) -> Result<BackupReport> {
    let wrong = |e| match e {
        Error::Corrupt(what) => Error::Corrupt(format!("the copy is damaged: {what}")),
        e => e,
    };
    let mut db = Database::open_read_only_in(fs, path, DEFAULT_CACHE_PAGES).map_err(wrong)?;
    db.set_watch(Watch::new(Some(stop.clone()), None));
    let tables = db.check_tables().map_err(wrong)?;
    Ok(BackupReport {
        path: path.to_path_buf(),
        format_version: db.format_version(),
        bytes: u64::from(db.header().page_count) * PAGE_SIZE as u64,
        tables,
        copied_again: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Column, DataType, Value};
    use rustdb_storage::{Crash, MemFs};

    const DB: &str = "a.rdb";
    const COPY: &str = "b.rdb";

    /// Rows long enough that a few thousand take many pages.
    fn row(id: i64, n: i64) -> Vec<Value> {
        vec![
            Value::Integer(id),
            Value::Integer(n),
            Value::from("x".repeat(300).as_str()),
        ]
    }

    fn filled(fs: &MemFs, rows: i64) -> Database {
        let mut db = Database::create_in(fs, Path::new(DB), 32).unwrap();
        let columns = vec![
            Column::new("id", DataType::Integer).primary_key(),
            Column::new("n", DataType::Integer),
            Column::new("text", DataType::Text),
        ];
        db.create_table("t", columns).unwrap();
        db.atomic(|db| (0..rows).try_for_each(|id| db.insert("t", row(id, 0)).map(|_| ())))
            .unwrap();
        db
    }

    fn contents(db: &mut Database) -> Vec<(i64, i64)> {
        let mut scan = db.scan("t").unwrap();
        let mut rows = Vec::new();
        while let Some((_, row)) = scan.next(db).unwrap() {
            match row[..] {
                [Value::Integer(id), Value::Integer(n), _] => rows.push((id, n)),
                _ => panic!("{row:?}"),
            }
        }
        rows.sort_unstable();
        rows
    }

    fn open(fs: &MemFs, name: &str) -> Database {
        Database::open_in(fs, Path::new(name), 32).unwrap()
    }

    fn set(db: &mut Database, id: i64, n: i64) {
        let rid = db.find_by_primary_key("t", &Value::Integer(id)).unwrap();
        db.update("t", rid.unwrap(), row(id, n)).unwrap();
    }

    #[test]
    fn a_copy_is_the_database_after_one_commit() {
        for uncommitted in [false, true] {
            let fs = MemFs::new();
            let mut db = filled(&fs, 8_000);
            let mut turns = 0;
            let mut wanted = Vec::new();
            let report = copy_database(&fs, Path::new(COPY), &StopSignal::new(), |f| {
                turns += 1;
                // Between any two turns: changes everywhere, new pages, freed pages.
                for i in 0..200 {
                    set(&mut db, (turns * 1_013 + i * 37) % 8_000, turns);
                }
                db.atomic(|db| {
                    (0..30).try_for_each(|i| {
                        db.insert("t", row(turns * 10_000 + i, turns)).map(|_| ())
                    })
                })?;
                if turns % 3 == 0 {
                    let n = Column::new("n", DataType::Integer);
                    db.create_table("u", vec![n]).unwrap();
                } else if turns % 3 == 1 && turns > 1 {
                    db.drop_table("u").unwrap();
                }
                wanted = contents(&mut db);
                if uncommitted {
                    db.begin()?;
                    set(&mut db, 5, -1);
                    db.insert("t", row(-5, -5))?;
                }
                let result = f(&mut db);
                db.rollback();
                result
            })
            .unwrap();
            assert!(report.copied_again > 1_000, "{report:?}");
            assert_eq!(report.tables.rows, wanted.len() as u64);
            assert!(!fs.exists(Path::new("b.rdb.partial")));

            // Both live on, apart from each other.
            let mut copy = open(&fs, COPY);
            assert_ne!(copy.header().database_id, db.header().database_id);
            assert_eq!(contents(&mut copy), wanted);
            set(&mut copy, 7, 77);
            copy.check_tables().unwrap();
            assert_eq!(contents(&mut db), wanted);
            db.check_tables().unwrap();
        }
    }

    #[test]
    fn one_copy_at_a_time_and_none_in_the_way_of_another() {
        let fs = MemFs::new();
        let mut db = filled(&fs, 10);
        let copy = db.pool.start_copy().unwrap();
        let err = db.pool.start_copy().unwrap_err();
        assert!(matches!(err, Error::Busy(_)), "{err}");
        set(&mut db, 1, 1);
        assert!(copy.changed() > 0);
        drop(copy);
        let copy = db.pool.start_copy().unwrap();
        assert_eq!(copy.changed(), 0);
        drop(copy);

        let mut make =
            |name: &str| copy_database(&fs, Path::new(name), &StopSignal::new(), |f| f(&mut db));
        make(COPY).unwrap();
        let before = fs.read(COPY);
        let err = make(COPY).unwrap_err().to_string();
        assert!(err.contains("b.rdb already exists"), "{err}");
        assert_eq!(fs.read(COPY), before);
        fs.write("c.rdb-wal", vec![1]);
        let err = make("c.rdb").unwrap_err().to_string();
        assert!(err.contains("c.rdb-wal already exists"), "{err}");
        // One left by a crash does not matter.
        fs.write("d.rdb.partial", vec![7; 1_000_000]);
        make("d.rdb").unwrap();
        assert_eq!(fs.read("d.rdb").unwrap().len(), before.unwrap().len());

        // Stopped in the middle, it does not copy the rest first.
        let mut big = filled(&MemFs::new(), 8_000);
        let (stop, mut turns) = (StopSignal::new(), 0);
        let err = copy_database(&fs, Path::new("e.rdb"), &stop, |f| {
            turns += 1;
            if turns == 2 {
                stop.stop();
            }
            f(&mut big)
        });
        assert!(matches!(err, Err(Error::Stopped(_))), "{err:?}");
        assert_eq!(turns, 2);

        let stop = StopSignal::new();
        stop.stop();
        let err = copy_database(&fs, Path::new("e.rdb"), &stop, |f| f(&mut db)).unwrap_err();
        assert!(matches!(err, Error::Stopped(_)), "{err}");
        assert!(!fs.exists(Path::new("e.rdb.partial")));
    }

    #[test]
    fn a_failure_at_any_write_leaves_no_copy_and_harms_nothing() {
        let run = |fs: &MemFs, fail_after: u64| {
            let mut db = filled(fs, 300);
            fs.fail_after(fail_after);
            let result = copy_database(fs, Path::new(COPY), &StopSignal::new(), |f| f(&mut db));
            (db, result)
        };
        let mut failures = 0;
        for steps in 0.. {
            for how in [Crash::KeepAll, Crash::LoseAll, Crash::Random(steps)] {
                let fs = MemFs::new();
                let (db, result) = run(&fs, steps);
                drop(db);
                fs.crash(how);
                assert_eq!(fs.exists(Path::new(COPY)), result.is_ok(), "{steps}");
                if result.is_ok() {
                    assert_eq!(contents(&mut open(&fs, COPY)).len(), 300);
                }
                failures += u32::from(result.is_err());
                assert_eq!(contents(&mut open(&fs, DB)).len(), 300);
                if result.is_ok() && matches!(how, Crash::Random(_)) {
                    assert!(failures > 60, "{failures}");
                    return;
                }
            }
        }
    }

    #[test]
    fn a_damaged_page_is_never_copied_silently() {
        let fs = MemFs::new();
        filled(&fs, 1_000).close().unwrap();
        let mut bytes = fs.read(DB).unwrap();
        bytes[20 * PAGE_SIZE + 500] ^= 1;
        fs.write(DB, bytes);
        let err = copy_file(&fs, Path::new(DB), Path::new(COPY)).unwrap_err();
        assert!(matches!(err, Error::Corrupt(_)), "{err}");
        assert!(!fs.exists(Path::new(COPY)) && !fs.exists(Path::new("b.rdb.partial")));
    }

    #[test]
    fn changes_still_in_the_log_are_copied_and_the_log_is_never_taken_for_the_copys() {
        let fs = MemFs::new();
        let mut db = filled(&fs, 50);
        set(&mut db, 3, 33);
        std::mem::forget(db); // Killed: the log was not emptied.
        fs.crash(Crash::KeepAll);
        let before = (fs.read(DB), fs.read("a.rdb-wal"));
        copy_file(&fs, Path::new(DB), Path::new(COPY)).unwrap();
        assert_eq!((fs.read(DB), fs.read("a.rdb-wal")), before);
        assert_eq!(contents(&mut open(&fs, COPY))[3], (3, 33));

        // Somebody puts the backup in the original's place, by hand, and forgets the log.
        fs.lose("b.rdb-wal");
        fs.write(DB, fs.read(COPY).unwrap());
        let err = Database::open_in(&fs, Path::new(DB), 32).err().unwrap();
        assert!(err.to_string().contains("must not be replayed"), "{err}");
    }

    #[test]
    fn a_file_of_the_format_before_is_copied_as_it_is() {
        let fs = MemFs::new();
        fs.write(DB, include_bytes!("../tests/data/format4.rdb").to_vec());
        fs.write(
            "a.rdb-wal",
            include_bytes!("../tests/data/format4.rdb-wal").to_vec(),
        );
        let report = copy_file(&fs, Path::new(DB), Path::new(COPY)).unwrap();
        assert_eq!(report.format_version, 4);
        Database::upgrade_in(&fs, Path::new(COPY)).unwrap();
        assert!(!open(&fs, COPY).tables().is_empty());
    }
}
