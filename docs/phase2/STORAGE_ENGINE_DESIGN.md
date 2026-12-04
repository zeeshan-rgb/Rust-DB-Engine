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
- `verify` reads every page and checks that the free list and the pages marked free agree
  and that the list has no loop.

### 5. `BufferPool`

- Holds up to `capacity` pages in memory. When full, it removes the least recently used
  page, writing it to disk first if it was changed.
- Pages are used through closures, so no reference to a cached page can outlive the call:

      pool.write(id, |page| page.content_mut()[0..5].copy_from_slice(b"hello"))?;
      let first = pool.read(id, |page| page.content()[0])?;

  This avoids "pinning" for now. Pinning is needed once several threads share the pool
  (Phase 7).
- `flush` writes all changed pages and calls `fsync`. `close` flushes; dropping the pool
  also flushes, but cannot report errors, so callers should use `close`.
- Choosing the least recently used page is a linear scan. That is fine for hundreds of
  pages; a faster structure can replace it after benchmarks in Phase 5.

## Known limitations in Phase 2 (fixed by the WAL in Phase 6)

- No crash safety. A crash in the middle of a write can leave a damaged file; RustDB
  detects the damage on the next open or read but cannot repair it.
- Single-threaded: one `BufferPool` per file, used from one thread.

## Acceptance (from RUSTDB_TEST_PLAN.md)

Create a file, write pages, close, reopen, read the same bytes; a corrupted header or
page is rejected with an error, not a crash or wrong data.
