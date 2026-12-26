# RustDB for Python

A client for a RustDB server (`rustdb serve shop.rdb`). It follows Python's DB-API 2.0
(PEP 249), and needs Python 3.9 or later and nothing else.

```python
import rustdb

with rustdb.connect() as db:                      # 127.0.0.1:4747
    db.execute("CREATE TABLE people (id INTEGER PRIMARY KEY, name TEXT)")
    db.execute("INSERT INTO people VALUES (?, ?)", (1, "O'Brien"))
    db.commit()
    for id, name in db.execute("SELECT id, name FROM people WHERE id < ?", (10,)):
        print(id, name)
```

- **Values go where the question marks are.** Never paste them into the SQL yourself.
- **Changes are saved by `commit()`.** The first INSERT, UPDATE or DELETE opens a
  transaction; until it ends, nobody else can change the database. Leaving `with` commits,
  or rolls back after an error, and closes the connection. `connect(autocommit=True)` saves
  every statement at once instead.
- **Users:** `connect("db.example", user="ann", password="...", ca="server.pem")`. A password
  is never sent to another computer unencrypted.
- **Types:** `int`, `float`, `str`, `bool` and `None`; a `dict` or `list` goes into a JSON
  column, and a list of numbers into a VECTOR. They come back the same way.
- **From another thread,** `db.cancel()` stops the running statement.

It is not on PyPI yet. Install it from a copy of the repository:

```text
pip install ./sdk/python
```

Tests: `python -m unittest discover -s sdk/python/tests` after `cargo build`.
