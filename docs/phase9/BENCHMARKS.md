# Phase 9 — Benchmarks

2026-12-25, release build, Intel Core i7-8565U laptop, 16 GB, Windows 11, server and
clients on the same machine. One run of
`cargo run --release -p rustdb-server --example server_bench`, 2.5 s per line, on a table
of 100,000 rows. The laptop's speed varies by up to a factor of two between runs, so read
these as orders of magnitude.

"One program" is sessions in threads on one engine, without a network.

| Statement | Clients | Where | Per second | Median ms | 99% ms | Longest ms |
|---|---:|---|---:|---:|---:|---:|
| lookup | 1 | one program | 10590 | 0.09 | 0.18 | 0.5 |
| lookup | 1 | server | 4491 | 0.22 | 0.33 | 3.9 |
| lookup | 16 | one program | 11337 | 1.38 | 2.09 | 2.5 |
| lookup | 16 | server | 8201 | 1.94 | 2.52 | 3.1 |
| lookup | 200 | one program | 11420 | 17.39 | 21.13 | 22.5 |
| lookup | 200 | server | 7958 | 26.13 | 35.91 | 43.4 |
| update | 1 | one program | 1611 | 0.48 | 3.36 | 60.7 |
| update | 1 | server | 1529 | 0.55 | 3.72 | 59.0 |
| update | 16 | one program | 1405 | 11.39 | 16.16 | 96.0 |
| update | 16 | server | 1134 | 13.41 | 31.99 | 44.3 |

- **The network costs about 0.13 ms per statement.** With several clients part of that
  runs beside the statements of others.
- **Fair turns work:** with 200 clients the longest wait is less than twice the median.
  Before Phase 9, with 256 sessions racing for a lock, the longest was 847 ms.
- 100,000 rows arrive in about 0.2 s, no slower than without a network. Connecting
  takes 2.6 ms.
- **A slow query still makes others wait** (design D4): beside a client that repeats a
  scan of 186 ms, a lookup takes 118 ms (median), and at most 166 ms. Turns alternate, so
  nobody waits for two scans in a row; before Phase 9 it could.
