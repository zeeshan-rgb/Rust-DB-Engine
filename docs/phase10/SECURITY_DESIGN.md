# Phase 10 — Security: Design Note

Status: **approved** by the owner on 2026-12-26, decisions included. Built together with Phase 9 at the owner's request of 2026-12-25 ("start and
complete 2 phases at once"). The decisions in §2 were taken as recommended, without asking
first, and reviewed by the owner with the finished phase.

## 1. Goal and promises

Phase 9 serves a database to every program on this computer. Phase 10 lets it be served to
other computers, to people who may not all do everything. The promises:

1. **Nobody gets in without a password**, once the database has users.
2. **Nobody reads or changes a table they were not given**, by any statement: subqueries,
   INSERT ... SELECT, EXPLAIN and `.schema` included.
3. **Passwords are never stored, logged or sent in the clear** to another computer.
4. **Other computers can only connect encrypted**, to a database with users. There is no
   setting that turns this off.
5. **Who logged in, who failed to, who was refused and who changed rights is on record.**

What it does not promise: the *file* is not encrypted. Whoever may read the `.rdb` file
reads everything in it, and `rustdb sql FILE` asks for no password. The operating system's
file permissions protect the file; the server protects the connection.

## 2. Decisions

| # | Decision | Taken | Why, and what else was possible |
|---|---|---|---|
| D1 | Where users live | In the database file, as catalog records; **file format 5**, `rustdb upgrade` | Backups and crashes then need no extra care: users are changed by the same transactions. A separate file could get lost or out of step |
| D2 | Kinds of users | Administrators, who may do everything, and users, who may do what they were granted. No roles, no owners of tables | Enough for small teams; roles can be added later without changing this |
| D3 | Rights | SELECT, INSERT, UPDATE, DELETE per table. Only administrators change tables, indexes and users | Rights per column or row are far more work and more ways to be wrong |
| D4 | Password storage | Argon2id (crate `argon2`), 19 MB and 2 passes as OWASP recommends, a random salt each | Never write cryptography oneself |
| D5 | Encryption | TLS 1.3 with `rustls`, and `graviola` for the mathematics | `graviola` is the only fast one that builds here without a C compiler. **It is young: its authors ask for caution.** Swapping it for `aws-lc-rs` is one line |
| D6 | When it applies | A database without users works as in Phase 9: this computer only, no login. The first user must be an administrator; from then on everybody logs in | Nothing changes for whoever does not need it |
| D7 | Local file | `rustdb sql FILE` is the owner: no login | A password there would protect nothing (see §1), and it is the way back in when an administrator's password is lost |
| D8 | Audit log | A line on stderr, and in a file with `--audit-log FILE` | |

D4 and D5 add libraries for cryptography. The owner's rule names "networking, logging,
testing and serialization" as uses of established libraries; cryptography is not on that
list, but writing one's own would be a mistake. Storage, SQL, indexes and transactions stay
our own.

## 3. SQL

```text
CREATE USER name PASSWORD 'text' [ADMIN]
ALTER USER name PASSWORD 'text'
DROP USER name
GRANT  right, ... ON table TO user        right: SELECT INSERT UPDATE DELETE, or ALL
REVOKE right, ... ON table FROM user
SHOW USERS
SHOW GRANTS
```

- The words are not reserved: a table may still be called `user`.
- Names follow the rules of table names. Passwords have 8 to 1024 bytes.
- None of them runs inside `BEGIN`, so that the audit log never tells of something that was
  rolled back.
- A user may change their own password. `SHOW GRANTS` shows a user their own rights, an
  administrator everybody's. The rest is for administrators.
- The last administrator can be dropped only from the local file, and only as the last user.
- Dropping a table or a user drops its rights: a new one of the same name starts with none.

## 4. What a statement needs

| Statement | Needs |
|---|---|
| SELECT, EXPLAIN ANALYZE | SELECT on every table it names, subqueries included |
| INSERT | INSERT on the table, and SELECT on the tables it reads |
| UPDATE | UPDATE **and SELECT** on the table, and SELECT on the others it reads |
| DELETE | DELETE **and SELECT** on the table, and SELECT on the others it reads |
| EXPLAIN | what the statement needs |
| BEGIN, COMMIT, ROLLBACK | nothing |
| CREATE/DROP TABLE and INDEX, REINDEX, ANALYZE | administrator |

UPDATE and DELETE need SELECT because their WHERE reads: `DELETE FROM salaries WHERE amount
> 5000` tells how many earn that.

A table that does not exist and one without permission give the same error, so that errors
do not tell which tables exist. `.tables` and `.schema` show only tables with some right.

Rights are looked up for each statement, in the same turn as the statement and in the same
state of the database. So a REVOKE, DROP USER or new password holds from the next statement
of every open connection; a user dropped or given a new password must log in again.

The check has two layers: a walk over the syntax tree lists what the statement needs, and
the binder can then only see the tables on that list. If the walk forgot a place, the
statement would fail instead of leaking.

## 5. Records (file format 5)

Two kinds of catalog records, starting with the marker `u32::MAX - 1`: a user (id, flags,
name, password hash) and a right (user id, table id, rights). See
[RUSTDB_STORAGE_FORMAT.md](../RUSTDB_STORAGE_FORMAT.md). Upgrading from format 4 changes
only the version number, in one logged transaction.

## 6. Logging in

The protocol of Phase 9 already has the messages: Hello (with a user), AskPassword,
Password, then Welcome or Failed.

- A wrong name and a wrong password give the same answer after the same work.
- One password is checked at a time (each takes 19 MB and some 30 ms), and a wrong one is
  answered after half a second.
- The client refuses to send a password unencrypted to another computer.

## 7. Encryption

`rustdb serve FILE --listen 0.0.0.0 --tls-cert cert.pem --tls-key key.pem` serves other
computers. Without both files, or without users, it refuses to start. With a certificate,
every connection must be encrypted, those from this computer too.

`rustdb connect HOST --ca cert.pem --user ann`: the client trusts exactly the certificates
in that file, checks that the server's is one of them (or signed by one) and is made for
HOST. There is no option to skip the check. System certificate stores are not used.

RustDB does not make certificates; the guide shows the `openssl` command.

## 8. Risks

- **Many wrong passwords** can keep the login busy for others. There is no lock-out,
  because that would let anybody lock out an administrator. A firewall is the answer for a
  server reachable from the internet, for which this version is not meant.
- **An open transaction delays a REVOKE or DROP USER**, like every other change: it waits
  for its turn to write. The idle limit ends a silent transaction; a busy one can only be
  ended by stopping the server.
- **Old password hashes** can stay in free space of the file and its log until reused.
- `graviola` needs a processor of about 2015 or newer (x86-64 with AVX2, ADX and BMI2, or
  64-bit ARM), and so does `rustdb` with TLS.

## 9. Steps

1. Users, rights and password hashes: records, format 5, SQL
2. Login over the network, rights checked for every statement
3. TLS, audit log, other computers
4. Attack tests, mutation check, docs

## 10. As built

As designed. Worth knowing:

- **Logging in does not wait for a turn.** The first version did, so nobody could connect
  while a long query ran; a test of Phase 9 found it. Logins now use a copy of the users as
  of the last commit, and the first statement checks again.
- **Tests:** 31 kinds of statements with 64 combinations of rights each; the same errors
  for hidden and missing tables; every message but a password sent instead of one; a
  listener between client and server, who finds neither password, SQL nor data, and who
  flips a bit at 16 places without ever changing an answer; wrong certificates and names;
  a password never sent unencrypted elsewhere.
- **Not tested:** two real computers (all tests run on one), and the password question at
  a real terminal.
- **Mutation check:** 33 deliberate breaks of the security code. 32 make a test fail, five
  of them only after tests were added. One is accepted: a file that says format 4 but holds
  users is refused, and nothing tests that.
- **Cost** (release build, i7-8565U, client and server on one computer, one run): logging in
  takes about 90 ms, most of it the password hash, starting the program included. A lookup
  took 0.36 to 0.39 ms and 50,000 rows 310 to 350 ms, with no visible difference between
  plain and encrypted.
- On Windows with the GNU toolchain, `.cargo/config.toml` selects the older of Windows' two
  ways to get random numbers, because the newer one does not link there.
