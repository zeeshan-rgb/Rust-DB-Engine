# Phase 14 — Production Hardening and Replication: Design Note

Status: decisions D1 to D12 (§2) **approved** by the owner on 2026-12-26, as recommended.
The finished phase was approved the same day.

This is the last phase of the roadmap.

## 1. Goal and promises

Four things still keep RustDB from being used for data that matters:

- One slow query makes everybody wait, up to the time limit of 30 seconds.
- If the computer dies, what was changed since the last backup is gone.
- A mistake (`DELETE` without `WHERE`) can only be undone back to the last backup.
- Damaged or hostile input is tested with a few thousand random cases, not millions.

After Phase 14:

1. A long SELECT no longer holds up others: they get their turn within milliseconds.
2. A second computer can keep a copy that follows the first, usually less than a second
   behind. It answers questions, and can take over when the first one is lost.
3. A database can be brought back to any moment since a backup.
4. A copy or a restored database always shows the state after a whole number of commits,
   never half of one. A gap or damage in the log is noticed, never skipped.
5. The SQL parser, the protocol and all file readers survive continuous fuzzing.

```text
rustdb serve  shop.rdb --listen ... --history D:\shop-history --keep-history 7d
rustdb follow copy.rdb --from dbserver --ca cert.pem --user root --password-file pw.txt

rustdb restore backup.rdb shop2.rdb --history D:\shop-history --until "2026-12-26 14:05"
```

## 2. Decisions

| # | Question | Recommended | Why, and what else is possible |
|---|---|---|---|
| D1 | Slow queries | **A SELECT pauses about every 10 ms and lets others go on**, while it keeps seeing the state it began with (§3) | Cures the waiting with little change in the storage engine. Real parallel reading would also use several processor cores, but needs a thread-safe buffer pool and indexes: the most delicate code we have, and the wrong thing to rebuild last |
| D2 | What is sent and kept | **The changed bytes of each page, commit by commit** (§4) | Measured below: 9 to 130 times smaller than the whole pages of today's log. Sending SQL is smaller still, but can give different results on the copy |
| D3 | Shape of replication | **One main server; any number of read-only copies** | Several servers that all accept changes need a way to settle conflicts, which is a project of its own |
| D4 | When a commit is confirmed | **When it is on the main server's disk; copies follow** | A dead copy then never stops the main server. The price: if the main computer is lost, the last moments (what had not been sent) are lost too. Waiting for a copy can be added later as an option |
| D5 | Taking over | **By a person: the statement `PROMOTE` on the copy** | Deciding automatically needs at least three computers that vote. Two that only watch each other can both believe they are in charge, and the data splits |
| D6 | Starting a copy | **`rustdb follow` fetches the whole database itself the first time**, over the same connection | Copying files by hand works too, but is easy to get wrong |
| D7 | Any moment again (Phase 11, D5) | **`restore --history DIR --until TIME`**, always into a new file | It uses the same kept history as replication. It never changes the existing database |
| D8 | How long history is kept | **7 days (`--keep-history`)**; off unless `--history` is given | It takes disk space (§4). If the history cannot be written, the server stops accepting changes and says why, instead of leaving a silent gap |
| D9 | File format | **Version 7**, `rustdb upgrade` as before; protocol version 4 | Page 0 must say to which history a file belongs, and whether it is a copy |
| D10 | Fuzzing | **`cargo-fuzz` in a folder of its own, run by GitHub**: a minute per target on every push, longer once a week | It is a test tool, not part of RustDB. It needs a nightly Rust, which this computer does not have; GitHub's Linux machines do |
| D11 | Splitting one database over several computers | **A written study only**, as the requirements say ("sharding research") | |
| D12 | Finishing | **Version number 2.0.0, and a prepared GitHub release** with programs for Windows and Linux. Publishing it stays the owner's step | Today every build calls itself 0.0.1 |

## 3. Long queries that let others go on (D1)

Statements take turns, and today a turn lasts a whole statement. Phase 9 measured: beside a
client that repeats a scan of 186 ms, a lookup of 0.1 ms takes 118 ms.

1. Every scan already looks regularly whether it must stop. At the same place a SELECT
   whose turn has lasted about 10 ms hands the database to the next in line and queues again.
2. Before a commit replaces a page that a paused SELECT may still need, the old page is put
   aside. The SELECT reads the version that belongs to its beginning. When it ends, these
   pages are dropped.
3. If more than 64 MB have been put aside, the SELECT stops pausing and finishes in one
   turn, as today. It never gives a wrong answer and never fails because of this.

**Not cured:** a long UPDATE, CREATE INDEX or COMMIT still takes one turn. A long query
itself gets slower when others are busy, since they now really share.

This is the riskiest part. The code suggests that it fits (all state of a database is behind
one value that a statement holds), but it has not been tried. It is built first; if it does
not hold up, the phase goes on without it, and long reports go to a copy.

## 4. The history of changes (D2, D8)

Measured on 2026-12-26 on this laptop, release build, a table of 100,000 rows, single
statements, each its own commit:

| Statement | Pages changed | Log today | Changed bytes only |
|---|---|---|---|
| INSERT of one row | 2.1 | 8.3 KB | 0.2 KB |
| UPDATE of one row | 1.0 | 4.0 KB | 0.03 KB |
| UPDATE of an indexed column | 3.0 | 12.1 KB | 1.4 KB |

A million single-row inserts would be about 0.2 GB of history instead of 8 GB.

- The log next to the database stays as it is. Whole pages are what repairs a page that was
  half written when the power failed.
- With `--history`, each commit is also written to a file in that folder: its number, the
  time, and for each page the changed bytes and the checksum of the result. Whoever applies
  it compares that checksum, so a mistake stops the copy instead of spreading.
- The history file is not forced to disk with every commit; that would double the wait. It
  is forced **before** the log is emptied. After a crash, what is missing in the history is
  still in the log and is added from there.
- Files are cut into parts of 64 MB. A part is deleted when everything in it is older than
  `--keep-history`.

## 5. Copies (D3 to D6)

- `rustdb follow` keeps a complete database file, applies commits in order, with the same
  numbers as on the main server, through the buffer pool and its own log. A crash of the copy
  is therefore an ordinary recovery, after which it asks for what comes next.
- It serves clients like `rustdb serve`: SELECT works, everything that changes data is
  refused with a message that names the main server. Users and rights are those of the main
  server.
- If the connection breaks it tries again by itself. If it was away so long that the history
  it needs has been deleted, it says so and stops; it does not throw its data away unasked.
- The main server sends only to a logged-in **administrator**, because a copy contains
  everything, password hashes included. Between computers the connection is encrypted, as
  for every client (Phase 10).
- `SHOW STATUS` shows on both sides how far each copy is behind.

**`PROMOTE`** makes the copy a main server with a new history of its own. The old server's
changes no longer fit, so nothing can be mixed up by accident; it can come back only as a
fresh copy, and so must other copies. **What nobody but the person can prevent:** if the old
server still runs and clients still reach it, both accept changes and the data splits. The
guide will say to switch it off first.

## 6. Any moment again (D7)

`restore BACKUP NEW --history DIR --until TIME` checks the backup, applies the commits up to
that time (local time of the computer, or UTC with a `Z`), checks the result, and gives the
file its final name only then. Without `--until` it goes to the last commit in the history.
It refuses if a part is missing or the backup belongs to another history, and says what range
it could reach.

`rustdb compact` and `upgrade` rewrite the file, so they begin a new history: make a backup
right after them. They say so.

## 7. Hardening (D10)

- **Fuzz targets:** SQL text (parse, plan and run on a small database), protocol messages,
  web requests and JSON, opening a damaged database file, the log, the history.
- **Long mixed run:** clients, copies, backups, kills and full disks at random, comparing
  main server and copy in the end; minutes in CI, longer by hand before the phase ends.
- **An own review** of all limits, timeouts and unwanted panics, with a list of what was
  found and fixed.

## 8. Limits that will remain

- One database is as large as one computer can hold, and one writer works at a time.
- History, backups and copies are not encrypted on disk.
- No independent security audit. The advice stays: not directly on the internet.
- "Production hardening" makes failures rarer; only real use over time shows how rare.

## 9. Tests

- **Long queries:** random SELECTs that pause at every possible place while others commit;
  each answer must equal the one for the state it began with. The longest wait of a lookup
  beside a long scan and beside a long join, measured before and after.
- **Copies:** the money test on the main server while a copy is asked: the sum is right every
  time. Connection cut at every message; both sides crashed at every write on the simulated
  disk; in the end both files hold the same rows.
- **Restore:** to every single commit of a random history, compared with the state noted
  then; a missing, damaged or foreign part is refused.
- **Take-over:** `PROMOTE` after the main server was killed; what the copy had confirmed is
  there; the old server's changes are refused afterwards.
- Upgrade of files of all earlier formats; a mutation check; benchmarks with and without
  history and copies.

## 10. Build order

In one go once the decisions are approved. Each step is tested, pushed and CI-checked.

1. Long queries that pause
2. Format 7, the history, restore to any moment
3. Copies: protocol, `rustdb follow`, `PROMOTE`, status
4. Fuzzing, the long mixed run, the review
5. Mutation check, benchmarks, sharding study, guide, version 2.0.0 and the prepared release

## 11. As built

Different from the design above:

- **Times need a zone** (`Z`, `+05:30`) or are an age (`10m`). Rust's standard library does not know
  the computer's local time zone, and guessing it wrong would restore the wrong moment.
- A refused change on a copy does not name the main server; `SHOW STATUS` does.
- A copy that needs history already deleted goes on answering questions and keeps trying (at most
  every 15 seconds), so that nobody loses the copy because of it. It says so once in the log, and
  always in `SHOW STATUS`.
- A promoted copy keeps a history of its own only after it is started again with
  `serve --history`.
- `restore --history` makes a main database with a new history at once.

**The review** (limits, timeouts, unwanted panics) and the tests found, and we fixed:

| Found | Fixed |
|---|---|
| When forcing the history to disk failed once, the next attempt was believed. An operating system can drop the data after reporting such a failure | After one failure nothing is changed and the log is kept until RustDB is started again |
| A copy waited silently for ever if the history was damaged in the middle | It is told after 3 seconds, after which commit |
| `restore` stopped at damage at the end of the history without a word | It warns, with the number of bytes it could not read |
| `restore --history` took any database for a backup, and then refused the moment asked for with misleading advice | It says that the file is no backup |
| The planner could panic for more than 8 joined tables with absurd row counts, as a damaged file can hold | It compares them safely |

**Known and not changed:** the memory limit of a statement (`--max-memory`) is an estimate, and holds
for each statement, not for all together (Phase 9). While a long SELECT is paused, up to 64 MB of old
pages come on top of it.

**Long mixed run:** ten minutes with real programs (`RUSTDB_LONG_RUN=600`, seed 77): 229,036 money
moves, 303 kills of the main server or the copy, 169 backups. No confirmed move was lost, every sum
was right, and the copy and the restored databases equalled the main server's in the end.

**Mutation check:** 33 deliberate breaks. At first 12 were not noticed: 2 had been run against the
wrong tests, and for the other 10 tests were added or sharpened. One of them led to the finding about
`restore` above.

**Long queries** (`pause_bench`, 100,000 rows; ms a lookup takes beside a client that repeats
the query): see the [benchmark](BENCHMARKS.md).

**Not tested:** copies between two real computers (all tests ran on one), a network that is slow or
loses packets, databases larger than a few hundred megabytes, running for days, the prepared release
workflow (it runs only when a tag is pushed).
