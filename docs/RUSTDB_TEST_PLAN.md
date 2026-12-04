# RustDB Test Plan

## Categories

| Category    | Where                         | From phase |
|-------------|-------------------------------|------------|
| Unit        | `#[cfg(test)]` in each crate  | 1          |
| Integration | `tests/` in each crate        | 2          |
| Persistence | write, drop, reopen, compare  | 2          |
| Corruption  | flip bytes, expect an error   | 2          |
| Recovery    | simulated crash at each write | 6          |
| Concurrency | many threads, checked results | 7          |
| Security    | rejected unauthorized access  | 10         |
| Performance | Criterion in `benches/`       | 5          |
| Fuzzing     | cargo-fuzz on parser and pages| 14         |

## Rules

- Tests use temporary directories, never real data.
- A bug fix comes with a test that fails without the fix.
- `cargo test --workspace` must pass before a phase is approved.

## Acceptance tests per phase

| Phase | Acceptance |
|-------|------------|
| 1 | Workspace builds, tests pass, `rustdb --version` works. |
| 2 | Create file, write pages, reopen, read the same bytes; corrupted header or page is rejected. |
| 3 | Thousands of rows in several tables survive a restart. |
| 4 | CREATE, INSERT, SELECT, UPDATE, DELETE work through SQL. |
| 5 | Index results equal full-scan results; benchmark recorded. |
| 6 | No committed transaction lost across simulated crashes. |
| 7 | Concurrent transactions don't corrupt data; rollback restores state. |
| 8 | Optimized plans give the same results as unoptimized ones. |
