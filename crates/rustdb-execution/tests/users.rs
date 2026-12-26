//! Users and rights (docs/phase10/SECURITY_DESIGN.md): what each combination of rights
//! allows, that nothing leaks through errors, and that changes hold at once.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use rustdb_catalog::Value;
use rustdb_common::{Error, Result};
use rustdb_execution::{Engine, Session, StatementResult};

const PASSWORD: &str = "a long password";

struct Test {
    engine: Engine,
    audit: Arc<Mutex<Vec<String>>>,
    dir: PathBuf,
}

impl Test {
    /// A database with tables t and hidden, an administrator root and a user ann.
    fn new(name: &str) -> Test {
        let dir = std::env::temp_dir().join(format!("rustdb-users-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let test = Test {
            engine: Engine::create(dir.join("a.rdb")).unwrap(),
            audit: Arc::default(),
            dir,
        };
        let mut owner = Session::connect(&test.engine);
        for sql in [
            "CREATE TABLE t (n INTEGER PRIMARY KEY)".to_string(),
            "INSERT INTO t VALUES (1), (2)".into(),
            "CREATE TABLE hidden (n INTEGER)".into(),
            "INSERT INTO hidden VALUES (7)".into(),
            format!("CREATE USER root PASSWORD '{PASSWORD}' ADMIN"),
            format!("CREATE USER ann PASSWORD '{PASSWORD}'"),
        ] {
            run(&mut owner, &sql).unwrap();
        }
        test
    }

    fn remote(&self) -> Session {
        let mut session = Session::connect(&self.engine);
        session.set_remote();
        let audit = Arc::clone(&self.audit);
        session.set_audit(Arc::new(move |line| {
            audit.lock().unwrap().push(line.into());
        }));
        session
    }

    fn user(&self, name: &str) -> Session {
        let mut session = self.remote();
        session.log_in(name, PASSWORD).unwrap();
        session
    }
}

impl Drop for Test {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn run(session: &mut Session, sql: &str) -> Result<StatementResult> {
    session.execute(sql).pop().unwrap()
}

fn denied(session: &mut Session, sql: &str) -> String {
    match run(session, sql) {
        Err(Error::Denied(why)) => why,
        other => panic!("{sql}: {other:?}"),
    }
}

/// Every statement with every combination of rights on both tables.
#[test]
fn each_statement_needs_exactly_its_rights() {
    let test = Test::new("matrix");
    let (mut root, mut ann) = (test.user("root"), test.user("ann"));
    // Rights as bits: SELECT 1, INSERT 2, UPDATE 4, DELETE 8. First on t, then on hidden.
    let statements = [
        ("SELECT * FROM t", 1, 0),
        ("SELECT COUNT(*) FROM hidden", 0, 1),
        ("EXPLAIN SELECT * FROM t", 1, 0),
        ("EXPLAIN ANALYZE SELECT * FROM t", 1, 0),
        ("SELECT * FROM t WHERE n IN (SELECT n FROM hidden)", 1, 1),
        ("SELECT (SELECT MAX(n) FROM hidden) FROM t", 1, 1),
        ("SELECT t.n FROM t LEFT JOIN hidden ON t.n = hidden.n", 1, 1),
        ("INSERT INTO t VALUES (3)", 2, 0),
        ("INSERT INTO t SELECT n FROM hidden", 2, 1),
        ("INSERT INTO t SELECT n + 10 FROM t", 3, 0),
        ("UPDATE t SET n = 9 WHERE n = 1", 5, 0),
        ("UPDATE t SET n = (SELECT 5 FROM hidden) WHERE n = 1", 5, 1),
        ("DELETE FROM t", 9, 0),
        ("DELETE FROM t WHERE EXISTS (SELECT 1 FROM hidden)", 9, 1),
        ("EXPLAIN DELETE FROM t", 9, 0),
        ("SELECT * FROM missing", 16, 0),
        ("CREATE TABLE x (n INTEGER)", 16, 0),
        ("DROP TABLE t", 16, 0),
        ("CREATE INDEX i ON t (n)", 16, 0),
        ("DROP INDEX t_pkey", 16, 0),
        ("REINDEX t", 16, 0),
        ("ANALYZE t", 16, 0),
        ("ANALYZE", 16, 0),
        ("CREATE USER eve PASSWORD 'password'", 16, 0),
        ("CREATE USER eve PASSWORD 'password' ADMIN", 16, 0),
        ("ALTER USER root PASSWORD 'password'", 16, 0),
        ("DROP USER root", 16, 0),
        ("DROP USER ann", 16, 0),
        ("GRANT ALL ON t TO ann", 16, 0),
        ("REVOKE ALL ON t FROM ann", 16, 0),
        ("SHOW USERS", 16, 0),
    ];
    let names = ["SELECT", "INSERT", "UPDATE", "DELETE"];
    for t in 0..16 {
        for hidden in [0, 1, 14, 15] {
            for (table, rights) in [("t", t), ("hidden", hidden)] {
                run(&mut root, &format!("REVOKE ALL ON {table} FROM ann")).unwrap();
                let list: Vec<&str> = (0..4)
                    .filter(|bit| rights & (1 << bit) != 0)
                    .map(|bit| names[bit])
                    .collect();
                if !list.is_empty() {
                    let sql = format!("GRANT {} ON {table} TO ann", list.join(", "));
                    run(&mut root, &sql).unwrap();
                }
            }
            for (sql, on_t, on_hidden) in statements {
                let allowed = t & on_t == on_t && hidden & on_hidden == on_hidden;
                run(&mut ann, "BEGIN").unwrap();
                let result = run(&mut ann, sql);
                run(&mut ann, "ROLLBACK").unwrap();
                match (&result, allowed) {
                    (Ok(_), true) | (Err(Error::Denied(_)), false) => {}
                    // Refused in a transaction before anything is looked up.
                    (Err(Error::InvalidInput(e)), false) if e.contains("users and rights") => {
                        denied(&mut ann, sql);
                    }
                    _ => panic!("{sql} with rights {t} on t, {hidden} on hidden: {result:?}"),
                }
            }
            let tables = ann.describe_tables().unwrap();
            assert_eq!(tables.contains("t\n"), t != 0);
            assert_eq!(tables.contains("hidden"), hidden != 0);
            assert_eq!(
                ann.describe_schema("").unwrap().contains("hidden"),
                hidden != 0
            );
        }
    }
}

#[test]
fn errors_do_not_tell_what_exists() {
    let test = Test::new("errors");
    let mut ann = test.user("ann");
    for sql in [
        "SELECT * FROM {}",
        "SELECT nothing FROM {}",
        "INSERT INTO {} VALUES (1, 2, 3)",
        "UPDATE {} SET x = 1",
        "DELETE FROM {} WHERE n = 'text'",
        "DROP TABLE {}",
        "CREATE TABLE {} (n INTEGER)",
    ] {
        let there = denied(&mut ann, &sql.replace("{}", "hidden"));
        let not = denied(&mut ann, &sql.replace("{}", "nowhere"));
        assert_eq!(there.replace("hidden", "nowhere"), not);
    }
    let schema = |ann: &mut Session, table| ann.describe_schema(table).unwrap_err().to_string();
    assert_eq!(
        schema(&mut ann, "hidden").replace("hidden", "nowhere"),
        schema(&mut ann, "nowhere")
    );
    assert!(ann.check_tables().is_err());
    assert!(ann.read_database(|_| Ok(())).is_err());

    let mut nobody = test.remote();
    let unknown = nobody.log_in("nobody", PASSWORD).unwrap_err().to_string();
    let wrong = nobody.log_in("ann", "not hers").unwrap_err().to_string();
    assert_eq!(unknown, wrong);
    for sql in ["SELECT * FROM t", "BEGIN", "SHOW GRANTS", "DROP USER ann"] {
        denied(&mut nobody, sql);
    }
    assert!(nobody.describe_tables().is_err());
}

#[test]
fn changes_hold_from_the_next_statement() {
    let test = Test::new("changes");
    let (mut root, mut ann) = (test.user("root"), test.user("ann"));
    let count = "SELECT COUNT(*) FROM t";
    denied(&mut ann, count);
    run(&mut root, "GRANT SELECT, INSERT ON t TO ann").unwrap();
    run(&mut ann, count).unwrap();
    let grants = StatementResult::Rows {
        columns: vec!["user".into(), "table".into(), "rights".into()],
        rows: vec![vec!["ann".into(), "t".into(), "SELECT, INSERT".into()]],
    };
    assert_eq!(run(&mut ann, "SHOW GRANTS").unwrap(), grants);
    assert_eq!(run(&mut root, "SHOW GRANTS").unwrap(), grants);
    run(&mut root, &format!("CREATE USER bob PASSWORD '{PASSWORD}'")).unwrap();
    let nothing = StatementResult::Rows {
        columns: vec!["user".into(), "table".into(), "rights".into()],
        rows: vec![],
    };
    assert_eq!(run(&mut test.user("bob"), "SHOW GRANTS").unwrap(), nothing);
    run(&mut root, "DROP USER bob").unwrap();
    run(&mut root, "REVOKE SELECT ON t FROM ann").unwrap();
    denied(&mut ann, count);
    run(&mut ann, "INSERT INTO t VALUES (50)").unwrap();

    // A new table of the same name is another table.
    run(&mut root, "GRANT ALL ON t TO ann").unwrap();
    run(&mut root, "DROP TABLE t; CREATE TABLE t (n INTEGER)").unwrap();
    denied(&mut ann, count);

    // One's own password: this session goes on, others of the same user do not.
    run(&mut root, "GRANT ALL ON t TO ann").unwrap();
    let mut other = test.user("ann");
    run(&mut ann, "ALTER USER ann PASSWORD 'something else'").unwrap();
    run(&mut ann, count).unwrap();
    assert!(denied(&mut other, count).contains("new password"));
    denied(&mut other, "ALTER USER ann PASSWORD 'back to the old'");
    assert!(test.remote().log_in("ann", PASSWORD).is_err());
    test.remote().log_in("ANN", "something else").unwrap();
    // Dropped, and another user of the same name.
    run(&mut root, "DROP USER ann").unwrap();
    assert!(denied(&mut ann, count).contains("dropped"));
    run(&mut root, "CREATE USER ann PASSWORD 'something else'").unwrap();
    run(&mut root, "GRANT ALL ON t TO ann").unwrap();
    assert!(denied(&mut ann, count).contains("dropped"));
    denied(&mut ann, "BEGIN");

    let mut owner = Session::connect(&test.engine);
    let refused = |session: &mut Session, sql, why| {
        let err = run(session, sql).unwrap_err().to_string();
        assert!(err.contains(why), "{sql}: {err}");
    };
    refused(&mut root, "DROP USER root", "last administrator");
    refused(&mut root, "BEGIN; DROP USER ann", "inside a transaction");
    refused(
        &mut root,
        "ROLLBACK; DROP USER ann; DROP USER root",
        "last user",
    );
    refused(&mut owner, "CREATE USER x PASSWORD 'short'", "8 to 1024");
    run(&mut owner, "DROP USER root").unwrap();

    let audit = test.audit.lock().unwrap().join("\n");
    for line in [
        "root: granted SELECT, INSERT on t to ann",
        "root: revoked SELECT on t from ann",
        "ann: denied: SELECT on table t (or there is no such table)",
        "ann: changed the password of ann",
        "root: created user ann",
        "root: dropped user ann",
    ] {
        assert!(audit.contains(line), "{line} is not in\n{audit}");
    }
    assert!(!audit.contains("something else"), "{audit}");
}

#[test]
fn the_first_user_ends_free_access() {
    let test = Test::new("first");
    let mut owner = Session::connect(&test.engine);
    run(&mut owner, "DROP USER ann; DROP USER root").unwrap();
    let (mut a, mut b) = (test.remote(), test.remote());
    assert!(!a.has_users());
    run(&mut a, "SELECT * FROM t").unwrap();
    let err = run(&mut a, "CREATE USER ann PASSWORD 'password'").unwrap_err();
    assert!(
        err.to_string().contains("must be an administrator"),
        "{err}"
    );
    run(&mut a, "CREATE USER root PASSWORD 'password' ADMIN").unwrap();
    assert!(a.has_users());
    for session in [&mut a, &mut b] {
        assert!(denied(session, "SELECT * FROM t").contains("log in"));
    }
    b.log_in("root", "password").unwrap();
    run(&mut b, "SELECT * FROM t").unwrap();
    // The owner of the file needs no login.
    run(&mut owner, "SELECT * FROM t").unwrap();
    assert_eq!(
        run(&mut owner, "SHOW USERS").unwrap(),
        StatementResult::Rows {
            columns: vec!["user".into(), "admin".into()],
            rows: vec![vec!["root".into(), Value::Boolean(true)]],
        }
    );
}

/// Changing rights while others work: a statement runs with the rights it was checked
/// with, and none runs without.
#[test]
fn rights_and_statements_of_many_threads() {
    let test = Test::new("threads");
    let mut root = test.user("root");
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..3)
            .map(|i| {
                let mut ann = test.user("ann");
                scope.spawn(move || {
                    let (mut done, mut refused) = (0, 0);
                    for n in 0..150 {
                        let sql =
                            format!("INSERT INTO t SELECT {} FROM hidden", 100 + i * 1000 + n);
                        match run(&mut ann, &sql) {
                            Ok(_) => done += 1,
                            Err(Error::Denied(_)) => refused += 1,
                            Err(e) => panic!("{e}"),
                        }
                    }
                    (done, refused)
                })
            })
            .collect();
        while !workers.iter().all(|w| w.is_finished()) {
            for sql in [
                "GRANT ALL ON t TO ann; GRANT ALL ON hidden TO ann",
                "REVOKE ALL ON t FROM ann; REVOKE ALL ON hidden FROM ann",
            ] {
                for result in root.execute(sql) {
                    result.unwrap();
                }
            }
        }
        let done: i64 = workers.into_iter().map(|w| w.join().unwrap().0).sum();
        let rows = run(&mut root, "SELECT COUNT(*) FROM t").unwrap();
        let StatementResult::Rows { rows, .. } = rows else {
            panic!()
        };
        assert_eq!(rows[0][0], Value::Integer(done + 2));
    });
}

/// Views, triggers and functions (docs/phase13/ADVANCED_DESIGN.md §5-§7): a right on a view is
/// enough to read it, and triggers do what they do with the rights of who made them.
#[test]
fn views_and_triggers_lend_their_makers_rights() {
    let test = Test::new("lend");
    let (mut root, mut ann) = (test.user("root"), test.user("ann"));
    for sql in [
        "CREATE FUNCTION twice(x INTEGER) RETURNS INTEGER AS x * 2",
        "INSERT INTO hidden VALUES (1), (2)",
        "CREATE VIEW few AS SELECT n, twice(n) AS m FROM hidden WHERE n < 5",
        "CREATE VIEW pairs AS SELECT h.n AS n, t.n AS other FROM hidden h JOIN t ON h.n < t.n + 1",
        "CREATE VIEW secret AS SELECT n FROM hidden",
        // A condition that could fail itself, so it is not tested early.
        "CREATE VIEW checked AS SELECT n FROM hidden WHERE twice(n) < 10",
        "CREATE TRIGGER note AFTER INSERT ON t DO INSERT INTO hidden VALUES (new.n + 100)",
        "CREATE TRIGGER low AFTER INSERT ON t WHEN new.n < 0 DO RAISE 'too low'",
    ] {
        run(&mut root, sql).unwrap();
    }
    // Without a right, a view is not there; nor may ann make or drop anything.
    let missing = denied(&mut ann, "SELECT * FROM nothing");
    let hides = |ann: &mut Session, sql: &str| {
        let why = denied(ann, sql);
        assert_eq!(why.replace("few", "nothing"), missing, "{sql}");
    };
    hides(&mut ann, "SELECT * FROM few");
    for sql in [
        "CREATE VIEW v AS SELECT n FROM t",
        "DROP VIEW few",
        "CREATE TRIGGER g AFTER INSERT ON t DO DELETE FROM hidden",
        "DROP TRIGGER note",
        "CREATE FUNCTION f(x INTEGER) RETURNS INTEGER AS x",
        "DROP FUNCTION twice",
        "SHOW TRIGGERS",
    ] {
        denied(&mut ann, sql);
    }
    let shown = |session: &mut Session, sql: &str| match run(session, sql) {
        Ok(StatementResult::Rows { rows, .. }) => rows,
        other => panic!("{sql}: {other:?}"),
    };
    assert!(shown(&mut ann, "SHOW VIEWS").is_empty());

    run(&mut root, "GRANT SELECT ON few TO ann").unwrap();
    let rows = shown(&mut ann, "SELECT n, m FROM few ORDER BY n");
    let numbers = |a: i64, b: i64| vec![Value::Integer(a), Value::Integer(b)];
    assert_eq!(rows, [numbers(1, 2), numbers(2, 4)]);
    let views = shown(&mut ann, "SHOW VIEWS");
    assert_eq!(views, [vec![Value::from("few"), Value::Null]]);
    assert_eq!(ann.describe_tables().unwrap(), "few (view)\n");
    assert!(!ann.describe_schema("").unwrap().contains("hidden"));
    assert_eq!(shown(&mut ann, "SHOW COLUMNS FROM few").len(), 2);
    for sql in [
        "SELECT * FROM hidden",
        "SELECT * FROM secret",
        "SELECT few.n FROM few JOIN hidden ON few.n = hidden.n",
        "SELECT n FROM few WHERE EXISTS (SELECT 1 FROM hidden WHERE hidden.n = few.n)",
        "DELETE FROM few",
    ] {
        denied(&mut ann, sql);
    }
    let e = run(&mut ann, "SHOW COLUMNS FROM secret").unwrap_err();
    assert!(e.to_string().contains("no table named secret"), "{e}");
    // A condition of the reader never meets rows that the view leaves out: its error
    // would tell what is in them.
    run(&mut root, "GRANT SELECT ON pairs TO ann").unwrap();
    run(&mut root, "GRANT SELECT ON checked TO ann").unwrap();
    for analyzed in [false, true] {
        for sql in [
            "SELECT n FROM few WHERE 10 / (n - 7) < 100",
            "SELECT n FROM pairs WHERE 10 / (n - 7) < 100",
            "SELECT n FROM checked WHERE 10 / (n - 7) < 100",
            "SELECT c.n FROM checked c JOIN few f ON c.n = f.n AND 10 / (c.n - 7) < 100",
            "SELECT 10 / (n - 7) FROM pairs",
            "SELECT p.n FROM pairs p JOIN few f ON 10 / (p.n - 7) < f.n + 100",
            "SELECT n FROM pairs GROUP BY n HAVING SUM(10 / (n - 7)) < 100",
        ] {
            assert!(!shown(&mut ann, sql).is_empty(), "{sql}, {analyzed}");
        }
        run(&mut root, "ANALYZE").unwrap();
    }

    // The trigger writes where ann may not, and its error undoes both.
    run(&mut root, "GRANT INSERT ON t TO ann").unwrap();
    run(&mut ann, "INSERT INTO t VALUES (50)").unwrap();
    assert!(matches!(
        run(&mut ann, "INSERT INTO t VALUES (51), (-1)"),
        Err(Error::Constraint(why)) if why.contains("too low")
    ));
    denied(&mut ann, "SELECT * FROM hidden");
    let rows = shown(&mut root, "SELECT n FROM hidden WHERE n > 99");
    assert_eq!(rows, [vec![Value::Integer(150)]]);
    // Rights end with the view.
    run(&mut root, "DROP VIEW few").unwrap();
    run(&mut root, "CREATE VIEW few AS SELECT n FROM hidden").unwrap();
    hides(&mut ann, "SELECT * FROM few");
}
