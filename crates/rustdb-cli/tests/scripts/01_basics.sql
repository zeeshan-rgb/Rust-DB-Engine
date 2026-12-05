-- Every statement once, and the shell's dot commands.
.tables
CREATE TABLE people (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    age INTEGER,
    active BOOLEAN
);
CREATE TABLE notes (body TEXT);
.tables
.schema
.schema people

INSERT INTO people VALUES (1, 'ada', 36, TRUE), (2, 'bob', NULL, FALSE);
INSERT INTO people (name, id) VALUES ('cy', 3);
INSERT INTO people VALUES (4, 'di', 52, TRUE), (5, 'ed', 17, NULL), (6, 'fay', 29, TRUE);

SELECT * FROM people;
SELECT name, age FROM people WHERE active ORDER BY age DESC;
SELECT name AS who, age + 1 AS next_year, age * 2 FROM people WHERE age IS NOT NULL ORDER BY id LIMIT 3;
SELECT id FROM people ORDER BY name DESC LIMIT 2;
SELECT id FROM people LIMIT 0;

UPDATE people SET age = age + 1 WHERE name = 'ada';
UPDATE people SET active = NOT active WHERE active IS NOT NULL;
UPDATE people SET name = 'nobody' WHERE id > 100;
SELECT id, name, age, active FROM people ORDER BY id;

DELETE FROM people WHERE age < 30;
SELECT id FROM people ORDER BY id;
DELETE FROM people;
SELECT * FROM people;

DROP TABLE notes;
.tables
