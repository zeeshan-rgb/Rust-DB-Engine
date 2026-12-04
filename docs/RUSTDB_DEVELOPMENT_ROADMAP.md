# RustDB Development Roadmap

Every phase follows: architecture, specification, implementation, tests, code review,
documentation, approval. A phase starts only after the previous one is approved.

| Phase | Name                                 | Milestone | Status      |
|-------|--------------------------------------|-----------|-------------|
| 0     | Rust preparation                     | 1         | Owner       |
| 1     | Project foundation                   | 1         | Done        |
| 2     | Storage engine                       | 1         | Next        |
| 3     | Records and catalog                  | 1         | Not started |
| 4     | SQL query engine                     | 1 (v0.1)  | Not started |
| 5     | Indexing                             | 2         | Not started |
| 6     | WAL and crash recovery               | 2         | Not started |
| 7     | Transactions and concurrency         | 2         | Not started |
| 8     | Query optimization                   | 2 (v0.2)  | Not started |
| 9     | Server and networking                | 3         | Not started |
| 10    | Security                             | 3         | Not started |
| 11    | Backup and administration            | 3         | Not started |
| 12    | CLI, Studio, SDKs                    | 3 (v1.0)  | Not started |
| 13    | Advanced data and AI                 | 4         | Not started |
| 14    | Production hardening, replication    | 4 (v2.0)  | Not started |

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

## First real milestone

Create a database file, save records in it, close RustDB, reopen it and read the records back.
