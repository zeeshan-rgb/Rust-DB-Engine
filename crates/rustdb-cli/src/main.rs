//! `rustdb` command-line program.

use std::process::ExitCode;

use rustdb_storage::{DiskManager, PageType};

const HELP: &str = "\
RustDB - a relational database written in Rust

Usage: rustdb <COMMAND>

Commands:
  create <FILE>   Create a new, empty database file
  info <FILE>     Show the database header
  check <FILE>    Read every page and report damage
  tables <FILE>   List the tables and their columns

Options:
  -V, --version   Print version information
  -h, --help      Print this help

Set RUSTDB_LOG=1 to print debug logs.";

/// What the program should do for the given arguments.
#[derive(Debug, PartialEq)]
enum Action {
    Version,
    Help,
    Create(String),
    Info(String),
    Check(String),
    Tables(String),
    Unknown(String),
}

fn parse_args(args: &[String]) -> Action {
    let first = args.first().map(String::as_str);
    let file = args.get(1).cloned();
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
        (Some(cmd @ ("create" | "info" | "check" | "tables")), None) => {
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

fn run(action: Action) -> rustdb_common::Result<()> {
    match action {
        Action::Version => println!("{}", version_line()),
        Action::Help => println!("{HELP}"),
        Action::Create(file) => {
            DiskManager::create(&file)?;
            println!("created {file}");
        }
        Action::Info(file) => {
            let disk = DiskManager::open(&file)?;
            let h = disk.header();
            println!("file:           {file}");
            println!("format version: {}", rustdb_common::FORMAT_VERSION);
            println!("page size:      {} bytes", rustdb_common::PAGE_SIZE);
            println!("pages:          {}", h.page_count);
            println!("first free:     {}", page_or_none(h.first_free));
            println!("catalog root:   {}", page_or_none(h.catalog_root));
        }
        Action::Check(file) => {
            // Pages first (Phase 2), then tables and rows (Phase 3).
            let report = DiskManager::open(&file)?.verify()?;
            let tables = rustdb_catalog::Database::open(&file)?.check_tables()?;
            let count = |t| report.pages_by_type.get(&t).copied().unwrap_or(0);
            println!("{file}: OK");
            println!("tables:    {}", tables.tables);
            println!("rows:      {}", tables.rows);
            println!("pages:     {}", report.page_count);
            println!("metadata:  {}", count(PageType::Metadata));
            println!("table:     {}", count(PageType::Table));
            println!("free:      {}", report.free_list_length);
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
                    "warning:   {} table or catalog pages are not reachable from the \
                     catalog (left by an interrupted operation; space not reused)",
                    tables.unreachable_pages
                );
            }
        }
        Action::Tables(file) => {
            let mut db = rustdb_catalog::Database::open(&file)?;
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
            }
        }
        Action::Unknown(_) => unreachable!("handled in main"),
    }
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    rustdb_common::debug!("arguments: {:?}", args);
    match parse_args(&args) {
        Action::Unknown(arg) => {
            eprintln!("rustdb: unknown argument '{arg}'\n\n{HELP}");
            ExitCode::from(2)
        }
        action => match run(action) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("rustdb: {e}");
                ExitCode::FAILURE
            }
        },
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
    }

    #[test]
    fn missing_or_extra_arguments_are_reported() {
        assert!(matches!(parse_args(&args(&["create"])), Action::Unknown(_)));
        assert!(matches!(parse_args(&args(&["tables"])), Action::Unknown(_)));
        assert!(matches!(
            parse_args(&args(&["info", "a.rdb", "b.rdb"])),
            Action::Unknown(_)
        ));
    }

    #[test]
    fn version_line_mentions_format() {
        assert!(version_line().contains("file format v1"));
    }
}
