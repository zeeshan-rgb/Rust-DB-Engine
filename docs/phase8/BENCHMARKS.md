# Phase 8 — Benchmark

Made with `cargo run --release -p rustdb-execution --example plan_bench` on 2026-12-23,
on one laptop (Intel Core i7-8565U, 16 GB, Windows 11), cache of 256 pages. Single runs
vary a lot. **Preliminary:** measured before conditions that can fail were moved last;
to be run again before the phase is approved.

"best" is the fastest plan found among at most 40 plans drawn at random. Left out are
nested loops and plans estimated at more than 20 times the chosen plan's cost, so "best"
relies partly on the estimates. The constants in `src/cost.rs` come from an earlier run
of the first table.

    step             microseconds   in scanned rows
    SCAN_ROW                0.562              1.00
    SCAN_PAGE              22.233             39.55
    LOOKUP                 28.450             50.60
    INDEX_ROW               2.687              4.78
    PAGE_IN_MEMORY          0.200              0.36
    PAGE_FROM_FILE         34.532             61.42
    TEST                    0.077              0.14
    HASH_BUILD              0.796              1.42
    HASH_PROBE              0.519              0.92
    PAIR                    0.344              0.61
    GROUP                   0.465              0.83
    SORT                    0.064              0.11
    TOP                     0.201              0.36
    PROJECT                 0.252              0.45

     chosen ms   best ms  ratio  Phase 7 ms  plans  query
          0.08      0.09   0.90        0.10      1  SELECT * FROM orders WHERE id = 4242
          0.40      0.40   0.99        0.54      1  SELECT * FROM orders WHERE customer = 77
          3.41      2.80   1.22        6.03      1  SELECT * FROM orders WHERE id >= 30000 AND id < 30500
        135.75    140.86   0.96      260.54      2  SELECT * FROM orders WHERE id >= 25000
          1.50      1.54   0.98        1.51      1  SELECT * FROM orders WHERE amount < 50
         94.72    109.95   0.86      236.01      2  SELECT * FROM orders WHERE amount < 1000
         84.38     92.46   0.91     1594.48      1  SELECT * FROM orders WHERE amount >= 0
          0.38      0.38   0.99       68.08      1  SELECT * FROM orders WHERE id IN (5, 700, 41000, 9, 12345)
          0.68      0.68   1.00        1.10      2  SELECT * FROM items WHERE product = 7
          0.07      0.08   0.95      130.70      1  SELECT * FROM orders ORDER BY amount DESC LIMIT 10
         98.11     92.86   1.06      117.31      3  SELECT * FROM orders ORDER BY amount LIMIT 5000
         72.67     63.52   1.14       85.70      2  SELECT * FROM orders ORDER BY note LIMIT 10
          0.12      0.12   0.99       50.74      1  SELECT MIN(amount), MAX(amount) FROM orders
          0.19      0.42   0.46      111.12      2  SELECT * FROM orders o JOIN customers c ON o.customer = c.id WHERE c.id = 5
         24.55     21.39   1.15      125.28      8  SELECT * FROM orders o JOIN customers c ON o.customer = c.id WHERE c.city = 'city 7'
        240.65    246.06   0.98      333.58      4  SELECT * FROM orders o JOIN customers c ON o.customer = c.id
          5.74      6.64   0.86      708.98      2  SELECT * FROM items i JOIN orders o ON i.order_id = o.id WHERE o.customer = 9
        810.88    684.12   1.19     1547.29      8  SELECT c.city, COUNT(*) FROM items i JOIN orders o ON i.order_id = o.id JOIN customers c ON o.customer = c.id JOIN products p ON i.product = p.id WHERE p.kind = 3 AND c.vip GROUP BY c.city
          7.75      7.91   0.98     1464.69      1  SELECT * FROM products p JOIN items i ON i.product = p.id JOIN orders o ON o.id = i.order_id JOIN customers c ON c.id = o.customer WHERE c.id = 12
          0.57      0.59   0.96      344.21      2  SELECT * FROM orders o JOIN items i ON i.order_id = o.id LIMIT 10
          0.60      0.64   0.93     1089.53      1  SELECT * FROM orders o JOIN items i ON i.order_id = o.id ORDER BY o.amount LIMIT 10
         38.25     35.00   1.09      321.88      1  SELECT * FROM customers c LEFT JOIN orders o ON o.customer = c.id AND o.amount < 100
    worst ratio: 1.22
