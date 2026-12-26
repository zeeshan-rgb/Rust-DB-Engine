# Phase 13 — Benchmarks

2026-12-26, release build, Intel Core i7-8565U laptop, 16 GB, Windows 11. One run of
`cargo run --release -p rustdb-execution --example advanced_bench` (30 s). Times are medians
of repeated queries with the data in the cache. The laptop's speed varies by up to a factor of
two between runs, so read these as orders of magnitude.

**10,000 made-up texts of 40 words**, words as unevenly frequent as in real texts:

| `MATCH` for | Rows found | Scan ms | Index ms |
|---|---|---|---|
| a rare word | 6 | 77 | 0.17 |
| two words | 0 | 68 | 0.33 |
| words that start with ... | 795 | 61 | 15 |
| a word in 4 of 10 texts | 3819 | 68 | 38 |
| the most common word | 9436 | 65 | 92 |

The best 10 of two words by `MATCH_SCORE` took 10 ms with the index.

| Adding texts | Rows per second |
|---|---|
| without an index | 17,000 |
| with a full-text index | 600 |
| making the index after the rows are there | 11,000 |

- **Load first, then create the index:** 18 times faster. Each text adds an index entry
  for each of its different words, here about 30.
- With 50,000 texts instead, adding with the index went at 480 rows per second, a scan took
  330 ms and the rare word 0.23 ms.
- For a word that nearly every text has, the index is slower than the scan.

**10,000 vectors of 256 numbers:** adding 5,600 per second; the nearest 10 of all in 74 ms
(`L2_DISTANCE`) and 76 ms (`COSINE_DISTANCE`). Every vector is compared, so the time grows
with their number: about 0.7 s for 100,000 if they fit the cache (worked out, not measured).

**Views and triggers**

| | |
|---|---|
| one row by its key, from the table | 0.04 ms |
| the same through a view | 0.05 ms |
| one row of a view that groups 10,000 rows | 28 ms |
| adding rows, no trigger | 130,000 per second |
| adding rows, with a trigger that adds one to another table | 59,000 per second |
