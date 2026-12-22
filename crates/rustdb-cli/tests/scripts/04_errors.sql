-- Every kind of error, with the script line it is reported at. After each failing
-- INSERT or UPDATE, the table is unchanged.
CREATE TABLE p (id INTEGER PRIMARY KEY, name TEXT NOT NULL, n INTEGER);
INSERT INTO p VALUES (1, 'a', 10), (2, 'b', 20), (3, 'c', 30);

-- Syntax errors point at the line and column in this file.
SELECT id
  FROM p
  WHER id = 1;
SELECT id FROM p WHERE (id = 1;
SELECT 1 FROM p;

-- Names and types.
SELECT * FROM missing;
SELECT nope FROM p;
SELECT id FROM p WHERE name;
SELECT id + name FROM p;
INSERT INTO p VALUES (4, 'd');
INSERT INTO p (id, id) VALUES (4, 4);
SELECT id FROM p ORDER BY id + 1;
SELECT id AS x, n AS x FROM p ORDER BY x;

-- Constraints: nothing is written.
INSERT INTO p VALUES (4, 'd', 40), (5, NULL, 50);
INSERT INTO p VALUES (4, 'd', 40), (1, 'again', 50);
INSERT INTO p VALUES (4, 'd', 40), (4, 'twice', 50);
INSERT INTO p (id) VALUES (4);
UPDATE p SET id = 3 WHERE id = 1;
UPDATE p SET id = id + 1 WHERE id < 3;
UPDATE p SET name = NULL WHERE id = 2;

-- Arithmetic errors at run time: nothing is written either.
UPDATE p SET n = n * 9223372036854775807;
UPDATE p SET n = 100 / (n - 20);
SELECT n / (id - 2) FROM p;

-- Dot commands.
.schema missing
.bogus
.tables extra

SELECT * FROM p ORDER BY id;

-- A string left open runs to the end of the input, so this case comes last.
INSERT INTO p VALUES (4, 'it''s, 1);
