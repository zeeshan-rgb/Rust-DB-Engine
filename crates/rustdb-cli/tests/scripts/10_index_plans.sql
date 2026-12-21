-- Phase 5 step 4: when an index is used. EXPLAIN shows the choice; the answers are
-- those of a full scan.
CREATE TABLE orders (id INTEGER PRIMARY KEY, customer INTEGER, amount INTEGER, note TEXT);
CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT);
CREATE INDEX orders_customer ON orders (customer, amount);
INSERT INTO customers VALUES (1, 'ada'), (2, 'bob'), (3, 'cy');
INSERT INTO orders VALUES (10, 2, 50, 'x'), (11, 1, 150, NULL), (12, 1, 100, 'y'),
  (13, 1, 20, 'z'), (14, NULL, 500, 'x'), (15, 2, NULL, 'y');

EXPLAIN SELECT id, amount FROM orders WHERE customer = 1 AND amount >= 100;
SELECT id, amount FROM orders WHERE customer = 1 AND amount >= 100;
EXPLAIN SELECT * FROM orders WHERE 12 >= id AND note = 'x';
SELECT * FROM orders WHERE 12 >= id AND note = 'x';
EXPLAIN SELECT id FROM orders WHERE customer < 2;
SELECT id FROM orders WHERE customer < 2;

-- No index fits.
EXPLAIN SELECT id FROM orders WHERE amount = 100;
EXPLAIN SELECT id FROM orders WHERE id = 10 OR id = 11;

-- One lookup per customer.
EXPLAIN SELECT name FROM customers c
  WHERE NOT EXISTS (SELECT 1 FROM orders o WHERE o.customer = c.id);
SELECT name FROM customers c
  WHERE NOT EXISTS (SELECT 1 FROM orders o WHERE o.customer = c.id);

-- NULL finds nothing; a failing value fails as without an index.
SELECT id FROM orders WHERE id = NULL;
SELECT id FROM orders WHERE id = 1 / 0;

EXPLAIN UPDATE orders SET amount = amount + 1000 WHERE customer = 1 AND amount > 20;
UPDATE orders SET amount = amount + 1000 WHERE customer = 1 AND amount > 20;
EXPLAIN DELETE FROM orders WHERE id = 10;
DELETE FROM orders WHERE id = 10;
SELECT * FROM orders ORDER BY id;

-- Without the index, the same question reads the table.
DROP INDEX orders_customer;
EXPLAIN SELECT id FROM orders WHERE customer = 1;
SELECT id FROM orders WHERE customer = 1;
