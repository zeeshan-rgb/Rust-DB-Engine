# RustDB SQL Specification (v0.1 subset)

Status: **approved** (2026-12-06) with the Phase 4 design
([phase4/SQL_ENGINE_DESIGN.md](phase4/SQL_ENGINE_DESIGN.md)). GROUP BY and aggregates
follow the Phase 4b design ([phase4b/GROUP_BY_DESIGN.md](phase4b/GROUP_BY_DESIGN.md)),
whose decisions were approved 2026-12-06.

## Lexical rules

- Keywords are case-insensitive. Identifiers are case-insensitive and stored lowercase.
  An identifier is letters, digits and `_`, not starting with a digit, 1 to 63 bytes.
  Quoted identifiers are not supported yet.
- Strings use single quotes; `''` is an escaped quote. Any UTF-8 is allowed.
- Integer literals are decimal digits; `-9223372036854775808` is accepted.
- Statements end with `;` (optional after the last one). Comments start with `--`.

## Types

`INTEGER` (64-bit signed), `TEXT` (UTF-8), `BOOLEAN` (`TRUE`, `FALSE`), and `NULL`.
No implicit conversions: `'5' = 5` is a type error.

## Statements

    CREATE DATABASE name;
    CREATE TABLE name (col type [NOT NULL] [PRIMARY KEY], ...);
    DROP TABLE name;
    INSERT INTO name [(col, ...)] VALUES (expr, ...), ...;
    SELECT * | expr [AS alias], ... FROM name [WHERE expr]
        [GROUP BY col, ...] [HAVING expr]
        [ORDER BY col [ASC|DESC], ...] [LIMIT n];
    UPDATE name SET col = expr, ... [WHERE expr];
    DELETE FROM name [WHERE expr];

- INSERT: unlisted columns get NULL. VALUES expressions cannot refer to columns.
- SELECT list: `*`, or expressions with an optional `AS alias`. Without an alias, a column
  is named after itself and any other expression after its SQL text.
- ORDER BY may name any column of the table, including one not selected, or an `AS`
  alias from the select list (Phase 4b). If a name is both, the alias wins, as in
  standard SQL. NULL sorts first in ASC and last in DESC. The sort is stable.
- LIMIT takes an integer literal ≥ 0.
- UPDATE expressions see the row's values before the update.

## GROUP BY and aggregates

Aggregates: `COUNT(*)`, `COUNT(x)`, `SUM(x)`, `MIN(x)`, `MAX(x)`. `SUM` needs
INTEGER; `MIN` and `MAX` take any type and return it; `COUNT` returns INTEGER. `AVG`
is not supported yet: RustDB has no fractional type (use `SUM(x)` and `COUNT(x)`).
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
  `SUM`, `MIN` and `MAX` give NULL, and `COUNT` gives 0.
- **Overflow:** a `SUM` past the INTEGER range is an error ("integer overflow in
  SUM(x)"), never a silent wrap.
- **Order of groups:** without ORDER BY the order of result rows is unspecified, as for
  any SELECT.

## Expressions

Literals, column names, `= <> != < <= > >=`, `AND OR NOT`, `IS NULL`, `IS NOT NULL`,
`+ - * /` on integers, unary `-`, parentheses.

Precedence, lowest first: `OR`; `AND`; `NOT`; comparisons and `IS [NOT] NULL` (not
chained); `+ -`; `* /`; unary `-`.

- Because `NOT` is weaker than comparisons and arithmetic, it needs brackets as their
  operand: `a = (NOT b)`, not `a = NOT b`.
- `-5` is a negative literal; `- -5` and `-(5)` apply minus to a value.
- **Limits:** an expression tree may be at most 128 levels deep. A literal or name is one
  level, and each operator adds one, so `a OR b OR c` is 3 levels; a chain of comparisons
  joined by `OR` holds up to 127 of them. Brackets may be nested at most 32 deep. Deeper
  input is a syntax error, never a crash.

Types are checked before a statement runs:
- arithmetic needs INTEGER;
- comparisons need equal types;
- `AND OR NOT` need BOOLEAN;
- WHERE must be BOOLEAN;
- NULL fits any type.

**Values:**
- Comparisons and arithmetic with NULL give NULL. `AND`/`OR` follow SQL's three-valued
  truth tables. WHERE keeps a row only when the result is TRUE.
- `AND` and `OR` are evaluated left to right and stop early: `FALSE AND x` and
  `TRUE OR x` do not evaluate `x`, so `b <> 0 AND a / b > 1` is safe.
- Integer overflow and division by zero are errors. `/` truncates toward zero. NULL
  wins first: `NULL / 0` is NULL.
- TEXT compares byte by byte (case-sensitive). FALSE < TRUE.

## Errors

| Kind | When |
|------|------|
| Syntax | The text is not valid SQL (with line:column) |
| Constraint | NOT NULL violated, duplicate PRIMARY KEY |
| InvalidInput | Unknown table or column, type error, overflow, division by zero, other misuse |
| Corrupt | Damaged database file |

INSERT, UPDATE and DELETE compute and check every changed row before writing. A
statement that fails those checks changes nothing. Before Phase 7 (transactions), a
failure while writing (for example a disk error) can leave a statement partly applied.
A failing statement stops the rest of the input; earlier statements stay done.

An UPDATE that gives a row a PRIMARY KEY value that another row *changed by the same
UPDATE* has now (as in `SET id = id + 1`, or swapping two keys) is refused before
anything is written: written one row at a time it would clash half way, and doing it
safely needs transactions (Phase 7). `SET id = id + 100`, where no new key is in use,
works.

## CREATE DATABASE

Each database is one file. `CREATE DATABASE company` creates `company.rdb` in the same
folder as the current database (or the current folder if none is open), and fails if
that file already exists. It does not switch to the new database; the shell command
`.open company.rdb` does.

## Later additions

Phase 4b, each designed and approved separately: GROUP BY and aggregates (above), then
JOIN, then subqueries.
