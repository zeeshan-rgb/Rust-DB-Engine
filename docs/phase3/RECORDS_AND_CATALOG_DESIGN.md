# Phase 3 — Records and Catalog Design

Status: **approved** (2026-12-05), decisions D1–D4 in §13. **Revised 2026-12-06** by the
hardening review ([PHASE3_HARDENING_REPORT.md](PHASE3_HARDENING_REPORT.md)): row-id
generations (§6), PRIMARY KEY uniqueness now (D1 changed), adding nullable columns, full
slotted-page validation, and §11 corrected (Phase 3 gives no crash guarantee).
Builds on the approved Phase 2 storage engine and follows the rules in
[phase2/PHASE6_RECOVERY_COMPATIBILITY.md §4](../phase2/PHASE6_RECOVERY_COMPATIBILITY.md).

## 1. Goal

Turn pages into tables and rows. At the end of Phase 3 RustDB can:

- define tables with typed columns and store their definitions on disk (the **catalog**),
- insert, read, update and delete rows, each identified by a **row id**,
- scan all rows of a table,
- drop tables and give their pages back to the free list,
- keep all of this across restarts.

**Completion requirement (roadmap):** store thousands of records across multiple tables
and retrieve the correct records after restarting RustDB.

**Not in Phase 3:** SQL (Phase 4), indexes (Phase 5), transactions and crash atomicity
(Phase 6), concurrency (Phase 7).

## 2. Crate and modules

New crate **`rustdb-catalog`**, as planned in RUSTDB_ARCHITECTURE.md. It depends only on
`rustdb-common` and `rustdb-storage`, and changes pages only through `BufferPool`.

    Database      (database.rs)  one handle: BufferPool + Catalog; the API Phase 4 uses
       |
    Catalog       (catalog.rs)   table definitions, kept on Metadata pages
    TableHeap     (heap.rs)      a table's rows across a chain of Table pages
       |
    SlottedPage   (slotted.rs)   rows inside one page
    Row codec     (row.rs)       a row <-> bytes
    Types         (types.rs)     DataType, Value, Column, TableSchema
       |
    rustdb-storage (Phase 2)

Each module is built and tested in this order, bottom to top.

## 3. Data types and values

| SQL type | Rust value | Stored as |
|----------|-----------|-----------|
| `INTEGER` | `i64` | 8 bytes, little-endian, two's complement |
| `TEXT` | `String` (UTF-8) | u32 length + bytes; checked to be valid UTF-8 on read |
| `BOOLEAN` | `bool` | 1 byte: 0 = false, 1 = true; anything else is damage |
| `NULL` | `Value::Null` | a bit in the row's null bitmap, no bytes |

```rust
enum DataType { Integer, Text, Boolean }
enum Value { Null, Integer(i64), Text(String), Boolean(bool) }
```

No automatic type conversion in Phase 3: inserting `Text("5")` into an INTEGER column is
an error. Conversions, if wanted, belong to the SQL layer (Phase 4).

## 4. Schemas

```rust
struct Column { name: String, data_type: DataType, not_null: bool, primary_key: bool }
struct TableSchema { id: TableId, name: String, columns: Vec<Column> }
```

Rules checked by `create_table`:
- Names (tables and columns) are stored **lowercase**; letters, digits and `_`, not
  starting with a digit, 1–63 bytes. Matches the SQL specification (case-insensitive names).
- Table names are unique; column names are unique within a table.
- 1 to 255 columns, and the whole definition must fit in one catalog page
  (about 4,000 bytes).
- At most one PRIMARY KEY column in Phase 3. A primary key column is always NOT NULL.

Rules checked on every insert and update:
- the number of values equals the number of columns,
- each value matches its column's type, or is NULL,
- NOT NULL columns are not NULL,
- primary key uniqueness: see decision **D1**.

## 5. Row format (inside a page)

    | column count u16 | null bitmap ceil(n/8) bytes | values of non-null columns in column order |

- Bit *i* of the null bitmap (byte i/8, bit i%8, least significant first) is 1 if column
  *i* is NULL.
- The column count is stored so a row can be checked against its schema, and so a later
  `ALTER TABLE ADD COLUMN` can read old rows (missing columns read as NULL).
- Reading a row checks: column count, bitmap padding bits are zero, lengths stay inside
  the record, BOOLEAN is 0 or 1, TEXT is valid UTF-8, no bytes left over. Any failure is
  a `Corrupt` error.
- Example: `(42, 'Ada', NULL)` for `(INTEGER, TEXT, BOOLEAN)` is 2 + 1 + 8 + (4 + 3) = 18 bytes.

Maximum row size: see decision **D3**.

## 6. Slotted page (Table and Metadata pages)

Content layout (offsets relative to the page content, which starts at file offset 24):

| Offset | Size | Field |
|--------|------|-------|
| 0 | 4 | next page in this table's chain (0 = last page) |
| 4 | 2 | slot count |
| 6 | 2 | start of record area (records grow down from the end of the page) |
| 8 | 4 | owner: table id for Table pages, 0 for catalog (Metadata) pages |
| 12 | 4 | next generation (starts at 1, only increases) — was "reserved" before 2026-12-06 |
| 16 | 8 × slot count | slot array: per slot, record offset u16 + record length u16 + generation u32 |

The owner field lets RustDB refuse a row id that points into another table's page, and
detect a page chain that wanders into another table.

    | header 16 | slot 0 | slot 1 | ... -> free space <- ... | record 1 | record 0 |

- **Row id** = (page number, slot number, generation). A row keeps its row id for its
  whole life, except when an update moves it (decision **D2**).
- A deleted row's slot is set to all zeros and can be reused by a later insert into the
  same page. The new row gets the page's next generation (the counter never goes down,
  also when trailing slots are trimmed), so the old row id no longer matches: `get`
  returns `None`, `delete` returns `false`, `update` returns `None`. (Before 2026-12-06
  the row id had no generation and could name a different row after slot reuse.)
- When a page has enough free space in total but not in one piece, it is compacted
  (records moved together, slot numbers and generations unchanged) before the insert or
  update.
- Validation on every access (`slotted::check`): generation counter not 0; slot array
  ends at or before the record area, which ends at or before the page end; empty slots
  are all zero and never last; live slots have length > 0, lie inside the record area,
  have a generation already handed out; no two records overlap. Failures are `Corrupt`.

## 7. Table heap

A table's rows live in a singly linked chain of Table pages starting at the table's
**first page**, which is allocated when the table is created and never changes.

- **Insert:** try the table's last page; if the row does not fit, allocate a new page,
  write the row into it, link it from the old last page, and record the new last page in
  the catalog. Reuse of space freed by deletes: decision **D4**.
- **Get** `(row id)`: read the slot; a deleted slot or unknown row id returns `None`
  (not an error). A row id pointing at a page of another table is an error.
- **Update** `(row id, new values)`: in place if it fits in its page (after compaction if
  needed); otherwise decision **D2**.
- **Delete** `(row id)`: empties the slot. Returns whether a row was deleted.
- **Scan:** a cursor, `scan.next(&mut pool) -> Option<(RowId, Row)>`, page by page,
  slot by slot. It works with the buffer pool's closure API: no page reference is held
  between calls.

## 8. Catalog

- The catalog is stored like a table: a chain of **Metadata** pages whose first page is
  `catalog_root` in the database header (set when the first table is created).
- One catalog record per table:

| Field | Type |
|-------|------|
| table id | u32 |
| first page | u32 |
| last page | u32 |
| reserved | u32, zero |
| table name | u16 length + bytes |
| column count | u16 |
| per column | name (u16 length + bytes), type u8 (1 INTEGER, 2 TEXT, 3 BOOLEAN), flags u8 (bit 0 NOT NULL, bit 1 PRIMARY KEY) |

- The fixed fields come first, so "last page" can be updated in place.
- On open, the whole catalog is read into memory (a map from name to schema). Table ids
  are never reused: the next id is one more than the largest stored id.
- **create_table:** validate, allocate the table's first page, add the catalog record.
- **drop_table:** remove the catalog record, then free every page in the table's chain.
- Lookups are by lowercase name; an unknown table is an `InvalidInput` error.

## 9. `Database` API (what Phase 4 will call)

```rust
let mut db = Database::create("company.rdb")?;          // or Database::open
db.create_table("users", vec![
    Column::new("id", DataType::Integer).primary_key(),
    Column::new("name", DataType::Text).not_null(),
    Column::new("active", DataType::Boolean),
])?;
let rid = db.insert("users", vec![Value::Integer(1), "Ada".into(), true.into()])?;
let row = db.get("users", rid)?;                          // Option<Row>
let rid = db.update("users", rid, new_values)?;           // Option: None if no such row;
                                                          // the row id can change (D2)
db.delete("users", rid)?;                                 // bool
let mut scan = db.scan("users")?;
while let Some((rid, row)) = scan.next(&mut db)? { ... }
db.drop_table("users")?;
db.close()?;
```

Added 2026-12-06: `add_column(table, Column)` (nullable only),
`find_by_primary_key(table, &Value)`, `table_stats(table)`, `check_tables()`.

## 10. Errors

| Situation | Error |
|-----------|-------|
| Unknown table, duplicate name, bad name, wrong value count or type, NOT NULL violated, row too large | `InvalidInput` |
| Primary key already exists | `InvalidInput` (a dedicated constraint error can come in Phase 4) |
| Bad row bytes, bad slot array, bad catalog record, broken page chain | `Corrupt` |

## 11. Crash behaviour in Phase 3

Phase 3 operations that touch several pages (insert into a new page, an update that
moves a row, create, drop or alter table) are **not atomic, and Phase 3 makes no crash
guarantee** until Phase 6.

*Correction (2026-12-06):* this section used to say the order of writes means a crash
leaves at worst an unused page. That is not true: Phase 3 orders its changes in the
buffer pool, but the pool writes dirty pages back in eviction order, so they can reach
the disk in any order. The order below is kept because Phase 6 builds on it:

- new page: write the row into it → link it from the old last page → update catalog.
- create table: allocate first page → add catalog record.
- drop table: remove catalog record → free pages.

`rustdb check` (`Database::check_tables`) reports table and catalog pages that no chain
reaches, and refuses a database whose chains or catalog are inconsistent.

## 12. Tests (planned)

- **Types/row codec:** round trips for every type, NULL in every position, empty and
  maximum-length TEXT, `i64::MIN`/`MAX`, rejection of damaged bytes (bad length, bad
  BOOLEAN, bad UTF-8, wrong column count, trailing bytes).
- **Slotted page:** insert until full, delete and reuse slots, compaction keeps slot
  numbers, damaged slot arrays rejected.
- **Heap:** rows spanning many pages, update in place and moving, delete, scan order,
  row ids of other tables rejected.
- **Catalog:** create, duplicate, invalid names, limits, drop frees all pages
  (checked with `verify`), persistence across reopen.
- **Acceptance:** 3 tables, 5,000 rows each with mixed types and NULLs; close; reopen;
  every row read back by row id and by scan; updates and deletes also survive a reopen.
- **Model test:** random insert/update/delete/get/scan/reopen steps against an
  in-memory model, as in Phase 2.
- **CLI:** `rustdb tables <file>` lists tables and column definitions (read-only).

## 13. Decisions (approved by the owner on 2026-12-05: all four recommendations, option (a))

| # | Decision | Options | Chosen |
|---|----------|---------|--------|
| D1 | PRIMARY KEY uniqueness | (a) enforce in Phase 5 with the index; Phase 3 stores the flag and enforces NOT NULL. (b) enforce now by scanning the table on each insert | ~~(a)~~ **changed to (b) on 2026-12-06** by the owner's hardening request. The scan is behind `Database::find_by_primary_key`, which Phase 5 turns into an index lookup. Cost: O(rows) per insert and per key-changing update |
| D2 | Update that no longer fits in its page | (a) move the row and return a new row id. (b) leave a forwarding pointer so the row id never changes | **(a)**: simpler, and Phase 5 updates indexes on every change anyway |
| D3 | Maximum row size | (a) one page (about 4,000 bytes) until overflow pages are added later. (b) overflow pages now | **(a)**: keeps Phase 3 small; long TEXT gets a clear error |
| D4 | Reusing space freed by deletes | (a) only within the page (later inserts into that page, updates); inserts go to the last page; a later VACUUM reclaims holes. (b) track pages with free space in memory, built by one table scan per open | **(a)** for Phase 3; (b) or a stored free-space map can come with optimization (Phase 8) |
