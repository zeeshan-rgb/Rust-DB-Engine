//! Backups of a served database (docs/phase11/BACKUP_DESIGN.md §4): on request, and by
//! themselves.
//!
//! Backups without a name of their own are called `<database>-YYYYMMDD-HHMMSS.rdb`, in
//! UTC. Only files with exactly such a name are ever deleted.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use rustdb_catalog::BackupReport;
use rustdb_common::time::{unix_now, utc, utc_now};
use rustdb_common::{Error, Result};
use rustdb_execution::Connection;

use crate::lock;

/// After a failure, the next try comes after this at the latest.
const RETRY: Duration = Duration::from_secs(60 * 60);

/// Where backups go, and when they are made.
#[derive(Clone, Debug)]
pub struct Backups {
    /// A folder that exists. Nothing is written outside it.
    pub folder: PathBuf,
    /// How often one is made without being asked for.
    pub every: Option<Duration>,
    /// After each of those, all but the newest so many are deleted.
    pub keep: Option<usize>,
}

/// The backups of one database.
pub(crate) struct Keeper {
    options: Backups,
    /// The database's file name without `.rdb`.
    database: String,
    /// How the last one went, for SHOW STATUS.
    last: Mutex<String>,
}

impl Keeper {
    pub(crate) fn new(options: Backups, database: &Path) -> Result<Keeper> {
        if !options.folder.is_dir() {
            return Err(Error::InvalidInput(format!(
                "the backup folder {} does not exist",
                options.folder.display()
            )));
        }
        let name = database.file_stem().unwrap_or_default();
        Ok(Keeper {
            options,
            database: name.to_string_lossy().into_owned(),
            last: Mutex::new("none since the start".into()),
        })
    }

    pub(crate) fn last(&self) -> String {
        lock(&self.last).clone()
    }

    pub(crate) fn every(&self) -> Option<Duration> {
        self.options.every
    }

    /// Makes one, called `name` or after the time.
    pub(crate) fn make(
        &self,
        connection: &mut Connection,
        name: Option<&str>,
    ) -> Result<BackupReport> {
        let file = match name {
            Some(name) => {
                let file = file_name(name)?;
                if self.is_automatic(&file) {
                    return Err(Error::InvalidInput(format!(
                        "names like {file} are for backups without a name: they may be \
                         deleted automatically"
                    )));
                }
                file
            }
            None => self.automatic_name(unix_now()),
        };
        let result = connection.backup(&self.options.folder.join(&file));
        *lock(&self.last) = match &result {
            Ok(_) => format!("{} {file}", utc_now()),
            Err(e) => format!("{} failed: {e}", utc_now()),
        };
        result
    }

    fn automatic_name(&self, seconds: u64) -> String {
        // 2026-12-25 14:03:07Z
        let time: String = utc(seconds)
            .chars()
            .filter_map(|c| match c {
                '0'..='9' => Some(c),
                ' ' => Some('-'),
                _ => None,
            })
            .collect();
        format!("{}-{time}.rdb", self.database)
    }

    fn is_automatic(&self, file: &str) -> bool {
        let time = file
            .strip_prefix(&self.database)
            .and_then(|rest| rest.strip_prefix('-'))
            .and_then(|rest| rest.strip_suffix(".rdb"));
        time.is_some_and(|t| {
            t.len() == 15
                && t.bytes().enumerate().all(|(i, b)| match i {
                    8 => b == b'-',
                    _ => b.is_ascii_digit(),
                })
        })
    }

    /// The automatic names in the folder, oldest first.
    fn existing(&self) -> Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in std::fs::read_dir(&self.options.folder)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if self.is_automatic(&name) && entry.file_type()?.is_file() {
                names.push(name);
            }
        }
        names.sort_unstable();
        Ok(names)
    }

    /// How long until the next automatic one: at once if there is none, or if the newest
    /// says it is from the future (then the clock cannot be trusted).
    pub(crate) fn first_wait(&self, every: Duration) -> Duration {
        let newest = self.existing().ok().and_then(|names| names.last().cloned());
        let Some(newest) = newest else {
            return Duration::ZERO;
        };
        let now = unix_now();
        if newest > self.automatic_name(now) {
            return Duration::ZERO;
        }
        // The first second whose name comes after the newest one's.
        let (mut early, mut late) = (0, now);
        while early < late {
            let middle = early + (late - early) / 2;
            if self.automatic_name(middle) < newest {
                early = middle + 1;
            } else {
                late = middle;
            }
        }
        every.saturating_sub(Duration::from_secs(now - early))
    }

    /// Makes an automatic one, deletes what is too old, and returns how long to wait for
    /// the next, and what to log.
    pub(crate) fn make_automatic(
        &self,
        connection: &mut Connection,
        every: Duration,
    ) -> (Duration, Vec<String>) {
        let report = match self.make(connection, None) {
            Ok(report) => report,
            Err(e) => return (every.min(RETRY), vec![format!("backup failed: {e}")]),
        };
        let mut lines = vec![format!("backup: {report}")];
        if let Some(keep) = self.options.keep {
            match self.delete_old(keep, &report.path) {
                Ok(deleted) => lines.extend(deleted),
                Err(e) => lines.push(format!("old backups could not be deleted: {e}")),
            }
        }
        (every, lines)
    }

    /// Keeps `made`, and as many of the newest others as make `keep` in all.
    fn delete_old(&self, keep: usize, made: &Path) -> Result<Vec<String>> {
        let mut names = self.existing()?;
        names.retain(|name| made.file_name().is_none_or(|made| made != name.as_str()));
        names.truncate((names.len() + 1).saturating_sub(keep.max(1)));
        let mut lines = Vec::new();
        for name in names {
            std::fs::remove_file(self.options.folder.join(&name))?;
            lines.push(format!("deleted the old backup {name}"));
        }
        Ok(lines)
    }
}

/// The file for a backup called `name`: no folder, nothing with a meaning of its own.
fn file_name(name: &str) -> Result<String> {
    let stem = match name.len().checked_sub(4) {
        Some(at) if name.is_char_boundary(at) && name[at..].eq_ignore_ascii_case(".rdb") => {
            &name[..at]
        }
        _ => name,
    };
    let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.');
    let mut wrong = stem.is_empty() || stem.len() > 100 || !stem.chars().all(plain);
    wrong |= stem.starts_with(['.', '-']);
    // On Windows these are devices, whatever comes after a dot.
    let device = stem.split('.').next().unwrap_or("").to_ascii_lowercase();
    wrong |= matches!(device.as_str(), "con" | "prn" | "aux" | "nul");
    wrong |= device.len() == 4 && (device.starts_with("com") || device.starts_with("lpt"));
    if wrong {
        return Err(Error::InvalidInput(format!(
            "{name:?} cannot be the name of a backup: use up to 100 letters, digits, '-', \
             '_' and '.', without a folder"
        )));
    }
    Ok(format!("{stem}.rdb"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keeper(name: &str, keep: usize) -> (Keeper, PathBuf) {
        let folder =
            std::env::temp_dir().join(format!("rustdb-backups-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        let options = Backups {
            folder: folder.clone(),
            every: None,
            keep: Some(keep),
        };
        (
            Keeper::new(options, Path::new("x/shop.rdb")).unwrap(),
            folder,
        )
    }

    #[test]
    fn names_stay_in_the_folder() {
        for (name, file) in [
            ("a", "a.rdb"),
            ("before-2.0_x.RDB", "before-2.0_x.rdb"),
            ("a.rdb.rdb", "a.rdb.rdb"),
        ] {
            assert_eq!(file_name(name).unwrap(), file);
        }
        let long = "x".repeat(101);
        for bad in [
            "", ".rdb", "..", "../a", "a/b", "a\\b", "C:a", "a:b", "/a", "a b", "é", "nul",
            "NUL.x", "com1", "Lpt9.rdb", "-a", "a\0", "a\n", "€rdb", &long,
        ] {
            assert!(file_name(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn only_old_automatic_backups_are_deleted() {
        let (keeper, folder) = keeper("old", 2);
        let others = [
            "shop.rdb",
            "shop-mine.rdb",
            "shop-20260101-000000.txt",
            "shop-20260101-0000000.rdb",
            "shop-2026010a-000000.rdb",
            "shop2-20260101-000000.rdb",
            "xshop-20260101-000000.rdb",
            "shop-20260101-000000.rdb.partial",
            "photo.jpg",
        ];
        let day = 24 * 60 * 60;
        let backups: Vec<String> = (0..5).map(|n| keeper.automatic_name(n * day)).collect();
        assert_eq!(backups[1], "shop-19700102-000000.rdb");
        for file in others
            .iter()
            .copied()
            .chain(backups.iter().map(String::as_str))
        {
            std::fs::write(folder.join(file), "x").unwrap();
        }
        std::fs::create_dir(folder.join("shop-19690101-000000.rdb")).unwrap();
        // The one just made is kept even if the clock went backwards.
        let deleted = keeper.delete_old(2, &folder.join(&backups[0])).unwrap();
        assert_eq!(deleted.len(), 3, "{deleted:?}");
        assert_eq!(keeper.existing().unwrap(), [&*backups[0], &*backups[4]]);
        assert!(keeper
            .delete_old(9, &folder.join(&backups[0]))
            .unwrap()
            .is_empty());
        for file in others {
            assert!(folder.join(file).exists(), "{file}");
        }
        assert!(folder.join("shop-19690101-000000.rdb").is_dir());
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn the_first_automatic_backup_comes_when_the_newest_is_old_enough() {
        let (keeper, folder) = keeper("first", 2);
        let hour = Duration::from_secs(3600);
        let wait = |age: Option<i64>| {
            for name in keeper.existing().unwrap() {
                std::fs::remove_file(folder.join(name)).unwrap();
            }
            if let Some(age) = age {
                let time = unix_now().checked_add_signed(-age).unwrap();
                std::fs::write(folder.join(keeper.automatic_name(time)), "x").unwrap();
            }
            keeper.first_wait(hour)
        };
        assert_eq!(wait(None), Duration::ZERO);
        assert_eq!(wait(Some(3601)), Duration::ZERO);
        assert_eq!(wait(Some(-500)), Duration::ZERO, "from the future");
        let left = wait(Some(600)).as_secs();
        assert!((2990..=3000).contains(&left), "{left}");
        std::fs::remove_dir_all(folder).unwrap();
    }
}
