//! Simulated crashes.
//!
//! The disk manager's test-only fault switch makes every page write fail after N
//! writes, as if the process had stopped there. For each operation we try every
//! stopping point, reopen the file and check that:
//! - the file opens,
//! - `verify` finds no damage (an orphaned free page is allowed),
//! - untouched data is intact,
//! - no page can be handed out twice.
//!
//! This models a *process* crash: writes issued before the crash reach the operating
//! system in order. Power loss or an OS crash can reorder or lose unsynced writes;
//! that needs the write-ahead log (Phase 6) and is not covered here.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use rustdb_common::{Error, Result};

use crate::buffer::BufferPool;
use crate::disk::DiskManager;
use crate::page::{PageId, PageType};
use crate::testutil::TempDir;

type Operation = fn(&mut DiskManager) -> Result<()>;

/// Each operation and the number of page writes it performs.
const OPERATIONS: [(&str, usize, Operation); 4] = [
    ("allocate reusing a free page", 2, |d| {
        d.allocate_page(PageType::Table).map(|_| ())
    }),
    ("allocate reusing, then allocate growing the file", 4, |d| {
        d.allocate_page(PageType::Table)?;
        d.allocate_page(PageType::Table).map(|_| ())
    }),
    ("free a page", 2, |d| d.free_page(PageId(3))),
    ("set the catalog root", 1, |d| {
        d.set_catalog_root(Some(PageId(1)))
    }),
];

/// Pages 1..=3 tagged 11, 12, 13; then page 2 freed. Free list: [2].
fn base_database(dir: &TempDir, name: &str) -> PathBuf {
    let path = dir.file(name);
    let mut disk = DiskManager::create(&path).unwrap();
    for tag in [11u8, 12, 13] {
        let mut page = disk.allocate_page(PageType::Table).unwrap();
        page.content_mut()[0] = tag;
        disk.write_page(&mut page).unwrap();
    }
    disk.free_page(PageId(2)).unwrap();
    disk.sync().unwrap();
    path
}

/// Runs `op` on a fresh base database, stopping after `writes_allowed` page writes.
fn crash_during(
    dir: &TempDir,
    case: &str,
    op: Operation,
    writes_allowed: usize,
    tear: bool,
) -> PathBuf {
    let path = base_database(dir, &format!("{}.rdb", case.replace(' ', "_")));
    let mut disk = DiskManager::open(&path).unwrap();
    disk.inject_fault(writes_allowed, tear);
    let _ = op(&mut disk); // may fail: that is the simulated crash
    path
}

fn assert_safe_after_crash(path: &Path, case: &str) {
    let mut disk =
        DiskManager::open(path).unwrap_or_else(|e| panic!("{case}: file does not open: {e}"));
    disk.verify()
        .unwrap_or_else(|e| panic!("{case}: verify failed: {e}"));

    // Page 1 is never changed by any operation.
    let page1 = disk.read_page(PageId(1)).unwrap();
    assert_eq!(page1.page_type(), PageType::Table, "{case}");
    assert_eq!(page1.content()[0], 11, "{case}: page 1 data lost");
    // Page 3 is either untouched or (if freed) free.
    let page3 = disk.read_page(PageId(3)).unwrap();
    match page3.page_type() {
        PageType::Table => assert_eq!(page3.content()[0], 13, "{case}: page 3 data lost"),
        PageType::Free => {}
        other => panic!("{case}: page 3 has type {other:?}"),
    }

    // No page that is in use may be handed out again.
    let mut in_use: HashSet<PageId> = (1..disk.page_count())
        .map(PageId)
        .filter(|&id| disk.read_page(id).unwrap().page_type() == PageType::Table)
        .collect();
    for _ in 0..6 {
        let id = disk.allocate_page(PageType::Table).unwrap().id();
        assert!(
            in_use.insert(id),
            "{case}: page {id} handed out while in use"
        );
    }
    disk.verify()
        .unwrap_or_else(|e| panic!("{case}: verify failed after allocating: {e}"));
}

#[test]
fn every_stopping_point_of_every_operation_is_safe() {
    let dir = TempDir::new();
    let mut cases = 0;
    for (name, writes, op) in OPERATIONS {
        for n in 0..=writes {
            let case = format!("{name}, stopped after {n} of {writes} writes");
            let path = crash_during(&dir, &case, op, n, false);
            assert_safe_after_crash(&path, &case);
            cases += 1;
        }
    }
    assert_eq!(cases, 13);
}

#[test]
fn interrupted_reuse_leaves_an_orphan_not_a_bad_list() {
    let dir = TempDir::new();
    let (_, _, op) = OPERATIONS[0];
    let path = crash_during(&dir, "reuse", op, 1, false); // header written, page not
    let mut disk = DiskManager::open(&path).unwrap();
    let report = disk.verify().unwrap();
    assert_eq!(report.orphaned_free_pages, vec![PageId(2)]);
    assert_eq!(disk.header().first_free, None);
}

#[test]
fn interrupted_free_leaves_an_orphan() {
    let dir = TempDir::new();
    let (_, _, op) = OPERATIONS[2];
    let path = crash_during(&dir, "free", op, 1, false); // page written, header not
    let mut disk = DiskManager::open(&path).unwrap();
    let report = disk.verify().unwrap();
    assert_eq!(report.orphaned_free_pages, vec![PageId(3)]);
    assert_eq!(disk.header().first_free, Some(PageId(2)));
}

#[test]
fn torn_writes_are_detected_never_misread() {
    // A torn write leaves half a new page and half an old one. It must always be
    // reported as damage, never read as valid data.
    let dir = TempDir::new();
    for (name, writes, op) in OPERATIONS {
        for n in 0..writes {
            let case = format!("{name}, torn write number {}", n + 1);
            let path = crash_during(&dir, &case, op, n, true);
            match DiskManager::open(&path) {
                Err(Error::Corrupt(_)) => {} // header or file length damaged: reported
                Err(e) => panic!("{case}: unexpected error {e}"),
                Ok(mut disk) => {
                    let page1 = disk.read_page(PageId(1)).unwrap();
                    assert_eq!(page1.content()[0], 11, "{case}");
                    for id in 2..disk.page_count() {
                        match disk.read_page(PageId(id)) {
                            Ok(_) | Err(Error::Corrupt(_)) => {}
                            Err(e) => panic!("{case}: page {id}: unexpected error {e}"),
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn header_torn_at_a_sector_boundary_is_complete() {
    // Every header field and the checksum sit in the first 512-byte sector, and the
    // rest of page 0 is always zero. So a write torn at any sector boundary leaves
    // either the whole old header or the whole new one.
    let dir = TempDir::new();
    let (_, _, op) = OPERATIONS[3]; // its only write is the header
    let path = crash_during(&dir, "torn header", op, 0, true);
    let disk = DiskManager::open(&path).unwrap();
    assert_eq!(disk.header().catalog_root, Some(PageId(1)));
}

#[test]
fn header_torn_inside_its_first_sector_makes_the_file_unopenable() {
    // Documented limitation until Phase 6: page 0 has no second copy, so a tear in the
    // middle of the header fields cannot be repaired. It is detected, never misread.
    let dir = TempDir::new();
    let path = base_database(&dir, "torn.rdb");
    let old = std::fs::read(&path).unwrap();
    {
        let mut disk = DiskManager::open(&path).unwrap();
        disk.set_catalog_root(Some(PageId(1))).unwrap();
    }
    let mut mixed = std::fs::read(&path).unwrap();
    mixed[40..rustdb_common::PAGE_SIZE].copy_from_slice(&old[40..rustdb_common::PAGE_SIZE]);
    std::fs::write(&path, &mixed).unwrap();
    let err = DiskManager::open(&path).unwrap_err();
    assert!(
        err.to_string().contains("page 0: checksum mismatch"),
        "{err}"
    );
}

#[test]
fn interrupted_flush_leaves_each_page_old_or_new() {
    for tear in [false, true] {
        for n in 0..=3 {
            let dir = TempDir::new();
            let path = dir.file("flush.rdb");
            let ids: Vec<PageId> = {
                let mut pool = BufferPool::create(&path, 8).unwrap();
                let ids: Vec<_> = (0..3)
                    .map(|_| pool.allocate(PageType::Table).unwrap())
                    .collect();
                for id in &ids {
                    pool.write(*id, |p| p.content_mut()[0] = 1).unwrap();
                }
                pool.close().unwrap();
                ids
            };
            {
                let mut pool = BufferPool::open(&path, 8).unwrap();
                for id in &ids {
                    pool.write(*id, |p| p.content_mut().fill(2)).unwrap();
                }
                pool.disk_mut().inject_fault(n, tear);
                let _ = pool.flush();
                // Dropping the pool retries the flush; the fault keeps failing it.
            }
            let case = format!("flush stopped after {n} writes (tear: {tear})");
            let mut disk = DiskManager::open(&path).unwrap();
            for id in &ids {
                match disk.read_page(*id) {
                    Ok(page) => {
                        let c = page.content();
                        let old = c[0] == 1 && c[1..].iter().all(|&b| b == 0);
                        let new = c.iter().all(|&b| b == 2);
                        assert!(old || new, "{case}: page {id} is a mix of old and new");
                    }
                    Err(Error::Corrupt(_)) if tear => {}
                    Err(e) => panic!("{case}: page {id}: {e}"),
                }
            }
        }
    }
}
