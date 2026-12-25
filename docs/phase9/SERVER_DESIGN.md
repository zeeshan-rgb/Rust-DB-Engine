# Phase 9 — Server and Networking: Design Note

Status: **approved** by the owner on 2026-12-25: built as recommended in §12, together with
Phase 10.

Until now one program opens a database file and has it to itself: the operating-system
lock keeps every other program out. Phase 9 adds a server. It opens the file, and any
number of programs on the machine work with it at the same time over a network
connection. The file format does not change (version 4), nor does the SQL.

## 1. Goal

```text
> rustdb serve company.rdb                    (first window)
serving company.rdb on 127.0.0.1:4747 (this computer only)

> rustdb connect 127.0.0.1:4747               (second window; and a third, ...)
rustdb> SELECT COUNT(*) FROM people;
```

And from a Rust program:

```text
let mut db = Client::connect("127.0.0.1:4747")?;
for result in db.execute("SELECT name FROM people")? { ... }
```

Promises, stated so that tests can check them:

1. **The same answers** as the same SQL on the file itself: rows, types, column names,
   messages and errors.
2. **One client is one session** of Phase 7, with all its promises: no dirty reads, one
   writer at a time, first come first served.
3. **A client that disappears leaves nothing behind.** Its open transaction is rolled
   back, its running statement stopped, its place in the queue given up.
4. **What the server confirmed is on disk.** Killing the server loses no confirmed
   commit (Phase 6).
5. **No bytes a client sends can crash the server** or make it reserve memory without
   limit.

## 2. What was measured first

2026-12-24, release build, one laptop (Intel Core i7-8565U, 16 GB, Windows 11), sessions
in threads on one engine, a table of 100,000 rows. One run each: orders of magnitude.

| Question | Result |
|---|---|
| Lookups by primary key, 1 / 16 / 256 sessions | 8,600 / 7,200 / 7,400 per second in all |
| Longest wait of any of 256 sessions | 0.85 s |
| One lookup beside a session that repeats an 83 ms scan | up to 0.8 s instead of 0.1 ms |
| One lookup beside a session that repeats a 3.6 s join | up to **5.8 s** |
| UPDATE beside 0 / 2 / 16 busy readers, median | 0.5 / 1.0 / 3.5 ms |
| Network round trip on the same machine | 0.05 ms |
| Starting 1,000 threads | 33 ms |

What follows:

- Many clients are no problem as long as their statements are short.
- **One slow query stops everyone.** Statements take turns under one engine lock (Phase
  7, D3). In one program that is the user's own doing; on a server one careless client
  would stop all others, for as long as its query runs. §6 deals with it.
- Turns are not handed out fairly: a session may lose against others many times in a
  row. On Linux this is the suspected (not proven) cause of one failed CI run in
  Phase 8, in which writers seemed to wait for readers until they gave up.

## 3. Parts

```text
rustdb connect ─┐                          ┌─ Session ─┐
Rust program ───┼─ TCP ─ rustdb-server ────┼─ Session ─┼─ Engine ─ Database ─ file
rustdb connect ─┘                          └─ Session ─┘
```

- **`rustdb-protocol`** (new): the messages and their bytes, and `Client`. Knows nothing
  about SQL or storage, except for the value types.
- **`rustdb-server`** (new): listens, gives each connection a `Session`, applies limits
  and timeouts, stops cleanly.
- **`rustdb-cli`**: `rustdb serve FILE [--port N]` and `rustdb connect ADDRESS`. The
  shell of `rustdb sql` runs on either a file or a server.
- **`rustdb-transaction`**, **`rustdb-execution`**: a fair engine lock, and statements
  that can be stopped (§6).

The dependency rule still holds: cli → server → execution → … → common.

## 4. The protocol

Our own, small and binary (D1). Each message is a length (4 bytes), a kind (1 byte) and
its content; numbers are little-endian as in the file format, texts are UTF-8 with their
length first.

| From | Message | Content |
|---|---|---|
| client | Hello | the bytes `RUSTDB`, protocol version |
| server | Welcome | protocol version, server version, database name |
| client | Execute | SQL text, one or more statements |
| server | Columns | the result's column names |
| server | Rows | some rows, each value with its type; repeated |
| server | Done | end of one statement: rows changed, or its message or plan |
| server | Failed | the kind of error and its text; the statements after it did not run |
| server | Ready | everything was answered; whether a transaction is open |
| client | Cancel | stop the running statement |
| client | Describe | for `.tables` and `.schema` |
| client | Bye | closes the connection |

- The first message must be a correct Hello. Anything else, such as a web browser that
  was tricked into calling the port, is cut off before any SQL is looked at.
- A different protocol version is refused with a message naming both versions.
- A request may be at most 16 MB. The length is checked before memory is reserved, and
  memory grows only as bytes arrive.
- Rows are sent in pieces of about 64 KB, so neither side needs a whole result in one
  buffer. The server does collect the result before sending (as today): the engine lock
  is free while a slow client reads.

## 5. Connections

- **Threads, no async framework** (D2). Each connection has two: one reads messages, one
  runs statements. The reading thread is what notices Cancel, and a client that is gone,
  while a statement runs.
- At most 100 connections by default (`--max-connections`). One too many gets a clear
  "too many connections" and is closed.
- A connection that ends for any reason drops its `Session`, which rolls back an open
  transaction (Phase 7 already does this).
- **A forgotten transaction blocks every writer.** A client that is silent for 60
  seconds inside `BEGIN … COMMIT` is rolled back and disconnected (`--idle-transaction`,
  D6). Outside a transaction a client may be silent as long as it likes.
- **A client that does not read its answers** is disconnected after 30 seconds without
  progress. It holds no lock meanwhile, unless its own transaction is open.

## 6. Keeping one client from stopping the others

1. **A fair engine lock.** Sessions get their turn in the order they asked, as writers
   already do for the writer token.
2. **Statements can be stopped.** The executor looks at a flag and the clock every few
   hundred rows (in scans, index reads, joins and sorts). A stopped statement fails with
   its own kind of error and is undone like any failed statement; an open transaction
   stays open. Used for:
   - a **time limit** for each statement on the server, 30 seconds by default
     (`--statement-timeout`; 0 for none), not counting the wait for its turn (D5);
   - **Ctrl+C** in the shell, which stops the statement instead of the shell;
   - a client that **disconnected**.

   A COMMIT is never stopped half way. ANALYZE, CREATE INDEX and REINDEX look at the flag
   once per page of the table.

**What this does not solve:** until the limit strikes, a slow query still makes everyone
wait. The real cure is running reads side by side, which needs a thread-safe buffer pool
and indexes: a phase-sized change in the most delicate code we have (D4).

## 7. Who may connect

Passwords, users, permissions and encryption are Phase 10. Until then **anyone who can
reach the port can read and change everything**. So the server accepts connections from
the same computer only: it binds to 127.0.0.1, and refuses to start on any other address
(D3). On a computer with several users, the other users can connect too; `rustdb serve`
says so in its documentation.

## 8. Start and stop

- `rustdb serve` opens the file (recovering it if needed), listens, and prints the
  address. While it runs, the file stays locked: `rustdb sql company.rdb` says that the
  file is in use, and suggests `rustdb connect`.
- One server serves one database file (D7). `CREATE DATABASE` through a server is refused.
- **Ctrl+C** stops the server: no new connections, running statements get 5 seconds, then
  they are stopped; open transactions are rolled back; the file is closed. A second
  Ctrl+C ends at once, which is safe, only the next start takes longer (recovery).
  Noticing Ctrl+C needs a small library, `ctrlc`; the standard library cannot (D8).
- The log on stderr names connections, disconnections and their reason, and stopped
  statements. It never contains SQL text, which may hold private data.

## 9. The shell

`rustdb connect` behaves like `rustdb sql`: same prompts, tables, scripts from a pipe and
exit codes. `.open` works only on files. If the connection breaks, it says so, and that a
transaction left open was rolled back; it does not reconnect silently, since a statement
whose answer got lost may or may not have run.

## 10. Not in Phase 9

- Users, passwords, permissions, TLS, audit log (Phase 10).
- Parameters in SQL (`WHERE id = ?`) and prepared statements, and the public Rust and
  Python SDKs (Phase 12). `Client` is what our own shell needs (D9).
- REST, several databases per server, reads in parallel, compression.
- Running as a Windows service or systemd unit (Phase 11).

## 11. Tests

- **Same answers:** every script of `crates/rustdb-cli/tests/scripts` also runs through a
  server and must print the same.
- **Model test over the network:** several clients transfer money at random, with
  rollbacks, cancels and cut connections; the sum never changes.
- **Disappearing clients:** cut at every message of a conversation, inside and outside
  transactions; afterwards another client can write at once.
- **Bad bytes:** random and mutated messages, wrong lengths, huge lengths, half messages;
  the server keeps serving the others and its memory stays bounded.
- **Killed server:** the process is killed while clients commit; after a restart every
  confirmed commit is there, and none in part.
- **Limits:** time limit, idle transaction, connection limit, slow reader.
- **Fair lock:** with 16 busy readers no session is passed over; checked by counting
  turns, not by the clock, so that a slow CI machine cannot fail it.
- A mutation check and a benchmark (clients against latency and throughput, compared with
  sessions in one program), as in the phases before.

## 12. Decisions for the owner

| # | Question | Options | Recommendation |
|---|---|---|---|
| D1 | Which protocol | (a) **our own, small and versioned** (§4). (b) PostgreSQL's, so that its tools and drivers connect | **(a)**: about a dozen messages that fit our types. With (b) tools expect PostgreSQL's system tables, SQL dialect and types, and fail in confusing ways without them. It can be added later beside ours |
| D2 | How connections run | (a) **threads and the standard library**. (b) Tokio, as the architecture allows | **(a)**: statements take turns anyway, so async gains nothing at 100 connections, and it brings many dependencies |
| D3 | Who may connect before Phase 10 | (a) **this computer only, anything else refused**. (b) other addresses with an explicit flag and a warning | **(a)**: without passwords an open port hands the data to anyone on the network, and warnings are ignored |
| D4 | Slow queries block everyone | (a) **fair turns, time limit and cancel now; parallel reads as a phase of their own later**. (b) parallel reads first, as part of this phase | **(a)**: bounded and testable now. (b) rewrites the storage engine's core at the same time as adding a network |
| D5 | Time limit per statement | (a) **30 seconds, can be changed or switched off**. (b) none by default | **(a)**: without it one bad join stops all clients until someone notices. `rustdb sql` on a file keeps having none |
| D6 | A silent client inside a transaction | (a) **rolled back and disconnected after 60 seconds**, can be changed. (b) waits forever | **(a)**: it blocks every writer. In a shell, a coffee break inside BEGIN costs the transaction; the message says why |
| D7 | Databases per server | (a) **one file per server**. (b) a folder, with the database chosen when connecting | **(a)**: simple, and two servers on two ports do the same job. (b) fits better with the users of Phase 10 |
| D8 | Ctrl+C | (a) **the small library `ctrlc`**. (b) no library: Ctrl+C kills the server and the next start recovers; the shell cannot stop a query | **(a)**: a clean stop, and stopping a query from the shell. It does not touch storage, SQL or transactions |
| D9 | Parameters (`WHERE id = ?`) | (a) **in Phase 12 with the SDKs**. (b) now | **(a)**: they need changes in the parser, binder and planner, and matter once programs build SQL. The protocol has a version, so they can be added |

## 13. Build order

Built in one go once the decisions are approved; each step tested, pushed and CI-checked.

1. Fair engine lock; statements that can be stopped.
2. `rustdb-protocol`: messages, limits, bad-bytes tests.
3. `rustdb-server` and `Client`: connections, sessions, timeouts, clean stop.
4. `rustdb serve` and `rustdb connect`; all scripts through a server; Ctrl+C.
5. Network model test, killed server, mutation check, benchmark, documentation.

## 14. As built

As designed, with these additions and differences:

- **Turns** are handed from each statement to the one that has waited longest; nobody
  races for a lock. A panic in a statement stops the engine: every session is refused at
  once, and the server ends with an error. The next start recovers the last commit.
- **Memory limit.** Not in the design, but needed for promise 5: `SELECT * FROM a CROSS
  JOIN b` could fill the memory within the time limit. The rows a statement keeps (sorts,
  the table a join holds, groups, the result) may take about 256 MB
  (`--max-memory`). It is an estimate, per statement; answers waiting for slow clients
  come on top.
- **`Describe`** got two forms, for `.tables` and `.schema`, and the answer `Text`.
- **Requests one at a time:** a client that sends a second request before the first is
  answered is disconnected; otherwise requests could pile up without limit.
- On Windows, closing a connection does not wake a thread that is reading from it, so
  waiting reads look every 0.2 s whether they should end.
- `ctrlc` stays at version 3.4: the Windows bindings of 3.5 cannot be built with the GNU
  toolchain without extra tools.
- A computer that vanishes from the network without closing its connections (only
  possible once other computers may connect) keeps its places until something is sent to
  it. Inside a transaction the idle limit ends it after 60 seconds.

**Mutation check:** 28 deliberate breaks of the new code. 26 make a test fail, some
only after tests were added. Two are accepted because another check covers them: the watch
left behind after a call (each call sets its own) and the first of two loops in UPDATE.

Since Phase 10 other computers can connect, under conditions:
[../phase10/SECURITY_DESIGN.md](../phase10/SECURITY_DESIGN.md).

Measurements: [BENCHMARKS.md](BENCHMARKS.md). The bytes:
[RUSTDB_PROTOCOL.md](../RUSTDB_PROTOCOL.md).
