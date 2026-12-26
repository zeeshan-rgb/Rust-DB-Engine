# RustDB

An independent relational database engine written in Rust: its own storage format,
SQL engine, indexes and transactions.

[![CI](https://github.com/zeeshan-rgb/Rust-DB-Engine/actions/workflows/ci.yml/badge.svg)](https://github.com/zeeshan-rgb/Rust-DB-Engine/actions/workflows/ci.yml)

**Start here:** the [user guide](docs/USER_GUIDE.md) goes from the first database to backups and
copies; the [demo guide](docs/DEMO_GUIDE.md) shows it all in 15 minutes.

Version 2.0.1: all [14 phases](docs/RUSTDB_DEVELOPMENT_ROADMAP.md) are built.
RustDB stores tables and rows in
its own file format, keeps them across restarts and detects damage, and runs SQL
(CREATE/DROP TABLE, INSERT ... VALUES and INSERT ... SELECT, SELECT with
INNER/LEFT/CROSS joins, WHERE, GROUP BY, HAVING, COUNT/SUM/MIN/MAX, ORDER BY and
LIMIT, subqueries with IN, EXISTS and as values, IN lists, UPDATE, DELETE) from the
`rustdb sql` shell. Since Phase 5 every PRIMARY KEY has a B+Tree index, `CREATE [UNIQUE] INDEX`, `DROP INDEX`,
`REINDEX` and `EXPLAIN` work, unique keys are checked through the indexes, and queries
on one table use them ([benchmark](docs/phase5/BENCHMARKS.md)). Since Phase 6 every
statement is a transaction: a write-ahead log (`<name>.rdb-wal`, next to the database)
is forced to disk before a statement returns, so a statement that returned survives a
crash or power loss, and one that did not finish leaves nothing
([design](docs/phase6/WAL_DESIGN.md), [benchmark](docs/phase6/BENCHMARKS.md)).
Since Phase 7 `BEGIN … COMMIT` groups statements into one transaction (`ROLLBACK`
drops them all; a failed statement inside is undone on its own), and several sessions
can share one open database: one writer at a time, readers see the last commit and
never wait ([design](docs/phase7/TRANSACTIONS_DESIGN.md),
[benchmark](docs/phase7/BENCHMARKS.md)). Phase 8 adds a
query optimizer: `ANALYZE` counts what is in the tables, the planner then takes the
cheapest plan (scan or index, join method, join order), and `EXPLAIN ANALYZE` shows what
each step really did ([design](docs/phase8/OPTIMIZER_DESIGN.md),
[benchmark](docs/phase8/BENCHMARKS.md)). Phase 9 adds a
server: `rustdb serve` lets many programs use one database at once through
`rustdb connect` ([design](docs/phase9/SERVER_DESIGN.md),
[protocol](docs/RUSTDB_PROTOCOL.md), [benchmark](docs/phase9/BENCHMARKS.md)). Phase 10
adds users, rights per table, encrypted connections and an audit log
([design](docs/phase10/SECURITY_DESIGN.md), [guide](docs/phase10/SECURITY_GUIDE.md)). Phase 11
adds backups while clients work, restore, dump, compact and
statements for administrators ([design](docs/phase11/BACKUP_DESIGN.md),
[guide](docs/phase11/ADMIN_GUIDE.md), [benchmark](docs/phase11/BENCHMARKS.md)). Phase 12
adds a browser Studio, a REST API and clients for Rust and Python
([guide](docs/phase12/WEB_GUIDE.md), [design](docs/phase12/TOOLS_DESIGN.md)). Phase 13 adds
fractional numbers, JSON, full-text search, vector search, views, triggers and functions
([design](docs/phase13/ADVANCED_DESIGN.md), [benchmark](docs/phase13/BENCHMARKS.md)). Phase 14
adds copies on other computers that can take over, a way back to any moment, long queries
that let others go on, and fuzzing ([guide](docs/phase14/OPERATIONS_GUIDE.md),
[design](docs/phase14/PRODUCTION_DESIGN.md), [benchmark](docs/phase14/BENCHMARKS.md)). The SQL
supported is in
[docs/RUSTDB_SQL_SPECIFICATION.md](docs/RUSTDB_SQL_SPECIFICATION.md).

## Build and test

    cargo build
    cargo test --workspace
    cargo run -p rustdb-cli -- --version
    cargo run -p rustdb-cli -- create company.rdb
    cargo run -p rustdb-cli -- info company.rdb
    cargo run -p rustdb-cli -- check company.rdb
    # files made before version 2.0 (format 1 to 6): back up, then convert once
    cargo run -p rustdb-cli -- upgrade old.rdb

    # a database with two tables, made through the Rust API
    cargo run -p rustdb-catalog --example company -- demo.rdb
    cargo run -p rustdb-cli -- tables demo.rdb

    # SQL: interactive at a terminal (.help lists the shell commands) ...
    cargo run -p rustdb-cli -- sql shop.rdb
    # ... or a script piped in: stops at the first error, exit code 1 if one failed
    cargo run -p rustdb-cli -- sql shop.rdb < script.sql

    # a checked copy, also of a database that is served (see the guide)
    cargo run -p rustdb-cli -- backup shop.rdb shop-backup.rdb

    # several programs at once: serve the file in one window, connect in others
    cargo run -p rustdb-cli -- serve shop.rdb
    cargo run -p rustdb-cli -- connect

    # keep every change, go back to a moment, keep a copy (see the operations guide)
    cargo run -p rustdb-cli -- serve shop.rdb --history shop-history
    cargo run -p rustdb-cli -- restore shop-backup.rdb before.rdb --history shop-history --until 10m
    cargo run -p rustdb-cli -- follow shop-copy.rdb --from 127.0.0.1 --listen :4748

    # in the browser: prints an address to open
    cargo run -p rustdb-cli -- studio shop.rdb

    rustdb> CREATE TABLE people (id INTEGER PRIMARY KEY, name TEXT NOT NULL, age INTEGER);
    created table people
    rustdb> INSERT INTO people VALUES (1, 'ada', 36), (2, 'bob', NULL);
    2 rows affected
    rustdb> SELECT name, age + 1 AS next FROM people ORDER BY age DESC;
    name | next
    -----+-----
    ada  |   37
    bob  | NULL
    (2 rows)
    rustdb> SELECT COUNT(*), COUNT(age), MAX(age) FROM people;
    COUNT(*) | COUNT(age) | MAX(age)
    ---------+------------+---------
           2 |          1 |       36
    (1 row)

## Layout

    crates/rustdb-common     errors, logging, shared constants
    crates/rustdb-storage    pages, database file, free pages, buffer pool
    crates/rustdb-catalog    data types, rows, slotted pages, table heaps, catalog, Database
    crates/rustdb-index      B+Tree indexes
    crates/rustdb-sql        SQL lexer, syntax tree, parser
    crates/rustdb-transaction  Engine and connections: one writer, busy timeout, readers
    crates/rustdb-execution  binder, expressions, planner, executor, permissions, Session
    crates/rustdb-protocol   network messages, encryption, the client
    crates/rustdb-server     many clients on one database
    crates/rustdb-web        REST API and Studio
    crates/rustdb-client     client for Rust programs
    crates/rustdb-cli        the `rustdb` program and its SQL shell
    crates/rustdb-fuzz       random and damaged input for every reader (fuzz/: the same with libFuzzer)
    sdk/python               client for Python programs
    docs/                    architecture, requirements, file format, SQL, roadmap, test plan

## Conventions

- `cargo fmt` and `cargo clippy --workspace -- -D warnings` before every commit.
- Library code returns `rustdb_common::Result`; no `unwrap()` outside tests.
- Every change to the file format updates docs/RUSTDB_STORAGE_FORMAT.md and its version.
- No other database is used inside RustDB.

## Licence

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or [MIT licence](LICENSE-MIT),
at your option. Unless you state otherwise, any contribution you submit for inclusion in
RustDB is dual-licensed as above, without any additional terms or conditions.
