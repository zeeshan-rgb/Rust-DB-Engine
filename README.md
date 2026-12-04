# RustDB

An independent relational database engine written in Rust: its own storage format,
SQL engine, indexes and transactions.

Status: **Phase 1 (project foundation)**. Nothing stores data yet.

## Build and test

    cargo build
    cargo test --workspace
    cargo run -p rustdb-cli -- --version

## Layout

    crates/rustdb-common   errors, logging, shared constants
    crates/rustdb-cli      the `rustdb` program
    docs/                  architecture, requirements, file format, SQL, roadmap, test plan

Other crates (storage, catalog, sql, execution, index, transaction, protocol, server)
are added in the phase that needs them; see docs/RUSTDB_DEVELOPMENT_ROADMAP.md.

## Conventions

- `cargo fmt` and `cargo clippy --workspace -- -D warnings` before every commit.
- Library code returns `rustdb_common::Result`; no `unwrap()` outside tests.
- Every change to the file format updates docs/RUSTDB_STORAGE_FORMAT.md and its version.
- No other database is used inside RustDB.
