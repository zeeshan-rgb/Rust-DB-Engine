# RustDB Storage Format, version 1

Status: approved for Phase 2 (2026-12-04).

## General

- One database is one file, `<name>.rdb`.
- The file is a sequence of 4096-byte pages, numbered from 0.
- File length is always a multiple of 4096.
- Integers are little-endian.
- Checksums are CRC-32 (IEEE) over the whole page with the checksum field set to zero.

## Page header (every page, 24 bytes)

| Offset | Size | Field                                              |
|--------|------|----------------------------------------------------|
| 0      | 4    | checksum                                           |
| 4      | 4    | page number (detects misplaced writes)             |
| 8      | 1    | page type: 1 header, 2 metadata, 3 table, 4 free   |
| 9      | 7    | reserved, zero                                     |
| 16     | 8    | log sequence number (0 until Phase 6)              |

The log sequence number is reserved now so the format does not change when the
write-ahead log arrives in Phase 6. Page content starts at offset 24.

## Page 0: database header

| Offset | Size | Field                              |
|--------|------|------------------------------------|
| 24     | 8    | magic bytes `RUSTDB\0\0`           |
| 32     | 4    | format version (1)                 |
| 36     | 4    | page size (4096)                   |
| 40     | 4    | page count                         |
| 44     | 4    | first free page (0 = none)         |
| 48     | 4    | catalog root page (0 = none)       |
| 52     | ...  | reserved, zero                     |

## Free page

| Offset | Size | Field                          |
|--------|------|--------------------------------|
| 24     | 4    | next free page (0 = end)       |

## Table page (slotted page, finalized in Phase 3)

After the page header: next page number, slot count, free-space offset. The slot array
grows forward and record data grows backward from the end of the page. A row identifier
is (page number, slot number).

## Opening a file

Reject the file if the magic bytes, version, page size, length or any checksum read is wrong.
Every page read is also rejected if its stored page number differs from its position in
the file, or if its page type is unknown.

Implemented in `crates/rustdb-storage` (Phase 2); see
[phase2/STORAGE_ENGINE_DESIGN.md](phase2/STORAGE_ENGINE_DESIGN.md).
