-- The database of the demo (docs/DEMO_GUIDE.md): a small online shop, all made up.
-- In the shell:  .read setup.sql

CREATE TABLE products (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    price REAL NOT NULL,
    stock INTEGER NOT NULL,
    about TEXT,
    facts JSON,
    style VECTOR(3)          -- how much it is for: outdoors, office, sport
);
INSERT INTO products VALUES
    (1, 'Trail Backpack', 89.5, 40, 'A light waterproof backpack for long days outside', '{"colour": "green", "litres": 30}', '[0.9, 0.1, 0.5]'),
    (2, 'City Backpack', 59, 65, 'A slim backpack with a padded laptop pocket', '{"colour": "black", "litres": 18}', '[0.2, 0.9, 0.2]'),
    (3, 'Running Shoes', 120, 30, 'Light shoes for running on roads', '{"colour": "red", "sizes": [40, 41, 42, 43]}', '[0.4, 0, 1]'),
    (4, 'Hiking Boots', 149.9, 25, 'Waterproof boots for rough paths', '{"colour": "brown", "sizes": [41, 42, 44]}', '[1, 0, 0.6]'),
    (5, 'Desk Lamp', 35, 80, 'A warm light for the desk', '{"colour": "black", "watts": 6}', '[0, 1, 0]'),
    (6, 'Head Torch', 29.9, 100, 'A bright light for camping and running at night', '{"colour": "red", "watts": 3}', '[0.9, 0, 0.6]'),
    (7, 'Office Chair', 249, 12, 'A comfortable chair for long days at the desk', '{"colour": "grey", "wheels": 5}', '[0, 1, 0.1]'),
    (8, 'Water Bottle', 19.5, 200, 'Keeps water cold for a day, for sport and office', '{"colour": "blue", "litres": 0.7}', '[0.6, 0.5, 0.8]'),
    (9, 'Rain Jacket', 99, 35, 'A waterproof jacket that packs small', '{"colour": "yellow", "sizes": [1, 2, 3]}', '[1, 0.2, 0.5]'),
    (10, 'Yoga Mat', 25, 70, 'A soft mat for sport at home', '{"colour": "purple", "metres": 1.8}', '[0.1, 0.1, 0.9]');

-- Numbers from 0 to 999, from which 2,000 customers and 100,000 orders are made.
CREATE TABLE digits (d INTEGER PRIMARY KEY);
INSERT INTO digits VALUES (0), (1), (2), (3), (4), (5), (6), (7), (8), (9);
CREATE TABLE numbers (n INTEGER PRIMARY KEY);
INSERT INTO numbers
    SELECT a.d * 100 + b.d * 10 + c.d FROM digits a CROSS JOIN digits b CROSS JOIN digits c;

CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT NOT NULL, city TEXT);
INSERT INTO customers
    SELECT t.d * 1000 + n.n + 1, CONCAT('Customer ', t.d * 1000 + n.n + 1),
           JSON_TEXT('["Oslo", "Lima", "Delhi", "Paris", "Cairo", "Tokyo", "Rome"]',
                     CONCAT('$[', n.n - n.n / 7 * 7, ']'))
    FROM digits t CROSS JOIN numbers n WHERE t.d < 2;

-- RustDB has no operator for the rest of a division: x - x / 10 * 10 is it.
CREATE TABLE orders (
    id INTEGER PRIMARY KEY,
    customer INTEGER NOT NULL,
    product INTEGER NOT NULL,
    amount INTEGER NOT NULL
);
INSERT INTO orders
    SELECT a.n * 1000 + b.n + 1,
           (a.n - a.n / 2 * 2) * 1000 + b.n + 1,
           (a.n * 3 + b.n / 7) - (a.n * 3 + b.n / 7) / 10 * 10 + 1,
           (a.n + b.n / 3) - (a.n + b.n / 3) / 4 * 4 + 1
    FROM numbers a CROSS JOIN numbers b WHERE a.n < 100;
DROP TABLE numbers;
DROP TABLE digits;

SELECT COUNT(*) AS products FROM products;
SELECT COUNT(*) AS customers FROM customers;
SELECT COUNT(*) AS orders FROM orders;
