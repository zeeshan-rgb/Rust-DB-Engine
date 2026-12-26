# RustDB Storage Format, version 7

Status: approved for Phase 2 (2026-12-04); completed by the Phase 2 audit (2026-12-04).
Version 2 (Phase 5 step 2) adds index pages (§4, type 5) and index records in the
catalog (§9.3). Version 3 (Phase 6) adds the write-ahead log (§10), the database id
and checkpoint LSN in page 0 (§6), and replaces the Phase 2 write order (§8). Version 4
(Phase 8 step 2) adds statistics records in the catalog (§9.3), version 5 (Phase 10) users
and rights there, version 6 (Phase 13) new column types, full-text indexes, and records of
views, triggers and functions, version 7 (Phase 14) the history id, kind and backup time in
page 0 (§6) and the history of changes (§11). Files of versions 1 to 6 are converted by
`rustdb upgrade` (§6). Design of version 3:
[phase6/WAL_DESIGN.md](phase6/WAL_DESIGN.md).
Implemented in `crates/rustdb-storage`; design notes in
[phase2/STORAGE_ENGINE_DESIGN.md](phase2/STORAGE_ENGINE_DESIGN.md).

## 1. General rules

| Rule | Value |
|------|-------|
| Files | One database is the data file `<name>.rdb` and its write-ahead log `<name>.rdb-wal` (§10). After a clean close the log holds no records, and the data file alone is the whole database. |
| Page size | 4096 bytes. Page *n* starts at byte `n × 4096`. |
| File length | Exactly `page_count × 4096` once recovery (§10.3) has run. Before it, a crash can leave the file shorter, or with a torn last page; recovery rewrites those pages from the log. (Versions 1 and 2: see §8 for the one exception on open.) |
| Byte order | **Little-endian** for every integer in the file. |
| Page numbers | Unsigned 32-bit. Page 0 is the database header. Largest page number: `2^32 − 2`, so a file holds at most `2^32 − 1` pages (about 16 TiB). |
| "No page" | Stored as page number `0`. This is safe because page 0 can never be a free page, a table page or the catalog root. |
| Locking | While a database is open, RustDB holds an exclusive operating-system lock on the data file and on its log. A second open fails with a `Locked` error. |

## 2. Page header (every page, 24 bytes)

| Offset | Size | Type | Field | Rule |
|--------|------|------|-------|------|
| 0  | 4 | u32 | checksum | CRC-32 (IEEE) of the page, see §3. |
| 4  | 4 | u32 | page number | Must equal the page's position in the file. Catches pages written to the wrong place. |
| 8  | 1 | u8  | page type | One of the identifiers in §4. |
| 9  | 7 | —   | reserved | Must be zero. A non-zero byte is reported as damage. |
| 16 | 8 | u64 | Page LSN | See §5. |

Page content starts at offset 24 and is 4072 bytes long.

## 3. Checksum

- Algorithm: CRC-32/IEEE (polynomial `0xEDB88320` reflected, initial value
  `0xFFFFFFFF`, final XOR `0xFFFFFFFF`). Check value: `CRC("123456789") = 0xCBF43926`.
  This is the same CRC as zip and PNG, so values can be checked with other tools.
- Coverage: **all 4096 bytes of the page**, including the header, with the checksum
  field (bytes 0–3) counted as four zero bytes.
- Written: computed by the storage engine immediately before every page write; no other
  code computes it.
- Read: every page read from disk is checked in this order:
  1. checksum, 2. page number, 3. page type is known, 4. reserved bytes are zero,
  5. page 0 has type Header and no other page does.
  Any failure is a `Corrupt` error naming the page; the page is never returned.

## 4. Page types

| Id | Name | Used for | Who writes it |
|----|------|----------|---------------|
| 0 | — | Invalid (an all-zero page is never valid) | — |
| 1 | Header | Page 0 only | Storage engine only (a commit or a checkpoint) |
| 2 | Metadata | Catalog and other metadata (Phase 3) | Callers, after allocation |
| 3 | Table | Table rows (Phase 3) | Callers, after allocation |
| 4 | Free | Pages on the free list | Storage engine only (freeing a page) |
| 5 | Index | B+Tree node of an index (Phase 5; layout in [phase5/INDEX_DESIGN.md §5](phase5/INDEX_DESIGN.md)). Known to the code since Phase 5 step 1; written to real files from format version 2 (Phase 5 step 2) | `rustdb-index` |
| 6–255 | — | Reserved for future versions; rejected | — |

These numbers are part of the format and must never change. Callers cannot write
Header or Free pages or change a page to those types.

## 5. Page LSN

The 8 bytes at offset 16 are the **Page LSN** (log sequence number).

- **Meaning:** the LSN of the last write-ahead-log record whose change has been applied
  to this page.
- **Serialization:** unsigned 64-bit, little-endian, at bytes 16–23. Covered by the checksum.
- **Value 0** means "no logged change". All pages written by format versions 1 and 2 (no
  write-ahead log) have LSN 0.
- **Set by:** the commit (§10.2). Each page image written to the log gets the LSN of its
  log record, and the page keeps that LSN in the cache and in the data file. A caller
  cannot choose it: a commit overwrites any value set before.
- **Rules** (redo-only recovery, Phase 6):
  1. LSNs start at 1 and strictly increase for the life of the database. They are never
     reused, including after a checkpoint empties the log.
  2. **Write-ahead rule:** a page with Page LSN *L* may be written to the `.rdb` file only
     after the log is durable (fsynced) up to and including *L*.
  3. **Redo test:** during recovery a log record with LSN *r* is applied to a page only if
     `r > Page LSN`, and the page's LSN is then set to *r*. Replaying the same log twice
     therefore changes nothing the second time.
  4. **Validation on read:** a page whose LSN is greater than the last LSN the log or
     the last checkpoint holds was written before its log record, which breaks rule 2.
     Reading it is a `Corrupt` error. (Not checked in version 1 and 2 files, which have
     no log.)

Phase 6 raised the format version to 3, because an older program would ignore a log
that still needs replaying. The upgrade (§6) rewrites no page: version 1 and 2 pages
already have LSN 0.

## 6. Page 0: database header

Offsets are file offsets (the content offset is the file offset minus 24).

| Offset | Size | Type | Field | Rule |
|--------|------|------|-------|------|
| 0–23 | 24 | — | page header | Type 1 (Header), page number 0. |
| 24 | 8 | bytes | magic | `52 55 53 54 44 42 00 00` (`"RUSTDB\0\0"`). |
| 32 | 4 | u32 | format version | `7`. A version `1` to `6` file is refused by a normal open, with a hint to run `rustdb upgrade FILE`, and nothing is written to it. The upgrade builds the PRIMARY KEY indexes (from version 1), writes every page, creates the log with a new database id, and writes `7` here last. From versions 3 to 6 it replays the log if needed and changes only this number and the history id, in a logged transaction, so that upgrade is crash safe. The read-only tools (`info`, `check`, `tables`) open older versions without changing them. Other versions are rejected as damage. |
| 36 | 4 | u32 | page size | Must be `4096`. |
| 40 | 4 | u32 | page count | Pages in the file, including page 0. At least 1. |
| 44 | 4 | u32 | first free page | Head of the free list; 0 = empty. Must be < page count. |
| 48 | 4 | u32 | catalog root | First catalog page (Phase 3); 0 = none. Must be < page count. |
| 52 | 8 | u64 | database id | Version 3: a random, non-zero number chosen when the database is created or upgraded. The log carries the same number (§10.1); a log with another id is refused. Zero (reserved) in versions 1 and 2. |
| 60 | 8 | u64 | checkpoint LSN | Version 3: every logged change up to this LSN is in the data file (§10.4). Zero (reserved) in versions 1 and 2. |
| 68 | 8 | u64 | history id | Version 7: files with the same id and the same last LSN hold the same. Random and non-zero; new when a database is created, upgraded, compacted, restored with a history or promoted, and when a backup is changed for the first time. Zero before version 7. |
| 76 | 4 | u32 | kind | Version 7: 0 main database, 1 copy that follows another server (changed only by that one's commits), 2 backup (its first change makes it kind 0, with a new history id). |
| 80 | 8 | u64 | backup time | Version 7: when a backup was made, in milliseconds since 1970; else 0. |
| 88–4095 | 4008 | — | reserved | Must be zero. |

The Page LSN of page 0 (§5) equals its checkpoint LSN.

All header fields and the checksum lie in the first 512 bytes of the file, and the rest
of page 0 is always zero. A header write torn at a 512-byte sector boundary therefore
leaves either the complete old header or the complete new one.

**Version handling:** the version is checked before any other header field is used.
The rule for future versions: a change that an older program would misread must raise
the version; reserved bytes must stay zero until a version gives them a meaning.

## 7. Free pages and the free list

| Offset | Size | Type | Field |
|--------|------|------|-------|
| 0–23 | 24 | — | page header, type 4 (Free) |
| 24 | 4 | u32 | next free page (0 = end of list) |
| 28–4095 | | — | zero when written; not checked on read |

- The header's "first free page" points to the newest freed page; each free page points
  to the next. Allocation takes the first page of the list; freeing puts a page at the front.
- Every page on the list must have type Free, be inside the file and appear only once.
  Allocation re-checks the type of the page it takes, so a damaged list is reported
  instead of handing out a page that is in use.
- A page with type Free that is **not** on the list is an *orphan*. In versions 1 and 2
  an interrupted free or allocation could leave one (§8); in version 3 a free and the
  header change commit together, so no orphan is made. Orphans are reported by
  `verify` and `rustdb check` as a warning, not as damage; they are never handed out.
  Reclaiming them is left to a later repair command (Phase 11).
- Freed and reused pages are rewritten in full, so no old data survives in them.

## 8. Transactions and crashes (version 3)

Every change to the database happens inside a **transaction** of the buffer pool
(Phase 6). The pages it changes, page 0 included, are private copies until it
commits; then all of them are written to the log (§10.2) and the log is forced to disk
(fsync) **before** the commit returns. Only after that do the pages enter the cache,
from which they reach the data file later: when the cache evicts them, or at a
checkpoint (§10.4). A transaction that does not commit leaves nothing anywhere.

- **What a crash can do:** any crash, a killed process or a power loss, leaves the
  database as it was after the last transaction whose commit returned, possibly plus
  the one whose commit was running. Never a part of a transaction.
- **One transaction** is one SQL statement, or one `Database` call made outside one
  (Phase 6 decision D1), or, since Phase 7, all the statements from `BEGIN` to
  `COMMIT`. Phase 7 changed nothing in the file: a statement inside `BEGIN` that is
  undone on its own is undone in memory and never reaches the log.
- **Size limit:** a transaction changes at most 16,384 pages (64 MiB). One page more is
  refused (`InvalidInput`) and the transaction rolled back.
- **Pages in the data file** are only ever written after their log record is durable
  (write-ahead rule, §5). The data file itself is forced to disk at each checkpoint.

**Versions 1 and 2** had no log; their write order was: allocation by reuse wrote
page 0 then the page, allocation by growth the new page then page 0, freeing the Free
page then page 0, each separately, and a stop in between could leave an orphan free
page (§7) or one extra page past the end. An open of a version 1 or 2 file (by the
read-only tools or the upgrade) still removes such an extra page when it is a
complete, valid page with the next page number; any other length mismatch is damage.

## 9. Table and catalog pages (Phase 3)

Defined in Phase 3 (design: [phase3/RECORDS_AND_CATALOG_DESIGN.md](phase3/RECORDS_AND_CATALOG_DESIGN.md)).
No file written by Phase 2 contains these pages, so the format version stayed 1.
The slot layout changed on 2026-12-06 (generations, 8-byte slots) before Phase 3 was
approved; files with tables made by the earlier Phase 3 build (commit 457e6ae) are
rejected as `Corrupt` and must be created again.

### 9.1 Slotted page

Table pages (type 3) and catalog pages (type 2, Metadata) share one layout. Offsets are
from the start of the page content (byte 24 of the page).

| offset | size | field                                                        |
|--------|------|--------------------------------------------------------------|
| 0      | 4    | next page in the chain, 0 = last page                        |
| 4      | 2    | slot count                                                   |
| 6      | 2    | record start: lowest content offset used by record data      |
| 8      | 4    | owner: table id, 0 for the catalog                           |
| 12     | 4    | next generation: given to the next inserted record; starts at 1, only increases |
| 16     | 8×n  | slots: record offset u16, record length u16, generation u32; all zero = empty |

Record data grows backward from the end of the content (4072 bytes); the slot array grows
forward. A record is 1 to 4048 bytes (`MAX_RECORD_SIZE`: one record and its 8-byte slot
on an empty page). Deleting a record zeroes its slot (slot numbers of other rows never
change); trailing empty slots are removed, but the generation counter is kept. Free space
inside a page is compacted when an insert or growing update needs it, and is reused only
by that page. A page whose counter reaches 2³²−1 takes no more inserts (existing rows can
still be read, updated and deleted).

Every access checks the whole page structure and answers `Corrupt` on any failure: page
type and owner match the chain; generation counter ≥ 1; slot array ends at or before
record start, which is at or before the page end; empty slots are all zero and never the
last slot; live slots have length ≥ 1, lie inside the record area, carry a generation
below the counter; no two records overlap.

A **row identifier** is (page number, slot number, generation). It stays valid until the
row is deleted, or until an update makes the row too large for its page: then the row
moves to the table's last page and gets a new row identifier, which the update returns.
An outdated row identifier never reaches another row: its generation does not match, so
it finds nothing.

A table's pages form a chain from its first page through "next". New rows go to the last
page; a full last page gets a new page linked after it.

### 9.2 Row

| field        | size                | notes                                       |
|--------------|---------------------|---------------------------------------------|
| column count | u16                 |                                             |
| null bitmap  | ceil(count / 8)     | bit i (byte i/8, bit i%8, LSB first) = 1 if column i is NULL; unused bits zero |
| values       | per non-null column | INTEGER: i64, 8 bytes. BOOLEAN: 1 byte, 0 or 1. TEXT: u32 length + UTF-8. REAL: 8 bytes IEEE 754, finite, never -0.0. JSON: as TEXT. VECTOR(n): n × 4 bytes IEEE 754 |

Columns are stored in schema order; types come from the catalog, not the row. A row with
fewer stored columns than the schema reads the missing ones as NULL. Example:
`(1, 'Ada', NULL)` is `03 00 | 04 | 01 00 00 00 00 00 00 00 | 03 00 00 00 41 64 61`
(18 bytes).

### 9.3 Catalog

The catalog is a chain of Metadata pages with owner 0, starting at the header's
`catalog root` (0 = no tables yet). Each record describes one table, from version 2
also one index, from version 4 also statistics, from version 5 also users and rights, and
from version 6 also views, triggers and functions (all below). A table record:

| field        | size                                              |
|--------------|---------------------------------------------------|
| table id     | u32, from 1 to FFFFFFFC                           |
| first page   | u32                                               |
| last page    | u32                                               |
| reserved     | u32, zero                                         |
| table name   | u16 length + bytes                                |
| column count | u16, 1 to 255                                     |
| each column  | name (u16 length + bytes), type u8 (1 INTEGER, 2 TEXT, 3 BOOLEAN; from version 6 also 4 REAL, 5 JSON, 6 VECTOR), flags u8 (bit 0 NOT NULL, bit 1 PRIMARY KEY, others zero), for a VECTOR its dimension u16 (1 to 1000) |

Names are stored lowercase: ASCII letters, digits and `_`, not starting with a digit,
1 to 63 bytes, unique within a table. At most one PRIMARY KEY column, which is always
NOT NULL and whose values are unique (checked by a table scan in Phase 3, by an index
from Phase 5). Loading rejects any record that breaks these rules, duplicate table ids or
names, page numbers outside the file, and a table whose first or last page is not a page
of that table or whose last page links on.

**Statistics records (version 4).** What `ANALYZE` counted, for the query planner; no
answer depends on them. They start with `u32 FFFFFFFF`, which no table id is, then a kind
and the id of the owner:

| kind u8 | owner u32 | then |
|---|---|---|
| 1, table | table id | rows u64, pages u32 |
| 2, column | table id | column position u16, NULLs u64, different values u64, bound size u8 (BOOLEAN 2, INTEGER and REAL 9, others 32), number of bounds u8 (0 or 33), then 33 slots of length u8 + *bound size* bytes, unused bytes zero |
| 3, index | index id | page changes u64, columns u8, then u64 per column: different keys of the first 1, 2, … columns |

Histogram bounds are index keys ([phase5/INDEX_DESIGN.md §4](phase5/INDEX_DESIGN.md)) cut to 32 bytes, in order. An
analyzed table has one table record, one record per column and one per index it had then.
A record's size never changes, so `ANALYZE` replaces it in place. Loading rejects a record
whose owner does not exist, that does not fit its table's columns, or that counts more
than the table's rows. Dropping a table or index deletes its records.

**Security records (version 5).** They start with `u32 FFFFFFFE`, then a kind:

| kind u8 | then |
|---|---|
| 1, user | user id u32 (from the same counter as table ids), flags u8 (bit 0 administrator, others zero), name (u16 length + bytes), password hash (u16 length + bytes): Argon2id as text, `$argon2id$v=19$m=...,t=...,p=...$salt$hash` |
| 2, right | user id u32, table id u32, rights u8 (bit 0 SELECT, 1 INSERT, 2 UPDATE, 3 DELETE, others zero; never 0) |

There is at most one right record per user and table. Loading rejects one whose user or
table does not exist, two users of one name, and users without any administrator.

**Definition records (version 6).** They start with `u32 FFFFFFFD`, then:

| field | size |
|---|---|
| kind | u8: 1 view, 2 trigger, 3 function |
| id | u32, from the same counter as table ids |
| table id | u32: a trigger's table, else 0 |
| name | u16 length + bytes |
| text | u16 length + bytes: the CREATE statement |

A view shares its names with tables; triggers and functions have names of their own. A right
record may name a view's id. Loading rejects two of one kind with the same name, a view named like a
table, and a trigger whose table does not exist.

**Index records (version 2).** They start with `u32 0`, which no table id is:

| field        | size                                              |
|--------------|---------------------------------------------------|
| marker       | u32, 0                                            |
| index id     | u32, never 0; from the same counter as table ids  |
| table id     | u32                                               |
| root page    | u32, the B+Tree's root; it never moves (REINDEX writes a new root here) |
| flags        | u8: bit 0 UNIQUE, bit 1 PRIMARY KEY index, bit 2 full-text (version 6), others zero |
| index name   | u16 length + bytes                                |
| column count | u8, 1 to 16                                       |
| columns      | u8 each, the column's position in the table       |

Every table with a PRIMARY KEY has exactly one PRIMARY KEY index, named
`<table>_pkey`, unique, on that column. Loading rejects an index of an unknown table, a
column position past the table's columns or listed twice, a root outside the file,
duplicate index names or ids (also against table ids), a name not in lowercase form, a
PRIMARY KEY index that does not match its table, a missing PRIMARY KEY index, and any
index record in a version 1 file. Index pages and entries: [phase5/INDEX_DESIGN.md
§4–§6](phase5/INDEX_DESIGN.md).

A full-text index is on one TEXT column and has an entry for each different word of each row:
its key is the word (§4 of the [Phase 13 design](phase13/ADVANCED_DESIGN.md)) as a TEXT.

**Schema limits**

| limit | value |
|-------|-------|
| columns per table | 1 to 255 |
| table or column name | 1 to 63 bytes |
| catalog record (one table definition) | at most 4048 bytes; size = 20 + table name + Σ (4 + column name) |
| consequence | 59 columns always fit; 255 columns fit with names of at most 11 bytes; the largest definition the other limits allow (17,168 bytes) does not |
| row | at most 4048 bytes encoded. The worst schema for this, 255 NOT NULL INTEGER columns, needs 2,074 bytes per row, so every valid schema can store rows |

A definition over the limit is refused before anything is allocated or written.

**Adding columns.** Columns are only added at the end, and must be nullable: rows stored
before the change have fewer columns and read the new one as NULL (§9.2). The catalog
record grows and may move to another catalog page.

Change order: creating a table changes the catalog page (if new), the table's first page,
then the catalog record; dropping a table deletes the catalog record, then frees the
table's pages. These are changes in the buffer pool. Dirty pages reach the disk in
eviction order, so **Phase 3 gives no crash guarantee**; the write-ahead log (Phase 6)
makes these operations atomic.

## 10. Write-ahead log (version 3)

The log is the file `<name>.rdb-wal`, next to the data file. It is created with the
database (or by the upgrade) and holds the transactions committed since the last
checkpoint. Byte order is little-endian, as in the data file.

### 10.1 Log header (64 bytes)

| Offset | Size | Type | Field | Rule |
|--------|------|------|-------|------|
| 0 | 8 | bytes | magic | `"RUSTWAL\0"`. |
| 8 | 4 | u32 | log version | `1`. |
| 12 | 4 | u32 | page size | `4096`. |
| 16 | 8 | u64 | database id | Must equal page 0's database id (§6), else the log is refused as `Corrupt`: it belongs to another database. |
| 24 | 8 | u64 | first LSN | LSN of the first record; never 0. Must be at most the data file's checkpoint LSN + 1, else records are missing and the database is refused as `Corrupt`. |
| 32 | 28 | — | reserved | Must be zero. |
| 60 | 4 | u32 | checksum | CRC-32 (§3) of bytes 0–59. |

A header that fails any rule is damage; the database does not open.

### 10.2 Records

Records follow the header, one after another:

| Size | Type | Field |
|------|------|-------|
| 4 | u32 | record length, all fields included |
| 1 | u8 | record type |
| 8 | u64 | LSN: the previous record's plus 1 (the first record's is the header's first LSN) |
| — | — | body |
| 4 | u32 | CRC-32 (§3) of everything before it in the record |

| Type | Name | Body | Length |
|------|------|------|--------|
| 1 | page image | page number u32, then the whole 4096-byte page with its Page LSN set to this record's LSN and its checksum valid | 4117 |
| 2 | commit | number of page images in the transaction u32 | 21 |

A commit writes one image of every page the transaction changed (page 0 first if it
changed, then the others by page number), then a commit record, in one write, then
forces the log to disk.

### 10.3 Recovery

A normal open reads the log after checking page 0, before anything else reads the
data file:

1. Records are read in order. Reading stops at the first record that is cut short,
   has an unknown type, a wrong length, a wrong checksum, an LSN that is not the
   previous one plus 1, an image whose page fails the page checks (§3) or carries
   another LSN, or a commit whose count differs from the images before it. A crash in
   the middle of a commit leaves exactly such a torn tail.
2. Only transactions whose commit record was read count. Images after the last commit
   are ignored; `rustdb check` reports how many bytes were ignored.
3. Of all counted images, the newest of each page is applied: page 0 first (it gives
   the page count), then every other page whose image LSN is greater than the Page LSN
   in the data file (§5, redo test). A page past the end of the file, or one that fails
   the page checks (a torn write), counts as LSN 0.
4. A checkpoint (§10.4) follows, then the file length is checked (§1).

A crash during recovery is safe: the log is emptied only after the data file is
synced, and a second recovery repeats the same work.

The read-only tools (`info`, `check`, `tables`) do steps 1 to 3 in memory only and
write nothing to either file.

### 10.4 Checkpoints

A checkpoint writes every changed page of the cache to the data file, writes page 0
with the checkpoint LSN set to the last logged LSN, forces the data file to disk, and
only then empties the log: its header is rewritten with first LSN = checkpoint LSN + 1,
the records are cut off, and the log is forced to disk. It runs after a commit that
leaves the log larger than 16 MiB, at close, and after recovery.

A copy of a cleanly closed database needs only the data file: a missing log is
created empty on the next open. If the lost log held committed transactions, their
changes that were only in the log are gone without a trace; pages that had already
reached the data file are newer than the new log, and reading them is reported as
damage (§5). Copying the files of an open database by hand does not give a sound copy: use
a backup.

**Backups (Phase 11)** are ordinary files of this format, complete without a log: page 0 has
a database id of its own and, as checkpoint LSN, the last LSN of the original when the copy
was finished. The log of the original is refused next to a backup, by its id (§10).

## 11. History of changes (version 7)

A server started with `--history DIR` also writes every commit to files in that folder, from
which `rustdb restore --history` and copies repeat it. Code: `rustdb-storage/src/history.rs`.

A file is called `<database>-<history id, 16 hex digits>-<first LSN, 20 digits>.rdbh`. When it
has reached 64 MB, the next commit begins a new one. It starts with 64 bytes:

| Offset | Size | Field |
|--------|------|-------|
| 0 | 8 | `RUSTHIST` |
| 8 | 4 | version, `1` |
| 12 | 4 | page size, `4096` |
| 16 | 8 | history id |
| 24 | 8 | LSN of the first record after it |
| 32 | 8 | when it was begun, in milliseconds since 1970 |
| 40 | 20 | zero |
| 60 | 4 | CRC-32 of bytes 0 to 59 |

Then one record per commit, the first LSN of each following the last LSN of the one before:

| Size | Field |
|------|-------|
| 4 | length of the whole record |
| 8 | first LSN: that of the first page |
| 8 | last LSN: that of the commit record in the log; first LSN + number of pages |
| 8 | time in milliseconds since 1970, never less than the one before |
| 4 | number of pages |
| | for each page: number (4), 1 if it is made from the page before the commit or 0 if from zeros (1), number of runs (2), and each run: place (2), length (2), the bytes |
| 4 | CRC-32 of everything before |

- **A page after the commit** is the old one (or zeros) with the runs put in their places. It
  includes page checksum and page LSN, which are compared: a history repeated on anything but
  the state it follows is refused. New pages, page 0 and commits added from the log after a
  crash come from zeros.
- **Order of writing:** log, fsync, history. The history is forced to disk before the log is
  emptied, not with each commit. On open, a torn end is cut off, and the log's commits after it
  are added, before recovery empties the log.
- **A gap** (the database was changed without its history) begins a new file; nothing is
  repeated across it. If the history has commits that the database has not, the file is an older
  state that was put back: it gets a new history id.
- Whoever repeats commits gives them the same LSNs, and its own database id and checkpoint LSN
  in page 0.
