# RustDB Development Roadmap

Every phase follows: architecture, specification, implementation, tests, code review,
documentation, approval. A phase starts only after the previous one is approved.

| Phase | Name                                 | Milestone | Status      |
|-------|--------------------------------------|-----------|-------------|
| 0     | Rust preparation                     | 1         | Owner       |
| 1     | Project foundation                   | 1         | Done        |
| 2     | Storage engine                       | 1         | Done        |
| 3     | Records and catalog                  | 1         | Done        |
| 4     | SQL query engine (and 4b)            | 1 (v0.1)  | Done        |
| 5     | Indexing                             | 2         | Done        |
| 6     | WAL and crash recovery               | 2         | Done        |
| 7     | Transactions and concurrency         | 2         | Done        |
| 8     | Query optimization                   | 2 (v0.2)  | Done        |
| 9     | Server and networking                | 3         | Done        |
| 10    | Security                             | 3         | Done        |
| 11    | Backup and administration            | 3         | Done        |
| 12    | CLI, Studio, SDKs                    | 3 (v1.0)  | Done        |
| 13    | Advanced data and AI                 | 4         | Done        |
| 14    | Production hardening, replication    | 4 (v2.0)  | Done        |

## Phase 1 checklist

- [x] Design documents drafted
- [x] Cargo workspace with rustdb-common and rustdb-cli
- [x] Error type and logging
- [x] Local git repository
- [x] Rust toolchain installed on D: (stable 1.100.1, GNU, in D:\Rust)
- [x] `cargo build`, `cargo test`, `cargo clippy` and `cargo fmt --check` pass
- [x] GitHub repository created: https://github.com/zeeshan-rgb/Rust-DB-Engine
- [x] CI (GitHub Actions): format, clippy, build and test on Linux and Windows
- [x] Licence: MIT OR Apache-2.0
- [x] Design decisions approved (page header, CREATE DATABASE, recovery log, licence)

Phase 1 complete on 2026-12-04.

## Phase 2 checklist

Design: [phase2/STORAGE_ENGINE_DESIGN.md](phase2/STORAGE_ENGINE_DESIGN.md). Crate: `rustdb-storage`.

- [x] Database file creation (`DiskManager::create`, refuses to overwrite)
- [x] Database file header (page 0: magic, version, page size, page count, free list, catalog root)
- [x] Page management with 24-byte page headers
- [x] Page allocation (reuses free pages, otherwise grows the file)
- [x] Page reading and writing
- [x] Serialization of headers and pages (little-endian helpers)
- [x] Free-page management (linked free list, double-free check)
- [x] Buffer pool (least recently used eviction, writes changed pages back)
- [x] Page integrity checks (CRC-32 per page, page number check, `verify`)
- [x] CLI: `rustdb create`, `rustdb info`, `rustdb check`
- [x] Acceptance tests: write, close, reopen, read the same data; damaged header,
      damaged page, misplaced page, truncated and foreign files are rejected
- [x] Audit and hardening: [phase2/PHASE2_AUDIT_REPORT.md](phase2/PHASE2_AUDIT_REPORT.md)
      (8 defects fixed, 48 tests added, crash simulation, Page LSN and Phase 6 design)
- [x] Phase approval (owner), 2026-12-04

Phase 2 complete on 2026-12-04.

## Phase 3 checklist

Design: [phase3/RECORDS_AND_CATALOG_DESIGN.md](phase3/RECORDS_AND_CATALOG_DESIGN.md).
Crate: `rustdb-catalog`.

- [x] Design note drafted
- [x] Design decisions D1–D4 approved (owner), 2026-12-05; D1 changed to "enforce now" on 2026-12-06
- [x] Data types and values (INTEGER, TEXT, BOOLEAN, NULL)
- [x] Row serialization and deserialization
- [x] Slotted pages
- [x] Table heap: insert, get, update, delete, scan; row identifiers
- [x] Catalog: create, drop, list tables; persisted
- [x] `Database` API and `rustdb tables` command; example `cargo run -p rustdb-catalog --example company`
- [x] Acceptance: 3 tables × 5,000 rows survive a restart; updates, deletes and
      dropped tables persist; random operations match a model across restarts
- [x] File format documented: [RUSTDB_STORAGE_FORMAT.md §9](RUSTDB_STORAGE_FORMAT.md)
- [x] Architecture review and hardening, 2026-12-06:
      [phase3/PHASE3_HARDENING_REPORT.md](phase3/PHASE3_HARDENING_REPORT.md)
      (row-id generations, PRIMARY KEY uniqueness, catalog size limit, adding nullable
      columns, full slotted-page validation, chain checks, `check_tables`, `table_stats`)
- [x] Phase approval (owner), 2026-12-06

Phase 3 complete on 2026-12-06.

Not in Phase 3 (by decision): rows larger than one page, reusing free space across
pages, crash atomicity (Phase 6), snapshot isolation for scans (Phase 7), indexed
PRIMARY KEY lookups (Phase 5), DEFAULT values and adding NOT NULL columns.

## Phase 4 checklist

Design: [phase4/SQL_ENGINE_DESIGN.md](phase4/SQL_ENGINE_DESIGN.md). Crates: `rustdb-sql`,
`rustdb-execution`.

- [x] Design note drafted
- [x] Design decisions D1–D6 approved (owner), 2026-12-06; SQL specification approved
- [x] Step 1: `rustdb-sql` (tokens, lexer, AST, parser). `Error::Syntax` was added here,
  ahead of step 2, because the lexer and parser report it. Audited and hardened
  ([phase4/STEP1_AUDIT_REPORT.md](phase4/STEP1_AUDIT_REPORT.md)): deep input was a stack
  overflow, now a syntax error (limits: 128 tree levels, 32 brackets).
- [x] Step 2: `Error::Constraint` ("constraint violated: ..."). The catalog now reports
  a NULL in a NOT NULL column and a duplicate PRIMARY KEY as `Constraint`; a wrong
  value count or type stays `InvalidInput`, and a stored row that breaks a rule is
  still `Corrupt` in `check_tables`.
- [x] Step 3: binder and expression evaluation (new crate `rustdb-execution`:
  `binder`, `expr`). `AND`/`OR` stop early, left to right.
- [x] Step 4: planner, executor (pull-based operators), session, check-first
  INSERT/UPDATE/DELETE. An UPDATE that moves a key onto another changed row is refused
  before writing (needs Phase 7).
- [x] Step 5: `rustdb sql [FILE]` shell (interactive, or piped scripts that stop at the
  first error), dot commands `.open .tables .schema .help .quit`, script tests with
  expected output, model test, acceptance test through the program in two processes,
  docs
- [x] Phase approval (owner), 2026-12-06, after trying the shell; SQL key errors were
  reworded first (a7389c6) so they name the key, not a storage address

## Phase 4b checklist

Three parts, each designed and approved separately: GROUP BY and aggregates, JOIN,
subqueries.

- [x] Part 1 design note: [phase4b/GROUP_BY_DESIGN.md](phase4b/GROUP_BY_DESIGN.md)
- [x] Part 1 decisions D1–D8 approved (owner), 2026-12-06: all recommendations, option (a)
- [x] Part 1 step 1: `rustdb-sql` keywords GROUP and HAVING, `Expr::Call` with
  `CallArgs` (`COUNT(*)`, `f(a, b)`), `Select.group_by` and `Select.having`; calls
  count toward the bracket limit. Until step 2 the binder answers "not implemented
  yet" for calls and grouping.
- [x] Part 1 step 2: binder: grouping rules, group-row binding, deduplicated
  aggregate calls, HAVING, ORDER BY aliases (D4; sort keys are now expressions)
- [x] Part 1 step 3: executor: Aggregate plan step and hash-aggregation operator,
  HAVING filter, optional row ids on operator rows, end-to-end tests
- [x] Part 1 step 4: script test 06_group_by, grouped model test, acceptance queries,
  SQL specification section, README
- [x] Part 1 approval (owner), 2026-12-06 (built in a4177041 and earlier steps, CI green)
- [x] Part 2 design note: [phase4b/JOIN_DESIGN.md](phase4b/JOIN_DESIGN.md)
- [x] Part 2 decisions D1–D8 approved (owner), 2026-12-06: all recommendations
- [x] Part 2 step 1: `rustdb-sql`: `.` token, keywords JOIN INNER LEFT OUTER CROSS ON,
  `FromClause`/`TableRef`/`Join`, `ColumnRef` (qualified names) in expressions,
  GROUP BY and ORDER BY, `t.*`, 16-table limit; RIGHT/FULL/NATURAL/USING refused by
  name. Until step 2 the binder answers "not implemented yet" for join syntax.
- [x] Part 2 step 2: binder: FROM scope over all tables, alias rules (D4), unqualified
  and qualified names (D5), ON scope and type, `*` and `t.*` (D7), qualified GROUP BY
  and ORDER BY; `BoundSelect.from`. Until step 3 the executor answers "not implemented
  yet" for joins (until step 3).
- [x] Part 2 step 3: planner and executor: left-deep `NestedLoopJoin` for INNER, LEFT
  and CROSS, plan Display, end-to-end join tests. All joins run.
- [x] Part 2 step 4: hash join (D6) for ON conditions with column = column equalities
  between the two sides; one operator for both algorithms; tests that both give the
  same rows in the same order.
- [x] Part 2 step 5: script test 07_joins, model test with a second table and random
  joins, acceptance joins in a third process, SQL specification and README; parser
  fix for RIGHT/FULL/NATURAL/USING after an alias.
- [x] Part 2 approval (owner), 2026-12-06 (built in b4b8b50 and earlier steps, CI green)
- [x] Part 3 design note: [phase4b/SUBQUERY_DESIGN.md](phase4b/SUBQUERY_DESIGN.md)
- [x] Part 3 decisions D1–D8 (owner), 2026-12-06: all as recommended
- [x] Part 3 step 1: parser (subqueries, EXISTS, IN, INSERT ... SELECT)
- [x] Part 3 step 2: evaluation context (`Env`), no change in behaviour
- [x] Part 3 step 3: binder (outer scopes, correlation), IN lists run
- [x] Part 3 step 4: executor (subqueries run, INSERT ... SELECT)
- [x] Part 3 step 5: script, model and acceptance tests; specification
- [x] Part 3 approval (owner), 2026-12-06 (built in 8871f4c and earlier steps, CI green)

Phase 4b complete on 2026-12-06.

## Phase 5 checklist

Design: [phase5/INDEX_DESIGN.md](phase5/INDEX_DESIGN.md). New crate: `rustdb-index`.

- [x] Design note drafted
- [x] Decisions D1–D11 approved (owner), 2026-12-06: all as recommended
- [x] Step 1: `rustdb-index`: node pages, B+Tree (search, insert, delete, range
  cursor, bulk build, check); key encoding in `rustdb-catalog::key`; page type 5
- [x] Step 2: format version 2, index catalog records, `rustdb upgrade`;
  `Database` maintains indexes, PRIMARY KEY lookups through the index, REINDEX,
  index checks
- [x] Step 3: SQL `CREATE [UNIQUE] INDEX`, `DROP INDEX`, `REINDEX`, `EXPLAIN`; unique
  checks through indexes; `.schema` shows indexes
- [x] Step 4: planner index choice and `IndexScan`
- [x] Step 5: script, model and acceptance tests, benchmark, specification and docs
- [x] Phase approval (owner), 2026-12-22 (built in e990039 and earlier steps, CI green)

Phase 5 complete on 2026-12-22.

## Phase 6 checklist

Design: [phase6/WAL_DESIGN.md](phase6/WAL_DESIGN.md).

- [x] Design note drafted
- [x] Decisions D1–D10 approved (owner), 2026-12-22: all as recommended
- [x] Step 1: file interface, simulated disk, log module
- [x] Step 2: `BufferPool` transactions, commit, recovery, checkpoints, format 3, upgrade
- [x] Step 3: transactions around statements and `Database` calls; read-only replay
- [x] Step 4: crash tests on SQL workloads, killed-process test, mutation check (19 of
  20 caught; the survivor cannot change a result, see the design note §14), benchmark
  ([phase6/BENCHMARKS.md](phase6/BENCHMARKS.md)), specification and docs. One defect
  found and fixed on the way (design note §14).
- [x] Phase approval (owner), 2026-12-23, after a crash demo with a killed process
  (built in e836b91 and earlier steps, CI green)

Phase 6 complete on 2026-12-23.

## Phase 7 checklist

Design: [phase7/TRANSACTIONS_DESIGN.md](phase7/TRANSACTIONS_DESIGN.md). New crate:
`rustdb-transaction`. No file format change.

- [x] Design note drafted
- [x] Decisions D1–D9 approved (owner), 2026-12-23: all as recommended
- [x] Step 1: statement marks and committed view in `BufferPool` and `Database`
  (1006302, 40fce46)
- [x] Step 2: `BEGIN`/`COMMIT`/`ROLLBACK`, statement undo, key-move UPDATE, shell
  (1434e64)
- [x] Step 3: `rustdb-transaction`: `Engine`, writer token, busy timeout, sessions
  (d69c199)
- [x] Step 4: crash and killed-process tests, mutation check, benchmark
  ([phase7/BENCHMARKS.md](phase7/BENCHMARKS.md)), docs
- [x] Phase approval (owner), 2026-12-23 (built in d507fcd and earlier steps, CI green)

Phase 7 complete on 2026-12-23.

## Phase 8 checklist

Design: [phase8/OPTIMIZER_DESIGN.md](phase8/OPTIMIZER_DESIGN.md).

- [x] Design note drafted
- [x] Decisions D1–D8 approved (owner), 2026-12-23: all as recommended
- [x] Step 1: faster table scan, cost constants
- [x] Step 2: `ANALYZE`, statistics records, file format 4 and upgrade
- [x] Step 3: estimates, scan or index by cost, IN lists, EXPLAIN with estimates
- [x] Step 4: early filters, index join, join order
- [x] Step 5: ORDER BY through an index, top-N, MIN and MAX, `EXPLAIN ANALYZE`
- [x] Step 6: model test with forced plans, mutation check, benchmark, docs
- [x] Phase approval (owner), 2026-12-24 (built in b61eee1 and earlier steps, CI green)

Phase 8 complete on 2026-12-24.

## Phase 9 checklist

Design: [phase9/SERVER_DESIGN.md](phase9/SERVER_DESIGN.md).

- [x] Design note drafted
- [x] Decisions D1–D9 approved (owner), 2026-12-25: all as recommended
- [x] Step 1: fair engine lock, statements that can be stopped
- [x] Step 2: protocol messages and limits
- [x] Step 3: server and client
- [x] Step 4: `rustdb serve`, `rustdb connect`, Ctrl+C
- [x] Step 5: network model test, killed server, mutation check, benchmark, docs
- [x] Phase approval (owner), 2026-12-26 (built in 6bca5fa and earlier steps, CI green)

Phase 9 complete on 2026-12-26.

## Phase 10 checklist

Design: [phase10/SECURITY_DESIGN.md](phase10/SECURITY_DESIGN.md).

- [x] Design note written; decisions D1–D8 taken as recommended, because the owner asked for
  Phases 9 and 10 in one go
- [x] Step 1: users, rights and password hashes: records, file format 5, SQL
- [x] Step 2: login over the network, rights checked for every statement
- [x] Step 3: TLS, audit log, other computers
- [x] Step 4: attack tests, mutation check, docs
- [x] D1–D8 and phase approved (owner), 2026-12-26 (built in 2c95e98 and earlier steps)

Phase 10 complete on 2026-12-26.

## Phase 11 checklist

Design: [phase11/BACKUP_DESIGN.md](phase11/BACKUP_DESIGN.md).

- [x] Design note written
- [x] Decisions D1–D9 approved (owner), 2026-12-26
- [x] Step 1: copying a running database, `rustdb backup` and `restore`
- [x] Step 2: `BACKUP` on a server, automatic backups
- [x] Step 3: `dump` and `compact`
- [x] Step 4: `SHOW STATUS`, `SHOW SESSIONS`, `STOP SESSION`
- [x] Step 5: crash tests, mutation check, benchmark, guide, docs
- [x] Phase approval (owner), 2026-12-26

Phase 11 complete on 2026-12-26.

## Phase 12 checklist

Design: [phase12/TOOLS_DESIGN.md](phase12/TOOLS_DESIGN.md).

- [x] Design note written; decisions D1–D10 taken as recommended, because the owner asked for
  Phases 12 and 13 in one go
- [x] Step 1: values for `?`, protocol 2, SHOW TABLES, COLUMNS and INDEXES
- [x] Step 2: JSON, HTTP server, REST API
- [x] Step 3: Studio
- [x] Step 4: Rust and Python SDKs
- [x] Step 5: command line
- [x] Step 6: mutation check, guide, docs
- [x] Phase approval: given in advance (owner), 2026-12-26 (built in 537b915, CI green)

Phase 12 complete on 2026-12-26.

## Phase 13 checklist

Design: [phase13/ADVANCED_DESIGN.md](phase13/ADVANCED_DESIGN.md).

- [x] Design note written; decisions D1–D8 taken as recommended (as above)
- [x] REAL, JSON and VECTOR, file format 6 and upgrade, protocol 3
- [x] Functions, CAST, AVG
- [x] Full-text search and index; exact vector search
- [x] Views, triggers, functions made in SQL
- [x] Server, REST API, Studio, SDKs, shell, dump and compact know all of it
- [x] Mutation check, benchmark, docs
- [x] Phase approval: given in advance (owner), 2026-12-26 (built in 768404f to 8975a79, CI green)

Phase 13 complete on 2026-12-26.

## Phase 14 checklist

- [x] Design note written; decisions D1 to D12 approved 2026-12-26
- [x] Long SELECTs let others go on
- [x] File format 7, history of changes, restore to any moment
- [x] Copies: `rustdb follow`, `PROMOTE`, status; protocol 4
- [x] Fuzzing on GitHub, long mixed run, review
- [x] Mutation check, benchmarks, guide, sharding study
- [x] Version 2.0.0 and a prepared release draft (publishing it is the owner's step)
- [x] Phase approval (owner), 2026-12-26 (built in a3679e2 to dead3c9, CI green)

Phase 14 complete on 2026-12-26. It was the last phase of this roadmap.

## First real milestone

Create a database file, save records in it, close RustDB, reopen it and read the records back.
