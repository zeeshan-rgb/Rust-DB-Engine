-- Expression rules: precedence, integer division, text order, early stopping.
CREATE TABLE n (a INTEGER, b INTEGER, s TEXT);
INSERT INTO n VALUES (7, 2, 'apple'), (-7, 2, 'Apple'), (9, 0, 'banana'), (0, 5, 'äpfel');

SELECT a + b * 3, (a + b) * 3, a - b - 1, -a, - -a FROM n WHERE b <> 0 ORDER BY a;
-- Division truncates toward zero.
SELECT a / b, -a / b FROM n WHERE b <> 0 ORDER BY a;
-- The guard stops the division by zero on the row where b = 0.
SELECT s FROM n WHERE b <> 0 AND a / b > 1;
SELECT s FROM n WHERE b = 0 OR a / b < 0 ORDER BY s;
-- Text compares byte by byte: upper case before lower case, and 'ä' after 'z'.
SELECT s FROM n ORDER BY s;
SELECT s, s < 'b', s = 'apple' FROM n ORDER BY s;
-- FALSE sorts before TRUE.
SELECT FALSE < TRUE, TRUE < FALSE, FALSE = FALSE FROM n LIMIT 1;
-- Comparisons of booleans and literals in the select list.
SELECT TRUE = (a > 0), 'x' <> 'y', 3 >= 3 FROM n LIMIT 1;
-- The smallest and largest integers.
SELECT -9223372036854775808, 9223372036854775807 FROM n LIMIT 1;
