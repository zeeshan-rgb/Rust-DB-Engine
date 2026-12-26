//! Restoring to any moment, and copies (Phase 14 design note §5 and §6), on a simulated
//! disk.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use rustdb_catalog::{
    copy_file, restore, send_copy, Column, DataType, Database, IncomingCopy, RestoreReport, Value,
};
use rustdb_common::{Result, StopSignal};
use rustdb_storage::{
    page_from, Commit, FileKind, FileSystem, HistoryOptions, HistoryReader, MemFs,
};

const DAY: Duration = Duration::from_secs(86_400);

fn p(name: &str) -> &Path {
    Path::new(name)
}

fn serve(fs: &MemFs) -> Database {
    Database::open_with_history(fs, p("main.rdb"), HistoryOptions::new("h", DAY)).unwrap()
}

fn create(fs: &MemFs) -> Database {
    let mut db = Database::create_in(fs, p("main.rdb"), 64).unwrap();
    let columns = vec![
        Column::new("id", DataType::Integer).primary_key(),
        Column::new("text", DataType::Text),
    ];
    db.create_table("t", columns).unwrap();
    db.close().unwrap();
    serve(fs)
}

/// All tables with all their rows.
fn contents(db: &mut Database) -> Vec<String> {
    let names: Vec<String> = db.tables().iter().map(|t| t.name.clone()).collect();
    let mut all = Vec::new();
    for name in names {
        all.push(format!("{} {:?}", name, db.table(&name).unwrap()));
        let mut scan = db.scan(&name).unwrap();
        while let Some((_, row)) = scan.next(db).unwrap() {
            all.push(format!("{name} {row:?}"));
        }
    }
    all.sort();
    all
}

fn random(n: u64, below: u64) -> u64 {
    let mut x = n.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    x ^= x >> 29;
    x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    (x ^ (x >> 32)) % below
}

/// One statement, chosen by `n`.
fn change(db: &mut Database, n: u64) {
    let id = Value::Integer(random(n, 200) as i64);
    let row = vec![
        id.clone(),
        Value::from("x".repeat(random(n + 7, 900) as usize).as_str()),
    ];
    match random(n + 1, 20) {
        0 if db.table("u").is_err() => {
            db.create_table("u", vec![Column::new("n", DataType::Integer)])
                .unwrap();
        }
        0 => db.drop_table("u").unwrap(),
        1 => {
            db.atomic(|db| {
                (0..50).try_for_each(|i| {
                    let id = Value::Integer((1000 + n * 50 + i) as i64);
                    db.insert("t", vec![id, Value::Null]).map(|_| ())
                })
            })
            .unwrap();
        }
        _ => match db.find_by_primary_key("t", &id).unwrap() {
            None => drop(db.insert("t", row).unwrap()),
            Some(rid) if random(n + 2, 3) == 0 => drop(db.delete("t", rid).unwrap()),
            Some(rid) => drop(db.update("t", rid, row).unwrap()),
        },
    }
}

fn restored(fs: &MemFs, name: &str, until: Option<u64>) -> (RestoreReport, Vec<String>) {
    let report = restore(fs, p("b.rdb"), p(name), p("h"), until).unwrap();
    assert!(!fs.exists(p(&format!("{name}.partial"))));
    assert!(!fs.exists(p(&format!("{name}.partial-wal"))));
    let mut db = Database::open_in(fs, p(name), 64).unwrap();
    db.check_tables().unwrap();
    assert_eq!(db.header().kind, FileKind::Main);
    (report, contents(&mut db))
}

#[test]
fn every_moment_can_be_had_again() {
    let fs = MemFs::new();
    let mut db = create(&fs);
    (0..50).for_each(|n| change(&mut db, n));
    // A moment has the commits of its whole millisecond.
    let pause = || std::thread::sleep(Duration::from_millis(2));
    pause();
    let copy = |db: &mut Database| {
        rustdb_catalog::copy_database(&fs, p("b.rdb"), &StopSignal::new(), |f| f(db)).unwrap();
    };
    copy(&mut db);
    pause();
    let mut moments = Vec::new();
    for n in 50..200 {
        change(&mut db, n);
        let (_, time) = db.history().unwrap().position();
        moments.push((time, contents(&mut db)));
        pause();
        if n == 120 {
            // Closed, and served again: the history goes on.
            db.close().unwrap();
            db = serve(&fs);
        }
    }
    // The main server is still running, and its history open.
    for (n, (time, wanted)) in moments.iter().enumerate().step_by(7) {
        let (report, got) = restored(&fs, &format!("r{n}.rdb"), Some(*time));
        assert!(got == *wanted, "moment {n}");
        assert_eq!((report.commits, report.more), (n as u64 + 1, n < 149));
        assert_eq!(report.time, *time);
    }
    // A millisecond earlier, its commit is not there yet.
    let (report, got) = restored(&fs, "early.rdb", Some(moments[77].0 - 1));
    assert!(got == moments[76].1 && report.commits == 77, "{report}");
    let (report, got) = restored(&fs, "all.rdb", None);
    assert!(got == moments[149].1);
    assert_eq!(report.commits, 150);

    // Before the backup was made: only an older one could do that.
    let refused = |backup: &str, target: &str, history: &str, until| {
        restore(&fs, p(backup), p(target), p(history), until)
            .unwrap_err()
            .to_string()
    };
    let err = refused("b.rdb", "x.rdb", "h", Some(1));
    assert!(err.contains("take an older one"), "{err}");
    let err = refused("b.rdb", "all.rdb", "h", None);
    assert!(err.contains("already exists"), "{err}");
    let err = refused("all.rdb", "x.rdb", "h", None);
    assert!(err.contains("is no backup"), "{err}");
    let err = refused("b.rdb", "x.rdb", "elsewhere", None);
    assert!(err.contains("holds no history"), "{err}");
    // A backup of a backup is as good; a database that was changed is not.
    copy_file(&fs, p("b.rdb"), p("b2.rdb")).unwrap();
    let (time, wanted) = &moments[30];
    restore(&fs, p("b2.rdb"), p("again.rdb"), p("h"), Some(*time)).unwrap();
    let mut again = Database::open_in(&fs, p("again.rdb"), 64).unwrap();
    assert!(contents(&mut again) == *wanted);

    // Damage in the middle is said, with how far one gets.
    let file = fs.list(p("h")).unwrap().remove(0);
    let mut bytes = fs.read(&file).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 1;
    fs.write(&file, bytes);
    fs.write("h/main-0000000000000000-00000000000000000001.rdbh", vec![]);
    let report = restore(&fs, p("b.rdb"), p("y.rdb"), p("h"), None).unwrap();
    // It is the last file, where the end of a commit being written looks the same.
    assert!(report.commits < 150 && report.unread > 0, "{report}");
    assert!(report.to_string().contains("warning"), "{report}");
    for gone in ["x.rdb", "x.rdb.partial", "x.rdb.partial-wal"] {
        assert!(!fs.exists(p(gone)));
    }
}

/// Fetches a copy, as a server would send it.
fn fetch(fs: &MemFs, main: &mut Database, name: &str) -> Database {
    let mut incoming = IncomingCopy::create(fs, p(name)).unwrap();
    let mut n = 900;
    send_copy(
        &StopSignal::new(),
        |page| {
            let id = page.id();
            incoming.write(page_from(id, page.sealed_bytes())?)
        },
        |f| {
            n += 1;
            change(main, n);
            f(main)
        },
    )
    .unwrap();
    incoming.finish().unwrap();
    Database::open_in(fs, p(name), 64).unwrap()
}

fn follow(fs: &MemFs, copy: &mut Database) -> Result<Vec<Commit>> {
    let (id, lsn) = (copy.header().history_id, copy.facts().last_lsn);
    let mut reader = HistoryReader::new(Arc::new(fs.clone()), p("h"), id, lsn)?;
    let mut all = Vec::new();
    while let Some(commit) = reader.next()? {
        copy.apply(&commit)?;
        all.push(commit);
    }
    copy.sync()?;
    Ok(all)
}

#[test]
fn a_copy_follows_until_it_is_promoted() {
    let fs = MemFs::new();
    let mut main = create(&fs);
    (0..300).for_each(|n| change(&mut main, n));
    let mut copy = fetch(&fs, &mut main, "copy.rdb");
    assert_eq!(copy.header().kind, FileKind::Copy);
    assert_ne!(copy.header().database_id, main.header().database_id);
    assert_eq!(copy.header().history_id, main.header().history_id);
    for round in 0..20 {
        (0..15).for_each(|n| change(&mut main, 1000 + round * 15 + n));
        follow(&fs, &mut copy).unwrap();
        assert!(contents(&mut copy) == contents(&mut main), "round {round}");
        if round == 10 {
            copy.close().unwrap();
            copy = Database::open_in(&fs, p("copy.rdb"), 64).unwrap();
        }
    }
    copy.check_tables().unwrap();
    // It cannot be changed, nor keep a history, nor be compacted.
    let row = || vec![Value::Integer(-1), Value::Null];
    let err = copy.insert("t", row()).unwrap_err().to_string();
    assert!(err.contains("PROMOTE"), "{err}");
    let err = main.promote().unwrap_err().to_string();
    assert!(err.contains("not a copy"), "{err}");
    copy.close().unwrap();
    let err = Database::compact_in(&fs, p("copy.rdb"))
        .unwrap_err()
        .to_string();
    assert!(err.contains("compact the original"), "{err}");
    let options = HistoryOptions::new("h", DAY);
    let err = Database::open_with_history(&fs, p("copy.rdb"), options)
        .err()
        .unwrap();
    assert!(err.to_string().contains("follows another server"), "{err}");

    // A copy of the copy is a backup of the main database.
    copy_file(&fs, p("copy.rdb"), p("b.rdb")).unwrap();
    change(&mut main, 5000);
    let wanted = contents(&mut main);
    let (report, got) = restored(&fs, "r.rdb", None);
    assert!(got == wanted);
    assert_eq!(report.commits, 1);

    let mut copy = Database::open_in(&fs, p("copy.rdb"), 64).unwrap();
    copy.promote().unwrap();
    assert!(copy.promote().is_err());
    assert_eq!(copy.header().kind, FileKind::Main);
    // Both go on, each for itself.
    copy.insert("t", row()).unwrap();
    (6000..6100).for_each(|n| change(&mut copy, n));
    copy.check_tables().unwrap();
    assert!(follow(&fs, &mut copy).is_err());
    copy.close().unwrap();
    let mut copy = Database::open_in(&fs, p("copy.rdb"), 64).unwrap();
    copy.check_tables().unwrap();
    main.check_tables().unwrap();
}

#[test]
fn a_copy_that_was_not_sent_whole_leaves_nothing() {
    let fs = MemFs::new();
    let mut main = create(&fs);
    let mut incoming = IncomingCopy::create(&fs, p("c.rdb")).unwrap();
    let put = |page: &mut rustdb_storage::Page| {
        let id = page.id();
        incoming.write(page_from(id, page.sealed_bytes())?)
    };
    send_copy(&StopSignal::new(), put, |f| f(&mut main)).unwrap();
    assert!(fs.exists(p("c.rdb.partial")));
    drop(incoming);
    assert!(!fs.exists(p("c.rdb.partial")) && !fs.exists(p("c.rdb")));
    let mut page = [0u8; 4096];
    page[9] = 1;
    assert!(page_from(rustdb_storage::PageId(1), &page).is_err());
    assert!(page_from(rustdb_storage::PageId(1), &page[1..]).is_err());
}
