//! Phase 2 acceptance tests: data survives a restart, and damaged files are rejected.

use std::fs::OpenOptions;
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use rustdb_common::{Error, PAGE_SIZE};
use rustdb_storage::{BufferPool, DiskManager, PageId, PageType, PAGE_CONTENT_SIZE};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path =
            std::env::temp_dir().join(format!("rustdb-it-{}-{nanos}-{n}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        TempDir(path)
    }

    fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Overwrites bytes at `offset` in the file, simulating disk damage.
fn damage(path: &Path, offset: u64, bytes: &[u8]) {
    let mut file = OpenOptions::new().write(true).open(path).unwrap();
    file.seek(SeekFrom::Start(offset)).unwrap();
    file.write_all(bytes).unwrap();
}

/// A recognisable content pattern for page `n`.
fn pattern(n: u32) -> Vec<u8> {
    (0..PAGE_CONTENT_SIZE)
        .map(|i| (i as u32).wrapping_mul(31).wrapping_add(n) as u8)
        .collect()
}

/// A small database with `pages` table pages, each filled with `pattern`.
fn build_db(path: &Path, pages: u32) -> Vec<PageId> {
    let mut pool = BufferPool::create(path, 8).unwrap();
    let mut ids = Vec::new();
    for n in 0..pages {
        let id = pool.allocate(PageType::Table).unwrap();
        let data = pattern(n);
        pool.write(id, |p| p.content_mut().copy_from_slice(&data))
            .unwrap();
        ids.push(id);
    }
    pool.close().unwrap();
    ids
}

fn assert_corrupt<T: std::fmt::Debug>(result: Result<T, Error>, expected_text: &str) {
    match result {
        Err(Error::Corrupt(msg)) => assert!(
            msg.contains(expected_text),
            "expected '{expected_text}' in '{msg}'"
        ),
        other => panic!("expected a Corrupt error containing '{expected_text}', got {other:?}"),
    }
}

#[test]
fn data_survives_restart() {
    let dir = TempDir::new();
    let path = dir.file("company.rdb");
    // 200 pages through an 8-page cache, so most pages are evicted and re-read.
    let ids = build_db(&path, 200);

    let mut pool = BufferPool::open(&path, 8).unwrap();
    assert_eq!(pool.page_count(), 201);
    for (n, id) in ids.iter().enumerate() {
        let data = pool.read(*id, |p| p.content().to_vec()).unwrap();
        assert_eq!(data, pattern(n as u32), "page {id} has different content");
    }
    let report = pool.verify().unwrap();
    assert_eq!(report.pages_by_type[&PageType::Table], 200);
}

#[test]
fn updates_survive_restart() {
    let dir = TempDir::new();
    let path = dir.file("a.rdb");
    let ids = build_db(&path, 5);
    {
        let mut pool = BufferPool::open(&path, 2).unwrap();
        pool.write(ids[3], |p| p.content_mut()[..6].copy_from_slice(b"update"))
            .unwrap();
        pool.free(ids[1]).unwrap();
        pool.close().unwrap();
    }
    let mut pool = BufferPool::open(&path, 2).unwrap();
    assert_eq!(
        pool.read(ids[3], |p| p.content()[..6].to_vec()).unwrap(),
        b"update"
    );
    assert_eq!(pool.verify().unwrap().free_list_length, 1);
    assert_eq!(pool.allocate(PageType::Table).unwrap(), ids[1]);
}

#[test]
fn damaged_magic_bytes_are_rejected() {
    let dir = TempDir::new();
    let path = dir.file("a.rdb");
    build_db(&path, 1);
    damage(&path, 24, b"NOTADB");
    // The checksum catches the change before the magic bytes are even compared.
    assert_corrupt(DiskManager::open(&path), "page 0: checksum mismatch");
}

#[test]
fn damaged_data_page_is_rejected_on_read() {
    let dir = TempDir::new();
    let path = dir.file("a.rdb");
    let ids = build_db(&path, 3);
    damage(&path, ids[1].file_offset() + 1000, &[0xFF, 0x00, 0xFF]);

    // The file still opens: only page 1 is damaged.
    let mut pool = BufferPool::open(&path, 4).unwrap();
    assert!(pool.read(ids[0], |_| ()).is_ok());
    assert_corrupt(pool.read(ids[1], |_| ()), "checksum mismatch");
    assert_corrupt(pool.verify(), "page 2: checksum mismatch");
}

#[test]
fn page_written_to_wrong_place_is_rejected() {
    let dir = TempDir::new();
    let path = dir.file("a.rdb");
    let ids = build_db(&path, 3);
    let bytes = std::fs::read(&path).unwrap();
    let start = ids[0].file_offset() as usize;
    damage(
        &path,
        ids[1].file_offset(),
        &bytes[start..start + PAGE_SIZE],
    );

    let mut disk = DiskManager::open(&path).unwrap();
    assert_corrupt(disk.read_page(ids[1]), "says it is page 1");
}

#[test]
fn truncated_file_is_rejected() {
    let dir = TempDir::new();
    let path = dir.file("a.rdb");
    build_db(&path, 3);
    let file = OpenOptions::new().write(true).open(&path).unwrap();
    file.set_len(3 * PAGE_SIZE as u64).unwrap();
    drop(file);
    assert_corrupt(DiskManager::open(&path), "header says 4 pages");
}

#[test]
fn partial_page_is_rejected() {
    let dir = TempDir::new();
    let path = dir.file("a.rdb");
    build_db(&path, 1);
    let file = OpenOptions::new().write(true).open(&path).unwrap();
    file.set_len(2 * PAGE_SIZE as u64 + 100).unwrap();
    drop(file);
    assert_corrupt(DiskManager::open(&path), "not a multiple of the page size");
}

#[test]
fn non_rustdb_files_are_rejected() {
    let dir = TempDir::new();

    let empty = dir.file("empty.rdb");
    std::fs::write(&empty, b"").unwrap();
    assert_corrupt(DiskManager::open(&empty), "smaller than one page");

    let text = dir.file("text.rdb");
    std::fs::write(&text, "hello ".repeat(PAGE_SIZE / 6 + 1)).unwrap();
    assert!(matches!(DiskManager::open(&text), Err(Error::Corrupt(_))));

    let zeros = dir.file("zeros.rdb");
    std::fs::write(&zeros, vec![0u8; PAGE_SIZE]).unwrap();
    assert_corrupt(DiskManager::open(&zeros), "checksum mismatch");
}

#[test]
fn missing_file_is_an_io_error() {
    let dir = TempDir::new();
    assert!(matches!(
        DiskManager::open(dir.file("missing.rdb")),
        Err(Error::Io(_))
    ));
}
