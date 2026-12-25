# Phase 11 — Benchmarks

2026-12-26, release build, Intel Core i7-8565U laptop, 16 GB, Windows 11, server and clients
on the same machine. One run of
`cargo run --release -p rustdb-server --example backup_bench`, about 8 s per line, on a table
of 400,000 rows (109 MB). The laptop's speed varies by up to a factor of two between runs, so
read these as orders of magnitude.

What clients notice when backups run one after another, without a pause:

| Clients | Backup | Statements per second | Median ms | 99% ms | Longest ms |
|---|---|---|---|---|---|
| 4 reading | none | 4124 | 0.85 | 3.27 | 9 |
| 4 reading | 7.5 s each | 4469 | 0.78 | 5.84 | 15 |
| 3 reading, 1 changing rows | none | 2915 | 1.33 | 2.18 | 30 |
| 3 reading, 1 changing rows | 9.8 s each | 2180 | 1.43 | 8.21 | 256 |
| 4 changing rows | none | 1142 | 3.27 | 5.93 | 241 |
| 4 changing rows | 6.6 s each | 974 | 2.94 | 28.43 | 117 |

- Nobody waits for the backup as a whole. A typical statement takes as long as without
  one; one in a hundred takes 2 to 5 times as long.
- With changes there were up to 25% fewer statements per second. That reading got faster in
  the second line is chance.
- The longest waits, about a quarter of a second, also happen without a backup (a
  checkpoint writes the cache to disk).

Alone, on the same 109 MB:

| Command | Seconds |
|---|---|
| `rustdb backup`, check included | 5.9 |
| `rustdb dump` to a file | 1.8 |
| `rustdb compact`, with hardly anything to gain (109 to 101 MB) | 14.7 |
