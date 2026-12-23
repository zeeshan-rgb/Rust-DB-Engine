//! Phase 7 at the `Database` level: a failed call inside a transaction undoes only
//! itself (statement marks), and `read_committed` sees only committed data while a
//! transaction is open (the committed view).

use std::path::Path;

use rustdb_catalog::{Column, DataType, Database, Value};
use rustdb_common::Error;
use rustdb_storage::MemFs;

const DB: &str = "t.rdb";

fn people() -> Vec<Column> {
    vec![
        Column::new("id", DataType::Integer).primary_key(),
        Column::new("name", DataType::Text),
    ]
}

fn row(id: i64, name: &str) -> Vec<Value> {
    vec![Value::Integer(id), Value::Text(name.into())]
}

/// Every row of `table`, sorted, as (id, name).
fn rows(db: &mut Database, table: &str) -> Vec<(i64, String)> {
    let mut scan = db.scan(table).unwrap();
    let mut out = Vec::new();
    while let Some((_, r)) = scan.next(db).unwrap() {
        let (Value::Integer(id), Value::Text(name)) = (&r[0], &r[1]) else {
            panic!("unexpected row {r:?}");
        };
        out.push((*id, name.clone()));
    }
    out.sort();
    out
}

fn names(db: &Database) -> Vec<String> {
    let mut names: Vec<String> = db.tables().iter().map(|t| t.name.clone()).collect();
    names.sort();
    names
}

fn new_db(fs: &MemFs) -> Database {
    let mut db = Database::create_in(fs, Path::new(DB), 8).unwrap();
    db.create_table("people", people()).unwrap();
    db.insert("people", row(1, "ann")).unwrap();
    db
}

#[test]
fn a_failed_call_inside_a_transaction_undoes_only_itself() {
    let fs = MemFs::new();
    let mut db = new_db(&fs);
    db.begin().unwrap();
    db.insert("people", row(2, "bob")).unwrap();
    // A duplicate key: the call fails, bob stays, the transaction stays open.
    let err = db.insert("people", row(1, "again")).unwrap_err();
    assert!(matches!(err, Error::Constraint(_)), "{err}");
    assert!(db.in_transaction());
    assert_eq!(
        rows(&mut db, "people"),
        vec![(1, "ann".into()), (2, "bob".into())]
    );
    // A statement that changes several pages and then fails, half way, through
    // `atomic` (as the SQL executor runs every statement).
    let err = db
        .atomic(|db| {
            for id in 10..200 {
                db.insert("people", row(id, &"x".repeat(100)))?;
            }
            db.create_table("extra", people())?;
            Err::<(), _>(Error::InvalidInput("stopped half way".into()))
        })
        .unwrap_err();
    assert!(err.to_string().contains("stopped half way"));
    assert_eq!(
        rows(&mut db, "people").len(),
        2,
        "no row of the failed statement"
    );
    assert_eq!(
        names(&db),
        vec!["people"],
        "its table is gone from the catalog"
    );
    db.commit().unwrap();
    db.check_tables().unwrap();
    db.close().unwrap();
    let mut db = Database::open_in(&fs, Path::new(DB), 8).unwrap();
    assert_eq!(
        rows(&mut db, "people"),
        vec![(1, "ann".into()), (2, "bob".into())]
    );
    assert_eq!(names(&db), vec!["people"]);
    db.check_tables().unwrap();
}

#[test]
fn a_failed_ddl_call_inside_a_transaction_keeps_earlier_ddl() {
    let fs = MemFs::new();
    let mut db = new_db(&fs);
    db.begin().unwrap();
    db.create_table("a", people()).unwrap();
    assert!(db.create_table("a", people()).is_err(), "exists");
    db.drop_table("people").unwrap();
    assert!(db.drop_table("people").is_err(), "gone");
    assert_eq!(names(&db), vec!["a"]);
    db.rollback();
    assert_eq!(names(&db), vec!["people"]);
    assert_eq!(rows(&mut db, "people"), vec![(1, "ann".into())]);
    db.check_tables().unwrap();
}

#[test]
fn read_committed_sees_only_what_was_committed() {
    let fs = MemFs::new();
    let mut db = new_db(&fs);
    db.begin().unwrap();
    db.insert("people", row(2, "bob")).unwrap();
    db.create_table("secret", people()).unwrap();
    db.insert("secret", row(1, "s")).unwrap();
    db.drop_table("people").unwrap();
    db.create_table("people", people()).unwrap(); // same name, new table
                                                  // Another session's view: the committed table with ann only, no `secret`.
    let (seen, tables) = db.read_committed(|db| (rows(db, "people"), names(db)));
    assert_eq!(seen, vec![(1, "ann".into())]);
    assert_eq!(tables, vec!["people"]);
    // It cannot change anything.
    let err = db.read_committed(|db| db.insert("people", row(3, "c")).unwrap_err());
    assert!(err.to_string().contains("only reading"), "{err}");
    db.read_committed(|db| db.rollback()); // ignored
                                           // The writer is unaffected.
    assert!(db.in_transaction());
    assert_eq!(rows(&mut db, "people"), vec![]);
    assert_eq!(names(&db), vec!["people", "secret"]);
    db.commit().unwrap();
    // Now the committed view is the new state.
    db.begin().unwrap();
    let (seen, tables) = db.read_committed(|db| (rows(db, "people"), names(db)));
    assert_eq!(seen, vec![]);
    assert_eq!(tables, vec!["people", "secret"]);
    db.rollback();
    db.check_tables().unwrap();
}

#[test]
fn read_committed_without_a_transaction_reads_and_refuses_changes() {
    let fs = MemFs::new();
    let mut db = new_db(&fs);
    assert_eq!(
        db.read_committed(|db| rows(db, "people")),
        vec![(1, "ann".into())]
    );
    let err = db.read_committed(|db| db.insert("people", row(2, "bob")).unwrap_err());
    assert!(err.to_string().contains("only reading"), "{err}");
    let err = db.read_committed(|db| db.create_table("x", people()).unwrap_err());
    assert!(err.to_string().contains("only reading"), "{err}");
    // Afterwards changes work again.
    db.insert("people", row(2, "bob")).unwrap();
    assert_eq!(rows(&mut db, "people").len(), 2);
}

#[test]
fn a_statement_stopped_by_the_size_limit_inside_a_transaction_is_undone() {
    let fs = MemFs::new();
    let mut db = new_db(&fs);
    for id in 2..60 {
        db.insert("people", row(id, &"y".repeat(200))).unwrap();
    }
    db.begin().unwrap();
    db.insert("people", row(100, "kept")).unwrap();
    db.set_max_transaction_pages(4);
    // Deleting every row touches more pages than the limit allows.
    let err = db
        .atomic(|db| {
            for id in 2..60 {
                if let Some(rid) = db.find_by_primary_key("people", &Value::Integer(id))? {
                    db.delete("people", rid)?;
                }
            }
            Ok(())
        })
        .unwrap_err();
    assert!(err.to_string().contains("more than 4 pages"), "{err}");
    assert!(db.in_transaction(), "the transaction stays open");
    db.set_max_transaction_pages(16_384);
    db.commit().unwrap();
    db.close().unwrap();
    let mut db = Database::open_in(&fs, Path::new(DB), 8).unwrap();
    let seen = rows(&mut db, "people");
    assert_eq!(seen.len(), 60, "59 old rows and the kept one");
    assert!(seen.contains(&(100, "kept".into())));
    db.check_tables().unwrap();
}

#[test]
fn update_rows_moves_keys_but_refuses_a_key_held_by_another_row() {
    let fs = MemFs::new();
    let mut db = new_db(&fs);
    db.insert("people", row(2, "bob")).unwrap();
    db.insert("people", row(3, "cy")).unwrap();
    let id = |db: &mut Database, n| {
        db.find_by_primary_key("people", &Value::Integer(n))
            .unwrap()
            .unwrap()
    };
    let (one, two) = (id(&mut db, 1), id(&mut db, 2));
    // A swap works.
    db.update_rows("people", vec![(one, row(2, "ann")), (two, row(1, "bob"))])
        .unwrap();
    let swapped = vec![(1, "bob".into()), (2, "ann".into()), (3, "cy".into())];
    assert_eq!(rows(&mut db, "people"), swapped);
    // Refused, changing nothing: a key of a row outside the update, one key for two
    // rows, and one row given twice.
    for (change, constraint) in [
        (vec![(one, row(9, "ann")), (two, row(3, "bob"))], true),
        (vec![(one, row(7, "ann")), (two, row(7, "bob"))], true),
        (vec![(one, row(8, "ann")), (one, row(9, "ann"))], false),
    ] {
        let err = db.update_rows("people", change).unwrap_err();
        assert_eq!(matches!(err, Error::Constraint(_)), constraint, "{err}");
        assert_eq!(rows(&mut db, "people"), swapped);
    }
    db.check_tables().unwrap();
}
