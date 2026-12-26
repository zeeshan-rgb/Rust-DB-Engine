@echo off
rem Puts the demo back to its beginning (docs/DEMO_GUIDE.md): deletes the demo database, its
rem history, backups and copy IN THIS FOLDER, and builds the database again. About 20 seconds.
setlocal
cd /d "%~dp0"
if not exist ..\rustdb.exe (
    echo rustdb.exe must be in the folder above this one: %~dp0..
    exit /b 1
)
if not exist setup.sql (
    echo setup.sql is missing in %~dp0
    exit /b 1
)
for %%f in (shop copy before) do (
    if exist %%f.rdb del %%f.rdb
    if exist %%f.rdb (
        echo %%f.rdb is still open: stop the RustDB windows with Ctrl+C first.
        exit /b 1
    )
    if exist %%f.rdb-wal del %%f.rdb-wal
)
if exist history rmdir /s /q history
if exist backups rmdir /s /q backups
mkdir backups
echo Building the shop with 100,000 orders ...
..\rustdb.exe sql shop.rdb -c ".read setup.sql" || exit /b 1
echo Ready.
