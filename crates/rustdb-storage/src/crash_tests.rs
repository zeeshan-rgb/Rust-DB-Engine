//! Crash tests for the storage engine (Phase 6 design note §10).
//!
//! A scripted workload of transactions runs on the simulated disk ([`MemFs`]). The test
//! first counts the write and sync steps it makes, then runs it again once for every
//! step, with the disk failing from that step on, followed by a power loss that keeps
//! all, none or a random part of the writes the disk had not yet made durable. After
//! every crash the database must open, pass `verify`, and hold exactly the state after
//! some number of committed transactions: never a part of one, and never fewer than
//! those whose commit had returned.

use std::collections::BTreeMap;
use std::path::Path;

use crate::buffer::BufferPool;
use crate::fs::{Crash, MemFs};
use crate::page::{PageId, PageType};

const DB: &str = "crash.rdb";

/// The pages and their first content byte: what a reader can see.
type State = BTreeMap<PageId, u8>;

/// One transaction of the workload. Tags are content bytes, so every page shows which
/// transaction wrote it last.
enum Op {
    Allocate(u8),
    Write(u32, u8),
    Free(u32),
    Root(u32),
}

fn workload() -> Vec<Vec<Op>> {
    use Op::*;
    vec![
        vec![Allocate(1), Allocate(2), Root(1)],
        vec![Write(1, 3), Write(2, 4), Allocate(5)],
        vec![Free(2), Write(3, 6)],
        vec![Allocate(7), Write(1, 8)],             // reuses page 2
        (0..6).map(|n| Allocate(10 + n)).collect(), // grows the file a lot
        vec![Free(4), Free(5), Write(1, 9)],
        vec![Allocate(20), Allocate(21), Allocate(22), Write(3, 23)],
    ]
}

/// Runs one transaction; returns the state it leads to.
fn apply(pool: &mut BufferPool, ops: &[Op]) -> rustdb_common::Result<()> {
    pool.begin()?;
    for op in ops {
        match *op {
            Op::Allocate(tag) => {
                let id = pool.allocate(PageType::Table)?;
                pool.write(id, |p| p.content_mut()[0] = tag)?;
            }
            Op::Write(id, tag) => pool.write(PageId(id), |p| p.content_mut()[0] = tag)?,
            Op::Free(id) => pool.free(PageId(id))?,
            Op::Root(id) => pool.set_catalog_root(Some(PageId(id)))?,
        }
    }
    pool.commit()
}

/// What a reader sees: every non-free page's tag, plus the catalog root and page count.
fn snapshot(pool: &mut BufferPool) -> (State, Option<PageId>, u32) {
    let mut state = State::new();
    for n in 1..pool.page_count() {
        if let Ok(tag) = pool.read(PageId(n), |p| p.content()[0]) {
            state.insert(PageId(n), tag);
        }
    }
    (state, pool.catalog_root(), pool.page_count())
}

/// The state after each prefix of the workload, found by running it with no crash.
fn expected_states(capacity: usize) -> Vec<(State, Option<PageId>, u32)> {
    let fs = MemFs::new();
    let mut pool = BufferPool::create_in(&fs, Path::new(DB), capacity).unwrap();
    let mut states = vec![snapshot(&mut pool)];
    for txn in workload() {
        apply(&mut pool, &txn).unwrap();
        states.push(snapshot(&mut pool));
    }
    states
}

/// Runs the workload, closing at the end; returns how many commits returned Ok
/// before the first error.
fn run(fs: &MemFs, capacity: usize, checkpoint_bytes: u64) -> usize {
    let Ok(mut pool) = BufferPool::create_in(fs, Path::new(DB), capacity) else {
        return usize::MAX; // the file itself was never created completely
    };
    pool.set_checkpoint_bytes(checkpoint_bytes);
    let mut committed = 0;
    for txn in workload() {
        if apply(&mut pool, &txn).is_err() {
            std::mem::forget(pool);
            return committed;
        }
        committed += 1;
    }
    let _ = pool.close();
    committed
}

/// The database keeps working after recovery: a commit made right after it (before
/// anything else checkpoints) survives the next crash, and then the whole file passes
/// `verify`. The commit must get LSNs above every page's, also when the crash left an
/// empty log that starts at an older LSN.
fn a_commit_after_recovery_survives(
    fs: &MemFs,
    mut pool: BufferPool,
    capacity: usize,
    context: &str,
) {
    let id = pool.allocate(PageType::Table).unwrap();
    pool.write(id, |p| p.content_mut()[0] = 99).unwrap();
    pool.die();
    fs.crash(Crash::LoseAll);
    let mut last = BufferPool::open_in(fs, Path::new(DB), capacity)
        .unwrap_or_else(|e| panic!("{context}: open after the next crash: {e}"));
    assert_eq!(
        last.read(id, |p| p.content()[0]).ok(),
        Some(99),
        "{context}: the commit after recovery was lost"
    );
    last.verify()
        .unwrap_or_else(|e| panic!("{context}: verify after the next crash: {e}"));
}

fn crash_at_every_step(capacity: usize, checkpoint_bytes: u64) {
    let states = expected_states(capacity);
    let total = {
        let fs = MemFs::new();
        assert_eq!(run(&fs, capacity, checkpoint_bytes), workload().len());
        fs.steps()
    };
    assert!(total > 20, "the workload makes only {total} steps");
    let mut checked = 0;
    for step in 0..total {
        for (n, crash) in [
            Crash::KeepAll,
            Crash::LoseAll,
            Crash::LoseFirst,
            Crash::Random(step * 7 + 1),
        ]
        .into_iter()
        .enumerate()
        {
            let fs = MemFs::new();
            fs.fail_after(step);
            let committed = run(&fs, capacity, checkpoint_bytes);
            fs.crash(crash);
            if committed == usize::MAX {
                continue; // crashed while creating the file: nothing to open
            }
            let context = format!("step {step} of {total}, crash kind {n}");
            // No `verify` yet: it checkpoints, which would repair what the next
            // commit must cope with (see `a_commit_after_recovery_survives`).
            let mut pool = BufferPool::open_in(&fs, Path::new(DB), capacity)
                .unwrap_or_else(|e| panic!("{context}: open failed: {e}"));
            let seen = snapshot(&mut pool);
            let at = states
                .iter()
                .position(|s| *s == seen)
                .unwrap_or_else(|| panic!("{context}: state matches no transaction: {seen:?}"));
            assert!(
                at >= committed,
                "{context}: {committed} commits returned but only {at} survived"
            );
            // Recovery is repeatable: a second crash right after changes nothing.
            std::mem::forget(pool);
            fs.crash(Crash::LoseAll);
            let mut again = BufferPool::open_in(&fs, Path::new(DB), capacity).unwrap();
            assert_eq!(snapshot(&mut again), seen, "{context}: second recovery");
            a_commit_after_recovery_survives(&fs, again, capacity, &context);
            checked += 1;
        }
    }
    assert!(
        checked > 4 * (total as usize - 10),
        "only {checked} crashes checked"
    );
}

#[test]
fn crash_at_every_step_with_a_large_cache() {
    crash_at_every_step(64, crate::CHECKPOINT_LOG_BYTES);
}

#[test]
fn crash_at_every_step_with_evictions_and_frequent_checkpoints() {
    // One cached page: committed pages reach the data file between commits. A tiny
    // checkpoint limit: the log is emptied after almost every commit.
    crash_at_every_step(1, 10_000);
}

#[test]
fn a_torn_log_tail_is_ignored() {
    let fs = MemFs::new();
    let mut pool = BufferPool::create_in(&fs, Path::new(DB), 8).unwrap();
    apply(&mut pool, &workload()[0]).unwrap();
    let log = crate::wal::wal_path(Path::new(DB));
    let good = fs.read(&log).unwrap().len();
    apply(&mut pool, &workload()[1]).unwrap();
    std::mem::forget(pool);
    fs.crash(Crash::KeepAll);
    // Cut the second transaction's records part way through.
    let mut bytes = fs.read(&log).unwrap();
    bytes.truncate(good + 5000);
    fs.write(&log, bytes);
    let mut pool = BufferPool::open_in(&fs, Path::new(DB), 8).unwrap();
    assert_eq!(pool.log_report().transactions, 1);
    assert_eq!(pool.log_report().ignored_bytes, 5000);
    assert_eq!(snapshot(&mut pool), expected_states(8)[1]);
}

/// A copy of a simulated disk's two files, as last synced.
fn copy_disk(fs: &MemFs) -> MemFs {
    let copy = MemFs::new();
    let log = crate::wal::wal_path(Path::new(DB));
    for path in [Path::new(DB), log.as_path()] {
        copy.write(path, fs.read(path).unwrap());
    }
    copy
}

#[test]
fn a_crash_during_recovery_or_its_checkpoint_loses_nothing() {
    for capacity in [64, 1] {
        let expected = expected_states(capacity).pop().unwrap();
        // Every transaction committed, then the process died: all of it is only in
        // the log.
        let base = MemFs::new();
        let mut pool = BufferPool::create_in(&base, Path::new(DB), capacity).unwrap();
        for txn in workload() {
            apply(&mut pool, &txn).unwrap();
        }
        pool.die();
        base.crash(Crash::LoseAll);

        let steps = {
            let fs = copy_disk(&base);
            let before = fs.steps();
            drop(BufferPool::open_in(&fs, Path::new(DB), capacity).unwrap());
            fs.steps() - before
        };
        assert!(steps > 5, "recovery made only {steps} steps");
        for step in 0..steps {
            for crash in [
                Crash::KeepAll,
                Crash::LoseAll,
                Crash::LoseFirst,
                Crash::Random(step + 3),
            ] {
                let fs = copy_disk(&base);
                fs.fail_after(step);
                if let Ok(pool) = BufferPool::open_in(&fs, Path::new(DB), capacity) {
                    pool.die();
                }
                fs.crash(crash);
                let context = format!("cache {capacity}, crash at recovery step {step}");
                let mut pool = BufferPool::open_in(&fs, Path::new(DB), capacity)
                    .unwrap_or_else(|e| panic!("{context}: {e}"));
                assert_eq!(snapshot(&mut pool), expected, "{context}");
                a_commit_after_recovery_survives(&fs, pool, capacity, &context);
            }
        }
    }
}
