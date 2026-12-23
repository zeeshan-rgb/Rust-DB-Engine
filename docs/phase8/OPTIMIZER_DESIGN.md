# Phase 8 — Query Optimization: Design Note

Status: **approved** by the owner on 2026-12-23: all eight recommendations in §11.
Built as described in §13; the finished phase was approved on 2026-12-24.

Until now RustDB picks plans by fixed rules: it uses an index whenever one fits, joins
tables in the order written, and tests WHERE only after all joins. Phase 8 lets it
estimate what each plan would cost and take the cheapest. Which rows a query returns
must never depend on that choice.

## 1. What is slow today (measured)

2026-12-23, release build, one laptop (Intel Core i7-8565U, 16 GB, Windows 11, Rust
1.100.1), cache of 256 pages. Table `o`: 100,000 rows on 1,585 pages, with indexes on
`id` (rows stored in scattered id order), on `seq` (rows stored in `seq` order) and on
`(customer, amount)`. Table `c`: 1,000 customers with an index on `id`. Median of 5
runs, from a throwaway program; the numbers vary by tens of percent between runs.

| Query | Now | Why |
|---|---:|---|
| `o WHERE id = 5` | 0.08 ms | index lookup: good |
| `COUNT(*) FROM o` | 328 ms | table scan: 3.3 µs a row (§2) |
| `o WHERE id < 5000` (5% of the rows) | 198 ms | index, scattered: about 39 µs a row |
| `o WHERE id < 20000` (20%) | 780 ms | index chosen, though a scan takes 330 ms |
| `o WHERE seq < 20000` (20%) | 96 ms | index, rows stored in its order: 4.8 µs a row |
| `o JOIN c ON c.id = o.customer WHERE o.id = 7` | 491 ms | joins everything, then keeps one row |
| `c JOIN o ON o.customer = c.id WHERE c.id = 7` | 719 ms | the same, for 100 rows |
| `o WHERE id IN (5, 6, 7)` | 305 ms | IN does not use the index |
| `o ORDER BY id LIMIT 10` | 520 ms | sorts 100,000 rows to keep 10 |
| `MAX(id) FROM o` | 305 ms | reads every row; the index knows the answer |

Two lessons shape the design:

- The **same share of rows** through an index cost 8 times more for `id` than for
  `seq`. The estimate needs to know how well an index's order matches the table's.
- The worst cases are not a wrong index but **work done too late**: filtering after
  the join, sorting before the limit.

## 2. First, a faster table scan

The scan's cursor asks for one row at a time, and each time checks the structure of the
whole page again. With about 63 rows on a page, a page is checked 64 times. A trial in a
copy of the source, checking each page once and taking all its rows, scanned the table
in **140 ms**, against 328 to 428 ms for today's build in two runs.

This comes first because it moves the balance between scan and index. With it, an index
on scattered rows pays only below roughly 4% of the table, and one in table order below
roughly 30%.

One documented detail changes: a cursor returns a page's rows as they were when it
reached that page. SQL statements cannot notice, because they collect the rows to
change before changing any. The callers of `Cursor` are checked for this.

## 3. Statistics

`ANALYZE;` (all tables) or `ANALYZE orders;` reads the table and its indexes and stores:

| About | Stored |
|---|---|
| table | number of rows, number of pages |
| each column | share of NULLs, number of different values, a histogram: 32 ranges holding about the same number of rows |
| each index | for its first 1, 2, … columns the number of different keys; and its **page changes**: how often the next entry's row is on another page (this tells `id` from `seq`) |

- **Memory stays bounded** for any table size. Different values are counted exactly up
  to 1,024 and estimated above that (from the smallest hash values, error around 3%).
  Histograms come from a sample of 10,000 rows, drawn with a fixed seed, so the same
  table always gives the same statistics.
- ANALYZE is a writing statement and a transaction like any other.
- Long TEXT values are cut to 32 bytes in histograms. That can only blur an estimate.
- Statistics **get old**: they describe the table at the last ANALYZE. Old statistics
  can make a query slow, never wrong. DROP TABLE and DROP INDEX remove them. An index
  created later has none until the next ANALYZE and is assumed to be scattered.

**Without statistics** a query gets today's rules plus the improvements of §5 marked
"always", which cannot lose much. No table has to be analyzed to keep working as now.

## 4. Where statistics are stored: file format 4 (D2)

They go into the catalog as a third kind of record, so they follow transactions, crash
recovery and `check` with no new machinery. Today's program would call that record
damage, so the format version goes from 3 to **4**, as with indexes in Phase 5:

- opening a format 3 file is refused with a hint, and nothing is written;
- `rustdb upgrade FILE` checks the file and converts it. No data moves; only the
  version number changes. Formats 1 and 2 upgrade straight to 4;
- a small format 3 file is kept in the test data.

## 5. Plans the optimizer can choose

| | What | When |
|---|---|---|
| 1 | **Scan or index**, and which index, by cost | with statistics |
| 2 | **Filter early:** conditions on one table are tested while reading it, before the join, and can use its index | always |
| 3 | **Index join:** for each left row, look up its matches through an index of the joined table | by cost; without statistics only if the left side is one row at most |
| 4 | **Join order:** INNER and CROSS joins next to each other, by cost | with statistics |
| 5 | **IN list through an index:** one lookup per different value | by cost; without statistics when the list has at most 100 values |
| 6 | **ORDER BY through an index**, forwards or backwards, with no sort | by cost; without statistics only for `LIMIT` up to 100 with no WHERE |
| 7 | **Top-N:** ORDER BY with LIMIT n keeps only the best n rows while reading | always |
| 8 | **MIN(x) / MAX(x)** from one end of an index, for a query with no WHERE or GROUP BY | always |

- **Reading an index backwards** needs no format change: leaves are linked forwards
  only, so the cursor finds the previous leaf from the root (2 to 3 pages).
- **Join order** tries every left-deep order for up to 8 tables. Beyond that it takes
  the cheapest next table at each step. A LEFT JOIN is a fixed point: tables do not move
  across it. The hash join keeps reading the joined table into memory; cost now puts the
  smaller side there where it can.

## 6. Keeping answers the same

1. **The whole WHERE is still tested at the top**, as decided for indexes in Phase 5.
   Conditions tested early only reduce the rows that get there.
2. **Only conditions that cannot fail move** (D6). Take `WHERE 10 / a.x > 1` where the
   row with `x = 0` has no join partner. Today that row never reaches WHERE. Tested
   early, it would give a division by zero that was not there before. So a condition
   moves only if it is made of columns, literals, comparisons, IS NULL, IN lists, AND,
   OR and NOT. Arithmetic and subqueries stay where they are.
3. **Tables change order only if every ON involved is that simple too.** Otherwise the
   written order stays.
4. **LEFT JOIN:** a WHERE condition moves only to the left side. An ON condition moves
   only to the right side. Any other move changes which rows get padded with NULL.
5. **What may change:** the order of rows without ORDER BY, so also which rows a LIMIT
   without ORDER BY keeps, and the order of rows that are equal in ORDER BY. SQL leaves
   all three open, and the specification already says so for the first two. The third
   will be added.
6. **Subqueries** are planned with the same rules, each on its own (§9).

## 7. Estimating cost

A plan's cost is one number, in units of "one row read by a table scan":

| Work | Cost, from §1 and §2 |
|---|---:|
| a row read by a scan | 1 |
| a row read through an index, on the same page as the row before | about 3 |
| the same, on another page | about 27 |
| testing a condition, hashing, sorting | small; measured in step 1 |

The constants are measured again in step 1 with the faster scan, written in the code with
their source, and not adjustable by users.

Estimated rows: `=` uses the number of different values, or the histogram for a frequent
literal; ranges use the histogram. A value unknown when planning (an outer column, a
subquery) uses averages. Conditions joined by AND are taken as independent, except that
an index's own counts of different keys are used where they fit. A join on `a = b`
returns `rows(a) × rows(b) / the larger number of different values`. These are the
textbook rules, with their known weakness: related columns (city and country) are
misjudged. That costs speed, never correctness.

## 8. EXPLAIN

EXPLAIN adds estimates when there are statistics (the numbers here are made up):

    EXPLAIN SELECT o.id, c.name FROM o JOIN c ON c.id = o.customer WHERE o.id = 7;
    Project #0, #6                                       (rows 1, cost 58)
      Filter (#0 = 7)                                    (rows 1, cost 58)
        IndexJoin INNER c using c_id (#5 = #2)           (rows 1, cost 57)
          IndexScan o using o_id (#0 = 7)                (rows 1, cost 28)

`EXPLAIN ANALYZE SELECT …` also **runs** the query and shows each step's real row count
and time beside the estimate (D7). It is the way to see why a plan is slow, and the tests
use it to check estimates.

## 9. Not in Phase 8

- **Rewriting correlated subqueries as joins.** With an index each run is a lookup
  already (1,000 customers with EXISTS: 123 ms). Without one it stays slow (6.9 s in the
  Phase 5 benchmark). `CREATE INDEX` is the cure for now.
- **Index-only scans** (answering from the index without reading the row).
- **Reading in parallel**: decision D3 of Phase 7 stands.
- **Joins larger than memory**, and sorting on disk.
- **Saved plans**: each statement is planned when it runs.

## 10. Tests

- **Same answers.** A model test makes random tables, indexes, statistics (fresh, old,
  none) and random queries (joins, LEFT JOIN, IN, ranges, ORDER BY, LIMIT, NULLs). Each
  query runs with the optimizer on, with it off (today's plans), and with **every
  candidate plan forced in turn**. All must return the same rows, and none may give an
  error that the unoptimized plan does not.
- **Good choices.** For the queries of §1 the chosen plan may cost at most twice the
  time of the best candidate, checked in the benchmark, not in CI.
- **Statistics:** exact values on small tables, error bounds on large ones, unchanged
  after a crash and a reopen, damage found by `check`.
- **Format:** the kept format 1, 2 and 3 files upgrade to 4.
- A mutation check, as in Phases 5 to 7: among others a LEFT JOIN condition moved to the
  wrong side, a movable condition that can fail, NULLs dropped at one end of an index.
- Benchmark before and after: `docs/phase8/BENCHMARKS.md`.

## 11. Decisions for the owner

| # | Question | Options | Recommendation |
|---|---|---|---|
| D1 | When statistics are collected | (a) **only on `ANALYZE`**. (b) also automatically after many changes | **(a)**: predictable; with (b) some INSERT now and then would wait for a whole table to be read. (b) fits better with a server's background work (Phase 9 or later) |
| D2 | Where they are kept | (a) **in the catalog: file format 4, with `rustdb upgrade`**. (b) in memory only: no format change, gone when the database closes. (c) none: look into the index while planning | **(a)**: ANALYZE once and it lasts. With (b) every start of the shell begins without statistics. (c) cannot estimate joins or how scattered an index is |
| D3 | A table without statistics | (a) **today's rules plus the "always" improvements of §5**. (b) guess default numbers and choose by cost | **(a)**: nothing gets surprising; guesses would pick plans nobody can explain |
| D4 | Join order | (a) **reorder INNER and CROSS joins by cost, LEFT JOIN stays put**. (b) never reorder | **(a)**: with several tables this is where the largest differences are |
| D5 | How much goes into this phase | (a) **all eight points of §5**. (b) only 1 to 4, the rest later | **(a)**: 5 to 8 are small once costs exist, and `ORDER BY … LIMIT` and `IN` are everyday queries |
| D6 | Conditions that could raise an error | (a) **never moved**. (b) moved too, so a query may fail that works today | **(a)**: speed must not create errors |
| D7 | `EXPLAIN ANALYZE` | (a) **yes, for SELECT only**. (b) no. (c) also for INSERT, UPDATE and DELETE, which would really change data | **(a)**: shows real rows and times; nobody changes data by looking at a plan |
| D8 | The faster table scan of §2 | (a) **do it first, as step 1**. (b) leave the scan alone | **(a)**: a small change that helps every scan, and cost numbers taken before it would be wrong |

## 12. Build order

Built in one go once the decisions are approved; each step tested, pushed and
CI-checked.

1. Faster scan; cost constants measured.
2. `ANALYZE`, statistics records, format 4 and upgrade.
3. Estimates and cost; scan or index; IN lists; EXPLAIN with estimates.
4. Early filters, index join, join order.
5. ORDER BY through an index, top-N, MIN and MAX, `EXPLAIN ANALYZE`.
6. Model test with forced plans, mutation check, benchmark, specification and docs.

## 13. As built

Built 2026-12-23 as designed, with these additions and differences:

- **Conditions that can fail are tested last** (`safe_first` in `planner.rs`). Not
  moving them (D6) was not enough: the forced-plan test found that a plan which tries
  more rows than another could divide by zero where the old plan did not. For `4 / a = 1
  AND id = 5` a table scan replaced an index that had kept the zeros away; in a join, an
  index on one of two keys did the same. Now such a condition sees only rows that meet
  all the others, whatever the plan. For the same reason WHERE, ON and HAVING stop at the
  first condition that is NULL, not only at FALSE. One case is left to the old rule: if
  the index's own value can fail (`id = 1 + 2`) next to another such condition, the index
  Phase 7 would read is kept.
- **Rows keep the written layout** in every join order: a column has the same position
  in every plan, and tables not joined yet are NULL. No expression has to be rewritten.
- **With an equality in ON, nested loops are never chosen**, even when they look cheaper:
  they would be much slower if the tables have grown since the last ANALYZE.
- **Up to 8 tables** in a run of INNER and CROSS joins, every left-deep order is priced;
  beyond that the planner adds the table that gives the fewest rows, one at a time.
- **Statistics of an empty table are not used:** it has most likely been filled since.
- **Forced plans** are drawn at random from everything the planner could choose
  (`Optimizer::Random`), instead of listed one by one: with five tables there are too
  many to run all. Tests: `tests/forced_plans.rs` (2,100 random queries, each with the
  chosen plan and 6 random ones, against Phase 7's plan) and `tests/model.rs` (the
  earlier model test, with four ways of planning).

Bugs these tests found before the first commit: a later INNER ON that repeats a LEFT
JOIN's condition was dropped, so was one that reads only tables on the left of its run of
joins, and ranges of large tables were estimated at one row, because encoded integers
were turned into floating point before they were subtracted.

**Mutation check:** 30 deliberate breaks in the planner, the executor, the estimates and
the backward cursor. 27 were caught at first; two more after the tests were extended (an
`IS NULL` in WHERE tested before its LEFT JOIN, a NULL looked up for an IN list). One is
accepted: counting the ON of a LEFT JOIN as met by all its rows changes only an estimate.
