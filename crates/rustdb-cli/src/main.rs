//! `rustdb` command-line program. Phase 1 only knows `--version` and `--help`.

use std::process::ExitCode;

const HELP: &str = "\
RustDB - a relational database written in Rust

Usage: rustdb [OPTIONS]

Options:
  -V, --version   Print version information
  -h, --help      Print this help

Set RUSTDB_LOG=1 to print debug logs.";

/// What the program should do for the given arguments.
#[derive(Debug, PartialEq)]
enum Action {
    Version,
    Help,
    Unknown(String),
}

fn parse_args(args: &[String]) -> Action {
    match args.first().map(String::as_str) {
        None | Some("-h") | Some("--help") => Action::Help,
        Some("-V") | Some("--version") => Action::Version,
        Some(other) => Action::Unknown(other.to_string()),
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

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    rustdb_common::debug!("arguments: {:?}", args);
    match parse_args(&args) {
        Action::Version => {
            println!("{}", version_line());
            ExitCode::SUCCESS
        }
        Action::Help => {
            println!("{HELP}");
            ExitCode::SUCCESS
        }
        Action::Unknown(arg) => {
            eprintln!("rustdb: unknown argument '{arg}'\n\n{HELP}");
            ExitCode::from(2)
        }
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
    fn version_line_mentions_format() {
        assert!(version_line().contains("file format v1"));
    }
}
