# Phase 12 — Command Line, Studio, SDKs: Design Note

Status: on 2026-12-26 the owner asked for Phases 12 and 13 to be completed, approved and
pushed in one go. The decisions in §2 were therefore taken as recommended, without asking
first.

## 1. Goal and promises

Until now a program could use RustDB only through the `rustdb` command. This phase gives
programs and people the other ways in that the requirements name: a REST API, a Studio in the
browser, a Rust SDK, a Python SDK, and a more useful command line.

1. **One way in.** Whatever the client, its statements go through a session of the server.
   Users, rights, limits, the audit log, `SHOW SESSIONS` and `STOP SESSION` hold for all.
2. **Values are never pasted into SQL.** Every SDK and the REST API take values apart from
   the statement, so that a text from outside cannot become SQL.
3. **A web page from elsewhere cannot use the database** of whoever visits it.

## 2. Decisions

| # | Question | Decision |
|---|---|---|
| D1 | Values in statements | `?` in SQL, replaced after the text was split into tokens, so a value is always one value. Protocol version 2 carries them |
| D2 | Where HTTP lives | In `rustdb serve`, with `--web-port N`; off without it. A web session is an ordinary session of the server |
| D3 | HTTP server | Our own: HTTP/1.1, threads, small and strict. No web framework |
| D4 | JSON | Our own reader and writer in rustdb-common; Phase 13 needs them in the engine too |
| D5 | Logging in over HTTP | A session with a secret token, or a user and password with a single request. No cookies |
| D6 | Studio | One page inside the program: no build tools, nothing loaded from other places |
| D7 | Rust SDK | `rustdb-client`: one `Connection` for a file or a server, typed reading of rows |
| D8 | Python SDK | Pure Python, standard library only, speaks the network protocol, follows DB-API 2.0 |
| D9 | Command line | `rustdb studio`, `connect -c`, `.mode`, `.read`, `.import`, `.timer`; `SHOW TABLES`, `SHOW COLUMNS`, `SHOW INDEXES` |
| D10 | Publishing the SDKs | Not on crates.io or PyPI yet: that needs the owner's accounts |

## 3. REST API

All bodies are JSON in UTF-8. `POST` needs `Content-Type: application/json`.

| Request | Answer |
|---|---|
| `GET /api/v1/status` | `{"server","version","database","login"}`: `login` says whether a user is needed |
| `POST /api/v1/sessions` `{"user","password"}` | 201 `{"token","database","expires_seconds"}` |
| `DELETE /api/v1/sessions` | 204; the session ends, an open transaction is rolled back |
| `POST /api/v1/query` `{"sql","values","max_rows","big_integers_as_text"}` | the results |
| `POST /api/v1/cancel` | 204; stops what the session is running |

The token goes in `Authorization: Bearer TOKEN`. `query` also takes `Authorization: Basic`, or
nothing if the database has no users: it then gets a session for that request only.

    {"results": [{"columns": ["id"], "rows": [[1]]}, {"affected": 2}, {"message": "committed"}],
     "in_transaction": false}

A failed statement adds `"error": {"kind", "message"}`, with the results before it, and the
status: 400 the request or SQL is wrong, 401 not logged in, 403 not allowed, 409 a constraint,
or the session is busy, 410 the session is gone, 503 the database is busy, 504 stopped, 500
the rest.

**Safety.** `Host` must name this computer if the server listens only here (this stops pages
that point their own name at 127.0.0.1); `Origin`, if there is one, must be the server's own;
no CORS answer is ever given; the content type makes browsers ask first. Tokens are 32 random
bytes and end after 15 idle minutes. Headers up to 16 KB, bodies up to 16 MB, by
`Content-Length` only.

## 4. Steps

1. Values, protocol 2, SHOW TABLES/COLUMNS/INDEXES
2. JSON, HTTP server, REST API
3. Studio
4. Rust and Python SDKs
5. Command line
6. Tests, mutation check, guide, documentation

## 5. As built

- All steps are done. The REST API, both SDKs and the shell are tested against real servers on
  Windows and Linux; the Python tests run in CI.
- Studio was looked at by hand in one browser (Chromium), in light and dark, at full and at
  phone width, with and without a login. It has no automatic tests of its own.
- **Not tested:** Studio in Firefox and Safari, or with a screen reader; the web server under
  load or on the open internet.
- Protocol version 3 followed in Phase 13; server and clients must be of one version.
