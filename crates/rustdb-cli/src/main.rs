//! `rustdb` command-line program.

use std::io::{BufWriter, IsTerminal, Write};
use std::path::Path;
use std::process::ExitCode;

use rustdb_catalog::{copy_file, restore, BackupReport, Database, DefinitionKind};
use rustdb_cli::serve::{
    options, run_command, run_shell, Connect, Serve, CONNECT_HELP, FOLLOW_HELP, SERVE_HELP,
    STUDIO_HELP,
};
use rustdb_cli::shell::{Output, Shell, StdOutput};
use rustdb_common::time::{moment, unix_millis, utc};
use rustdb_common::Error;
use rustdb_execution::Session;
use rustdb_storage::{BufferPool, FileKind, LogReport, OsFs, PageType};

const HELP: &str = "\
RustDB - a relational database written in Rust

Usage: rustdb <COMMAND>

Commands:
  create <FILE>   Create a new, empty database file
  info <FILE>     Show the database header and its log
  check <FILE>    Read every page and report damage
  tables <FILE>   List the tables, their columns and their indexes
  upgrade <FILE>  Convert a file of an older format to the current one, adding
                  the write-ahead log and the PRIMARY KEY indexes where they are
                  missing; back the file up first
  backup <FILE> <TARGET>
                  Copy a database that nobody is using to the new file TARGET,
                  and check the copy (served: see rustdb serve --help)
  restore <BACKUP> <FILE> [--history <DIR> [--until <TIME>]]
                  Check a backup and make the new database FILE from it; with the
                  history a server kept in DIR, as it was at TIME, or at the end.
                  TIME is like '2026-12-26 14:05Z', '2026-12-26 19:35 +05:30' or
                  10m (ago)
  dump <FILE> [TARGET]
                  Write the tables, rows and indexes as an SQL script, for
                  rustdb sql, to the new file TARGET or to the screen
  compact <FILE>  Give the space of deleted rows back to the disk; needs room for
                  a second copy, and that nobody uses FILE

info, check, tables, backup and dump write nothing to FILE: changes still in the log (after a
crash) are applied in memory only.
  studio <FILE>   Look at FILE and change it in a browser (rustdb studio --help)
  sql [FILE]      Run SQL against FILE (created if missing): interactive at a
                  terminal, or a script piped in (rustdb sql db.rdb < script.sql);
                  sql FILE -c 'SQL' runs just that
  serve <FILE>    Serve FILE to several programs at once (rustdb serve --help)
  follow <FILE> --from <ADDRESS>
                  Keep a copy of a served database, and serve it for reading
                  (rustdb follow --help)
  connect [ADDRESS]
                  Run SQL on a server (rustdb connect --help)

Options:
  -V, --version   Print version information
  -h, --help      Print this help

Set RUSTDB_LOG=1 to print debug logs.";

/// After what makes a new file of an old one.
const NEW_HISTORY: &str =
    "it begins a new history: make a new backup now, and new copies if you have \
                           any";

/// What the program should do for the given arguments.
#[derive(Debug, PartialEq)]
enum Action {
    Version,
    Help,
    Create(String),
    Info(String),
    Check(String),
    Tables(String),
    Upgrade(String),
    Backup(String, String),
    Restore(String, String),
    /// With the history in this folder, and until when.
    RestoreTo(String, String, String, Option<String>),
    Follow(Vec<String>),
    Dump(String, Option<String>),
    Compact(String),
    Sql(Option<String>, Option<String>),
    Serve(Vec<String>),
    Connect(Vec<String>),
    Studio(Vec<String>),
    Unknown(String),
}

fn parse_args(args: &[String]) -> Action {
    let first = args.first().map(String::as_str);
    let file = args.get(1).cloned();
    match first {
        Some("serve") => return Action::Serve(args[1..].to_vec()),
        Some("follow") => return Action::Follow(args[1..].to_vec()),
        Some("studio") => return Action::Studio(args[1..].to_vec()),
        Some("connect") => return Action::Connect(args[1..].to_vec()),
        _ => {}
    }
    if let Some(command @ ("backup" | "restore")) = first {
        return match &args[1..] {
            [from, to] if command == "backup" => Action::Backup(from.clone(), to.clone()),
            [from, to] => Action::Restore(from.clone(), to.clone()),
            [from, to, options @ ..] if command == "restore" => {
                let (mut history, mut until) = (None, None);
                for option in options.chunks(2) {
                    match option {
                        [name, value] if name == "--history" => history = Some(value.clone()),
                        [name, value] if name == "--until" => until = Some(value.clone()),
                        other => return Action::Unknown(other[0].clone()),
                    }
                }
                match history {
                    Some(history) => Action::RestoreTo(from.clone(), to.clone(), history, until),
                    None => Action::Unknown("--until (needs --history DIR)".into()),
                }
            }
            _ => Action::Unknown(format!("{command} (needs two file names)")),
        };
    }
    if let [sql, file, option, command] = args {
        if sql == "sql" && (option == "-c" || option == "--command") {
            return Action::Sql(Some(file.clone()), Some(command.clone()));
        }
    }
    if first == Some("dump") {
        return match &args[1..] {
            [file] => Action::Dump(file.clone(), None),
            [file, target] => Action::Dump(file.clone(), Some(target.clone())),
            _ => Action::Unknown("dump (needs FILE and perhaps TARGET)".into()),
        };
    }
    if args.len() > 2 {
        return Action::Unknown(args[2].clone());
    }
    match (first, file) {
        (None, _) | (Some("-h" | "--help"), None) => Action::Help,
        (Some("-V" | "--version"), None) => Action::Version,
        (Some("create"), Some(f)) => Action::Create(f),
        (Some("info"), Some(f)) => Action::Info(f),
        (Some("check"), Some(f)) => Action::Check(f),
        (Some("tables"), Some(f)) => Action::Tables(f),
        (Some("upgrade"), Some(f)) => Action::Upgrade(f),
        (Some("compact"), Some(f)) => Action::Compact(f),
        (Some("sql"), f) => Action::Sql(f, None),
        (Some(cmd @ ("create" | "info" | "check" | "tables" | "upgrade" | "compact")), None) => {
            Action::Unknown(format!("{cmd} (missing FILE)"))
        }
        (Some(other), _) => Action::Unknown(other.to_string()),
    }
}

fn version_line() -> String {
    format!(
        "rustdb {} (file format v{}, page size {} bytes)",
        rustdb_common::VERSION,
        rustdb_common::FORMAT_VERSION,
        rustdb_common::PAGE_SIZE
    )
}

fn page_or_none(page: Option<rustdb_storage::PageId>) -> String {
    page.map_or_else(|| "none".to_string(), |p| p.to_string())
}

/// Opens a file of the current format read-only; an older format gets the upgrade
/// hint, as a normal open gives it.
fn open_read_only(file: &str) -> rustdb_common::Result<Database> {
    let db = Database::open_read_only(file)?;
    if db.format_version() != rustdb_common::FORMAT_VERSION {
        return Err(Error::InvalidInput(format!(
            "{file} uses file format {}; run `rustdb upgrade {file}` to convert it to format {}",
            db.format_version(),
            rustdb_common::FORMAT_VERSION
        )));
    }
    Ok(db)
}

/// Lines about what the log held, if it held anything.
fn print_log(log: &LogReport) {
    if log.transactions > 0 {
        println!(
            "log:       {} committed transactions ({} page images) not yet in the file; \
             the next normal open writes them",
            log.transactions, log.page_images
        );
    }
    if log.ignored_bytes > 0 {
        println!(
            "warning:   the log ends with {} bytes of an unfinished transaction (cut off by \
             a crash); they are ignored",
            log.ignored_bytes
        );
    }
}

fn dump(file: &str, target: Option<&str>) -> rustdb_common::Result<()> {
    let mut db = open_read_only(file)?;
    let Some(target) = target else {
        let mut out = BufWriter::new(std::io::stdout().lock());
        db.dump(&mut out)?;
        out.flush()?;
        return Ok(());
    };
    let made = std::fs::File::create_new(target)
        .map_err(|e| Error::InvalidInput(format!("cannot create {target}: {e}")))?;
    let mut out = BufWriter::new(made);
    let written = db.dump(&mut out).and_then(|()| {
        let file = out.into_inner().map_err(|e| e.into_error())?;
        Ok(file.sync_all()?)
    });
    if written.is_err() {
        // Half a script must not look like a whole one.
        let _ = std::fs::remove_file(target);
    }
    written?;
    println!("wrote {target}");
    Ok(())
}

/// Copies a database nobody is using.
fn copy(from: &str, to: &str) -> rustdb_common::Result<BackupReport> {
    copy_file(&OsFs, Path::new(from), Path::new(to)).map_err(|e| match e {
        Error::Locked(what) => Error::Locked(format!(
            "{what}. If a server has it: BACKUP, in `rustdb connect` (rustdb serve --help)"
        )),
        e => e,
    })
}

fn run(action: Action) -> rustdb_common::Result<()> {
    match action {
        Action::Version => println!("{}", version_line()),
        Action::Help => println!("{HELP}"),
        Action::Create(file) => {
            Database::create(&file)?.close()?;
            println!("created {file}");
        }
        Action::Info(file) => {
            // Also shows a file that needs `rustdb upgrade`.
            let pool = BufferPool::open_read_only(&file, 16)?;
            let h = pool.header();
            println!("file:           {file}");
            if h.format_version == rustdb_common::FORMAT_VERSION {
                println!("format version: {}", h.format_version);
            } else {
                println!(
                    "format version: {} (run `rustdb upgrade {file}` to convert it to {})",
                    h.format_version,
                    rustdb_common::FORMAT_VERSION
                );
            }
            println!("page size:      {} bytes", rustdb_common::PAGE_SIZE);
            println!("pages:          {}", h.page_count);
            println!("first free:     {}", page_or_none(h.first_free));
            println!("catalog root:   {}", page_or_none(h.catalog_root));
            if h.format_version >= 3 {
                println!("database id:    {:016x}", h.database_id);
                println!("checkpoint LSN: {}", h.checkpoint_lsn);
                if h.format_version >= 7 {
                    println!("history id:     {:016x}", h.history_id);
                    let kind = match h.kind {
                        FileKind::Main => "main database".to_string(),
                        FileKind::Copy => "copy that follows another server".into(),
                        FileKind::Backup => {
                            format!("backup of {}", utc(h.backup_time / 1000))
                        }
                    };
                    println!("kind:           {kind}");
                }
                let log = pool.log_report();
                println!(
                    "log:            {} committed transactions not yet in the file{}",
                    log.transactions,
                    if log.ignored_bytes > 0 {
                        format!(", {} bytes of an unfinished one", log.ignored_bytes)
                    } else {
                        String::new()
                    }
                );
            }
        }
        Action::Check(file) => {
            // Pages first (Phase 2), then tables and rows (Phase 3).
            let mut db = open_read_only(&file)?;
            let report = db.verify()?;
            let tables = db.check_tables()?;
            let count = |t| report.pages_by_type.get(&t).copied().unwrap_or(0);
            println!("{file}: OK");
            println!("tables:    {}", tables.tables);
            println!("rows:      {}", tables.rows);
            println!("pages:     {}", report.page_count);
            println!("metadata:  {}", count(PageType::Metadata));
            println!("table:     {}", count(PageType::Table));
            println!("index:     {}", count(PageType::Index));
            println!("indexes:   {}", tables.indexes);
            println!("entries:   {}", tables.index_entries);
            println!("free:      {}", report.free_list_length);
            print_log(db.log_report());
            if !report.orphaned_free_pages.is_empty() {
                println!(
                    "warning:   {} free pages are not on the free list (left by an \
                     interrupted operation; harmless, space not reused): {:?}",
                    report.orphaned_free_pages.len(),
                    report.orphaned_free_pages
                );
            }
            if tables.unreachable_pages > 0 {
                println!(
                    "warning:   {} table, index or catalog pages are not reachable \
                     from the catalog (left by an interrupted operation; space not reused)",
                    tables.unreachable_pages
                );
            }
        }
        Action::Tables(file) => {
            let mut db = open_read_only(&file)?;
            let names: Vec<String> = db.tables().iter().map(|t| t.name.clone()).collect();
            if names.is_empty() {
                println!("{file}: no tables");
            }
            for name in names {
                let stats = db.table_stats(&name)?;
                println!("{}", db.table(&name)?);
                println!(
                    "    {} rows, {} pages, {} bytes of rows, {} bytes free",
                    stats.rows, stats.pages, stats.row_bytes, stats.free_bytes
                );
                let schema = db.table(&name)?.clone();
                for index in db.table_indexes(&name)? {
                    let columns: Vec<&str> = index
                        .columns
                        .iter()
                        .map(|&c| schema.columns[c].name.as_str())
                        .collect();
                    let kind = match (index.primary, index.unique) {
                        (true, _) => "PRIMARY KEY index",
                        (false, true) => "unique index",
                        (false, false) if index.fulltext => "full-text index",
                        (false, false) => "index",
                    };
                    println!("    {kind} {} ({})", index.name, columns.join(", "));
                }
            }
            for kind in [
                DefinitionKind::View,
                DefinitionKind::Trigger,
                DefinitionKind::Function,
            ] {
                for definition in db.definitions().of_kind(kind) {
                    println!("{} {}", kind.as_str(), definition.name);
                }
            }
        }
        Action::Backup(file, target) => {
            println!("{}", copy(&file, &target)?);
        }
        Action::Restore(backup, file) => {
            let r = copy(&backup, &file)?;
            println!("{r}");
            if r.format_version != rustdb_common::FORMAT_VERSION {
                println!(
                    "it uses file format {}: run `rustdb upgrade {file}` before using it",
                    r.format_version
                );
            }
        }
        Action::RestoreTo(backup, file, history, until) => {
            let until = match &until {
                None => None,
                Some(text) => Some(moment(text, unix_millis()).ok_or_else(|| {
                    Error::InvalidInput(format!(
                        "{text:?} is no time like '2026-12-26 14:05Z', '2026-12-26 19:35 +05:30' \
                         or 10m (ago)"
                    ))
                })?),
            };
            let (backup, file) = (Path::new(&backup), Path::new(&file));
            println!(
                "{}",
                restore(&OsFs, backup, file, Path::new(&history), until)?
            );
        }
        Action::Dump(file, target) => dump(&file, target.as_deref())?,
        Action::Compact(file) => {
            let r = Database::compact(&file)?;
            println!(
                "{file}: {} KB, was {} KB",
                r.bytes_after / 1024,
                r.bytes_before / 1024
            );
            println!("{NEW_HISTORY}");
        }
        Action::Upgrade(file) => {
            let r = Database::upgrade(&file)?;
            println!(
                "{file}: upgraded from format {} to format {}",
                r.from_version, r.to_version
            );
            println!("{NEW_HISTORY}");
            if r.from_version < 2 {
                println!(
                    "built {} PRIMARY KEY indexes over {} rows",
                    r.indexes_built, r.rows_indexed
                );
            }
            if r.from_version < 3 {
                println!(
                    "created the write-ahead log {}",
                    rustdb_storage::wal_path(std::path::Path::new(&file)).display()
                );
            }
        }
        Action::Sql(..)
        | Action::Serve(_)
        | Action::Studio(_)
        | Action::Follow(_)
        | Action::Connect(_)
        | Action::Unknown(_) => {
            unreachable!("handled in main")
        }
    }
    Ok(())
}

/// `rustdb sql [FILE]`. Returns whether every statement succeeded.
fn sql(file: Option<String>, command: Option<String>) -> rustdb_common::Result<bool> {
    let interactive = std::io::stdin().is_terminal();
    let mut session = Session::new();
    if let Some(file) = &file {
        session.open(file)?;
    }
    let mut out = StdOutput;
    if let Some(command) = command {
        return run_command(session, &command, &mut out);
    }
    if interactive {
        out.out(&format!(
            "{}\nType .help for help. Statements end with ';'.\n",
            version_line()
        ));
        if file.is_none() {
            out.out("No database is open: use .open FILE\n");
        }
    }
    run_shell(Shell::new(session, options(interactive)), &mut out)
}

/// `rustdb serve ...` and `rustdb connect ...`: `parse` reads the options, `run` does it
/// and returns whether every statement succeeded.
fn network<T>(
    args: &[String],
    help: &str,
    parse: fn(&[String]) -> rustdb_common::Result<T>,
    run: fn(T) -> rustdb_common::Result<bool>,
) -> ExitCode {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{help}");
        return ExitCode::SUCCESS;
    }
    let command = match parse(args) {
        Ok(command) => command,
        Err(e) => {
            eprintln!("rustdb: {e}\n\n{help}");
            return ExitCode::from(2);
        }
    };
    finish(run(command))
}

/// The exit code, and the error on stderr.
fn finish(result: rustdb_common::Result<bool>) -> ExitCode {
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(e) => {
            eprintln!("rustdb: {e}");
            if matches!(e, Error::Locked(_)) {
                eprintln!("If `rustdb serve` has it open, use `rustdb connect` instead.");
            }
            ExitCode::FAILURE
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    rustdb_common::debug!("arguments: {:?}", args);
    match parse_args(&args) {
        Action::Unknown(arg) => {
            eprintln!("rustdb: unknown argument '{arg}'\n\n{HELP}");
            ExitCode::from(2)
        }
        Action::Sql(file, command) => finish(sql(file, command)),
        Action::Studio(args) => network(&args, STUDIO_HELP, Serve::parse_studio, |serve| {
            serve.run().map(|()| true)
        }),
        Action::Serve(args) => network(&args, SERVE_HELP, Serve::parse, |serve| {
            serve.run().map(|()| true)
        }),
        Action::Follow(args) => network(&args, FOLLOW_HELP, Serve::parse_follow, |serve| {
            serve.run().map(|()| true)
        }),
        Action::Connect(args) => network(&args, CONNECT_HELP, Connect::parse, Connect::run),
        action => finish(run(action).map(|()| true)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn version_flags() {
        assert_eq!(parse_args(&args(&["--version"])), Action::Version);
        assert_eq!(parse_args(&args(&["-V"])), Action::Version);
    }

    #[test]
    fn no_arguments_shows_help() {
        assert_eq!(parse_args(&[]), Action::Help);
    }

    #[test]
    fn unknown_argument_is_reported() {
        assert_eq!(
            parse_args(&args(&["--bogus"])),
            Action::Unknown("--bogus".into())
        );
    }

    #[test]
    fn file_commands() {
        assert_eq!(
            parse_args(&args(&["create", "a.rdb"])),
            Action::Create("a.rdb".into())
        );
        assert_eq!(
            parse_args(&args(&["info", "a.rdb"])),
            Action::Info("a.rdb".into())
        );
        assert_eq!(
            parse_args(&args(&["check", "a.rdb"])),
            Action::Check("a.rdb".into())
        );
        assert_eq!(
            parse_args(&args(&["tables", "a.rdb"])),
            Action::Tables("a.rdb".into())
        );
        assert_eq!(
            parse_args(&args(&["upgrade", "a.rdb"])),
            Action::Upgrade("a.rdb".into())
        );
        assert_eq!(parse_args(&args(&["sql"])), Action::Sql(None, None));
        assert_eq!(
            parse_args(&args(&["sql", "a.rdb"])),
            Action::Sql(Some("a.rdb".into()), None)
        );
        assert!(matches!(
            parse_args(&args(&["sql", "a.rdb", "b"])),
            Action::Unknown(_)
        ));
    }

    #[test]
    fn missing_or_extra_arguments_are_reported() {
        assert!(matches!(parse_args(&args(&["create"])), Action::Unknown(_)));
        assert!(matches!(parse_args(&args(&["tables"])), Action::Unknown(_)));
        assert!(matches!(
            parse_args(&args(&["upgrade"])),
            Action::Unknown(_)
        ));
        assert!(matches!(
            parse_args(&args(&["info", "a.rdb", "b.rdb"])),
            Action::Unknown(_)
        ));
    }

    #[test]
    fn version_line_mentions_format() {
        assert!(version_line().contains("file format v7"));
    }
}
