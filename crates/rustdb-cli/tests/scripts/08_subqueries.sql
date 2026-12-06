-- Subqueries and IN (Phase 4b part 3).
CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT NOT NULL, city TEXT, vip BOOLEAN);
INSERT INTO customers VALUES (1, 'ada', 'oslo', FALSE), (2, 'bob', 'lima', FALSE), (3, 'cy', NULL, FALSE), (4, 'di', 'oslo', FALSE);
CREATE TABLE orders (id INTEGER PRIMARY KEY, customer INTEGER, amount INTEGER);
INSERT INTO orders VALUES (10, 1, 50), (11, 2, 20), (12, 1, 30), (13, NULL, 99), (14, 9, 5);

-- A subquery used as a value: orders larger than customer 2's largest.
SELECT id, amount FROM orders WHERE amount > (SELECT MAX(amount) FROM orders WHERE customer = 2) ORDER BY id;

-- No rows give NULL.
SELECT name, (SELECT amount FROM orders WHERE id = 99) AS none FROM customers WHERE id = 1;

-- Correlated: each customer's latest order, and how many orders they have.
SELECT c.name, (SELECT o.amount FROM orders o WHERE o.customer = c.id ORDER BY o.id DESC LIMIT 1) AS latest,
       (SELECT COUNT(*) FROM orders o WHERE o.customer = c.id) AS n
FROM customers c ORDER BY c.id;

-- IN and EXISTS: customers with an order.
SELECT name FROM customers WHERE id IN (SELECT customer FROM orders) ORDER BY id;
SELECT c.name FROM customers c WHERE EXISTS (SELECT 1 FROM orders o WHERE o.customer = c.id) ORDER BY c.id;

-- Customers without one. Order 13 has a NULL customer, so NOT IN keeps no row at all:
-- for cy, "3 NOT IN (1, 2, NULL, 9)" is NULL, not TRUE. NOT EXISTS is the safe form.
SELECT name FROM customers WHERE id NOT IN (SELECT customer FROM orders);
SELECT c.name FROM customers c WHERE NOT EXISTS (SELECT 1 FROM orders o WHERE o.customer = c.id) ORDER BY c.id;
SELECT name FROM customers WHERE id NOT IN (SELECT customer FROM orders WHERE customer IS NOT NULL) ORDER BY id;

-- IN lists. A NULL city is neither in nor not in the list.
SELECT name, city IN ('oslo', 'lima') AS here, city NOT IN ('oslo') AS away FROM customers ORDER BY id;

-- Nested, two queries out: customers with an order larger than another of theirs.
SELECT c.name FROM customers c WHERE EXISTS (SELECT 1 FROM orders o WHERE o.customer = c.id
  AND EXISTS (SELECT 1 FROM orders p WHERE p.customer = c.id AND p.amount > o.amount));

-- In HAVING, and reading a group's GROUP BY value.
SELECT customer, SUM(amount) AS total FROM orders GROUP BY customer
HAVING SUM(amount) > (SELECT amount FROM orders WHERE id = 11) ORDER BY total;
SELECT o.customer, (SELECT c.name FROM customers c WHERE c.id = o.customer) AS who, COUNT(*) AS n
FROM orders o GROUP BY o.customer ORDER BY o.customer;

-- UPDATE and DELETE: subqueries see the table as it was before the statement.
UPDATE customers SET vip = TRUE WHERE id IN (SELECT customer FROM orders GROUP BY customer HAVING SUM(amount) > 50);
UPDATE orders SET amount = amount + (SELECT MAX(amount) FROM orders) WHERE customer = 2;
DELETE FROM orders WHERE customer NOT IN (SELECT id FROM customers);
SELECT c.name, c.vip, o.id, o.amount FROM customers c LEFT JOIN orders o ON o.customer = c.id ORDER BY c.id, o.id;

-- INSERT ... SELECT reads every row first, so copying a table into itself copies each row once.
CREATE TABLE archive (id INTEGER PRIMARY KEY, customer INTEGER, amount INTEGER);
INSERT INTO archive SELECT * FROM orders WHERE amount < 100;
INSERT INTO archive (id, amount) SELECT id + 100, amount FROM archive;
SELECT * FROM archive ORDER BY id;

-- Errors: each statement fails on its own and the script goes on.
SELECT id FROM orders WHERE amount = (SELECT amount FROM orders);
SELECT id FROM orders WHERE amount = (SELECT id, amount FROM orders);
SELECT id FROM orders WHERE customer IN (SELECT name FROM customers);
SELECT id FROM orders WHERE customer IN (1, 'two');
SELECT o.id FROM orders o JOIN customers c ON c.id IN (SELECT customer FROM orders);
SELECT SUM((SELECT 1 FROM orders LIMIT 1)) FROM customers;
INSERT INTO archive VALUES ((SELECT 1 FROM orders LIMIT 1), 1, 1);
SELECT o.customer FROM orders o GROUP BY o.customer HAVING EXISTS (SELECT 1 FROM customers c WHERE c.id = o.amount);
INSERT INTO archive SELECT id, customer FROM orders;
INSERT INTO archive SELECT * FROM orders;
SELECT id FROM customers WHERE EXISTS (SELECT 1 FROM orders WHERE name = 'ada');
SELECT id FROM customers WHERE id IN (SELECT customer FROM orders;
