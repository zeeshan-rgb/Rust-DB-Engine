# Phase 7 — Benchmark

What transactions change for speed. Made on 2026-12-23 with the same program as
Phases 5 and 6 (`crates/rustdb-execution/examples/index_bench.rs`, which gained the
`transaction N` and `readers N` modes), built in release mode: **Phase 6** is commit
4336de9 (the end of Phase 6) and **Phase 7** is this phase. One laptop: Intel Core
i7-8565U (1.80 GHz), 16 GB of memory, Windows 11, Rust 1.100.1, the default cache of
256 pages. The two builds ran in turn, three times each, in the same minutes. Nothing
is claimed for other machines.

```text
cargo run --release -p rustdb-execution --example index_bench commits 1000
cargo run --release -p rustdb-execution --example index_bench transaction 1000
cargo run --release -p rustdb-execution --example index_bench readers 10000
```

## 1,000 one-row INSERTs

Into a table with a PRIMARY KEY.

| | Run 1 | Run 2 | Run 3 |
|---|---:|---:|---:|
| Phase 6: each statement its own transaction | 1.27 s | 1.21 s | 1.16 s |
| Phase 7: each statement its own transaction | 1.13 s | 1.12 s | 1.15 s |
| Phase 7: all 1,000 inside one `BEGIN … COMMIT` | 0.22 s | 0.21 s | 0.19 s |

- **No cost for statements outside BEGIN.** The writer token and the engine lock are
  taken and given back once per statement; next to the fsync they do not show.
  (The fsync on this laptop was slower today than on 2026-12-22, when Phase 6
  measured 0.51 ms a statement: the Phase 6 build, run again now, takes 1.2 ms.
  Compare runs from the same minutes only.)
- **One transaction is about 5 to 6 times faster**: one fsync at COMMIT instead of
  1,000. What remains (about 0.2 ms a statement) is parsing, planning, the B+Tree
  insert and the statement mark that lets one failed statement be undone alone
  (decision D6).

## Reading while another session holds a transaction

10,000 rows; a second session looks up 1,000 rows by PRIMARY KEY, one statement
each, first with no transaction open, then while the first session has an open
transaction that changed 100 rows. Average time per lookup:

| | Run 1 | Run 2 |
|---|---:|---:|
| no transaction open | 0.139 ms | 0.144 ms |
| another session's transaction open | 0.153 ms | 0.142 ms |

The reader does not wait for the writer (it reads the last commit, design note §5)
and pays nothing measurable for it: a page the open transaction changed is read
from the cache or the file, as before the transaction began.

What this benchmark does not show: statements take turns under one lock (decision
D3), so two readers in two threads do not run at the same time. Running reads in
parallel is a later phase's work.
