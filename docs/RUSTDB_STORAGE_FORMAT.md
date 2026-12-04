# RustDB Storage Format, version 1

Status: approved for Phase 2 (2026-12-04); completed by the Phase 2 audit (2026-12-04).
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
| 5–255 | — | Reserved for future versions; rejected by version 1 | — |

These numbers are part of the format and must never change. Callers cannot write
Header or Free pages or change a page to those types.

## 5. Page LSN

The 8 bytes at offset 16 are the **Page LSN** (log sequence number).

- **Meaning:** the LSN of the last write-ahead-log record whose change has been applied
  to this page.
- **Serialization:** unsigned 64-bit, little-endian, at bytes 16–23. Covered by the checksum.
- **Value 0** means "no logged change". All pages written by format version 1 without a
  write-ahead log have LSN 0.
- **Phase 2 validation:** none beyond the checksum; any value is accepted and preserved.
  RustDB version 1 code never sets it.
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

Phase 6 will raise the format version to 2, because a version 1 program would ignore a
log that still needs replaying. Version 2 programs will open version 1 files (all LSNs 0).
The Page LSN field already exists, so no page needs rewriting for the upgrade.

## 6. Page 0: database header

Offsets are file offsets (the content offset is the file offset minus 24).

| Offset | Size | Type | Field | Rule |
|--------|------|------|-------|------|
| 0–23 | 24 | — | page header | Type 1 (Header), page number 0. |
| 24 | 8 | bytes | magic | `52 55 53 54 44 42 00 00` (`"RUSTDB\0\0"`). |
| 32 | 4 | u32 | format version | Must be exactly `1`. Older and newer versions are rejected. |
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

## 9. Table pages (Phase 3)

Slotted page: after the page header, next page number, slot count and free-space offset;
the slot array grows forward and record data grows backward from the end of the page.
A row identifier is (page number, slot number). Finalized in Phase 3.
