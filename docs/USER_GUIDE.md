# RustDB User Guide

From nothing to a database that several people use, with backups and a copy. For version 2.0.1.
The commands were run on Windows while writing this guide, except those for a second computer. To show RustDB to others, use
the [demo guide](DEMO_GUIDE.md).

1. [What RustDB is](#1-what-rustdb-is)
2. [Get the program](#2-get-the-program)
3. [Your first database](#3-your-first-database)
4. [Which command to use](#4-which-command-to-use)
5. [Studio: work in the browser](#5-studio-work-in-the-browser)
6. [The shell: work in a terminal](#6-the-shell-work-in-a-terminal)
7. [SQL, step by step](#7-sql-step-by-step)
8. [Files in and out](#8-files-in-and-out)
9. [Use it from your own programs](#9-use-it-from-your-own-programs)
10. [Users and other computers](#10-users-and-other-computers)
11. [Backups and going back in time](#11-backups-and-going-back-in-time)
12. [A copy that can take over](#12-a-copy-that-can-take-over)
13. [Looking after it](#13-looking-after-it)
14. [When something goes wrong](#14-when-something-goes-wrong)
15. [What RustDB does not do](#15-what-rustdb-does-not-do)
16. [All commands](#16-all-commands)

## 1. What RustDB is

RustDB is a relational database: it keeps tables with rows and answers questions in SQL. It is
one program file, `rustdb.exe`, with nothing to install.

- **A database is one file**, such as `shop.rdb`. Next to it lies `shop.rdb-wal`, the log of the last
  changes. The two belong together: move both, and never delete the second one.
- **What it has confirmed is saved**, even if the power fails a moment later.
- **Several people can use it at once**, through a server that is part of the same program.

## 2. Get the program

**From the release page** (once the release is published): download the Windows file from
<https://github.com/zeeshan-rgb/Rust-DB-Engine/releases>, unpack it, and put `rustdb.exe` into the
folder `D:\RustDB`. The program is not signed, so Windows may warn when you first start it.

**Or build it** from a copy of the repository; this needs [Rust](https://rustup.rs):

```text
cargo build --release -p rustdb-cli
```

The program is then in `target\release`.

Open PowerShell, go to the folder, and see whether it runs. All commands below are typed there:

```powershell
cd D:\RustDB
```

```powershell
.\rustdb.exe --version
```

The folder can have any name. On Linux, write `./rustdb` instead of `.\rustdb.exe`.

## 3. Your first database

```powershell
.\rustdb.exe create first.rdb
```

```powershell
mkdir backups
```

```powershell
.\rustdb.exe serve first.rdb --web-port 4748 --history history --backup-dir backups
```

It answers with two addresses. **Leave this window open:** the database is there as long as the
program runs. **Ctrl+C** stops it cleanly.

Now open <http://127.0.0.1:4748/> in your browser. That is Studio. Type this, and press
**Ctrl+Enter**:

```text
CREATE TABLE hello (id INTEGER PRIMARY KEY, words TEXT);
INSERT INTO hello VALUES (1, 'It works');
SELECT * FROM hello;
```

## 4. Which command to use

| You want | Command | Remember |
|---|---|---|
| Browser, terminal and programs, all at once | `serve FILE --web-port 4748` | **The best choice for everyday use** |
| Only the browser | `studio FILE` | |
| Only one terminal | `sql FILE` | Makes the file if it does not exist |
| A terminal on a running server | `connect` | Needs `serve` in another window |

**Only one program can open a file at a time.** While `serve` or `studio` runs, `sql` answers
`database locked`. Use `connect` then.

## 5. Studio: work in the browser

- **Query** is where you write SQL. **Run** or Ctrl+Enter runs everything, or only what you have
  selected. **Explain** shows how a query would be carried out, without running it.
- **Tables** on the left lists what is there; click one to see its first rows. **Refresh** looks
  again.
- A **red bar** appears while a transaction is open: nothing is saved until you press **Commit**.
  **Roll back** drops the changes.
- **Server** shows who is connected, and the state of the database. **Back up now** makes a backup, if
  the server was started with `--backup-dir`.
- A result shows its first 1,000 rows.

## 6. The shell: work in a terminal

With the server running, in a second PowerShell window:

```powershell
cd D:\RustDB
```

```powershell
.\rustdb.exe connect
```

A statement ends with `;` and may go over several lines. Commands for the shell itself begin with a
point:

| Command | What it does |
|---|---|
| `.tables` | Lists the tables |
| `.schema people` | Shows how a table was made |
| `.read file.sql` | Runs a file of SQL |
| `.import file.csv people` | Adds the rows of a CSV file |
| `.mode csv` (or `json`, `table`) | How results look |
| `.timer on` | Shows how long each statement takes |
| `.help`, `.quit` | Help; leave |

For a single command, without the prompt:

```powershell
.\rustdb.exe connect -c "SELECT * FROM hello"
```

## 7. SQL, step by step

You can run these in Studio or in the shell, from top to bottom.

### Tables and rows

```sql
CREATE TABLE people (id INTEGER PRIMARY KEY, name TEXT NOT NULL, city TEXT, joined INTEGER);
CREATE TABLE loans (id INTEGER PRIMARY KEY, person INTEGER NOT NULL, item TEXT NOT NULL, fee REAL, returned BOOLEAN);

INSERT INTO people VALUES (1, 'Ada', 'Oslo', 2021), (2, 'Bob', 'Lima', 2023), (3, 'Chen', 'Oslo', 2024), (4, 'Dina', NULL, 2024);
INSERT INTO loans VALUES (1, 1, 'Drill', 5.5, TRUE), (2, 1, 'Ladder', 3, FALSE), (3, 2, 'Tent', 12, FALSE), (4, 3, 'Drill', 5.5, FALSE);
```

| Type | Holds |
|---|---|
| `INTEGER` | Whole numbers |
| `REAL` | Numbers with a fraction. Not exact, so keep money in cents as INTEGER where every cent counts |
| `TEXT` | Any text. Write `''` for an apostrophe: `'it''s'` |
| `BOOLEAN` | `TRUE` or `FALSE` |
| `JSON` | Lists and named values |
| `VECTOR(n)` | n numbers, to search for what is similar |

There is no type for dates: write them as TEXT like `'2026-12-27'`, which sorts correctly. `NULL`
means "not known"; look for it with `IS NULL`, never with `=`.

### Asking

```sql
SELECT name, city FROM people WHERE joined >= 2023 ORDER BY name;
SELECT * FROM people WHERE city IS NULL OR city IN ('Lima', 'Rome');
SELECT city, COUNT(*) AS people, MIN(joined) AS first FROM people GROUP BY city ORDER BY people DESC;
SELECT p.name, l.item, l.fee FROM loans l JOIN people p ON p.id = l.person WHERE NOT l.returned ORDER BY p.name;
SELECT p.name, COUNT(l.id) AS loans FROM people p LEFT JOIN loans l ON l.person = p.id GROUP BY p.name ORDER BY loans DESC, name;
SELECT name FROM people WHERE id NOT IN (SELECT person FROM loans);
```

### Changing

```sql
UPDATE loans SET returned = TRUE WHERE id = 2;
DELETE FROM loans WHERE returned AND fee < 4;
```

**Without `WHERE`, UPDATE and DELETE change every row.** Try the condition with a SELECT first.

### All or nothing

Between `BEGIN` and `COMMIT`, several changes are saved together. `ROLLBACK` drops them:

```sql
BEGIN;
DELETE FROM loans;
SELECT COUNT(*) AS left_over FROM loans;
ROLLBACK;
SELECT COUNT(*) AS all_back FROM loans;
```

While your transaction is open, nobody else can change anything, so do not leave it open. After 60
seconds of silence the server rolls it back and disconnects you.

### Rules the database keeps

```sql
CREATE UNIQUE INDEX one_name ON people (name);
CREATE TRIGGER no_negative_fee AFTER INSERT ON loans WHEN new.fee < 0 DO RAISE 'a fee is never negative';
```

From now on both of these are refused, and change nothing:

```sql refused
INSERT INTO people VALUES (5, 'Ada', 'Rome', 2025);
INSERT INTO loans VALUES (9, 2, 'Saw', -1, FALSE);
```

A trigger can also change other tables, for example to note who changed what.

### Views and functions of your own

```sql
CREATE FUNCTION with_tax(fee REAL) RETURNS REAL AS ROUND(fee * 1.2, 2);
CREATE VIEW open_loans AS SELECT p.name AS name, l.item AS item, with_tax(l.fee) AS fee FROM loans l JOIN people p ON p.id = l.person WHERE NOT l.returned;
SELECT * FROM open_loans ORDER BY name;
```

### Searching texts, JSON, and what is similar

```sql
CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT, facts JSON, topic VECTOR(2));
INSERT INTO notes VALUES (1, 'The blue tent is waterproof', '{"tags": ["camping"], "size": 3}', '[1, 0]'), (2, 'The drill needs a new battery', '{"tags": ["tools", "repair"]}', '[0, 1]'), (3, 'Tent pegs are in the box with the drill', '{"tags": []}', '[0.7, 0.4]');
CREATE FULLTEXT INDEX notes_words ON notes (body);
SELECT id, body FROM notes WHERE MATCH(body, 'tent');
SELECT id, body FROM notes WHERE MATCH(body, 'water*');
SELECT id, JSON_TEXT(facts, '$.tags[0]') AS first_tag, JSON_LENGTH(facts, '$.tags') AS tags FROM notes;
SELECT id, body, COSINE_DISTANCE(topic, '[1, 0.1]') AS distance FROM notes ORDER BY distance LIMIT 2;
```

`MATCH` finds rows with all the words; `water*` finds words that begin so. For the last one, the
numbers of a VECTOR usually come from an AI model that turns texts or pictures into numbers. RustDB
does not contain such a model.

### Making it fast

```sql
CREATE INDEX loans_by_person ON loans (person);
ANALYZE;
EXPLAIN SELECT * FROM loans WHERE person = 1;
```

- **An index** makes it fast to find rows by a column. The PRIMARY KEY has one already. Each index
  makes adding rows a little slower.
- **ANALYZE** counts what is in the tables, so that good plans are chosen. Run it after large changes.
- **EXPLAIN** shows the plan: `Scan` reads the whole table, `IndexScan` only what it needs. In a small
  table like this one, reading everything is the right choice.
- **Many rows are added fastest** with several in one INSERT, or between `BEGIN` and `COMMIT`: every
  commit waits for the disk.

Everything else is in the [SQL reference](RUSTDB_SQL_SPECIFICATION.md).

## 8. Files in and out

**CSV in.** The first line names the columns, and the table must exist. Make a file `new.csv`:

```text
id,name,city,joined
10,"Müller, Eva",Bonn,2025
11,Raj,,2026
```

Save it as UTF-8. An empty field becomes NULL. Then:

```powershell
.\rustdb.exe connect -c ".import new.csv people"
```

If one row does not fit, none is added.

**CSV out:** in Studio, **Save as CSV** above a result. In the shell, `.mode csv` and then a SELECT.

**Everything as SQL**, for example to move it elsewhere. Users and rights are not in it. It needs a file
that nobody has open, so take a backup (section 11) or stop the server:

```text
.\rustdb.exe dump first.rdb first.sql
```

## 9. Use it from your own programs

The server must be running. **Give values apart from the SQL, for each `?`.** Never paste texts from
outside into it: that is how databases get broken into.

**Python** (3.9 or later). Install the client from a copy of the repository with
`pip install ./sdk/python`:

```python
import rustdb

with rustdb.connect() as db:                 # 127.0.0.1, port 4747
    db.execute("INSERT INTO people VALUES (?, ?, ?, ?)", (20, "O'Brien", "Cork", 2026))
    db.commit()
    for id, name in db.execute("SELECT id, name FROM people WHERE id >= ?", (10,)):
        print(id, name)
```

**Any language, over HTTP** (the server needs `--web-port`). In PowerShell:

```powershell
$body = @{ sql = "SELECT name, city FROM people WHERE joined > ?"; values = @(2023) } | ConvertTo-Json
(Invoke-RestMethod http://127.0.0.1:4748/api/v1/query -Method Post -ContentType "application/json" -Body $body).results.rows
```

**Rust:** the crate [`rustdb-client`](../crates/rustdb-client/README.md) works with a server, and with
a file directly.

More: [web guide](phase12/WEB_GUIDE.md), [Python client](../sdk/python/README.md).

## 10. Users and other computers

At first there are no users, and everybody **on this computer** can do everything. Other computers
cannot connect. That is right for one person.

**Make users** with the server running, in Studio or the shell. The first one must be an
administrator:

```sql users
CREATE USER root PASSWORD 'choose-a-long-one' ADMIN;
```

From now on everybody must log in. Connect again; the password is asked for:

```text
.\rustdb.exe connect --user root
```

```sql users
CREATE USER ann PASSWORD 'choose-another';
GRANT SELECT, INSERT ON people TO ann;
SHOW GRANTS;
```

Ann can now read and add people, and nothing else. `REVOKE INSERT ON people FROM ann` takes a right
back. `ALTER USER ann PASSWORD '...'` gives a new password.

**Other computers** need users, a certificate, and an open port in the firewall. The
[security guide](phase10/SECURITY_GUIDE.md) goes through it line by line. Then:

```text
.\rustdb.exe serve first.rdb --listen 0.0.0.0 --tls-cert cert.pem --tls-key key.pem
.\rustdb.exe connect dbserver --ca cert.pem --user ann
```

**Do not put it directly on the internet.** It is made for a network you trust.

## 11. Backups and going back in time

**Make a backup** while everybody works: **Back up now** in Studio, or

```powershell
.\rustdb.exe connect -c "BACKUP TO 'monday'"
```

It lies in the backup folder as `monday.rdb`, already checked. Without `TO`, the name is the time.

**Let the server do it by itself**, every day, keeping the last seven:

```text
.\rustdb.exe serve first.rdb --web-port 4748 --backup-dir backups --backup-every 24h --keep 7 --history history --keep-history 8d
```

Copy the backups to another disk or computer: a folder on the same disk is lost together with it.

**Restore a backup** into a new file. Nothing existing is ever overwritten:

```powershell
.\rustdb.exe restore backups\monday.rdb monday-again.rdb
```

**Go back to any moment** after a backup, for example to just before a wrong DELETE. This needs a server
that was started with `--history`; it goes on running meanwhile:

```text
.\rustdb.exe restore backups\monday.rdb before.rdb --history history --until "2026-12-27 14:09 +05:30"
```

The time needs its zone (`+05:30`, or `Z` for UTC), or say how long ago: `10m`, `2h`. Without `--until`
you get everything up to the last change.

**Use the restored file instead of the old one:** stop the server, move the old `first.rdb` **and**
`first.rdb-wal` to another folder, give the new file the name `first.rdb`, start the server, and make
a new backup.

**Try a restore once, before you need it.**

## 12. A copy that can take over

A second server can follow the first, usually by less than a second. It answers questions, and becomes
the main one if the first is lost. The first server must run with `--history`.

On one computer, to try it (in a third window):

```powershell
.\rustdb.exe follow copy.rdb --from 127.0.0.1:4747 --port 4750
```

```powershell
.\rustdb.exe connect :4750 -c "SELECT COUNT(*) FROM people"
```

A change on the copy is refused. If the first server is lost for good, **make sure that it is off**, then:

```text
.\rustdb.exe connect :4750 -c "PROMOTE"
```

Now the copy is the main database. If the old server runs on, you have two different databases that
nobody can join again. A copy is also **not a backup**: a wrong DELETE reaches it at once. For real use
on two computers read the [operations guide](phase14/OPERATIONS_GUIDE.md).

## 13. Looking after it

| When | Do |
|---|---|
| Now and then | `SHOW STATUS;` or **Server** in Studio: did the last backup work, is the history written, does the copy follow? |
| Somebody blocks the others | `SHOW SESSIONS;`, then `STOP SESSION 12;` with the number |
| After large changes | `ANALYZE;` |
| After deleting a lot | Stop the server, then `rustdb compact first.rdb` makes the file smaller. Make a new backup after it |
| After a problem with the disk | Stop the server, then `rustdb check first.rdb` reads every page |
| A new RustDB with a new file format | Backup, then `rustdb upgrade first.rdb` once. It tells you when that is needed |

Start it together with the computer: [administrator's guide](phase11/ADMIN_GUIDE.md).

## 14. When something goes wrong

| You see | It means | Do this |
|---|---|---|
| `is not recognized as the name of a cmdlet` | PowerShell does not find the program | `cd D:\RustDB`, and begin with `.\` |
| `database locked` | Another RustDB window has the file open | Use `connect`, or stop the other one with Ctrl+C |
| `cannot connect` | No server runs, or on another port | Start `serve` in another window. After `studio`, `connect` needs the port that it printed |
| `cannot listen on` | Something uses the port already, often a second RustDB | Stop it, or use `--port 4760` and `--web-port 4761` |
| `another session has an open transaction` | Somebody has not finished with COMMIT or ROLLBACK | Finish it, or `SHOW SESSIONS` and `STOP SESSION` |
| `the session had ended` in Studio | The server was restarted, or somebody stopped your session | Run it again. Version 2.0.0 does not say so and leaves the old result: reload the page (F5) |
| `type error` when comparing | `'5' = 5` compares text with a number | Drop the quotes, or `CAST(x AS INTEGER)` |
| `this database has users` | Somebody made the first user | Connect with `--user NAME` |
| `the backup folder ... does not exist` | RustDB does not make that folder | `mkdir backups` |
| `take an older one` at `restore` | The backup was made after the moment you want | Use an earlier backup |
| `format version` and `upgrade` | The file is from an older RustDB | Copy it, then `rustdb upgrade FILE` |
| Lost the administrator's password | | Stop the server; in `rustdb sql first.rdb`: `ALTER USER root PASSWORD '...'` |
| The computer crashed | Nothing to repair | Start the server again. What was confirmed is there |

## 15. What RustDB does not do

- One change at a time: many small writers queue up. Reading goes on meanwhile.
- One computer accepts changes; copies only read, and a person decides about taking over.
- Files, history and backups are not encrypted on the disk.
- Not in its SQL, among others: dates and times, `BETWEEN`, `LIKE`, `CASE`, `UNION`, `DISTINCT`,
  `OFFSET`, `ALTER TABLE`, foreign keys. Instead of `BETWEEN` use `>=` and `<=`; instead of `DISTINCT`,
  `GROUP BY`; instead of `LIKE` often `MATCH`.
- It is new: it has been tested a lot, but not used for years. Nobody outside the project has examined
  its security. Keep backups.

## 16. All commands

| Command | |
|---|---|
| `rustdb create FILE` | New, empty database |
| `rustdb serve FILE` | Serve it; `--web-port`, `--history`, `--backup-dir` and more: `serve --help` |
| `rustdb studio FILE` | Only for the browser |
| `rustdb connect [HOST:PORT]` | Shell on a server; `--user`, `--ca`, `-c "SQL"` |
| `rustdb sql FILE` | Shell on a file that nobody has open |
| `rustdb follow FILE --from HOST:PORT` | Keep a copy of a served database |
| `rustdb backup FILE NEW` | Copy a database that nobody has open |
| `rustdb restore BACKUP NEW` | Database from a backup; with `--history DIR --until TIME` to any moment |
| `rustdb dump FILE NEW.sql` | Everything as SQL |
| `rustdb info`, `tables`, `check FILE` | Look at a file without changing it |
| `rustdb compact FILE` | Give back the space of deleted rows |
| `rustdb upgrade FILE` | Bring an older file up to date |
