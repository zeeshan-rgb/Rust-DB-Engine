# Phase 5 — Indexes: Design Note

Status: **approved** by the owner on 2026-12-06: all eleven recommendations in §12.
All steps of §13 are built ("As built" there). **Phase 5 approved** by the owner on
2026-12-22 (built in e990039 and earlier steps, CI green).

Phase 5 adds B+Tree indexes, our own implementation on top of the Phase 2 storage
engine. It keeps every earlier rule: each page change goes through the BufferPool,
statements are checked before they write, NULLs follow SQL's three-valued logic, and no
crash or transaction guarantee is claimed before Phase 6. An index is a second copy of
some of a table's data. After a crash (before Phase 6), the index and its table can
disagree. §10 says how that is found and repaired.

## 1. Goal

```sql
-- Every table with a PRIMARY KEY gets an index on it automatically.
CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT NOT NULL, city TEXT);
CREATE TABLE orders (id INTEGER PRIMARY KEY, customer INTEGER, amount INTEGER);

-- Secondary indexes, unique or not, on one or more columns.
CREATE INDEX orders_customer ON orders (customer);
CREATE UNIQUE INDEX customers_name_city ON customers (name, city);
DROP INDEX customers_name_city;

-- These now read a few pages instead of the whole table:
SELECT * FROM customers WHERE id = 42;
SELECT id, amount FROM orders WHERE customer = 7 AND amount >= 100;
DELETE FROM orders WHERE id < 1000;
SELECT c.name FROM customers c
WHERE NOT EXISTS (SELECT 1 FROM orders o WHERE o.customer = c.id);  -- one lookup per customer

-- And show it (D9):
EXPLAIN SELECT * FROM orders WHERE customer = 7;
--   Filter (#1 = 7)
--     IndexScan orders using orders_customer (customer = 7)
```

Today a PRIMARY KEY check reads the whole table, so each INSERT costs one table scan.
Loading n keyed rows costs O(n²), and a correlated subquery over two tables of n rows
costs n full scans. After Phase 5, both become O(log n) per row.

**Not in Phase 5:** choosing between plans by cost (Phase 8). Also left for Phase 8:
using indexes for joins, ORDER BY and `IN (...)` lists; statistics; and covering
(index-only) scans. Crash safety of index changes waits for Phase 6. Indexes on
expressions and partial indexes are not planned yet.

## 2. What changes, crate by crate

| Crate | Change |
|-------|--------|
| `rustdb-index` (new, as planned in RUSTDB_ARCHITECTURE.md) | Key encoding (§4), node pages (§5), the B+Tree: search, insert, delete, range cursor, structure check (§6). It knows pages and byte keys, nothing about tables or SQL. |
| `rustdb-storage` | Page type 5 `Index`. Format version 2, and reading version 1 only for the upgrade (§8). |
| `rustdb-catalog` | Index records in the catalog (§7). `Database` keeps every index up to date on insert, update and delete, checks unique indexes before writing, creates the PRIMARY KEY index, and has `create_index`, `drop_index`, `reindex` and `index_scan`. `find_by_primary_key` uses the index. `check_tables` checks indexes too. |
| `rustdb-sql` | `CREATE [UNIQUE] INDEX`, `DROP INDEX`, `REINDEX`, `EXPLAIN`. |
| `rustdb-execution` | Index choice in the planner (§9), an `IndexScan` operator, and unique checks through indexes instead of collecting every key of the table. |
| `rustdb-cli` | `rustdb upgrade FILE` (§8). `.schema` shows indexes; `rustdb check` reports them. |

## 3. SQL

    CREATE [UNIQUE] INDEX name ON table (col, ...);
    DROP INDEX name;
    REINDEX table;            -- D11: rebuild every index of the table from its rows
    EXPLAIN statement;        -- D9: print the plan instead of running it

- **Names:** index names follow the table-name rules (lowercase, 1–63 bytes). They are
  unique among indexes in the database, and may equal a table name.
- **Columns:** 1 to 16 columns, each named at most once, in the order given. The order
  matters: an index on `(a, b)` helps `WHERE a = 1` and `WHERE a = 1 AND b > 2`, but
  not `WHERE b = 2`.
- **PRIMARY KEY:** the table's PRIMARY KEY gets a unique index named `<table>_pkey`.
  It is created with the table and dropped with it. `DROP INDEX` refuses it. If that
  name is already taken by another index, CREATE TABLE is refused.
- **CREATE INDEX on a table with rows** reads every row and builds the index. A UNIQUE
  index is refused if two rows already have the same key: "cannot create unique index
  x: rows 3:1:1 and 9:4:1 both have (name, city) = ('ada', 'oslo')". A refused
  CREATE INDEX leaves nothing behind (its pages are freed). Before Phase 6, a crash
  part way can still leave unreachable pages behind.
- **DROP TABLE** drops the table's indexes and frees their pages.
- **UNIQUE:** a unique index refuses a second row with the same key. Rows whose key
  holds a NULL in any column are never duplicates (D5). The error has the same form as
  the PRIMARY KEY error: "constraint violated: duplicate key in unique index x: (name,
  city) = ('ada', 'oslo'): another row already has it".

## 4. Key encoding (D3)

Each indexed value is turned into bytes whose plain byte order (memcmp) is the SQL
sort order. A composite key is the encodings of its columns placed one after another.

| Value | Bytes |
|-------|-------|
| NULL | `00` |
| BOOLEAN | `01`, then `00` for FALSE or `01` for TRUE |
| INTEGER | `01`, then 8 bytes big-endian with the sign bit flipped (so −1 < 0 < 1 as bytes) |
| TEXT | `01`, then the UTF-8 bytes, with each `00` written as `00 FF`, then the end mark `00 00` |

- NULL sorts before every value, as in `ORDER BY ... ASC` today.
- TEXT compares byte by byte, like the engine's own comparison (`expr::compare`
  compares UTF-8 bytes). An index scan and a table scan therefore agree on the order.
- Every encoding shows where it ends. So `encode(a) ‖ x` never sorts in between two
  other keys by accident, and a key followed by a row id (§5) sorts as key first.
- A column's type is fixed in the catalog, so the bytes never mix types.
- **Size (D6):** an encoded key can be at most **990 bytes**: about 980 bytes of TEXT
  in a one-column index. A longer key is refused with a clear error, at INSERT and
  UPDATE (before writing) or at CREATE INDEX. The limit makes sure four entries
  always fit on one node page, which splitting needs.

A test checks the encoding against `expr::compare` for random value pairs and for
the edge cases: `i64::MIN`, `i64::MAX`, empty text, text holding `\0`, and one text
that is a prefix of another.

## 5. Index pages (page type 5)

Each B+Tree node is one page of the new type 5, `Index`. Its content (4072 bytes)
starts with a 16-byte node header:

| offset | size | field |
|--------|------|-------|
| 0 | 1 | kind: 1 leaf, 2 internal |
| 1 | 1 | reserved, zero |
| 2 | 2 | entry count |
| 4 | 4 | owner: the index id |
| 8 | 4 | leaf: next leaf (0 = last). Internal: the leftmost child |
| 12 | 2 | data start: lowest offset used by entry data |
| 14 | 2 | level: 0 for leaves, the parent's level is one more than its children's |
| 16 | 2×n | offsets of the entries, sorted by key |

Entries grow backward from the end of the content, as in the slotted page:

- **Leaf entry:** `u16 length ‖ key bytes ‖ row id` (page u32, slot u16, generation
  u32, all big-endian; 10 bytes).
- **Internal entry:** `u16 length ‖ separator ‖ child u32`. The child holds the keys
  at or above the separator, and below the next separator.

**Every entry is unique (D4).** Each leaf entry is `key ‖ row id`, so a non-unique
index never holds two equal entries, and deleting one row's entry finds exactly that
entry. Separators are copies of full leaf entries, so they are unique too.

**The root page never moves.** When the root splits, its entries move to two new pages
and the root becomes their parent. So the catalog stores the root once and never
rewrites it, and the tree's height grows by one.

**Every read checks the node:** the page type and owner, the kind and the level, that
the entries are sorted and inside the page, and that the lengths add up. A failure is
`Corrupt`, naming the page.

## 6. The B+Tree (crate `rustdb-index`)

- **Search:** go down from the root, choosing the child by binary search on the
  separators. Then binary search within the leaf.
- **Range cursor:** start at the first entry ≥ the lower bound, follow `next leaf`,
  and stop after the upper bound. Like the table cursor, it holds no page between
  calls. It keeps the last entry it returned and finds its place again from that key
  each time, so it stays correct while the tree changes. Statements that write still
  collect their rows before writing, as now.
- **Insert:** go down, remembering the path. Put the entry in the leaf. A full leaf
  splits in the middle by bytes, not by count, and the separator goes up to the
  parent; this may repeat up to the root.
- **Delete (D7):** remove the entry. Nodes are **not merged or rebalanced**. A leaf
  that becomes empty stays in the tree and takes later keys in its range. The tree
  never gets shorter. `REINDEX` builds it again compactly.
- **Build:** CREATE INDEX and REINDEX sort all entries, then fill leaves to about 90%
  from left to right and build the levels above. This is faster than one insert per
  row, and the result is compact.
- **Free all:** `drop` frees every page of the tree.
- **Check:** walk the whole tree. All leaves are at the same depth, levels go down by
  one at each step, every node's keys lie between its separators, the leaf chain
  visits the leaves in key order, no page appears twice, and every page has the right
  owner.

## 7. Catalog (format version 2)

Index definitions are catalog records in the same Metadata chain as tables. A table
record starts with its table id, which is never 0. An index record starts with
**`u32 0`**, so a loader can tell them apart without changing the table record:

| field | size |
|-------|------|
| marker | u32, 0 |
| index id | u32, never 0. Taken from the same counter as table ids, so a page's owner says which table or index it belongs to |
| table id | u32 |
| root page | u32 |
| flags | u8: bit 0 UNIQUE, bit 1 PRIMARY KEY index, other bits zero |
| index name | u16 length + bytes |
| column count | u8, 1 to 16 |
| columns | u8 each: the column's position in the table |

When the catalog loads, it refuses: an index of an unknown table, a column position
past the table's columns, a column listed twice, a root outside the file, duplicate
index names or ids, a PRIMARY KEY table with no PRIMARY KEY index, and a PRIMARY KEY
index whose column is not the key.

## 8. File format version 2 and upgrade (D10)

The new page type and the catalog's index records are things a version 1 program
would misread: it would report the index pages as damage. So the format version goes
up to **2**. Version 2 is what Phase 5 writes. The redo-only log planned for Phase 6
will be version 3. PHASE6_RECOVERY_COMPATIBILITY.md and STORAGE_FORMAT §5 will be
corrected to say so.

Recommended upgrade: an explicit command.

    rustdb upgrade shop.rdb
    upgraded shop.rdb from format 1 to 2: built 3 PRIMARY KEY indexes (15,220 rows)

- Opening a version 1 file in any other way is refused, and nothing is written: "shop.rdb
  uses file format 1; run `rustdb upgrade shop.rdb` to convert it to format 2".
- The upgrade checks the whole file first (`check_tables`). It then builds every
  PRIMARY KEY index, writes their catalog records and, last, the version number in page
  0. If it stops part way, the file is still version 1 with some unreachable pages; run
  the upgrade again.
- A small version 1 file made by the current build is kept in the test data, so
  the upgrade is tested on a real format 1 file.

## 9. Planner: when an index is used (D8)

Phase 5 uses fixed rules; Phase 8 replaces them with costs.

1. **Where:** the FROM clause has a single table. This covers SELECT, UPDATE, DELETE
   and subqueries over one table, including correlated ones. Joins keep their current
   plans (Phase 8).
2. **Usable conditions:** split WHERE at the top-level ANDs. Then look for
   `col op e` or `e op col`, where `op` is `= < <= > >=`, `col` is a column of the
   table, and `e` uses no column of this table. `e` can use literals, arithmetic,
   outer columns of a correlated subquery, and uncorrelated subqueries.
3. **Matching an index:** an index matches when equalities cover its first k columns
   (k ≥ 0), with an optional range on column k+1, and at least one column is
   constrained. Pick the index that, in this order: is unique with every column
   equal (one row at most); has the most equal columns; has a range on the next
   column; has the smallest name.
4. **Bounds are computed when the scan starts:** once per statement, or once per outer
   row for a correlated subquery. If a bound is NULL, the scan returns nothing,
   because a comparison with NULL is never TRUE.
5. **The WHERE clause still runs in full on every row** the index gives. The index
   only narrows which rows are read. A wrong index choice can then cost speed, but
   never change an answer. This is also why NULL handling, types and overflow stay
   exactly as in Phase 4.

Plan display (D9) adds one line:

    IndexScan orders using orders_customer (customer = 7, amount >= 100)

The subquery list under the plan, `$N (correlated: runs per row)`, stays as it is.

## 10. Keeping indexes right

- **Insert:** check the row (types, NOT NULL, key sizes). Check every unique index for
  the new keys. Write the row, then add one entry to each index.
- **Update:** read the old row and work out the new one. Check the unique indexes
  whose keys change. Write the row. Then, for each index, if the key or the row id
  changed (a row that moves gets a new id), delete the old entry and add the new one.
- **Delete:** read the row, delete it, and remove its entries.
- **Statements** keep their check-first rule. For every unique index (the PRIMARY KEY
  is one), INSERT and UPDATE look each new key up in the index. Today they collect
  every key of the table into a HashMap first. Keys repeated within the statement are
  still caught with a HashMap of the statement's own keys. The rule that an UPDATE may
  not move a key between two of its rows (`SET id = id + 1`) stays until Phase 7, and
  now covers every unique index.
- **`rustdb check` / `check_tables`** also check each index: its tree structure (§6),
  that its entries match the table's rows one for one (each row has exactly its
  entry, and each entry names a live row with that key), and that unique keys are
  unique. A mismatch is `Corrupt`: "index orders_customer does not match table
  orders: row 5:2:1 has no entry; run REINDEX orders". The report adds counts of
  indexes and entries.
- **Repair (D11):** `REINDEX table` builds each of the table's indexes again from the
  rows, then frees the old trees. If the rows break a unique index, it says which rows
  and changes nothing.
- **No crash guarantee before Phase 6.** A crash between writing a row and its index
  entry leaves them out of step. `rustdb check` finds it, and REINDEX repairs it.

## 11. Tests (planned)

- **Encoding:** order agrees with `expr::compare`, for random values and the edge
  cases in §4. Decoding round-trips. Key-size limit: exactly 990 bytes is accepted,
  991 is refused.
- **B+Tree model test:** random inserts, deletes and range scans against a
  `BTreeMap`. Runs on long and short keys, so the tree reaches 3–4 levels, and with a
  small buffer pool, so pages are evicted and read again. After every few operations
  the full structure check runs. Also: the same tests after reopening the file, a bulk
  build compared with one insert per row, and damage tests (a flipped byte, entries out
  of order, a child of the wrong level, a loop in the leaf chain) that must each be
  `Corrupt`.
- **Database:** indexes stay equal to the table through inserts, updates that move
  rows, deletes, DROP TABLE and restarts. Unique and NULL rules. CREATE INDEX on
  existing rows, including the refusal case. Upgrading the version 1 test file.
- **SQL model test (`tests/model.rs`):** the same random statements run against two
  databases, one with indexes and one without, and against the model. Every result
  must be equal, including row order where ORDER BY fixes it. Counters show that index
  plans were chosen, both point and range.
- **Planner:** which index is picked for each rule in §9, the EXPLAIN text, and that
  correlated subqueries use the index on each run.
- **Mutation checks:** changing some lines on purpose must make a test fail:
  forgetting the index on update, keeping the old row id after a move, an off-by-one
  in the range end, and using the index without the full WHERE.
- **Script test** `09_indexes.sql` and an acceptance test with a fifth `rustdb`
  process (indexes over the 3,000 customers and 5,800 orders, results computed in
  Rust).
- **Benchmark** (test plan: "benchmark recorded"): `cargo run --release --example
  index_bench`, written up in `docs/phase5/BENCHMARKS.md`. It measures:
  - loading 100,000 keyed rows, before and after;
  - point lookups and range scans, table scan against index;
  - the NOT EXISTS query from §1.

  The numbers are recorded for this machine. Nothing is claimed beyond them.

## 12. Decisions (approved 2026-12-06: all eleven, as recommended)

| # | Question | Options | Recommendation |
|---|----------|---------|----------------|
| D1 | Index structure | (a) **B+Tree**: keys in the leaves, leaves linked in order. (b) hash index | **(a)**: serves `=` and ranges, gives keys in order (useful for ORDER BY in Phase 8), and is what the requirements name |
| D2 | What can be indexed | (a) **the PRIMARY KEY automatically, plus `CREATE [UNIQUE] INDEX` on 1–16 columns and `DROP INDEX`**. (b) PRIMARY KEY only | **(a)**: the requirements ask for unique and composite indexes, and foreign-key columns like `orders.customer` are where joins and subqueries need them. A `UNIQUE` keyword in CREATE TABLE can come later; `CREATE UNIQUE INDEX` covers the need |
| D3 | How keys are compared | (a) **order-preserving byte encoding** (§4): nodes compare plain bytes. (b) store typed values in nodes and compare them with schema types | **(a)**: node code stays type-free, composite keys need nothing extra, and the order is tested once against `expr::compare`. Cost: keys are a few bytes longer |
| D4 | Equal keys in non-unique indexes | (a) **append the row id to every entry**, so all entries are unique. (b) one key with a list of row ids | **(a)**: one code path for unique and non-unique indexes, and deleting finds exactly one entry. (b) saves space for very repetitive keys but needs list pages and is harder to keep correct |
| D5 | NULLs in a UNIQUE index | (a) **many rows may have NULL** (a key with any NULL never conflicts), as in standard SQL and PostgreSQL. (b) at most one NULL | **(a)**: same as other databases; NULL means "unknown", not a value |
| D6 | Long keys | (a) **refuse keys over 990 encoded bytes** with a clear error. (b) store only a prefix and check the rest in the row | **(a)**: simple and honest; 980-byte TEXT keys are enough for names, codes and e-mail addresses. (b) can come with overflow pages later |
| D7 | Deleting from the B+Tree | (a) **remove entries only; no merging or rebalancing**; REINDEX compacts. (b) full textbook deletion with merging and borrowing | **(a)**: much less code where bugs hide, and many real databases (PostgreSQL among them) do not merge on delete either. Space after mass deletes comes back with REINDEX. (b) can be added later without a format change |
| D8 | When the planner uses an index | (a) **fixed rules of §9**: single-table FROM; `=` and ranges against values that do not depend on the row; the full WHERE is still applied. (b) also index joins, ORDER BY and IN lists now | **(a)**: covers lookups, ranges, UPDATE/DELETE and correlated subqueries. (b) is real optimizer work and belongs with costs in Phase 8 |
| D9 | EXPLAIN | (a) **add `EXPLAIN statement` now**, printing the existing plan text. (b) wait for Phase 8 | **(a)**: the plan text already exists, and without it nobody can see whether an index is used. Phase 8 adds costs to it |
| D10 | Existing format 1 files | (a) **refuse them with a hint; `rustdb upgrade FILE` converts them** (builds PRIMARY KEY indexes, then sets version 2). (b) upgrade silently when opened. (c) no upgrade: create them again | **(a)**: no file is changed without being asked, also not by `rustdb check`. (b) would write to a file someone only wanted to inspect |
| D11 | Repairing an index | (a) **`REINDEX table`**, and `rustdb check` names it in its message. (b) nothing until Phase 11 (administration) | **(a)**: before Phase 6 a crash can put an index out of step. The build code exists anyway for CREATE INDEX, so REINDEX is small |

## 13. Build order

Each step is tested, pushed and CI-checked. Steps 1 to 3 each waited for the owner's
go-ahead; on 2026-12-21 the owner asked to work in whole phases, so steps 4 and 5 were
built together.

1. `rustdb-index`: key encoding, node pages, B+Tree with search, insert, delete,
   range cursor, bulk build and check. Unit tests, the BTreeMap model test and damage
   tests. Nothing uses it yet.

   **As built (step 1):**

   - New crate `rustdb-index` with `node` (one node and its page layout, §5) and
     `tree`: `BTree::{create, open, contains, insert, delete, range, build, check,
     free_all}`, `RangeCursor`, `KeyBound` and `TreeStats`. Entries are 1 to 1000
     bytes (`MAX_ENTRY_SIZE`: a 990-byte key and a 10-byte row id); trees are at most
     32 levels deep (`MAX_LEVEL`). The tree stores byte strings only: a leaf entry is
     `u16 length ‖ entry`, and the caller (step 2) puts the row id at the end of the
     entry.
   - **Moved from §2:** the key encoding is in `rustdb-catalog` (`key.rs`:
     `encode_key`, `decode_key`, `check_key_size`, `MAX_KEY_SIZE` = 990), not in
     `rustdb-index`. It works on `Value`, which the catalog defines, and the catalog
     will depend on the index crate in step 2, so the index crate cannot depend on the
     catalog. The tree stays free of types, as D3 intended.
   - **Moved from step 2:** page type 5 `Index` is in the storage engine now, because
     the tree allocates its pages. The format version stays 1 until step 2. Nothing
     outside the tests creates index pages yet, so no real file holds one.
   - **Cursor, changed from §6:** it reads one leaf at a time into a buffer and finds
     its place again from the last entry it returned only when it moves to the next
     leaf, not on every call. That is one descent per leaf instead of one per entry.
     What it sees of changes is documented on `RangeCursor`: an entry deleted from a
     leaf it has already read can still be returned (statements that write collect
     their rows first, so they are not affected).
   - Bulk build fills pages to 90%. An internal node's leftmost child is kept in the
     node header, so packing does not count it against the page (the first build
     counted it, and built trees then had more levels than trees made by inserts; a
     test compares the two).
   - Tests: 6 node tests (layout, round trip, splits of the largest entries, damage);
     6 key tests in `rustdb-catalog`; `rustdb-execution/tests/key_order.rs`
     (110,000 random comparisons of one- and two-column keys against
     `expr::compare` with NULL first); 17 tree tests: basic operations, entry sizes,
     a 400-entry tree of 4+ levels whose root never moves, prefix ranges, a cursor
     that continues while the tree splits and loses entries, the `BTreeSet` model
     test (4 seeds × 3,000 operations, a 6-page buffer pool, reopened half way, at
     least 3 levels reached), emptying and refilling, bulk build against one insert
     per row, refused builds, `free_all`, a restart, and damage (child at the wrong
     level, leaf chain link, entry outside its parent's range, a page of another
     index, a Table page, a free page, a page outside the file, a flipped level byte),
     each `Corrupt`.
   - Mutation checks: each change below was made on purpose, one at a time, and the
     tests had to fail; the code was restored after each.

     | Change made on purpose | Caught by |
     |------------------------|-----------|
     | insert goes down to the wrong child (`s < entry`) | model test, emptying and refilling |
     | a split does not link the left leaf to the right one | cursor, emptying and refilling, bulk build |
     | an `Included` upper bound stops one key late | prefix ranges, model test |
     | the cursor returns its last entry again | model test and two others (each cursor loop now stops at 20,000 entries with "the cursor does not end"; before that guard this bug made the test process fail without naming a test) |
     | `check` ignores the parents' ranges | entry outside its parent's range |
     | bulk build fills pages past the page size | bulk build (node too large) |
     | INTEGER sign bit not flipped | both key order tests |
     | `00` in TEXT not escaped | two-column key order test |

     The first mutant run also showed that `link` set the right leaf's `next`, which
     `Node::split` had already set; that line was removed, and the mutant above
     (left leaf not linked) replaced it.

2. Storage and catalog: page type 5, format version 2, index catalog records,
   `rustdb upgrade`. `Database` creates and maintains indexes (the PRIMARY KEY index
   first), plus `find_by_primary_key`, `create_index`, `drop_index`, `reindex`,
   `index_scan` and the `check_tables` index checks.

   **As built (step 2):**

   - **Format version 2.** `FORMAT_VERSION` is 2; `OLDEST_UPGRADABLE_VERSION` is 1.
     `DatabaseHeader` has a `format_version` field. Page 0 is read for versions 1 and
     2; any other version is `Corrupt`. `DiskManager::open` refuses version 1 with
     `InvalidInput` "<file> uses file format 1; run `rustdb upgrade <file>` to
     convert it to format 2", before it writes anything (a test compares the file's
     bytes). `open_for_upgrade` accepts it, and `BufferPool::finish_upgrade` flushes
     every page, then writes version 2 into page 0 and syncs.
   - **Catalog.** Index records as in §7 (`IndexInfo`), loaded with all the checks
     listed there, plus: the name must be in lowercase form, a PRIMARY KEY index must
     be called `<table>_pkey` and be the table's only one, and an index record in a
     format 1 file is refused. Index ids come from the table id counter. The check
     that a PRIMARY KEY table has its index runs in `Database::open` rather than in the
     catalog loader, because the upgrade loads a format 1 catalog that has none yet.
   - **New module `rustdb-catalog::index`** (§10): entries are the key followed by the
     10-byte row id; insert, update and delete keep every index of the table, and
     check unique indexes before writing. Update changes an entry only when its key
     changes or the row moved. Messages: the PRIMARY KEY keeps its Phase 3 text;
     another unique index says "duplicate key in unique index by_email: email =
     'ada@x': row (p, s, gN) already has it", or `(team, email) = (9, 'c@x')` for two
     columns. Keys over 990 bytes are refused (D6), so a TEXT PRIMARY KEY value is now
     limited to 987 bytes.
   - `find_by_primary_key` is one index lookup. A NULL key or a value of another type
     finds nothing without a lookup.
   - `create_index` reads the rows, sorts the entries, checks sizes and uniqueness,
     then calls `BTree::build`, and writes the catalog record last. If it is refused,
     no record or page is left. `drop_index` refuses a PRIMARY KEY index; `drop_table`
     drops the table's indexes first. `create_table` with a PRIMARY KEY is refused
     if `<table>_pkey` is taken by another index.
   - **REINDEX, changed from §10:** it builds every new tree before it frees an old
     one, so a refused rebuild changes nothing. The first REINDEX therefore grows the
     file; later work reuses the freed pages. An old tree that cannot be read is left
     as unreachable pages, which `rustdb check` reports.
   - **Not atomic before Phase 6:** deleting a row whose entry is missing deletes the
     row and then reports `Corrupt` "... run REINDEX people"; entries of the table's
     other indexes may remain. `check` finds them and REINDEX repairs them.
   - `index_scan(index, lower, upper)` returns rows in key order (`IndexScan`); bounds
     are encoded keys of the first columns. `BTree::pages` was added for the check.
   - `check_tables` checks each tree, compares its entries with the rows one for one,
     checks uniqueness, claims its pages, and reports `indexes` and `index_entries`;
     Index pages count toward `unreachable_pages`.
   - **The upgrade, changed from §8's example output:** `rustdb upgrade FILE` prints
     "FILE: upgraded from format 1 to format 2" and "built 3 PRIMARY KEY indexes over
     574 rows". It refuses a file that is already format 2. `rustdb info` reads a
     format 1 file and shows the upgrade hint; `check` and `tables` refuse it. `check`
     prints index pages, indexes and entries; `tables` lists each table's indexes.
   - **Statements are unchanged** in this step: the executor still collects a table's
     keys before INSERT and UPDATE, and `Database` checks the indexes again. Step 3
     moves the statement checks to the indexes.
   - **Test file:** `crates/rustdb-catalog/tests/data/format1.rdb` (49,152 bytes, 4
     tables, 604 rows, 3 with a PRIMARY KEY) was made by the step 1 build (c5dafa9)
     from `format1.sql` next to it. `.gitattributes` marks `*.rdb` as binary.
   - Tests: 1 header test; `tests/indexes.rs` (10): a format 1 file refused unchanged,
     the upgrade (every row found by key, scan order, writes afterwards, a second
     upgrade refused), a damaged format 1 file left at version 1, a model test (3
     seeds × 6 rounds × 400 random writes with a PRIMARY KEY, a unique and a
     two-column index, an 8-page cache, rows that grow until they move, restarts),
     unique and NULL rules and messages, a refused unique index that leaves nothing,
     definition rules, a restart, key sizes, REINDEX; `index::tests` (8): a missing
     entry, a stray entry, a delete whose entry is missing, duplicates written around
     the checks (REINDEX refuses and changes nothing), 9 kinds of damaged index
     record, a missing PRIMARY KEY index, an index record in a format 1 file, a damaged
     index page. The acceptance test for dropping a table now counts the index pages
     freed too, and the storage test for a newer version uses version 3. Workspace:
     395 tests.
   - Mutation checks (one at a time, code restored after each; all caught):

     | Change made on purpose | Caught by |
     |------------------------|-----------|
     | update ignores a row that moved | model test |
     | a key with a NULL conflicts in a unique index | model test, unique rules |
     | delete keeps the index entries | 4 tests, model tests among them |
     | `check` skips the uniqueness check | duplicates written around the checks |
     | `check` ignores a row with no entry | missing entry |
     | open skips the PRIMARY KEY index check | missing PRIMARY KEY index |
     | the loader accepts column positions past the end | damaged index records |
     | the upgrade never writes version 2 | upgrade test |
     | a format 1 file opens normally | format 1 refused unchanged |
     | building a unique index skips the duplicate check | 2 tests |
     | update checks only the keys that did not change | 3 tests |
     | REINDEX keeps the old trees | REINDEX test |
3. SQL: parser for `CREATE [UNIQUE] INDEX`, `DROP INDEX`, `REINDEX`, `EXPLAIN`; binder
   and executor; unique checks through indexes; `.schema`.

   **As built (step 3):**

   - **Parser.** The four statements as in §3, plus `EXPLAIN` before any statement but
     another EXPLAIN. **Not in the design:** `UNIQUE`, `INDEX`, `REINDEX` and `EXPLAIN`
     are not reserved words. Like the type names, they are recognised only where the
     grammar expects them, so a table or column called `index` (allowed before Phase
     5) still works; a script test creates `CREATE INDEX index ON index (unique,
     explain)`. Messages that listed what may follow CREATE or DROP now name INDEX
     too (three Phase 4 audit tests updated).
   - **Binder.** CREATE INDEX checks the table and its columns (Phase 4 messages);
     the database checks the index name, repeated columns and the rows. EXPLAIN
     binds its statement in full and accepts SELECT, INSERT, UPDATE and DELETE only.
   - **Executor.** Messages: "created index x" / "created unique index x", "dropped
     index x", "rebuilt 3 indexes of table t". EXPLAIN returns a new result,
     `StatementResult::Explain { plan }`, that the shell prints as it is: the SELECT
     plan text (`planner::Plan`'s Display), or for INSERT, UPDATE and DELETE a line
     `Insert t (2 rows)` / `Update t` / `Delete t` with the plan of the rows it reads
     indented under it. Nothing runs, subqueries included.
   - **Unique checks (§10).** INSERT and UPDATE no longer read the whole table into
     a HashMap: for every unique index (UPDATE: only those whose columns it sets) and
     every row, one lookup in the index, plus a set of the statement's own keys. The
     PRIMARY KEY index goes first, then the others by name, row by row; PRIMARY KEY
     messages are unchanged. Key sizes are checked for every row before anything is
     written. `Database::insert` and `update` still check again (a second lookup per
     unique index); that stays as the safety net under the statements.
   - **`rustdb-catalog` additions for statements:** `IndexInfo::unique_key`,
     `Database::{check_index_keys, unique_key_owner, duplicate_key_error}`, so the
     messages have one source.
   - **Shell.** `.schema` prints each table's `CREATE [UNIQUE] INDEX` statements
     after its CREATE TABLE (not the PRIMARY KEY index, which is part of CREATE
     TABLE). `.help` says so.
   - **As in §3, not changed:** a refused unique CREATE INDEX names the two rows by
     row id ("rows (2, 3, g4) and (2, 4, g5) both have team = 3"). It is the only SQL
     error that shows row ids; Phase 4 removed them from the key messages. Say if it
     should name the rows another way.
   - Tests: parser (round trips, 15 error cases, unreserved words); script
     `09_indexes.sql` (every statement, every message, EXPLAIN of each kind, `.schema`
     before and after, unreserved names); `rustdb-execution/tests/index_statements.rs`
     (5): nothing written when a later row's key is too long (INSERT and UPDATE), a
     two-column unique index under UPDATE (either column, two rows onto one key, a
     key moved between changed rows, NULLs, columns no index uses), a restart, the
     PRIMARY KEY checked first, and a model test (3 seeds × 600 random INSERT, UPDATE
     and DELETE statements against a PRIMARY KEY and a unique email, with every
     refusal predicted and the index entry count checked). Workspace: 401 tests.
   - Mutation checks (one at a time, code restored after each; all caught in the end):

     | Change made on purpose | Caught by |
     |------------------------|-----------|
     | INSERT skips the taken-key lookup | 5 tests, the Phase 4 model test among them |
     | INSERT skips keys given twice | 5 tests |
     | INSERT skips key sizes | nothing written when a key is too long |
     | UPDATE checks a unique index only if it sets all its columns | two-column unique index |
     | UPDATE counts a row's own key as taken | script, model and Phase 4 tests |
     | the PRIMARY KEY is not checked first | **survived**; test "PRIMARY KEY checked first" added, then caught |
     | UPDATE skips the Phase 7 refusal | 3 tests |
     | CREATE UNIQUE INDEX makes a plain index | 5 tests |
     | EXPLAIN EXPLAIN accepted | parser errors |
     | `.schema` shows the PRIMARY KEY index | script |
     | EXPLAIN of UPDATE not indented | script |
     | UPDATE skips key sizes | **survived** (the test set one value on one row, refused by the database before any write); test changed to `SET note = src`, where row 1 fits and row 2 does not, then caught |
4. Planner: index choice (§9), the `IndexScan` operator, plan display, EXPLAIN output.

   **As built (step 4):**

   - **Where the planner gets the indexes.** The binder looks them up
     (`Schemas::indexes`) and stores them in the bound statement (`BoundFrom`, UPDATE,
     DELETE). The planner stays a function of its input and never opens a database, so
     EXPLAIN and the subquery plans under it need nothing more.
   - **`Plan::IndexScan { table, range }`** holds an `IndexRange`: the index, the `=`
     columns, and the lower and upper limit of the next column. If a column has two
     conditions on one side (`id > 1 AND id > 5`), the first written is used.
   - **Display, changed from §9:** columns show as `#position`, as in every other line
     of the plan: `IndexScan orders using orders_customer (#1 = 7, #2 >= 100)`.
   - **Bounds** are worked out on the first row asked for. A subquery's plan is started
     again on each run, so a correlated one gets new bounds per outer row. With only an
     upper limit the scan starts after the NULLs, which sort first.
   - **A value that fails, not in §9:** `id = 1 / 0` must fail as it did without the
     index: only when a row gets that far, so not in an empty table. If working out a
     bound fails with a user error, the scan reads the whole table instead and the
     Filter raises the error.
   - **What may differ from Phase 4** (in the specification): the order of rows without
     ORDER BY, and an error in one condition that only a row the index skips would have
     raised. A subquery used as a bound runs even if the table is empty.
   - Tests: `rustdb-execution/tests/index_plans.rs` (6): the index picked for 26 WHERE
     clauses, each in SELECT, GROUP BY, UPDATE and DELETE, and joins unchanged;
     correlated lookups; NULL and failing values; an UPDATE through the index it
     changes; 3 seeds × 300 random statements against a table with five indexes and one
     with none, point and range scans both reached; and 600 random ranges where the
     IndexScan alone, without the Filter, must give exactly the matching rows. Script
     `10_index_plans.sql`. In the older scripts only one EXPLAIN line changed.
   - Mutation checks (one at a time, on a copy of the source; all caught). Only
     `index_plans` and the scripts ran, so these tests catch them on their own:

     | Change made on purpose | Caught by |
     |------------------------|-----------|
     | `value >= column` not turned round | random statements |
     | OR read as AND | 3 tests |
     | a correlated subquery taken as a fixed value | rules |
     | a unique match gets no preference | rules |
     | the number of `=` columns ignored | rules, exact ranges |
     | a range on the next column ignored in the choice | rules |
     | the last name wins instead of the first | rules |
     | SELECT without the Filter above an IndexScan | 4 tests |
     | UPDATE and DELETE without that Filter | 4 tests |
     | `= NULL` finds rows | exact ranges, NULL test |
     | a NULL limit finds rows | exact ranges, NULL test |
     | an upper limit reads the NULLs | exact ranges, NULL test |
     | `>` read as `>=` | exact ranges, NULL test |
     | a failing value finds nothing | NULL test, script |

5. Script, model and acceptance tests, mutation checks, the benchmark, the
   specification and docs; owner approval.

   **As built (step 5):**

   - **SQL model test** (`tests/model.rs`): each seed now runs twice, without and with
     five secondary indexes; the model does not know which. The indexes are checked
     against their tables at the end. That index plans were chosen is counted in
     `index_plans.rs`.
   - **Acceptance test:** a fifth `rustdb` process creates two indexes over the 3,000
     customers and their orders, then runs lookups, NOT EXISTS for every customer, a
     DELETE and an UPDATE through an index, with every result computed in Rust.
     `rustdb check` then passes.
   - **Benchmark:** [BENCHMARKS.md](BENCHMARKS.md). Lookups are far faster and loading
     is no longer quadratic. Wide ranges are slower through an index than by a table
     scan, because D8 chooses by fixed rules; Phase 8 is to choose by cost.
