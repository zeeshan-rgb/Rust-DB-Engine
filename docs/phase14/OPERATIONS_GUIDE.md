# Copies, Any Moment Again, and Fewer Surprises

For who runs a RustDB server. Backups, watching and starting with the computer are in the
[administrator's guide](../phase11/ADMIN_GUIDE.md).

## Keeping a history

```text
rustdb serve shop.rdb --backup-dir D:\backups --backup-every 24h --keep 7 ^
    --history E:\shop-history --keep-history 8d
```

Every change is now also kept in the history folder, for 8 days here (7 if you do not say).
It is needed for both things below.

- **Put it on another disk than the database**, if you can: then a broken disk takes only one
  of them.
- **Keep it longer than the time between two backups**, or there are moments you cannot get
  back to.
- A change takes a few hundred bytes to a few kilobytes: see the [benchmark](BENCHMARKS.md).
- **If the folder cannot be written** (disk full), the server refuses all changes and says
  why. Reading goes on. When there is room again, it goes on by itself.
- It holds everything, password hashes included, and is not encrypted. Let nobody else read
  the folder.
- Do not change the database without `--history` in between: the history then has a gap, and
  nothing can be brought across it. RustDB says so. Make a new backup.

## Any moment again

Somebody deleted the wrong rows at 14:10. The last backup is from last night:

```text
rustdb restore D:\backups\shop-20261226-010000.rdb shop-1409.rdb ^
    --history E:\shop-history --until "2026-12-26 14:09 +05:30"
```

`shop-1409.rdb` is the database as it was then. The running server is not disturbed, and
nothing existing is changed. Take what you need from the new file, or put it in the old one's
place as described in the administrator's guide.

- The time needs a zone: `Z` for UTC, or the hours ahead of UTC such as `+05:30`. `10m`, `2h`
  or `1d` mean that long ago. RustDB does not know the time zone of your computer.
- Without `--until` you get the last commit in the history: this is for a lost database file.
- The backup must be older than the moment, and from the same database. After
  `rustdb compact`, `rustdb upgrade`, `restore` or `PROMOTE` a new history begins: **make a
  backup right after them.**
- The times are those of the server's clock. If that was wrong, so are they.
- **Try it once** before you need it.

## A copy on another computer

On the main server there must be an administrator, a certificate and a history:

```text
rustdb serve shop.rdb --listen 0.0.0.0 --tls-cert cert.pem --tls-key key.pem ^
    --history E:\shop-history
```

On the other computer:

```text
rustdb follow shop-copy.rdb --from dbserver --ca cert.pem --user root --password-file pw.txt
```

The first time it fetches the whole database; then it follows, usually less than a second
behind. If the connection breaks, or either side is started again, it goes on by itself.

- Clients can connect to the copy and read; it takes the options of `rustdb serve`, such as
  `--listen` and `--backup-dir`. Changes are refused. Users and rights are the main server's.
- `SHOW STATUS` tells on both sides how it is going. **Look at it now and then**, on the copy
  at the line `follows ...`: a copy that stopped following does not help you.
- If the copy was away longer than the history is kept, it says that LSNs are missing. Stop
  it, move its file and log away, and start it again: it fetches everything anew.
- A copy is **no backup**: a wrong `DELETE` reaches it within a second.
- What was committed on the main server in its last moment may not have reached the copy.

### The main server is lost

1. **Make sure that it is really off, and stays off.** If it still runs and clients still
   reach it, both accept changes, and you have two different databases. RustDB cannot
   prevent that, and cannot join them again.
2. On the copy, as an administrator: `PROMOTE;`
3. Send your programs to the copy's address.
4. Start it again as `rustdb serve shop-copy.rdb ... --history ...` when it suits, and make a
   backup. Only then is there a history, and only then can new copies follow it.
5. The old server's file does not fit any more. When the computer is back, make it a copy of
   the new main server, with a new file name.

### Changing over on purpose

Stop all programs that change data. Wait until `SHOW STATUS` on the main server says
`up to date` for the copy. Stop the main server. Then go on with step 2 above.

## Long queries

A long SELECT now lets others go in between, about every 10 ms. It still sees the state it
began with, and takes longer itself while others are busy. Not so for a long UPDATE or DELETE,
CREATE INDEX, or a query inside `BEGIN ... COMMIT`: those make everybody wait. Run them
when few people work, or read long reports from a copy.

## Upgrading from an older RustDB (file format 6 and below)

1. Stop the server. `rustdb backup old.rdb before-upgrade.rdb` **with the old program.**
2. `rustdb upgrade old.rdb` with the new one.
3. Upgrade all clients too: the network protocol has a new version, and old and new programs
   refuse each other with a message.

## What RustDB does not do

- One computer accepts changes; copies only read. Nothing takes over by itself.
- A database is as large as one computer can hold, and one change happens at a time.
- History, backups and copies are not encrypted on the disk: use the disk encryption of the
  computer.
- Nobody outside the project has examined its security. Do not put it directly on the
  internet.
