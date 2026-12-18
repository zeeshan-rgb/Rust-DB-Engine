# Phase 2 → Phase 6: Buffer Pool and Redo-Only Recovery

Status: design note from the Phase 2 audit (2026-12-04). **No transaction code exists
yet**; this note records how Phase 6 will fit onto the Phase 2 storage engine so that
Phase 3–5 code does not make it harder.

Approved recovery design: **redo-only write-ahead log, one writer at a time**
(RUSTDB_ARCHITECTURE.md). Redo-only works only if a change that is not committed never
reaches the `.rdb` file, because there is no undo information to remove it after a crash.
In database terms the buffer pool must follow a **no-steal** policy.

## 1. Where changed pages reach the file today (verified in the code)

| # | Path | Code | What is written |
|---|------|------|-----------------|
| 1 | Eviction | `BufferPool::make_room` | The least recently used page, if changed, when the cache is full |
| 2 | Flush | `BufferPool::flush` | Every changed page, then fsync |
| 3 | Close | `BufferPool::close` → `flush` | Same as flush, errors reported |
| 4 | Drop | `impl Drop for BufferPool` | Same as flush, errors only logged |
| 5 | Allocate | `DiskManager::allocate_page` | The new page and page 0, immediately |
| 6 | Free | `DiskManager::free_page` | The Free page and page 0, immediately |
| 7 | Catalog root | `DiskManager::set_catalog_root` | Page 0, immediately |

Paths 1–4 write whatever is in the cache, whenever it is convenient ("steal").
Paths 5–7 bypass the cache entirely and write straight to the file. In Phase 2 that is
correct; in Phase 6 every one of them could put an uncommitted change on disk.

## 2. Phase 6 mechanism: transaction-local staging

Proposed: **the transaction keeps its changed pages to itself until commit.**

    Transaction (one writer)
      staged: map page number -> private copy of the page
      staged header: page count, free-list head, catalog root
            |
            | commit: 1. write after-images to the log   2. fsync the log
            |         3. hand pages to the buffer pool as changed
            v
    BufferPool  (only ever holds committed data)
            |
            v
    .rdb file   (written later by eviction / flush / checkpoint)

1. **Read:** a transaction looks in its staging map first, then the buffer pool.
   Readers outside the transaction never see staged pages.
2. **Write:** the first write to a page copies it into the staging map; further writes
   change the copy. The buffer pool's copy is untouched.
3. **Allocate / free / catalog root:** change the *staged* header and staged Free pages,
   not the file. A page allocated by the transaction exists only in staging.
4. **Commit:** give every staged page an LSN, write its full after-image to the log,
   write a commit record, fsync the log. Only then install the pages into the buffer
   pool as changed (and the header into the disk manager). From that point any path in
   §1 may write them, and the write-ahead rule (format §5) holds automatically because
   their log records are already durable.
5. **Rollback:** drop the staging map. Nothing else changed.
6. **Crash before the commit record is durable:** nothing of the transaction is in the
   file or in a complete log record; it simply disappears.
7. **Crash after:** recovery replays the log records with `LSN > Page LSN` (format §5).
8. **Checkpoint:** flush the buffer pool, fsync the file, record the checkpoint LSN,
   empty the log.

Why this design: with one writer it is the simplest way to get no-steal, it needs no undo
log, and it leaves the buffer pool's eviction logic unchanged, since the pool never holds
uncommitted data. The cost is that one transaction's changed pages must fit in memory.
Phase 6 will set a limit and return a clear "transaction too large" error. Alternatives
considered: marking uncommitted pages as non-evictable in the shared pool (risks filling
the pool, and the pool would need to know about transactions) and shadow paging of the
whole file (bigger change to the format).

## 3. What Phase 6 will change in Phase 2 code

| Component | Change |
|-----------|--------|
| `DiskManager::allocate_page`, `free_page`, `set_catalog_root` | Stop writing directly; produce staged page images instead. The Phase 2 write-order rules (format §8) are then replaced by the log. |
| `BufferPool` | New "install committed page" entry point; eviction and flush unchanged. |
| `BufferPool::flush` / eviction | Assert that each page's LSN is ≤ the durable log LSN before writing (write-ahead rule). |
| `Drop for BufferPool` | Unchanged: the pool only holds committed data, so a late flush is safe. |
| Format | Version 3 (log present); Phase 5 took version 2 for indexes. Page LSN field already exists. |

## 4. Rules for Phases 3–5 (so Phase 6 stays a contained change)

1. All page changes go through `BufferPool` (`allocate`, `write`, `free`,
   `set_catalog_root`). Code above the storage crate never calls `DiskManager` write
   methods directly.
2. Do not keep `Page` copies outside a `read`/`write` closure and write them back later.
3. Do not call `flush` for correctness inside Phase 3–5 logic. Only `close`/shutdown and
   tests flush; Phase 6 decides when data must be durable.
4. Treat a sequence of page changes for one operation (for example, inserting a row and
   updating a catalog page) as a unit in the code structure. Phase 6 will wrap those
   units in a transaction.

## 5. What is deliberately not done in Phase 2

No staging map, no LSN assignment, no log file, no transaction API. Phase 2 keeps
writing directly, which is correct while no transactions exist. The only Phase 2 changes
made for Phase 6 are: the Page LSN is defined, serialized, checksummed and tested; page 0
cannot be cached in the buffer pool (Phase 6 will stage it explicitly); and changed pages
can be written only through the code paths listed in §1.
