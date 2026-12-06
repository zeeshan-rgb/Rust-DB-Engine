# Phase 4b, part 2 — JOIN: Design Note

Status: **approved** by the owner on 2026-12-06: all eight recommendations in §9.
Built in five steps, and part 2 **approved** by the owner on 2026-12-06.

Phase 4b adds SQL in three separately approved parts: (1) GROUP BY and aggregates
(approved 2026-12-06), (2) JOIN, (3) subqueries. This note covers part 2 only. It
keeps the Phase 4 rules: check first, three-valued NULL logic, checked 64-bit
arithmetic, no implicit type conversions, and every page change through the BufferPool
(joins only read pages).

## 1. Goal

```sql
-- Each order with its customer's name; orders without a customer are left out.
SELECT o.id, c.name, o.amount
FROM orders o
JOIN customers c ON c.id = o.customer
WHERE o.amount > 100
ORDER BY o.amount DESC;

-- Every customer, with their order count; customers with no orders show 0.
SELECT c.name, COUNT(o.id) AS orders
FROM customers c
LEFT JOIN orders o ON o.customer = c.id
GROUP BY c.name
ORDER BY orders DESC, c.name;

-- A table joined with itself needs two names.
SELECT e.name, m.name AS manager
FROM staff e
LEFT JOIN staff m ON m.id = e.manager;
```

## 2. What changes, crate by crate

| Crate | Change |
|-------|--------|
| `rustdb-sql` | A `.` token. New keywords `JOIN`, `INNER`, `LEFT`, `OUTER`, `CROSS`, `ON`. Table aliases. `Select.from` becomes a list of joined tables. Column references may be qualified (`c.name`), also in GROUP BY and ORDER BY. `t.*` in the select list (D7). The printer round-trips all of it. |
| `rustdb-execution` | The binder resolves names over several tables (§4). New plan steps `NestedLoopJoin` and `HashJoin` (D6) and their operators. |
| `rustdb-cli` | Nothing new: results print as tables already. |
| `rustdb-catalog`, `rustdb-storage` | Nothing. |

## 3. Syntax

```
SELECT item, ...
FROM table_ref join*
[WHERE expr] [GROUP BY col_ref, ...] [HAVING expr]
[ORDER BY name [ASC|DESC], ...] [LIMIT n]

table_ref := name [[AS] alias]
join      := [INNER] JOIN table_ref ON expr
           | LEFT [OUTER] JOIN table_ref ON expr
           | CROSS JOIN table_ref
item      := * | name.* | expr [AS alias]
col_ref   := name | name.name
```

- The six new keywords become reserved words, so tables and columns can no longer
  have those names. All six are reserved in standard SQL too.
- `.` is a token of its own; `c.name` is a table name, a dot and a column name.
  (`1.5` stays a syntax error: there is no fractional type.)
- Joins read left to right: `a JOIN b ON ... JOIN c ON ...` joins `a` and `b`, then
  joins that result with `c`. No brackets around joins in this part.
- **Not in this part:** `FROM a, b` (D2), `USING (...)` and `NATURAL JOIN` (D3),
  `RIGHT` and `FULL` joins (D1), joins in UPDATE and DELETE (D8).

**As built (step 1):**

- AST: `FromClause { table, joins }`, `TableRef { name, alias }`,
  `Join { kind, table }` with `JoinKind::{Inner(on), Left(on), Cross}`, and
  `ColumnRef { table, column }` in `Expr::Column`, GROUP BY and ORDER BY.
  `SelectItem::TableWildcard` is `t.*`; it may stand next to other items, while a bare
  `*` must still be the whole list. The printer writes `JOIN` (not `INNER JOIN`) and
  `AS` before every alias.
- `MAX_JOIN_TABLES` = 16 is checked by the parser: "too many tables in FROM (at most
  16)".
- Errors added:
  - `FROM a, b`: "tables in FROM cannot be separated by ','; write CROSS JOIN, or
    JOIN ... ON";
  - `CROSS JOIN b ON ...`: "CROSS JOIN takes no ON condition";
  - `t.*` outside the select list;
  - `1.5`: "numbers with a fraction are not supported".
- **Two traps found by the tests, now refused:**
  - `RIGHT`, `FULL` and `NATURAL` are not keywords, so `a RIGHT JOIN b ON ...`
    read as `a AS right JOIN b ON ...`, which is silently an INNER JOIN. When one of
    those words stands where an alias would and JOIN (or OUTER) follows, the parser
    now refuses it by name ("RIGHT JOIN is not supported: put the two tables the other
    way round and use LEFT JOIN"). `JOIN b USING (x)` likewise says USING is not
    supported. The words stay usable as table, column and alias names.
  - With bare aliases, a misspelled keyword after a table (`FROM p WHER id = 1`)
    reads as an alias. A name right after an alias is never valid, so the parser
    reports the misspelled word itself: "unexpected name wher after table p (a
    misspelled keyword?)". The script test `04_errors` shows this message now, at
    the same position as before.
- Phase 4 tests whose expectations the approved syntax changes: `a.b` is now a
  qualified column (was "unexpected character '.'"), `FROM t t2` is now an alias, and
  `join` is no longer usable as a name.
- Until step 2, the binder answers "not implemented yet" for joins, aliases,
  `t.column` and `t.*`. Single-table SQL is unchanged.

## 4. Rules the binder checks (all before any row is read)

1. **Names of tables in FROM.** A table is known by its alias if it has one, else by
   its own name (D4). Once a table has an alias, its own name no longer refers to it
   (`FROM people p` then `people.id` is an error, as in standard SQL). Two tables in
   one FROM may not have the same name: "table people appears twice in FROM: give
   each an alias".
2. **Qualified columns** `t.c`: `t` must be a name from rule 1 and `c` a column of that
   table. Errors: "no table named t in FROM", "table p has no column named c".
3. **Unqualified columns** `c` (D5): allowed when exactly one table in scope has a
   column `c`. When several do, the error names them: "column id is ambiguous: p.id or
   o.id". With one table in FROM everything works as today.
4. **Scope of ON.** An ON condition may use the tables joined so far and the one being
   joined, not tables joined later: in `a JOIN b ON ... JOIN c ON ...` the first ON
   cannot use `c`. ON must be BOOLEAN. Aggregates are not allowed in ON.
5. **`*` and `t.*`** (D7): `*` is every column of every table, in FROM order; `t.*` is
   every column of `t`. With grouping, both are errors (part 1 rule).
6. **Result column names** stay as today: a plain column is named after the column
   (`c.name` is named `name`), any other expression after its SQL text
   (`o.amount * 2`). Two result columns may have the same name (`SELECT c.id, o.id`
   gives two columns named `id`). `ORDER BY id` then means a column (rule 3), and is
   ambiguous; write `ORDER BY o.id` or give a column an alias.
7. **GROUP BY and ORDER BY** accept qualified names (`GROUP BY c.name`,
   `ORDER BY o.amount`). ORDER BY on a select-list alias keeps the part 1 rules: an
   unqualified name that is an alias means the alias.

**As built (step 2):**

- A `Scope` lists the FROM tables with their names (alias or table name) and where
  their columns start in the joined row; every name in a SELECT is resolved through
  it. UPDATE, DELETE and one-table SELECTs use a scope of one table, so their messages
  are unchanged (`table p has no column named nope`), and `UPDATE t SET a = t.a + 1`
  works.
- `BoundSelect.table` became `from: BoundFrom { table, joins }`, each
  `BoundJoin { kind, table, on }`. ON reads the joined row so far.
- Every table in FROM is registered before any ON is bound, so an ON that names a
  later table gets rule 4's message instead of "no table named s".
- Messages, one per rule:
  - "column id is ambiguous: o.id or c.id";
  - "no table in FROM has a column named nope" (several tables) and
    "table c has no column named nope";
  - "no table named customers in FROM (it is called c here)";
  - "table staff appears twice in FROM: give each an alias" and
    "two tables in FROM are called s: give each its own alias";
  - "table s is joined after this ON condition, so the condition cannot use it" and
    "column boss belongs to table s, which is joined after this ON condition";
  - "type error: ON needs a BOOLEAN, but c.name is TEXT";
  - "aggregates are not allowed in ON: COUNT(*)";
  - "SELECT c.* cannot be used with GROUP BY or aggregates: name the columns".
- One-table SELECTs with aliases, `t.c` and `t.*` run already. A SELECT with joins
  binds, then the executor answers "not implemented yet" until step 3 runs it (done).
- Tests: `tests/join_binding.rs` (9 tests, every rule above with its message, and the
  joined-row positions), and a session test for one-table aliases.

**As built (step 3):**

- `Plan::NestedLoopJoin { left, table, kind, on }` (`on` is `None` for CROSS). The
  planner builds the chain left-deep from `BoundFrom`, in the order written, and puts
  the WHERE Filter above it. Display prints `NestedLoopJoin LEFT (#4 = #3)` with the
  left input and `Scan table` one indent deeper.
- The operator reads the right table into memory on its first `next`, before asking
  for the first left row, so no two scans are open at once. It then hands out joined
  rows one at a time (it does not build all pairs first), so LIMIT stops it early.
- Only TRUE in ON keeps a pair; LEFT pads an unmatched left row with one NULL per
  right column. Joined rows carry no row id.
- An error in ON (such as division by zero) stops the query with that error; tables
  are unchanged and later statements run normally.
- Tests: a planner test (three plans: INNER with WHERE, LEFT then CROSS with Sort and
  Limit, grouping over a LEFT join) and `tests/joins.rs` (7 tests on a real file):
  INNER, LEFT, CROSS; NULL keys, no matches, many matches, empty tables on either
  side, ON that is never TRUE; self-join; three tables, with the second ON using all
  three; GROUP BY, HAVING, ORDER BY, LIMIT; WHERE versus ON in a LEFT join; NULL
  padding of a NOT NULL column; `*` naming repeated columns; row order; an error in ON.

**As built (step 4):**

- The planner makes a join step a `HashJoin` when its ON has, at the top level and
  joined only by AND, at least one `column = column` with one column from the left
  side and the other from the joined table (either way round). An equality under OR
  or NOT, between two columns of one side, or with anything other than a bare column
  (`a.x + 0 = b.y`) does not count, and the step stays a NestedLoopJoin. CROSS JOIN is
  always nested loops.
- `BoundJoin` gained `offset` (where the table's columns start in the joined row), so
  the planner can tell which side a column belongs to.
- One operator runs both. It reads the table once; for a hash join it also builds a
  map from key values to the table's rows (in scan order), leaving out rows with a
  NULL key. For each left row a hash join tries only the rows under its key values (a
  NULL in the left key: none); nested loops try every row. The tried rows are then
  tested against the **whole** ON and padded for LEFT exactly as before, so both give
  the same rows in the same order.
- Display: `HashJoin INNER keys #3 = #4 on (#4 = #3)`: the key pairs (left = table),
  then the whole ON.
- **One difference, on purpose:** an error in ON (such as division by zero) can only
  happen for pairs that are tested. A hash join tests fewer pairs, so a query whose
  ON fails for a pair with different keys fails under nested loops but can succeed
  under a hash join. SQL does not fix the order in which conditions are evaluated, and
  other databases behave this way too; queries that do not fail give the same rows.
- Tests: a planner test (which ON conditions give a hash join and which do not, two
  keys, a second join keyed on both earlier tables); in `tests/joins.rs`, the same
  queries run both ways (each `a = b` written once as `a = b`, hashed, and once as
  `NOT (a <> b)`, the same meaning but not hashable) must give the same rows in the
  same order: 13 fixed queries, NULL/case/empty-text keys, and 160 random queries on
  random tables with repeated keys and NULLs (4 seeds). Reversing the hash join's row
  order made all three of these tests fail (checked, then put back).

**As built (step 5):**

- Script test `07_joins.sql` (output read line by line against hand-worked results
  before it was blessed): INNER, LEFT OUTER with NULL padding of a NOT NULL column, ON
  versus WHERE, CROSS, self-join, `*` with repeated names, three tables with `c.*`,
  unqualified names, grouping over a LEFT join, HAVING/ORDER BY/LIMIT, a TEXT key, and
  ten errors.
- The script found a parser gap from step 1: `orders o RIGHT JOIN customers c` (an
  alias, then RIGHT) said "unexpected name o after table orders (a misspelled
  keyword?)" instead of refusing RIGHT JOIN. Fixed: after the optional alias, the next
  word is checked for RIGHT/FULL/NATURAL JOIN and USING `(`; four parser cases added
  (alias without AS, with AS, USING after an alias, NATURAL).
- Model test: a second table `u (id, k, v)` that the model keeps too (inserts and
  deletes), and a random `t [LEFT] JOIN u ON ...` with a random WHERE, LIMIT and
  restarts, checked against the model's own nested loops with three-valued ON. Six ON
  forms: four run as hash joins (one key, two keys, key plus a condition on either
  side), two as nested loops (`<`, OR). Every seed must reach joins with rows and LEFT
  joins with padded rows. Making the hash join skip the rest of ON made it fail
  (checked, then put back).
- Acceptance: a third `rustdb` process runs three joins over the CLI data (3,000
  customers × about 5,800 orders: per-city LEFT JOIN with GROUP BY, an INNER join with
  WHERE and ORDER BY, customers without orders), with results computed in Rust. The
  whole test took 20.5 s, as before, so the hash joins add little.
- SQL specification: grammar, a Joins section, ON's type rule; README status.

## 5. Values

- **The joined row** is the rows of all tables side by side, in FROM order:
  `orders o JOIN customers c` gives `[o's columns..., c's columns...]`. Everything after
  FROM (WHERE, GROUP BY, the select list...) binds against it, so the rest of the
  engine works unchanged.
- **INNER JOIN** keeps a pair of rows when ON is TRUE (not FALSE, not NULL).
- **LEFT JOIN** keeps every left row. A left row that no right row matches is kept
  once, with NULL in all of the right table's columns, even NOT NULL ones.
- **CROSS JOIN** pairs every left row with every right row.
- **NULL never matches in ON**: `a.x = b.y` is NULL when either side is NULL, so the
  pair is not kept (and a LEFT JOIN pads the left row instead).
- **WHERE runs after the join.** So `LEFT JOIN orders o ON ... WHERE o.amount > 5`
  drops the padded rows (their `o.amount` is NULL); a condition in ON does not. This is
  standard SQL and the most common LEFT JOIN surprise, so the spec shows both.
- **Row order** without ORDER BY stays unspecified. As built, joins give left rows in
  scan order and, for each, its matches in right-table scan order.

## 6. Plan and execution

```text
Project ← Limit ← Sort ← Filter(HAVING) ← Aggregate ← Filter(WHERE) ← Join ← ... ← Scan
```

A join step has two inputs: everything joined so far (left) and one table (right).
The plan is left-deep, in the order written. Join order is never changed and WHERE is
never moved below a join in this part: choosing those is the job of the cost-based
optimizer (Phase 8).

- **NestedLoopJoin** (all kinds): reads the right table once into memory, then for
  each left row tests every right row against ON. Memory grows with the right table;
  time grows with left rows × right rows.
- **HashJoin** (D6 (b)): used when ON contains, joined by AND, at least one equality
  between a column of the left side and a column of the right table
  (`o.customer = c.id`). It reads the right table into a hash map keyed by those right
  columns, skipping rows with a NULL key (they can never match), then for each left
  row looks up its key and tests only those right rows against the rest of ON. Same
  results as NestedLoopJoin, in the same order; time grows with left + right rows.
  Keys use the same SQL-text map key as the primary key check and part 1 grouping, so
  `1` never meets `'1'` (the binder has already refused comparing different types).
- **Rows carry no row id** after a join (`None`, as for group rows in part 1), so a
  joined row can never reach UPDATE or DELETE.
- **`Display`** shows the step and its inputs, for example:

  ```text
  Project #4, #1
    HashJoin INNER (#2 = #3)
      Scan orders
      Scan customers
  ```

  Columns are positions in the joined row, as everywhere else in plans.

## 7. Limits

- A SELECT may join at most **16 tables** (a FROM with more is an error before any
  row is read). This is a guard against runaway plans, not a storage limit.
- Each join holds its right table in memory. Without indexes (Phase 5) and spilling to
  disk (not planned yet), a join with a right table larger than memory cannot run.
  RustDB tables today are small, so this is noted, not solved, here.

## 8. Tests (planned)

- **Parser:** joins of every kind, aliases with and without AS, qualified names in
  every clause, `t.*`, errors with positions, round trips; the random round-trip test
  grows joins.
- **Binder:** every rule in §4 with its message.
- **Executor:**
  - INNER, LEFT and CROSS joins with NULL keys, no matches, many matches, empty
    tables on either side;
  - self-join; three-table joins; joins with GROUP BY, HAVING, ORDER BY, LIMIT;
  - WHERE versus ON in LEFT JOIN (§5);
  - HashJoin and NestedLoopJoin give the same rows in the same order (the same query
    run both ways).
- **Script test** `07_joins.sql`, read and checked by hand like the earlier scripts.
- **Model test:** two tables; random INNER/LEFT joins with random ON and WHERE,
  compared with the model's own nested loops, with restarts.
- **Acceptance:** join queries over the CLI acceptance data (customers and orders),
  with results computed in Rust.

## 9. Decisions (approved 2026-12-06: all eight, as recommended)

| # | Decision | Options | Recommendation |
|---|----------|---------|----------------|
| D1 | Which joins | (a) **INNER (also bare JOIN), LEFT [OUTER], CROSS**. (b) INNER only. (c) (a) plus RIGHT and FULL | **(a)**: RIGHT is LEFT with the tables swapped; FULL can come later |
| D2 | `FROM a, b` | (a) **not supported**: write CROSS JOIN, or JOIN ... ON. A forgotten condition in a comma list silently multiplies rows. (b) supported, as CROSS JOIN | **(a)** |
| D3 | Join conditions | (a) **ON only**. (b) also `USING (col)`. (c) also NATURAL JOIN (joins on all same-named columns, which breaks silently when a column is added) | **(a)**: USING can come later |
| D4 | Aliases | (a) **`name [AS] alias`; an alias replaces the table's own name** in that SELECT (standard SQL). (b) both the alias and the table name work | **(a)** |
| D5 | Unqualified column names | (a) **allowed when exactly one table has the column**; else an error naming the candidates. (b) every column must be qualified once there is a join | **(a)** |
| D6 | Join algorithm | (a) nested loops only. (b) **nested loops, plus an in-memory hash join when ON has a column = column equality** | **(b)**: without indexes, nested loops on the acceptance data (6,000 × 3,000) means 18 million ON tests; a hash join needs about 9,000 steps |
| D7 | `t.*` | (a) **supported**, next to `*`. (b) `*` only | **(a)**: small, and `SELECT o.*, c.name` is a common need |
| D8 | Joins in UPDATE and DELETE | (a) **not in this part**: they keep one table. (b) `UPDATE ... FROM` / `DELETE ... USING` now | **(a)**: subqueries (part 3) cover most of these needs |

Left for later: RIGHT and FULL joins (D1), comma lists (D2), USING and NATURAL (D3),
joins in UPDATE and DELETE (D8), join reordering and WHERE pushdown (Phase 8), index
joins (after Phase 5).

## 10. Build order

Each step is tested, pushed and CI-checked before the next, as in part 1:

1. `rustdb-sql`: `.` token, the six keywords, aliases, joins and qualified names in
   the AST, printer and parser; parser tests and the random round trip.
2. Binder: the scope of FROM, name resolution (§4), ON checks, `*` and `t.*`,
   qualified GROUP BY and ORDER BY.
3. Planner and executor: NestedLoopJoin for INNER, LEFT and CROSS, plan Display,
   end-to-end tests. All joins work after this step.
4. HashJoin (D6): the planner picks it for equality conditions; tests that both
   algorithms give the same rows in the same order.
5. Script, model and acceptance tests; specification and docs; owner approval.
