# Phase 11 — Backup and Administration: Design Note

Status: decisions D1 to D9 (§2) **approved** by the owner on 2026-12-26, as recommended.
Built, and the phase **approved** on the same day. What differs from the design: §9.

## 1. Goal and promises

Today the only way to back up a database is to stop everything and copy the file. Deleted
rows leave holes that only their own page can use again, and an administrator cannot see who
is connected to a server. After Phase 11:

1. A database can be backed up **while clients read and write it**.
2. A backup is one ordinary `.rdb` file, holding exactly the state after one commit: never
   half a transaction, never damaged pages. Every backup is checked before it counts.
3. A backup that is interrupted (crash, full disk, stop) never looks like a finished one, and
   never replaces an older one.
4. `rustdb restore` never overwrites a database.
5. Space left by deleted rows can be given back to the disk.
6. An administrator sees who is connected and what runs, and can end a session.

## 2. Decisions

| # | Decision | Recommended | Why, and what else is possible |
|---|---|---|---|
| D1 | How a running database is copied | **In small pieces, between the statements of others** (§3). Pages changed meanwhile are copied again; the last few in one turn | Copying in one go is simpler, but everybody waits until it is done, and for longer the larger the file. |
| D2 | What a backup is | **A complete `.rdb` file with a database id of its own** | It can be opened at once. With the same id, a log left over from the original could be taken for the backup's own; with a new id it is refused. Backups of only the changes save space but need a chain of files to restore |
| D3 | Where a server writes backups | **Only into the folder given with `--backup-dir`**, on the server's computer. SQL: `BACKUP` or `BACKUP TO 'name'`, for administrators | Without that limit an administrator who logs in from elsewhere could write files anywhere on the server's computer. Sending the backup to the client is possible later, but needs new messages in the protocol |
| D4 | Backups by themselves | **Yes: `--backup-every 24h --keep 7`** | A backup somebody must remember is forgotten. The alternative, the system's scheduler, would need an administrator's password stored in a script |
| D5 | Restoring to any moment (point-in-time) | **Not now; with replication in Phase 14** | It needs every piece of the log kept, which is also what replication sends. Until then you can lose what was changed since the last backup. The Phase 6 note expected it here |
| D6 | Export as text | **`rustdb dump FILE`: an SQL script** of tables, rows and indexes, without users | Readable, comparable, and independent of our file format. For a served database, dump a backup of it. CSV: Phase 12 |
| D7 | Giving space back | **`rustdb compact FILE`, while nobody uses it**: writes a new file, checks it, then swaps | Doing it while served would need far more code where bugs destroy data |
| D8 | Watching a server | **`SHOW STATUS`, `SHOW SESSIONS`, `STOP SESSION n`**, for administrators | |
| D9 | Starting with the computer | **A guide**: a systemd unit for Linux, Task Scheduler for Windows | A real Windows service needs another library and code that automated tests hardly reach. A server that is killed loses nothing that was committed |

The file format stays at version 5. No new libraries.

## 3. How a running database is copied (D1)

1. The backup is a session like any other. It takes a turn, notes the number of pages, and
   asks the buffer pool to remember from now on **which pages commits change**.
2. In each turn it reads a piece (256 pages, 1 MiB) as of the last commit, then lets the
   others go on. It writes to the target file outside its turns.
3. After the last page, it copies the pages changed meanwhile, again in pieces. It repeats
   this while the list gets shorter, at most five times.
4. In one last turn it copies what is left, and page 0. That is the moment the backup shows:
   all pages now belong to the same commit.

Someone's open transaction does not hold it up: its pages are not committed, so the backup
does not see them. With very many changes, step 4 copies many pages in one turn; it can never
be more than the whole file.

At most one backup runs at a time. The list of changed pages ends with it, also if it fails.

**The target.** Written as `NAME.partial`, forced to disk, opened and checked completely (as
`rustdb check` does), and only then renamed to `NAME`. If `NAME` exists, the backup is
refused at the start. Checking does not hold up clients: it reads the copy.

Time, from one trial on this computer (37 MB, 300,000 rows, median of three): copying the
file 0.17 s, checking it 1.35 s. So the check is most of a backup's work.

## 4. Commands

```text
rustdb backup  FILE TARGET         a database that is not being served
rustdb restore BACKUP FILE         checks BACKUP, then makes FILE from it
rustdb compact FILE
rustdb dump    FILE > script.sql

rustdb serve FILE --backup-dir DIR [--backup-every 24h] [--keep 7]
```

**Restore** refuses if FILE or its log exists; move them away first. The new file gets a new
database id, so the backup and the restored database can both live on.

**Automatic backups** are named `<database>-<date>-<time>.rdb` (UTC). After each success, the
oldest of the files *with exactly such a name, for this database*, beyond `--keep`, are
deleted; no other file in the folder is ever touched. The first one runs at the start if the
newest is older than the interval. A failure goes to the server's log and to `SHOW STATUS`,
deletes nothing, and is tried again after the interval, or after an hour if that is shorter.

**Dump** writes `CREATE TABLE`, `INSERT` in groups, then `CREATE INDEX`, in one state of the
database. `rustdb sql NEW.rdb < script.sql` builds it again. Users are left out: their
password hashes have no SQL form, and a readable file is a bad place for them.

**Compact** copies tables, rows, indexes, users and rights into `FILE.compact`, checks that
it holds the same rows, empties and removes the old log, and renames the new file over the old one in
one step. A crash leaves the old file or the new one. It needs free disk space for a second
copy. It also gets rid of the orphaned pages that `rustdb check` can report. In the trial
above, deleting 90% of the rows left the file at 37 MB.

It does not repair a damaged file: that is what backups are for.

## 5. Watching a server (D8)

- `SHOW STATUS`: version, running since, file and log size, clients, statements so far, cache
  hits, last backup and its result.
- `SHOW SESSIONS`: number, user, address, since when, in a transaction or not, running a
  statement or not and for how long. **Never the SQL**, which may hold private data (as in
  the server's log).
- `STOP SESSION n`: ends the connection; its open transaction is rolled back. Not one's own.

On a server without users everybody is trusted already, so everybody may use them. In
`rustdb sql FILE` there is no server: `SHOW STATUS` shows what exists there, the other two say
so. `BACKUP`, `STOP SESSION` and their results go to the audit log.

## 6. What backups do not protect

- **A backup holds everything**, password hashes included, and is not encrypted. Whoever may
  read the folder reads the data.
- A folder on the same disk is lost with the disk. The guide will say to copy backups
  elsewhere; RustDB does not do that itself.
- Rows deleted long ago can still be in unused space of a file, and so in its backups.
  `rustdb compact` removes them from the file.

## 7. Tests

- **Money test during backups:** clients move money at random while backups run. In every
  backup the sum is right, the check passes, and its state is one that existed.
- **Crash and full disk at every write** of backup, restore and compact, on the simulated
  disk: the database is never harmed, and an unfinished target never has the final name.
- **Clients go on:** the longest wait of a client during a backup is measured and compared
  with the wait without one.
- Leftover log of the original next to a restored file; names with folders in `BACKUP TO`;
  a folder with other people's files in it; the clock going backwards.
- Dump and rebuild give the same answers for every script of the test suite; odd texts
  (quotes, line breaks, other alphabets), NULLs, smallest and largest numbers.
- Rights: every new statement as a user without them.
- A mutation check, as in earlier phases.

## 8. Build order

1. Copying a running database, `rustdb backup` and `restore`; the help text of `upgrade`,
   which still names format 4, is corrected on the way
2. `BACKUP` on a server, automatic backups
3. `dump` and `compact`
4. `SHOW STATUS`, `SHOW SESSIONS`, `STOP SESSION`
5. Crash tests, mutation check, benchmark, guide (backup plan, start with the computer), docs

## 9. As built

As designed, except:

- **Dump** writes CREATE INDEX before the rows, not after: making the index of a big table
  at once can change more pages than one transaction may. It can write the script to a file
  itself, because PowerShell's `>` changes the encoding. It ends with ANALYZE for the tables
  that had statistics.
- **Compact** makes indexes after the rows, which is faster and packs them tighter. That
  takes memory for the rows of the largest table.
- `BACKUP TO` refuses names of the form that automatic backups have, since those may be
  deleted.
- Two backups at once: the second is refused ("another backup is running").
- `restore` also takes files of formats 3 and 4, and says that they need `rustdb upgrade`.
- `SHOW STATUS`, `SHOW SESSIONS` and `STOP SESSION` do not wait for a turn, so they work
  behind a statement that takes hours. The figures are those after the last statement.
- The help text of `rustdb upgrade` names the current format.

**A backup writes pages without the buffer pool**, straight into the new file
(`CopyFile` in rustdb-storage). They are unchanged pages of the last commit, with their
checksums; the database itself is still changed through the buffer pool only.

**Limits.** While `compact` swaps the files, for a moment nobody holds the lock: on Linux
another program opening the database in exactly that moment would go on with the old file.
That is why nobody may use it. `restore` cannot read a backup on write-protected storage.

**Tests:** backups while four clients move money; copying with changes, new and freed pages
between any two turns, and with a transaction open; a failure at every single write of
backup and compact, on the simulated disk, with four kinds of crash for compact and three
for backup; every SQL script of the test suite dumped, rebuilt, compacted and compared.

**Not tested:** starting with the computer (systemd, Task Scheduler), a disk that is really
full, and files larger than 109 MB.

**Mutation check:** 37 deliberate breaks of the new code. 35 make a test fail, three of them
only after tests were added. Two are accepted, because another check behind them does the
same work: looking for an existing target at the start as well as at the end, and comparing
all rows after `compact` as well as checking the file.

Measurements: [BENCHMARKS.md](BENCHMARKS.md). For users: [ADMIN_GUIDE.md](ADMIN_GUIDE.md).
