# Phase 4b, part 1 — GROUP BY and Aggregates: Design Note

Status: **approved** by the owner on 2026-12-06: all eight recommendations in §9,
option (a) each. Built in four steps, and part 1 **approved** by the owner on
2026-12-06.

Phase 4b adds SQL in three separately approved parts: (1) GROUP BY and aggregates,
(2) JOIN, (3) subqueries. This note covers part 1 only. It builds on Phase 4
([../phase4/SQL_ENGINE_DESIGN.md](../phase4/SQL_ENGINE_DESIGN.md)) and keeps its rules:
check first, three-valued NULL logic, checked 64-bit arithmetic, no implicit type
conversions, every page change through the BufferPool.

## 1. Goal

```sql
-- One row per city: how many people, their total and largest age.
SELECT city, COUNT(*) AS people, SUM(age) AS total, MAX(age) AS oldest
FROM people
WHERE active
GROUP BY city
HAVING COUNT(*) > 1
ORDER BY people DESC, city;

-- No GROUP BY: the whole table is one group, so this gives exactly one row.
SELECT COUNT(*), MIN(name), MAX(name) FROM people;
```

## 2. What changes, crate by crate

| Crate | Change |
|-------|--------|
| `rustdb-sql` | New keywords `GROUP`, `HAVING`. Function-call syntax `name(expr)` and `COUNT(*)`. `Select` gains `group_by` and `having`. The printer round-trips them. |
| `rustdb-execution` | The binder checks the grouping rules (§4) and binds expressions against the *group row* (§6). A new `Aggregate` plan step and operator. A HAVING filter after it. |
| `rustdb-cli` | Nothing new: results print as tables already. |
| `rustdb-catalog`, `rustdb-storage` | Nothing. |

## 3. Syntax

```
SELECT * | expr [AS alias], ...
FROM name
[WHERE expr]
[GROUP BY col, ...]
[HAVING expr]
[ORDER BY name [ASC|DESC], ...]
[LIMIT n]

aggregate := COUNT(*) | COUNT(expr) | SUM(expr) | MIN(expr) | MAX(expr)
```

- `GROUP` and `HAVING` become reserved words, so tables or columns can no longer
  have those names. Both are reserved in standard SQL as well.
- **Function names are not reserved** (decision D3): `count(` is a call, while a
  column named `count` still works. Names are case-insensitive. An unknown name gives
  "unknown function foo".
- Calls parse anywhere an expression can appear. Where they're *allowed* is the
  binder's job (§4), so the error can say why.

## 4. Rules the binder checks (all before any row is read)

1. **Where aggregates may appear:** only in the select list, HAVING and (through an
   alias) ORDER BY.
   - In WHERE: error, "aggregates are not allowed in WHERE (use HAVING)".
   - In GROUP BY, VALUES, UPDATE SET or DELETE: error.
   - An aggregate inside another (`SUM(COUNT(*))`): error.
2. **A grouped query is one with GROUP BY or any aggregate.** Every column it uses
   outside an aggregate must be a GROUP BY column (decision D7), so
   `SELECT name, COUNT(*) FROM t GROUP BY city` is an error:
   "name must be in GROUP BY or inside an aggregate". GROUP BY columns and aggregates
   may be used inside expressions: `SELECT age + 1, COUNT(*) * 2 ... GROUP BY age`.
3. **`SELECT *` with grouping:** error.
4. **HAVING without grouping:** error. HAVING must be BOOLEAN, like WHERE.
5. **GROUP BY** names table columns (decision D6), each at most once.
6. **Types:**

   | Aggregate | Argument | Result | Notes |
   |-----------|----------|--------|-------|
   | `COUNT(*)` | — | INTEGER | rows in the group |
   | `COUNT(x)` | any | INTEGER | rows where `x` is not NULL |
   | `SUM(x)` | INTEGER | INTEGER | NULL values skipped; overflow is an error (D2) |
   | `MIN(x)`, `MAX(x)` | any | type of `x` | NULL values skipped; same order as ORDER BY (TEXT byte-wise, FALSE < TRUE) |

   `SUM('a')` is a type error, raised by the binder.

## 5. Values

- **NULL handling (standard SQL):**
  - NULLs are skipped by every aggregate except `COUNT(*)`.
  - Over a group with no non-NULL values, SUM, MIN and MAX give NULL and COUNT gives
    0.
- **NULL keys:** GROUP BY puts all NULL keys in one group, even though `NULL = NULL`
  is not TRUE.
- **No GROUP BY:** the whole table (after WHERE) is one group, so the result always
  has exactly one row, even on an empty table (`COUNT(*)` = 0, SUM = NULL).
- **With GROUP BY:** an empty table gives zero rows.
- **SUM overflow** is an error, as for `+`: "integer overflow in SUM(x)". It is
  never a silent wrap.
- **HAVING** keeps a group only when it is TRUE, as WHERE does.

## 6. Plan and execution

```text
Project ← Limit ← Sort ← Filter(HAVING) ← Aggregate ← Filter(WHERE) ← Scan
```

- **Aggregate** reads all its input rows and outputs one *group row* per group. The
  group row holds the GROUP BY values, then one value per distinct aggregate call.
  Everything above it (HAVING, ORDER BY, select list) is bound against that row.
  - Example: `GROUP BY city` with `COUNT(*)` and `SUM(age)` gives
    `[city, count, sum]`. `SUM(age) * 2` in the select list binds to `#2 * 2`.
  - The same call written twice is computed once.
- **Algorithm** (decision D5): hash aggregation. One pass, keeping a map from group
  key to the running counts and sums.
  - Memory grows with the number of groups, not rows.
  - Groups come out in the order they were first seen. That order is not promised
    to users: without ORDER BY, row order is unspecified, as everywhere else.
- **Operator tuples carry a row id** today, because UPDATE and DELETE need it. A group
  row has no row id. The tuple type becomes `(Option<RowId>, Row)`, an internal
  change only.
- **`Display`** shows the new step, e.g. `Aggregate group #3; COUNT(*), SUM(#2)`.

**As built (step 3):**

- `Plan::Aggregate { keys, aggregates }`; HAVING is an ordinary Filter step above it.
  Without GROUP BY the step prints as `Aggregate COUNT(*), SUM(#2)`.
- The operator reads its whole input on the first request, keeps one running value
  per aggregate per group, and finds a group by its key values printed as SQL (so
  all NULL keys meet in one group, and `'1'` never meets `1`).
- Each aggregate keeps the call's SQL text as first written, for messages:
  "integer overflow in SUM(n)". The same call written in another case
  (`count(*)`, `COUNT(*)`) is still computed once.
- UPDATE and DELETE collect rows through a helper that requires a row id; a group
  row reaching them would be an internal error, not a panic.
- Tests: planner printouts, and session tests for NULL groups and NULL skipping,
  empty input with and without GROUP BY (and HAVING over the one row), HAVING,
  ORDER BY aliases of aggregates, LIMIT over groups, MIN/MAX on TEXT and BOOLEAN,
  SUM overflow, and errors inside an aggregate's argument.

## 7. ORDER BY in grouped queries

Today ORDER BY may name only a table column. With grouping, the useful sort keys are
usually aggregates (`ORDER BY people DESC`). Decision D4 lets ORDER BY name a
select-list alias.

- In a grouped query, ORDER BY may name a GROUP BY column or an alias from the select
  list (aliases may stand for aggregates).
- If a name is both an alias and a table column, the alias wins, as in standard SQL,
  PostgreSQL and SQLite.
- With D4 (a), this applies to all SELECTs. It changes one existing case: in
  `SELECT -a AS a FROM t ORDER BY a`, the sort now uses `-a`, not the column `a`. No
  existing test or script uses an alias that shadows a column.

**As built (step 2):**

- `BoundSelect` has `grouping: Option<Grouping { keys, aggregates, having }>`.
- `SortKey` holds an expression instead of a column position. The Sort operator
  computes each row's keys once, and the plan printout is unchanged for plain
  columns (`Sort #2 DESC, #0`).
- A sort key is computed for every row, so an error in one (say, a division by zero
  in an aliased expression) is reported even when LIMIT would not have shown that
  row.
- The binder checks every rule in §4 with its own message:
  - "aggregates are not allowed in WHERE (use HAVING to filter groups): COUNT(*)";
  - "column name must be in GROUP BY or inside an aggregate";
  - "AVG is not supported yet: ...";
  - "unknown function LOWER";
  - "ORDER BY x is ambiguous: ...".
- The script test `04_errors.sql` line 21 now tests an ambiguous alias, since
  `ORDER BY` an alias is no longer an error.
- Grouped SELECTs bound but answered "not implemented yet" until step 3 (done).

## 8. Tests

- **Parser:** calls, `COUNT(*)`, GROUP BY, HAVING; errors with positions; round
  trips; random expressions with calls.
- **Binder:** every rule in §4, with its message.
- **Executor:**
  - NULL groups, NULL skipping, empty table with and without GROUP BY;
  - SUM overflow;
  - HAVING; ORDER BY aliases; LIMIT over groups.
- **Script test** `06_group_by.sql`, read and checked by hand like the Phase 4
  scripts.
- **Model test:** random `GROUP BY` / aggregate / HAVING queries against an
  independent in-memory computation, with restarts.
- **Acceptance:** grouped queries over the 9,000-row CLI acceptance data, with results
  computed in Rust.

**As built (step 4):**

- `06_group_by.sql`: 7 sales rows with NULL regions, NULL quantities and NULL
  booleans; every rule of §5, GROUP BY on TEXT, two columns and BOOLEAN, HAVING
  dropping a NULL sum, ORDER BY an alias with LIMIT, five binder/parser errors and SUM
  overflow. Every output line was worked out by hand before blessing, and all matched.
- Model test: one statement in ten is a grouped SELECT: random WHERE, GROUP BY none /
  `a` / `b` / `c` / `b, c`, all seven aggregates (`COUNT(*)`, `COUNT(a)`,
  `SUM(a)`, `MIN(a)`, `MAX(a)`, `MIN(b)`, `MAX(c)`), sometimes HAVING
  (`COUNT(*) > k` or `SUM(a) < k`) and LIMIT, compared with the model's own
  grouping. Each seed must produce at least three results with two or more groups.
- Acceptance: the second process runs three grouped queries (per city; per customer
  with HAVING, ORDER BY an alias, LIMIT; whole-table totals) over the data left after
  run 1 (3,000 customers, about 5,800 orders).

## 9. Decisions (approved 2026-12-06: all eight, option (a))

| # | Decision | Options | Recommendation |
|---|----------|---------|----------------|
| D1 | Which aggregates | (a) **COUNT(\*), COUNT(x), SUM, MIN, MAX** now. AVG waits for a decimal type, since the only number type is INTEGER and an average of 1 and 2 is 1.5. (b) also AVG, rounded toward zero, which looks wrong (`AVG` of 1, 2 = 1). (c) also AVG returning TEXT like `'1.5'` | **(a)** |
| D2 | SUM overflow | (a) **error**, like `+` and `*` (Phase 4 rule: never wrap silently). (b) wrap. (c) saturate | **(a)** |
| D3 | Function names | (a) **not reserved**: `name(` is a call, so columns named `count`, `sum`, `min`, `max` keep working. (b) reserve COUNT/SUM/MIN/MAX as keywords | **(a)** |
| D4 | ORDER BY with grouping | (a) **ORDER BY may name a select-list alias** in every SELECT, with the alias winning over a table column of the same name (standard SQL). (b) aliases only in grouped queries. (c) full expressions (`ORDER BY COUNT(*) DESC`), a bigger parser and binder change | **(a)**: one consistent rule; (c) can come later |
| D5 | Grouping algorithm | (a) **hash aggregation**: one pass, memory ∝ groups. (b) sort by the group keys, then stream the groups: memory ∝ rows | **(a)** |
| D6 | What GROUP BY accepts | (a) **column names** only, like ORDER BY. (b) expressions (`GROUP BY age / 10`) | **(a)**: (b) can come later |
| D7 | Columns outside GROUP BY | (a) **error** unless inside an aggregate (standard SQL, PostgreSQL). (b) allowed, value taken from some row of the group (SQLite, old MySQL): unpredictable results | **(a)** |
| D8 | HAVING in this part | (a) **yes**: small, a filter after Aggregate. (b) later | **(a)** |

Left for later parts: `COUNT(DISTINCT x)`, `DISTINCT`, AVG (D1), GROUP BY and
ORDER BY on expressions (D4, D6).

## 10. Build order

Each step is tested, pushed and CI-checked before the next, as in Phase 4:

1. `rustdb-sql`: GROUP, HAVING, function-call syntax, AST, printer, parser tests.
2. Binder: grouping rules, group-row binding, ORDER BY aliases (D4).
3. Executor: Aggregate operator (D5), HAVING, tuple row ids optional, plan Display.
4. Script, model and acceptance tests; specification and docs (done); owner approval.
