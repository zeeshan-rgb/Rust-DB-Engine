//! Phase 3 acceptance tests: tables and rows survive a restart, row ids stay valid,
//! updates and deletes persist, and dropping a table frees its pages.

use std::collections::hash_map::Entry;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use rustdb_catalog::{Column, DataType, Database, Row, RowId, Value};
use rustdb_common::Error;
use rustdb_storage::PageType;

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "rustdb-catalog-it-{}-{nanos}-{n}",
            std::process::id()
        ));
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

/// Small deterministic random number generator (xorshift64*), so failures repeat.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn users() -> Vec<Column> {
    vec![
        Column::new("id", DataType::Integer).primary_key(),
        Column::new("name", DataType::Text).not_null(),
        Column::new("active", DataType::Boolean),
        Column::new("score", DataType::Integer),
    ]
}

fn user_row(i: i64) -> Row {
    vec![
        Value::Integer(i),
        Value::Text(format!("user-{i}-{}", "ÃƒÂ©".repeat((i % 7) as usize))),
        if i % 5 == 0 {
            Value::Null
        } else {
            Value::Boolean(i % 2 == 0)
        },
        if i % 3 == 0 {
            Value::Null
        } else {
            Value::Integer(i * -1_000_003)
        },
    ]
}

fn all_rows(db: &mut Database, table: &str) -> HashMap<RowId, Row> {
    let mut scan = db.scan(table).unwrap();
    let mut out = HashMap::new();
    while let Some((rid, row)) = scan.next(db).unwrap() {
        assert!(out.insert(rid, row).is_none(), "scan returned {rid} twice");
    }
    out
}

const TABLES: [&str; 3] = ["users", "staff", "guests"];
const ROWS: i64 = 5_000;

#[test]
fn three_tables_of_five_thousand_rows_survive_a_restart() {
    let dir = TempDir::new();
    let path = dir.file("company.rdb");
    let mut expected: HashMap<&str, HashMap<RowId, Row>> = HashMap::new();
    {
        // A small cache, so pages are evicted and re-read many times.
        let mut db = Database::create_with_cache(&path, 8).unwrap();
        for table in TABLES {
            db.create_table(table, users()).unwrap();
        }
        // Interleave the tables so their pages are mixed in the file.
        for i in 0..ROWS {
            for (t, table) in TABLES.iter().enumerate() {
                let row = user_row(i * 10 + t as i64);
                let rid = db.insert(table, row.clone()).unwrap();
                expected.entry(table).or_default().insert(rid, row);
            }
        }
        db.close().unwrap();
    }

    let mut db = Database::open_with_cache(&path, 8).unwrap();
    let names: Vec<_> = db.tables().iter().map(|t| t.name.clone()).collect();
    assert_eq!(names, vec!["guests", "staff", "users"]);
    assert_eq!(db.table("STAFF").unwrap().columns, users());
    for table in TABLES {
        let rows = &expected[table];
        assert_eq!(rows.len(), ROWS as usize);
        for (rid, row) in rows {
            assert_eq!(
                db.get(table, *rid).unwrap().as_ref(),
                Some(row),
                "{table} {rid}"
            );
        }
        assert_eq!(&all_rows(&mut db, table), rows, "{table} scan");
    }
    let report = db.verify().unwrap();
    assert!(report.pages_by_type[&PageType::Table] > 3 * 10);
    assert!(report.orphaned_free_pages.is_empty());
}

#[test]
fn updates_and_deletes_survive_a_restart() {
    let dir = TempDir::new();
    let path = dir.file("a.rdb");
    let mut expected = HashMap::new();
    {
        let mut db = Database::create_with_cache(&path, 8).unwrap();
        db.create_table("users", users()).unwrap();
        for i in 0..2_000 {
            let row = user_row(i);
            expected.insert(db.insert("users", row.clone()).unwrap(), row);
        }
        let mut rids: Vec<RowId> = expected.keys().copied().collect();
        rids.sort_by_key(|r| (r.page.0, r.slot));
        let mut moved = 0;
        for (n, rid) in rids.into_iter().enumerate() {
            match n % 4 {
                // Delete.
                0 => {
                    assert!(db.delete("users", rid).unwrap());
                    expected.remove(&rid);
                }
                // Shrink in place (new keys stay unique: 10,000 and up).
                1 => {
                    let row = vec![
                        Value::Integer(10_000 + n as i64),
                        "x".into(),
                        Value::Null,
                        Value::Null,
                    ];
                    let new = db.update("users", rid, row.clone()).unwrap().unwrap();
                    assert_eq!(new, rid, "a smaller row stays where it is");
                    expected.insert(rid, row);
                }
                // Grow, often too much for the page, so the row moves (decision D2).
                2 => {
                    let row = vec![
                        Value::Integer(10_000 + n as i64),
                        Value::Text("y".repeat(600)),
                        Value::Boolean(true),
                        Value::Integer(1),
                    ];
                    let new = db.update("users", rid, row.clone()).unwrap().unwrap();
                    if new != rid {
                        moved += 1;
                        assert_eq!(db.get("users", rid).unwrap(), None, "old copy gone");
                    }
                    expected.remove(&rid);
                    assert!(expected.insert(new, row).is_none(), "{new} already in use");
                }
                _ => {}
            }
        }
        assert!(moved > 0, "some rows had to move");
        db.close().unwrap();
    }
    let mut db = Database::open_with_cache(&path, 8).unwrap();
    assert_eq!(all_rows(&mut db, "users"), expected);
    // Missing rows read as None, and deleting them again reports false.
    let first = *expected.keys().min_by_key(|r| (r.page.0, r.slot)).unwrap();
    let gone = RowId {
        page: first.page,
        slot: 4_000,
        generation: 1,
    };
    assert_eq!(db.get("users", gone).unwrap(), None);
    assert!(!db.delete("users", gone).unwrap());
    assert_eq!(db.update("users", gone, user_row(1)).unwrap(), None);
}

#[test]
fn dropping_a_table_frees_its_pages_and_keeps_the_others() {
    let dir = TempDir::new();
    let path = dir.file("a.rdb");
    let kept: HashMap<RowId, Row>;
    {
        let mut db = Database::create_with_cache(&path, 8).unwrap();
        db.create_table("keep", users()).unwrap();
        db.create_table("drop_me", users()).unwrap();
        let mut rows = HashMap::new();
        for i in 0..1_500 {
            rows.insert(db.insert("keep", user_row(i)).unwrap(), user_row(i));
            db.insert("drop_me", user_row(i)).unwrap();
        }
        kept = rows;
        let before = db.verify().unwrap();
        db.drop_table("drop_me").unwrap();
        let after = db.verify().unwrap();
        let freed = after.free_list_length - before.free_list_length;
        assert!(freed > 10, "freed {freed} pages");
        // The table's pages and the pages of its PRIMARY KEY index.
        let count =
            |r: &rustdb_storage::StorageReport, t| r.pages_by_type.get(&t).copied().unwrap_or(0);
        let freed_table = count(&before, PageType::Table) - count(&after, PageType::Table);
        let freed_index = count(&before, PageType::Index) - count(&after, PageType::Index);
        assert!(freed_index > 0, "the index pages were not freed");
        assert_eq!(freed_table + freed_index, freed);
        assert!(db.table("drop_me").is_err());
        db.close().unwrap();
    }
    let mut db = Database::open_with_cache(&path, 8).unwrap();
    assert!(db.table("drop_me").is_err());
    assert_eq!(all_rows(&mut db, "keep"), kept);
    let pages_before = db.verify().unwrap().page_count;
    // A new table reuses the freed pages instead of growing the file.
    db.create_table("again", users()).unwrap();
    for i in 0..1_000 {
        db.insert("again", user_row(i)).unwrap();
    }
    assert_eq!(db.verify().unwrap().page_count, pages_before);
}

/// Random operations checked against a simple in-memory model, with restarts.
#[test]
fn random_operations_match_a_model() {
    for seed in [1u64, 7, 42, 2026] {
        let dir = TempDir::new();
        let path = dir.file("model.rdb");
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let mut model: HashMap<String, HashMap<RowId, Row>> = HashMap::new();
        // Row ids of rows that were deleted or moved: they must find nothing, ever.
        let mut dead: HashMap<String, Vec<RowId>> = HashMap::new();
        let mut db = Database::create_with_cache(&path, 4).unwrap();

        for step in 0..4_000u32 {
            let tables: Vec<String> = {
                let mut t: Vec<_> = model.keys().cloned().collect();
                t.sort();
                t
            };
            let roll = rng.below(100);
            if tables.is_empty() || roll < 2 {
                let name = format!("t{}", rng.below(5));
                match model.entry(name) {
                    Entry::Occupied(e) => assert!(db.create_table(e.key(), users()).is_err()),
                    Entry::Vacant(e) => {
                        db.create_table(e.key(), users()).unwrap();
                        e.insert(HashMap::new());
                    }
                }
                continue;
            }
            let table = &tables[rng.below(tables.len() as u64) as usize];
            let live: Vec<RowId> = {
                let mut r: Vec<_> = model[table].keys().copied().collect();
                r.sort_by_key(|r| (r.page.0, r.slot));
                r
            };
            let pick = |rng: &mut Rng| live[rng.below(live.len() as u64) as usize];
            let text_len = if rng.below(10) == 0 {
                1_500
            } else {
                rng.below(80)
            } as usize;
            let row = vec![
                Value::Integer(rng.next() as i64),
                Value::Text("t".repeat(text_len)),
                if rng.below(3) == 0 {
                    Value::Null
                } else {
                    Value::Boolean(rng.below(2) == 0)
                },
                Value::Integer(step as i64),
            ];
            match roll {
                2..=3 => {
                    db.drop_table(table).unwrap();
                    model.remove(table);
                    dead.remove(table);
                }
                4..=49 => {
                    let rid = db.insert(table, row.clone()).unwrap();
                    let rows = model.get_mut(table).unwrap();
                    assert!(rows.insert(rid, row).is_none(), "seed {seed}: {rid} reused");
                }
                50..=69 if !live.is_empty() => {
                    let rid = pick(&mut rng);
                    let new = db.update(table, rid, row.clone()).unwrap().unwrap();
                    let rows = model.get_mut(table).unwrap();
                    rows.remove(&rid);
                    assert!(rows.insert(new, row).is_none(), "seed {seed}: {new} reused");
                    if new != rid {
                        dead.entry(table.clone()).or_default().push(rid);
                    }
                }
                70..=84 if !live.is_empty() => {
                    let rid = pick(&mut rng);
                    assert!(db.delete(table, rid).unwrap());
                    model.get_mut(table).unwrap().remove(&rid);
                    dead.entry(table.clone()).or_default().push(rid);
                }
                85..=88 if !live.is_empty() => {
                    // A second row with an existing primary key is refused.
                    let existing = model[table][&pick(&mut rng)][0].clone();
                    let mut dup = row.clone();
                    dup[0] = existing;
                    let err = db.insert(table, dup).unwrap_err();
                    assert!(matches!(err, Error::Constraint(_)), "{err}");
                    assert!(err.to_string().contains("duplicate PRIMARY KEY"), "{err}");
                }
                89..=97 if !live.is_empty() => {
                    if let Some(old) = dead.get(table).and_then(|d| d.last()) {
                        assert_eq!(
                            db.get(table, *old).unwrap(),
                            None,
                            "seed {seed}: stale {old}"
                        );
                    }
                    let rid = pick(&mut rng);
                    assert_eq!(
                        db.get(table, rid).unwrap().as_ref(),
                        Some(&model[table][&rid])
                    );
                }
                _ => {
                    db.close().unwrap();
                    db = Database::open_with_cache(&path, 4).unwrap();
                }
            }
        }

        db.close().unwrap();
        let mut db = Database::open_with_cache(&path, 4).unwrap();
        let mut names: Vec<_> = model.keys().cloned().collect();
        names.sort();
        let found: Vec<_> = db.tables().iter().map(|t| t.name.clone()).collect();
        assert_eq!(found, names, "seed {seed}");
        for (table, rows) in &model {
            assert_eq!(&all_rows(&mut db, table), rows, "seed {seed} table {table}");
        }
        for (table, rids) in &dead {
            for rid in rids {
                assert_eq!(
                    db.get(table, *rid).unwrap(),
                    None,
                    "seed {seed}: stale {rid}"
                );
            }
        }
        let report = db.verify().unwrap();
        assert!(report.orphaned_free_pages.is_empty(), "seed {seed}");
        let tables = db.check_tables().unwrap();
        let total: usize = model.values().map(HashMap::len).sum();
        assert_eq!(tables.rows, total as u64, "seed {seed}");
        assert_eq!(tables.unreachable_pages, 0, "seed {seed}");
    }
}
