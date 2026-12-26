//! What a copy tells the server it follows to have must survive a power loss (Phase 14
//! design note §6).

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use rustdb_catalog::{Column, DataType, Database, IncomingCopy};
use rustdb_common::StopSignal;
use rustdb_storage::{Crash, HistoryOptions, HistoryReader, MemFs};
use rustdb_transaction::Engine;

#[test]
fn what_is_reported_as_applied_is_on_disk() {
    let fs = MemFs::new();
    let (main_file, copy_file) = (Path::new("main.rdb"), Path::new("copy.rdb"));
    let new = Database::create_in(&fs, main_file, 64).unwrap();
    new.close().unwrap();
    let options = HistoryOptions::new("h", Duration::from_secs(60));
    let mut main = Database::open_with_history(&fs, main_file, options).unwrap();
    let mut incoming = IncomingCopy::create(&fs, copy_file).unwrap();
    let put = |page: &mut rustdb_storage::Page| incoming.write(page.clone());
    rustdb_catalog::send_copy(&StopSignal::new(), put, |f| f(&mut main)).unwrap();
    incoming.finish().unwrap();

    let copy = Engine::new(Database::open_in(&fs, copy_file, 64).unwrap(), copy_file);
    let facts = copy.facts();
    let (id, from) = (facts.history_id, facts.last_lsn);
    let mut reader = HistoryReader::new(Arc::new(fs.clone()), Path::new("h"), id, from).unwrap();
    let mut commits = Vec::new();
    for n in 0..5 {
        let column = Column::new("a", DataType::Integer);
        main.create_table(&format!("t{n}"), vec![column]).unwrap();
        while let Some(commit) = reader.next().unwrap() {
            commits.push(commit);
        }
    }
    let applied = copy.connect().apply(&commits).unwrap();
    assert_eq!(applied, main.facts().last_lsn);
    // The power fails first: closing can write nothing any more.
    fs.fail_after(0);
    drop((copy, main, reader));
    fs.crash(Crash::LoseAll);
    fs.fail_never();
    let copy = Database::open_in(&fs, copy_file, 64).unwrap();
    assert_eq!(copy.facts().last_lsn, applied);
}
