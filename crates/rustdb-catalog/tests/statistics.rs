//! Phase 8 step 2: `ANALYZE` counts what is there, and its records are kept, replaced
//! and removed with their tables, in transactions like everything else
//! (docs/phase8/OPTIMIZER_DESIGN.md §3, §4).

use std::path::Path;

use rustdb_catalog::{histogram_key, Column, DataType, Database, Row, Value};
use rustdb_storage::{Crash, MemFs};

const DB: &str = "stats.rdb";

fn create(fs: &MemFs) -> Database {
    Database::create_in(fs, Path::new(DB), 32).unwrap()
}

fn reopen(fs: &MemFs, db: Database) -> Database {
    db.close().unwrap();
    Database::open_in(fs, Path::new(DB), 32).unwrap()
}

/// `t`: id 0..n stored in order; `place` scattered; `part` 0..4 or NULL; `name`.
fn fill(db: &mut Database, n: i64) {
    let columns = vec![
        Column::new("id", DataType::Integer).primary_key(),
        Column::new("place", DataType::Integer),
        Column::new("part", DataType::Integer),
        Column::new("name", DataType::Text),
    ];
    db.create_table("t", columns).unwrap();
    db.atomic(|db| {
        for id in 0..n {
            let part = if id % 5 == 4 {
                Value::Null
            } else {
                (id % 5).into()
            };
            let row: Row = vec![
                id.into(),
                (id * 7919 % n).into(),
                part,
                format!("name {id:05}").into(),
            ];
            db.insert("t", row)?;
        }
        Ok(())
    })
    .unwrap();
    db.create_index("t_place", "t", &["place"], false).unwrap();
    db.create_index("t_part", "t", &["part", "id"], false)
        .unwrap();
}

#[test]
fn analyze_counts_a_table_and_survives_reopening() {
    let fs = MemFs::new();
    let mut db = create(&fs);
    fill(&mut db, 2000);
    assert_eq!(db.statistics("t").unwrap(), None);
    let report = db.analyze(Some("T")).unwrap();
    assert_eq!((report.tables, report.rows), (1, 2000));

    let s = db.statistics("t").unwrap().unwrap();
    assert_eq!(s.rows, 2000);
    assert_eq!(s.pages, db.table_stats("t").unwrap().pages);
    let column = |c: usize| s.columns[c].clone().unwrap();
    assert_eq!((column(2).nulls, column(2).distinct), (400, 4));
    let ids = column(0);
    assert!((1900..=2000).contains(&ids.distinct), "{}", ids.distinct);
    assert_eq!(ids.bounds[0], histogram_key(&0.into()));
    assert_eq!(ids.bounds[32], histogram_key(&1999.into()));

    let index = |name: &str| s.indexes[&db.index(name).unwrap().id].clone();
    assert_eq!(index("t_pkey").distinct, [2000]);
    assert_eq!(index("t_pkey").page_changes, u64::from(s.pages));
    assert!(index("t_place").page_changes > 1500, "scattered");
    assert_eq!(index("t_part").distinct, [5, 2000]);

    let db = reopen(&fs, db);
    assert_eq!(db.statistics("t").unwrap().unwrap(), s);
}

#[test]
fn an_empty_table_and_every_table() {
    let fs = MemFs::new();
    let mut db = create(&fs);
    assert_eq!(db.analyze(None).unwrap().tables, 0);
    db.create_table("empty", vec![Column::new("x", DataType::Boolean)])
        .unwrap();
    fill(&mut db, 10);
    let report = db.analyze(None).unwrap();
    assert_eq!((report.tables, report.rows), (2, 10));
    let mut db = reopen(&fs, db);
    let s = db.statistics("empty").unwrap().unwrap();
    assert_eq!((s.rows, s.pages), (0, 1));
    assert_eq!(s.columns[0].as_ref().unwrap().distinct, 0);
    assert!(db.analyze(Some("nothing")).is_err());
}

#[test]
fn analyzing_again_replaces_the_records_in_place() {
    let fs = MemFs::new();
    let mut db = create(&fs);
    fill(&mut db, 50);
    db.analyze(None).unwrap();
    let pages = db.header().page_count;
    for n in 0..40i64 {
        db.insert(
            "t",
            vec![(1000 + n).into(), Value::Null, Value::Null, Value::Null],
        )
        .unwrap();
        db.analyze(None).unwrap();
        assert_eq!(db.statistics("t").unwrap().unwrap().rows, 51 + n as u64);
    }
    assert_eq!(db.header().page_count, pages, "the catalog must not grow");
    let mut db = reopen(&fs, db);
    assert_eq!(db.statistics("t").unwrap().unwrap().rows, 90);
    db.check_tables().unwrap();
}

#[test]
fn statistics_go_with_their_index_column_and_table() {
    let fs = MemFs::new();
    let mut db = create(&fs);
    fill(&mut db, 100);
    db.analyze(None).unwrap();
    let place = db.index("t_place").unwrap().id;
    let has = |db: &Database, id: u32| {
        let s = db.statistics("t").unwrap().unwrap();
        s.indexes.contains_key(&id)
    };
    assert!(has(&db, place));
    db.drop_index("t_place").unwrap();
    assert!(!has(&db, place));
    db.add_column("t", Column::new("extra", DataType::Boolean))
        .unwrap();
    db.create_index("t_new", "t", &["extra"], false).unwrap();
    // A new column and a new index have no statistics until the next ANALYZE.
    let mut db = reopen(&fs, db);
    let s = db.statistics("t").unwrap().unwrap();
    assert_eq!(s.columns.len(), 5);
    assert!(s.columns[3].is_some() && s.columns[4].is_none());
    assert!(!has(&db, db.index("t_new").unwrap().id));
    db.analyze(None).unwrap();
    assert!(has(&db, db.index("t_new").unwrap().id));
    // REINDEX keeps them: the rows did not change.
    db.reindex("t").unwrap();
    assert!(has(&db, db.index("t_new").unwrap().id));

    db.drop_table("t").unwrap();
    // The next table gets no leftovers, and the file still opens.
    db.create_table("t", vec![Column::new("x", DataType::Text)])
        .unwrap();
    assert_eq!(db.statistics("t").unwrap(), None);
    let mut db = reopen(&fs, db);
    assert_eq!(db.statistics("t").unwrap(), None);
    db.check_tables().unwrap();
}

#[test]
fn analyze_belongs_to_the_transaction() {
    let fs = MemFs::new();
    let mut db = create(&fs);
    fill(&mut db, 100);
    db.analyze(None).unwrap();
    db.begin().unwrap();
    for id in 0..50i64 {
        let rid = db.find_by_primary_key("t", &id.into()).unwrap().unwrap();
        db.delete("t", rid).unwrap();
    }
    db.analyze(None).unwrap();
    let rows = |db: &Database| db.statistics("t").unwrap().unwrap().rows;
    assert_eq!(rows(&db), 50);
    assert_eq!(db.read_committed(|db| rows(db)), 100);
    assert!(db.read_committed(|db| db.analyze(None)).is_err());
    db.rollback();
    assert_eq!(rows(&db), 100);
    db.analyze(None).unwrap(); // the records are where the catalog says
    db.check_tables().unwrap();

    // Committed statistics survive a crash.
    db.create_index("late", "t", &["name"], false).unwrap();
    db.analyze(None).unwrap();
    std::mem::forget(db);
    fs.crash(Crash::LoseAll);
    let db = Database::open_in(&fs, Path::new(DB), 32).unwrap();
    let late = db.index("late").unwrap().id;
    let s = db.statistics("t").unwrap().unwrap();
    assert_eq!(s.indexes[&late].distinct, [100]);
}
