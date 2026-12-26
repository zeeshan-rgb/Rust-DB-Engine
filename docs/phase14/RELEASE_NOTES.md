RustDB is a relational database written from scratch in Rust, with a storage format, SQL engine,
indexes and transactions of its own.

**New since the last phase**

- A copy of the database on another computer that follows the first (`rustdb follow`) and can
  take over (`PROMOTE`).
- `rustdb restore --history --until`: the database as it was at any moment since a backup.
- A long SELECT no longer makes everybody else wait.
- Every reader of files and messages is fuzzed.

**Files of older versions** need `rustdb upgrade FILE` once; make a backup first. Servers and
clients must have the same version.

**Know before you use it**

- One server accepts changes, one change at a time; copies only read. Nothing takes over by
  itself.
- Files, history and backups are not encrypted on disk.
- Nobody outside the project has examined its security: do not put it directly on the internet.
- It has not been used for real work over a long time yet. Keep backups.

The programs are not signed, so Windows may warn when you start one. `SHA256SUMS` lets you
check the download. Start with `rustdb --help` and the README.
