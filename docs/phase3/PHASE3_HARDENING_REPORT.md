# Phase 3 — Architecture Review and Hardening Report

Date: 2026-12-06. Scope: `crates/rustdb-catalog` (Phase 3) as of commit 457e6ae, its
design note and its part of the storage format. Request: "RustDB Phase 3 — Architecture
Review and Implementation Hardening" (seven required improvements, Phase 6 compatibility
rules, development restrictions).

Everything marked *verified* below was checked in the source and by a test that runs
in `cargo test --workspace`.

---

## 1. Architecture audit

The five layers are kept as they were; each still calls only the layer below it.

| Layer | File | Role | Changed? |
|-------|------|------|----------|
| types | `types.rs` | values, columns, schemas, name rules | + rules for adding a column |
| row | `row.rs` | row ⇄ bytes | + `decode_column` (one column, for key scans) |
| slotted page | `slotted.rs` | records inside one page | slot format (generations), full validation |
| heap | `heap.rs` | chain of pages, `RowId`, cursor | `RowId` + generation, `walk`, `for_each_record`, `check_ends` |
| catalog | `catalog.rs` | table definitions on Metadata pages | exact size limit, `add_column`, end-page check on open |
| database | `database.rs` | public API | PK uniqueness, `find_by_primary_key`, `add_column`, `table_stats`, `check_tables` |

**Phase 2 boundary (verified):** `rustdb-catalog` changes pages only through
`BufferPool::write`, `allocate`, `free` and `set_catalog_root`. It has no file I/O apart
from creating temporary folders in tests, and it never calls `flush`.

**Deviations from the approved design, explained before they were made:**

1. `RowId` gained a third field, `generation` (public API change).
2. Slot entries grew from 4 to 8 bytes, and the page header's reserved u32 became the
   generation counter. `MAX_RECORD_SIZE` went from 4052 to 4048 bytes. The format
   version stays 1 because Phase 3 was not approved yet. Files with tables made by
   457e6ae are refused (`Corrupt`: "generation counter is 0") and must be created again.
3. Decision D1 changed from "uniqueness in Phase 5" to "uniqueness now, by scan", as
   the request asked.
4. New public functions: `Database::add_column`, `find_by_primary_key`, `table_stats`
   and `check_tables`, plus `catalog_record_size` and `MAX_CATALOG_RECORD_SIZE`.

No layer was rewritten and no functionality was removed.

## 2. Existing implementation assessment (457e6ae)

| # | Finding | Severity | Status |
|---|---------|----------|--------|
| F1 | **Stale row ids reach other rows.** After a delete, the next insert into that page reuses the slot, and the old `RowId` then reads, updates or deletes the *new* row. The design note had accepted this ("a row id can name a different row") | High: silent wrong-row access | Fixed (generations) |
| F2 | **Crash claims were false.** Comments and docs said the write order means "a crash leaves at worst unused pages". The buffer pool writes dirty pages back in LRU eviction order, so the order in code does not decide the order on disk | High: documented guarantee that does not exist | Corrected in code comments, design §11 and format §9.3 |
| F3 | **Damaged "last page" could lose rows.** If the catalog's last page was not the real end of the chain, an insert that needed a new page would overwrite that page's `next` and cut off the rest of the chain. Nothing checked it | Medium (damaged files only) | Fixed: checked on open and before linking a new page |
| F4 | **Overlapping records not detected.** A damaged slot array could make two rows share bytes; compaction would then spread the damage | Medium | Fixed |
| F5 | Further damaged structures not detected: an empty last slot, a non-zero empty slot | Low | Fixed |
| F6 | A chain link to a page outside the file or to a free page was reported as `InvalidInput` (caller error) instead of `Corrupt` | Low | Fixed |
| F7 | Cursor ran the page check once per *slot* (O(slots²) per page) | Performance | Fixed: once per call |
| F8 | Catalog size checked, but the limit was not documented and its error message gave no numbers | Low | Exact formula, documented limits, clear message |
| F9 | PRIMARY KEY values not unique (by decision D1) | By design | Changed per request |
| F10 | No way to add a column, although the row format was built for it | Gap | `add_column` (nullable only) |
| F11 | Scan behaviour during changes undocumented; a moved row can be returned twice | Gap | Documented and tested |

Confirmed sound and kept as they were: row codec validation, owner and type check on
every page, loop detection in chains and cursor, scan after drop refused, append-only
inserts (D4), move-on-grow (D2), one-page rows (D3).

## 3. Missing functionality (after this work)

Intentionally not in Phase 3:

- crash atomicity (Phase 6) and transactions or snapshot isolation (Phase 7)
- indexed key lookups (Phase 5)
- rows larger than a page
- reuse of free space across pages
- DEFAULT values, adding NOT NULL columns, and rename, drop or retype of columns
- a stored free-space map
- a persisted table row count

## 4. Changes made

### 4.1 RowId safety (required improvement 1)

- **Generation counter per page.** The header field at content offset 12 is the next
  generation to hand out. It starts at 1 and only goes up, including when trailing
  slots are trimmed, so a reused slot always gets a new generation.
- **Slot entries.** Each slot is now offset u16, length u16, generation u32.
  `insert` stamps the new record with the counter value and increments it.
  `update` keeps the generation, because it is the same row. Compaction keeps it too.
- **`RowId { page, slot, generation }`.** Every operation compares the generation.
  An outdated row id finds nothing: `get` returns `None`, `delete` returns `false`,
  `update` returns `None`. It can never reach a different row.
- **Persisted:** the counter and the slot generations are part of the page, so they are
  covered by its CRC. Test: `generations_survive_a_restart`.
- **Relocation:** when an update moves a row, it returns the new `RowId` (new page,
  slot and generation), and the old id finds nothing even after its slot is reused.
  Tests: `update_that_no_longer_fits_moves_the_row` and the model test's dead-id checks.
- **Counter exhaustion:** a page whose counter reaches 2³²−1 takes no more inserts.
  Existing rows can still be read, updated and deleted.

### 4.2 Catalog limits (required improvement 2)

- **Exact size:** `catalog_record_size = 20 + table name + Σ (4 + column name)`.
  A `debug_assert` checks that the encoded record has exactly this length.
- **Largest possible definition:** 63-byte names and 255 columns give 17,168 bytes,
  far over `MAX_CATALOG_RECORD_SIZE` = 4048. So this limit is the one that binds for
  wide tables:
  - 59 columns always fit;
  - 255 columns fit when every name is at most 11 bytes.
- **Checked before anything changes:** the size is checked in `create_table` before any
  page is allocated, and in `add_column` before anything is written. The error is
  `InvalidInput` and gives the size and the limit.
- **All schema limits are documented** in RUSTDB_STORAGE_FORMAT.md §9.3.

### 4.3 Primary key constraints (required improvement 3)

- `insert` refuses a key that already exists.
- `update` checks only when the key changes, and ignores the row being updated.
- NOT NULL on the key is kept.
- The scan is in `Database::find_by_primary_key` (public) and the private `find_key`.
  It reads one page at a time through `Chain::for_each_record` and decodes only the key
  column (`row::decode_column`). Phase 5 replaces the body with an index lookup; the
  callers stay the same.
- `check_tables` also reports duplicate keys that are already stored, for example ones
  written by a build from before this change.

### 4.4 Schema evolution (required improvement 4)

- **Rules** (in `types::check_new_column`):
  - columns are only added at the end;
  - existing columns never change position, name or type;
  - a new column must be nullable.
- **Old rows are not rewritten.** They store their own column count, so they read added
  columns as NULL (`decode_row` and `decode_column`). An update writes the row at full
  width.
- **Refused:** NOT NULL, PRIMARY KEY, duplicate names, more than 255 columns, and a
  definition over 4048 bytes. Rename, drop and retype have no API.
- **The catalog record grows**, so it may move to another catalog page. The catalog
  keeps the new row id it gets back. Test: `add_column_persists_and_respects_the_limit`.
- **Running scans:** `TableScan` reads the column types on every call, so a column added
  during a scan is included.
- **Future: DEFAULT values and NOT NULL additions.**
  - A later phase stores a default value in the catalog: flag bit 2 "has default", then
    the encoded value after the column's flags. That is a catalog format change.
  - A row stored before the column existed then reads the default instead of NULL.
  - Adding a NOT NULL column becomes allowed when it has a default.
  - Adding NOT NULL without a default needs either an empty table or a full-table
    rewrite. That is a Phase 4 (SQL) and Phase 7 (transactions) decision.

### 4.5 Heap management (required improvement 5)

- **Append-only inserts are unchanged** (D4).
- **Occupancy:** `Database::table_stats` walks the chain and counts pages, rows, row
  bytes and free bytes from each checked page header. It is computed on demand, not
  stored, because a stored free-space map belongs with Phase 8 optimization.
  `rustdb tables` prints these figures.
- **Chain validation:**
  - `Chain::walk` checks every page: its type and owner, its slotted structure, no
    page visited twice, no link outside the file, and no link to a free page. Any
    failure is `Corrupt`.
  - On open, `check_ends` checks each table's first and last page (two reads per table).
  - `insert` refuses to link a new page after a "last" page that already links on, and
    checks this before allocating.
  - `Database::check_tables`, which `rustdb check` now runs, walks every chain. It
    checks that no page belongs to two chains, that the catalog's last page is the real
    end, that every row decodes and meets NOT NULL, and that keys are unique. It counts
    table and catalog pages that no chain reaches.

### 4.6 Cursor behaviour (required improvement 6)

Documented on `Cursor` and `TableScan`, and tested by
`scan_during_changes_behaves_as_documented`:

- rows inserted during a scan are usually returned, because they go to the last page;
- rows deleted before the cursor reaches them are not returned;
- a row updated in place shows its new value if it hasn't been reached yet;
- a moved row can be returned twice.

To update while scanning, collect the row ids first. **There is no snapshot isolation
before Phase 7.**

Unchanged and still tested: the loop bound and the error after a drop, including a drop
followed by re-creating a table with the same name.

### 4.7 Slotted-page integrity (required improvement 7)

`slotted::check` runs on every page access and on every page a scan visits. It checks:

- content size;
- generation counter ≥ 1;
- the slot array ends at or before record start, which is at or before the page end;
- empty slots are all zero and never the last slot;
- live slots have length ≥ 1, lie inside the record area, and carry a generation that
  was already handed out;
- **no two records overlap** (sort by offset, then compare neighbours).

Every failure is `Corrupt`. The tests check that `record`, `insert`, `update`, `delete`,
`walk` and the cursor all report it, rather than returning bytes.

### 4.8 Also changed

- `rustdb check` now runs `check_tables` too and prints tables, rows and unreachable pages.
- `rustdb tables` prints rows, pages and space per table.
- Docs updated: RUSTDB_STORAGE_FORMAT.md §9, the design note (status, §6, §9, §10, §11,
  D1), the roadmap, and this report.

## 5. New tests and results

21 new unit tests, and 3 of the 4 acceptance tests strengthened.

| Module | New tests |
|--------|-----------|
| slotted (4) | reused slot gets a new generation and old ids stop working; trimmed slot reused later still gets a new generation; exhausted generations retire the page; growing update of the last slot; plus `damaged_headers_and_slots_are_rejected` extended to overlaps, generations, empty-slot rules, and errors from every operation |
| heap (4) | stale row ids after slot reuse; generations survive a restart; chain outside the file or into a free page; damaged page reported by every reader; plus extensions for relocation and slot reuse, `for_each_record`, and "no page allocated after a bad last page" |
| row (1) | `decode_column` matches `decode_row`, including shorter old rows |
| types (1) | new columns must be nullable and new |
| catalog (4) | documented size limits hold; exactly 4048 accepted and 4049 refused with nothing allocated; `add_column` persists, moves the record and stops exactly at the limit; open refuses a last page that links on |
| database (7) | duplicate keys refused (replaces the old "duplicates allowed" test); TEXT keys compared exactly; stale row ids; scan during changes; added column reads NULL and survives a restart; `table_stats`; `check_tables` on good data, an unreachable page and a stored duplicate; broken catalog chain |
| acceptance | update keys made unique; the random model test also checks that duplicate keys are refused, that every dead row id stays dead (also after restarts), and that `check_tables` passes with the right row count |

**Results (Windows, Rust 1.100.1):**

- `cargo fmt --all -- --check`: clean.
- `cargo clippy --workspace --all-targets -- -D warnings`: clean.
- `cargo test --workspace`: **172 passed, 0 failed** (151 before).
  - rustdb-catalog: 66 unit and 4 acceptance tests;
  - rustdb-storage: 81 unit and 13 integration tests;
  - rustdb-cli: 6 tests;
  - rustdb-common: 2 tests.
- The CLI was run by hand on the example database: `tables` and `check` both work.

## 6. Performance considerations

Measured with the acceptance suite, whose biggest test fills 3 tables with 5,000 rows each
using an 8-page cache:

| Build | Before (457e6ae) | After |
|-------|------------------|-------|
| debug (`cargo test`) | ~17 s | ~85–96 s |
| release (`cargo test --release`) | 8.2 s | 15.4 s |

- **Primary key scan:** every insert into a table with a key reads the whole table, so
  filling a table costs O(n²) page reads. With a small cache those reads go to disk. This
  is the main cost above, and it is the expected price of decision D1 being "now". Phase
  5's index makes it O(log n). Until then, bulk loading large keyed tables is slow. The
  scan reads one page at a time and decodes only the key column.
- **Page check on every access:** now O(s log s) for s slots (≤ 450 per page) because of
  the overlap check. Single-row operations do one check. The cursor does one check per
  call; before this change it did one per slot.
- **Space:** each slot costs 4 more bytes. That's about 3% for 120-byte rows (34 → 32 such
  rows per page).
- **On open:** two page reads per table for `check_ends`.
- **`check_tables`:** reads every table and catalog page and decodes every row. It runs
  on demand (`rustdb check`), not on open.

## 7. Remaining limitations

- **No crash atomicity or recovery** before Phase 6. Any multi-page operation can be
  half-done on disk after a crash, in any order. `check_tables` detects inconsistent
  chains and unreachable pages; it does not repair them.
- **No transactions or isolation** before Phase 7. A scan can return a moved row twice.
- **Keyed inserts cost O(n)** until Phase 5.
- **A row id is only meaningful with its table.** After a table is dropped and its pages
  are reused by another table, a row id from the dropped table, passed together with the
  other table's name, can match a row there. The owner check stops a row id being used
  with a different *existing* table, but not this case. Phase 4 should not keep row ids
  across DDL; a database-wide generation would close the gap.
- **Unreachable pages** left by interrupted operations are counted, not reclaimed.
- **Rows larger than one page, DEFAULT values, column rename, drop or retype:** not
  supported.

## 8. WAL integration points (Phase 6)

Phase 2 already decided on a redo-only WAL with transaction-local staging (no-steal), in
[../phase2/PHASE6_RECOVERY_COMPATIBILITY.md](../phase2/PHASE6_RECOVERY_COMPATIBILITY.md).
Phase 3 keeps to it:

1. **Page changes:** every Phase 3 change to a page happens inside a
   `BufferPool::write` closure, through `Chain::write` in heap.rs. Phase 6 points
   these at the transaction's staging copy. No Phase 3 code needs to change.
2. **Page LSN:** Phase 3 never reads or writes the Page LSN (page bytes 16–23). It only
   uses the page content, which starts at byte 24. At commit, Phase 6 gives each staged
   page an LSN and logs its full after-image. Recovery replays records with
   `LSN > Page LSN`. A Phase 3 page therefore needs no LSN until it is written by a
   logged transaction.
3. **Pages that change header page 0 directly:** `allocate`, `free` and
   `set_catalog_root` go straight to the file through `DiskManager` today (Phase 2
   design). They must join the transaction too: the page count, free list and catalog
   root must be logged or staged together with the pages that use them.
4. **Multi-page operations that must become one transaction:**
   - an insert that adds a page: new page, link, catalog "last page";
   - an update that moves a row: insert, then delete;
   - `create_table`: catalog root, first page, catalog record;
   - `drop_table`: catalog record, then freeing the pages;
   - `add_column`: catalog record, which may move.

   The order they use today is kept, so Phase 6 can rely on it.
5. **Generations are page data,** so redo of a full page image restores them exactly.
   Nothing extra is logged.
6. **No `flush` for correctness:** Phase 3 never flushes. Phase 6 decides durability.

**Not claimed:** Phase 3 provides no crash atomicity and no transactional guarantee.

## 9. Phase 3 completion recommendation

**Outcome:** Phase 3 approved by the owner on 2026-12-06.

All seven required improvements are implemented and tested. The two serious defects
are fixed:

- F1: stale row ids reached other rows;
- F2: the docs claimed a crash guarantee that doesn't exist.

The other findings are fixed or documented. The Phase 2 boundary holds, and the full
workspace suite, fmt and clippy all pass.

**Recommendation: approve Phase 3**, accepting these known costs and limits:

- O(n) keyed inserts until Phase 5 (§6);
- no crash atomicity until Phase 6;
- the dropped-table row-id case in §7.

Before relying on old `.rdb` files with tables, create them again (§1, deviation 2).
