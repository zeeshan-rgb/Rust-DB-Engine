-- Phase 7: BEGIN, COMMIT, ROLLBACK; a failed statement inside a transaction; keys
-- moving between rows in one UPDATE.
CREATE TABLE accounts (id INTEGER PRIMARY KEY, owner TEXT NOT NULL, balance INTEGER);
INSERT INTO accounts VALUES (1, 'ann', 100), (2, 'bob', 50), (3, 'cy', 0);

-- Both changes, or neither.
BEGIN;
UPDATE accounts SET balance = balance - 30 WHERE id = 1;
UPDATE accounts SET balance = balance + 30 WHERE id = 2;
COMMIT;
SELECT * FROM accounts ORDER BY id;

BEGIN TRANSACTION;
DELETE FROM accounts WHERE id = 3;
INSERT INTO accounts VALUES (4, 'di', 7);
SELECT id FROM accounts ORDER BY id;
ROLLBACK;
SELECT id FROM accounts ORDER BY id;

-- Tables and indexes made or dropped inside a transaction are rolled back too.
START TRANSACTION;
CREATE TABLE audit (note TEXT);
INSERT INTO audit VALUES ('x');
CREATE INDEX accounts_owner ON accounts (owner);
DROP TABLE accounts;
.tables
ROLLBACK;
.tables
.schema accounts

-- A failed statement is undone on its own; the transaction stays open.
BEGIN;
INSERT INTO accounts VALUES (5, 'ed', 1);
INSERT INTO accounts VALUES (6, 'fay', 1), (1, 'again', 1);
UPDATE accounts SET balance = balance / 0 WHERE id = 5;
INSERT INTO accounts VALUES (7, 'gus', 1);
COMMIT;
SELECT id, owner FROM accounts ORDER BY id;

-- Misuse.
COMMIT;
ROLLBACK;
BEGIN;
BEGIN;
CREATE DATABASE other;
END;
EXPLAIN BEGIN;

-- Keys move between the rows of one UPDATE (refused before Phase 7).
UPDATE accounts SET id = id + 1;
SELECT id, owner FROM accounts ORDER BY id;
UPDATE accounts SET id = id - 1;
UPDATE accounts SET id = 8 - id WHERE id IN (1, 7);
SELECT id, owner FROM accounts ORDER BY id;
-- Still refused: a key a row keeps, or two rows ending with one key.
UPDATE accounts SET id = id + 1 WHERE id < 3;
UPDATE accounts SET id = 9 WHERE id > 2;
CREATE UNIQUE INDEX accounts_owner ON accounts (owner);
SELECT id, owner FROM accounts ORDER BY id;

-- Left open at the end: rolled back.
BEGIN;
DELETE FROM accounts;
