# Looking After a Database

Going back to any moment, copies on other computers and taking over:
[operations guide](../phase14/OPERATIONS_GUIDE.md).

## Backups

**A database nobody is using:**

```text
rustdb backup shop.rdb D:\backups\shop-monday.rdb
```

**A database that is served**: tell the server where backups go when you start it. It can
also make them by itself:

```text
rustdb serve shop.rdb --backup-dir D:\backups --backup-every 24h --keep 7
```

An administrator can ask for one at any time in `rustdb connect`, while everybody works:

```sql
BACKUP;                      -- shop-20261226-140307.rdb (the time is UTC)
BACKUP TO 'before-cleanup';  -- before-cleanup.rdb
```

A backup is one complete database file. Every one is read and checked completely before it
gets its name; a file ending in `.partial` is an unfinished one and can be deleted.

`--keep 7` deletes the older ones of the backups *named after the time*, after each
automatic backup. Backups you named yourself, and all other files, stay.

**A backup plan:**

1. Let the server make backups by itself, as often as you can bear to lose work: after a
   disaster, everything since the last backup is gone.
2. Copy them to another disk or computer. A folder on the same disk is lost with the disk.
   RustDB does not do this for you.
3. Look at `SHOW STATUS` now and then: `last backup` tells whether the last one worked.
4. Try a restore once, before you need it.

A backup holds everything, password hashes included, and is not encrypted. Let nobody else
read the folder.

## Restoring

```text
rustdb restore D:\backups\shop-monday.rdb shop-restored.rdb
```

This checks the backup and makes a new database from it. It never overwrites one. To put it
in the place of the old database, stop the server, move away the old `shop.rdb` **and**
`shop.rdb-wal`, and restore to `shop.rdb`. Never copy a file over a database by hand.

If the backup was made by an older RustDB, the command says so: run `rustdb upgrade` on the
restored file. If the backup is on write-protected storage, copy it to a disk first.

## A script instead of a file

```text
rustdb dump shop.rdb shop.sql
rustdb sql new.rdb < shop.sql
```

The script holds tables, rows and indexes, but **no users and rights**. The second line
is for the Windows command prompt or a Linux shell; PowerShell has no `<`, and its `>` can
change the encoding of a text, so give the script's name as in the first line. For a served
database, dump a backup of it.

## Getting space back

A database file never gets smaller by itself: the space of deleted rows is used again by
later rows of the same pages only. After deleting a lot:

```text
rustdb compact shop.rdb
```

Stop the server first. It needs disk space for a second copy, and memory for the rows of
the largest table. If it is interrupted, the database is as before.

## Watching a server

```sql
SHOW STATUS;
SHOW SESSIONS;
STOP SESSION 12;
```

`SHOW SESSIONS` tells who is connected, who has a transaction open (nobody else can change
anything meanwhile) and how long the running statement has taken. `STOP SESSION` ends one:
its statement stops and its open transaction is rolled back. These statements never wait
behind the long one you are looking for.

## Starting with the computer

**Linux (systemd):** `/etc/systemd/system/rustdb.service`, then
`systemctl enable --now rustdb`:

```ini
[Unit]
Description=RustDB
After=network.target

[Service]
User=rustdb
ExecStart=/usr/local/bin/rustdb serve /var/lib/rustdb/shop.rdb --backup-dir /var/backups/rustdb --backup-every 24h --keep 7
KillSignal=SIGTERM
TimeoutStopSec=30
Restart=on-failure

[Install]
WantedBy=multi-user.target
```

The user `rustdb` must exist, own both folders, and be the only one who can read them.

**Windows (Task Scheduler):** make a task with the trigger *At startup*, *Run whether user
is logged on or not*, and the action `C:\rustdb\rustdb.exe` with the arguments
`serve C:\data\shop.rdb --backup-dir D:\backups --backup-every 24h --keep 7`. On the
Settings page, untick *Stop the task if it runs longer than*. Ending the task kills the
server; nothing that was committed is lost, and the next start recovers by itself.

Neither of the two has been tried by us on a real installation yet.
