# Phase 4, Step 1 — Audit and Hardening Report

Scope: `crates/rustdb-sql` (`token.rs`, `lexer.rs`, `parser.rs`, `ast.rs`), as committed
in `a81f4e6`. Date: 2026-12-06.

The parser keeps its architecture: hand-written recursive descent, one method per
grammar rule and one per precedence level. The AST types are unchanged. The crate still
has no access to any database, and no binder or executor code was added.

## 1. Audit findings

| # | Area | Finding |
|---|------|---------|
| 1 | Precedence and associativity | Correct. Checked against hand-worked values with a test-only evaluator, not only by round trips. A round trip cannot catch a precedence mistake that the printer and the parser share. |
| 2 | NOT with comparisons, AND, OR | Correct: `NOT a = b` is `NOT (a = b)`; `NOT a AND b` is `(NOT a) AND b`. `a = NOT b` is refused by design (NOT is weaker than `=`), but the message was misleading. |
| 3 | 64-bit integer limits | Correct: `i64::MIN` and `i64::MAX` are accepted; one past either is refused with a clear message; `-(9223372036854775808)` is refused. |
| 4 | Unicode positions, UTF-8 safety | Correct: the lexer works on characters, never byte offsets, so it cannot split a multi-byte character. Columns count characters. Defect B below. |
| 5 | Unterminated strings, invalid names | Correct; errors point at the opening quote or the bad character. A name *starting* with a non-ASCII letter got a vaguer message than one containing it. |
| 6 | Reserved words | Correct: all 28 keywords, in any case, are refused as table, column and alias names, with "X is a reserved word". Type names stay usable as names. |
| 7 | Malformed SQL | Positions and messages correct in 36 checked cases, across lines. |
| 8 | Display round trip | Correct for every tree the parser produces. The minus printer wrote brackets the input did not have (`- -a` printed as `-(-a)`). Harmless before; it matters once brackets are limited (defect A). |
| 9 | Nesting and brackets | **Defect A: deep input crashed the process.** |
| 10 | Statements and semicolons | Correct: empty input, `;;`, a leading `;`, an optional last `;` and comments between statements all work. |
| – | Docs | The design note listed `.` as a token; the lexer has never produced one. |

## 2. Bugs discovered

**A. Stack overflow on deeply nested input (serious).** Confirmed with a probe before
any fix. Each of these aborted the test process with `STATUS_STACK_OVERFLOW`:

- 100,000 nested brackets: the parser recursed once per bracket.
- 100,000 `NOT`s: the parser recursed once per `NOT`.
- `1 + 1 + ...` 300,000 times: this parses in a loop without trouble, but builds a tree
  300,000 levels deep. Printing it, and even dropping it, recurses once per level.

A stack overflow is not a panic: it cannot be caught, and it would take down the
`rustdb` shell, or any server built on it later, on a single bad query.

**B. Line and column counters could overflow.** `pos.column += 1` on a line of more
than 4 billion characters panics in a debug build. Unrealistic, but the brief requires
"never panic".

**C. Misleading or raw messages (minor).**
- `a = NOT b` said "expected an expression, found NOT".
- A name starting with a non-ASCII letter said only "unexpected character".
- A control character was printed raw inside the message.

No precedence, associativity, integer, keyword or round-trip bugs were found.

## 3. Changes implemented

| File | Change | Why |
|------|--------|-----|
| `lib.rs` | `MAX_EXPRESSION_DEPTH = 128`, `MAX_BRACKET_DEPTH = 32` (public) | Bug A |
| `parser.rs` | Expression methods return a private `Node { expr, depth }`. A node deeper than 128 is a syntax error at its operator. | Bug A, deep trees from long chains |
| `parser.rs` | Counter for brackets (limit 32) and for NOT / minus signs (limit 127, the same as the tree limit), both checked *before* recursing | Bug A, the parser's own recursion |
| `parser.rs` | `NOT` where an operand is expected: "NOT here needs brackets, as in a = (NOT b)" | Bug C |
| `parser.rs` | The free `binary()` helper moved into the tests; the parser's version now checks depth | Follows from the above |
| `ast.rs` | Minus prints brackets only where needed: `- -a`, `- -5`, `-'x'`; still `-(5)` and `-(a + 1)` | Printing must never write more brackets than the input had, or a valid tree could fail to read back under the bracket limit |
| `lexer.rs` | Saturating line and column counters | Bug B |
| `lexer.rs` | Same message for a non-ASCII letter at the start of a name as inside one; control characters shown escaped (`'\u{7}'`) | Bug C |
| Docs | SQL spec: limits, the `NOT` bracket rule, `-5` vs `- -5`. Design note §3–§5: limits, printer rule, `.` removed | Docs must match the code |

**Why two limits, not one.** I measured on a 1 MiB stack (a Windows main thread) in a
debug build. 96 nested brackets parse; 128 overflow. That is about 9 KB per bracket,
because each bracket re-enters all eight precedence methods. A `NOT` or minus sign costs
one call. One shared limit would have to be about 64 for everything, which would refuse
an `OR` of 64 comparisons. So brackets get a small limit (32). The tree gets a larger one
(128), which also bounds NOT / minus chains and printing, comparing, dropping and (in
step 3) evaluating a tree.

**Behaviour changes, all intended:**
- Expressions over the limits are now refused (before, the process crashed).
- Some expressions print differently: `-(-a)` became `- -a`, `-(TRUE)` became `-TRUE`.
- Some messages are clearer.

Every input accepted before (within the limits) gives the same tree as before.

## 4. Tests added

`crates/rustdb-sql/tests/step1_audit.rs`: 25 integration tests that use only the public
API, one section per audit item:

1. Precedence and associativity: 17 arithmetic and 9 logic cases checked by value,
   left-leaning chains for every same-strength pair, every comparison operator, no
   chaining.
2. NOT: the tree for NOT with `=`, `IS NULL`, `+`, AND and OR, and 9 cases checked by
   value; the bracket message.
3. Integers: `i64::MIN`, `i64::MAX`, one past each, `u64::MAX`, past `u64`, `-0`,
   `007`, the bracketed form, round trips of the limits, LIMIT 0 and `u64::MAX`.
4. Unicode: columns for 2-, 3- and 4-byte characters, `\n`, `\r\n`, tab, multi-line
   strings; error columns after multi-byte text; text with emoji, CJK, tabs, `''`,
   `--` and NUL survives printing; non-ASCII letters in names; non-ASCII spaces.
5. Strings and names: 7 unterminated-string cases with the opening quote's position,
   two strings in a row, 11 name cases (valid and invalid), the 63/64-byte boundary.
6. Keywords: all 28 keywords × 3 spellings × 6 places where a name goes (504 checks);
   non-reserved words, type names included, as names.
7. Malformed SQL: 36 statements, each with the exact `line:column` and message.
8. Printing: 10 statements printed exactly as canonical SQL; 2,000 random whole
   statements (INSERT, SELECT, UPDATE, DELETE) print, parse back equal, and print the
   same text again.
9. Brackets: 31 cases where needed brackets are kept and others dropped; 5 bracket
   errors.
10. Statements: empty input, whitespace, `;`, `;;;`, comment-only input, leading and
    trailing `;`, errors on line 3, all-or-nothing results.

Plus:
- **No panics:** 30,000 random sequences of SQL pieces (any that parse must round-trip);
  30,000 random strings of awkward characters (NUL, BEL, BOM, quotes, emoji); every
  prefix of a 7-statement script, cut at every character.
- **Depth limits:** 100,000-deep brackets, NOTs, minus signs, a 300,000-long `+` chain
  and a 100,000-long `OR` chain are all syntax errors, on a 1 MiB stack. Each limit is
  accepted exactly at its value and refused one past it, at the right column. The
  worst case (32 brackets and 95 more NOT / minus signs on one path) parses, prints,
  parses back, compares and drops on a 1 MiB stack in a debug build.

Existing unit tests: all 24 kept, including the 3,000 random expression round trips. One
expected string changed with the printer fix (`-(-5)` → `- -5`).

## 5. Test execution results

Run on 2026-12-06, Windows, Rust 1.100.1:

| Command | Result |
|---------|--------|
| `cargo test -p rustdb-sql` | 24 unit + 25 integration passed, 0 failed |
| `cargo test --release -p rustdb-sql` | 24 + 25 passed |
| `cargo fmt --check` | clean |
| `cargo clippy -p rustdb-sql --all-targets -- -D warnings` | clean |
| `cargo clippy --workspace --all-targets -- -D warnings` | clean |
| `cargo test --workspace` | all suites passed (66 + 4 + 6 + 2 + 24 + 25 + 81 + 13) |

CI (Ubuntu and Windows) results are recorded in the commit's CI run.

## 6. Remaining limitations

- **Columns count Unicode characters**, not what a terminal shows: a combining accent or
  a joined emoji counts as several columns, and a tab counts as one.
- **A UTF-8 byte-order mark is an error** (`unexpected character '\u{feff}'`). Some
  Windows editors add one to the start of a file. The `rustdb sql FILE` shell (step 5)
  should strip a leading BOM before parsing.
- **The limits are fixed:** 128 tree levels, 32 brackets, and so at most 127 comparisons
  joined by `OR` (`IN (...)` is not in Phase 4). Frame sizes can change with the
  compiler; the 1 MiB tests run in CI on every push, so a change would be caught.
- **The printer's guarantee holds for trees the parser builds.** A tree built by hand
  with an upper-case or reserved name, or deeper than the limits, may not print as
  valid SQL.
- **One error per input,** and nothing is returned if any statement fails. Error
  wording is for people, not a stable API.
- **Fuzzing uses fixed seeds**, so every run is repeatable, but it is not
  coverage-guided (`cargo-fuzz` is not used).

## 7. Step 1 completion recommendation

Step 1 can be marked complete. The one serious defect (A) is fixed and covered by
tests that failed, by crashing, before the fix. Every audit item has targeted tests,
and the full suite, formatting and clippy pass locally. Completion is confirmed once CI
passes for the commit that contains this report.
