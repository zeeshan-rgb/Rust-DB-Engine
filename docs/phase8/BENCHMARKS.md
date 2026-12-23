# Phase 8 — Benchmark

Made with `cargo run --release -p rustdb-execution --example plan_bench` on 2026-12-24,
on one laptop (Intel Core i7-8565U, 16 GB, Windows 11), cache of 256 pages. Times on this
machine vary by a factor of up to 2 between runs, so read them as orders of magnitude.

Tables: customers 1,000 rows, products 500, orders 50,000, items 100,000, with indexes on
their ids and foreign keys and on `orders.amount`; ANALYZE after loading.

## 1. Queries

"Best" is the fastest plan found among up to 40 different plans drawn at random. Left out
are nested loops and plans estimated at more than 20 times the chosen plan's cost (they
could run for minutes), so the comparison relies partly on the estimates it checks.
"Phase 7" is the plan without the optimizer, on the same build.

| Query | Phase 7 ms | Chosen ms | Best ms | Chosen / best |
|---|---:|---:|---:|---:|
| `SELECT * FROM orders WHERE id = 4242` | 0.11 | 0.10 | 0.10 | 0.95 |
| `SELECT * FROM orders WHERE customer = 77` | 0.36 | 0.33 | 0.47 | 0.70 |
| `SELECT * FROM orders WHERE id >= 30000 AND id < 30500` | 2.10 | 2.32 | 2.27 | 1.02 |
| `SELECT * FROM orders WHERE id >= 25000` | 136.07 | 99.37 | 80.09 | 1.24 |
| `SELECT * FROM orders WHERE amount < 50` | 1.36 | 0.96 | 1.12 | 0.86 |
| `SELECT * FROM orders WHERE amount < 1000` | 236.95 | 117.87 | 95.68 | 1.23 |
| `SELECT * FROM orders WHERE amount >= 0` | 3177.76 | 143.44 | 144.07 | 1.00 |
| `SELECT * FROM orders WHERE id IN (5, 700, 41000, 9, 12345)` | 119.05 | 0.59 | 0.45 | 1.31 |
| `SELECT * FROM items WHERE product = 7` | 1.69 | 1.53 | 1.70 | 0.90 |
| `SELECT * FROM orders ORDER BY amount DESC LIMIT 10` | 242.55 | 0.09 | 0.10 | 0.97 |
| `SELECT * FROM orders ORDER BY amount LIMIT 5000` | 214.91 | 121.67 | 172.60 | 0.70 |
| `SELECT * FROM orders ORDER BY note LIMIT 10` | 110.17 | 80.22 | 76.80 | 1.04 |
| `SELECT MIN(amount), MAX(amount) FROM orders` | 89.52 | 0.13 | 0.13 | 1.00 |
| `SELECT * FROM orders o JOIN customers c ON o.customer = c.id WHERE c.id = 5` | 203.42 | 0.49 | 0.26 | 1.89 |
| `SELECT * FROM orders o JOIN customers c ON o.customer = c.id WHERE c.city = 'city 7'` | 242.11 | 37.06 | 30.70 | 1.21 |
| `SELECT * FROM orders o JOIN customers c ON o.customer = c.id` | 343.59 | 158.25 | 193.55 | 0.82 |
| `SELECT * FROM items i JOIN orders o ON i.order_id = o.id WHERE o.customer = 9` | 1103.38 | 5.69 | 5.94 | 0.96 |
| `SELECT c.city, COUNT(*) FROM items i JOIN orders o ON i.order_id = o.id JOIN customers c ON o.customer = c.id JOIN products p ON i.product = p.id WHERE p.kind = 3 AND c.vip GROUP BY c.city` | 2491.83 | 1059.50 | 932.40 | 1.14 |
| `SELECT * FROM products p JOIN items i ON i.product = p.id JOIN orders o ON o.id = i.order_id JOIN customers c ON c.id = o.customer WHERE c.id = 12` | 2102.45 | 8.95 | 8.49 | 1.05 |
| `SELECT * FROM orders o JOIN items i ON i.order_id = o.id LIMIT 10` | 456.27 | 0.55 | 0.55 | 1.00 |
| `SELECT * FROM orders o JOIN items i ON i.order_id = o.id ORDER BY o.amount LIMIT 10` | 1410.13 | 0.66 | 0.63 | 1.06 |
| `SELECT * FROM customers c LEFT JOIN orders o ON o.customer = c.id AND o.amount < 100` | 327.50 | 39.33 | 45.87 | 0.86 |

The goal of the design (§10) was at most 2. For the two ratios above 1.3 (`id IN` and
`c.id = 5`) the chosen and the best plan are the *same* plan, timed twice: the ratio is
noise at less than a millisecond. All others are at 1.24 or less.

## 2. Cost constants

What each kind of step takes alone. "Used" is the constant in `src/cost.rs`, rounded from
an earlier run of the same program; only the relations between them matter. The small
ones are differences of two large times and can come out as noise, even negative.

| Step | Microseconds | In scanned rows | Used |
|---|---:|---:|---:|
| SCAN_ROW | 1.018 | 1.00 | 1.0 |
| SCAN_PAGE | 30.965 | 30.41 | 34.0 |
| LOOKUP | 49.933 | 49.04 | 44.0 |
| INDEX_ROW | 3.389 | 3.33 | 4.0 |
| PAGE_IN_MEMORY | 0.765 | 0.75 | 0.3 |
| PAGE_FROM_FILE | 47.886 | 47.03 | 50.0 |
| TEST | 0.401 | 0.39 | 0.05 |
| HASH_BUILD | 0.898 | 0.88 | 1.1 |
| HASH_PROBE | 0.390 | 0.38 | 0.7 |
| PAIR | 0.559 | 0.55 | 0.55 |
| GROUP | 1.037 | 1.02 | 0.7 |
| SORT | 0.101 | 0.10 | 0.07 |
| TOP | -0.095 | -0.09 | 0.2 |
| PROJECT | 0.106 | 0.10 | 0.3 |
