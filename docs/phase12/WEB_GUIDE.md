# Studio, the REST API and the SDKs

## Studio

```text
rustdb studio shop.rdb
```

opens the database and prints an address, `http://127.0.0.1:4748/`: open it in a browser.
Write SQL and press Ctrl+Enter, or pick a table. The red bar appears while a transaction is
open: until you commit, nothing is saved. *Server* shows who is connected and makes backups
(start with `--backup-dir DIR` for that). Results show their first 1,000 rows.

For a database that programs use too, add the browser to the server:

```text
rustdb serve shop.rdb --web-port 4748
```

Without users, everybody who can use this computer can open Studio, as with `rustdb connect`.
For other computers the same rules hold as for the server: users, a certificate and `--listen`
([security guide](../phase10/SECURITY_GUIDE.md)). A browser accepts the certificate only if
the computer trusts whoever signed it.

## REST API

One request, on a database without users (Linux shell; in `cmd` write `\"` inside `"..."`):

```text
curl http://127.0.0.1:4748/api/v1/query -H "Content-Type: application/json" \
     -d '{"sql": "SELECT * FROM people WHERE id < ?", "values": [10]}'
```

With users, add `-u ann:PASSWORD`. That checks the password each time, which is slow on
purpose; for more than a few requests, start a session:

```text
POST /api/v1/sessions   {"user": "ann", "password": "..."}      -> {"token": "..."}
POST /api/v1/query      Authorization: Bearer TOKEN
POST /api/v1/cancel     Authorization: Bearer TOKEN
DELETE /api/v1/sessions Authorization: Bearer TOKEN
```

`BEGIN ... COMMIT` over several requests needs a session. One not used for 15 minutes ends,
and a transaction in which nothing happens for a minute is rolled back.

- `values` are for the question marks: never build SQL out of texts from outside. A list or an
  object goes into a JSON column, a list of numbers into a VECTOR.
- `"max_rows": 100` leaves out the rest and says how many (`rows_left_out`).
- JavaScript rounds whole numbers beyond 2^53. `"big_integers_as_text": true` sends those as
  texts, and JSON values too.
- Statements run one at a time in a session; a second one meanwhile gets 409.
- All answers and errors: [design, §3](TOOLS_DESIGN.md).

## From Rust and Python

- Rust: [rustdb-client](../../crates/rustdb-client/README.md), for files and servers
- Python: [rustdb](../../sdk/python/README.md), for servers

## In the shell

```text
rustdb connect -c "SELECT COUNT(*) FROM orders"      one command, for scripts
.mode csv                                            also json, table
.import people.csv people                            all rows or none
.read setup.sql
.timer on
```

In CSV an empty field is NULL, and `""` an empty text.
