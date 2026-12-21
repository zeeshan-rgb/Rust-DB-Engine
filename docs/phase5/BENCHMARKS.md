# Phase 5 — Benchmark

Made with `cargo run --release -p rustdb-execution --example index_bench` on
2026-12-21, on one laptop: Intel Core i7-8565U (1.80 GHz), 16 GB of memory, Windows
11, Rust 1.100.1, the default page cache of 256 pages. Single runs vary (the 100,000
row load below took from 20 to 37 seconds in four runs), so read these as orders of
magnitude. Nothing is claimed for other machines.

## Loading rows into a table with a PRIMARY KEY

100 rows per INSERT, ids in scattered order. "Before" is commit 467d778, the end of
Phase 4b, running the same program.

| Rows | Before (table scans) | After (index) |
|-----:|---------------------:|--------------:|
| 2,000 | 0.17 s | 0.15 s |
| 5,000 | 1.05 s | 0.61 s |
| 10,000 | 4.1 s | 0.94 s |
| 20,000 | 21.7 s | 2.2 s |
| 100,000 | stopped after 25 minutes | 25 s |

The index costs something too: 100,000 rows load in 0.7 s without any index. The
load also grows faster than the row count (20,000 rows in 2 s, 100,000 in 25 s). The
likely reason is the cache: scattered ids touch pages all over an index that no longer
fits in it. That was not measured further.

## Queries

`plain` has no index. `orders` holds the same 100,000 rows with a PRIMARY KEY on `id`
and an index on `(customer, amount)`, built in 0.45 s. Times are the median of 11 runs
(one run for the NOT EXISTS table scan). Both tables gave the same number of rows.

| WHERE | Rows | Table scan | Index |
|-------|-----:|-----------:|------:|
| `id = 4242` | 1 | 469 ms | 0.08 ms |
| `customer = 77` | 100 | 473 ms | 0.67 ms |
| `customer = 77 AND amount >= 900` | 49 | 474 ms | 0.43 ms |
| `id >= 50000 AND id < 51000` | 1,000 | 485 ms | 40 ms |
| `id >= 50000` | 50,000 | 496 ms | **2,070 ms** |
| `id >= 0` | 100,000 | 514 ms | **4,150 ms** |
| customers with `NOT EXISTS` an order (1,010 customers) | 10 | 6.9 s | 0.12 s |

**Indexes make wide ranges slower.** For half of this table the index took 4 times as
long as the table scan, and for all of it 8 times. Each row the index finds is read
from its own place in the table, while a scan reads the pages in order. The rules of D8
use an index whenever one fits and do not guess how many rows it will find. Choosing by
cost is Phase 8. Until then, a condition written so that no index fits (`id + 0 >= 0`)
forces the table scan.
