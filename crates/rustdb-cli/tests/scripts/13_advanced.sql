-- Phase 13: REAL, JSON, VECTOR, functions, search, views, triggers, CREATE FUNCTION.
CREATE FUNCTION gross(price REAL) RETURNS REAL AS ROUND(price * 1.19, 2);
CREATE FUNCTION a_label(name TEXT, price REAL) RETURNS TEXT
    AS CONCAT(UPPER(name), ' ', gross(price));

CREATE TABLE items (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    price REAL,
    about TEXT,
    facts JSON,
    place VECTOR(3)
);
CREATE FULLTEXT INDEX about_words ON items (about);
INSERT INTO items VALUES
    (1, 'lamp', 20, 'A warm light for the desk', '{"colour": "red", "sizes": [1, 2.5]}', '[1, 0, 0]'),
    (2, 'desk', 149.5, 'A desk of oak, light and strong', '{"sizes": []}', '[0.9, 0.1, 0]'),
    (3, 'chair', NULL, NULL, NULL, '[0, 0, 1]'),
    (4, 'it''s', 1e-3, 'Line
break', '"text"', NULL);
SELECT * FROM items;
SELECT name, a_label(name, price) AS label, JSON_TEXT(facts, '$.colour') AS colour,
    JSON_LENGTH(facts, '$.sizes') AS sizes FROM items;
SELECT AVG(price), SUM(price), COUNT(price) FROM items;
SELECT name FROM items WHERE MATCH(about, 'light desk');
SELECT name, MATCH_SCORE(about, 'light') AS score FROM items WHERE MATCH(about, 'li*') ORDER BY score DESC, name;
EXPLAIN SELECT name FROM items WHERE MATCH(about, 'light desk');
SELECT name, L2_DISTANCE(place, '[1, 0, 0]') AS distance FROM items ORDER BY distance, name LIMIT 3;

CREATE VIEW priced AS SELECT id, name, gross(price) AS price FROM items WHERE price IS NOT NULL;
CREATE VIEW a_summary AS SELECT COUNT(*) AS n, MAX(price) AS highest FROM priced;
SELECT * FROM priced ORDER BY price;
SELECT * FROM a_summary;
EXPLAIN SELECT name FROM priced WHERE id = 2;
EXPLAIN SELECT highest FROM a_summary;

CREATE TABLE history (item INTEGER, was REAL, is_now REAL);
CREATE TRIGGER keep AFTER UPDATE ON items WHEN old.price IS NULL OR new.price <> old.price
    DO INSERT INTO history VALUES (new.id, old.price, new.price);
CREATE TRIGGER positive AFTER UPDATE ON items WHEN new.price < 0 DO RAISE 'a price is never negative';
UPDATE items SET price = 21 WHERE id = 1;
UPDATE items SET price = 5 WHERE id > 1;
UPDATE items SET price = price - 20;
SELECT * FROM history ORDER BY item;

SHOW VIEWS;
SHOW TRIGGERS;
SHOW FUNCTIONS;
SHOW COLUMNS FROM items;
SHOW INDEXES FROM items;
.tables
.schema
.schema priced

DROP TABLE items;
DROP FUNCTION gross;
INSERT INTO priced VALUES (1);
INSERT INTO items (id, name, facts) VALUES (9, 'x', '{');
INSERT INTO items (id, name, place) VALUES (9, 'x', '[1]');
SELECT name FROM items ORDER BY facts;
SELECT CAST('x' AS REAL) FROM items;
ANALYZE items;
