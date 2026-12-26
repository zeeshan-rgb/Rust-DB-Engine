//! The same program against a file and against a server.

use rustdb_client::{values, Connection, Error, Value};
use rustdb_execution::Engine;
use rustdb_server::{Config, Server};

fn program(db: &mut Connection) {
    db.execute(
        "CREATE TABLE t (id INTEGER PRIMARY KEY, s TEXT, b BOOLEAN); CREATE TABLE u (n INTEGER)",
        &[],
    )
    .unwrap();
    let evil = "'); DROP TABLE t; --";
    let insert = "INSERT INTO t VALUES (?, ?, ?), (?, ?, ?)";
    let values = values![i64::MIN, evil, true, 2, None::<String>, Value::Null];
    assert_eq!(db.execute(insert, values).unwrap(), 2);

    let rows = db
        .query("SELECT * FROM t WHERE id < ? ORDER BY id", values![3u8])
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].get::<i64>("id").unwrap(), i64::MIN);
    assert_eq!(rows[0].get::<String>("s").unwrap(), evil);
    assert!(rows[0].at::<bool>(2).unwrap());
    assert_eq!(rows[1].get::<Option<String>>("s").unwrap(), None);
    assert_eq!(rows[1].columns(), ["id", "s", "b"]);
    assert_eq!(rows[1].values()[0], Value::Integer(2));
    for (error, why) in [
        (
            rows[1].get::<String>("s").unwrap_err(),
            "read it as an Option",
        ),
        (rows[0].get::<u8>("id").unwrap_err(), "does not fit u8"),
        (rows[0].get::<bool>("s").unwrap_err(), "holds a TEXT"),
        (
            rows[0].get::<bool>("x").unwrap_err(),
            "no column x, but id, s, b",
        ),
        (rows[0].at::<bool>(3).unwrap_err(), "no column number 3"),
        (db.query("DELETE FROM u", &[]).unwrap_err(), "gives no rows"),
        (db.query("SELECT ? FROM t", &[]).unwrap_err(), "1 places"),
    ] {
        assert!(error.to_string().contains(why), "{error}");
    }
    let twice = db
        .query_first("SELECT id, id FROM t", &[])
        .unwrap()
        .unwrap();
    assert!(twice.get::<i64>("id").is_err());
    assert!(db.query_first("SELECT * FROM u", &[]).unwrap().is_none());

    // All or nothing.
    let failed: Result<(), Error> = db.transaction(|db| {
        db.execute("INSERT INTO u VALUES (1)", &[])?;
        assert!(db.in_transaction());
        db.execute("INSERT INTO t VALUES (2, NULL, NULL)", &[])?;
        Ok(())
    });
    assert!(matches!(failed, Err(Error::Constraint(_))), "{failed:?}");
    assert!(!db.in_transaction());
    let count = |db: &mut Connection| {
        let row = db.query_first("SELECT COUNT(*) AS n FROM u", &[]).unwrap();
        row.unwrap().get::<usize>("n").unwrap()
    };
    assert_eq!(count(db), 0);
    let added = db.transaction(|db| db.execute("INSERT INTO u VALUES (1), (2)", &[]));
    assert_eq!((added.unwrap(), count(db)), (2, 2));
}

#[test]
fn a_file_and_a_server() {
    let dir = std::env::temp_dir().join(format!("rustdb-client-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut db = Connection::open(dir.join("file.rdb")).unwrap();
    program(&mut db);
    db.close().unwrap();

    let config = Config {
        address: "127.0.0.1:0".parse().unwrap(),
        ..Config::default()
    };
    let server = Server::start(Engine::create(dir.join("served.rdb")).unwrap(), config).unwrap();
    let mut db = Connection::connect(&server.address().to_string()).unwrap();
    program(&mut db);
    db.close().unwrap();
    server.stop().unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
}
