-- Phase 5 step 3: index statements, unique keys through indexes, EXPLAIN, .schema.
-- After each refused statement, the table is unchanged.
CREATE TABLE people (id INTEGER PRIMARY KEY, email TEXT, team INTEGER, name TEXT NOT NULL);
INSERT INTO people VALUES (1, 'ada@x', 1, 'ada'), (2, 'bob@x', 1, 'bob'), (3, NULL, 2, 'cy');
CREATE UNIQUE INDEX people_email ON people (email);
CREATE INDEX people_team ON people (team, name);
.schema people

-- Unique keys: a taken key, a key given twice, and many NULLs.
INSERT INTO people VALUES (4, 'ada@x', 3, 'dee');
INSERT INTO people VALUES (4, 'dee@x', 3, 'dee'), (5, 'dee@x', 3, 'eve');
INSERT INTO people VALUES (4, NULL, 3, 'dee'), (5, NULL, 3, 'eve');
UPDATE people SET email = 'ada@x' WHERE id = 2;
UPDATE people SET email = 'same@x' WHERE id IN (1, 2);
UPDATE people SET email = 'ada@x', team = 9 WHERE id = 1;
SELECT id, email, team FROM people ORDER BY id;

-- The PRIMARY KEY keeps its messages.
INSERT INTO people VALUES (1, 'new@x', 1, 'new');
UPDATE people SET id = id + 1 WHERE id < 5;

-- A unique index over rows that share a key is refused and leaves nothing.
CREATE UNIQUE INDEX people_team_only ON people (team);
.schema people

-- Definition errors.
CREATE INDEX people_email ON people (name);
CREATE INDEX x ON missing (a);
CREATE INDEX x ON people (nope);
CREATE INDEX x ON people (team, TEAM);
CREATE INDEX people_pkey ON people (name);
CREATE TABLE shop (n INTEGER);
CREATE INDEX orders_pkey ON shop (n);
CREATE TABLE orders (id INTEGER PRIMARY KEY);
DROP INDEX people_pkey;
DROP INDEX missing;
REINDEX missing;

-- REINDEX, DROP INDEX, and DROP TABLE dropping its indexes.
REINDEX people;
REINDEX shop;
DROP INDEX people_team;
INSERT INTO people VALUES (6, 'f@x', 1, 'ada');
.schema people
DROP TABLE shop;
.schema

-- EXPLAIN shows the plan and runs nothing.
EXPLAIN SELECT name FROM people WHERE team = 1 ORDER BY name;
EXPLAIN INSERT INTO people VALUES (7, NULL, 1, 'g'), (8, NULL, 1, 'h');
EXPLAIN INSERT INTO people SELECT id + 100, NULL, team, name FROM people;
EXPLAIN UPDATE people SET team = 2 WHERE id = 1;
EXPLAIN DELETE FROM people WHERE id IN (SELECT id FROM people WHERE team = 2);
EXPLAIN DELETE FROM people;
EXPLAIN CREATE INDEX y ON people (name);
EXPLAIN SELECT nope FROM people;
SELECT COUNT(*) FROM people;

-- Words that are not reserved still name tables and columns.
CREATE TABLE index (unique INTEGER, explain TEXT, reindex BOOLEAN);
CREATE INDEX index ON index (unique, explain);
INSERT INTO index VALUES (1, 'a', TRUE);
SELECT unique, explain, reindex FROM index;
.schema index
