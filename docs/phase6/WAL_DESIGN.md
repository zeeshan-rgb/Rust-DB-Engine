# Phase 6 — WAL and Crash Recovery: Design Note

Status: **approved** by the owner on 2026-12-22: all ten recommendations in §12.
Built as described in §14; the finished phase was approved on 2026-12-23.

Phase 6 makes RustDB keep its promises across crashes: a statement that has returned
"OK" is still there after the process is killed, the computer loses power or the
operating system crashes, and a statement that had not finished leaves no trace. It
builds on the redo-only design approved in Phase 2
([phase2/PHASE6_RECOVERY_COMPATIBILITY.md](../phase2/PHASE6_RECOVERY_COMPATIBILITY.md)):
one writer at a time, a write-ahead log of page images, and changes held in memory
until they commit, so the data file never holds a change that did not commit.

The storage engine, the log and recovery are our own code, as every earlier phase.

## 1. Goal

```text
$ rustdb sql shop.rdb
rustdb> INSERT INTO orders VALUES (6001, 7, 250);
1 row affected                        <- from here on, this row survives any crash
rustdb> UPDATE orders SET amount = amount * 2;      <- power lost half way
--- restart ---
$ rustdb info shop.rdb
shop.rdb: format 3, 412 pages
log: shop.rdb-wal, 2 committed transactions (9 pages) not yet in the file
$ rustdb sql shop.rdb                 <- opening replays them, then empties the log
rustdb> SELECT amount FROM orders WHERE id = 6001;
250                                   <- the UPDATE never happened, no half of it
```

Today (Phase 5) none of this holds. Pages reach the file whenever the cache evicts
them, so a crash can leave a table with half a statement, an index out of step with its
table (REINDEX repairs it), or a free list that lost pages. Power loss can lose or
reorder writes that were never forced to disk. §2 lists where that happens.

**Not in Phase 6:** `BEGIN`, `COMMIT` and `ROLLBACK` across several statements, and
more than one session at a time (Phase 7, D1). Fast recovery for huge logs, log
archiving and point-in-time restore (Phase 14; Phase 11 decision D5).

## 2. What can go wrong today (verified in the code)

| Where | What a crash leaves |
|-------|---------------------|
| `BufferPool::make_room` writes the least recently used changed page whenever the cache is full | Part of a statement in the file: a row without its index entry, a split B+Tree node without its parent |
| `flush` / `close` write every changed page in cache order, then fsync | Some pages new, some old |
| `DiskManager::allocate_page`, `free_page`, `set_catalog_root` write page 0 and a page at once, in an order chosen so a crash orphans a page instead of breaking the free list | Lost pages (`rustdb check` reports them) |
| Writes without fsync (everything except `flush`) | After power loss: any subset, in any order, possibly torn inside a page |

Phase 2's crash tests cover only the third row, for a killed process. The rest is the
reason for the "no crash guarantee before Phase 6" notes in every earlier phase.

## 3. The model: transactions inside the buffer pool

```text
  statement ─► BufferPool::begin()
                 │  write / allocate / free / set_catalog_root
                 │      change private copies: the transaction's staged pages
                 │      (page 0, the database header, is staged too)
                 │  read  ─► staged copy if there is one, else the cache
                 ▼
               commit()                         rollback()
                 1. give each staged page an LSN     drop the staged pages;
                 2. append its image to the log      the cache and the file
                 3. append a commit record           never saw them
                 4. fsync the log   ◄── the commit point
                 5. put the pages into the cache as changed
                 │
                 ▼
  cache ─► eviction / checkpoint write committed pages to shop.rdb, in any order
```

- **No steal:** the cache only ever holds committed pages, so whatever it writes to
  the data file, whenever, is committed. This is what lets recovery be redo-only.
- **Write-ahead rule** (format §5): a page with Page LSN *L* reaches the data file only
  after the log is durable up to *L*. It holds by construction (step 5 comes after step
  4); the code also checks it before every page write.
- **One writer:** a single session, so there is never more than one transaction. A
  second `begin` while one is open is an internal error.
- **Every page change keeps going through `BufferPool`** (rule since Phase 2). The
  staging lives in the pool (D3), so code above the storage crate does not change how
  it reads and writes pages; it only says where a transaction begins and ends.

## 4. Where transactions begin and end (D1)

- **Each SQL statement is one transaction.** The executor begins before the statement
  reads anything and commits after its last write; any error rolls it back. Statements
  already check before they write, so for SQL the visible change is mostly about
  crashes: a statement that did not return OK is not in the file.
- **Each `Database` call outside a statement** (the Rust API used by tests and the
  example program: `insert`, `create_table`, `reindex`, ...) is its own transaction,
  unless a statement's transaction is already open.
- **Read-only statements** (SELECT, EXPLAIN) begin nothing.
- **The in-memory catalog** (table and index definitions) is rebuilt from the
  committed catalog pages after a rollback, so it never shows a table a rolled-back
  CREATE TABLE made.
- **What a rollback fixes that Phase 5 could not:** "deleting a row whose index entry is
  missing deletes the row and then reports Corrupt" now changes nothing. An I/O error
  half way through a statement leaves nothing either.

## 5. The log file (D2, D7)

`shop.rdb-wal`, next to the data file, created when the database is created or
upgraded. Both files are locked while open, like the data file today.

```text
log header (64 bytes)
  magic "RUSTWAL\0" | log version 1 | page size 4096 | database id (u64)
  | first LSN (u64) | reserved zeros | CRC-32 of the header
records, one after another
  length u32 | type u8 | LSN u64 | body | CRC-32 of everything before it
  type 1  page image   body: page number u32, the 4096 page bytes (LSN set)
  type 2  commit       body: number of page images in this transaction u32
```

- **LSNs** start at 1 and only grow, for the life of the database (format §5). The
  data file's header records the **checkpoint LSN**: everything up to it is in the
  data file.
- **Database id:** a random 64-bit number written into both headers when the database
  is created. A log whose id differs belongs to another database and is refused
  (`Corrupt`), so a stray `-wal` file copied next to the wrong `.rdb` cannot be
  replayed into it.
- **Whole page images** (D2): a record restores a page completely, so applying it twice
  is harmless and recovery needs no knowledge of what a page holds. The cost is size:
  inserting one row writes 2 to 4 pages (about 8–16 KiB) to the log. Smaller records
  can come later as a new record type; the format leaves room.

## 6. Recovery

On open, before anything else reads the file:

1. Read the log header. No log, or an empty one: nothing to do.
2. Read records in order, checking length, CRC and that each LSN is the previous one
   plus one. Stop at the first record that fails: a torn tail from a crash.
3. Keep only transactions whose commit record was read. Images after the last commit
   belong to a transaction that never committed and are ignored.
4. For each kept image with LSN *r*: read the page (or treat it as new if it lies past
   the end of the file); apply the image only if `r > Page LSN` (the redo test,
   format §5).
5. Checkpoint (§7), which writes the recovered pages, fsyncs the file and empties the
   log.

- **Crash during recovery:** nothing is lost. The log is emptied only after the data
  file is synced, and step 4 skips pages already done.
- **A record that fails in the middle** cannot be told apart from a torn tail, so
  everything after it is ignored. With fsync at every commit this loses only data the
  disk itself damaged after the fact; `rustdb check` reports how many bytes were
  ignored, so such a case is visible.
- **Validation** (format §5): a data page whose LSN is above the last LSN in the log is
  `Corrupt`: the file has a change the log never had.

## 7. Checkpoints (D6)

A checkpoint writes every changed page in the cache to the data file, writes the new
checkpoint LSN into page 0, fsyncs the data file, then starts the log again with a new
header (first LSN = next LSN) and fsyncs it.

- **When:** after a commit that brings the log past 16 MiB, at close, and after
  recovery.
- A crash at any point in it is safe: until the log is restarted, recovery simply
  replays records whose pages are already written, and the redo test skips them.

## 8. Large transactions (D5)

The staged pages are kept in memory until commit. A transaction may stage at most
16,384 pages (64 MiB); one more is refused with `InvalidInput` "the statement changes
more than 16384 pages (64 MiB), the most one transaction may change; split it", and the
statement is rolled back. For scale (estimated from row and entry sizes, not
measured): an UPDATE of every row of the 100,000-row benchmark table changes roughly
1,000 table pages, and CREATE INDEX over it builds under 1,000 index pages.

## 9. Read-only tools (D8)

`rustdb info`, `rustdb check` and `rustdb tables` must not change a file (Phase 5 D10).
On a file whose log holds committed transactions they replay the log **in memory**:
reads see the recovered pages, nothing is written to either file. `info` says how many
transactions and pages the log holds; `check` checks the recovered state and also
checks the log itself.

## 10. File format version 3 (D9)

- **Page 0** gains two fields in its reserved area: database id (u64) and checkpoint
  LSN (u64). Format version 3.
- **Version 2 files** are refused by a normal open with the hint to run `rustdb
  upgrade FILE`, as version 1 files are now. The upgrade writes the new header fields
  and creates an empty log. A version 1 file upgrades to 3 in one run.
- **The Phase 2 write-order rules** (format §8) are replaced by the log; allocation
  and freeing no longer write to the file directly.

## 11. Tests (planned)

The acceptance test of this phase (test plan): **no committed transaction is lost
across simulated crashes.**

- **Log unit tests:** round trips, every kind of damage (torn tail at every byte, bad
  CRC, wrong LSN, wrong database id, a short header), a log ending inside a
  transaction.
- **Simulated disk (D10):** the storage crate reads and writes through a small file
  interface. Tests use a simulated file that remembers which writes were forced to disk
  by fsync. A simulated crash keeps everything synced and, of the rest, any subset,
  with the last write possibly torn. For random workloads (SQL statements against a
  model, as in Phases 4 and 5) the test crashes at every write, and at random points,
  then reopens and checks that the database equals the model **as of the last
  statement that returned OK**, and that `check` passes.
- **Crash during recovery and during checkpoint:** crash again at every write of the
  recovery itself.
- **A real killed process:** the acceptance test starts `rustdb`, kills it in the
  middle of a load, reopens and compares with the statements it had confirmed.
- **Rollback:** a statement that fails half way (an I/O error injected, a key too long
  found late, the transaction size limit) leaves the file and the catalog unchanged.
- **Upgrade:** the format 1 test file, and a new format 2 test file, upgrade to 3.
- **Mutation checks**, among them: committing before the log fsync, applying an image
  without the redo test, keeping images after the last commit, the cache writing a
  staged page, a checkpoint that empties the log before syncing the data file.
- **Benchmark:** the Phase 5 load and queries again, so the cost of the log and its
  fsyncs is recorded next to the Phase 5 numbers.

## 12. Decisions (approved 2026-12-22: all ten, as recommended)

| # | Question | Options | Recommendation |
|---|----------|---------|----------------|
| D1 | What is one transaction in Phase 6 | (a) **each SQL statement, and each `Database` call outside one**; `BEGIN`/`COMMIT`/`ROLLBACK` come in Phase 7. (b) add `BEGIN`/`COMMIT`/`ROLLBACK` for the one session now | **(a)**: the test plan puts rollback with concurrency in Phase 7, where locks and isolation give BEGIN its meaning. The log and staging built now carry over unchanged, so Phase 7 adds BEGIN without a format change |
| D2 | What a log record holds | (a) **the whole page after the change**. (b) only the changed bytes of the page. (c) the operation ("insert row R into table T") | **(a)**: simplest to write and to recover, replaying twice is harmless, recovery needs no knowledge of tables or B+Trees. Costs log space; (b) can be added later as a new record type |
| D3 | Where a transaction's changed pages wait | (a) **inside `BufferPool`**: `begin`, `commit`, `rollback`, and reads see the staged copy. (b) in a separate transaction object above the pool, as the Phase 2 note sketched | **(a)**: keeps "every page change goes through BufferPool" true without exception, and the catalog, index and heap code keep their current calls |
| D4 | When a commit is durable | (a) **fsync the log at every commit**: OK means on disk. (b) fsync every few milliseconds or every N commits: faster, but a crash can lose the last confirmed statements | **(a)**: the guarantee this phase exists for. The benchmark will show the cost (an fsync is roughly 1–20 ms on a laptop). A "faster but may lose the last moment" setting can come later as an explicit choice |
| D5 | Transactions bigger than memory | (a) **limit a transaction to 16,384 changed pages (64 MiB)** with a clear error. (b) no limit: write staged images to the log early, without a commit record, and read them back when needed | **(a)**: much less code where bugs would hide, and the limit is far above what today's tests and benchmark need. (b) fits the same log format, so it can come later if a real case needs it |
| D6 | When checkpoints run | (a) **when the log passes 16 MiB, at close and after recovery**. (b) only at close. (c) only on a CHECKPOINT command | **(a)**: keeps the log and the recovery time bounded without anyone having to remember a command. (b) lets the log grow without limit in a long session |
| D7 | Where the log lives | (a) **a separate file `<name>.rdb-wal`**, tied to its database by a random id. (b) a region inside the `.rdb` file | **(a)**: as the architecture document already says; appending to a file of its own is simple, and the id stops a log from being replayed into the wrong database. Cost: a copy of a closed database needs both files, unless the log is empty (after a clean close it always is) |
| D8 | Read-only tools on a file with an unreplayed log | (a) **replay in memory, write nothing**. (b) refuse, with a hint to open the file once. (c) recover in place | **(a)**: `info` and `check` stay useful right after a crash, and keep the Phase 5 rule that they never change a file |
| D9 | Existing format 2 files | (a) **refuse with a hint; `rustdb upgrade` converts** (1 or 2 to 3). (b) upgrade silently on open | **(a)**: as in Phase 5 (D10): no file is changed without being asked |
| D10 | How crashes are tested | (a) **a simulated disk inside the tests** (crash at every write, unsynced writes lost or torn), **plus a real killed process**. (b) killed processes only | **(a)**: a killed process never loses an unsynced write, so only a simulated disk can show what power loss does, and it can try every crash point in seconds. The killed process checks the real program end to end |

## 13. Build order

The whole phase is built in one go (owner's request, 2026-12-21). Each step is tested,
pushed and CI-checked; the owner approves the finished phase.

1. Storage: the file interface and the simulated disk; the log module (format,
   writer, reader, damage handling) with unit tests.
2. `BufferPool` transactions (staging, staged header, allocate and free through the
   transaction), commit to the log, recovery on open, checkpoints, the write-ahead
   check, format 3 and `rustdb upgrade`. Storage-level crash tests.
3. Catalog and execution: transactions around every statement and `Database` call,
   catalog rebuilt after rollback, read-only replay for `info`, `check` and `tables`,
   the size limit.
4. Crash tests on random SQL workloads, the killed-process acceptance test, mutation
   checks, the benchmark, the specification and docs; owner approval.

## 14. As built (2026-12-22)

All four steps were built in one go, as planned. Where the code differs from the
sections above, or adds to them:

- **Files** (`rustdb-storage/src/fs.rs`): the storage crate reads and writes through a
  small `FileIo` / `FileSystem` interface. `OsFs` is the real disk (with the
  operating-system lock); `MemFs` is the simulated disk of D10. It counts every write,
  length change and sync, can fail from a chosen step on, and simulates a power loss
  four ways: keep every unsynced write, lose them all, keep a random part with the last
  ones possibly torn in 512-byte sectors, or lose the first unsynced write of each file
  and keep the rest (a disk that reordered them).
- **Catalog after a rollback** (§3): `Database` keeps a copy of its in-memory catalog
  when a transaction begins and puts it back on rollback, instead of reading the
  catalog again. `Database::begin`, `commit`, `rollback` and `atomic` exist for the
  executor and for Phase 7.
- **Changes outside a transaction**: `Database` tells its buffer pool to refuse them,
  so a changing call that forgot its transaction is an error in the tests, not a
  silent auto-commit. The buffer pool used on its own still auto-commits each call.
- **The upgrade** (D9) is not logged: it runs in an "upgrade" mode with no log, writes
  every page, then creates the log with a new database id, and writes version 3 into
  page 0 last. An error part way rolls back cleanly; a crash part way can leave the
  old file unreadable, so the command's help keeps saying to back the file up first.
  Format 2 files get no PRIMARY KEY indexes built (they have them).
- **Read-only tools** (D8) open files of versions 1 and 2 too (`info` shows them);
  `check` and `tables` still refuse them with the upgrade hint, as in Phase 5.
- **Page LSN check** (format §5 rule 4) is made when a page is read, not once on open,
  and only in version 3 files.
- **A missing log** is created empty on open (a copy of a closed database), as D7
  allows; the format document says what that cannot detect.
- **One defect found by the tests and fixed before the first commit:** a crash in the
  middle of a checkpoint's log restart can keep the cut and lose the new header, which
  leaves an empty log that starts at an older LSN. Opening it took the "nothing to
  recover" path, so new commits reused LSNs below the data file's, and recovery after
  the next crash would have skipped them. Recovery now restarts such a log after the
  checkpoint. Found while explaining why a mutant survived; a direct test and the
  crash tests (which now commit once more after every recovery, before anything
  checkpoints) cover it.

### Tests

- Log: round trips, a flipped byte anywhere in a record, a log cut at every byte,
  records out of sequence or miscounted, bad headers, another database's log.
- Buffer pool: staging, rollback, the size limit, power loss after commit, a failure
  after the log write, checkpoints by size, read-only replay, the upgrade path, damaged
  free lists, and 1,500 random transactions against a model with clean restarts and
  random crashes.
- Storage crash tests: a fixed workload crashed at **every** write and sync, four ways
  each, with a large cache and with a one-page cache plus a tiny checkpoint limit; then
  a crash at every step of the recovery itself. After each: the state equals the one
  after some whole number of commits, never fewer than returned; a second recovery
  changes nothing; a commit made right after recovery survives the next crash.
- SQL: statements that fail part way (division by zero, a later duplicate key, the
  size limit, a disk error) change nothing in the file or the catalog; a read-only
  open reads the log and writes nothing; 80 crashes spread over a random SQL workload
  (inserts, updates that move rows, deletes, index and table changes) keep whole
  statements and pass `check_tables`.
- A real `rustdb` process killed after 40 confirmed statements: `rustdb check` reads
  the 40 transactions from the log, and the file holds 40 or more whole statements
  with no gap.
- Upgrade: the format 1 test file and a new format 2 test file
  (`crates/rustdb-catalog/tests/data/format2.*`, made with the Phase 5 build).

### Mutation check

20 deliberate bugs, each run against the tests that should catch it. 19 were caught:
committing before the log fsync, keeping images after the last commit, the cache
holding a staged page, a checkpoint that empties the log before syncing the data file
or never syncs it, log checksums or the LSN sequence not checked, another database's
log accepted, recovery skipping the page 0 image, a commit ignoring a changed header,
the checkpoint LSN not recorded, a log that starts too late accepted, a page newer
than the log accepted, the size limit one page late, a failure after the log write
not stopping the pool, a read-only open ignoring the log, a stale empty log kept (the
defect above), a rollback keeping the changed catalog, and a statement that is not
one transaction.

**Survived: applying an image without the redo test.** No test can catch it, because
it changes no result in this design: recovery applies only the newest image of each
page, and the log holds every change made since the last checkpoint, so a page in the
data file is never newer than its newest image. The redo test stays as a safeguard
(format §5 rule 3) and costs one comparison per page.
