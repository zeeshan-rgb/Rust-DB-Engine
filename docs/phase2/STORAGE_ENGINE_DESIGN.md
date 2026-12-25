# Phase 2 — Storage Engine Design

Crate: `crates/rustdb-storage`. File format: [RUSTDB_STORAGE_FORMAT.md](../RUSTDB_STORAGE_FORMAT.md).

## Goal

Store pages of bytes in a database file permanently, find damage when reading them,
and keep often-used pages in memory. Rows, tables and SQL come in later phases; this
layer only knows about pages.

## Components (built in this order)

    BufferPool   in-memory cache of pages, writes changed pages back to disk
        |
    DiskManager  owns the .rdb file: header, reading/writing pages, free list
        |
    Page         one 4096-byte page: 24-byte header + content, checksum
        |
    crc32        checksum function (our own, no library)

### 1. `crc32` — checksums

CRC-32 (IEEE), the same polynomial used by zip and PNG, so values can be checked with
other tools. Implemented in about 30 lines with a lookup table built at compile time.

### 2. `Page`

- Always 4096 bytes, stored on the heap (`Box<[u8; 4096]>`).
- Knows its own page number and type; the 24-byte header is managed by `Page`,
  callers only touch `content()` / `content_mut()` (the 4072 bytes after the header).
- `Page::from_bytes` is the only way to turn bytes read from disk into a `Page`, and it
  checks: checksum, that the stored page number is the one we asked for (catches
  pages written to the wrong place) and that the page type is known.
- The checksum is computed when the page is written (`seal`), never by callers.

### 3. `DatabaseHeader` and `DiskManager`

- `DiskManager::create` makes a new file with only page 0 and refuses to overwrite an
  existing file. `DiskManager::open` validates the file before using it: length is a
  multiple of 4096, page 0 checksum, magic bytes, format version, page size, and that
  the page count in the header matches the file length.
- Page 0 is managed only by the disk manager. Other code cannot write it.
- `read_page` / `write_page` read and write one page at `page_number * 4096`.

### 4. Free pages

- Freed pages form a linked list: the header holds the first free page, each free page
  holds the next one (0 ends the list, since page 0 can never be free).
- `allocate_page` reuses the first free page if there is one, otherwise grows the file.
- `free_page` refuses page 0, pages past the end and pages that are already free.
- `verify` reads every page, checks the free list (every entry is a Free page, inside
  the file, visited once) and reports Free pages missing from the list as orphans.

### 5. `BufferPool`

- Holds up to `capacity` pages in memory. When full, it removes the least recently used
  page, writing it to disk first if it was changed.
- Pages are used through closures, so no reference to a cached page can outlive the call:

      pool.write(id, |page| page.content_mut()[0..5].copy_from_slice(b"hello"))?;
      let first = pool.read(id, |page| page.content()[0])?;

  This avoids "pinning" for now. Pinning is needed once several threads share the pool
  (Phase 7).
- `flush` writes all changed pages and calls `fsync`.
  Changed pages reach the file only through eviction, `flush`, `close` and drop. `close` flushes; dropping the pool
  also flushes, but cannot report errors, so callers should use `close`.
- Choosing the least recently used page is a linear scan. That is fine for hundreds of
  pages; a faster structure can replace it after benchmarks in Phase 5.

## Rules added by the Phase 2 audit

- **File lock:** `create` and `open` take an exclusive OS lock; a second handle gets a
  `Locked` error. Two caches on one file would silently overwrite each other.
- **Page 0 is not cached.** `BufferPool::read(0)` is refused; use `BufferPool::header()`,
  which is always current.
- **Free pages cannot be used.** Reading or writing a free page through the pool is
  refused (use after free). `DiskManager::write_page` refuses Header and Free pages,
  and `Page::set_page_type` refuses those two types.
- **Eviction before allocation.** `BufferPool::allocate` makes room in the cache before
  allocating on disk, so a failed eviction cannot lose an allocated page.
- **Failed writes leave state consistent.** The in-memory header changes only after its
  write succeeded; a failed eviction evicts nothing; a failed flush keeps unwritten
  pages marked changed so a retry writes only those.
- **Write order** for two-page operations is chosen so a process crash leaves at worst an
  orphaned free page (see the format document, §8).

## Crash behaviour

Tested with a test-only fault switch in the disk manager (`src/crash_tests.rs`) that makes
page writes fail after N writes, optionally leaving half a page (a torn write).

| Situation | Result |
|-----------|--------|
| Process stops between the two writes of allocate or free | File opens; `verify` reports at most one orphaned free page; no page is handed out twice; other data intact. |
| Process stops between the page and header write of a growing allocation | File opens; the extra page is removed. |
| Torn data page | Detected by checksum when read; other pages unaffected. |
| Torn header at a 512-byte sector boundary | Old or new header, both complete (all fields sit in the first sector). |
| Header torn inside its first sector | File cannot be opened (`page 0: checksum mismatch`). **Unsupported until Phase 6.** |
| Process stops during a buffer pool flush | Each page is wholly old or wholly new; pages can disagree with each other. **Unsupported until Phase 6** (needs the log). |
| Power loss / OS crash | Unsynced writes can be lost or reordered. **Unsupported until Phase 6.** |

## Known limitations in Phase 2 (fixed by the WAL in Phase 6)

- No atomicity across pages: a crash during a flush can leave some pages updated and
  others not. Phase 3 structures that span pages are exposed to this until Phase 6.
- No power-loss safety: only `flush`, `close` and `create` call fsync.
- Page 0 has a single copy; damage inside its first sector cannot be repaired.
- Orphaned free pages are reported but not reclaimed (`rustdb compact` leaves them out since Phase 11).
- Single-threaded: one `BufferPool` per file, used from one thread.

See [PHASE6_RECOVERY_COMPATIBILITY.md](PHASE6_RECOVERY_COMPATIBILITY.md) for how Phase 6
will add transactions without uncommitted changes reaching the file.

## Acceptance (from RUSTDB_TEST_PLAN.md)

Create a file, write pages, close, reopen, read the same bytes; a corrupted header or
page is rejected with an error, not a crash or wrong data.
