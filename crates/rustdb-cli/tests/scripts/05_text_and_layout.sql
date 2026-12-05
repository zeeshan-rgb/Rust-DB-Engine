-- How the shell reads input: comments, statements over several lines, several
-- statements on one line, semicolons inside strings, and a last statement without ';'.
CREATE TABLE words (w TEXT, n INTEGER); -- a comment after a statement
INSERT INTO words VALUES ('semi;colon', 1), ('it''s', 2), ('-- not a comment', 3);
INSERT INTO words VALUES ('two
lines', 4), ('ünïcödé ✓', 5);
INSERT INTO words VALUES ('', 6); INSERT INTO words VALUES (NULL, 7);
   -- an indented comment line
SELECT
    w,
    n
FROM words
ORDER BY n;
SELECT n, w = '' FROM words WHERE w IS NULL OR w = '' ORDER BY n;
SELECT COUNT FROM words;
SELECT n FROM words WHERE n > 5
