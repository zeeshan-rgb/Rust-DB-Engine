//! The history of changes (Phase 14 design note §4): with it, an old state becomes any
//! later one, byte for byte; whatever is missing or damaged is noticed.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use rustdb_common::{Error, Result};
use rustdb_storage::{
    BufferPool, Commit, CopyFile, Crash, FileKind, FileSystem, HistoryOptions, HistoryReader,
    MemFs, PageId, PageType,
};

const DB: &str = "main.rdb";
const DAY: Duration = Duration::from_secs(86_400);

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

fn options(file_bytes: u64) -> HistoryOptions {
    HistoryOptions {
        file_bytes,
        ..HistoryOptions::new("h", DAY)
    }
}

fn open(fs: &MemFs, cache: usize) -> Result<BufferPool> {
    let mut pool = BufferPool::open_with_history(fs, Path::new(DB), cache, options(4_000))?;
    pool.set_checkpoint_bytes(60_000);
    Ok(pool)
}

fn new_main(fs: &MemFs, cache: usize) -> BufferPool {
    BufferPool::create_in(fs, Path::new(DB), cache)
        .unwrap()
        .close()
        .unwrap();
    open(fs, cache).unwrap()
}

/// One random transaction.
fn change(pool: &mut BufferPool, rng: &mut Rng, live: &mut Vec<PageId>) -> Result<()> {
    pool.begin()?;
    let mut now = live.clone();
    let result = (|| {
        for _ in 0..=rng.below(4) {
            match rng.below(5) {
                0 | 1 => {
                    let kind = [PageType::Table, PageType::Metadata][rng.below(2) as usize];
                    now.push(pool.allocate(kind)?);
                }
                2 if now.len() > 3 => {
                    let id = now.swap_remove(rng.below(now.len() as u64) as usize);
                    pool.free(id)?;
                }
                3 if !now.is_empty() => pool.set_catalog_root(Some(now[0]))?,
                _ if !now.is_empty() => {
                    let id = now[rng.below(now.len() as u64) as usize];
                    let (at, len) = (rng.below(4000) as usize, rng.below(60) as usize);
                    let value = rng.below(256) as u8;
                    pool.write(id, |p| p.content_mut()[at..at + len].fill(value))?;
                }
                _ => {}
            }
        }
        Ok(())
    })();
    if let Err(e) = result {
        pool.rollback();
        return Err(e);
    }
    pool.commit()?;
    *live = now;
    Ok(())
}

/// Every page, as a copy would get it; page 0 only as far as it must agree.
fn state(pool: &mut BufferPool) -> Vec<Vec<u8>> {
    let h = *pool.header();
    let mut all =
        vec![format!("{} {:?} {:?}", h.page_count, h.first_free, h.catalog_root).into_bytes()];
    for n in 1..h.page_count {
        let page = pool.copy_page(PageId(n)).unwrap();
        let mut bytes = page.lsn().to_le_bytes().to_vec();
        bytes.push(page.page_type() as u8);
        bytes.extend(page.content());
        all.push(bytes);
    }
    all
}

fn backup(fs: &MemFs, pool: &mut BufferPool, name: &str) {
    let mut file = CopyFile::create(fs, Path::new(name)).unwrap();
    for n in 1..pool.committed_page_count() {
        file.write(&mut pool.copy_page(PageId(n)).unwrap()).unwrap();
    }
    file.write(&mut pool.copy_header(4711).unwrap()).unwrap();
    file.finish().unwrap();
}

fn reader(fs: &MemFs, pool: &BufferPool) -> Result<HistoryReader> {
    let id = pool.header().history_id;
    HistoryReader::new(Arc::new(fs.clone()), Path::new("h"), id, pool.last_lsn())
}

/// Brings the database `name` forward as far as the history goes.
fn catch_up(fs: &MemFs, pool: &mut BufferPool) -> Result<u64> {
    let mut reader = reader(fs, pool)?;
    let mut commits = 0;
    while let Some(commit) = reader.next()? {
        pool.apply(&commit)?;
        commits += 1;
    }
    Ok(commits)
}

#[test]
fn a_backup_becomes_every_later_state() {
    for seed in 1..12 {
        let fs = MemFs::new();
        let mut rng = Rng(seed * 104_729);
        let mut main = new_main(&fs, if seed % 2 == 0 { 2 } else { 50 });
        let mut live = Vec::new();
        for _ in 0..40 {
            change(&mut main, &mut rng, &mut live).unwrap();
        }
        backup(&fs, &mut main, "b.rdb");
        let mut copy = BufferPool::open_in(&fs, Path::new("b.rdb"), 3).unwrap();
        copy.set_checkpoint_bytes(50_000);
        assert_eq!(copy.header().kind, FileKind::Backup);
        assert!(state(&mut copy) == state(&mut main));
        let mut reader = reader(&fs, &copy).unwrap();
        for round in 0..200 {
            // Read while it is written, one by one and several at once.
            for _ in 0..=rng.below(3) {
                change(&mut main, &mut rng, &mut live).unwrap();
            }
            while let Some(commit) = reader.next().unwrap() {
                copy.apply(&commit).unwrap();
            }
            assert_eq!(copy.last_lsn(), main.last_lsn());
            if round % 10 == 0 {
                assert!(state(&mut copy) == state(&mut main), "seed {seed}");
            }
            if round % 50 == 49 {
                // The copy crashes; what it had not forced to disk it reads again.
                copy.sync_log().unwrap();
                drop(copy);
                copy = BufferPool::open_in(&fs, Path::new("b.rdb"), 3).unwrap();
            }
        }
        copy.verify().unwrap();
        let files = fs.list(Path::new("h")).unwrap().len();
        assert!(files > 3, "{files} files");
        // A change of its own ends it: the copy gets a history of its own.
        copy.begin().unwrap();
        copy.allocate(PageType::Table).unwrap();
        copy.commit().unwrap();
        assert_eq!(copy.header().kind, FileKind::Main);
        assert_ne!(copy.header().history_id, main.header().history_id);
        assert!(copy.apply(&next_commit(&fs, &mut main)).is_err());
    }
}

fn next_commit(fs: &MemFs, main: &mut BufferPool) -> Commit {
    let mut reader = reader(fs, main).unwrap();
    main.begin().unwrap();
    main.allocate(PageType::Table).unwrap();
    main.commit().unwrap();
    reader.next().unwrap().unwrap()
}

#[test]
fn a_crash_at_every_step_leaves_no_gap() {
    let run = |fs: &MemFs, stop_after: Option<u64>| -> (u64, Vec<Vec<Vec<u8>>>) {
        let mut main = new_main(fs, 4);
        backup(fs, &mut main, "b.rdb");
        let start = fs.steps();
        if let Some(steps) = stop_after {
            fs.fail_after(steps);
        }
        let mut rng = Rng(77);
        let (mut live, mut states) = (Vec::new(), vec![state(&mut main)]);
        for _ in 0..30 {
            if change(&mut main, &mut rng, &mut live).is_err() {
                break;
            }
            let now = state(&mut main);
            if states.last() != Some(&now) {
                states.push(now);
            }
        }
        let steps = fs.steps() - start;
        std::mem::forget(main); // Killed.
        (steps, states)
    };
    let (steps, all) = run(&MemFs::new(), None);
    assert!(steps > 100, "{steps}");
    let mut appended = 0;
    for step in 0..steps {
        for how in [
            Crash::KeepAll,
            Crash::LoseAll,
            Crash::LoseFirst,
            Crash::Random(step + 1),
        ] {
            let fs = MemFs::new();
            let (_, states) = run(&fs, Some(step));
            fs.crash(how);
            let mut main = open(&fs, 4).unwrap_or_else(|e| panic!("{step} {how:?}: {e}"));
            let now = state(&mut main);
            let place = all.iter().position(|s| *s == now);
            // Nothing that was confirmed is lost.
            assert!(
                place.is_some_and(|p| p + 1 >= states.len()),
                "{step} {how:?}"
            );
            // One more commit after it, then a copy made at the start follows it all.
            next_commit(&fs, &mut main);
            let mut copy = BufferPool::open_in(&fs, Path::new("b.rdb"), 4).unwrap();
            let commits =
                catch_up(&fs, &mut copy).unwrap_or_else(|e| panic!("step {step} {how:?}: {e}"));
            assert!(commits as usize >= states.len(), "{step} {how:?}");
            assert!(state(&mut copy) == state(&mut main), "{step} {how:?}");
            appended += commits;
        }
    }
    assert!(appended > 1000);
}

#[test]
fn while_the_history_cannot_be_written_nothing_changes_and_nothing_is_lost() {
    let fs = MemFs::new();
    let mut rng = Rng(5);
    let mut main = new_main(&fs, 5);
    backup(&fs, &mut main, "b.rdb");
    let mut live = Vec::new();
    for round in 0..6 {
        for _ in 0..20 {
            change(&mut main, &mut rng, &mut live).unwrap();
        }
        fs.fill_disk_of(Some(".rdbh"));
        // One commit is on disk before its history fails; it counts.
        while main.history().unwrap().failure().is_none() {
            change(&mut main, &mut rng, &mut live).unwrap();
        }
        let before = state(&mut main);
        let err = change(&mut main, &mut rng, &mut live.clone()).unwrap_err();
        assert!(
            err.to_string().contains("history in h cannot be written"),
            "{err}"
        );
        assert!(state(&mut main) == before, "a refused change was kept");
        if round % 2 == 0 {
            // Closed or killed like this, the log still has what the history lacks.
            if round % 4 == 0 {
                main.close().unwrap();
            } else {
                drop(main);
            }
            fs.fill_disk_of(None);
            main = open(&fs, 5).unwrap();
        }
        fs.fill_disk_of(None);
        assert!(state(&mut main) == before);
    }
    change(&mut main, &mut rng, &mut live).unwrap();
    let mut copy = BufferPool::open_in(&fs, Path::new("b.rdb"), 5).unwrap();
    catch_up(&fs, &mut copy).unwrap();
    assert!(state(&mut copy) == state(&mut main));
}

#[test]
fn gaps_older_files_and_other_histories_are_noticed() {
    let fs = MemFs::new();
    let mut rng = Rng(9);
    let mut main = new_main(&fs, 5);
    let mut live = Vec::new();
    backup(&fs, &mut main, "b.rdb");
    change(&mut main, &mut rng, &mut live).unwrap();
    main.close().unwrap();
    let old = (fs.read(DB).unwrap(), fs.read("main.rdb-wal").unwrap());

    // Changed without the history: a gap.
    let mut main = BufferPool::open_in(&fs, Path::new(DB), 5).unwrap();
    next_change(&mut main);
    main.close().unwrap();
    let mut main = open(&fs, 5).unwrap();
    next_change(&mut main);
    let mut early = BufferPool::open_in(&fs, Path::new("b.rdb"), 5).unwrap();
    let err = catch_up(&fs, &mut early).unwrap_err().to_string();
    assert!(err.contains("has a gap"), "{err}");
    // From after the gap it goes on.
    backup(&fs, &mut main, "c.rdb");
    next_change(&mut main);
    let mut copy = BufferPool::open_in(&fs, Path::new("c.rdb"), 5).unwrap();
    assert_eq!(catch_up(&fs, &mut copy).unwrap(), 1);
    assert!(state(&mut copy) == state(&mut main));
    let id = main.header().history_id;
    main.close().unwrap();

    // The file is put back to an older state by hand: another history from here on.
    fs.write(DB, old.0);
    fs.write("main.rdb-wal", old.1);
    let mut main = open(&fs, 5).unwrap();
    assert_ne!(main.header().history_id, id);
    next_change(&mut main);
    assert_eq!(
        catch_up(&fs, &mut copy).unwrap(),
        0,
        "nothing more for the old one"
    );
}

fn next_change(pool: &mut BufferPool) {
    pool.begin().unwrap();
    pool.allocate(PageType::Table).unwrap();
    pool.commit().unwrap();
}

#[test]
fn a_backup_served_with_a_history_begins_its_own() {
    let fs = MemFs::new();
    let mut main = new_main(&fs, 5);
    next_change(&mut main);
    backup(&fs, &mut main, "b.rdb");
    let b = Path::new("b.rdb");
    let restored = BufferPool::open_with_history(&fs, b, 5, options(1 << 20)).unwrap();
    assert_eq!(restored.header().kind, FileKind::Main);
    assert_ne!(restored.header().history_id, main.header().history_id);
    let (mine, others) = (restored.last_lsn(), main.last_lsn());
    assert_eq!(mine, others + 2, "one commit with page 0");
    assert_eq!(restored.history().unwrap().position().0, mine);
}

#[test]
fn old_files_are_deleted_and_nothing_else() {
    let fs = MemFs::new();
    fs.write("h/notes.txt", vec![1]);
    fs.write(
        "h/other-0123456789abcdef-00000000000000000001.rdbh",
        vec![1],
    );
    fs.write("h/main-0123456789abcdef-1.rdbh", vec![1]);
    let mut main = new_main(&fs, 5);
    backup(&fs, &mut main, "b.rdb");
    let (mut rng, mut live) = (Rng(3), Vec::new());
    for _ in 0..150 {
        change(&mut main, &mut rng, &mut live).unwrap();
    }
    let count = || fs.list(Path::new("h")).unwrap().len();
    let before = count();
    assert!(before > 5, "{before}");
    let history = Arc::clone(main.history().unwrap());
    let now = rustdb_common::time::unix_millis();
    assert_eq!(history.delete_old(now).unwrap(), 0);
    let week = 7 * 86_400_000;
    assert_eq!(history.delete_old(now + week).unwrap(), before - 4);
    assert_eq!(count(), 4, "three strangers and the file in use");
    let mut copy = BufferPool::open_in(&fs, Path::new("b.rdb"), 5).unwrap();
    let err = catch_up(&fs, &mut copy).unwrap_err().to_string();
    assert!(err.contains("begins with LSN"), "{err}");
    change(&mut main, &mut rng, &mut live).unwrap();
}

#[test]
fn damage_is_never_applied() {
    let fs = MemFs::new();
    let mut main = new_main(&fs, 5);
    backup(&fs, &mut main, "b.rdb");
    for _ in 0..3 {
        next_change(&mut main);
    }
    let good = state(&mut main);
    let file = fs.list(Path::new("h")).unwrap().remove(0);
    let bytes = fs.read(&file).unwrap();
    let copied = fs.read("b.rdb").unwrap();
    for at in 0..bytes.len() {
        let mut bad = bytes.clone();
        bad[at] ^= 1 << (at % 8);
        fs.write(&file, bad);
        fs.write("b.rdb", copied.clone());
        fs.lose("b.rdb-wal");
        let mut copy = BufferPool::open_in(&fs, Path::new("b.rdb"), 5).unwrap();
        match catch_up(&fs, &mut copy) {
            // The damaged commit and those after it are taken for the unfinished end.
            Ok(commits) => assert!(commits < 3, "byte {at}"),
            Err(e) => assert!(matches!(e, Error::Corrupt(_)), "byte {at}: {e}"),
        }
        assert!(state(&mut copy) != good);
        copy.verify().unwrap();
    }
    // Applied to another state, it does not fit.
    fs.write(&file, bytes);
    fs.write("b.rdb", copied);
    fs.lose("b.rdb-wal");
    let mut copy = BufferPool::open_in(&fs, Path::new("b.rdb"), 5).unwrap();
    let mut reader = reader(&fs, &copy).unwrap();
    let first = reader.next().unwrap().unwrap();
    let second = reader.next().unwrap().unwrap();
    assert!(copy
        .apply(&second)
        .unwrap_err()
        .to_string()
        .contains("cannot follow"));
    copy.apply(&first).unwrap();
    assert!(copy.apply(&first).is_err());
    copy.apply(&second).unwrap();
}

#[test]
fn commits_as_bytes() {
    let fs = MemFs::new();
    let mut main = new_main(&fs, 5);
    let mut all = Vec::new();
    let mut commits = Vec::new();
    for _ in 0..3 {
        let commit = next_commit(&fs, &mut main);
        commit.encode(&mut all);
        commits.push(commit);
    }
    let mut rest = &all[..];
    for commit in &commits {
        let (read, len) = Commit::decode(rest).unwrap().unwrap();
        assert_eq!(read, *commit);
        for cut in 0..len {
            assert_eq!(Commit::decode(&rest[..cut]).unwrap(), None);
        }
        rest = &rest[len..];
    }
    let mut rng = Rng(11);
    for _ in 0..20_000 {
        let mut bad = all.clone();
        for _ in 0..=rng.below(3) {
            let at = rng.below(bad.len() as u64) as usize;
            bad[at] = rng.below(256) as u8;
        }
        if let Ok(Some((commit, _))) = Commit::decode(&bad) {
            assert_eq!(commit, commits[0]);
        }
    }
}

/// The operating system reports a failed sync once and may then say yes, although the data
/// is gone. So one failure must be enough to stop changes and to keep the log.
#[test]
fn a_sync_that_failed_once_is_not_believed_the_next_time() {
    let fs = MemFs::new();
    let mut rng = Rng(3);
    let mut main = new_main(&fs, 5);
    main.set_checkpoint_bytes(u64::MAX);
    let mut live = Vec::new();
    backup(&fs, &mut main, "b.rdb");
    for _ in 0..3 {
        next_change(&mut main);
    }
    fs.fail_one_sync_of(".rdbh");
    main.flush().unwrap();
    assert!(main.log_bytes() > 4096, "the log was emptied");
    let before = state(&mut main);
    for _ in 0..2 {
        main.flush().unwrap();
        assert!(main.log_bytes() > 4096, "the log was emptied");
        let err = change(&mut main, &mut rng, &mut live.clone()).unwrap_err();
        assert!(err.to_string().contains("start RustDB again"), "{err}");
    }
    drop(main);
    fs.crash(Crash::LoseAll);
    let mut main = open(&fs, 5).unwrap();
    assert!(state(&mut main) == before);
    change(&mut main, &mut rng, &mut live).unwrap();
    let mut copy = BufferPool::open_in(&fs, Path::new("b.rdb"), 5).unwrap();
    catch_up(&fs, &mut copy).unwrap();
    assert!(state(&mut copy) == state(&mut main));
}

/// The files of the history, in order.
fn files(fs: &MemFs) -> Vec<std::path::PathBuf> {
    use rustdb_storage::FileSystem;
    let mut files = fs.list(Path::new("h")).unwrap();
    files.sort();
    files
}

#[test]
fn a_commit_missing_in_the_middle_of_a_file_is_noticed() {
    let fs = MemFs::new();
    let mut main = new_main(&fs, 5);
    backup(&fs, &mut main, "b.rdb");
    for _ in 0..3 {
        next_change(&mut main);
    }
    let file = files(&fs).pop().unwrap();
    let mut bytes = fs.read(&file).unwrap();
    let len = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
    let second = 64 + len(64);
    let third = second + len(second);
    bytes.drain(second..third);
    fs.write(&file, bytes);
    let copy = BufferPool::open_in(&fs, Path::new("b.rdb"), 5).unwrap();
    let mut reader = reader(&fs, &copy).unwrap();
    reader.next().unwrap().unwrap();
    let err = reader.next().unwrap_err().to_string();
    assert!(err.contains("out of order"), "{err}");
}

#[test]
fn a_torn_end_is_cut_off_before_the_history_goes_on() {
    let fs = MemFs::new();
    let mut main = new_main(&fs, 5);
    backup(&fs, &mut main, "b.rdb");
    next_change(&mut main);
    main.close().unwrap();
    let file = files(&fs).pop().unwrap();
    let mut bytes = fs.read(&file).unwrap();
    bytes.extend([7; 20_000]); // Longer than what comes in its place.
    fs.write(&file, bytes);
    let mut main = open(&fs, 5).unwrap();
    while files(&fs).len() < 3 {
        next_change(&mut main);
    }
    let mut copy = BufferPool::open_in(&fs, Path::new("b.rdb"), 5).unwrap();
    catch_up(&fs, &mut copy).unwrap();
    assert!(state(&mut copy) == state(&mut main));
}

#[test]
fn only_the_commit_that_follows_is_repeated() {
    let fs = MemFs::new();
    let mut main = new_main(&fs, 5);
    backup(&fs, &mut main, "b.rdb");
    let first = next_commit(&fs, &mut main);
    let mut second = next_commit(&fs, &mut main);
    let refused = |pool: &mut BufferPool, commit: &Commit, why: &str| {
        let before = state(pool);
        let err = pool.apply(commit).unwrap_err().to_string();
        assert!(err.contains(why), "{err}");
        assert!(state(pool) == before);
    };
    let next = main.last_lsn() + 1;
    let mut fits = first.clone();
    (fits.first_lsn, fits.last_lsn) = (next, next + first.pages.len() as u64);
    refused(&mut main, &fits, "only a copy or a backup");

    let mut copy = BufferPool::open_in(&fs, Path::new("b.rdb"), 5).unwrap();
    refused(&mut copy, &second, "cannot follow LSN");
    // One that claims to be the next, but whose pages say otherwise.
    let pages = second.last_lsn - second.first_lsn;
    (second.first_lsn, second.last_lsn) = (first.first_lsn, first.first_lsn + pages);
    refused(&mut copy, &second, "expected");
    // The first commit of another database.
    let elsewhere = MemFs::new();
    let mut other = new_main(&elsewhere, 5);
    assert_eq!(other.last_lsn(), copy.last_lsn());
    let foreign = next_commit(&elsewhere, &mut other);
    refused(&mut copy, &foreign, "belongs to another");
    copy.apply(&first).unwrap();
}

#[test]
fn commits_added_from_the_log_have_times_in_order() {
    let fs = MemFs::new();
    let mut main = new_main(&fs, 5);
    backup(&fs, &mut main, "b.rdb");
    main.set_checkpoint_bytes(u64::MAX);
    next_change(&mut main);
    fs.fill_disk_of(Some(".rdbh"));
    next_change(&mut main);
    drop(main);
    fs.fill_disk_of(None);
    let mut main = open(&fs, 5).unwrap();
    next_change(&mut main);
    let copy = BufferPool::open_in(&fs, Path::new("b.rdb"), 5).unwrap();
    let mut reader = reader(&fs, &copy).unwrap();
    let mut times = Vec::new();
    while let Some(commit) = reader.next().unwrap() {
        times.push(commit.time);
    }
    assert!(times.len() == 3 && times.is_sorted(), "{times:?}");
}
