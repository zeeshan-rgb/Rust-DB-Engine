# RustDB

An independent relational database engine written in Rust: its own storage format,
SQL engine, indexes and transactions.

[![CI](https://github.com/zeeshan-rgb/Rust-DB-Engine/actions/workflows/ci.yml/badge.svg)](https://github.com/zeeshan-rgb/Rust-DB-Engine/actions/workflows/ci.yml)

Status: **Phase 2 (storage engine) complete**. RustDB can store pages in its own file
format and detect damage. Phase 3 (records and catalog) is next; SQL comes in Phase 4.

## Build and test

    cargo build
    cargo test --workspace
    cargo run -p rustdb-cli -- --version
    cargo run -p rustdb-cli -- create company.rdb
    cargo run -p rustdb-cli -- info company.rdb
    cargo run -p rustdb-cli -- check company.rdb

## Layout

    crates/rustdb-common   errors, logging, shared constants
    crates/rustdb-storage  pages, database file, free pages, buffer pool
    crates/rustdb-cli      the `rustdb` program
    docs/                  architecture, requirements, file format, SQL, roadmap, test plan

Other crates (storage, catalog, sql, execution, index, transaction, protocol, server)
are added in the phase that needs them; see docs/RUSTDB_DEVELOPMENT_ROADMAP.md.

## Conventions

- `cargo fmt` and `cargo clippy --workspace -- -D warnings` before every commit.
- Library code returns `rustdb_common::Result`; no `unwrap()` outside tests.
- Every change to the file format updates docs/RUSTDB_STORAGE_FORMAT.md and its version.
- No other database is used inside RustDB.

## Licence

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or [MIT licence](LICENSE-MIT),
at your option. Unless you state otherwise, any contribution you submit for inclusion in
RustDB is dual-licensed as above, without any additional terms or conditions.
