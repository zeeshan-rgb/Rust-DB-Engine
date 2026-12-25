//! Phase 5 step 2: indexes kept by the Database, the format upgrade, and the index
//! rules (docs/phase5/INDEX_DESIGN.md §3, §7, §8).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use rustdb_catalog::{encode_key, Column, DataType, Database, KeyBound, Row, RowId, Value};
use rustdb_common::{Error, FORMAT_VERSION};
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
            "rustdb-index-it-{}-{nanos}-{n}",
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

/// Small deterministic generator (xorshift).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn fixture(dir: &TempDir) -> PathBuf {
    let path = dir.file("old.rdb");
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/format1.rdb");
    std::fs::copy(src, &path).unwrap();
    path
}

fn all_rows(db: &mut Database, table: &str) -> BTreeMap<RowId, Row> {
    let mut scan = db.scan(table).unwrap();
    let mut out = BTreeMap::new();
    while let Some((rid, row)) = scan.next(db).unwrap() {
        out.insert(rid, row);
    }
    out
}

fn index_rows(db: &mut Database, index: &str, lower: KeyBound, upper: KeyBound) -> Vec<Row> {
    let mut scan = db.index_scan(index, lower, upper).unwrap();
    let mut out = Vec::new();
    while let Some((_, row)) = scan.next(db).unwrap() {
        out.push(row);
    }
    out
}

fn key(values: &[Value]) -> Vec<u8> {
    encode_key(values)
}

// ---- the format upgrade ----

#[test]
fn a_format_1_file_is_refused_without_being_changed() {
    let dir = TempDir::new();
    let path = fixture(&dir);
    let before = std::fs::read(&path).unwrap();
    let Err(err) = Database::open(&path) else {
        panic!("a format 1 file was opened");
    };
    assert!(matches!(err, Error::InvalidInput(_)), "{err}");
    let text = err.to_string();
    assert!(text.contains("uses file format 1"), "{text}");
    assert!(text.contains("rustdb upgrade"), "{text}");
    assert_eq!(
        std::fs::read(&path).unwrap(),
        before,
        "the file was changed"
    );
}

#[test]
fn upgrade_builds_primary_key_indexes_and_keeps_every_row() {
    let dir = TempDir::new();
    let path = fixture(&dir);
    let report = Database::upgrade(&path).unwrap();
    assert_eq!(
        (report.from_version, report.to_version),
        (1, FORMAT_VERSION)
    );
    assert!(rustdb_storage::wal_path(&path).exists());
    assert_eq!(report.indexes_built, 3);
    assert_eq!(report.rows_indexed, 189 + 380 + 5);

    let mut db = Database::open(&path).unwrap();
    assert_eq!(db.format_version(), FORMAT_VERSION);
    let names: Vec<&str> = db.indexes().iter().map(|i| i.name.as_str()).collect();
    assert_eq!(names, ["customers_pkey", "orders_pkey", "tags_pkey"]);
    let check = db.check_tables().unwrap();
    assert_eq!((check.tables, check.rows), (4, 604));
    assert_eq!((check.indexes, check.index_entries), (3, 574));
    assert_eq!(check.unreachable_pages, 0);

    // Every row is found through its key, and keys of deleted rows are not.
    for table in ["customers", "orders"] {
        let rows = all_rows(&mut db, table);
        for (rid, row) in &rows {
            assert_eq!(db.find_by_primary_key(table, &row[0]).unwrap(), Some(*rid));
        }
    }
    assert_eq!(
        db.find_by_primary_key("customers", &17.into()).unwrap(),
        None
    );
    assert_eq!(db.find_by_primary_key("orders", &390.into()).unwrap(), None);
    assert!(db
        .find_by_primary_key("tags", &"green".into())
        .unwrap()
        .is_some());
    assert!(db
        .find_by_primary_key("tags", &"".into())
        .unwrap()
        .is_some());
    assert!(db
        .find_by_primary_key("tags", &"rust".into())
        .unwrap()
        .is_none());
    // A value of another type, or NULL, finds nothing.
    assert!(db.find_by_primary_key("tags", &1.into()).unwrap().is_none());
    assert!(db
        .find_by_primary_key("tags", &Value::Null)
        .unwrap()
        .is_none());
    // The PK index scans in key order.
    let ids: Vec<Value> = index_rows(
        &mut db,
        "orders_pkey",
        KeyBound::Unbounded,
        KeyBound::Unbounded,
    )
    .into_iter()
    .map(|r| r[0].clone())
    .collect();
    let expected: Vec<Value> = (1..=380).map(Value::Integer).collect();
    assert_eq!(ids, expected);
    // The upgraded file takes writes like a new one.
    assert!(db
        .insert("orders", vec![5.into(), 1.into(), 1.into()])
        .is_err());
    db.insert("orders", vec![500.into(), 1.into(), 1.into()])
        .unwrap();
    db.close().unwrap();
    assert!(Database::upgrade(&path)
        .unwrap_err()
        .to_string()
        .contains("nothing to upgrade"));
}

#[test]
fn a_damaged_format_1_file_is_not_upgraded() {
    let dir = TempDir::new();
    let path = fixture(&dir);
    // A damaged byte in the last table page: the check before the upgrade finds it.
    let mut bytes = std::fs::read(&path).unwrap();
    let page_size = rustdb_common::PAGE_SIZE;
    let pages = bytes.len() / page_size;
    let last = (pages - 1) * page_size;
    bytes[last + 100] ^= 0xFF;
    std::fs::write(&path, &bytes).unwrap();
    assert!(Database::upgrade(&path).is_err());
    let after = std::fs::read(&path).unwrap();
    let version = u32::from_le_bytes([after[32], after[33], after[34], after[35]]);
    assert_eq!(version, 1, "a failed upgrade must leave the old version");
}

fn fixture_2(dir: &TempDir) -> PathBuf {
    let path = dir.file("old2.rdb");
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/format2.rdb");
    std::fs::copy(src, &path).unwrap();
    path
}

#[test]
fn a_format_2_file_is_refused_then_upgraded_with_its_indexes() {
    let dir = TempDir::new();
    let path = fixture_2(&dir);
    let wal = rustdb_storage::wal_path(&path);
    let before = std::fs::read(&path).unwrap();
    let err = Database::open(&path)
        .err()
        .expect("a format 2 file was opened");
    assert!(err.to_string().contains("uses file format 2"), "{err}");
    assert_eq!(
        std::fs::read(&path).unwrap(),
        before,
        "the file was changed"
    );
    assert!(!wal.exists(), "a log was created for a refused file");

    // Read-only, it opens as it is and nothing is written.
    let mut db = Database::open_read_only(&path).unwrap();
    assert_eq!(db.format_version(), 2);
    assert_eq!(db.check_tables().unwrap().rows, 604);
    drop(db);
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert!(!wal.exists());

    let report = Database::upgrade(&path).unwrap();
    assert_eq!(
        (report.from_version, report.to_version),
        (2, FORMAT_VERSION)
    );
    assert_eq!(
        report.indexes_built, 0,
        "format 2 has its PRIMARY KEY indexes"
    );
    assert!(wal.exists(), "the upgrade creates the log");

    let mut db = Database::open(&path).unwrap();
    assert_eq!(db.format_version(), FORMAT_VERSION);
    assert_ne!(db.header().database_id, 0);
    let check = db.check_tables().unwrap();
    assert_eq!((check.tables, check.rows), (4, 604));
    assert_eq!((check.indexes, check.index_entries), (5, 1143));
    assert_eq!(check.unreachable_pages, 0);
    assert_eq!(db.verify().unwrap().free_list_length, 2);
    assert!(db.index("orders_customer").is_ok());
    assert!(db.index("customers_name").unwrap().unique);
    // It takes writes, which reuse the freed pages, and they survive a reopen.
    db.create_table("fresh", vec![Column::new("x", DataType::Integer)])
        .unwrap();
    db.insert("fresh", vec![1.into()]).unwrap();
    db.close().unwrap();
    let mut db = Database::open(&path).unwrap();
    assert_eq!(all_rows(&mut db, "fresh").len(), 1);
    db.check_tables().unwrap();
}

/// The fixture's last two changes are only in its log.
#[test]
fn a_format_3_file_is_refused_then_upgraded_with_its_log() {
    let dir = TempDir::new();
    let path = dir.file("old3.rdb");
    let wal = rustdb_storage::wal_path(&path);
    let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data");
    std::fs::copy(data.join("format3.rdb"), &path).unwrap();
    std::fs::copy(data.join("format3.rdb-wal"), &wal).unwrap();
    let before = (std::fs::read(&path).unwrap(), std::fs::read(&wal).unwrap());
    let err = Database::open(&path)
        .err()
        .expect("a format 3 file was opened");
    assert!(err.to_string().contains("uses file format 3"), "{err}");
    let mut db = Database::open_read_only(&path).unwrap();
    assert_eq!(db.format_version(), 3);
    assert_eq!(db.check_tables().unwrap().rows, 605);
    drop(db);
    let after = (std::fs::read(&path).unwrap(), std::fs::read(&wal).unwrap());
    assert!(before == after, "the file or its log was changed");

    let report = Database::upgrade(&path).unwrap();
    assert_eq!(
        (report.from_version, report.to_version),
        (3, FORMAT_VERSION)
    );
    assert_eq!((report.indexes_built, report.rows_indexed), (0, 0));
    let err = Database::upgrade(&path).unwrap_err();
    assert!(err.to_string().contains("nothing to upgrade"), "{err}");

    let mut db = Database::open(&path).unwrap();
    assert_eq!(db.format_version(), FORMAT_VERSION);
    let check = db.check_tables().unwrap();
    assert_eq!((check.tables, check.rows), (4, 605));
    let notes = all_rows(&mut db, "notes");
    assert!(notes
        .values()
        .any(|r| r[0] == Value::from("only in the log")));
    let rid = db.find_by_primary_key("customers", &50.into()).unwrap();
    let row = db.get("customers", rid.unwrap()).unwrap().unwrap();
    assert_eq!(row[2], Value::from("log town"));
    assert_eq!(db.statistics("customers").unwrap(), None);
    db.analyze(None).unwrap();
    db.close().unwrap();
    let db = Database::open(&path).unwrap();
    assert_eq!(db.statistics("orders").unwrap().unwrap().rows, 380);
}

// ---- upkeep on insert, update and delete ----

fn people() -> Vec<Column> {
    vec![
        Column::new("id", DataType::Integer).primary_key(),
        Column::new("email", DataType::Text),
        Column::new("team", DataType::Integer),
        Column::new("note", DataType::Text),
    ]
}

/// Random writes against a model, with restarts, a small cache and rows that grow
/// enough to move: after each round every index must equal its model.
#[test]
fn indexes_follow_random_writes_and_restarts() {
    for seed in [3_u64, 77, 1_234] {
        let dir = TempDir::new();
        let path = dir.file("a.rdb");
        let mut rng = Rng(seed * 0x9E37_79B9 + 1);
        let mut model: BTreeMap<i64, Row> = BTreeMap::new();
        let mut rids: BTreeMap<i64, RowId> = BTreeMap::new();
        let mut db = Database::create_with_cache(&path, 8).unwrap();
        db.create_table("people", people()).unwrap();
        db.create_index("people_email", "people", &["email"], true)
            .unwrap();
        db.create_index("people_team", "people", &["team", "id"], false)
            .unwrap();
        for round in 0..6 {
            for _ in 0..400 {
                let id = rng.below(300) as i64;
                let email = match rng.below(5) {
                    0 => Value::Null,
                    _ => Value::Text(format!("u{}@x", rng.below(400))),
                };
                let team = Value::Integer(rng.below(7) as i64);
                let note = Value::Text("n".repeat(rng.below(900) as usize));
                let row: Row = vec![id.into(), email.clone(), team, note];
                let taken =
                    !email.is_null() && model.iter().any(|(k, r)| *k != id && r[1] == email);
                match (rng.below(3), rids.get(&id).copied()) {
                    (0, Some(rid)) => {
                        assert!(db.delete("people", rid).unwrap());
                        model.remove(&id);
                        rids.remove(&id);
                    }
                    (_, Some(rid)) => {
                        let result = db.update("people", rid, row.clone());
                        if taken {
                            let err = result.unwrap_err();
                            assert!(err.to_string().contains("people_email"), "{err}");
                        } else {
                            rids.insert(id, result.unwrap().unwrap());
                            model.insert(id, row);
                        }
                    }
                    (_, None) => {
                        let result = db.insert("people", row.clone());
                        if taken {
                            assert!(matches!(result, Err(Error::Constraint(_))));
                        } else {
                            rids.insert(id, result.unwrap());
                            model.insert(id, row);
                        }
                    }
                }
            }
            if round % 2 == 1 {
                db.close().unwrap();
                db = Database::open_with_cache(&path, 8).unwrap();
            }
            let check = db.check_tables().unwrap();
            assert_eq!(check.index_entries, 3 * model.len() as u64, "seed {seed}");
            assert_eq!(check.unreachable_pages, 0);
            // PK index: keys in order.
            let by_pk: Vec<Row> = index_rows(
                &mut db,
                "people_pkey",
                KeyBound::Unbounded,
                KeyBound::Unbounded,
            );
            assert_eq!(by_pk, model.values().cloned().collect::<Vec<_>>());
            // Unique email index: NULLs first, then emails in order.
            let mut by_email: Vec<(Value, i64)> = model
                .values()
                .map(|r| (r[1].clone(), r[0].as_integer()))
                .collect();
            by_email.sort_by(|a, b| {
                key(std::slice::from_ref(&a.0))
                    .cmp(&key(std::slice::from_ref(&b.0)))
                    .then(rids[&a.1].cmp(&rids[&b.1]))
            });
            let got: Vec<(Value, i64)> = index_rows(
                &mut db,
                "people_email",
                KeyBound::Unbounded,
                KeyBound::Unbounded,
            )
            .into_iter()
            .map(|r| (r[1].clone(), r[0].as_integer()))
            .collect();
            assert_eq!(got, by_email, "seed {seed}");
            // Two-column index, range on the first column only: team 2 to 4.
            let got: Vec<i64> = index_rows(
                &mut db,
                "people_team",
                KeyBound::Included(key(&[2.into()])),
                KeyBound::Excluded(key(&[5.into()])),
            )
            .into_iter()
            .map(|r| r[0].as_integer())
            .collect();
            let mut expected: Vec<(i64, i64)> = model
                .values()
                .map(|r| (r[2].as_integer(), r[0].as_integer()))
                .filter(|(t, _)| (2..5).contains(t))
                .collect();
            expected.sort();
            let expected: Vec<i64> = expected.into_iter().map(|(_, id)| id).collect();
            assert_eq!(got, expected, "seed {seed}");
            for (id, rid) in &rids {
                assert_eq!(
                    db.find_by_primary_key("people", &(*id).into()).unwrap(),
                    Some(*rid)
                );
            }
        }
        db.close().unwrap();
    }
}

trait AsInteger {
    fn as_integer(&self) -> i64;
}

impl AsInteger for Value {
    fn as_integer(&self) -> i64 {
        match self {
            Value::Integer(i) => *i,
            other => panic!("not an integer: {other:?}"),
        }
    }
}

// ---- unique rules ----

#[test]
fn unique_indexes_refuse_duplicates_but_allow_many_nulls() {
    let dir = TempDir::new();
    let mut db = Database::create(dir.file("a.rdb")).unwrap();
    db.create_table("people", people()).unwrap();
    db.create_index("by_email", "people", &["email"], true)
        .unwrap();
    db.create_index("by_pair", "people", &["team", "email"], true)
        .unwrap();
    let ada = db
        .insert(
            "people",
            vec![1.into(), "ada@x".into(), 1.into(), "".into()],
        )
        .unwrap();
    // Duplicate primary key: the Phase 3 message.
    let err = db
        .insert("people", vec![1.into(), "b@x".into(), 2.into(), "".into()])
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        format!(
            "constraint violated: duplicate PRIMARY KEY people.id = 1: row {ada} already has it"
        )
    );
    // Duplicate key in a unique index.
    let err = db
        .insert(
            "people",
            vec![2.into(), "ada@x".into(), 2.into(), "".into()],
        )
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        format!(
            "constraint violated: duplicate key in unique index by_email: email = 'ada@x': \
             row {ada} already has it"
        )
    );
    // Many NULLs, in one column and in a two-column key.
    for id in 2..6 {
        db.insert("people", vec![id.into(), Value::Null, 1.into(), "".into()])
            .unwrap();
    }
    // Updating a row to its own key is not a duplicate.
    let ada = db
        .update(
            "people",
            ada,
            vec![1.into(), "ada@x".into(), 1.into(), "changed".into()],
        )
        .unwrap()
        .unwrap();
    // An update to another row's key is refused, and the row is unchanged.
    let bob = db
        .insert(
            "people",
            vec![7.into(), "bob@x".into(), 3.into(), "".into()],
        )
        .unwrap();
    let err = db
        .update(
            "people",
            bob,
            vec![7.into(), "ada@x".into(), 3.into(), "".into()],
        )
        .unwrap_err();
    assert!(err.to_string().contains("by_email"), "{err}");
    let err = db
        .update(
            "people",
            bob,
            vec![1.into(), "bob@x".into(), 3.into(), "".into()],
        )
        .unwrap_err();
    assert!(err.to_string().contains("PRIMARY KEY"), "{err}");
    assert_eq!(db.get("people", bob).unwrap().unwrap()[1], "bob@x".into());
    // Two-column key message.
    db.insert("people", vec![8.into(), "c@x".into(), 9.into(), "".into()])
        .unwrap();
    db.drop_index("by_email").unwrap();
    let err = db
        .insert("people", vec![9.into(), "c@x".into(), 9.into(), "".into()])
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("duplicate key in unique index by_pair: (team, email) = (9, 'c@x')"),
        "{err}"
    );
    // After a delete, the key is free again.
    assert!(db.delete("people", ada).unwrap());
    db.insert(
        "people",
        vec![1.into(), "ada@x".into(), 1.into(), "".into()],
    )
    .unwrap();
    db.check_tables().unwrap();
}

#[test]
fn a_unique_index_over_duplicate_rows_is_refused_and_leaves_nothing() {
    let dir = TempDir::new();
    let mut db = Database::create(dir.file("a.rdb")).unwrap();
    db.create_table("people", people()).unwrap();
    for id in 0..500 {
        let email = if id == 250 {
            "dup".to_string()
        } else {
            format!("e{id}")
        };
        db.insert(
            "people",
            vec![id.into(), email.into(), Value::Null, "".into()],
        )
        .unwrap();
    }
    db.insert(
        "people",
        vec![999.into(), "dup".into(), Value::Null, "".into()],
    )
    .unwrap();
    let before = db.verify().unwrap();
    let err = db
        .create_index("by_email", "people", &["email"], true)
        .unwrap_err();
    assert!(matches!(err, Error::Constraint(_)), "{err}");
    assert!(err.to_string().contains("email = 'dup'"), "{err}");
    assert!(db.index("by_email").is_err());
    let after = db.verify().unwrap();
    assert_eq!(
        after.pages_by_type.get(&PageType::Index),
        before.pages_by_type.get(&PageType::Index)
    );
    // Many NULLs do not stop a unique index.
    db.create_index("by_team", "people", &["team"], true)
        .unwrap();
    // A non-unique index over the duplicates is fine.
    db.create_index("by_email", "people", &["email"], false)
        .unwrap();
    let check = db.check_tables().unwrap();
    assert_eq!(check.index_entries, 3 * 501);
}

// ---- definitions ----

#[test]
fn index_definitions_are_checked() {
    let dir = TempDir::new();
    let mut db = Database::create(dir.file("a.rdb")).unwrap();
    db.create_table("people", people()).unwrap();
    db.create_table("plain", vec![Column::new("x", DataType::Integer)])
        .unwrap();
    assert!(
        db.index("plain_pkey").is_err(),
        "no PRIMARY KEY, no PK index"
    );
    let bad = |db: &mut Database, name: &str, table: &str, cols: &[&str]| {
        db.create_index(name, table, cols, false)
            .unwrap_err()
            .to_string()
    };
    assert!(bad(&mut db, "i", "people", &["nope"]).contains("no column named nope"));
    assert!(bad(&mut db, "i", "nope", &["id"]).contains("nope"));
    assert!(bad(&mut db, "i", "people", &[]).contains("1 to 16"));
    assert!(bad(&mut db, "i", "people", &["id", "ID"]).contains("listed twice"));
    assert!(bad(&mut db, "9i", "people", &["id"]).contains("invalid index name"));
    assert!(bad(&mut db, "people_pkey", "people", &["id"]).contains("already exists"));
    db.create_index("By_Team", "people", &["TEAM"], false)
        .unwrap();
    assert_eq!(db.index("by_team").unwrap().columns, [2]);
    assert!(bad(&mut db, "BY_TEAM", "people", &["id"]).contains("already exists"));
    // The PK index is dropped only with its table.
    let err = db.drop_index("people_pkey").unwrap_err().to_string();
    assert!(err.contains("dropped with the table"), "{err}");
    assert!(db.drop_index("nope").is_err());
    // A table whose PK index name is taken is refused, and not created.
    db.create_index("shop_pkey", "plain", &["x"], false)
        .unwrap();
    let err = db
        .create_table(
            "shop",
            vec![Column::new("id", DataType::Integer).primary_key()],
        )
        .unwrap_err()
        .to_string();
    assert!(err.contains("shop_pkey"), "{err}");
    assert!(db.table("shop").is_err());
    // Without a PRIMARY KEY the name does not matter.
    db.create_table("shop", vec![Column::new("id", DataType::Integer)])
        .unwrap();
    // Dropping a table drops its indexes and frees their pages.
    let before = db.verify().unwrap();
    db.drop_table("people").unwrap();
    assert!(db.index("by_team").is_err() && db.index("people_pkey").is_err());
    let after = db.verify().unwrap();
    assert_eq!(
        after
            .pages_by_type
            .get(&PageType::Index)
            .copied()
            .unwrap_or(0)
            + 2,
        before.pages_by_type[&PageType::Index]
    );
    // A new table may reuse the names.
    db.create_table("people", people()).unwrap();
    db.create_index("by_team", "people", &["team"], false)
        .unwrap();
    db.check_tables().unwrap();
}

#[test]
fn indexes_and_their_ids_survive_a_restart() {
    let dir = TempDir::new();
    let path = dir.file("a.rdb");
    {
        let mut db = Database::create(&path).unwrap();
        db.create_table("people", people()).unwrap();
        db.create_index("by_pair", "people", &["team", "email"], true)
            .unwrap();
        db.insert("people", vec![1.into(), "a".into(), 1.into(), "".into()])
            .unwrap();
        db.close().unwrap();
    }
    let mut db = Database::open(&path).unwrap();
    let pair = db.index("by_pair").unwrap().clone();
    assert!(pair.unique && !pair.primary);
    assert_eq!(pair.columns, [2, 1]);
    // A new table gets an id no index has.
    let id = db
        .create_table("other", vec![Column::new("x", DataType::Integer)])
        .unwrap();
    assert!(db.indexes().iter().all(|i| i.id != id), "ids are shared");
    assert!(db
        .insert("people", vec![2.into(), "a".into(), 1.into(), "".into()])
        .is_err());
    db.check_tables().unwrap();
}

#[test]
fn keys_over_the_size_limit_are_refused() {
    let dir = TempDir::new();
    let mut db = Database::create(dir.file("a.rdb")).unwrap();
    db.create_table("people", people()).unwrap();
    db.create_index("by_note", "people", &["note"], false)
        .unwrap();
    // An encoded text key is the text plus 3 bytes: 987 bytes of text fit.
    db.insert(
        "people",
        vec![1.into(), Value::Null, Value::Null, "a".repeat(987).into()],
    )
    .unwrap();
    let err = db
        .insert(
            "people",
            vec![2.into(), Value::Null, Value::Null, "a".repeat(988).into()],
        )
        .unwrap_err();
    assert!(err.to_string().contains("by_note"), "{err}");
    assert!(db
        .find_by_primary_key("people", &2.into())
        .unwrap()
        .is_none());
    // An index cannot be built over a row whose key is too long.
    db.drop_index("by_note").unwrap();
    db.insert(
        "people",
        vec![3.into(), Value::Null, Value::Null, "b".repeat(2000).into()],
    )
    .unwrap();
    let err = db
        .create_index("by_note", "people", &["note"], false)
        .unwrap_err();
    assert!(
        err.to_string().contains("cannot create index by_note"),
        "{err}"
    );
    assert!(db.index("by_note").is_err());
    db.check_tables().unwrap();
}

#[test]
fn reindex_rebuilds_every_index_and_keeps_the_pages_balanced() {
    let dir = TempDir::new();
    let mut db = Database::create_with_cache(dir.file("a.rdb"), 8).unwrap();
    db.create_table("people", people()).unwrap();
    db.create_index("by_email", "people", &["email"], true)
        .unwrap();
    let mut rids = Vec::new();
    for id in 0..2_000 {
        rids.push(
            db.insert(
                "people",
                vec![id.into(), format!("e{id}").into(), Value::Null, "".into()],
            )
            .unwrap(),
        );
    }
    for rid in rids.iter().step_by(3) {
        db.delete("people", *rid).unwrap();
    }
    let before = db.verify().unwrap();
    db.reindex("people").unwrap();
    let after = db.verify().unwrap();
    // Built trees are packed: fewer index pages, the rest freed.
    let count = |r: &rustdb_storage::StorageReport| r.pages_by_type[&PageType::Index];
    assert!(
        count(&after) < count(&before),
        "{} -> {}",
        count(&before),
        count(&after)
    );
    // The new trees are built before the old ones are freed, so the first REINDEX
    // grows the file; the next one reuses the freed pages.
    db.reindex("people").unwrap();
    assert_eq!(db.verify().unwrap().page_count, after.page_count);
    let check = db.check_tables().unwrap();
    assert_eq!(check.unreachable_pages, 0);
    assert_eq!(check.index_entries, 2 * (2_000 - 667));
    let set: BTreeSet<i64> = index_rows(
        &mut db,
        "by_email",
        KeyBound::Unbounded,
        KeyBound::Unbounded,
    )
    .iter()
    .map(|r| r[0].as_integer())
    .collect();
    assert_eq!(set.len(), 2_000 - 667);
    assert!(db.reindex("nope").is_err());
}

/// The fixture has statistics, and its last change only in its log.
#[test]
fn a_format_4_file_is_refused_then_upgraded_with_its_log() {
    let dir = TempDir::new();
    let path = dir.file("old4.rdb");
    let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data");
    std::fs::copy(data.join("format4.rdb"), &path).unwrap();
    std::fs::copy(
        data.join("format4.rdb-wal"),
        rustdb_storage::wal_path(&path),
    )
    .unwrap();
    let err = Database::open(&path)
        .err()
        .expect("a format 4 file was opened");
    assert!(err.to_string().contains("uses file format 4"), "{err}");
    let mut db = Database::open_read_only(&path).unwrap();
    assert_eq!(db.check_tables().unwrap().rows, 161);
    drop(db);

    let report = Database::upgrade(&path).unwrap();
    assert_eq!(
        (report.from_version, report.to_version),
        (4, FORMAT_VERSION)
    );
    let mut db = Database::open(&path).unwrap();
    let check = db.check_tables().unwrap();
    assert_eq!((check.tables, check.rows), (2, 161));
    let rid = db.find_by_primary_key("customers", &41.into()).unwrap();
    let row = db.get("customers", rid.unwrap()).unwrap().unwrap();
    assert_eq!(row[1], Value::from("only in the log"));
    assert_eq!(db.statistics("orders").unwrap().unwrap().rows, 120);
    assert_eq!(db.users().count(), 0);
    db.create_user("root", "a hash", true).unwrap();
    db.close().unwrap();
    assert_eq!(Database::open(&path).unwrap().users().count(), 1);
}
