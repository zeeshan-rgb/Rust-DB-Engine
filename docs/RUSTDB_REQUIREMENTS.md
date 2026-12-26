# RustDB Requirements

## Scope of the first releases

- Relational database using SQL.
- Disk persistence with in-memory caching.
- Row-oriented storage.
- Single machine.

## v0.1 (Phases 1-4)

| ID   | Requirement |
|------|-------------|
| F-01 | Create a database file and reopen it after a restart. |
| F-02 | Reject files with an invalid header or unsupported format version. |
| F-03 | Detect corrupted pages by checksum. |
| F-04 | Allocate, free and reuse pages. |
| F-05 | Store INTEGER, TEXT and BOOLEAN values, and NULL. |
| F-06 | Keep table definitions in a persistent catalog. |
| F-07 | Insert, read, update and delete thousands of records across multiple tables. |
| F-08 | Run the SQL defined in RUSTDB_SQL_SPECIFICATION.md. |

v0.1 limitation: no crash safety. A crash during a write may damage the database.

## v0.2 (Phases 5-8)

B+Tree indexes (unique and composite), write-ahead log and recovery, BEGIN/COMMIT/ROLLBACK,
concurrency control, query optimization and EXPLAIN.

## v1.0 (Phases 9-12)

TCP server, authentication, roles and permissions, TLS, audit log, backup and restore,
CLI, web Studio, Rust SDK, Python SDK, REST API.

## v2.0 (Phases 13-14)

JSON, full-text search, vectors, views, triggers, stored functions, replication,
sharding research.

## Quality requirements

- Every phase passes its tests before the next one starts.
- The file format is documented and versioned.
- Benchmarks and known limitations are documented.

## Not in scope for v1.0

Distributed operation, vector search, AI features. (Vector search came with Phase 13, after v1.0.)
