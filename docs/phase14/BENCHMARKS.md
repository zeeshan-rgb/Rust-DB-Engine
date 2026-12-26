# Phase 14: Benchmarks

2026-12-26, release build, Intel Core i7-8565U laptop, 16 GB, Windows 11, in everyday use while
measuring. Read these as orders of magnitude; the same case differs by a third between runs.

## Waiting beside a long query

`cargo run --release -p rustdb-execution --example pause_bench`: one client repeats a long query on
100,000 rows, another looks up one row. Milliseconds a lookup takes:

| Beside | Before: median (longest) | Now: median (longest) |
|---|---|---|
| a scan | 62 to 89 (69 to 177) | 10 (10 to 14) |
| a sort | 81 | 10 |
| a join | 303 (311) | 10 (100) |
| all pairs of two tables | 856 (1,095) | 10 (19) |

- 10 ms is the length of a turn: a lookup waits for one.
- The price: a long query beside clients that never rest takes up to about twice as long (the
  join 349 to 563 ms instead of 304).
- The longest wait beside a join is the part that builds its table in one go.

## History and copies

`cargo run --release -p rustdb-server --example copy_bench`, half a minute. One client over the
network protocol, on one computer. A table with a PRIMARY KEY and an index on a scattered column.

| | Plain | With a history | With a history and a copy |
|---|---|---|---|
| Loading 20,000 rows, 500 per commit | 5.9 s | 7.0 s | 7.2 s |
| One UPDATE per commit, median | 2.3 ms | 3.2 ms | 2.5 ms |
| 99 of 100 below | 10.4 ms | 4.4 ms | 3.5 ms |

- **Loading takes about a fifth longer with a history.** For single changes the difference is
  smaller than the noise: the wait for the disk is most of it.
- **History:** 2.4 KB for an UPDATE of the indexed column, 7.2 MB for the load (360 bytes a row).
  For one row in a table without such an index: 0.2 KB for an INSERT, 0.03 KB for an UPDATE of
  a plain column (design note §4).
- **A copy shows a commit** 1.6 ms after the client heard that it is done (99 of 100: 3.5 ms,
  longest 63 ms). Between two computers the way through the network comes on top; that was not
  measured.
- **Restoring** 1,040 commits took 2.0 s, checks included.
