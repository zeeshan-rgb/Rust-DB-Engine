//! Phase 4 acceptance test, through the real `rustdb` program: one run pipes a script
//! that creates tables, inserts thousands of rows, selects, updates and deletes; a
//! second run (a new process on the same file) checks everything again, and runs
//! grouped queries (Phase 4b); a third runs joins (Phase 4b part 2); a fourth runs
//! subqueries (Phase 4b part 3); then
//! `rustdb check` checks the file. The expected results are computed here, in Rust,
//! from a plain model of the data.
//!
//! Also the shell's behaviour as a program: exit codes, errors on stderr with script
//! lines, stopping at the first error, BOM and CRLF input, `.open` and CREATE DATABASE
//! relative to the current folder.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use rustdb_catalog::Value;
use rustdb_cli::shell::render;
use rustdb_execution::StatementResult;

struct Run {
    ok: bool,
    stdout: String,
    stderr: String,
}

fn rustdb(args: &[&str], cwd: &Path, stdin: &[u8]) -> Run {
    let mut child = Command::new(env!("CARGO_BIN_EXE_rustdb"))
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(stdin).unwrap();
    let out = child.wait_with_output().unwrap();
    Run {
        ok: out.status.success(),
        stdout: String::from_utf8(out.stdout).unwrap().replace("\r\n", "\n"),
        stderr: String::from_utf8(out.stderr).unwrap().replace("\r\n", "\n"),
    }
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rustdb-cli-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

const CITIES: [&str; 5] = ["oslo", "lima", "pune", "kyiv", "rome"];
const CUSTOMERS: i64 = 3000;
const ORDERS: i64 = 6000;

#[derive(Clone)]
struct Customer {
    id: i64,
    name: String,
    city: String,
    vip: bool,
}

#[derive(Clone)]
struct Order {
    id: i64,
    customer: i64,
    amount: i64,
}

fn customers() -> Vec<Customer> {
    (1..=CUSTOMERS)
        .map(|i| Customer {
            id: i,
            name: format!("c{i}"),
            city: CITIES[(i % 5) as usize].to_string(),
            vip: i % 7 == 0,
        })
        .collect()
}

fn orders() -> Vec<Order> {
    (1..=ORDERS)
        .map(|j| Order {
            id: j,
            customer: (j * 7) % CUSTOMERS + 1,
            amount: (j * 37) % 1000,
        })
        .collect()
}

/// INSERT statements of 100 rows each.
fn inserts<T>(table: &str, rows: &[T], sql: impl Fn(&T) -> String) -> String {
    rows.chunks(100)
        .map(|chunk| {
            let values: Vec<String> = chunk.iter().map(&sql).collect();
            format!("INSERT INTO {table} VALUES\n  {};\n", values.join(",\n  "))
        })
        .collect()
}

fn rows_result(columns: &[&str], rows: Vec<Vec<Value>>) -> String {
    render(&StatementResult::Rows {
        columns: columns.iter().map(|c| c.to_string()).collect(),
        rows,
    })
}

fn affected(count: u64) -> String {
    render(&StatementResult::Affected { count })
}

#[test]
fn thousands_of_rows_survive_a_new_process() {
    let dir = temp_dir("acceptance");
    let mut cs = customers();
    let mut os = orders();

    // Run 1: build, query, change.
    let mut script = String::from(
        "CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT NOT NULL, city TEXT, vip BOOLEAN);\n\
         CREATE TABLE orders (id INTEGER PRIMARY KEY, customer INTEGER NOT NULL, amount INTEGER);\n",
    );
    script += &inserts("customers", &cs, |c| {
        format!(
            "({}, '{}', '{}', {})",
            c.id,
            c.name,
            c.city,
            c.vip.to_string().to_uppercase()
        )
    });
    script += &inserts("orders", &os, |o| {
        format!("({}, {}, {})", o.id, o.customer, o.amount)
    });
    script +=
        "SELECT id, name FROM customers WHERE city = 'lima' AND vip ORDER BY id DESC LIMIT 3;\n\
               UPDATE orders SET amount = amount + 1 WHERE amount < 100;\n\
               DELETE FROM orders WHERE customer > 2900;\n\
               UPDATE customers SET city = 'bern' WHERE id <= 10;\n";

    let mut expected = "created table customers\ncreated table orders\n".to_string();
    expected += &affected(100).repeat((CUSTOMERS / 100 + ORDERS / 100) as usize);
    let mut lima: Vec<&Customer> = cs.iter().filter(|c| c.city == "lima" && c.vip).collect();
    lima.sort_by_key(|c| -c.id);
    expected += &rows_result(
        &["id", "name"],
        lima.iter()
            .take(3)
            .map(|c| vec![Value::Integer(c.id), Value::Text(c.name.clone())])
            .collect(),
    );
    let raised = os
        .iter_mut()
        .filter(|o| o.amount < 100)
        .map(|o| o.amount += 1)
        .count();
    expected += &affected(raised as u64);
    let before = os.len();
    os.retain(|o| o.customer <= 2900);
    expected += &affected((before - os.len()) as u64);
    cs.iter_mut().take(10).for_each(|c| c.city = "bern".into());
    expected += &affected(10);

    let run = rustdb(&["sql", "shop.rdb"], &dir, script.as_bytes());
    assert_eq!(run.stderr, "");
    assert!(run.ok);
    assert_eq!(run.stdout, expected);

    // Run 2: a new process reads the same file.
    let script = "SELECT id FROM orders WHERE amount <= 100;\n\
                  SELECT id, customer, amount FROM orders ORDER BY amount DESC, id LIMIT 5;\n\
                  SELECT name, city FROM customers WHERE city = 'bern' OR id > 2998 ORDER BY id;\n\
                  SELECT id FROM customers WHERE vip;\n\
                  SELECT id FROM orders;\n\
                  SELECT city, COUNT(*) AS n FROM customers GROUP BY city ORDER BY city;\n\
                  SELECT customer, COUNT(*) AS n, SUM(amount) AS total, MIN(amount), MAX(amount) \
                  FROM orders GROUP BY customer HAVING SUM(amount) > 1000 \
                  ORDER BY total DESC, customer LIMIT 5;\n\
                  SELECT COUNT(*), SUM(amount), MIN(amount), MAX(amount) FROM orders;\n";
    let mut expected = String::new();
    let low: Vec<&Order> = os.iter().filter(|o| o.amount <= 100).collect();
    // Only the row count is compared for this one: storage order is not specified.
    let mut top = os.clone();
    top.sort_by(|a, b| b.amount.cmp(&a.amount).then(a.id.cmp(&b.id)));
    let top_rows = top
        .iter()
        .take(5)
        .map(|o| {
            vec![
                Value::Integer(o.id),
                Value::Integer(o.customer),
                Value::Integer(o.amount),
            ]
        })
        .collect();
    expected += &rows_result(&["id", "customer", "amount"], top_rows);
    expected += &rows_result(
        &["name", "city"],
        cs.iter()
            .filter(|c| c.city == "bern" || c.id > 2998)
            .map(|c| vec![Value::Text(c.name.clone()), Value::Text(c.city.clone())])
            .collect(),
    );
    let run = rustdb(&["sql", "shop.rdb"], &dir, script.as_bytes());
    assert_eq!(run.stderr, "");
    assert!(run.ok);
    let footers: Vec<&str> = run
        .stdout
        .lines()
        .filter(|l| l.starts_with('(') && l.ends_with(')'))
        .collect();
    let vips = cs.iter().filter(|c| c.vip).count();
    assert_eq!(
        footers,
        [
            format!("({} rows)", low.len()),
            "(5 rows)".into(),
            "(12 rows)".into(),
            format!("({vips} rows)"),
            format!("({} rows)", os.len()),
            "(6 rows)".into(),
            "(5 rows)".into(),
            "(1 row)".into(),
        ]
    );
    assert!(run.stdout.contains(&expected), "{}", run.stdout);

    // Phase 4b: the grouped queries, computed here from the model.
    let mut by_city: BTreeMap<&str, i64> = BTreeMap::new();
    for c in &cs {
        *by_city.entry(c.city.as_str()).or_default() += 1;
    }
    let mut grouped = rows_result(
        &["city", "n"],
        by_city
            .iter()
            .map(|(city, n)| vec![Value::Text(city.to_string()), Value::Integer(*n)])
            .collect(),
    );
    // customer -> (count, sum, min, max)
    let mut by_customer: BTreeMap<i64, (i64, i64, i64, i64)> = BTreeMap::new();
    for o in &os {
        let e = by_customer
            .entry(o.customer)
            .or_insert((0, 0, i64::MAX, i64::MIN));
        *e = (
            e.0 + 1,
            e.1 + o.amount,
            e.2.min(o.amount),
            e.3.max(o.amount),
        );
    }
    let mut top: Vec<(i64, (i64, i64, i64, i64))> = by_customer
        .into_iter()
        .filter(|(_, (_, sum, _, _))| *sum > 1000)
        .collect();
    top.sort_by(|(c1, a), (c2, b)| b.1.cmp(&a.1).then(c1.cmp(c2)));
    grouped += &rows_result(
        &["customer", "n", "total", "MIN(amount)", "MAX(amount)"],
        top.iter()
            .take(5)
            .map(|(c, (n, sum, min, max))| {
                [*c, *n, *sum, *min, *max]
                    .into_iter()
                    .map(Value::Integer)
                    .collect()
            })
            .collect(),
    );
    let amounts: Vec<i64> = os.iter().map(|o| o.amount).collect();
    grouped += &rows_result(
        &["COUNT(*)", "SUM(amount)", "MIN(amount)", "MAX(amount)"],
        vec![vec![
            Value::Integer(amounts.len() as i64),
            Value::Integer(amounts.iter().sum()),
            Value::Integer(*amounts.iter().min().unwrap()),
            Value::Integer(*amounts.iter().max().unwrap()),
        ]],
    );
    assert!(run.stdout.ends_with(&grouped), "{}", run.stdout);

    // Phase 4b part 2: joins of the two tables (3,000 x about 5,800 rows; each runs
    // as a hash join), in a third process, computed here from the model.
    let script = "SELECT c.city, COUNT(o.id) AS n, SUM(o.amount) AS total FROM customers c \
                  LEFT JOIN orders o ON o.customer = c.id GROUP BY c.city ORDER BY c.city;\n\
                  SELECT c.id, c.name, o.id, o.amount FROM orders o JOIN customers c \
                  ON c.id = o.customer WHERE c.vip AND o.amount > 990 ORDER BY o.id;\n\
                  SELECT COUNT(*) FROM customers c LEFT JOIN orders o ON o.customer = c.id \
                  WHERE o.id IS NULL;\n";
    let by_id: BTreeMap<i64, &Customer> = cs.iter().map(|c| (c.id, c)).collect();
    // city -> (orders, sum); every customer's city is listed, with or without orders.
    let mut per_city: BTreeMap<&str, (i64, i64)> =
        cs.iter().map(|c| (c.city.as_str(), (0, 0))).collect();
    for o in &os {
        let e = per_city.get_mut(by_id[&o.customer].city.as_str()).unwrap();
        *e = (e.0 + 1, e.1 + o.amount);
    }
    let mut joined = rows_result(
        &["city", "n", "total"],
        per_city
            .iter()
            .map(|(city, (n, sum))| {
                vec![
                    Value::Text(city.to_string()),
                    Value::Integer(*n),
                    if *n == 0 {
                        Value::Null
                    } else {
                        Value::Integer(*sum)
                    },
                ]
            })
            .collect(),
    );
    let mut big: Vec<&Order> = os
        .iter()
        .filter(|o| by_id[&o.customer].vip && o.amount > 990)
        .collect();
    big.sort_by_key(|o| o.id);
    joined += &rows_result(
        &["id", "name", "id", "amount"],
        big.iter()
            .map(|o| {
                let c = by_id[&o.customer];
                vec![
                    Value::Integer(c.id),
                    Value::Text(c.name.clone()),
                    Value::Integer(o.id),
                    Value::Integer(o.amount),
                ]
            })
            .collect(),
    );
    let without = cs
        .iter()
        .filter(|c| !os.iter().any(|o| o.customer == c.id))
        .count();
    joined += &rows_result(&["COUNT(*)"], vec![vec![Value::Integer(without as i64)]]);
    assert!(
        !big.is_empty() && without > 0,
        "the data reaches every case"
    );
    let run = rustdb(&["sql", "shop.rdb"], &dir, script.as_bytes());
    assert_eq!(run.stderr, "");
    assert!(run.ok);
    assert_eq!(run.stdout, joined);

    // Phase 4b part 3: subqueries, in a fourth process, computed here from the model.
    // Not correlated: run once, over all the rows. Correlated: run for 20 customers
    // only (AND stops before the subquery for the others), as each run reads the
    // orders table again. Customers above 2900 lost their orders above.
    let script = "SELECT COUNT(*) FROM customers WHERE id NOT IN (SELECT customer FROM orders);\n\
                  SELECT COUNT(*) FROM customers c WHERE c.id > 2890 AND c.id <= 2910 AND NOT EXISTS \
                  (SELECT 1 FROM orders o WHERE o.customer = c.id);\n\
                  SELECT id, amount FROM orders WHERE amount = (SELECT MAX(amount) FROM orders) \
                  ORDER BY id;\n\
                  SELECT c.id, (SELECT COUNT(*) FROM orders o WHERE o.customer = c.id) AS n, \
                  (SELECT MAX(o.amount) FROM orders o WHERE o.customer = c.id) AS top \
                  FROM customers c WHERE c.id <= 20 ORDER BY c.id;\n\
                  SELECT COUNT(*) FROM customers WHERE vip AND id IN \
                  (SELECT customer FROM orders GROUP BY customer HAVING SUM(amount) > 1500);\n";
    let orders_of = |id: i64| os.iter().filter(move |o| o.customer == id);
    let mut subqueries = rows_result(&["COUNT(*)"], vec![vec![Value::Integer(without as i64)]]);
    let first_without = cs
        .iter()
        .filter(|c| c.id > 2890 && c.id <= 2910 && orders_of(c.id).next().is_none())
        .count();
    subqueries += &rows_result(
        &["COUNT(*)"],
        vec![vec![Value::Integer(first_without as i64)]],
    );
    let max = os.iter().map(|o| o.amount).max().unwrap();
    let mut largest: Vec<&Order> = os.iter().filter(|o| o.amount == max).collect();
    largest.sort_by_key(|o| o.id);
    subqueries += &rows_result(
        &["id", "amount"],
        largest
            .iter()
            .map(|o| vec![Value::Integer(o.id), Value::Integer(o.amount)])
            .collect(),
    );
    subqueries += &rows_result(
        &["id", "n", "top"],
        cs.iter()
            .filter(|c| c.id <= 20)
            .map(|c| {
                vec![
                    Value::Integer(c.id),
                    Value::Integer(orders_of(c.id).count() as i64),
                    orders_of(c.id)
                        .map(|o| o.amount)
                        .max()
                        .map_or(Value::Null, Value::Integer),
                ]
            })
            .collect(),
    );
    let mut totals: BTreeMap<i64, i64> = BTreeMap::new();
    for o in &os {
        *totals.entry(o.customer).or_default() += o.amount;
    }
    let big_vips = cs
        .iter()
        .filter(|c| c.vip && totals.get(&c.id).is_some_and(|&t| t > 1500))
        .count();
    subqueries += &rows_result(&["COUNT(*)"], vec![vec![Value::Integer(big_vips as i64)]]);
    assert!(
        first_without > 0 && big_vips > 0 && largest.len() > 1,
        "the data reaches every case"
    );
    let run = rustdb(&["sql", "shop.rdb"], &dir, script.as_bytes());
    assert_eq!(run.stderr, "");
    assert!(run.ok);
    assert_eq!(run.stdout, subqueries);

    // Phase 5: indexes over the same rows, in a fifth process. The correlated question
    // now runs for every customer, one index lookup each.
    let script = "CREATE INDEX orders_customer ON orders (customer, amount);\n\
                  CREATE UNIQUE INDEX customers_name ON customers (name);\n\
                  EXPLAIN SELECT id FROM orders WHERE customer = 61 AND amount >= 300;\n\
                  SELECT id FROM orders WHERE customer = 61 AND amount >= 300 ORDER BY id;\n\
                  SELECT id, city FROM customers WHERE name = 'c2500';\n\
                  SELECT COUNT(*) FROM customers c WHERE NOT EXISTS \
                  (SELECT 1 FROM orders o WHERE o.customer = c.id);\n\
                  DELETE FROM orders WHERE customer >= 100 AND customer < 200;\n\
                  UPDATE orders SET amount = amount + 5000 WHERE customer = 61;\n\
                  SELECT COUNT(*), SUM(amount) FROM orders WHERE customer <= 200;\n";
    let mut wanted: Vec<i64> = orders_of(61)
        .filter(|o| o.amount >= 300)
        .map(|o| o.id)
        .collect();
    wanted.sort();
    assert!(!wanted.is_empty(), "the data reaches the lookup");
    let c2500 = cs.iter().find(|c| c.id == 2500).unwrap();
    let mut indexed = String::from(
        "created index orders_customer\n\
         created unique index customers_name\n\
         Project #0\n  Filter ((#1 = 61) AND (#2 >= 300))\n    \
         IndexScan orders using orders_customer (#1 = 61, #2 >= 300)\n",
    );
    indexed += &rows_result(
        &["id"],
        wanted.iter().map(|&id| vec![Value::Integer(id)]).collect(),
    );
    indexed += &rows_result(
        &["id", "city"],
        vec![vec![Value::Integer(2500), Value::Text(c2500.city.clone())]],
    );
    indexed += &rows_result(&["COUNT(*)"], vec![vec![Value::Integer(without as i64)]]);
    let before = os.len();
    let changed = orders_of(61).count();
    os.retain(|o| !(100..200).contains(&o.customer));
    for o in os.iter_mut().filter(|o| o.customer == 61) {
        o.amount += 5000;
    }
    indexed += &affected((before - os.len()) as u64);
    indexed += &affected(changed as u64);
    let low: Vec<i64> = os
        .iter()
        .filter(|o| o.customer <= 200)
        .map(|o| o.amount)
        .collect();
    indexed += &rows_result(
        &["COUNT(*)", "SUM(amount)"],
        vec![vec![
            Value::Integer(low.len() as i64),
            Value::Integer(low.iter().sum()),
        ]],
    );
    let run = rustdb(&["sql", "shop.rdb"], &dir, script.as_bytes());
    assert_eq!(run.stderr, "");
    assert!(run.ok);
    assert_eq!(run.stdout, indexed);

    // The file is sound, its four indexes included.
    let run = rustdb(&["check", "shop.rdb"], &dir, b"");
    assert!(run.ok, "{}", run.stderr);
    assert!(run.stdout.contains("tables:    2"), "{}", run.stdout);
    let rows = cs.len() + os.len();
    assert!(
        run.stdout.contains(&format!("rows:      {rows}")),
        "{}",
        run.stdout
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_script_stops_at_its_first_error() {
    let dir = temp_dir("stops");
    let run = rustdb(
        &["sql", "t.rdb"],
        &dir,
        b"CREATE TABLE t (a INTEGER);\nINSERT INTO t VALUES (1);\n\nINSERT INTO t VALUES ('x');\nINSERT INTO t VALUES (2);\n",
    );
    assert!(!run.ok);
    assert_eq!(run.stdout, "created table t\n1 row affected\n");
    assert_eq!(
        run.stderr,
        "error: invalid input: type error: column t.a is INTEGER, but 'x' is TEXT (line 4)\n"
    );
    let run = rustdb(&["sql", "t.rdb"], &dir, b"SELECT a FROM t");
    assert!(run.ok);
    assert_eq!(
        run.stdout, "a\n-\n1\n(1 row)\n",
        "the statement after the error did not run"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn byte_order_mark_and_crlf_input() {
    let dir = temp_dir("bom");
    let run = rustdb(
        &["sql", "b.rdb"],
        &dir,
        "\u{FEFF}CREATE TABLE b (s TEXT);\r\nINSERT INTO b VALUES ('é');\r\nSELECT s FROM b;\r\n"
            .as_bytes(),
    );
    assert_eq!(run.stderr, "");
    assert_eq!(
        run.stdout,
        "created table b\n1 row affected\ns\n-\né\n(1 row)\n"
    );
    assert!(!run.stdout.contains("rustdb>"), "no prompt when piped");
}

#[test]
fn open_and_create_database_use_the_current_folder() {
    let dir = temp_dir("open");
    let run = rustdb(&["sql"], &dir, b"CREATE TABLE x (a INTEGER);\n");
    assert!(!run.ok);
    assert!(run.stderr.contains("no database is open"), "{}", run.stderr);

    let run = rustdb(
        &["sql"],
        &dir,
        b".open main.rdb\nCREATE DATABASE shop;\nCREATE TABLE x (a INTEGER);\n.tables\n.open main.rdb\n.schema\n",
    );
    assert_eq!(run.stderr, "");
    assert!(run.ok);
    assert_eq!(
        run.stdout,
        "created main.rdb\n\
         created database shop (shop.rdb)\n\
         created table x\n\
         x\n\
         opened main.rdb\n\
         CREATE TABLE x (a INTEGER);\n"
    );
    assert!(dir.join("main.rdb").exists() && dir.join("shop.rdb").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn help_lists_the_sql_command() {
    let run = rustdb(&["--help"], &std::env::temp_dir(), b"");
    assert!(run.ok);
    assert!(run.stdout.contains("sql [FILE]"), "{}", run.stdout);
}

/// Phase 6 acceptance: a real `rustdb` process is killed while it runs statements
/// (no clean exit, no checkpoint). The file must check clean afterwards, hold every
/// statement whose result was printed, and hold whole statements only: each one
/// inserts 20 rows, so the row count is a multiple of 20 with no gaps.
#[test]
fn a_killed_process_loses_no_finished_statement() {
    use std::io::{BufRead, BufReader};

    const ROWS: i64 = 20;
    let dir = temp_dir("killed");
    let setup = "CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER NOT NULL, s TEXT);\n\
                 CREATE INDEX t_v ON t (v);\n";
    let run = rustdb(&["sql", "kill.rdb"], &dir, setup.as_bytes());
    assert!(run.ok, "{}", run.stderr);

    let mut child = Command::new(env!("CARGO_BIN_EXE_rustdb"))
        .args(["sql", "kill.rdb"])
        .current_dir(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let writer = std::thread::spawn(move || {
        for batch in 0..2000i64 {
            let values: Vec<String> = (1..=ROWS)
                .map(|n| {
                    let id = batch * ROWS + n;
                    format!("({id}, {}, '{}')", id % 97, "k".repeat(150))
                })
                .collect();
            let sql = format!("INSERT INTO t VALUES {};\n", values.join(", "));
            if stdin.write_all(sql.as_bytes()).is_err() {
                return; // the process was killed
            }
        }
    });
    // Kill it once 40 statements have printed their result, while it is working.
    let mut printed = 0;
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    while printed < 40 {
        let line = lines.next().expect("the process ended early").unwrap();
        if line.contains("rows affected") {
            printed += 1;
        }
    }
    child.kill().unwrap();
    child.wait().unwrap();
    let _ = writer.join();

    let check = rustdb(&["check", "kill.rdb"], &dir, b"");
    assert!(check.ok, "check failed: {}{}", check.stdout, check.stderr);
    assert!(check.stdout.contains("kill.rdb: OK"), "{}", check.stdout);
    // The kill left the statements in the log only (no checkpoint ran); check reads
    // them in memory and says so.
    assert!(
        check.stdout.contains("committed transactions"),
        "{}",
        check.stdout
    );
    println!("{}", check.stdout);
    let run = rustdb(
        &["sql", "kill.rdb"],
        &dir,
        b"SELECT COUNT(*), MIN(id), MAX(id) FROM t;\n",
    );
    assert!(run.ok, "{}", run.stderr);
    let numbers: Vec<i64> = run
        .stdout
        .lines()
        .find(|l| l.contains('|') && l.chars().any(|c| c.is_ascii_digit()))
        .unwrap_or_else(|| panic!("no result row in {}", run.stdout))
        .split('|')
        .filter_map(|cell| cell.trim().parse().ok())
        .collect();
    let (count, min, max) = (numbers[0], numbers[1], numbers[2]);
    assert!(
        count >= 40 * ROWS,
        "{count} rows, but 40 statements finished"
    );
    assert_eq!(count % ROWS, 0, "a statement was cut in half: {count} rows");
    assert_eq!((min, max), (1, count), "rows are missing in between");
    // After the normal open replayed the log, a second check finds nothing to replay.
    let check = rustdb(&["check", "kill.rdb"], &dir, b"");
    assert!(
        check.ok && !check.stdout.contains("log:"),
        "{}",
        check.stdout
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Phase 7: a process killed in the middle of `BEGIN … COMMIT` transactions keeps
/// every transaction it confirmed and no part of the one it was in.
#[test]
fn a_killed_process_keeps_whole_committed_transactions() {
    use std::io::{BufRead, BufReader};

    const PER_STATEMENT: i64 = 10;
    const PER_TRANSACTION: i64 = 5; // statements
    let dir = temp_dir("killed-txn");
    let setup = "CREATE TABLE t (id INTEGER PRIMARY KEY, s TEXT);\n";
    let run = rustdb(&["sql", "kill.rdb"], &dir, setup.as_bytes());
    assert!(run.ok, "{}", run.stderr);

    let mut child = Command::new(env!("CARGO_BIN_EXE_rustdb"))
        .args(["sql", "kill.rdb"])
        .current_dir(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let writer = std::thread::spawn(move || {
        let mut id = 0;
        for _ in 0..2000 {
            let mut sql = String::from("BEGIN;\n");
            for _ in 0..PER_TRANSACTION {
                let values: Vec<String> = (0..PER_STATEMENT)
                    .map(|_| {
                        id += 1;
                        format!("({id}, '{}')", "t".repeat(200))
                    })
                    .collect();
                sql.push_str(&format!("INSERT INTO t VALUES {};\n", values.join(", ")));
            }
            sql.push_str("COMMIT;\n");
            if stdin.write_all(sql.as_bytes()).is_err() {
                return;
            }
        }
    });
    // Kill it after 30 confirmed COMMITs, with more statements on their way.
    let mut committed = 0;
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    while committed < 30 {
        let line = lines.next().expect("the process ended early").unwrap();
        if line == "committed" {
            committed += 1;
        }
    }
    child.kill().unwrap();
    child.wait().unwrap();
    let _ = writer.join();

    let run = rustdb(
        &["sql", "kill.rdb"],
        &dir,
        b"SELECT COUNT(*), MIN(id), MAX(id) FROM t;\n",
    );
    assert!(run.ok, "{}", run.stderr);
    let numbers: Vec<i64> = run
        .stdout
        .lines()
        .find(|l| l.contains('|') && l.chars().any(|c| c.is_ascii_digit()))
        .unwrap_or_else(|| panic!("no result row in {}", run.stdout))
        .split('|')
        .filter_map(|cell| cell.trim().parse().ok())
        .collect();
    let (count, min, max) = (numbers[0], numbers[1], numbers[2]);
    let per_transaction = PER_STATEMENT * PER_TRANSACTION;
    assert!(
        count >= 30 * per_transaction,
        "{count} rows, but 30 COMMITs returned"
    );
    assert_eq!(
        count % per_transaction,
        0,
        "part of a transaction survived: {count} rows"
    );
    assert_eq!((min, max), (1, count), "rows are missing in between");
    let check = rustdb(&["check", "kill.rdb"], &dir, b"");
    assert!(check.ok, "{}{}", check.stdout, check.stderr);
    let _ = std::fs::remove_dir_all(&dir);
}
