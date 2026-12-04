# RustDB Architecture

Status: draft for Phase 1 approval.

## Layers

    Applications      Rust SDK, Python SDK, REST API, CLI, Studio
    Server            TCP, protocol, authentication, sessions
    Core engine       SQL parser, binder, planner, executor,
                      transaction manager, index manager, catalog
    Storage engine    buffer pool, page manager, WAL, disk I/O
    Files             <name>.rdb (data), <name>.rdb-wal (log, Phase 6)

## Crates

Crates are added when their phase starts.

| Crate              | Responsibility                       | Phase |
|--------------------|--------------------------------------|-------|
| rustdb-common      | Errors, logging, shared constants    | 1     |
| rustdb-storage     | File header, pages, buffer pool      | 2     |
| rustdb-cli         | Command-line program (`rustdb`)      | 1     |
| rustdb-catalog     | Types, rows, table metadata          | 3     |
| rustdb-sql         | Lexer, parser, AST                   | 4     |
| rustdb-execution   | Binder, planner, executor            | 4     |
| rustdb-index       | B+Tree                               | 5     |
| rustdb-transaction | WAL, recovery, transactions, locking | 6-7   |
| rustdb-protocol    | Wire format                          | 9     |
| rustdb-server      | Network server                       | 9     |

## Dependency rules

- Dependencies point downward only: cli -> execution -> catalog -> storage -> common.
- Only rustdb-storage (and later rustdb-transaction, for the WAL) touches data files.
- No other database is used inside RustDB.
- Third-party crates are allowed for networking, logging, testing and serialization
  of non-core data. The storage format, SQL execution, indexes and transactions are our own.
- Async code (Tokio) stays in the server and protocol crates.

## Errors and logging

- Library code returns `rustdb_common::Result<T>`. It does not panic on bad input or bad files.
- Logging goes to stderr. `RUSTDB_LOG=1` enables it.

## Open decisions

| Decision                         | Needed by | Proposal                           |
|----------------------------------|-----------|------------------------------------|
| WAL design (redo only, or redo and undo) | Phase 6 | Redo only with serialized writer |
| Licence                          | Publishing | Owner to choose                   |
| One file per database            | Phase 2   | Yes                                |
