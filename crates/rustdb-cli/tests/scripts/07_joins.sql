-- Joins (Phase 4b part 2).
CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT NOT NULL, city TEXT);
INSERT INTO customers VALUES (1, 'ada', 'oslo'), (2, 'bob', 'lima'), (3, 'cy', NULL), (4, 'di', 'oslo');
CREATE TABLE orders (id INTEGER PRIMARY KEY, customer INTEGER, amount INTEGER);
INSERT INTO orders VALUES (10, 1, 50), (11, 2, 20), (12, 1, 30), (13, NULL, 99), (14, 9, 5);
CREATE TABLE staff (id INTEGER PRIMARY KEY, name TEXT, boss INTEGER);
INSERT INTO staff VALUES (1, 'kim', NULL), (2, 'lee', 1), (3, 'max', 2);

-- INNER JOIN keeps the pairs where ON is TRUE: orders 13 (NULL) and 14 (no customer 9) drop out.
SELECT o.id, c.name, o.amount FROM orders o JOIN customers c ON c.id = o.customer ORDER BY o.id;

-- LEFT JOIN keeps every left row; unmatched ones get NULLs, even in NOT NULL c.name.
SELECT o.id, c.name FROM orders AS o LEFT OUTER JOIN customers AS c ON c.id = o.customer ORDER BY o.id;

-- A condition in ON chooses matches; the same condition in WHERE drops the padded rows.
SELECT c.name, o.id FROM customers c LEFT JOIN orders o ON o.customer = c.id AND o.amount > 25 ORDER BY c.id, o.id;
SELECT c.name, o.id FROM customers c LEFT JOIN orders o ON o.customer = c.id WHERE o.amount > 25 ORDER BY c.id, o.id;

-- CROSS JOIN pairs every row with every row.
SELECT COUNT(*) FROM customers CROSS JOIN orders;

-- A self-join needs aliases; * gives every column of both, so names repeat.
SELECT e.name, m.name AS boss FROM staff e LEFT JOIN staff m ON m.id = e.boss ORDER BY e.id;
SELECT * FROM staff a JOIN staff b ON b.id = a.boss ORDER BY a.id;

-- Three tables; t.* picks one table's columns; unqualified names that only one table has.
SELECT o.id, c.*, s.name FROM orders o JOIN customers c ON c.id = o.customer JOIN staff s ON s.id = c.id ORDER BY o.id;
SELECT amount, city FROM orders JOIN customers ON customers.id = customer ORDER BY amount;

-- Grouping a LEFT JOIN: customers without orders count 0, and their SUM is NULL.
SELECT c.name, COUNT(o.id) AS n, SUM(o.amount) AS total FROM customers c LEFT JOIN orders o ON o.customer = c.id
GROUP BY c.name ORDER BY n DESC, c.name;
SELECT c.city, SUM(o.amount) AS total FROM orders o JOIN customers c ON c.id = o.customer
GROUP BY c.city HAVING SUM(o.amount) > 30 ORDER BY total DESC LIMIT 1;

-- Same-city pairs of different customers (a join on a TEXT column; NULL city matches nothing).
SELECT a.name, b.name FROM customers a JOIN customers b ON a.city = b.city AND a.id < b.id;

-- Errors: each statement fails on its own and the script goes on.
SELECT id FROM orders o JOIN customers c ON c.id = o.customer;
SELECT orders.id FROM orders o;
SELECT * FROM staff JOIN staff ON staff.boss = staff.id;
SELECT * FROM orders o JOIN customers c ON c.name;
SELECT * FROM orders o JOIN customers c ON c.name = o.amount;
SELECT * FROM orders o JOIN customers c ON s.id = o.id JOIN staff s ON s.id = c.id;
SELECT * FROM orders, customers;
SELECT * FROM orders o RIGHT JOIN customers c ON c.id = o.customer;
SELECT * FROM orders CROSS JOIN customers ON TRUE;
SELECT o.id FROM orders o JOIN customers c ON 100 / (c.id - 1) > 0;
