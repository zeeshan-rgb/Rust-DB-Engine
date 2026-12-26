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

    db.execute("CREATE TABLE v (r REAL, j JSON, v VECTOR(2))", &[])
        .unwrap();
    let json = "{\"a\":[1,2.5]}";
    let row = values![0.1, json, vec![0.1f32, -2.0]];
    db.execute("INSERT INTO v VALUES (?, ?, ?)", row).unwrap();
    let read = db
        .query_first(
            "SELECT r, j, v, L2_DISTANCE(v, ?) AS d, COUNT(*) AS n FROM v GROUP BY r LIMIT 1",
            values![vec![0.1f32, 1.0]],
        )
        .is_err();
    assert!(read, "j is neither grouped nor aggregated");
    let sql = "SELECT r, j, v, L2_DISTANCE(v, ?) AS d, 3 AS n FROM v WHERE r = ?";
    let row = db
        .query_first(sql, values![vec![0.1f32, 1.0], 0.1])
        .unwrap()
        .unwrap();
    assert_eq!(row.get::<f64>("r").unwrap(), 0.1);
    assert_eq!(row.get::<f64>("n").unwrap(), 3.0);
    assert_eq!(row.get::<String>("j").unwrap(), json);
    assert_eq!(row.get::<Vec<f32>>("v").unwrap(), [0.1, -2.0]);
    assert_eq!(row.get::<f64>("d").unwrap(), 3.0);
    assert!(row.get::<i64>("r").is_err());
    // Refused before it is sent, and the connection goes on.
    for wrong in [f64::NAN, f64::INFINITY] {
        assert!(db
            .execute("INSERT INTO v (r) VALUES (?)", values![wrong])
            .is_err());
    }
    let wrong = [Value::Json("{".into())];
    assert!(db.execute("INSERT INTO v (j) VALUES (?)", &wrong).is_err());
    let wrong = [Value::Vector(vec![f32::NAN])];
    assert!(db.execute("INSERT INTO v (v) VALUES (?)", &wrong).is_err());
    assert_eq!(count(db), 2);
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
