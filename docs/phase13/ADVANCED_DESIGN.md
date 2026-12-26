# Phase 13 — Advanced Data and AI: Design Note

Status: on 2026-12-26 the owner asked for Phases 12 and 13 to be completed, approved and
pushed in one go. The decisions in §1 were therefore taken as recommended, without asking
first.

## 1. Goal and decisions

Fractional numbers, documents (JSON), search in texts, search by meaning (vectors), and logic
that lives in the database: views, triggers and functions.

| # | Question | Decision |
|---|---|---|
| D1 | New types | `REAL`, `JSON`, `VECTOR(n)` with n up to 1000, because a row fits one page. File format 6, protocol version 3 |
| D2 | Functions | A fixed set of our own, `CAST`, and `AVG`. Their names cannot be taken by others |
| D3 | Full-text search | `MATCH(text, 'words')` with or without an index; `CREATE FULLTEXT INDEX`. No stemming |
| D4 | Vector search | Exact: every vector is compared. An approximate index is left for later |
| D5 | Views | Read-only; planned as part of the query where possible; the right on the view is enough |
| D6 | Triggers | Once for each row, after the statement; one statement or `RAISE`, with the rights of who made them |
| D7 | Functions in SQL | One expression, without subqueries |
| D8 | AI models | Not called by the database: a program makes the vectors and stores them |

**Why no model inside (D8).** Calling a model needs a network, a key and money, can take
seconds while a transaction waits, and may answer differently each time. The database keeps
what the model gave and finds it again.

## 2. Types

- **REAL** is a 64-bit number that is always finite: a result that is too large is an error, as
  are NaN and infinity from outside. `-0.0` becomes `0.0`, so equal numbers have equal bytes.
  An INTEGER next to a REAL becomes one; above 2^53 that rounds, so
  `9007199254740993 = 9007199254740992.0` is TRUE. The way back needs `CAST`.
- An INTEGER column compared with a REAL is converted row by row and cannot use its index.
  A REAL column compared with an INTEGER can.
- `SUM` and `AVG` of REAL add in the order the rows are read, so another plan can give another
  last digit.
- **JSON** is checked when it is stored and kept as text, without blanks and with the names of
  each object in order; of a name given twice the last counts. At most 64 levels.
- **VECTOR(n)** holds n 32-bit numbers. It is written as a JSON list.
- JSON and VECTOR have no order: they cannot be compared, grouped, ordered or indexed.
- A TEXT where a JSON or VECTOR is needed is converted. No other type is guessed.

A row still fits one page of 4 KB, which is why 1000 numbers are the most. Embeddings with
1024 or 1536 numbers must be shortened (many models offer that) until RustDB has pages for
long values.

## 3. Functions

The list is in the [SQL specification](../RUSTDB_SQL_SPECIFICATION.md). They are pure: the
same arguments give the same result. A text a function makes is at most 1 MiB, so that nested
`REPLACE` cannot fill the memory. Those that cannot fail are "safe" for the planner, which
tests them early (Phase 8).

## 4. Full-text search

- A word is a run of letters and digits, in lower case, cut at 128 bytes. `MATCH` is TRUE if
  the text has every word of the query; `run*` finds words that start with `run`.
- A full-text index is a B+Tree with one entry for each different word of a row. `TextSearch`
  reads the entries of one word of the query, the longest that is no prefix, and `MATCH` is
  then tested on each row. So the index changes speed, never the answer.
- `MATCH_SCORE` adds n/(n+1) for each word of the query that is there n times, and is 0 if one
  is missing. It does not know how rare a word is.
- **Limits:** no stemming, no list of words to ignore, no splitting for languages written
  without spaces, and accents written as marks of their own split a word. A word that is in
  most rows is slower through the index than by reading the table; with statistics
  the planner knows only an average, not the word.

## 5. Views

- A view is kept as its SQL text and planned again with each statement that uses it.
- A query that reads one plain view (no grouping, no LIMIT) is merged with it, so that indexes
  work through it. The view's condition is tested first. In joins and
  otherwise a view is a step of its own: its rows are made, then filtered; a condition from
  outside is not moved into it.
- **Rights:** SELECT on the view is enough, and gives nothing on its tables. A condition of
  the reader is never tested on a row that the view leaves out, because its error message
  could tell what is in the row. What a reader can still see: `EXPLAIN` names the tables
  under the view, and `EXPLAIN ANALYZE` counts the rows read. Do not grant a view to
  somebody who must not know even that.
- Nothing that something else uses can be dropped: the message says what uses it.

## 6. Triggers

- Once for each row that an INSERT, UPDATE or DELETE changed, after all of them were changed, in
  the order of the rows; for one row, in the order of the triggers' names. They see what the
  statement and the triggers before them did.
- They run inside the statement: any error undoes all of it. `RAISE` is how a trigger refuses.
- They act with the rights of an administrator, since only one can make them: a user who may
  insert into a table also sets off its triggers.
- Triggers that set off triggers may go 16 deep.
- Users of the same table should know them: `SHOW TRIGGERS` is for administrators.

## 7. Functions made in SQL

One expression with typed parameters, which may call functions that exist already, so none can
call itself. Views and functions inside one another may add up to a height of 64 levels.

## 8. File format 6

New column types 4 REAL, 5 JSON and 6 VECTOR, the full-text flag of an index, and records for
views, triggers and functions ([storage format](../RUSTDB_STORAGE_FORMAT.md) §9.3). Older
files need `rustdb upgrade` once; nothing in them moves.

## 9. As built

- **Checked by tests:** every function and conversion with its errors; search with and without
  an index; the nearest rows against distances worked out apart; seven queries on views against
  the same queries written out, under 60 random and other plans; triggers inside triggers and undoing;
  that a view shows no row it leaves out, not even through an error message; the deepest
  definitions on a 1 MiB stack; dump, compact and upgrade from format 5; the new values through
  the server, the REST API, both SDKs and the shell.
- **Stack:** the first version overflowed a 1 MiB stack in a build without optimization, with
  a function under the deepest allowed expression. The deepest cases now fit 512 KB there,
  where they needed 1280 KB (measured on Windows).
- **Mutation check:** 34 deliberate breaks (two in Phase 12 code). At first 10 were not
  noticed; six got tests of their own. Of the other four, two are second safeguards behind another check, one
  changes only speed, and one (the protocol number) is noticed by the Python tests.
- **Adding rows with a full-text index is slow**, about 600 texts of 40 words per second: load
  first, then create the index ([benchmark](BENCHMARKS.md)). An index too large for one
  transaction (64 MiB of changed pages) cannot be made that way.
- **Vectors that are NULL come first** in `ORDER BY distance`, as NULL always does: leave them
  out with `WHERE place IS NOT NULL`.
- **Not tested:** real texts and real embeddings, tables of more than 50,000 texts or 10,000
  vectors, and languages other than those in the tests.
