# Phase 7 — Transactions and Concurrency: Design Note

Status: **approved** by the owner on 2026-12-23: all nine recommendations in §12.
Built as described in §14; the finished phase was approved on 2026-12-23.

Phase 7 lets several statements form one transaction (`BEGIN` … `COMMIT`), and lets
several sessions use one open database at the same time without seeing each other's
unfinished work. It builds on Phase 6, which already makes every statement a
transaction: changes wait as private page copies inside `BufferPool` until commit
writes them to the log and forces it to disk. Phase 7 keeps that engine and the file
format exactly as they are. **No format change; the file stays version 3.**

It also keeps the rule approved with the architecture: **one writer at a time**
(RUSTDB_ARCHITECTURE.md, "Recovery log"). "More concurrency may come later, after
recovery is proven" — this phase is that "later" for readers, not for writers.

## 1. Goal

What the owner will be able to do at the end of the phase:

```text
rustdb> BEGIN;
rustdb (transaction)> UPDATE accounts SET balance = balance - 100 WHERE id = 1;
1 row affected
rustdb (transaction)> UPDATE accounts SET balance = balance + 100 WHERE id = 2;
1 row affected
rustdb (transaction)> COMMIT;          <- both, or (after a crash, or ROLLBACK) neither
rustdb> UPDATE accounts SET id = id + 1;   <- refused today; works in Phase 7 (§7)
```

And, from Rust (and from Phase 9's server, which will give each client a session):

```text
let engine = Engine::open("bank.rdb")?;      // one open database, shared
let mut a = engine.session();                // one per user or thread
let mut b = engine.session();
a.execute("BEGIN; UPDATE accounts SET balance = 0 WHERE id = 1");
b.execute("SELECT balance FROM accounts WHERE id = 1");   // the committed value
b.execute("UPDATE accounts SET balance = 5 WHERE id = 1"); // waits for A, or "busy"
a.execute("COMMIT");                                       // now B may write
```

The promises, stated so tests can check them:

1. **Atomic:** a transaction's changes all survive a crash after `COMMIT` returned,
   or none do. (Phase 6 already gives this per statement; it now spans statements.)
2. **No dirty reads:** no session ever sees another session's uncommitted change,
   not even a new table.
3. **Serializable writers:** transactions that change data run one at a time, so the
   result is always as if they ran in some order one after another. No lost updates.
4. **Consistent statements:** every statement sees one committed state of the whole
   database from start to end (never half of another session's commit).
5. **A failed statement inside a transaction changes nothing** and the transaction
   stays open (§6).

**Not in Phase 7:** several writers at once; a reader that sees one snapshot across
several statements while others commit (`BEGIN READ ONLY` with snapshots, D4);
statements running in parallel on several CPU cores (D3); `SAVEPOINT`; several
processes sharing one file (the operating-system lock stays; sharing between
programs comes with the server in Phase 9); isolation level settings.

## 2. What happens today (verified in the code)

| Where | Today |
|-------|-------|
| `Session` (rustdb-execution) | Owns its `Database` outright. Two sessions cannot share a database; a second `open` of the same file fails with "locked". |
| `Database::atomic` | Opens a transaction around each changing statement. Inside an already open transaction it just runs the statement: if that statement fails half way, its half stays in the transaction. Harmless today (nothing opens a transaction around statements); wrong once `BEGIN` exists. |
| `BufferPool` | One transaction at a time; `read` sees the open transaction's staged copy first. Every method takes `&mut self`: one thread at a time. Pages are used through closures, no pinning. |
| `Database::catalog` | One in-memory catalog; a rollback puts back the copy taken at `begin` (`saved_catalog`). |
| `executor::update` | Refuses an UPDATE that hands a unique key from one changed row to another (`SET id = id + 1`), "needs transactions (Phase 7)". |
| SQL | No `BEGIN`, `COMMIT`, `ROLLBACK`. |
| Scans | `TableScan` and index cursors hold no page between calls and have no snapshot (documented on `Cursor`). The executor collects rows before changing them, so one statement never meets its own moved rows. |

## 3. The model: one engine, many sessions, one writer

```text
             Engine  (one per open database file; shared by Arc)
   ┌────────────────────────────────────────────────────────────┐
   │ engine lock: one statement runs at a time (D3)             │
   │ writer token: held by at most one session (D2)             │
   │   ├─ from BEGIN to COMMIT/ROLLBACK, or                     │
   │   └─ for one changing statement outside BEGIN              │
   │ Database ─ catalog: committed + the writer's working copy  │
   │          └ BufferPool: committed cache + writer's staging  │
   └────────────────────────────────────────────────────────────┘
       ▲               ▲               ▲
   Session A       Session B       Session C      (each: its own state,
   (writer)        (reader)        (waiting)       in its own thread or not)
```

- **The writer token** is the single-writer rule made explicit. A session takes it
  at `BEGIN` (D2), or for the length of one changing statement when no `BEGIN` is
  open, and gives it back at `COMMIT`, `ROLLBACK`, the end of that statement, or when
  the session is dropped (which rolls back). While A holds it, B's `BEGIN` or B's
  `UPDATE` **waits** until A gives it back, up to the session's busy timeout, then
  fails with `the database is busy: another session has an open transaction` (D5).
  Waiting happens outside the engine lock, so A keeps working. One token means no
  deadlocks can exist. Waiters get the token in the order they asked (no starvation).
- **Reading while someone writes.** Phase 6 already keeps the writer's changes
  private: staged pages never enter the cache. Phase 7 adds a **committed view**:
  a statement of a session that does not hold the token reads the committed pages,
  the committed page 0 and the committed catalog, and never the staging. So B sees
  the database as of the last commit, while A's transaction is open, without waiting.
- **The engine lock** (D3): statements of different sessions take turns, one whole
  statement at a time. A statement therefore always sees one committed state from
  start to end (promise 4), and the buffer pool, B+Trees and heap code stay exactly
  as single-threaded as they are today. Sessions run in different threads, but their
  statements do not run at the same instant. Parallel execution is the alternative,
  and the cost of it is in D3.
- **Commit** works as in Phase 6 (log, fsync, staged pages into the cache), under
  the engine lock, so no other statement is half way through when it happens.

## 4. `BEGIN`, `COMMIT`, `ROLLBACK` (D1)

```text
BEGIN [TRANSACTION]       -- also START TRANSACTION
COMMIT [TRANSACTION]      -- also END
ROLLBACK [TRANSACTION]
```

- `BEGIN` takes the writer token (waiting if needed) and opens a transaction.
  `BEGIN` inside an open transaction is an error; the transaction stays open.
- `COMMIT` writes the transaction to the log, forces it to disk, gives the token back.
  If the commit fails (a disk error), the transaction is gone, as in Phase 6, and the
  error says so. `COMMIT` or `ROLLBACK` with no transaction open is an error that
  changes nothing.
- Every statement may run inside a transaction, including `CREATE TABLE`, `DROP
  TABLE`, `CREATE INDEX` and `DROP INDEX` (rolled back with the rest: the catalog is
  pages, and the in-memory catalog is put back). The exception is `CREATE DATABASE`,
  which makes another file and is refused inside a transaction.
- A transaction may change at most 16,384 pages in total (Phase 6 D5). A statement
  that would pass the limit fails and is undone (§6); the transaction stays open, so
  the user can still commit what came before.
- Without `BEGIN`, every statement is its own transaction, exactly as in Phase 6.
- Each `COMMIT` is one fsync, so many statements inside one transaction cost one
  fsync instead of one each: loading 1,000 one-row INSERTs should drop from about
  0.5 s to about the Phase 5 time. The benchmark will measure it.

## 5. Isolation: what each session sees (D2, D4)

| Situation | Behaviour |
|-----------|-----------|
| A has `BEGIN`; B runs `SELECT` | B sees the last committed state; never A's changes (no dirty reads). B does not wait. |
| A has `BEGIN`; B runs `INSERT`/`UPDATE`/`DELETE`/DDL | B waits for the token (busy timeout), then runs as its own transaction on the state A committed (or left, after rollback). |
| A has `BEGIN`; B runs `BEGIN` | B waits for the token. |
| A commits while B's statement is running | Impossible: statements take turns (D3). B's next statement sees A's commit. |
| B runs two `SELECT`s without `BEGIN`, A commits in between | The second sees A's commit (each statement is its own snapshot: "read committed"). |
| B wants two `SELECT`s to see the same state | B uses `BEGIN … COMMIT`: that takes the token, so nobody commits in between (D4). |

In standard terms: transactions with `BEGIN` are **serializable** (they run one at a
time); single statements outside `BEGIN` are **read committed** with a consistent
view for the whole statement. Since there is one writer, the anomalies that need
several writers (lost update, write skew) cannot happen.

Inside its own transaction, a session sees its own changes (the staging, as today).

## 6. A failed statement inside a transaction (D6)

Today `Database::atomic` would leave half of a failed statement in an open
transaction. Phase 7 gives each statement a **statement mark** inside the open
transaction:

- At the start of a statement, `BufferPool` starts an empty "before" map and remembers
  the staged page 0. The first time the statement changes a page, the page's staged
  copy before the statement (or "not staged yet") goes into the map.
- If the statement fails, every page in the map goes back to its before copy (or
  leaves the staging), page 0 goes back, and `Database` puts back the catalog copy
  taken at the statement start. The transaction is exactly as it was before the
  statement, and stays open.
- If it succeeds, the map is dropped.

The cost is one extra copy of each page the statement changes for the first time,
held only while the statement runs; the transaction limit counts staged pages only.
A failure the pool cannot undo (the log write or fsync at `COMMIT`, a "broken" pool)
still ends the whole transaction, as in Phase 6.

## 7. Moving a unique key between rows (D7)

`UPDATE t SET id = id + 1` (or swapping two keys) is refused today because, written
one row at a time, row 1 would take key 2 while row 2 still has it. A statement is a
transaction since Phase 6, so a clash half way would be rolled back anyway, but it
would still be reported as a duplicate that does not exist in the final state.

Phase 7 changes the order: for every row the UPDATE changes, first **remove its old
entries from the unique indexes it changes, then write the new rows and add the new
entries**, checking each new key against the index at that point. A real duplicate
(two rows end up with the same key, or a row takes the key of a row the UPDATE does
not change) is still found and the statement is undone (§6). The check-first step
(Phase 4 D1) stays for everything it checks today; only the "another row this
UPDATE changes has it now" refusal goes. Non-unique indexes are unaffected.

## 8. Sessions and the engine in code (D8)

- A new crate **`rustdb-transaction`** (the architecture document has reserved it for
  Phase 7): `Engine` (the shared open database: engine lock, writer token with a
  wait queue and timeouts) and the per-session transaction state. It uses only the
  standard library (`Mutex`, `Condvar`, `Arc`). Dependencies stay downward:
  execution → transaction → catalog → storage.
- `Database` (rustdb-catalog) gains the committed view (§3) and statement marks
  (§6). `BufferPool` gains the same two things at page level. Nothing else in
  storage, index or heap code changes; there is no pinning, because statements still
  run one at a time.
- `Session` (rustdb-execution) holds an `Engine` handle instead of a `Database`.
  `Session::open(path)` keeps working (it opens an engine of its own), so the shell
  and existing tests change little. `Engine::session()` gives more sessions on the
  same database.
- `Database` itself stays single-user for code that uses it directly (examples,
  catalog tests): `begin`/`commit`/`rollback` as in Phase 6.

## 9. The shell (D9)

- The prompt shows an open transaction: `rustdb (transaction)> `.
- Interactive: an error inside a transaction undoes that statement only (§6), and the
  shell says `the transaction is still open: COMMIT or ROLLBACK`.
- Scripts (piped or a file) stop at the first error, as today. A transaction left
  open at the end of the input, after an error or `.quit`, is **rolled back**, and
  the shell prints `rolled back the open transaction` on stderr. The same happens
  when the program is killed (a crash loses it, by design).
- `.open` while a transaction is open is refused.
- The shell has one session; several sessions are reached from Rust now and over the
  network in Phase 9.

## 10. Tests (planned)

- **SQL scripts:** `BEGIN`/`COMMIT`/`ROLLBACK` with every statement kind, DDL rolled
  back, errors inside a transaction undoing one statement, the limit inside a
  transaction, every misuse message, `SET id = id + 1` and key swaps on PRIMARY KEY
  and unique indexes (and the duplicates that must still be refused).
- **Two sessions in one thread**, scripted step by step: every row of the §5 table,
  with a busy timeout of 0 so a "wait" shows as `busy`; a dropped session releases
  the token and rolls back; a reader never sees a table created in an open
  transaction; a commit becomes visible to the next statement of the other session.
- **Threads:** N sessions moving money between accounts in transactions while other
  sessions sum all balances in single statements: every sum equals the starting
  total (promise 4), and the final state equals running the committed transfers one
  after another (promise 3). Repeated with a busy timeout small enough that some
  transfers fail as busy, which must change nothing.
- **Model test:** random sessions, statements, `BEGIN`/`COMMIT`/`ROLLBACK`, failures
  and drops, checked against a simple model that applies committed transactions in
  order.
- **Crashes** (the Phase 6 simulated disk): a crash inside an open transaction loses
  all of it; after `COMMIT` returned, all of it survives; statement marks never
  reach the log. Killed process: a `rustdb` process killed in the middle of a
  `BEGIN … COMMIT` script keeps only the transactions it confirmed.
- **Mutation check**, at least: a reader seeing staged pages, a reader using the
  writer's catalog, the token not released on drop or on a failed commit, a
  statement mark not restoring page 0 or the catalog, `BEGIN` not taking the token,
  the key-move order reversed, waiters served out of order.
- **Benchmark:** 1,000 one-row INSERTs as single statements and inside one
  transaction; reads from one session while another holds an open transaction.

## 11. What the phase does not fix

- A long statement makes every other session wait (D3). A long *transaction* only
  makes other writers wait; readers keep going between its statements.
- A session that opens a transaction and goes idle blocks other writers until it
  commits, rolls back or is dropped; they get `busy` after their timeout.
- Rows moved by an UPDATE still get a new row id (Phase 3 D2); nothing in this phase
  depends on row ids staying the same.

## 12. Decisions (approved 2026-12-23: all nine, as recommended)

| # | Question | Options | Recommendation |
|---|----------|---------|----------------|
| D1 | Which statements | (a) **`BEGIN [TRANSACTION]`, `START TRANSACTION`, `COMMIT [TRANSACTION]`, `END`, `ROLLBACK [TRANSACTION]`**; errors for misuse. (b) also `SAVEPOINT` / `ROLLBACK TO` | **(a)**: what applications and SQL tutorials use. Statement marks (§6) are the inside of savepoints, so (b) can come later cheaply |
| D2 | When a transaction becomes the writer | (a) **at `BEGIN`**: one open transaction at a time, readers outside it never wait. (b) at its first change: several transactions may be open and read, the first to write wins, the others get an error when they try to write. (c) several writers with row locks | **(a)**: simplest, and serializable with no deadlocks and no "try again" errors. (b) adds errors applications must retry. (c) needs undo or per-row logging that the Phase 6 page-image log cannot give; it contradicts the approved single-writer rule |
| D3 | How statements of different sessions share the engine | (a) **take turns: one statement at a time under one engine lock**. (b) reads run in parallel threads: buffer pool latches and pinning, a thread-safe B+Tree and heap | **(a)**: correct by construction, keeps every page-handling line of Phases 2–6 unchanged and testable. Cost: no speed-up from several cores, and one long statement makes others wait. (b) touches every crate; it fits best with the server (Phase 9) or optimization (Phase 8), measured first |
| D4 | Several reads that must see the same state | (a) **use `BEGIN … COMMIT`** (it takes the writer token, so nobody commits meanwhile); statements outside `BEGIN` each see the latest commit. (b) `BEGIN READ ONLY` with a snapshot: keep old versions of pages in memory for as long as a reader needs them | **(a)**: no new machinery. (b) is page-level multi-versioning; worth it once the server has real concurrent readers, and it fits on top of (a) without a format change |
| D5 | Waiting for the writer token | (a) **wait up to a busy timeout (default 5 seconds, settable per session; 0 means do not wait), first come first served, then `busy` error**. (b) fail at once. (c) wait forever | **(a)**: short waits are normal and should not be errors; a timeout keeps an idle transaction from hanging everyone forever. Tests use 0 to make waits visible |
| D6 | A statement that fails inside a transaction | (a) **undo that statement only (statement mark); the transaction stays open**. (b) the whole transaction is "aborted" and only `ROLLBACK` is accepted | **(a)**: a typo in the shell does not throw away the work before it; Oracle, MySQL and SQLite behave like (a), PostgreSQL like (b). The undo costs one page copy per page first changed by a statement |
| D7 | `SET id = id + 1` and key swaps | (a) **allow them: remove old unique entries first, then add new ones; real duplicates still refused**. (b) keep refusing | **(a)**: the refusal always said "needs Phase 7"; statements are atomic now, so the reordered write is safe |
| D8 | Where the code lives | (a) **new crate `rustdb-transaction` (`Engine`, writer token) between execution and catalog; committed view and statement marks inside `Database` and `BufferPool`**. (b) everything in rustdb-execution | **(a)**: as the architecture document planned; the server (Phase 9) will use `Engine` directly. Standard library only |
| D9 | An open transaction when the shell input ends | (a) **roll back, with a message on stderr**. (b) commit | **(a)**: nothing is committed that the user did not commit; the same as a crash, and what most database shells do |

## 13. Build order

The whole phase is built in one go (owner's request, 2026-12-21). Each step is tested,
pushed and CI-checked; the owner approves the finished phase.

1. Storage and catalog: statement marks and the committed view in `BufferPool` and
   `Database`, with unit tests, the model test and crash tests at that level.
2. SQL: `BEGIN`/`COMMIT`/`ROLLBACK` in the parser, binder and executor; statement
   undo inside transactions; the key-move UPDATE (D7); script tests; the shell
   prompt and end-of-input rollback.
3. `rustdb-transaction`: `Engine`, the writer token, busy timeouts, sessions sharing
   one engine; scripted two-session tests and the thread tests.
4. Crash tests with transactions, the killed-process test, mutation checks, the
   benchmark, the specification and docs; owner approval.

## 14. As built (2026-12-23)

Built as designed, with all nine decisions as approved. The file format is unchanged.

- **Where things are:** statement marks and the committed view in
  `rustdb-storage/src/buffer.rs`; `Database::atomic`, `read_committed` and
  `update_rows` in `rustdb-catalog`; `Engine` and `Connection` in
  `rustdb-transaction`; `Session::connect(&engine)` in `rustdb-execution`.
- **`check_tables` is refused inside a transaction**, because it checkpoints. It takes
  the writer token, so it also waits for another session's transaction.
- **A failed COMMIT** (the log cannot be written) drops the transaction and gives the
  token back. As in Phase 6, the database then refuses all work, reads included, until
  it is opened again. Other sessions get that error, not `database busy`.
- **Found while building:** a waiter that timed out emptied the whole wait queue
  instead of leaving it alone. Fixed before step 3 was committed, with a test.
- **Tests:** a crash at 60 points in a workload of transactions with failing statements
  leaves only whole committed transactions; a process killed while running
  `BEGIN … COMMIT` keeps each confirmed COMMIT and no part of another; threads moving
  money never show a wrong total.
- **Mutation check:** 16 deliberate bugs. 14 were caught at first. Two were not (a
  failed commit keeping the token, and `update_rows` without its unique check, which
  the SQL layer hides by checking first). Each now has a test that catches it.
- **Speed:** [BENCHMARKS.md](BENCHMARKS.md).
