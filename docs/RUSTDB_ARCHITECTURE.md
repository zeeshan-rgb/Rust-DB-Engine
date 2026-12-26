# RustDB Architecture

Status: draft for Phase 1 approval.

## Layers

    Applications      Rust SDK, Python SDK, REST API, CLI, Studio
    Server            TCP, protocol, authentication, sessions
    Core engine       SQL parser, binder, planner, executor,
                      transaction manager, index manager, catalog
    Storage engine    buffer pool, page manager, WAL, disk I/O
    Files             <name>.rdb (data), <name>.rdb-wal (log, since Phase 6)

## Crates

Crates are added when their phase starts.

| Crate              | Responsibility                       | Phase |
|--------------------|--------------------------------------|-------|
| rustdb-common      | Errors, logging, shared constants    | 1     |
| rustdb-storage     | File header, pages, buffer pool; WAL, recovery, checkpoints (Phase 6, inside the buffer pool: [design D3](phase6/WAL_DESIGN.md)) | 2, 6 |
| rustdb-fuzz        | Test tool: feeds random and damaged input to every reader; `fuzz/` runs the same targets with libFuzzer | 14 |
| rustdb-cli         | Command-line program (`rustdb`)      | 1     |
| rustdb-catalog     | Types, rows, table metadata; copying, compacting and dumping a database ([design](phase11/BACKUP_DESIGN.md)); words of full-text indexes, records of views, triggers and functions | 3, 11, 13 |
| rustdb-sql         | Lexer, parser, AST                   | 4     |
| rustdb-execution   | Binder, planner, executor, sessions, permission checks ([design](phase10/SECURITY_DESIGN.md)); functions, search, views and triggers ([design](phase13/ADVANCED_DESIGN.md)) | 4, 13 |
| rustdb-index       | B+Tree                               | 5     |
| rustdb-transaction | `Engine`: sessions sharing one database, the writer token (one writer from BEGIN to COMMIT), busy timeout, readers on the last commit ([design](phase7/TRANSACTIONS_DESIGN.md)). Statement marks and the committed view live in rustdb-storage and rustdb-catalog. | 7     |
| rustdb-protocol    | Network messages, their bytes, and the client ([protocol](RUSTDB_PROTOCOL.md)) | 9     |
| rustdb-server      | Many clients on one open database: connections, limits, clean stop ([design](phase9/SERVER_DESIGN.md)), backups and administration | 9, 11 |
| rustdb-web         | REST API and Studio, as sessions of the server ([design](phase12/TOOLS_DESIGN.md)) | 12    |
| rustdb-client      | SDK for Rust programs; the one for Python is in `sdk/python` | 12    |

## Dependency rules

- Dependencies point downward only: cli -> web -> server -> protocol -> execution ->
  transaction -> catalog -> index -> storage -> common.
- Only rustdb-storage touches data files and their logs.
- No other database is used inside RustDB.
- Third-party crates are allowed for networking, logging, testing and serialization
  of non-core data. The storage format, SQL execution, indexes and transactions are our own.
- `rustdb-fuzz` and `fuzz/` are for tests; nothing depends on them.
- No async code: the server uses threads (Phase 9 D2).

## History, restore and copies (Phase 14)

A commit goes to the log, then (with `--history`) as changed bytes to the history of changes in
rustdb-storage, from which the server sends it to copies. `BufferPool::apply` repeats such a
commit on a copy or backup as an ordinary logged transaction, so its crashes are recovered
like any other. See the [design](phase14/PRODUCTION_DESIGN.md) and the
[file format](RUSTDB_STORAGE_FORMAT.md) §11.

## Errors and logging

- Library code returns `rustdb_common::Result<T>`. It does not panic on bad input or bad files.
- Logging goes to stderr. `RUSTDB_LOG=1` enables it.

## Decisions (approved 2026-12-04)

| Decision          | Choice |
|-------------------|--------|
| Database files    | One file per database. `CREATE DATABASE x` creates `x.rdb`. |
| Page header       | 24 bytes, including an 8-byte log sequence number (set by the log since Phase 6). |
| Recovery log      | Redo-only write-ahead log with a single writer at a time. Changes from unfinished transactions never reach the data file, so recovery only replays committed changes. More concurrency may come later, after recovery is proven. |
| Licence           | MIT OR Apache-2.0, at the user's option. |
