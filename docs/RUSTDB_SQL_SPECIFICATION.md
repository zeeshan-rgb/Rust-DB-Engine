# RustDB SQL Specification (v0.1 subset)

Status: **approved** (2026-12-06) with the Phase 4 design
([phase4/SQL_ENGINE_DESIGN.md](phase4/SQL_ENGINE_DESIGN.md)). GROUP BY and aggregates
follow the Phase 4b design ([phase4b/GROUP_BY_DESIGN.md](phase4b/GROUP_BY_DESIGN.md)),
whose decisions were approved 2026-12-06. Joins follow the Phase 4b part 2 design
([phase4b/JOIN_DESIGN.md](phase4b/JOIN_DESIGN.md)), decisions approved 2026-12-06;
the built part was approved 2026-12-06. Subqueries and IN follow the Phase 4b part 3
design ([phase4b/SUBQUERY_DESIGN.md](phase4b/SUBQUERY_DESIGN.md)), decisions approved
2026-12-06; the built part was approved 2026-12-06. Indexes and EXPLAIN follow the
Phase 5 design ([phase5/INDEX_DESIGN.md](phase5/INDEX_DESIGN.md)), decisions approved
2026-12-06; Phase 5 was approved 2026-12-22. ANALYZE, EXPLAIN ANALYZE and the choice of
plans follow the Phase 8 design ([phase8/OPTIMIZER_DESIGN.md](phase8/OPTIMIZER_DESIGN.md)),
decisions approved 2026-12-23. Users and rights follow the Phase 10 design
([phase10/SECURITY_DESIGN.md](phase10/SECURITY_DESIGN.md)), approved 2026-12-26. Types, functions,
search, views and triggers follow the Phase 13 design
([phase13/ADVANCED_DESIGN.md](phase13/ADVANCED_DESIGN.md)).

## Lexical rules

- Keywords are case-insensitive. Identifiers are case-insensitive and stored lowercase.
  An identifier is letters, digits and `_`, not starting with a digit, 1 to 63 bytes.
  Quoted identifiers are not supported yet.
- Strings use single quotes; `''` is an escaped quote. Any UTF-8 is allowed.
- Integer literals are decimal digits; `-9223372036854775808` is accepted. A literal with a
  point or an exponent is a REAL: `1.5`, `2e-3`.
- Statements end with `;` (optional after the last one). Comments start with `--`.

## Types

`INTEGER` (64-bit signed), `TEXT` (UTF-8), `BOOLEAN` (`TRUE`, `FALSE`), and `NULL`. Since
Phase 13 also:

- `REAL`: a 64-bit floating-point number. Never NaN or infinite: too large a result is an
  error.
- `JSON`: a JSON value, checked when stored. Kept without blanks, names in order.
- `VECTOR(n)`: n numbers of 32 bits, n from 1 to 1000, written as the text `'[1, 2.5]'`.

Three conversions happen by themselves: INTEGER to REAL, and TEXT to JSON or VECTOR where one
of them is needed. For all others there is `CAST`: `'5' = 5` is a type error. JSON and VECTOR
values cannot be compared, sorted, grouped or indexed.

## Statements

    CREATE DATABASE name;
    CREATE TABLE name (col type [NOT NULL] [PRIMARY KEY], ...);
    DROP TABLE name;
    INSERT INTO name [(col, ...)] VALUES (expr, ...), ...;
    INSERT INTO name [(col, ...)] SELECT ...;
    SELECT * | t.* | expr [AS alias], ... FROM from [WHERE expr]
        [GROUP BY col, ...] [HAVING expr]
        [ORDER BY col [ASC|DESC], ...] [LIMIT n];

    from:   table [join ...]
    table:  name [[AS] alias]
    join:   [INNER] JOIN table ON expr
          | LEFT [OUTER] JOIN table ON expr
          | CROSS JOIN table
    col:    name | t.name
    UPDATE name SET col = expr, ... [WHERE expr];
    DELETE FROM name [WHERE expr];
    CREATE [UNIQUE] INDEX name ON table (col, ...);
    CREATE FULLTEXT INDEX name ON table (col);
    DROP INDEX name;
    REINDEX table;
    CREATE VIEW name AS SELECT ...;
    CREATE TRIGGER name AFTER INSERT | UPDATE | DELETE ON table [WHEN expr] DO action;
        action: INSERT ... | UPDATE ... | DELETE ... | RAISE 'message'
    CREATE FUNCTION name ([param type, ...]) RETURNS type AS expr;
    DROP VIEW name;   DROP TRIGGER name;   DROP FUNCTION name;
    EXPLAIN statement;
    BEGIN [TRANSACTION];   START TRANSACTION;
    COMMIT [TRANSACTION];  END;
    ROLLBACK [TRANSACTION];

- INSERT: unlisted columns get NULL. VALUES expressions cannot refer to columns and
  cannot hold subqueries. INSERT ... SELECT takes one selected column per column
  filled, of the column's type; it reads every row of the SELECT before writing any
  (so `INSERT INTO t SELECT ... FROM t` copies each row once), and its rows are
  checked like VALUES rows: a refused row changes nothing.
- SELECT list: `*`, or expressions with an optional `AS alias`. Without an alias, a column
  is named after itself and any other expression after its SQL text.
- ORDER BY may name any column of the table, including one not selected, or an `AS`
  alias from the select list (Phase 4b). If a name is both, the alias wins, as in
  standard SQL; a qualified name (`t.x`) is always a column. NULL sorts first in ASC
  and last in DESC. Rows with equal keys come in no fixed order, and with LIMIT any of
  them may be the ones kept (Phase 8); add a unique column to ORDER BY to fix it.
- LIMIT takes an integer literal ≥ 0.
- UPDATE expressions see the row's values before the update.

## Indexes

- `CREATE [UNIQUE] INDEX name ON table (col, ...)` indexes 1 to 16 columns, each once,
  in the order given. Index names follow the table-name rules and are unique among
  indexes (an index may share a table's name). The index is built from the table's
  rows; a UNIQUE index over rows that already share a key is refused and leaves
  nothing behind.
- A table with a PRIMARY KEY has a unique index `<table>_pkey`, made and dropped with
  the table. `DROP INDEX` refuses it, and CREATE TABLE is refused if another index
  already has that name.
- `DROP INDEX name` drops an index; `DROP TABLE` drops the table's indexes too.
- `REINDEX table` builds every index of the table again from its rows (the repair
  `rustdb check` asks for when an index and its table disagree).
- **UNIQUE:** a second row with the same key is refused. A key with a NULL in any of
  its columns never clashes, so many rows may have one.
- **Key size:** a row's key in an index is at most 990 bytes encoded. A TEXT value
  takes its length + 3 bytes (`\0` bytes count twice), INTEGER and REAL 9, BOOLEAN 2, NULL 1.
  A row with a longer key is refused (so a TEXT PRIMARY KEY holds at most 987 bytes).
- INSERT and UPDATE check unique keys through the indexes.
- **When a query can use one:** if WHERE has, joined by AND, conditions `column =
  value` on the index's first columns, then perhaps `<`, `<=`, `>`, `>=` or `IN (list)`
  on the next column. The value may be any expression that does not depend on the
  table's row: a literal, `2 * 3`, a column of the outer query, a subquery that is not
  correlated. Conditions under OR or NOT, `<>`, `IN (SELECT ...)` and IS NULL do not
  count. An index can also find the matches of a join (`ON o.customer = c.id`), give
  the rows in ORDER BY's order, and give MIN and MAX of a whole table from its ends.
- **When it does:** see "Choosing a plan" below. EXPLAIN shows the choice.
- **An index changes speed, never which rows match:** the whole WHERE is still tested
  on every row the index finds. Two things that SQL leaves open can differ. Without
  ORDER BY, rows come in index order (so LIMIT without ORDER BY may keep other rows).
  And an error in a condition, such as division by zero, is raised only for rows that
  are read.
- `UNIQUE`, `INDEX`, `REINDEX`, `ANALYZE` and `EXPLAIN` are not reserved words: they are
  recognised only in these statements, so they can still name tables and columns.

## EXPLAIN

`EXPLAIN` before a SELECT, INSERT, UPDATE or DELETE shows its plan, one step per line,
each step indented under the step it feeds; the statement is checked as usual but not
run. Columns show as `#position`; subqueries as `$n`, with their plans after the main
plan. INSERT, UPDATE and DELETE show a first line naming the table, with the plan of
the rows they read under it:

    EXPLAIN DELETE FROM people WHERE id IN (SELECT id FROM people WHERE team = 2);
    Delete people
      Filter (#0 IN $1)
        Scan people
      $1 (runs once)
        Project #0
          Filter (#2 = 2)
            Scan people

A table read through an index shows as `IndexScan`, with the part of the index read:

    EXPLAIN SELECT id FROM orders WHERE customer = 7 AND amount >= 100;
    Project #0
      Filter ((#1 = 7) AND (#2 >= 100))
        IndexScan orders using orders_customer (#1 = 7, #2 >= 100)

When the tables have statistics (see below), each step also shows the rows and the
cost the planner expects; the cost includes the steps under it, but no subqueries. Its
unit is the time a table scan needs for one row:

    Project #0, #1, #2  (rows 4, cost 7)
      Filter (#2 > 0)   (rows 4, cost 6)
        Scan orders     (rows 5, cost 5)

`EXPLAIN ANALYZE SELECT ...` runs the query, and shows for each step the rows it really
gave, the time it took with the steps under it, and how often it ran, if not once;
then the number of result rows. It is for SELECT only, so looking at a plan never
changes data.

    Project #0, #1, #2  (rows 4, cost 7) (actual rows 4, 0.05 ms)

The plan text is for people, not programs, and may change.

## Choosing a plan

- `ANALYZE` counts the rows of every table, and `ANALYZE table` those of one: how many
  there are, how many different values and NULLs each column has and how its values are
  spread, and how scattered an index's rows are. It reads the tables once and keeps
  the result in the database file. It never runs by itself: run it after loading data,
  and again when a table has changed a lot. It is not a reserved word.
- **With statistics** for every table in FROM, the planner estimates the cost of each
  way to run the query and takes the cheapest: a table scan or an index, which join
  method, in which order INNER and CROSS joins run, whether ORDER BY reads an index or
  sorts. A LEFT JOIN stays where it is written.
- **Without,** it follows fixed rules. One table is read through an index whenever one
  fits: a unique index with every column given, then the most `=` columns, then an IN
  list of up to 100 values, then a range, then the first by name. Joins run in the
  order written, and use an index only when the left side is at most one row. ORDER BY
  reads an index only for one table without WHERE and with LIMIT 100 or less.
- **A plan changes speed, never which rows match.** What SQL leaves open can differ:
  the order of rows without ORDER BY and among equal keys, and so also which rows a
  LIMIT keeps. Old statistics can make a query slower, not wrong.
- **Conditions that can fail come last.** Of the conditions joined by AND in WHERE, and
  in ON, those that cannot fail are tested first, whatever the order written: columns
  and literals with comparisons, IS NULL, IN lists, AND, OR and NOT. Then come those
  with arithmetic or subqueries, in the order written. Testing stops at the first that
  is not TRUE. So `10 / a = 2 AND a <> 0` does not divide by zero.

## GROUP BY and aggregates

Aggregates: `COUNT(*)`, `COUNT(x)`, `SUM(x)`, `AVG(x)`, `MIN(x)`, `MAX(x)`. `SUM` takes
INTEGER or REAL and returns the same; `AVG` takes either and returns REAL; `MIN` and `MAX`
take any type that has an order and return it; `COUNT` returns INTEGER.
Function names are not reserved words.

- **Grouping:** GROUP BY takes column names only. Rows with equal values in them form a
  group; all NULLs in a GROUP BY column count as equal. Each group gives one row.
- **No GROUP BY, but an aggregate** (in the select list or HAVING): the whole table
  (after WHERE) is one group, so the result has exactly one row, even when no row
  matches. With GROUP BY, no matching rows means no groups and no result rows.
- **What may be selected:** in a grouped SELECT, every column outside an aggregate must
  be a GROUP BY column. `*` is not allowed. An aggregate's argument cannot hold another
  aggregate.
- **Order of work:** WHERE filters rows, then rows are grouped, then HAVING filters
  groups, then ORDER BY and LIMIT. So aggregates are not allowed in WHERE (use HAVING);
  HAVING keeps a group only when it is TRUE, and needs GROUP BY or an aggregate. In a
  grouped SELECT, ORDER BY may name a GROUP BY column or a select-list alias (which may
  stand for an aggregate).
- **NULLs:** every aggregate except `COUNT(*)` skips NULL values. Over no values,
  `SUM`, `AVG`, `MIN` and `MAX` give NULL, and `COUNT` gives 0.
- **Overflow:** a `SUM` past the INTEGER range is an error ("integer overflow in
  SUM(x)"), never a silent wrap.
- **Order of groups:** without ORDER BY the order of result rows is unspecified, as for
  any SELECT.

## Joins

    SELECT o.id, c.name FROM orders o LEFT JOIN customers c ON c.id = o.customer;

- **Kinds:** `JOIN` (or `INNER JOIN`) keeps each pair of rows for which ON is TRUE (not
  FALSE, not NULL). `LEFT [OUTER] JOIN` also keeps, once, every left row that no right
  row matches, with NULL in all of the right table's columns (even NOT NULL ones).
  `CROSS JOIN` pairs every row with every row and takes no ON. Joins run left to
  right: each joins everything before it with one more table. At most 16 tables.
- **Not supported:** `FROM a, b` (write `CROSS JOIN`, or `JOIN ... ON`), RIGHT and FULL
  joins (for RIGHT, swap the tables and use LEFT), NATURAL joins and `USING (...)`.
  Each is refused with a message saying so. UPDATE and DELETE take one table.
- **Names:** an alias replaces the table's name in that SELECT (`FROM orders o` is then
  `o`, not `orders`). Two tables in one FROM need different names: a table joined with
  itself needs an alias. A column may be written `t.name`; without a table it must
  belong to exactly one table in FROM, else it is ambiguous. `t.*` selects one table's
  columns; `*` selects every table's, in FROM order, so names can repeat.
- **ON** must be BOOLEAN, cannot hold aggregates, and can use the tables joined so far
  and the one it joins, not later ones.
- **WHERE runs after the joins.** So with `LEFT JOIN orders o ON ... WHERE o.amount >
  25` the rows padded with NULL are dropped (`NULL > 25` is not TRUE); the same
  condition in ON only chooses which orders match, and keeps every left row.
- **Order:** without ORDER BY the order of result rows is unspecified, as for any
  SELECT.
- **How it runs:** when ON has, joined by AND, a `column = column` with one column from
  each side, matching rows are found through an index of the joined table, or by
  reading that table into a hash table in memory; otherwise every pair is tested. WHERE
  and ON conditions on one table are also tested while it is read, if they cannot fail
  and no LEFT JOIN forbids it. All ways give the same rows ("Choosing a plan" above).

## Subqueries and IN

    SELECT name FROM customers WHERE id IN (SELECT customer FROM orders);
    SELECT c.name FROM customers c
    WHERE NOT EXISTS (SELECT 1 FROM orders o WHERE o.customer = c.id);
    SELECT id FROM orders WHERE amount > (SELECT MAX(amount) FROM orders WHERE customer = 2);
    SELECT name FROM customers WHERE city IN ('oslo', 'lima');

- **Forms:** `(SELECT ...)` used as a value; `EXISTS (SELECT ...)`; `x [NOT] IN
  (SELECT ...)`; `x [NOT] IN (v, ...)`. A subquery is a full SELECT (joins, WHERE,
  GROUP BY, HAVING, ORDER BY, LIMIT). Not supported: `ANY`, `ALL`, `SOME`, subqueries
  in FROM, and row values such as `(a, b) IN (...)`.
- **Where:** in WHERE, HAVING and the select list (also inside another subquery), in
  UPDATE's SET and WHERE, and in DELETE's WHERE. Not in ON, VALUES or an aggregate's
  argument. IN lists are allowed wherever expressions are.
- **Names:** a subquery's own FROM comes first. An unqualified name is always a column
  of the subquery's own tables. A column of a query around it must be qualified with
  that query's table name or alias (`o.customer = c.id`); such a subquery is
  *correlated*. In the select list or HAVING of a grouped query, a subquery may use only
  that query's GROUP BY columns.
- **Shape and types:** a subquery used as a value or with IN must select exactly one
  column, and with IN its type must be `x`'s. EXISTS may select anything. IN list
  values must all have `x`'s type (NULL fits any). EXISTS and IN are BOOLEAN; a value
  subquery has its column's type.
- **Values:** a subquery used as a value gives NULL for no rows, and is an error for
  more than one ("a subquery used as a value returned more than one row"). EXISTS is
  TRUE or FALSE, never NULL. `x IN (set)` is TRUE if a value in the set equals `x`;
  otherwise NULL if `x` is NULL or the set holds a NULL; otherwise FALSE. An empty
  set gives FALSE, even for a NULL `x`. `x NOT IN (set)` is `NOT (x IN (set))`.
- **The NOT IN surprise:** when the set holds a NULL, NOT IN is never TRUE, so `WHERE
  id NOT IN (SELECT customer FROM orders)` keeps no row if any order has a NULL
  customer. This is standard SQL. `NOT EXISTS (... WHERE o.customer = c.id)` keeps the
  rows you would expect.
- **When they run:** a subquery that is not correlated runs at most once per
  statement, the first time it is needed. A correlated one runs again for each row of
  the query around it. With an index on the column it compares with the outer row
  (`o.customer = c.id`) each run is a lookup; without one it reads its table again,
  which is slow over two large tables: create the index. (Rewriting such queries as
  joins is not part of Phase 8.) EXISTS stops at the first row, and a value subquery at
  the second. IN list values are evaluated left to right until one
  matches.
- **UPDATE, DELETE and INSERT ... SELECT** run all their subqueries before writing, so
  they see the tables as they were before the statement, even the table being changed.
- **Limits:** subqueries can be nested at most 16 deep. The expression depth and
  bracket limits below count across subqueries.

## Expressions

Literals, column names (`name` or `t.name`), `= <> != < <= > >=`, `AND OR NOT`, `IS NULL`, `IS NOT NULL`,
`[NOT] IN`, `EXISTS`, subqueries, function calls, `CAST(x AS type)`, `+ - * /` on numbers, unary `-`, parentheses.

Precedence, lowest first: `OR`; `AND`; `NOT`; comparisons, `IS [NOT] NULL` and `[NOT]
IN` (not chained); `+ -`; `* /`; unary `-`.

- Because `NOT` is weaker than comparisons and arithmetic, it needs brackets as their
  operand: `a = (NOT b)`, not `a = NOT b`.
- `-5` is a negative literal; `- -5` and `-(5)` apply minus to a value.
- **Limits:** an expression tree may be at most 128 levels deep. A literal or name is one
  level, and each operator adds one, so `a OR b OR c` is 3 levels; a chain of comparisons
  joined by `OR` holds up to 127 of them. Brackets may be nested at most 32 deep. Deeper
  input is a syntax error, never a crash.

Types are checked before a statement runs:
- arithmetic needs INTEGER or REAL; with one REAL the result is REAL;
- comparisons need equal types, or numbers;
- `AND OR NOT` need BOOLEAN;
- WHERE, HAVING and ON must be BOOLEAN;
- `IN` needs one type on both sides;
- NULL fits any type.

**Values:**
- Comparisons and arithmetic with NULL give NULL. `AND`/`OR` follow SQL's three-valued
  truth tables. WHERE keeps a row only when the result is TRUE.
- `AND` and `OR` are evaluated left to right and stop early: `FALSE AND x` and
  `TRUE OR x` do not evaluate `x`, so `b <> 0 AND a / b > 1` is safe. At the top of
  WHERE and ON the order is the one under "Choosing a plan", which is safe too.
- Overflow and division by zero are errors. `/` between two INTEGERs truncates toward zero. NULL
  wins first: `NULL / 0` is NULL.
- TEXT compares byte by byte (case-sensitive). FALSE < TRUE.

## Errors

| Kind | When |
|------|------|
| Syntax | The text is not valid SQL (with line:column) |
| Constraint | NOT NULL violated, duplicate PRIMARY KEY, duplicate key in a unique index, `RAISE` in a trigger |
| InvalidInput | Unknown table or column, type error, overflow, division by zero, other misuse |
| Corrupt | Damaged database file |
| Denied | The user has no right to do this, or login failed (through a server only) |

INSERT, UPDATE and DELETE compute and check every changed row before writing.

**Every statement is a transaction** (Phase 6). A statement that fails for any reason,
a check, an error found half way (a division by zero in the tenth row) or a disk
error, changes nothing: its changes are rolled back. When a statement returns, its
changes are on disk and survive a crash or power loss; a crash while it runs leaves
none of it. A statement may change at most 16,384 pages (64 MiB); a larger one fails
with `the statement changes more than 16384 pages (64 MiB), the most one transaction
may change; split it`. A transaction opened with `BEGIN` has the same limit for
all its statements together.

A failing statement stops the rest of the input; earlier statements stay done.

An UPDATE may give a row a PRIMARY KEY value that another row *changed by the same
UPDATE* has now, as in `SET id = id + 1` or swapping two keys (Phase 7 decision D7):
the keys are checked against the rows' new values, not one row at a time. A new key
held by a row the UPDATE does not change is still refused. The same holds for the key
of every unique index.

Unique keys are checked with the PRIMARY KEY first, then the other unique indexes by
name, row by row. Messages: `duplicate PRIMARY KEY t.id = 1: another row already has
it` and `duplicate key in unique index t_email: email = 'a': another row already has
it` (or `(a, b) = (1, 'x')` for two columns); the reason can also be "the INSERT gives
it twice" or "the UPDATE gives it to two rows".

## Transactions (Phase 7)

Design: [phase7/TRANSACTIONS_DESIGN.md](phase7/TRANSACTIONS_DESIGN.md).

- `BEGIN` (or `BEGIN TRANSACTION`, `START TRANSACTION`) opens a transaction: the
  statements after it are kept together until `COMMIT` (or `END`) makes them all
  permanent at once, or `ROLLBACK` drops them all. A crash before COMMIT returns
  leaves none of them. Messages: `started a transaction`, `committed`, `rolled back`.
- `BEGIN` while one is open fails with `a transaction is already open: COMMIT or
  ROLLBACK it first`; `COMMIT` or `ROLLBACK` with none open fails with `no transaction
  is open`. `CREATE DATABASE` is refused inside a transaction. All statements, CREATE
  TABLE and indexes included, can be part of one.
- **A failed statement inside a transaction** is undone on its own; the transaction
  stays open with everything done before it (D6). The shell says so: `the
  transaction is still open: COMMIT or ROLLBACK`.
- **Several sessions on one database** (several connections of one program): one
  session at a time is the writer. `BEGIN` makes a session the writer until its
  COMMIT or ROLLBACK; a changing statement outside `BEGIN` is the writer for its own
  length (D2). Meanwhile:
  - another session's SELECT and EXPLAIN do not wait and see the database as of the
    last commit, never the open transaction's changes (no dirty reads);
  - another session's changing statement or `BEGIN` waits, first come first served,
    up to its busy timeout (5 seconds unless set; 0 means do not wait), and then
    fails with `database busy: another session has an open transaction (waited N
    ms)`. It changed nothing and can be tried again (D5).
  - Statements of different sessions take turns; they do not run at the same time
    (D3). Two SELECTs outside `BEGIN` may see different commits; reads that must see
    one state go inside `BEGIN … COMMIT` (D4).
- A session that ends with a transaction open rolls it back; the shell does so at
  the end of its input and says `rolled back the open transaction` (D9).

## Users and rights (Phase 10)

```sql
CREATE USER root PASSWORD 'at least 8 bytes' ADMIN;
CREATE USER ann PASSWORD 'another one';
GRANT SELECT, INSERT ON orders TO ann;   -- or ALL
REVOKE INSERT ON orders FROM ann;
ALTER USER ann PASSWORD 'a new one';
DROP USER ann;
SHOW USERS;
SHOW GRANTS;
```

- They matter to clients of `rustdb serve`: once there is a user, everybody logs in, and
  may do what was granted. `rustdb sql FILE` always may do everything.
- The first user must be `ADMIN`. Administrators may do everything; nothing is granted to
  them one by one. Only they change tables, indexes and users; anybody may change their own
  password.
- UPDATE and DELETE need SELECT on their table as well. Every table read in a subquery or
  by `INSERT ... SELECT` needs SELECT.
- Changes hold from the next statement of every session. A user dropped or given a new
  password must log in again.
- Dropping a table or a user drops the rights. The last administrator can only be dropped
  as the last user, and not through a server.
- These statements cannot run inside `BEGIN`. Their words are not reserved.

## Administration (Phases 11 and 14)

```sql
BACKUP;
BACKUP TO 'name';
SHOW STATUS;
SHOW SESSIONS;
STOP SESSION 12;
PROMOTE;
```

- For administrators, or for everybody if the database has no users. All but `SHOW STATUS`
  work on a server only. Their words are not reserved.
- `BACKUP` copies the database, as one commit leaves it, to a new file in the server's
  backup folder, and checks it. Without a name it is called
  `<database>-<date>-<time>.rdb`, in UTC. Names have up to 100 letters, digits, `-`, `_`
  and `.`. It is refused inside `BEGIN`, and while another backup runs. The statement time
  limit does not hold for it.
- `SHOW STATUS` gives names and values, `SHOW SESSIONS` a row for each session: its number,
  user, address, seconds connected, whether a transaction is open, and how many seconds the
  running request has taken (NULL: none runs). Never its SQL.
- `STOP SESSION` stops the session's statement, rolls back its open transaction and ends
  the connection. A COMMIT that is running is finished first.
- `PROMOTE` (Phase 14) makes a copy that follows another server (`rustdb follow`) a database of
  its own, which can be changed. It cannot be taken back, and is refused inside `BEGIN` and on a
  database that is no copy. On a copy, every other statement that changes something is
  refused.
- See the guides: [administration](phase11/ADMIN_GUIDE.md),
  [history and copies](phase14/OPERATIONS_GUIDE.md).

## Values and looking around (Phase 12)

- A `?` stands for a value that a program gives apart from the SQL (every SDK, and the REST
  API). It can stand wherever a literal can, and after LIMIT; never for a name. The number of
  values must match.
- `SHOW TABLES`; `SHOW COLUMNS FROM table` (column, type, not_null, primary_key); `SHOW
  INDEXES FROM table` (index, columns, unique, primary_key, fulltext). Only tables the user may see.

## Functions (Phase 13)

Any argument that is NULL makes the result NULL, except in `COALESCE`.

| Function | Result |
|---|---|
| `ABS(n)`, `ROUND(n)`, `FLOOR(n)`, `CEIL(n)` | the type of n; half is rounded away from zero |
| `ROUND(n, digits)` | REAL, with 0 to 15 digits after the point |
| `SQRT(n)` | REAL; an error below zero |
| `LENGTH(text)` | INTEGER: characters |
| `LOWER(text)`, `UPPER(text)`, `TRIM(text)` | TEXT |
| `SUBSTR(text, start [, length])` | TEXT; the first character is 1 |
| `REPLACE(text, from, to)` | TEXT |
| `CONCAT(x, ...)` | TEXT, from values of any type |
| `COALESCE(x, y, ...)` | the first value that is not NULL; the rest is not worked out |
| `JSON_GET(json, path)` | JSON: the part at the path, or NULL if there is none |
| `JSON_TEXT(json, path)` | the same as TEXT: a text without its quotes, JSON's null as NULL |
| `JSON_TYPE(json [, path])` | `'object'`, `'array'`, `'string'`, `'number'`, `'boolean'` or `'null'` |
| `JSON_LENGTH(json [, path])` | INTEGER: entries of an array or object, else NULL |
| `L2_DISTANCE(a, b)`, `COSINE_DISTANCE(a, b)`, `INNER_PRODUCT(a, b)` | REAL, for two VECTORs of one length |
| `MATCH(text, words)` | BOOLEAN: whether every word is there; `word*` finds words that start so |
| `MATCH_SCORE(text, words)` | REAL: 0 without a match, more the more often the words are there |

A path starts with `$`, then `.name`, `."any name"` or `[index]` from 0: `$.sizes[0]`.

`CAST(x AS type)` converts between INTEGER, REAL, BOOLEAN (not with REAL), and TEXT; TEXT to
JSON and VECTOR; and JSON to any of them. What does not fit is an error, never a guess;
REAL to INTEGER cuts the fraction off.

    SELECT name FROM items WHERE JSON_TEXT(facts, '$.colour') = 'red';
    SELECT id, MATCH_SCORE(body, 'fast engine') AS score FROM docs
        WHERE MATCH(body, 'fast engine') ORDER BY score DESC LIMIT 10;
    SELECT id, L2_DISTANCE(place, ?) AS distance FROM docs
        WHERE place IS NOT NULL ORDER BY distance LIMIT 10;

A `CREATE FULLTEXT INDEX` on the column makes the second one fast when few texts have the
words. The third reads the whole table; without its WHERE, rows that have no vector would come
first, because NULL sorts first.

## Views, triggers and functions of your own (Phase 13)

Administrators make and drop them; `CREATE` checks them at once.

- **Views** can be read wherever a table can, and not changed. Their columns need names and
  types: `price * 2 AS twice`, `CAST(NULL AS TEXT) AS note`. A user needs SELECT on the
  view, not on its tables. `GRANT SELECT ON view TO user` gives it.
- **Triggers** run once for each row that a statement inserted, updated or deleted, after it
  has changed all of them; several run in the order of their names. `new.column` is the row after, `old.column` before (`new` not in DELETE,
  `old` not in INSERT). `RAISE` refuses: the whole statement is undone, as with any error in
  a trigger. Triggers that set off each other may go 16 deep. A table's triggers are dropped with it.
- **Functions** are one expression over their parameters, without subqueries or aggregates.
  They cannot call themselves or take a name of the table above.
- `SHOW VIEWS`, `SHOW TRIGGERS` (administrators only), `SHOW FUNCTIONS`.
- What another view, trigger or function uses cannot be dropped before it.
- Their words are not reserved.

## CREATE DATABASE

Each database is one file. `CREATE DATABASE company` creates `company.rdb` in the same
folder as the current database (or the current folder if none is open), and fails if
that file already exists. It does not switch to the new database; the shell command
`.open company.rdb` does.

## Later additions

Phase 4b, each designed and approved separately: GROUP BY and aggregates (above),
joins (above), and subqueries (above). Phase 5: indexes and EXPLAIN (above). Phase 7:
transactions (above). Phase 8: ANALYZE, EXPLAIN ANALYZE and choosing plans by cost
(above). Phase 10: users and rights (above). Phase 11:
administration (above). Phase 12: values for `?` (above). Phase 13: types, functions, search,
views and triggers (above).
