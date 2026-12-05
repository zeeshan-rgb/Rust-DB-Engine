-- NULL logic, NULL ordering and the stable sort.
CREATE TABLE t (k INTEGER, flag BOOLEAN, label TEXT);
INSERT INTO t VALUES
    (2, TRUE, 'b1'),
    (NULL, FALSE, 'n1'),
    (1, NULL, 'a1'),
    (2, FALSE, 'b2'),
    (NULL, TRUE, 'n2'),
    (1, TRUE, 'a2');

-- NULL first ascending, last descending; equal keys keep insertion order.
SELECT label FROM t ORDER BY k;
SELECT label FROM t ORDER BY k DESC;
SELECT label FROM t ORDER BY flag, k DESC;

-- Comparisons with NULL are NULL, and WHERE keeps only TRUE.
SELECT label FROM t WHERE k = NULL;
SELECT label FROM t WHERE k <> 1;
SELECT label FROM t WHERE NOT (k <> 1);
SELECT label FROM t WHERE k IS NULL;

-- Three-valued AND / OR.
SELECT label, flag AND k = 2, flag OR k = 2 FROM t;
SELECT NULL AND FALSE, NULL AND TRUE, NULL OR TRUE, NULL OR FALSE, NOT NULL FROM t LIMIT 1;

-- Arithmetic with NULL, and NULL wins over division by zero.
SELECT k + 1, k * NULL, NULL / 0, k IS NULL FROM t ORDER BY k LIMIT 3;
