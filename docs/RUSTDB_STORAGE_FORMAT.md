# RustDB Storage Format, version 1

Status: draft. To be approved before Phase 2 code.

## General

- One database is one file, `<name>.rdb`.
- The file is a sequence of 4096-byte pages, numbered from 0.
- File length is always a multiple of 4096.
- Integers are little-endian.
- Checksums are CRC-32 (IEEE) over the whole page with the checksum field set to zero.

## Page header (every page, 16 bytes)

| Offset | Size | Field                                              |
|--------|------|----------------------------------------------------|
| 0      | 4    | checksum                                           |
| 4      | 4    | page number (detects misplaced writes)             |
| 8      | 1    | page type: 1 header, 2 metadata, 3 table, 4 free   |
| 9      | 3    | reserved, zero                                     |
| 12     | 4    | reserved, zero (log sequence number from Phase 6 will need a version 2 if 4 bytes is too small) |

## Page 0: database header

| Offset | Size | Field                              |
|--------|------|------------------------------------|
| 16     | 8    | magic bytes `RUSTDB\0\0`           |
| 24     | 4    | format version (1)                 |
| 28     | 4    | page size (4096)                   |
| 32     | 4    | page count                         |
| 36     | 4    | first free page (0 = none)         |
| 40     | 4    | catalog root page (0 = none)       |
| 44     | ...  | reserved, zero                     |

## Free page

| Offset | Size | Field                          |
|--------|------|--------------------------------|
| 16     | 4    | next free page (0 = end)       |

## Table page (slotted page, finalized in Phase 3)

After the page header: next page number, slot count, free-space offset. The slot array
grows forward and record data grows backward from the end of the page. A row identifier
is (page number, slot number).

## Opening a file

Reject the file if the magic bytes, version, page size, length or any checksum read is wrong.

## Question to settle before Phase 2

Whether to reserve 8 bytes for the log sequence number now (page header grows to 20 or
24 bytes). Proposal: yes, use a 24-byte header, and update the offsets above.
