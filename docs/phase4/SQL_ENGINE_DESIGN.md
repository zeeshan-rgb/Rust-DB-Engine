# Phase 4 — SQL Query Engine: Design Note

Status: **approved** (2026-12-06): decisions D1–D6 in §14, all recommendations (a).

## 1. Goal

Users talk to RustDB in SQL. Completion requirement (roadmap): *a user can create tables,
insert information, run SELECT queries, update records and delete records using SQL*,
and the data survives a restart. This makes RustDB a working, disk-persistent relational
database (v0.1). It still has no transactions, no crash safety and no concurrency.

SQL supported: the v0.1 subset in [RUSTDB_SQL_SPECIFICATION.md](../RUSTDB_SQL_SPECIFICATION.md):

    CREATE DATABASE name;
    CREATE TABLE name (col type [NOT NULL] [PRIMARY KEY], ...);
    DROP TABLE name;
    INSERT INTO name [(col, ...)] VALUES (expr, ...), ...;
    SELECT * | col, ... FROM name [WHERE expr] [ORDER BY col [ASC|DESC], ...] [LIMIT n];
    UPDATE name SET col = expr, ... [WHERE expr];
    DELETE FROM name [WHERE expr];

GROUP BY, aggregates, JOIN and subqueries: decision **D4**.

The front end is our own. We use no SQL parser library and no other database.

## 2. Crates and the path of one statement

Two new crates, as planned in RUSTDB_ARCHITECTURE.md:

| Crate | Modules | Depends on |
|-------|---------|------------|
| `rustdb-sql` | `token`, `lexer`, `ast`, `parser` | rustdb-common only: it knows nothing about tables |
| `rustdb-execution` | `binder`, `expr` (evaluation), `planner`, `executor`, `session` | rustdb-sql, rustdb-catalog |

`rustdb-cli` gains a `sql` command on top of `rustdb-execution`.

```
"SELECT name FROM users WHERE id > 1 ORDER BY name;"
  │ lexer      → tokens: SELECT, Ident(name), FROM, Ident(users), WHERE, ...  (with line:column)
  │ parser     → AST: Select { columns, from, where, order_by, limit }       (syntax only)
  │ binder     → bound statement: table found, columns → indexes, types checked
  │ planner    → plan: Project(Limit(Sort(Filter(Scan users))))
  │ executor   → runs the plan against rustdb_catalog::Database
  ▼ result     → columns + rows, or "N rows affected"
```

Each stage has its own job and its own unit tests, and each can be debugged alone. For
example, a parse error never reaches the binder.

## 3. Lexer (`rustdb-sql::lexer`)

- **Tokens:** keywords, identifiers, integer literals, string literals, and the
  operators `= <> != < <= > >= + - * /`, plus `( ) , ;`. (`.` comes with qualified
  names, `t.a`, in Phase 4b.)
- **Every token records its line and column**, which syntax errors report.
- **Keywords and identifiers:** keywords are case-insensitive. Identifiers are
  lowercased, matching the catalog rules: letters, digits and `_`, not starting with a
  digit, 1 to 63 bytes. Quoted identifiers come later.
- **Strings:** single quotes, with `''` for a quote inside. Any UTF-8 is allowed. An
  unterminated string is an error.
- **Integers:** digits only. The value is checked during parsing, so `-9223372036854775808`
  (`i64::MIN`) works.
- **Comments:** `--` to the end of the line. Whitespace is ignored.

## 4. AST (`rustdb-sql::ast`)

Plain Rust enums and structs: `Statement`, `Expr`, `SelectItem`, `OrderBy` and so on.

- Every AST node implements `Display` that prints valid SQL.
- The tests use this for round trips: parse → print → parse must give the same AST.
- Printing writes only the brackets the tree needs, so it never writes more brackets
  than the parsed text had (`- -a`, not `-(-a)`). That keeps everything the printer
  writes within the parser's bracket limit.

## 5. Parser (`rustdb-sql::parser`)

- **Hand-written recursive descent**, one function per grammar rule, so it is easy to
  step through in a debugger.
- **Expressions use precedence climbing.** From lowest to highest:

| Level | Operators |
|-------|-----------|
| 1 | `OR` |
| 2 | `AND` |
| 3 | `NOT` (prefix) |
| 4 | `= <> != < <= > >=`, `IS [NOT] NULL` (not chained: `a < b < c` is an error) |
| 5 | `+ -` |
| 6 | `* /` |
| 7 | unary `-` |
| 8 | literal, column, `( expr )` |

- **Depth limits (step 1 audit):** a stack overflow aborts the whole process, so deep
  input must fail first. The tree may be at most `MAX_EXPRESSION_DEPTH` = 128 levels
  (this also bounds printing, comparing and dropping the tree, and later evaluating it).
  Brackets may nest at most `MAX_BRACKET_DEPTH` = 32, because each bracket re-enters
  all eight expression functions. Tests check both limits on a 1 MiB stack in a debug
  build.
- **Several statements in one input** are separated by `;`. The last `;` is optional.
- **Errors** look like `syntax error at 1:15: expected FROM, found WHERE`.

## 6. Binder (`rustdb-execution::binder`)

The binder turns the AST into a bound statement using the catalog:

- **Names:** tables and columns are looked up by name. An unknown table or column is an
  error. `SELECT *` expands to every column in order.
- **Column references:** each becomes a column index.
- **Types are checked before anything runs**, so a mistake is reported before any row is
  touched:
  - arithmetic needs INTEGER operands;
  - comparisons need two operands of the same type;
  - `AND`, `OR` and `NOT` need BOOLEAN;
  - WHERE must be BOOLEAN;
  - `SET col = expr` and INSERT values must match the column type.
  - NULL fits anywhere.
- **INSERT:** checks the column list (no duplicates, all columns exist). Columns that
  aren't listed get NULL, so a NOT NULL column that isn't listed is an error at bind time.
- **VALUES** may contain only expressions without column references.
- **ORDER BY** may name any column of the table, also one that isn't selected.
- **LIMIT** takes an integer literal ≥ 0.
- **As built (step 3):**
  - The binder reads tables through a one-method trait, `Schemas` ("the table called
    this name, if any"). `Database` implements it, and so does a plain list of
    schemas, which the unit tests use. So the binder never reads or writes a page.
  - An expression's type is `Option<DataType>`; `None` means "always NULL" (`NULL`
    itself). An operator gives its own type even with a NULL operand: `NULL + 1` is
    INTEGER, `NOT NULL` is BOOLEAN.
  - A type error names the smallest wrong part: in `a > 1 AND (name + 1 = 2)` the
    message ends `in name + 1`.
  - INSERT rows are bound into full rows in table order; unlisted columns get NULL.
  - Errors: wrong name, type or count → `InvalidInput`; a NOT NULL column left out of
    an INSERT → `Constraint`.

## 7. Expression rules (`rustdb-execution::expr`)

- **NULL logic is three-valued:**
  - a comparison or arithmetic with NULL gives NULL;
  - `NULL AND FALSE` = FALSE, `NULL OR TRUE` = TRUE (SQL truth tables);
  - WHERE keeps a row only when the result is TRUE.
  - `IS NULL` and `IS NOT NULL` never give NULL.
- **INTEGER:** 64-bit. Overflow is an error (`integer overflow`), never a silent wrap.
  `/` truncates toward zero, and division by zero is an error.
- **TEXT:** compared byte by byte (binary order, case-sensitive), like the PRIMARY KEY
  check in Phase 3.
- **BOOLEAN:** FALSE < TRUE.
- **No implicit conversions:** `'5' = 5` is a type error at bind time.
- **`AND` / `OR` stop early** (decided in step 3, as SQLite does): left to right,
  `FALSE AND x` and `TRUE OR x` skip `x`, so a guard like `b <> 0 AND a / b > 1` works.
  `NULL AND x` still evaluates `x`, because `x` = FALSE makes the result FALSE.
- **NULL wins first:** `NULL / 0` is NULL, not a division error.
- **A wrong type at run time** cannot happen after binding. If a bug let one through,
  evaluation returns `internal error: ...` instead of panicking.

## 8. Planner (`rustdb-execution::planner`)

A fixed, rule-based plan; cost-based choices are Phase 8.

- **SELECT:** `Scan(table) → Filter(WHERE) → Sort(ORDER BY) → Limit → Project(columns)`.
  Project comes last, so ORDER BY can use columns that aren't selected.
- **UPDATE and DELETE:** `Scan → Filter` first collects the matching rows (row id and
  current values), then changes them.
  - Collecting first is required: Phase 3's cursor can return a moved row twice.
    This is the classic "Halloween problem".
  - It costs memory proportional to the rows changed.
- **No index use yet** (Phase 5). `WHERE id = 5` scans the table.
- **EXPLAIN** comes in Phase 8. A `Display` for plans is written now for tests and
  debugging.
- **As built (step 4):** `Plan` is `Scan | Filter | Sort | Limit | Project`; steps a
  statement doesn't need are left out. `Display` prints one step per line, indented
  under the step it feeds, with columns as `#position`:

  ```text
  Project #1, (#0 * 2)
    Limit 3
      Sort #2 DESC, #0
        Filter (#2 > 18)
          Scan users
  ```

## 9. Executor (`rustdb-execution::executor`)

Model: decision **D3**.

- **Sort:** keeps every row in memory, then does a stable sort. Two sorted rows with equal
  keys stay in scan order.
- **NULL order:** NULLs come first in ASC and last in DESC, because NULL counts as the
  smallest value. This is the SQLite and MySQL behaviour; PostgreSQL does the opposite.
- **Constraints:** the executor checks NOT NULL and PRIMARY KEY through the Phase 3
  `Database` API, which already enforces both.
- **As built (step 4):**
  - Operators implement `Operator::next(&mut self, db) -> Result<Option<(RowId, Row)>>`.
    Every row carries its row id, so UPDATE and DELETE reuse the same `Filter ← Scan`
    plan to collect the rows they change.
  - Filter keeps only TRUE. Limit stops asking its input once it has given `limit`
    rows, and asks nothing at `LIMIT 0` (a test counts the pulls).
  - **INSERT:** evaluates every row, checks types and NOT NULL (`check_row`), then the
    PRIMARY KEY against the stored rows (one full scan) and against the other rows of
    the same INSERT. Only then does it write.
  - **UPDATE:** collects the matching rows first (Halloween), computes each new row
    from the old one (so `SET a = b, b = a` swaps), checks every new row, then writes.
    When the key column is assigned:
    - two changed rows getting the same key → Constraint, "the UPDATE gives it to two
      rows";
    - a key held by a row the UPDATE does not change → Constraint, "another row already
      has it";
    - a key held now by *another row this UPDATE changes* (`SET id = id + 1`, a swap)
      → refused before any write. Writing one row at a time would clash half way, so
      this is stricter than D1's wording: such a statement changes nothing instead of
      half. Moving keys between rows needs transactions (Phase 7).
    - SQL error messages name the key value, never a row's storage address (page,
      slot, generation), which means nothing to a SQL user. Only `Corrupt` errors from
      `rustdb check` show addresses, to locate damage.
  - **DELETE:** collects the matching row ids, then deletes them.
  - Runtime errors (overflow, division by zero) in any row stop the statement before
    any write.

## 10. Statement results and errors

```rust
pub enum StatementResult {
    Rows { columns: Vec<String>, rows: Vec<Row> },
    Affected { count: u64 },                 // INSERT, UPDATE, DELETE
    Done { message: String },                // CREATE TABLE, DROP TABLE, CREATE DATABASE
}
```

Error kinds: decision **D5**. A failing statement stops the input; earlier statements
stay done. What a failing statement leaves behind: decision **D1**.

## 11. Session and CREATE DATABASE

`rustdb_execution::Session` holds the open database (or none) and runs SQL text:
`session.execute(sql) -> Result<Vec<StatementResult>>`. What CREATE DATABASE does to the
session: decision **D2**.

**As built (step 4):**

- `execute(sql) -> Vec<Result<StatementResult>>` (changed from the signature above),
  so a caller sees the results of the statements that ran before a failing one.
  - It parses all the text first: a syntax error anywhere gives `[Err]` and runs
    nothing.
  - Then it runs in order and stops at the first error, which is the last element.
- `open(path)` closes the open database first, then opens the file, or **creates it if
  it doesn't exist** (as `sqlite3 file` does). `close()` writes everything to the
  file. Dropping a session flushes too, on a best-effort basis. There are no crash
  guarantees before Phase 6.
- Running SQL with no database open → InvalidInput, "no database is open".
- CREATE DATABASE creates `name.rdb` beside the open database (or in the current
  folder), closes it at once, and stays on the open one. It fails if the file exists.

## 12. CLI: `rustdb sql [FILE]`

- **Input:**
  - interactive: prompt `rustdb>`, statements end with `;`, results shown as a table;
  - from a file or pipe: `rustdb sql company.rdb < script.sql`. No prompt is shown when
    input isn't a terminal.
- **Dot commands** (not SQL, handled by the shell):
  - `.open FILE`
  - `.tables`
  - `.schema [TABLE]`
  - `.help`
  - `.quit`
- **Line editing:** none, to keep within the dependency rules. Arrow-key history could
  come with a library later if approved.
- **Exit code:** non-zero when any statement failed (for scripts).
- **As built (step 5)**, in `rustdb_cli::shell` (a library module, so tests drive it):
  - Lines are collected until the text ends with `;` outside a string or comment, then
    run through the `Session`. A line starting with `.` while nothing is being
    collected is a dot command; `.exit` also works.
  - **Interactive** (stdin is a terminal): prompts `rustdb> ` and `   ...> `, a banner,
    keeps going after an error.
  - **Script** (stdin is a file or pipe): no prompt or banner, and it stops at the
    first failed statement or dot command, as the SQL spec says a failing statement
    stops the rest of the input. Errors go to stderr as
    `error: <message> (line N)`, where N is the script line the statement starts on.
    Syntax errors give the script's own `line:column`.
  - A leading UTF-8 byte order mark is skipped, and CRLF line ends work, so scripts
    saved by Windows editors and PowerShell run unchanged.
  - The last statement may omit its `;`. A string left open runs to the end of the
    input, as in other SQL shells.
  - **Output:**
    - SELECT prints an aligned table with integers right-aligned and a `(N rows)`
      footer;
    - INSERT, UPDATE and DELETE print `N rows affected`;
    - other statements print their message.
    - Text is shown without quotes, with control characters escaped. So a text
      `'NULL'` and NULL look alike in the table, and widths count characters, so
      wide characters can misalign columns.
  - `.open FILE` prints `created FILE` or `opened FILE`. `.tables` and `.schema`
    list in name order.
  - The exit code is 1 if anything failed, also in interactive mode.

## 13. Tests (planned)

- **Lexer:** every token kind, positions, string escapes, comments, bad characters,
  unterminated strings, integer limits.
- **Parser:**
  - every statement form;
  - precedence table cases;
  - an error for each kind of mistake, with its position;
  - AST round trips;
  - random expressions generated, printed and re-parsed.
- **Binder:** unknown table or column, type errors, INSERT column lists, NOT NULL
  without a value.
- **Expressions:** NULL truth tables, overflow, division by zero, text ordering.
- **Executor and end to end:** `.sql` script files with their expected output, checked
  in `tests/`, covering every statement and clause.
- **Model test:** random INSERT, UPDATE, DELETE and SELECT … WHERE … ORDER BY … LIMIT
  statements against an in-memory model, with restarts.
- **Acceptance (completion requirement):** a script creates tables, inserts thousands of
  rows, selects with WHERE, ORDER BY and LIMIT, updates and deletes; then the database
  is closed, reopened and checked again.
- **CLI:** a script piped into `rustdb sql`, checking output and exit code.

**As built:**

| Planned | Where |
|---------|-------|
| Lexer, parser, round trips, random expressions | `rustdb-sql` unit tests, `tests/step1_audit.rs` |
| Binder, expressions | `rustdb-execution` unit tests, `tests/bind_and_eval.rs` |
| Executor and end to end | `rustdb-execution/tests/session.rs` (12 tests); script files `rustdb-cli/tests/scripts/*.sql` with expected `*.out` (`RUSTDB_BLESS=1` rewrites them, to be read before committing) |
| Model test | `rustdb-execution/tests/model.rs`: 5 seeds × 600 random statements against a separate in-memory model (its own three-valued WHERE, sort and key rules), reopening every 50, comparing every 25. It asserts that every seed reached refused INSERTs, refused UPDATEs, key moves, non-empty SELECTs and deletes. |
| Acceptance | `rustdb-cli/tests/acceptance.rs`: one `rustdb sql` process builds 3,000 customers and 6,000 orders, queries, updates and deletes; a second process on the same file checks the results computed in Rust; `rustdb check` passes |
| CLI | `rustdb-cli/tests/acceptance.rs`: stops at the first error with exit code 1 and `(line N)`, BOM + CRLF input, no prompt when piped, `.open` and CREATE DATABASE in the current folder |

## 14. Decisions (approved by the owner on 2026-12-06: all six recommendations, option (a))

| # | Decision | Options | Recommendation |
|---|----------|---------|----------------|
| D1 | What a failing INSERT, UPDATE or DELETE leaves behind | (a) **check first, then write**: compute every new row and check types, NOT NULL and keys (including duplicates inside the same statement) before changing anything. Most errors then change nothing. A failure during writing (disk error, or a key clash only visible mid-way, e.g. `SET id = id + 1`) can still leave the statement half done until Phase 7. (b) row by row: stop at the first failing row; earlier rows stay changed | **(a)** |
| D2 | CREATE DATABASE and the session | (a) creates `name.rdb` next to the open database (or in the current folder if none is open) and **does not switch** to it; `.open name.rdb` switches. (b) creates and switches at once | **(a)**: no surprise about which file later statements change |
| D3 | Executor model | (a) **pull-based iterators** ("Volcano"): each plan step asks the one below for the next row. Rows stream, LIMIT stops the scan early, and Phase 5 and 8 add operators easily. (b) each step builds a full `Vec` of rows, then passes it up: simplest, but uses memory for every step | **(a)**: still simple, and it is how real engines work |
| D4 | GROUP BY, aggregates, JOIN, subqueries | (a) Phase 4 = the SQL spec above. Once that works and is approved, **Phase 4b** adds GROUP BY and aggregates, then JOIN, then subqueries, each designed and approved separately. (b) all of it in one go | **(a)**: smaller steps you can follow and debug |
| D5 | Error kinds | (a) add `Error::Syntax` and `Error::Constraint` (NOT NULL, duplicate key) to rustdb-common; everything else stays `InvalidInput`. (b) keep `InvalidInput` for all with message prefixes | **(a)**: programs (later SDKs) can tell the kinds apart |
| D6 | SELECT list | (a) **expressions with optional `AS` alias**, e.g. `SELECT name, id * 2 AS double FROM t`. Small extension of the spec; the evaluator exists anyway. (b) only `*` or column names, as the spec says | **(a)** |

The SQL specification has been updated with the rules from §3 to §9 and these decisions.

## 15. Build order

Each step is tested and pushed before the next:

1. `rustdb-sql`: tokens, lexer, AST, parser.
2. `rustdb-common`: `Error::Syntax` and `Error::Constraint` (D5); `rustdb-catalog`
   reports NOT NULL and duplicate keys as `Constraint`.
3. `rustdb-execution`: binder and expression evaluation.
4. Planner, executor (pull-based, D3) and `Session` (D2), with check-first DML (D1).
5. `rustdb sql` shell, script tests, model test, acceptance test, docs.
