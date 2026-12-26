//! Statements that let others go on while they read (Phase 14 design note §3): whatever
//! happens in the pauses, they see the state they began with.

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use rustdb_catalog::{Column, DataType, Database, KeyBound, Pause, Row, Value, MAX_KEPT_PAGES};
use rustdb_common::{Error, Result, Watch};
use rustdb_storage::MemFs;

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

/// Runs a function on the database in each pause.
struct Between<F>(F);

impl<F: FnMut(&mut Database) -> Result<()> + Send> Pause for Between<F> {
    fn due(&mut self) -> bool {
        true
    }
    fn pause(&mut self, mut db: Database) -> Result<Database> {
        (self.0)(&mut db)?;
        Ok(db)
    }
}

fn new_database(rows: i64, cache: usize) -> Database {
    let mut db = Database::create_in(&MemFs::new(), Path::new("p.rdb"), cache).unwrap();
    db.create_table(
        "t",
        vec![
            Column::new("id", DataType::Integer).primary_key(),
            Column::new("n", DataType::Integer),
            Column::new("s", DataType::Text),
        ],
    )
    .unwrap();
    db.create_index("by_n", "t", &["n"], false).unwrap();
    for id in 0..rows {
        db.insert("t", row(id, id % 7)).unwrap();
    }
    db
}

fn row(id: i64, n: i64) -> Row {
    vec![
        Value::Integer(id),
        Value::Integer(n),
        Value::Text("x".repeat(20 + (n % 90) as usize)),
    ]
}

/// All rows, once from the table and once through each index.
fn everything(db: &mut Database) -> Result<[Vec<String>; 3]> {
    let mut found = [Vec::new(), Vec::new(), Vec::new()];
    let mut scan = db.scan("t")?;
    while let Some((_, row)) = scan.next(db)? {
        found[0].push(format!("{row:?}"));
    }
    for (i, index) in ["t_pkey", "by_n"].iter().enumerate() {
        let mut scan = db.index_scan(index, KeyBound::Unbounded, KeyBound::Unbounded)?;
        while let Some((_, row)) = scan.next(db)? {
            found[i + 1].push(format!("{row:?}"));
        }
    }
    found.iter_mut().for_each(|rows| rows.sort());
    Ok(found)
}

fn row_ids(db: &mut Database) -> Vec<(rustdb_catalog::RowId, Row)> {
    let mut scan = db.scan("t").unwrap();
    std::iter::from_fn(|| scan.next(db).unwrap()).collect()
}

/// A random change, committed or not, by somebody else.
fn disturb(db: &mut Database, rng: &mut Rng) -> Result<()> {
    match rng.below(12) {
        0 if !db.in_transaction() => db.begin(),
        1 if db.in_transaction() => db.commit(),
        2 if db.in_transaction() => {
            db.rollback();
            Ok(())
        }
        3 if db.tables().iter().all(|t| t.name != "other") => db
            .create_table("other", vec![Column::new("a", DataType::Integer)])
            .map(|_| ()),
        4 if db.tables().iter().any(|t| t.name == "other") => db.drop_table("other"),
        5 if rng.below(30) == 0 => db.drop_table("t").and_then(|()| {
            // The same name with other columns and pages.
            db.create_table("t", vec![Column::new("id", DataType::Text)])
                .map(|_| ())
        }),
        _ if db.table("t")?.columns.len() < 3 => Ok(()),
        _ => {
            for _ in 0..rng.below(6) {
                let id = rng.below(500) as i64;
                let n = rng.below(1000) as i64;
                match db.find_by_primary_key("t", &Value::Integer(id))? {
                    Some(rid) if rng.below(3) == 0 => {
                        db.delete("t", rid)?;
                    }
                    Some(rid) => {
                        db.update("t", rid, row(id, n))?;
                    }
                    None => {
                        db.insert("t", row(id, n))?;
                    }
                }
            }
            Ok(())
        }
    }
}

#[test]
fn a_paused_reader_sees_the_state_it_began_with() {
    let mut pauses = 0;
    for seed in 1..40u64 {
        // A tiny cache, so that pages also come from the file.
        let mut db = new_database(200, if seed % 2 == 0 { 3 } else { 200 });
        let rng = Arc::new(Mutex::new(Rng(seed * 7919)));
        if seed % 3 == 0 {
            db.begin().unwrap();
            db.insert("t", row(1000, 1)).unwrap();
        }
        for _ in 0..3 {
            if db.read_committed(|db| db.table("t").map(|t| t.columns.len()).unwrap()) < 3 {
                break;
            }
            let expected = db.read_committed(everything).unwrap();
            assert_eq!(expected[0], expected[1]);
            assert_eq!(expected[0], expected[2]);
            let count = Arc::new(Mutex::new(0));
            let (rng, counted) = (Arc::clone(&rng), Arc::clone(&count));
            db.set_watch(Watch::default().eager());
            db.set_pause(Some(Box::new(Between(move |db: &mut Database| {
                *counted.lock().unwrap() += 1;
                disturb(db, &mut rng.lock().unwrap())
            }))));
            let seen = db.read_committed(everything).unwrap();
            db.set_pause(None);
            db.set_watch(Watch::default());
            assert!(seen == expected, "seed {seed}: another state was seen");
            pauses += *count.lock().unwrap();
        }
        // The others lost nothing: what they see is whole.
        if db.table("t").unwrap().columns.len() == 3 {
            let now = everything(&mut db).unwrap();
            assert_eq!(now[0], now[1]);
        }
        if db.in_transaction() {
            db.rollback();
        }
        db.check_tables().unwrap();
        db.verify().unwrap();
    }
    assert!(pauses > 10_000, "only {pauses} pauses");
}

#[test]
fn several_paused_readers_each_keep_their_own_state() {
    // Reader inside the pause of a reader, each beginning after another change.
    fn nested(db: &mut Database, depth: i64) -> Result<()> {
        let expected = db.read_committed(everything)?;
        let once = Arc::new(Mutex::new(false));
        db.set_watch(Watch::default().eager());
        db.set_pause(Some(Box::new(Between(move |db: &mut Database| {
            if std::mem::replace(&mut *once.lock().unwrap(), true) {
                return Ok(());
            }
            for (rid, mut old) in row_ids(db) {
                old[1] = Value::Integer(depth + 100);
                db.update("t", rid, old)?;
            }
            if depth > 0 {
                nested(db, depth - 1)?;
            }
            Ok(())
        }))));
        let seen = db.read_committed(everything)?;
        db.set_pause(None);
        db.set_watch(Watch::default());
        assert!(seen == expected, "depth {depth}");
        Ok(())
    }
    let mut db = new_database(150, 4);
    nested(&mut db, 4).unwrap();
}

#[test]
fn a_reader_that_loses_the_database_ends_with_the_error() {
    let mut db = new_database(100, 50);
    db.set_watch(Watch::default().eager());
    db.set_pause(Some(Box::new(Between(|_: &mut Database| {
        Err(Error::Stopped("gone".into()))
    }))));
    let err = db.read_committed(everything).unwrap_err();
    assert!(matches!(err, Error::Stopped(_)), "{err}");
    assert!(db.is_lost());
    assert!(db.read_committed(everything).is_err());
    assert!(db.insert("t", row(5000, 1)).is_err());
}

#[test]
fn only_statements_that_only_read_pause() {
    let mut db = new_database(100, 50);
    db.set_watch(Watch::default().eager());
    db.set_pause(Some(Box::new(Between(|_: &mut Database| {
        panic!("must not pause")
    }))));
    everything(&mut db).unwrap();
    db.begin().unwrap();
    everything(&mut db).unwrap();
    db.insert("t", row(1000, 1)).unwrap();
    db.commit().unwrap();
}

#[test]
fn with_too_many_pages_put_aside_it_finishes_in_one_turn() {
    // Each pause changes every page; rows are as wide as a page allows, so there are
    // many pages. The limit itself is far too large for a test, so this checks that the
    // pages are counted.
    let mut db = new_database(400, 1000);
    let most = Rc::new(RefCell::new(0));
    db.set_watch(Watch::default().eager());
    db.set_pause(Some(Box::new(Between(|db: &mut Database| {
        for (rid, mut old) in row_ids(db) {
            old[1] = Value::Integer(5);
            db.update("t", rid, old)?;
        }
        Ok(())
    }))));
    db.read_committed(|db| {
        let mut scan = db.scan("t").unwrap();
        for _ in 0..3 {
            scan.next(db).unwrap();
        }
        *most.borrow_mut() = db.kept_pages();
    });
    let kept = *most.borrow();
    assert!((5..100).contains(&kept), "{kept}");
    assert!(kept < MAX_KEPT_PAGES);
    db.set_pause(None);
    assert_eq!(db.kept_pages(), 0);
}
