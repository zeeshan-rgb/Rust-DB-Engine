# RustDB Network Protocol, Version 4

What a client and `rustdb serve` send each other over TCP, or inside TLS 1.3 over TCP if
the server has a certificate. Then the TLS handshake comes first, and a client that starts
without it is told so in a Closing message, unencrypted. The design and its reasons:
[phase9/SERVER_DESIGN.md](phase9/SERVER_DESIGN.md). The code: `crates/rustdb-protocol`.

## Bytes

A message is its length (4 bytes, not counting themselves), its kind (1 byte) and its
content. Numbers are little-endian. A *text* is its length in bytes (4 bytes) and its
UTF-8. A *list* is the number of its elements (4 bytes) and the elements.

A *value* is one byte for its type, then: 0 NULL, nothing; 1 INTEGER, 8 bytes;
2 TEXT, a text; 3 FALSE and 4 TRUE, nothing; 5 REAL, 8 bytes (IEEE 754, finite);
6 JSON, a text; 7 VECTOR, the number of its numbers (4 bytes, 1 to 1000), and each in 4
bytes (IEEE 754, finite).

| Limit | Bytes |
|---|---:|
| Message of a client before it is let in | 4 KB |
| Message of a client | 16 MB + 1 KB |
| Message of a server | 64 MB |

A message with bytes missing or left over, an unknown kind, or text that is not UTF-8
ends the connection.

## Messages

| Kind | Name | Content |
|---:|---|---|
| 1 | Hello | the bytes `RUSTDB`, version (2 bytes), user (text; empty: none) |
| 2 | Password | text |
| 3 | Execute | SQL, one or more statements (text) |
| 4 | Cancel | |
| 5 | Describe | 0: the tables; 1: the CREATE statements of a table (text; empty: all) |
| 6 | Bye | |
| 7 | ExecuteWith | SQL (text), list of values: one for each `?` in it, in order |
| 8 | Follow | history id (8 bytes), LSN (8 bytes): send every commit after it; id 0: send a whole copy once |
| 9 | Applied | LSN up to which the copy has everything on disk (8 bytes) |
| 64 | Welcome | version (2 bytes), server version (text), database name (text) |
| 65 | AskPassword | |
| 66 | Columns | list of texts |
| 67 | Rows | list of rows, each a list of values, at least one |
| 68 | EndOfRows | |
| 69 | Affected | number of rows (8 bytes) |
| 70 | Done | text |
| 71 | Plan | text |
| 72 | Failed | kind of error (1 byte), text |
| 73 | Ready | 1 if a transaction is open, else 0 |
| 74 | Text | text |
| 75 | Closing | why the server closes the connection (text) |
| 76 | Pages | list of pages, each its number (4 bytes) and its 4096 bytes |
| 77 | Copied | the copy is complete |
| 78 | Commits | records of the history of changes ([storage format](RUSTDB_STORAGE_FORMAT.md) §11); one can go on in the next message |
| 79 | Position | LSN of the server's last commit (8 bytes), its clock (8 bytes, milliseconds since 1970) |

Kinds of errors: 1 I/O, 2 corrupt, 3 invalid input, 4 locked, 5 not implemented,
6 syntax, 7 constraint, 8 busy, 9 stopped, 10 permission denied, 11 disconnected.

## Conversation

1. The client sends Hello. The server answers Welcome; or AskPassword, and after the
   Password, Welcome or Failed; or Closing. It asks for a password if the database has
   users, and answers Failed at once if a user is missing then, or given when there are
   none. A client must not send a password unencrypted to another computer. Whoever sends anything else first is cut off
   without an answer.
2. The client sends Execute or ExecuteWith. For each statement run, the server sends Columns, any number
   of Rows and EndOfRows; or Affected, Done or Plan; or Failed, after which the rest did
   not run. Then Ready. SQL that is not valid SQL gives one Failed, and nothing runs.
3. Describe is answered with Text or Failed, then Ready.
4. The client may send only Cancel until it has read Ready. Cancel has no answer of its
   own: the running statement fails as stopped, if it was still running.
5. Bye, or closing the connection, ends the session. An open transaction is rolled back.

6. Follow is for administrators, on a server that keeps a history. With history id 0 the
   server sends Pages and Copied, then Ready. A page can come again; the last one counts, and
   page 0 comes last. Otherwise it sends Commits as they are made, and a Position at least
   every second, until the connection ends; or Failed, then Ready, if it cannot (another
   history, or the commits needed are deleted). Meanwhile the client sends Applied now and
   then; it has no answer.

The server may send Closing at any time between messages, and closes the connection.

The version goes up with every change that older programs would not understand. Hello
starts the same in every version, so that both sides can say that they do not match.

**Versions.** 1: Phase 9. 2: ExecuteWith (Phase 12). 3: REAL, JSON and VECTOR values (Phase 13).
4: Follow and what belongs to it (Phase 14).
