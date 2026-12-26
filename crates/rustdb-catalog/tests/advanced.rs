//! Phase 13 in the catalog: the new column types, full-text indexes, and the records of
//! views, triggers and functions (docs/phase13/ADVANCED_DESIGN.md).

use std::path::{Path, PathBuf};

use rustdb_catalog::words::{terms, words};
use rustdb_catalog::{
    Column, DataType, Database, DefinitionKind, Rights, Row, Value, MAX_DIMENSION,
};
use rustdb_common::{Error, FORMAT_VERSION};

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> TempDir {
        let dir =
            std::env::temp_dir().join(format!("rustdb-advanced-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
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

fn articles(path: &Path) -> Database {
    let mut db = Database::create(path).unwrap();
    let columns = vec![
        Column::new("id", DataType::Integer).primary_key(),
        Column::new("body", DataType::Text),
        Column::new("price", DataType::Real),
        Column::new("facts", DataType::Json),
        Column::new("place", DataType::Vector(3)),
    ];
    db.create_table("articles", columns).unwrap();
    db
}

fn article(id: i64, body: &str) -> Row {
    vec![
        id.into(),
        body.into(),
        (id as f64 / 4.0).into(),
        Value::json(&format!("{{\"id\": {id}}}")).unwrap(),
        Value::vector(vec![id as f32, 0.5, -1.0]).unwrap(),
    ]
}

/// The ids found by a word, sorted.
fn find(db: &mut Database, query: &str) -> Vec<i64> {
    let mut scan = db.word_scan("body_words", &terms(query)[0]).unwrap();
    let mut ids = Vec::new();
    while let Some((_, row)) = scan.next(db).unwrap() {
        match row[0] {
            Value::Integer(id) => ids.push(id),
            _ => unreachable!(),
        }
    }
    ids.sort_unstable();
    ids
}

#[test]
fn new_types_are_kept_and_wrong_ones_refused() {
    let dir = TempDir::new("types");
    let path = dir.file("t.rdb");
    let mut db = articles(&path);
    let rid = db.insert("articles", article(3, "x")).unwrap();
    let wrong = |db: &mut Database, at: usize, value: Value, why: &str| {
        let mut row = article(9, "x");
        row[at] = value;
        let err = db.insert("articles", row).unwrap_err().to_string();
        assert!(err.contains(why), "{err}");
    };
    wrong(&mut db, 2, 1.into(), "is REAL, but");
    wrong(&mut db, 2, Value::Real(f64::NAN), "not a proper REAL");
    wrong(&mut db, 3, "{}".into(), "is JSON, but");
    wrong(&mut db, 3, Value::Json("{ }".into()), "not a proper JSON");
    wrong(
        &mut db,
        4,
        Value::vector(vec![1.0; 2]).unwrap(),
        "is VECTOR(3), but",
    );
    wrong(
        &mut db,
        4,
        Value::Vector(vec![1.0, f32::NAN, 0.0]),
        "not a proper VECTOR(3)",
    );
    for (column, why) in [
        (
            Column::new("a", DataType::Json).primary_key(),
            "cannot be a PRIMARY KEY",
        ),
        (
            Column::new("a", DataType::Vector(2)).primary_key(),
            "cannot be a PRIMARY KEY",
        ),
        (Column::new("a", DataType::Vector(0)), "1 to 1000 numbers"),
        (
            Column::new("a", DataType::Vector(MAX_DIMENSION + 1)),
            "1 to 1000 numbers",
        ),
    ] {
        let err = db
            .create_table("no", vec![column.clone()])
            .unwrap_err()
            .to_string();
        assert!(err.contains(why), "{err}");
    }
    let err = db.add_column("articles", Column::new("a", DataType::Vector(1001)));
    assert!(err.is_err());
    db.create_index("by_price", "articles", &["price"], false)
        .unwrap();
    for column in ["facts", "place"] {
        let err = db
            .create_index("no", "articles", &[column], false)
            .unwrap_err();
        assert!(err.to_string().contains("has no order"), "{err}");
    }
    db.analyze(None).unwrap();
    db.close().unwrap();
    let mut db = Database::open(&path).unwrap();
    assert_eq!(db.get("articles", rid).unwrap().unwrap(), article(3, "x"));
    assert_eq!(db.statistics("articles").unwrap().unwrap().rows, 1);
    assert_eq!(
        db.table("articles").unwrap().columns[4].data_type,
        DataType::Vector(3)
    );
    db.check_tables().unwrap();
}

/// The widest vector fits in a row, together with a key.
#[test]
fn the_widest_vector_fits() {
    let dir = TempDir::new("wide");
    let mut db = Database::create(dir.file("t.rdb")).unwrap();
    let columns = vec![
        Column::new("id", DataType::Integer).primary_key(),
        Column::new("v", DataType::Vector(MAX_DIMENSION)),
    ];
    db.create_table("t", columns).unwrap();
    let row = vec![1.into(), Value::vector(vec![0.25; 1000]).unwrap()];
    let rid = db.insert("t", row.clone()).unwrap();
    assert_eq!(db.get("t", rid).unwrap().unwrap(), row);
}

#[test]
fn values_are_made_from_texts_and_shown_as_sql() {
    let vector = Value::vector_from_text(" [1, 2.5, -3e-7, 0.1] ").unwrap();
    assert_eq!(vector.to_string(), "'[1,2.5,-3e-7,0.1]'");
    assert_eq!(Value::from(1.0).to_string(), "1.0");
    assert_eq!(Value::from(1e300).to_string(), "1e300");
    let json = Value::json("{\"it\" : \"it's\"}").unwrap();
    assert_eq!(json.to_string(), "'{\"it\":\"it''s\"}'");
    for text in ["1", "[]", "[1, null]", "[1", "[1e39]", "{}"] {
        assert!(Value::vector_from_text(text).is_err(), "{text}");
    }
    let to = |value: Value, t| value.stored_as(t).map_err(|e| e.to_string());
    assert_eq!(to(3.into(), DataType::Real), Ok(3.0.into()));
    assert_eq!(
        to("[3]".into(), DataType::Json),
        Value::json("[3]").map_err(|_| String::new())
    );
    assert_eq!(
        to("[3]".into(), DataType::Vector(1)),
        Ok(Value::Vector(vec![3.0]))
    );
    assert_eq!(to(Value::Null, DataType::Vector(1)), Ok(Value::Null));
    assert!(to("[3]".into(), DataType::Vector(2))
        .unwrap_err()
        .contains("VECTOR(2) was expected"));
    assert!(to(1.5.into(), DataType::Integer).is_err());
    assert!(to(1.into(), DataType::Text).is_err());
    assert!(Value::real(f64::INFINITY).is_err());
}

/// Compares the index with a search through all rows, after every kind of change.
#[test]
fn a_full_text_index_follows_every_change() {
    let dir = TempDir::new("words");
    let path = dir.file("t.rdb");
    let mut db = articles(&path);
    let vocabulary = ["red", "reed", "Blue", "green", "GREEN", "x1", "grass"];
    let text = |seed: i64| -> String {
        let pick = |i: i64| vocabulary[((seed * 7 + i * i * 3) % 7) as usize];
        (0..seed % 5).map(pick).collect::<Vec<_>>().join(", ")
    };
    let mut rids = Vec::new();
    for id in 0..60 {
        rids.push(db.insert("articles", article(id, &text(id))).unwrap());
    }
    db.create_fulltext_index("body_words", "articles", "body")
        .unwrap();
    let check = |db: &mut Database| {
        db.check_tables().unwrap();
        let mut scan = db.scan("articles").unwrap();
        let mut rows = Vec::new();
        while let Some((_, row)) = scan.next(db).unwrap() {
            rows.push(row);
        }
        for query in ["red", "re*", "green", "g*", "blue", "none", "x1", "gree"] {
            let term = &terms(query)[0];
            let has = |row: &&Row| matches!(&row[1], Value::Text(body) if words(body).any(|w| term.finds(&w)));
            let ids = rows.iter().filter(has).map(|row| match row[0] {
                Value::Integer(id) => id,
                _ => unreachable!(),
            });
            let mut expected: Vec<i64> = ids.collect();
            expected.sort_unstable();
            assert_eq!(find(db, query), expected, "{query}");
        }
    };
    check(&mut db);
    assert!(!find(&mut db, "re*").is_empty());
    // One by one: a new text, the same text, no text; long enough to move the row.
    for (i, body) in [(3, "red grass"), (4, "x1"), (5, "")] {
        rids[i] = db
            .update("articles", rids[i], article(i as i64, body))
            .unwrap()
            .unwrap();
    }
    let long = format!("green {}", "w ".repeat(1_700));
    rids[6] = db
        .update("articles", rids[6], article(6, &long))
        .unwrap()
        .unwrap();
    let mut null = article(7, "");
    null[1] = Value::Null;
    rids[7] = db.update("articles", rids[7], null).unwrap().unwrap();
    check(&mut db);
    // Many at once, some of them moving.
    let changes = (10..40).map(|i| {
        let body = format!("{} {}", text(i + 1), "pad ".repeat(200));
        (rids[i as usize], article(i, &body))
    });
    let moved = db.update_rows("articles", changes.collect()).unwrap();
    for (i, rid) in moved.into_iter().enumerate() {
        rids[10 + i] = rid.unwrap();
    }
    check(&mut db);
    for i in (0..60).step_by(3) {
        assert!(db.delete("articles", rids[i]).unwrap());
    }
    check(&mut db);
    db.analyze(None).unwrap();
    db.reindex("articles").unwrap();
    check(&mut db);
    db.close().unwrap();
    Database::compact(&path).unwrap();
    let mut db = Database::open(&path).unwrap();
    check(&mut db);
    assert!(db.index("body_words").unwrap().fulltext);
    let err = db
        .create_fulltext_index("no", "articles", "price")
        .unwrap_err();
    assert!(err.to_string().contains("needs a TEXT column"), "{err}");
    db.drop_index("body_words").unwrap();
    db.check_tables().unwrap();
}

#[test]
fn definitions_are_kept_share_names_with_tables_and_go_with_them() {
    let dir = TempDir::new("definitions");
    let path = dir.file("t.rdb");
    let mut db = articles(&path);
    use DefinitionKind::{Function, Trigger, View};
    db.create_definition(View, "Cheap", None, "CREATE VIEW cheap AS ...")
        .unwrap();
    db.create_definition(Trigger, "log", Some("articles"), "CREATE TRIGGER ...")
        .unwrap();
    db.create_definition(Function, "cheap", None, "CREATE FUNCTION ...")
        .unwrap();
    db.create_definition(View, "gone", None, "CREATE VIEW gone AS ...")
        .unwrap();
    let refused = |result: rustdb_common::Result<()>, why: &str| {
        let err = result.unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)), "{err}");
        assert!(err.to_string().contains(why), "{err}");
    };
    refused(
        db.create_definition(View, "CHEAP", None, "x"),
        "view cheap already exists",
    );
    refused(
        db.create_definition(View, "articles", None, "x"),
        "a table articles already",
    );
    refused(
        db.create_definition(Trigger, "t", Some("cheap"), "x"),
        "no table named cheap",
    );
    refused(
        db.create_definition(Function, "f", None, &"x".repeat(5_000)),
        "bytes long",
    );
    let columns = vec![Column::new("a", DataType::Integer)];
    refused(
        db.create_table("cheap", columns).map(|_| ()),
        "a view cheap already exists",
    );
    refused(db.drop_definition(View, "nothing"), "no view named nothing");

    db.create_user("root", "h", true).unwrap();
    db.create_user("ann", "h", false).unwrap();
    db.grant(Rights::SELECT, "cheap", "ann").unwrap();
    db.grant(Rights::SELECT, "gone", "ann").unwrap();
    refused(
        db.grant(Rights::INSERT, "cheap", "ann"),
        "only SELECT can be granted",
    );
    db.drop_definition(View, "gone").unwrap();
    db.close().unwrap();

    let mut db = Database::open(&path).unwrap();
    let ann = db.user("ann").unwrap().id;
    let view = db.view("CHEAP").unwrap().clone();
    assert_eq!(
        (view.name.as_str(), view.sql.as_str()),
        ("cheap", "CREATE VIEW cheap AS ...")
    );
    assert_eq!(db.rights(ann, view.id), Rights::SELECT);
    assert!(db.view("gone").is_none());
    let names = |db: &Database, kind| -> Vec<String> {
        let all = db.definitions().of_kind(kind);
        all.map(|d| d.name.clone()).collect()
    };
    assert_eq!(names(&db, Trigger), ["log"]);
    // Undone with the transaction that made it.
    db.begin().unwrap();
    db.create_definition(Function, "temporary", None, "x")
        .unwrap();
    db.rollback();
    assert_eq!(names(&db, Function), ["cheap"]);
    // Ids are not given twice, also after opening the file again.
    let id = db
        .create_table("other", vec![Column::new("a", DataType::Integer)])
        .unwrap();
    assert!(id > view.id);
    db.close().unwrap();
    Database::compact(&path).unwrap();
    let mut db = Database::open(&path).unwrap();
    assert_eq!(names(&db, View), ["cheap"]);
    let view = db.view("cheap").unwrap().id;
    let ann = db.user("ann").unwrap().id;
    assert_eq!(db.rights(ann, view), Rights::SELECT);
    db.drop_table("articles").unwrap();
    assert!(names(&db, Trigger).is_empty());
    db.close().unwrap();
    let mut db = Database::open(&path).unwrap();
    assert!(names(&db, Trigger).is_empty());
    db.check_tables().unwrap();
}

/// Made by the program of Phase 12: users, rights, statistics and an index.
#[test]
fn a_format_5_file_is_refused_then_upgraded() {
    let dir = TempDir::new("format5");
    let path = dir.file("old5.rdb");
    let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data");
    std::fs::copy(data.join("format5.rdb"), &path).unwrap();
    std::fs::copy(
        data.join("format5.rdb-wal"),
        rustdb_storage::wal_path(&path),
    )
    .unwrap();
    let err = Database::open(&path)
        .err()
        .expect("a format 5 file was opened");
    assert!(err.to_string().contains("uses file format 5"), "{err}");
    let report = Database::upgrade(&path).unwrap();
    assert_eq!(
        (report.from_version, report.to_version),
        (5, FORMAT_VERSION)
    );
    let mut db = Database::open(&path).unwrap();
    let check = db.check_tables().unwrap();
    assert_eq!((check.tables, check.rows, check.indexes), (2, 120, 3));
    assert_eq!(db.users().count(), 2);
    let (reader, orders) = (
        db.user("reader").unwrap().id,
        db.table("orders").unwrap().id,
    );
    assert_eq!(db.rights(reader, orders), Rights::SELECT);
    db.create_definition(DefinitionKind::View, "v", None, "x")
        .unwrap();
    db.close().unwrap();
    assert!(Database::open(&path).unwrap().view("v").is_some());
}

/// Made by the program of Phase 13, with two commits only in its log.
#[test]
fn a_format_6_file_is_refused_then_upgraded() {
    let dir = TempDir::new("format6");
    let path = dir.file("old6.rdb");
    let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data");
    std::fs::copy(data.join("format6.rdb"), &path).unwrap();
    std::fs::copy(
        data.join("format6.rdb-wal"),
        rustdb_storage::wal_path(&path),
    )
    .unwrap();
    let err = Database::open(&path)
        .err()
        .expect("a format 6 file was opened");
    assert!(err.to_string().contains("uses file format 6"), "{err}");
    let report = Database::upgrade(&path).unwrap();
    assert_eq!(
        (report.from_version, report.to_version),
        (6, FORMAT_VERSION)
    );
    let mut db = Database::open(&path).unwrap();
    assert_ne!(db.header().history_id, 0);
    let check = db.check_tables().unwrap();
    assert_eq!((check.tables, check.rows), (2, 89));
    assert!(db.view("tall").is_some());
    let mut find = |table: &str, id| {
        let rid = db.find_by_primary_key(table, &Value::Integer(id)).unwrap();
        rid.map(|rid| db.get(table, rid).unwrap().unwrap())
    };
    assert_eq!(find("people", 7).unwrap()[1], Value::from("changed"));
    assert_eq!(find("notes", 60), None);
}
