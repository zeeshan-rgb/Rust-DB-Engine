# RustDB Storage Format, version 2

Status: approved for Phase 2 (2026-12-04); completed by the Phase 2 audit (2026-12-04).
Version 2 (Phase 5 step 2) adds index pages (§4, type 5) and index records in the
catalog (§9.3); version 1 files are converted by `rustdb upgrade` (§6).
Implemented in `crates/rustdb-storage`; design notes in
[phase2/STORAGE_ENGINE_DESIGN.md](phase2/STORAGE_ENGINE_DESIGN.md).

## 1. General rules

| Rule | Value |
|------|-------|
| Files | One database is one file, `<name>.rdb`. |
| Page size | 4096 bytes. Page *n* starts at byte `n × 4096`. |
| File length | Always exactly `page_count × 4096` (see §7 for the one exception on open). |
| Byte order | **Little-endian** for every integer in the file. |
| Page numbers | Unsigned 32-bit. Page 0 is the database header. Largest page number: `2^32 − 2`, so a file holds at most `2^32 − 1` pages (about 16 TiB). |
| "No page" | Stored as page number `0`. This is safe because page 0 can never be a free page, a table page or the catalog root. |
| Locking | While a file is open, RustDB holds an exclusive operating-system lock on it. A second open fails with a `Locked` error. |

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
| 1 | Header | Page 0 only | Disk manager only |
| 2 | Metadata | Catalog and other metadata (Phase 3) | Callers, after allocation |
| 3 | Table | Table rows (Phase 3) | Callers, after allocation |
| 4 | Free | Pages on the free list | Disk manager only |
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
- **Phase 2 validation:** none beyond the checksum; any value is accepted and preserved.
  Code before Phase 6 never sets it.
- **Phase 6 rules** (redo-only recovery, approved design):
  1. LSNs start at 1 and strictly increase for the life of the database. They are never
     reused, including after a checkpoint empties the log.
  2. **Write-ahead rule:** a page with Page LSN *L* may be written to the `.rdb` file only
     after the log is durable (fsynced) up to and including *L*.
  3. **Redo test:** during recovery a log record with LSN *r* is applied to a page only if
     `r > Page LSN`, and the page's LSN is then set to *r*. Replaying the same log twice
     therefore changes nothing the second time.
  4. **Validation on open:** a page whose LSN is greater than the last durable LSN in the
     log was written before its log record, which breaks rule 2. It is reported as damage.

Phase 6 will raise the format version to 3 (Phase 5 took version 2 for indexes),
because an older program would ignore a log that still needs replaying. Version 3
programs will open version 2 files (all LSNs 0).
The Page LSN field already exists, so no page needs rewriting for the upgrade.

## 6. Page 0: database header

Offsets are file offsets (the content offset is the file offset minus 24).

| Offset | Size | Type | Field | Rule |
|--------|------|------|-------|------|
| 0–23 | 24 | — | page header | Type 1 (Header), page number 0. |
| 24 | 8 | bytes | magic | `52 55 53 54 44 42 00 00` (`"RUSTDB\0\0"`). |
| 32 | 4 | u32 | format version | `2`. A version `1` file is refused by a normal open, with a hint to run `rustdb upgrade FILE`, and nothing is written to it; the upgrade builds the PRIMARY KEY indexes and writes `2` here last. Other versions are rejected as damage. |
| 36 | 4 | u32 | page size | Must be `4096`. |
| 40 | 4 | u32 | page count | Pages in the file, including page 0. At least 1. |
| 44 | 4 | u32 | first free page | Head of the free list; 0 = empty. Must be < page count. |
| 48 | 4 | u32 | catalog root | First catalog page (Phase 3); 0 = none. Must be < page count. |
| 52–4095 | 4044 | — | reserved | Must be zero. |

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
- A page with type Free that is **not** on the list is an *orphan*. An interrupted free
  or allocation can leave one (§8). Orphans are reported by `verify` and `rustdb check`
  as a warning, not as damage; they are never handed out. Reclaiming them is left to a
  later repair command (Phase 11).
- Freed and reused pages are rewritten in full, so no old data survives in them.

## 8. Write order and process crashes

"Process crash" means the RustDB process stops, but writes it already handed to the
operating system are kept. Power loss and OS crashes are not covered until Phase 6.

| Operation | Writes, in order | If stopped between them |
|-----------|------------------|-------------------------|
| create | header page, fsync | Empty or short file; `open` rejects it. Create it again. |
| allocate (reuse) | header (list head moves on), then the new page | The page is an orphan. |
| allocate (grow) | the new page at the end, then header (count + 1) | One extra page past the end; `open` removes it (below). |
| free | the Free page, then header (list head = page) | The page is an orphan. |
| set catalog root | header | Atomic (one page). |
| buffer pool flush | each changed page, then fsync | Each page is old or new; different pages can disagree. |

**Extra page on open:** if the file is exactly one page longer than the header says, and
that page is a complete, valid page with the next page number, it is the result of an
interrupted growing allocation. Its number was never returned to anyone, so `open`
removes it (truncates the file) and logs a warning. Any other length mismatch is damage.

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
| values       | per non-null column | INTEGER: i64, 8 bytes. BOOLEAN: 1 byte, 0 or 1. TEXT: u32 length + UTF-8 |

Columns are stored in schema order; types come from the catalog, not the row. A row with
fewer stored columns than the schema reads the missing ones as NULL. Example:
`(1, 'Ada', NULL)` is `03 00 | 04 | 01 00 00 00 00 00 00 00 | 03 00 00 00 41 64 61`
(18 bytes).

### 9.3 Catalog

The catalog is a chain of Metadata pages with owner 0, starting at the header's
`catalog root` (0 = no tables yet). Each record describes one table or, from version
2, one index (below). A table record:

| field        | size                                              |
|--------------|---------------------------------------------------|
| table id     | u32, never 0, never reused                        |
| first page   | u32                                               |
| last page    | u32                                               |
| reserved     | u32, zero                                         |
| table name   | u16 length + bytes                                |
| column count | u16, 1 to 255                                     |
| each column  | name (u16 length + bytes), type u8 (1 INTEGER, 2 TEXT, 3 BOOLEAN), flags u8 (bit 0 NOT NULL, bit 1 PRIMARY KEY, others zero) |

Names are stored lowercase: ASCII letters, digits and `_`, not starting with a digit,
1 to 63 bytes, unique within a table. At most one PRIMARY KEY column, which is always
NOT NULL and whose values are unique (checked by a table scan in Phase 3, by an index
from Phase 5). Loading rejects any record that breaks these rules, duplicate table ids or
names, page numbers outside the file, and a table whose first or last page is not a page
of that table or whose last page links on.

**Index records (version 2).** They start with `u32 0`, which no table id is:

| field        | size                                              |
|--------------|---------------------------------------------------|
| marker       | u32, 0                                            |
| index id     | u32, never 0; from the same counter as table ids  |
| table id     | u32                                               |
| root page    | u32, the B+Tree's root; it never moves (REINDEX writes a new root here) |
| flags        | u8: bit 0 UNIQUE, bit 1 PRIMARY KEY index, others zero |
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
