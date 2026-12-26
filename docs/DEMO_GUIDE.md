# RustDB Demo Guide

A live demo in 15 minutes: what to type, what appears, and what to say. It ends with a server that is
killed, rows that come back from the past, and a copy that takes over. Every step was run on Windows
with version 2.0.1; times differ from computer to computer.

**Only 5 minutes?** Do parts 1, 3, 5 and 6.

| Part | Minutes | Shows |
|---|---|---|
| [1. Questions](#part-1-questions-2-min) | 2 | Studio, SQL over 100,000 orders |
| [2. Search](#part-2-search-2-min) | 2 | Words, JSON, similar things |
| [3. Speed](#part-3-speed-2-min) | 2 | An index: about 100 times faster |
| [4. Rules](#part-4-rules-2-min) | 2 | The database refuses nonsense |
| [5. Kill it](#part-5-kill-it-2-min) | 2 | Nothing confirmed is lost |
| [6. Back in time](#part-6-back-in-time-2-min) | 2 | Undo a deleted table's rows |
| [7. A copy takes over](#part-7-a-copy-takes-over-3-min) | 3 | Work goes on without the main server |

## Before the demo

**Once:** have `rustdb.exe` in `D:\RustDB` ([user guide](USER_GUIDE.md#2-get-the-program)). Copy the
two files of the folder [`docs/demo`](demo), `setup.sql` and `reset.cmd`, to `D:\RustDB\demo`.

**Before every demo:** stop all RustDB windows, then build the database fresh. This deletes what the
last demo left in that folder:

```powershell
cd D:\RustDB\demo
```

```powershell
.\reset.cmd
```

It ends with `Ready.` Then start the server in this window, **window 1**:

```powershell
..\rustdb.exe serve shop.rdb --web-port 4748 --history history --backup-dir backups --statement-timeout 300
```

Open **window 2**, a second PowerShell, and go to the same folder:

```powershell
cd D:\RustDB\demo
```

Open <http://127.0.0.1:4748/> in the browser. Make the letters large (Ctrl and +), and put the windows
side by side.

- [ ] Studio lists `customers`, `orders` and `products`
- [ ] Window 1 shows no error
- [ ] Notifications are off, and no other RustDB runs

**To begin, say:** "This is a database written from scratch in Rust. The file format, the SQL, the
indexes, the recovery after a crash: all of it is its own, with no other database inside. It is one
program file of 10 MB. This is a small online shop with 100,000 orders."

## Part 1: Questions (2 min)

In Studio, click **products** on the left. Then paste this and press Ctrl+Enter:

```sql
SELECT p.name, SUM(o.amount) AS sold, ROUND(SUM(o.amount * p.price), 2) AS revenue
FROM orders o JOIN products p ON p.id = o.product
GROUP BY p.name ORDER BY revenue DESC LIMIT 5;
```

**You see** the Office Chair first, with about 6.2 million.

**Say:** "It joined 100,000 orders with the products and added everything up, in under a second."

## Part 2: Search (2 min)

```sql
SELECT name, about FROM products WHERE MATCH(about, 'water*');
```

**You see** four products, whose texts say `waterproof` or `water`.

```sql
SELECT name, JSON_TEXT(facts, '$.colour') AS colour, JSON_GET(facts, '$.sizes') AS sizes
FROM products WHERE JSON_LENGTH(facts, '$.sizes') > 0;
```

**Say:** "Products differ: shoes have sizes, lamps have watts. That goes into a JSON column."

```sql
SELECT p.name, ROUND(COSINE_DISTANCE(p.style, q.style), 3) AS distance
FROM products p CROSS JOIN products q
WHERE q.name = 'Hiking Boots' AND p.id <> q.id ORDER BY distance LIMIT 3;
```

**You see** Head Torch, Trail Backpack and Rain Jacket.

**Say:** "What fits hiking boots? Nobody linked these. Each product has a few numbers for its style, and
the database finds the nearest. AI search works the same way, with numbers from a model. Here I made
them up by hand."

## Part 3: Speed (2 min)

In **window 2**:

```powershell
..\rustdb.exe connect
```

```sql shell
.timer on
SELECT * FROM orders WHERE customer = 1234 ORDER BY id LIMIT 5;
EXPLAIN SELECT * FROM orders WHERE customer = 1234;
```

**You see** about 100 milliseconds, and `Scan orders` in the plan.

**Say:** "For 50 orders it read all 100,000. Now an index, like the one at the back of a book."

```sql shell
CREATE INDEX orders_by_customer ON orders (customer);
SELECT * FROM orders WHERE customer = 1234 ORDER BY id LIMIT 5;
SELECT * FROM orders WHERE customer = 1234 ORDER BY id LIMIT 5;
EXPLAIN SELECT * FROM orders WHERE customer = 1234;
```

**You see** the same rows, the second time in less than a millisecond, and `IndexScan` in the plan. Leave with `.quit`.

## Part 4: Rules (2 min)

In Studio:

```sql
CREATE TRIGGER stock_check AFTER UPDATE ON products WHEN new.stock < 0 DO RAISE 'not enough in stock';
```

Now somebody wants 50 of the 12 office chairs:

```sql refused
UPDATE products SET stock = stock - 50 WHERE name = 'Office Chair';
```

**You see** `not enough in stock`.

```sql
SELECT name, stock FROM products WHERE name = 'Office Chair';
```

**You see** still 12. **Say:** "The rule is in the database, so no program can forget it."

## Part 5: Kill it (2 min)

**Say:** "Now the worst case. One order is confirmed; another change is half done; and the server dies."

In **window 2**, the confirmed order:

```powershell
..\rustdb.exe connect -c "INSERT INTO orders VALUES (200001, 1, 7, 2)"
```

In Studio, a change that is **not** committed. The red bar appears:

```sql open
BEGIN;
DELETE FROM customers;
SELECT COUNT(*) AS customers FROM customers;
```

**You see** 0 customers. Now, in **window 2**, kill the server without warning:

```powershell
Stop-Process -Force -Id (Get-NetTCPConnection -LocalPort 4747 -State Listen).OwningProcess
```

Window 1 is back at its prompt. Start the server there again (arrow up, Enter):

```powershell
..\rustdb.exe serve shop.rdb --web-port 4748 --history history --backup-dir backups --statement-timeout 300
```

In **window 2**:

```powershell
..\rustdb.exe connect -c "SELECT * FROM orders WHERE id = 200001; SELECT COUNT(*) AS customers FROM customers"
```

**You see** the confirmed order, and all 2,000 customers.

Then **reload the page** in Studio (F5), so that the old "0 customers" is gone from the screen.

**Say:** "What was confirmed is there. What was half done is gone, as if it had never happened. There was
nothing to repair." If asked: a test killed RustDB 303 times in ten minutes and lost none of 229,036
confirmed changes.

## Part 6: Back in time (2 min)

In **window 2**, one after the other. First a backup, then a sale after it, and the time:

```powershell
..\rustdb.exe connect -c "BACKUP TO 'morning'"
```

```powershell
..\rustdb.exe connect -c "INSERT INTO orders VALUES (200002, 1, 4, 1)"
```

```powershell
Start-Sleep 2; $safe = (Get-Date).ToUniversalTime().ToString("yyyy-MM-dd HH:mm:ss") + "Z"; $safe; Start-Sleep 2
```

**Say:** "And now the classic: a DELETE without WHERE."

```powershell
..\rustdb.exe connect -c "DELETE FROM orders"
```

It takes 10 to 20 seconds, longer if the computer is busy: say what just went wrong. **You see** `100002 rows affected`.
(If you skipped part 5, all numbers here are lower by one.) Then bring back the moment before, into a new file:

```powershell
..\rustdb.exe restore backups\morning.rdb before.rdb --history history --until $safe
```

```powershell
..\rustdb.exe sql before.rdb -c "SELECT COUNT(*) AS orders FROM orders; SELECT * FROM orders WHERE id = 200002"
```

**You see** all 100,002 orders, also the one that was sold **after** the backup.

**Say:** "Not last night's backup: the exact moment. And the server never stopped."

## Part 7: A copy takes over (3 min)

Open **window 3**, a third PowerShell:

```powershell
cd D:\RustDB\demo
```

```powershell
..\rustdb.exe follow copy.rdb --from 127.0.0.1:4747 --port 4750
```

**Say:** "This could be a computer in another building. It fetched the whole database, and now follows."
In **window 2**, change something on the main server, and look at the copy:

```powershell
..\rustdb.exe connect -c "INSERT INTO customers VALUES (3001, 'Grace', 'Oslo')"
```

```powershell
..\rustdb.exe connect :4750 -c "SELECT * FROM customers WHERE id > 3000"
```

**You see** Grace on the copy. The copy accepts no changes of its own:

```powershell refused
..\rustdb.exe connect :4750 -c "INSERT INTO customers VALUES (3002, 'Linus', 'Rome')"
```

**Say:** "Now the main computer burns down."

```powershell
Stop-Process -Force -Id (Get-NetTCPConnection -LocalPort 4747 -State Listen).OwningProcess
```

```powershell
..\rustdb.exe connect :4750 -c "PROMOTE"
```

```powershell
..\rustdb.exe connect :4750 -c "INSERT INTO customers VALUES (3002, 'Linus', 'Rome'); SELECT * FROM customers WHERE id > 3000"
```

**You see** Grace and Linus. **Say:** "One command, and work goes on."

**To end, say:** "One file, no installation, and it does not lose what it confirmed. Thank you."

## After the demo

Ctrl+C in window 3. `reset.cmd` puts everything back for the next time.

## If something goes wrong

| You see | Do this |
|---|---|
| `shop.rdb is still open` from `reset.cmd` | Ctrl+C in the other RustDB windows |
| `cannot listen on` | An old server still runs. Stop it, or restart the computer before the demo |
| `cannot connect` | Is the server in window 1 running? |
| Studio shows an old result after the kill | Start the server first, then reload the page (F5) |
| `already exists` at `restore` or `BACKUP` | You repeat a step: write `before2.rdb` or `'morning2'` |
| `is no time like` at `restore` | `$safe` is known only in the window where you set it: use window 2 |
| You are lost | Stop all windows, `reset.cmd`, and go to the part you want: each works on a fresh database, but part 7 needs the server with `--history` |

## Questions you may get

- **Is it better than PostgreSQL or SQLite?** No, and it does not claim to be. Those have decades of
  use behind them. This one is small enough to understand completely.
- **Is there another database inside?** No. Libraries are used for encryption, password hashing and
  reading certificates, not for storing, SQL, indexes or transactions.
- **How was it tested?** 661 automatic tests on Windows and Linux, random and damaged input after every
  change, simulated power failures at every single write, and deliberate mistakes in the code to see
  whether the tests notice.
- **How large can it get?** The format allows 16 TB. It has been tried with some hundred megabytes, not
  more.
- **How many can work with it?** Many can read. Changes happen one after the other; about 400 separate
  ones per second on the laptop it was measured on, far more rows when several go into one.
- **Can it run on the internet?** Not directly. Passwords, rights and encryption are there, but nobody
  outside the project has examined them.
- **Does it take over by itself?** No, a person decides. With only two computers, both could believe
  that they are in charge.
