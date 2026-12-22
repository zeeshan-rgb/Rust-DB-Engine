# Phase 6 — Benchmark

What the write-ahead log costs. Made on 2026-12-22 with the same program as Phase 5
(`crates/rustdb-execution/examples/index_bench.rs`, which gained a `commits N` mode),
built twice in release mode: **before** is commit 6239eff (the end of Phase 5, no log)
and **after** is Phase 6. One laptop: Intel Core i7-8565U (1.80 GHz), 16 GB of memory,
Windows 11, Rust 1.100.1, the default cache of 256 pages. One run of each
unless said; Phase 5 already saw the same load vary from 20 to 37 seconds between
runs, so read these as orders of magnitude. Nothing is claimed for other machines.

```text
cargo run --release -p rustdb-execution --example index_bench commits 1000
cargo run --release -p rustdb-execution --example index_bench
```

## One statement, one commit

1,000 one-row `INSERT` statements into a table with a PRIMARY KEY. Each is its own
transaction; since Phase 6 each writes its pages to the log and forces the log to disk
(fsync) before it returns (decision D4).

| | Before | After |
|---|---:|---:|
| First run | 52 ms (0.05 ms each) | 513 ms (0.51 ms each) |
| Second run | 74 ms (0.07 ms each) | 576 ms (0.58 ms each) |

A small statement is now about **8 to 10 times slower**, and almost all of the
difference is the fsync: one measured 0.33 ms on this laptop before Phase 6 began.
This is the price of "a statement that returned survives a power loss". A setting
that trades that promise for speed (fsync every few milliseconds) is possible later,
as an explicit choice (D4).

## Loading 100,000 rows

100 rows per `INSERT`, so 1,000 statements and 1,000 commits.

| Table | Before | After |
|---|---:|---:|
| no index | 0.48 s | 1.72 s |
| PRIMARY KEY (ids in scattered order) | 15.5 s | 19.8 s |
| then `CREATE INDEX` on (customer, amount) | 0.28 s | 0.20 s |

Without an index the load is about 3.6 times slower: every page an INSERT changes is
written twice, once to the log and later to the data file, and each statement waits
for its fsync. With the PRIMARY KEY the extra cost (about 4 seconds, 27%) is small
next to the index work itself, and inside the run-to-run variation Phase 5 measured.
CREATE INDEX is one transaction and showed no extra cost.

## Queries

Reads do not touch the log, so queries should cost the same. They did, within the
variation between runs (median of 11 runs, as in Phase 5; one run for the NOT EXISTS
table scan):

| WHERE | Rows | Before: scan | Before: index | After: scan | After: index |
|-------|-----:|-----:|-----:|-----:|-----:|
| `id = 4242` | 1 | 259 ms | 0.05 ms | 184 ms | 0.04 ms |
| `customer = 77` | 100 | 413 ms | 0.76 ms | 257 ms | 0.42 ms |
| `customer = 77 AND amount >= 900` | 49 | 387 ms | 0.34 ms | 462 ms | 0.48 ms |
| `id >= 50000 AND id < 51000` | 1,000 | 362 ms | 25 ms | 486 ms | 32 ms |
| `id >= 50000` | 50,000 | 294 ms | 1,320 ms | 371 ms | 1,270 ms |
| `id >= 0` | 100,000 | 315 ms | 3,520 ms | 241 ms | 2,470 ms |
| customers with `NOT EXISTS` an order | 10 | 4.3 s | 80 ms | 3.6 s | 64 ms |

The Phase 5 finding stands: a wide range is slower through an index than by a table
scan. That is for the cost-based planner of Phase 8.

## Not measured

The size of the log, the time a checkpoint takes, and recovery time after a crash
were not measured. The log is emptied by a checkpoint whenever it passes 16 MiB, so
it stays below about 16 MiB plus one transaction.
