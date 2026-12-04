# Phase 2 Storage Engine — Audit and Hardening Report

Date: 2026-12-04. Scope: `crates/rustdb-storage` at commit `d46d772` (Phase 2 as built),
audited against the six audit requirements. Every statement below was checked against
the source code and a passing test; test names are given so each claim can be checked.

## 1. Audit of the existing implementation (before changes)

| Area | Found in code | Verdict |
|------|---------------|---------|
| 4096-byte pages, 24-byte header | `page.rs`, `rustdb-common` constants | Correct |
| CRC-32 | `crc32.rs`, check value test | Correct; covers whole page, checksum field as zero |
| Page number check on read | `Page::from_bytes` | Correct |
| Page type check | `Page::from_bytes` | Correct, but `set_page_type` was public and accepted Header/Free |
| Reserved header bytes (9–15) | not checked | **Gap** |
| Page LSN (16–23) | `lsn()` / `set_lsn()`, no definition | **Gap**: undocumented, untested |
| Header page reserved area | not checked | **Gap** |
| Format version | rejected if ≠ 1; only "newer" tested | Correct; test gap |
| File length vs page count | checked on open | Correct, but an interrupted growing allocation made the file unopenable |
| Allocation / free list | `disk.rs` | Works; **write order of reuse-allocation unsafe** (crash could leave the list pointing at a page in use) |
| Double free | refused | Correct |
| Free-list loop | detected by counting | Correct; duplicate entries not named |
| Page id overflow | `id == u32::MAX` check | Correct; **untested** |
| In-memory header after a failed write | updated before the write | **Bug**: memory and disk could disagree |
| `catalog_root` | accepted a free page | **Gap** |
| Buffer pool: page 0 | could be read and cached | **Bug**: cached page 0 goes stale after allocate |
| Buffer pool: free pages | could be read, cached and written | **Bug**: writing one corrupts the free list; reusing one left two cache entries for one page |
| Buffer pool: allocate | allocated on disk, then evicted | **Bug**: failed eviction lost an allocated page |
| Buffer pool: failed eviction / flush | state left consistent | Correct; untested |
| `close` error reporting | returns flush result | Correct; untested |
| Concurrent opens | not prevented | **Bug**: two handles on one file silently overwrite each other |
| Crash testing | none | **Gap** |

## 2. Missing requirements (from the audit list)

1. Page LSN definition, serialization and validation rules (req. 1).
2. Description of how dirty pages reach disk and how Phase 6 keeps uncommitted changes
   out (req. 2).
3. Complete byte-level format specification, CRC coverage, reserved-byte rules (req. 3).
4. Tests: free-list persistence across many restarts, page-id overflow, page counts vs
   file length, prevention of reuse while allocated (req. 4).
5. Tests: dirty eviction failure, flush failure, close errors, cache consistency (req. 5).
6. Tests: interrupted metadata updates, interrupted page writes, invalid headers with
   valid checksums, free-list cycles and duplicates; documented unsupported crash
   scenarios (req. 6).

## 3. Changes implemented

Existing architecture, public types and behaviour kept; no Phase 3 functionality added.

| File | Change | Why |
|------|--------|-----|
| `rustdb-common/src/error.rs` | New `Error::Locked` | Distinct error for a file already open |
| `page.rs` | `Lsn` type and Page LSN docs; reserved bytes 9–15 must be zero; `set_page_type` returns `Result` and refuses Header/Free | Req. 1, 3; protects the free list |
| `header.rs` | Reserved area 52–4095 must be zero | Req. 3 |
| `disk.rs` | Exclusive file lock on create/open | Prevent two caches on one file |
| `disk.rs` | Reuse-allocation writes header before page | Crash leaves an orphan, never a list entry that is in use |
| `disk.rs` | `open` removes one valid extra page left by an interrupted growing allocation | File stays openable after that crash |
| `disk.rs` | In-memory header updated only after its write succeeds | Memory and disk agree after errors |
| `disk.rs` | `read_page` rejects Header type off page 0; `write_page` refuses Header/Free pages; `set_catalog_root` refuses free pages | Invalid headers, reuse prevention |
| `disk.rs` | `verify`: duplicate detection by set, catalog root check, orphans reported in `StorageReport::orphaned_free_pages` instead of failing | Req. 4, 6 |
| `disk.rs` | `next_page_id` helper | Makes overflow testable |
| `disk.rs` | Test-only fault injection (`inject_fault`, `write_unchecked`) | Crash simulation; compiled only in tests |
| `buffer.rs` | `read(0)` refused, new `header()`; free pages refused and never cached | Stale header and use-after-free bugs |
| `buffer.rs` | `allocate` makes room before allocating; stale frames removed on reuse | Lost-page and duplicate-frame bugs |
| `buffer.rs` | Eviction split into `make_room` / `place` / `remove_frame`; test-only `check_consistency` | Clear failure behaviour; consistency checks |
| `crash_tests.rs` | New test module | Req. 6 |
| `rustdb-cli` | `rustdb check` prints orphaned pages as a warning | Req. 6 |
| `Cargo.toml` | `rust-version` 1.75 → 1.89 | `File::try_lock` was added to Rust's standard library in 1.89 |

Behaviour changes to be aware of:
- `Page::set_page_type` now returns `Result` (no callers existed).
- `BufferPool::read(PageId(0))` now returns an error; use `BufferPool::header()`.
- `verify` no longer fails on orphaned free pages; it lists them instead.
- A file one valid page longer than its header is now repaired on open instead of rejected.

## 4. Updated file format documentation

- [RUSTDB_STORAGE_FORMAT.md](../RUSTDB_STORAGE_FORMAT.md): rewritten. It now covers
  every field and byte offset, byte order, CRC algorithm and coverage, read-check order,
  page type ids, reserved-byte rules, Page LSN (§5), version handling, free list rules,
  write order and process-crash outcomes (§8).
- [PHASE6_RECOVERY_COMPATIBILITY.md](PHASE6_RECOVERY_COMPATIBILITY.md): new. It lists
  the paths by which changed pages reach disk, the transaction-local staging design for
  Phase 6, and rules for Phases 3–5.
- [STORAGE_ENGINE_DESIGN.md](STORAGE_ENGINE_DESIGN.md): adds audit rules, a crash
  behaviour table and updated limitations.

## 5. New test cases (44 unit, 4 integration)

**page.rs (7):** `nonzero_reserved_bytes_are_rejected`, `page_type_zero_is_rejected`,
`page_type_identifiers_are_fixed`, `lsn_is_little_endian_at_offset_16_and_checksummed`,
`header_fields_are_at_documented_offsets`, `set_page_type_refuses_managed_types`,
`largest_page_id_offset_does_not_overflow`.

**header.rs (6):** `older_version_is_rejected`, `wrong_page_size_is_rejected`,
`zero_page_count_is_rejected`, `largest_page_count_is_accepted`,
`nonzero_reserved_area_is_rejected`, `catalog_root_outside_file_is_rejected`.

**disk.rs (15):** `second_handle_is_refused_while_open`, `next_page_id_overflow_is_refused`,
`page_count_matches_file_length_after_every_operation`,
`write_page_refuses_free_and_header_types`, `second_header_page_is_rejected_on_read`,
`catalog_root_must_be_an_allocated_page`,
`free_list_loop_is_detected_and_never_double_allocates`,
`free_list_pointing_at_page_in_use_is_refused`, `free_page_pointing_outside_file_is_rejected`,
`orphaned_free_page_is_reported_not_fatal`, `free_catalog_root_is_reported_by_verify`,
`failed_header_write_keeps_memory_and_disk_in_step`,
`extra_page_from_interrupted_allocation_is_removed_on_open`,
`invalid_extra_page_is_not_removed`, `two_extra_pages_are_rejected`.

**buffer.rs (9):** `zero_capacity_is_rejected_on_open_too`,
`header_is_read_through_header_not_cached`, `freed_page_cannot_be_read_or_written`,
`flush_writes_each_changed_page_once`, `failed_flush_keeps_changes_and_can_be_retried`,
`close_reports_write_errors`, `failed_eviction_leaves_cache_unchanged`,
`failed_eviction_during_allocate_allocates_nothing`,
`random_operations_match_a_simple_model` (2,000 random allocate/write/read/free/reopen
steps against a reference model, with consistency checks after each step).

**crash_tests.rs (7):** `every_stopping_point_of_every_operation_is_safe` (13 crash
points across 4 operations), `interrupted_reuse_leaves_an_orphan_not_a_bad_list`,
`interrupted_free_leaves_an_orphan`, `torn_writes_are_detected_never_misread`,
`header_torn_at_a_sector_boundary_is_complete`,
`header_torn_inside_its_first_sector_makes_the_file_unopenable`,
`interrupted_flush_leaves_each_page_old_or_new`.

**tests/persistence.rs (4):** `invalid_page_headers_with_valid_checksums_are_rejected`
(6 cases), `page_lsn_survives_restart`, `database_is_locked_while_open`,
`free_list_and_counts_survive_many_restarts`.

All 54 earlier tests are kept unchanged and still pass.

## 6. Test execution results

Run on Windows 11, Rust 1.100.1 (x86_64-pc-windows-gnu), 2026-12-04:

| Command | Result |
|---------|--------|
| `cargo fmt --all -- --check` | pass |
| `cargo clippy --workspace --all-targets -- -D warnings` | pass, no warnings |
| `cargo test --workspace` | **102 passed, 0 failed** |

| Test binary | Passed |
|-------------|--------|
| rustdb-cli unit | 6 |
| rustdb-common unit | 2 |
| rustdb-storage unit | 81 (was 37) |
| rustdb-storage `tests/persistence.rs` | 13 (was 9) |

GitHub Actions results (Linux and Windows) are recorded in the commit's CI run.

Two of my new tests failed on their first run. Both were mistakes in the tests'
assumptions, not engine bugs, and both are fixed:
- `page_count_matches_file_length_after_every_operation` assumed a new page number on
  every allocation, but freed pages are reused.
- A torn-header test assumed tearing at mid-page breaks page 0. It does not, because
  all header fields sit in the first sector. That is now documented as a property, and
  a tear inside the first sector is tested separately.

## 7. Remaining limitations and risks

| # | Limitation / risk | Impact | Resolved by |
|---|-------------------|--------|-------------|
| 1 | No atomicity across pages: a crash during flush can leave related pages out of step | Phase 3 multi-page structures (catalog, overflow) can become inconsistent after a crash | Phase 6 WAL |
| 2 | No power-loss / OS-crash safety; fsync only in `flush`, `close`, `create` | Recent unflushed changes can be lost; reordered writes can damage the file | Phase 6 |
| 3 | Page 0 has one copy; damage inside its first 512 bytes makes the file unopenable | Whole database inaccessible | Phase 6 (log) or a backup header copy; Phase 11 backups |
| 4 | Orphaned free pages are reported, not reclaimed | At most one 4 KB page per interrupted operation | Repair command, Phase 11 |
| 5 | Crash testing models process stops only, with half-page tears | Real disks may tear at other boundaries | Phase 6 recovery tests; Phase 14 fault testing |
| 6 | LRU choice is a linear scan | Slower with large caches | Benchmark in Phase 5 |
| 7 | Single-threaded; no pinning | Must not share a pool between threads | Phase 7 |
| 8 | File lock is advisory on Linux (only RustDB honours it) | Other programs can still write the file | Accepted; documented |
| 9 | `DiskManager` write methods are public | Code could bypass the buffer pool | Rule in PHASE6_RECOVERY_COMPATIBILITY.md §4; may be narrowed in Phase 6 |

## 8. Phase 2 completion recommendation

**Recommendation: approve Phase 2 as complete.** Approved by the owner on 2026-12-04.

- All Phase 2 acceptance criteria pass: write, close, reopen and read the same data;
  damaged headers, damaged pages, misplaced pages, truncated files and foreign files are
  rejected.
- The audit found eight real defects (stale header cache, use of free pages, duplicate
  cache frames, lost page on failed eviction, unsafe reuse write order, header
  memory/disk mismatch on error, unchecked reserved bytes, no file lock). All are fixed
  and each is covered by a test (listed in §5). The tests were written against the
  fixed code; they were not separately run against the old code.
- The Page LSN and the no-steal staging design are specified, so Phase 6 can be added
  without changing the file format beyond the planned version 2.
- The remaining limitations are the ones the roadmap assigns to Phases 6, 7 and 11. None
  of them blocks Phase 3, provided Phase 3 follows the four rules in
  PHASE6_RECOVERY_COMPATIBILITY.md §4.
