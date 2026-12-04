# RustDB SQL Specification (v0.1 subset)

Status: draft. To be approved before Phase 4.

## Lexical rules

- Keywords are case-insensitive. Identifiers are case-insensitive and stored lowercase.
- Strings use single quotes; `''` is an escaped quote.
- Statements end with `;`. Comments start with `--`.

## Types

`INTEGER` (64-bit signed), `TEXT` (UTF-8), `BOOLEAN`, and `NULL`.

## Statements

    CREATE DATABASE name;
    CREATE TABLE name (col type [NOT NULL] [PRIMARY KEY], ...);
    DROP TABLE name;
    INSERT INTO name [(col, ...)] VALUES (expr, ...), ...;
    SELECT * | col, ... FROM name [WHERE expr] [ORDER BY col [ASC|DESC], ...] [LIMIT n];
    UPDATE name SET col = expr, ... [WHERE expr];
    DELETE FROM name [WHERE expr];

## Expressions

Literals, column names, `= <> < <= > >=`, `AND OR NOT`, `IS NULL`, `IS NOT NULL`,
`+ - * /` on integers, parentheses.

Comparisons with NULL give NULL. WHERE keeps a row only when the result is TRUE.

## CREATE DATABASE

Each database is one file. `CREATE DATABASE company` creates `company.rdb` in the same
folder as the current database, and fails if that file already exists.

## Later additions

Before v0.2: GROUP BY, aggregates, JOIN, subqueries.
