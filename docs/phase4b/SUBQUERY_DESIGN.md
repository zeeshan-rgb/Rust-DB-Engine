# Phase 4b, part 3 — Subqueries: Design Note

Status: **approved** by the owner on 2026-12-06: all eight recommendations in §9.
**Built** 2026-12-06 in steps 1–5 (each "As built" in §10), up to 8871f4c, CI green;
the built part was **approved** by the owner on 2026-12-06.

Phase 4b adds SQL in three separately approved parts: (1) GROUP BY and aggregates
(approved 2026-12-06), (2) JOIN (approved 2026-12-06), (3) subqueries. This note
covers part 3 only. It keeps the Phase 4 rules: check first, three-valued NULL logic,
checked 64-bit arithmetic, no implicit type conversions, and every page change through
the BufferPool (subqueries only read pages; INSERT ... SELECT writes through the same
path as INSERT).

## 1. Goal

```sql
-- Orders larger than customer 2's largest order: one value from a subquery.
SELECT id, amount FROM orders
WHERE amount > (SELECT MAX(amount) FROM orders WHERE customer = 2);

-- Customers who have at least one order (IN), and those who have none (NOT EXISTS).
SELECT name FROM customers WHERE id IN (SELECT customer FROM orders);
SELECT c.name FROM customers c
WHERE NOT EXISTS (SELECT 1 FROM orders o WHERE o.customer = c.id);

-- Each customer with their latest order's amount: a correlated scalar subquery.
SELECT c.name,
       (SELECT o.amount FROM orders o WHERE o.customer = c.id
        ORDER BY o.id DESC LIMIT 1) AS latest
FROM customers c;

-- Changing rows chosen by another table.
DELETE FROM orders WHERE customer NOT IN (SELECT id FROM customers);
UPDATE customers SET vip = TRUE
WHERE id IN (SELECT customer FROM orders GROUP BY customer HAVING SUM(amount) > 1000);

-- Copying rows (D7).
INSERT INTO archive SELECT * FROM orders WHERE amount < 10;

-- A plain list of values.
SELECT name FROM customers WHERE city IN ('oslo', 'lima');
```

## 2. What changes, crate by crate

| Crate | Change |
|-------|--------|
| `rustdb-sql` | Keywords `IN` and `EXISTS`. Expressions: `(SELECT ...)`, `x [NOT] IN (SELECT ...)`, `x [NOT] IN (v, ...)`, `EXISTS (SELECT ...)`. `INSERT ... SELECT` (D7). Printer and round trip for all of it. |
| `rustdb-execution` | The binder binds a subquery as a SELECT of its own, with the enclosing queries' tables visible as *outer* scopes (§4). Expressions gain subquery, IN and outer-column forms. Evaluating an expression can now run a plan, so evaluation gets a context (the database and the current outer rows) instead of only the row (§6). |
| `rustdb-cli` | Nothing new. |
| `rustdb-catalog`, `rustdb-storage` | Nothing. |

## 3. Syntax

```
expr      := ... | (SELECT ...) | EXISTS (SELECT ...)
           | expr [NOT] IN (SELECT ...)
           | expr [NOT] IN (expr, ...)
insert    := INSERT INTO name [(col, ...)] VALUES (...), ...
           | INSERT INTO name [(col, ...)] SELECT ...
```

- `IN` and `EXISTS` become reserved words (both are reserved in standard SQL).
- A subquery is a full SELECT: joins, WHERE, GROUP BY, HAVING, ORDER BY and LIMIT are
  all allowed inside it (`ORDER BY ... LIMIT 1` is the usual way to pick one row).
- `x NOT IN (...)` is the same as `NOT (x IN (...))`. `IN` binds like a comparison:
  `a + 1 IN (2, 3)` is `(a + 1) IN (2, 3)`, and `a IN (...) = TRUE` is an error, like
  chained comparisons.
- `NOT EXISTS (...)` is `NOT` applied to `EXISTS (...)`.
- **Not in this part:** `ANY`/`ALL`/`SOME` (D1), subqueries in FROM (D8), row values
  such as `(a, b) IN (SELECT x, y ...)`.

## 4. Rules the binder checks (all before any row is read)

1. **Scopes.** A subquery's own FROM tables form its scope. The tables of the queries
   around it are *outer* scopes, innermost first. A subquery's FROM may reuse a name
   used outside it (`FROM orders o WHERE EXISTS (SELECT 1 FROM orders o ...)`): inside,
   the inner one wins.
2. **Unqualified names** (D3, recommended (a)) always mean a column of the subquery's
   own tables, with the part 2 rules (exactly one table has it, else "ambiguous").
   They never reach outside: `WHERE id IN (SELECT id FROM orders)` means `orders.id`.
3. **Outer columns** must be qualified with the outer table's name or alias
   (`o.customer = c.id`). A qualified name is looked up in the innermost scope that
   has a table of that name. A subquery that uses an outer column is *correlated*.
4. **Shape.**
   - A scalar subquery `(SELECT ...)` and `IN (SELECT ...)` must select exactly one
     column: "a subquery used as a value must select one column, this one selects 3".
     `*` counts as all its columns.
   - `EXISTS (SELECT ...)` may select anything; `SELECT 1` and `SELECT *` are usual.
5. **Types.** A scalar subquery has the type of its column. In `x IN (SELECT c ...)`,
   `x` and `c` need the same type; in `x IN (v1, v2, ...)` every value needs `x`'s type
   (NULL fits any). `EXISTS` and `IN` are BOOLEAN.
6. **Where subqueries may appear** (D6, recommended (a)): WHERE, HAVING and the select
   list of a SELECT (also inside another subquery); WHERE of UPDATE and DELETE; the
   values of UPDATE's SET. Not in ON, GROUP BY, ORDER BY, INSERT ... VALUES, or an
   aggregate's argument: "subqueries are not allowed in ON". `IN (v, ...)` lists are
   plain expressions and are allowed wherever expressions are.
7. **Grouped outer queries.** In the HAVING or select list of a grouped SELECT, a
   subquery may use the outer query's GROUP BY columns only (they are what a group row
   has): "column o.amount is not a GROUP BY column, so a subquery in HAVING cannot use
   it".
8. **Aggregates** inside a subquery belong to the subquery (`SELECT MAX(amount) FROM
   orders` is the subquery's own aggregate), never to the outer query.

## 5. Values

- **Scalar subquery** (D4): no rows gives NULL; one row gives its value; more than one
  row is an error when it happens: "a subquery used as a value returned more than one
  row".
- **EXISTS** is TRUE if the subquery gives at least one row, else FALSE. Never NULL.
  It stops reading at the first row.
- **x IN (set)**, standard SQL (D5):
  - TRUE if some value in the set equals `x`;
  - otherwise NULL if `x` is NULL (and the set is not empty), or if the set holds a
    NULL;
  - otherwise FALSE. `x IN (empty set)` is FALSE, even when `x` is NULL.
- **x NOT IN (set)** is `NOT (x IN (set))`. So when the set holds a NULL, NOT IN is
  never TRUE: `WHERE id NOT IN (SELECT customer FROM orders)` gives no rows at all if
  any order has a NULL customer. This is standard SQL and the most common subquery
  surprise; the spec shows it, and `NOT EXISTS` is the safe form.
- **Order and repeats** inside an IN set do not matter.
- **When subqueries see the data:** UPDATE and DELETE already compute every change
  before writing (Phase 4 D1). Their subqueries run during that first part, so they
  see the table as it was before the statement, even when they read the table being
  changed. INSERT ... SELECT likewise reads all its rows before writing any.

## 6. Plan and execution

**Evaluation gets a context.** Today `BoundExpr::eval(row)` needs only the row. A
subquery needs the database and, when correlated, the outer row. So:

- `eval(row, env)`, where `env` holds the `&mut Database`, the stack of outer rows
  (one per enclosing query), and the results of subqueries that are run only once.
- Operators get the same `env` in `next` instead of only the database.
- A new expression `Outer { level, column }` reads column `column` of the outer row
  `level` steps out.

**Running a subquery:**

- **Uncorrelated** (uses no outer column): run once per statement, the first time it
  is needed, and the result kept for the rest of the statement: a value (scalar), a
  yes/no (EXISTS), or a hash set of values plus "has a NULL" (IN). An IN over an
  uncorrelated subquery then costs one lookup per row.
- **Correlated:** run again for each outer row: push the outer row on the stack, run
  the subquery's plan from the start, pop. Its cost is outer rows × the subquery's own
  work. Without indexes (Phase 5) a correlated subquery over two large tables is slow;
  rewriting it as a join (decorrelation) is the optimizer's job (Phase 8). The spec
  says so.
- **EXISTS** and a scalar subquery stop pulling rows as soon as the answer is known
  (first row; second row for the "more than one row" check).

**Display** (for plans and Phase 8 EXPLAIN): a subquery shows as `$1`, `$2`, ... in
the expression, and its plan is printed after the main plan:

```text
Project #1
  Filter (NOT EXISTS $1)
    Scan customers
$1 (correlated: runs per row)
  Project 1
    Filter (#1 = outer #0)
      Scan orders
```

**INSERT ... SELECT** (D7): run the SELECT to the end, check every row as INSERT does
(types, NOT NULL, primary keys, also against each other), then write. A statement
refused by the checks changes nothing, as for every INSERT.

## 7. Limits

- Subqueries may be nested at most **16** SELECTs deep: "subqueries are nested too
  deeply (at most 16)". The expression depth limit (128) and bracket limit (32) still
  hold, counted per SELECT.
- An IN set and an uncorrelated subquery's result are held in memory, like a joined
  table in part 2.

## 8. Tests (planned)

- **Parser:** every form above, `NOT IN` and `NOT EXISTS`, IN lists, INSERT ... SELECT,
  precedence (`a + 1 IN ...`, `NOT a IN ...`), errors with positions, round trips; the
  random round-trip test grows subqueries.
- **Binder:** every rule in §4 with its message, outer columns at several levels,
  shadowed table names, correlation detected correctly.
- **Executor:**
  - scalar: no rows, one row, more than one row (error), NULL value;
  - IN and NOT IN: the full NULL truth table (NULL `x`, NULL in the set, empty set),
    for subqueries and lists;
  - EXISTS and NOT EXISTS, correlated and not; nested subqueries; a subquery in
    HAVING and in the select list of a grouped query;
  - UPDATE and DELETE whose subquery reads the table being changed (sees it as before);
  - INSERT ... SELECT from the same table (inserts once, no loop), with refused rows
    changing nothing;
  - an uncorrelated subquery runs once (counted), a correlated one once per row.
- **Script test** `08_subqueries.sql`, read and checked by hand like the earlier
  scripts.
- **Model test:** random IN / NOT IN / EXISTS conditions between the two model tables
  (`t` and `u` from part 2), correlated and not, checked against the model's own
  evaluation, including NULLs.
- **Acceptance:** subquery queries over the CLI acceptance data, with results computed
  in Rust.

## 9. Decisions (approved 2026-12-06: all eight, as recommended)

| # | Decision | Options | Recommendation |
|---|----------|---------|----------------|
| D1 | Which forms | (a) **scalar `(SELECT ...)`, `[NOT] IN (SELECT ...)`, `[NOT] EXISTS (SELECT ...)`, and `[NOT] IN (v, ...)` lists**. (b) (a) without IN lists. (c) (a) plus `ANY` / `ALL` / `SOME` comparisons | **(a)**: IN lists share the parsing and NULL rules with IN subqueries and are common (`city IN ('oslo', 'lima')`); ANY/ALL are rare and can be written with EXISTS or MIN/MAX |
| D2 | Correlated subqueries (using outer columns) | (a) **supported**: run once per outer row; uncorrelated ones run once per statement. (b) uncorrelated only | **(a)**: EXISTS / NOT EXISTS is almost always correlated; without correlation half of the feature is missing. The cost (outer rows × inner work, no indexes yet) is documented |
| D3 | How outer columns are named | (a) **outer columns must be qualified** (`c.id`); an unqualified name always means the subquery's own tables. (b) standard SQL: an unqualified name not found inside falls back to the outer query | **(a)**: under (b), `WHERE id IN (SELECT customr_id FROM orders)` with a typo silently uses the *outer* column and matches everything. Every query valid under (a) means the same under (b), so (b) can be allowed later without changing any result |
| D4 | Scalar subquery with several rows | (a) **error when it happens** (standard SQL); no rows gives NULL. (b) take the first row | **(a)**: (b) hides mistakes; `ORDER BY ... LIMIT 1` says "the first" explicitly |
| D5 | NULLs in IN / NOT IN | (a) **standard three-valued rules** (§5), with the NOT IN trap documented. (b) treat NULL as "no match", so NOT IN never turns NULL | **(a)**: the engine follows standard SQL everywhere else; (b) would give different answers than every other database |
| D6 | Where subqueries may appear | (a) **WHERE, HAVING and the select list of SELECT; WHERE of UPDATE and DELETE; UPDATE's SET values**. (b) anywhere an expression may stand (also ON, INSERT VALUES, aggregate arguments) | **(a)**: covers the common uses; ON runs per pair of rows (and decides hash join keys), and subqueries inside aggregates are rarely needed |
| D7 | INSERT ... SELECT | (a) **yes**: all rows read and checked before any is written. (b) not in this part | **(a)**: small on top of subqueries, and the usual way to copy or archive rows; reading first makes `INSERT INTO t SELECT * FROM t` copy once, never loop |
| D8 | Subqueries in FROM (`FROM (SELECT ...) AS x`) | (a) **not in this part**. (b) yes, uncorrelated, alias required | **(a)**: needs a table-like scope made from a select list and joins with a plan on the right side; most uses are covered by GROUP BY / HAVING and subqueries in WHERE. Can come later as its own part |

Left for later: ANY/ALL/SOME (D1), unqualified outer names (D3), subqueries in ON,
VALUES and aggregates (D6), subqueries in FROM (D8), row values `(a, b) IN ...`,
decorrelation and other rewrites (Phase 8), index lookups for IN (after Phase 5).

## 10. Build order

Each step is tested, pushed and CI-checked before the next, as in parts 1 and 2:

1. `rustdb-sql`: `IN` and `EXISTS` keywords, the expression forms, INSERT ... SELECT,
   printer and parser, nesting limit; parser tests and the random round trip.

   **As built (step 1):**

   - Keywords `EXISTS` and `IN` (38 keywords in all).
   - AST: `Expr::Subquery(Box<Select>)`, `Expr::Exists(Box<Select>)` and
     `Expr::In { expr, set, negated }` with `InSet::{Subquery(Box<Select>), List(Vec<Expr>)}`.
     `IN` binds like a comparison, so `a IN (1) = b` is a chained-comparison error.
     `Statement::Insert` now has `source: InsertSource::{Values(rows), Select(Box<Select>)}`.
   - The printer writes `(SELECT ...)`, `EXISTS (SELECT ...)` and `x [NOT] IN (...)`,
     bracketing the left side when it binds no tighter than a comparison.
   - `MAX_SUBQUERY_DEPTH` = 16: "subqueries are nested too deeply (at most 16)", at the
     opening bracket. The expression depth and bracket limits are counted across
     subqueries, so a deep subquery cannot get around them.
   - Errors added: "'(' after EXISTS", "SELECT (EXISTS takes a subquery)", "')' after the
     subquery", and INSERT now asks for "'(', VALUES or SELECT" / "VALUES or SELECT".
   - The binder answers "not implemented yet" with the step that brings each form:
     subqueries and IN lists step 3, INSERT ... SELECT step 4. Nothing is read or written.
   - Tests: `rustdb-sql/tests/subquery_syntax.rs` (every form, precedence, printing,
     errors, the limits on a 1 MiB stack), the random round trip now makes subqueries,
     EXISTS, IN and INSERT ... SELECT, and `session.rs` checks the "not implemented yet"
     answers leave the database unchanged.
2. Evaluation context: `eval(row, env)` and operators taking `env`, with no change in
   behaviour (all existing tests pass unchanged). Done on its own so the refactor can
   be reviewed apart from new features.

   **As built (step 2):** `expr::Env` holds the database (`Env::new(db)`), or none
   (`Env::detached()`) for expressions that read no table, such as constant values and
   unit tests. `BoundExpr::eval(row, env)`, `Operator::next(env)` and
   `executor::collect(plan, env)` take it; `execute` makes one per statement. Only
   call sites changed: every existing test passes as before (325 in the workspace).
   The outer-row stack and the subquery results join `Env` in step 4.
3. Binder: outer scopes (§4), subquery shapes and types, where subqueries may appear,
   correlation detection; IN lists bound and evaluated end to end.

   **As built (step 3):**

   - `BoundExpr` gains `InList { expr, list, negated }`, `Outer { level, column }` and
     `Subquery(BoundSubquery { id, kind, select, correlated })`, with `SubqueryKind::
     {Scalar, Exists, In { expr, negated }}`. Plans print them as `(#0 IN (1, 2))`,
     `outer #0` (`outer(2) #0` two queries out), `$1`, `(EXISTS $1)`, `(#0 IN $1)`.
   - Subqueries are numbered `$1`, `$2`, ... in the order written, outermost first.
   - The binder keeps the queries around a subquery as a chain of outer scopes. A
     qualified name whose table is not in the subquery's own FROM is looked up there,
     innermost first; for a group row (select list or HAVING of a grouped query) the
     column must be a GROUP BY column and is read from the group row.
   - Correlation: a subquery that uses a column `k` levels out marks itself and the
     `k - 1` queries between as correlated, so a middle subquery whose own subquery
     reaches past it counts as correlated too.
   - Where: WHERE, HAVING and the select list (also inside subqueries), UPDATE SET and
     WHERE, DELETE WHERE. Refused: "subqueries are not allowed in ON", "... in an
     aggregate's argument", "... in VALUES (INSERT ... SELECT copies rows from a
     query)". An ON inside a subquery may still use outer columns.
   - Shape and types: "a subquery used as a value must select one column, this one
     selects 3", "a subquery after IN must select one column, ...", "IN compares x
     with values of one type, but 'a' is TEXT, not INTEGER".
   - IN lists run (decision D5); list values are evaluated left to right until one
     matches, and not at all for a NULL `x`. Running a subquery answers "not
     implemented yet: running subqueries (Phase 4b part 3, step 4)".
   - The new match arms live in their own functions (`bind_set_expr`, `in_list`) so
     the deepest expressions still bind and evaluate on a 1 MiB stack.
   - Tests: `tests/subquery_binding.rs` (every rule in §4 with its message, levels,
     correlation), `tests/subqueries.rs` (IN lists end to end), and the D5 truth table
     in `expr.rs`.
4. Executor: uncorrelated subqueries run once, correlated per row, IN sets with the
   NULL rules, EXISTS stopping early, the scalar row check, plan Display; UPDATE /
   DELETE with subqueries; INSERT ... SELECT; end-to-end tests.

   **As built (step 4):**

   - `Env` gains the stack of outer rows and, per subquery number, its plan (made by
     `plan_select` on first use) and, for one that is not correlated, its answer.
     `executor::subquery` pushes the row being evaluated, runs the plan, pops it.
   - What a run keeps: a scalar subquery reads at most two rows (the second only to
     report "returned more than one row"); EXISTS reads one; an IN subquery that is
     not correlated reads all its rows into a hash set of keys plus "has a NULL" and
     "empty", looked up once per row; a correlated one runs for that row's `x` and
     stops at a match.
   - A subquery that is not correlated runs at most once per statement, and not at
     all if never needed (`id > 100 AND id IN (...)` over no matching rows). A unit
     test counts the runs, also for a non-correlated subquery inside a correlated one.
   - `BoundStatement::InsertSelect { table, targets, select }`: checked when bound
     (column count, types, NOT NULL columns left out), then every row of the SELECT
     is read before any is written, and the rows go through the same checks as
     INSERT ... VALUES (`another row already has it`, `the INSERT gives it twice`).
     Errors: "the SELECT gives 2 columns, but 3 columns are being filled", "column
     archive.customer is INTEGER, but the SELECT's column name is TEXT".
   - A printed plan lists each subquery after the main plan, numbered, with
     "(runs once)" or "(correlated: runs per row)".
   - Tests: `tests/subqueries.rs` (scalar, IN / NOT IN with every NULL case,
     correlated and not, EXISTS, early stops, nested, HAVING and grouped select
     lists, joins inside subqueries and an ON reading the outer row, UPDATE and
     DELETE that read the table they change, INSERT ... SELECT including from the
     same table and refused rows, and 16 nested correlated subqueries on a 1 MiB
     stack); the run counts in `executor.rs`; plan printing in `planner.rs`. Caching
     a correlated answer, or marking only the innermost query as correlated, each
     make these tests fail (checked by changing the code).
5. Script, model and acceptance tests; specification and docs; owner approval.

   **As built (step 5):**

   - Script test `crates/rustdb-cli/tests/scripts/08_subqueries.sql` and its `.out`,
     read line by line against the data: the §1 examples, the NOT IN surprise next to
     NOT EXISTS, IN lists with NULL, two levels out, HAVING and grouped select lists,
     UPDATE / DELETE reading the tables they change, INSERT ... SELECT from a table
     into itself, and every error with its line.
   - Model test (`tests/model.rs`): a family of eight conditions between `t` and `u`
     (IN and NOT IN over `u`, correlated and not, on INTEGER and TEXT; EXISTS and NOT
     EXISTS; a correlated MAX and COUNT; IN lists with NULLs; IN over `t` itself),
     checked in SELECTs and in `UPDATE t SET c = (condition)` against the model's own
     IN with SQL's NULL rules. 800 steps per seed (was 600) so every case still comes
     up at least 3 times; two new counters show subqueries choose rows and set NULLs.
     Changing the engine's IN to ignore a NULL in the set makes it fail.
   - Acceptance test: a fourth `rustdb` process runs subqueries over the 3,000
     customers and about 5,800 orders (NOT IN over all rows, a correlated NOT EXISTS
     and two correlated scalars over 20 customers, a MAX subquery, IN over a grouped
     subquery), results computed in Rust.
   - The SQL specification has a "Subqueries and IN" section and the INSERT ...
     SELECT grammar; the README lists subqueries.
