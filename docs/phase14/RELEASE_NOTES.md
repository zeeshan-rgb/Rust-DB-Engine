RustDB is a relational database written from scratch in Rust, with a storage format, SQL engine,
indexes and transactions of its own.

**New in 2.0.1**

- Studio says when its session had ended, for example after a restart of the server. In 2.0.0 the
  first Run after it was dropped without a word, and the old result stayed on the screen.
- A user guide from the first database to backups and copies, and a guide for a 15-minute demo:
  `docs/USER_GUIDE.md` and `docs/DEMO_GUIDE.md`.

The file format is that of 2.0.0: just replace the program.

**New in 2.0.0**

- A copy of the database on another computer that follows the first (`rustdb follow`) and can
  take over (`PROMOTE`).
- `rustdb restore --history --until`: the database as it was at any moment since a backup.
- A long SELECT no longer makes everybody else wait.
- Every reader of files and messages is fuzzed.

**Files of versions before 2.0** need `rustdb upgrade FILE` once; make a backup first. Servers
and clients must both be 2.0.x.

**Know before you use it**

- One server accepts changes, one change at a time; copies only read. Nothing takes over by
  itself.
- Files, history and backups are not encrypted on disk.
- Nobody outside the project has examined its security: do not put it directly on the internet.
- It has not been used for real work over a long time yet. Keep backups.

The programs are not signed, so Windows may warn when you start one. `SHA256SUMS` lets you
check the download. Start with `docs/USER_GUIDE.md`.
