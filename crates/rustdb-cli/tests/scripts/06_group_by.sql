-- GROUP BY, aggregates and HAVING (Phase 4b part 1).
CREATE TABLE sales (id INTEGER PRIMARY KEY, region TEXT, item TEXT, qty INTEGER, paid BOOLEAN);
INSERT INTO sales VALUES
    (1, 'north', 'pen', 3, TRUE),
    (2, 'south', 'pen', NULL, FALSE),
    (3, 'north', 'ink', 10, TRUE),
    (4, NULL, 'pen', 4, NULL),
    (5, 'south', 'ink', 2, TRUE),
    (6, 'north', 'pen', 1, FALSE),
    (7, NULL, 'pad', NULL, TRUE);

-- NULLs are skipped by all but COUNT(*); NULL regions are one group, sorted first.
SELECT region, COUNT(*) AS orders, COUNT(qty) AS counted, SUM(qty) AS total, MIN(qty), MAX(qty)
FROM sales GROUP BY region ORDER BY region;

-- Without GROUP BY the whole table is one group.
SELECT COUNT(*), COUNT(qty), SUM(qty), MIN(item), MAX(item) FROM sales;

-- Empty input: one row without GROUP BY, no rows with it.
SELECT COUNT(*), SUM(qty), MAX(item) FROM sales WHERE id > 100;
SELECT region, COUNT(*) FROM sales WHERE id > 100 GROUP BY region;

-- Two GROUP BY columns; a group with only NULL quantities sums to NULL.
SELECT region, item, SUM(qty) FROM sales GROUP BY region, item ORDER BY region, item;

-- GROUP BY a BOOLEAN column; NULL sorts before FALSE before TRUE.
SELECT paid, COUNT(*) FROM sales GROUP BY paid ORDER BY paid;

-- GROUP BY without aggregates gives each value once.
SELECT item FROM sales GROUP BY item ORDER BY item;

-- HAVING keeps only TRUE: pad's SUM is NULL, so pad is dropped.
SELECT item, SUM(qty) AS total FROM sales GROUP BY item HAVING SUM(qty) > 5 ORDER BY total DESC;
SELECT item FROM sales GROUP BY item HAVING COUNT(*) = 1;

-- ORDER BY an aggregate's alias, then LIMIT the groups.
SELECT region, COUNT(*) AS n FROM sales GROUP BY region ORDER BY n DESC, region LIMIT 2;

-- WHERE filters rows before grouping; expressions over aggregates.
SELECT region, SUM(qty) * 10, MAX(qty) - MIN(qty) AS spread
FROM sales WHERE paid GROUP BY region ORDER BY spread DESC;

-- Errors: each statement fails on its own and the script goes on.
SELECT region, item FROM sales GROUP BY region;
SELECT COUNT(*) FROM sales WHERE COUNT(*) > 1;
SELECT AVG(qty) FROM sales;
SELECT SUM(item) FROM sales;
SELECT COUNT(*) FROM sales GROUP BY qty + 1;

-- SUM overflow is an error, never a silent wrap; MAX of the same values is fine.
CREATE TABLE big (n INTEGER);
INSERT INTO big VALUES (9223372036854775807), (1);
SELECT SUM(n) FROM big;
SELECT MAX(n), COUNT(*) FROM big;
