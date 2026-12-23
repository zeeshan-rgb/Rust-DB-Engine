-- Phase 8: ANALYZE, and the plans chosen with and without statistics.
CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT);
CREATE TABLE orders (id INTEGER PRIMARY KEY, customer INTEGER, amount INTEGER);
CREATE INDEX orders_customer ON orders (customer);
CREATE INDEX orders_amount ON orders (amount);
INSERT INTO customers VALUES (1, 'ada'), (2, 'bob'), (3, 'cyd'), (4, 'dan');
INSERT INTO orders VALUES (1, 1, 30), (2, 1, 50), (3, 2, 20), (4, 3, NULL), (5, 3, 70);

-- Without statistics: fixed rules.
EXPLAIN SELECT * FROM orders WHERE amount > 0;
EXPLAIN SELECT name, amount FROM customers c JOIN orders o ON o.customer = c.id WHERE c.id = 1;
SELECT name, amount FROM customers c JOIN orders o ON o.customer = c.id WHERE c.id = 1;

-- These need no statistics.
EXPLAIN SELECT id FROM orders WHERE id IN (5, 2, 5, NULL);
SELECT id FROM orders WHERE id IN (5, 2, 5, NULL);
EXPLAIN SELECT id FROM orders ORDER BY amount DESC LIMIT 2;
SELECT id FROM orders ORDER BY amount DESC LIMIT 2;
EXPLAIN SELECT id FROM orders ORDER BY customer DESC, id LIMIT 2;
SELECT id FROM orders ORDER BY customer DESC, id LIMIT 2;
EXPLAIN SELECT MIN(amount), MAX(amount) FROM orders;
SELECT MIN(amount), MAX(amount) FROM orders;

-- With statistics: by cost. So few rows are read whole.
ANALYZE orders;
ANALYZE;
EXPLAIN SELECT * FROM orders WHERE amount > 0;
EXPLAIN SELECT name, amount FROM customers c LEFT JOIN orders o ON o.customer = c.id AND amount > 40;
SELECT name, amount FROM customers c LEFT JOIN orders o ON o.customer = c.id AND amount > 40 ORDER BY name;
EXPLAIN DELETE FROM orders WHERE id = 3;

-- Misuse.
ANALYZE nothing;
EXPLAIN ANALYZE DELETE FROM orders;
EXPLAIN ANALYZE;
SELECT COUNT(*) FROM orders;
