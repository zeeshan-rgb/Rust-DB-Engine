# Splitting One Database over Several Computers: a Study

The requirements ask for "sharding research". This is the study; **nothing of it is built**,
and nothing in RustDB promises it.

## When it would help

Sharding puts different rows of one table on different computers. It helps when one computer
cannot hold the data, or cannot keep up with the changes. Reading more is cheaper to get with
copies, which exist now (Phase 14). Measured limits of one RustDB today: one writer at a time,
some hundreds of separate commits per second on a laptop's disk (each waits for the disk), and
many thousand rows per second in larger transactions. Three cheaper steps come first:

1. Several changes in one transaction.
2. A computer with a faster disk: the wait for the disk is most of a commit.
3. **Group commit** (not built): several clients' commits share one wait for the disk. This is
   the first thing to build if commits per second are ever the limit.

## Ways to split

| | How | Good | Bad |
|---|---|---|---|
| By range of a key | Rows 1 to 1 million here, the next there | Ranges and ORDER BY stay on one computer | New rows all go to the last one |
| By hash of a key | The hash of the key picks the computer | Even load | A range asks everybody |
| By tenant | All rows of one customer together | Joins and transactions of one customer stay on one computer | One huge customer still is one computer |
| By table | Whole tables apart | Simple | Joins between them become slow; a single large table is not helped |

For the programs RustDB is meant for, **by tenant** fits best, and works **today** without
any change to RustDB: one database file per customer, and the program picks the server. What
is missing then is only a question across all customers.

## What it would take inside RustDB

| Part | What is there | What is missing |
|---|---|---|
| Where a row lives | Nothing | A table of ranges or hashes that every server agrees on, and a way to change it |
| SQL | Planner and executor for one file | A plan with parts for other servers: pushing filters and partial sums down, moving rows for joins. SUM and COUNT split easily, AVG as both, DISTINCT and ORDER BY need a merge |
| Transactions | One writer, one log | A commit on two servers needs two-phase commit: each says "ready" on its disk, then one decides. If that one dies in between, the others wait. RustDB's log has no "ready" state |
| Reading one state | Numbers of commits (LSN) of one log | Two servers' numbers do not compare. It needs a shared clock or one server that hands out numbers |
| Unique keys and triggers | Checked in one file | Only cheap if the key contains what the rows are split by |
| Moving rows | Copy of a whole file, and following it | The same for a part of a table, while it is changed. The history works by page, not by row, so it does not fit; a history of rows would be needed |
| Failure | A person says PROMOTE | With ten computers something is always broken: takeover must be automatic, which needs votes of a majority (Raft or similar) |

The last line decides the order: sharding without automatic takeover makes a database *less*
available, since every part is needed.

## Recommendation

- **Do not build it.** The need is not there, and it would change the parts that must stay
  simple: log, transactions, planner.
- If one server becomes too small, in this order: larger transactions; group commit; copies for
  reading (there); one file per tenant (possible now); splitting tables by hash of a key, with
  queries limited to one part; only then transactions across parts.
- Before the last two steps, automatic takeover has to exist.

This study rests on the design of RustDB and on what is generally known about such systems. No
experiment was made.
