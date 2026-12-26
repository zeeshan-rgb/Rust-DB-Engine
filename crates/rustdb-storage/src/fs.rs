//! Files as the storage engine sees them (Phase 6 design note §11, decision D10).
//!
//! The disk manager and the write-ahead log read and write through [`FileIo`], and
//! open files through a [`FileSystem`]. Real files come from [`OsFs`]. Tests use
//! [`MemFs`], a simulated disk that remembers which writes were forced to disk by
//! `sync`, so a test can make it "lose power" and see what a real disk might keep.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use rustdb_common::{Error, Result};

/// One open file. Every handle holds the file's exclusive lock until it is dropped.
// `len` is a file's length; an `is_empty` would add nothing the engine uses.
#[allow(clippy::len_without_is_empty)]
pub trait FileIo: fmt::Debug + Send {
    /// Reads exactly `buf.len()` bytes at `offset`; a short file is `UnexpectedEof`.
    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()>;
    /// Writes all of `buf` at `offset`, growing the file if needed.
    fn write_all_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<()>;
    fn len(&mut self) -> io::Result<u64>;
    fn set_len(&mut self, len: u64) -> io::Result<()>;
    /// Forces everything written so far onto the disk (fsync).
    fn sync(&mut self) -> io::Result<()>;
}

/// How [`FileSystem::open`] opens a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenMode {
    /// Create a new file; fail if it exists.
    CreateNew,
    /// Create the file, or empty it if it exists.
    CreateOrTruncate,
    /// Open a file that exists.
    Existing,
}

/// Opens files. Shared by the data file and its log.
pub trait FileSystem: fmt::Debug + Send + Sync {
    /// Opens `path` and takes its exclusive lock: a second handle on the same file, in
    /// this process or another, is refused with [`Error::Locked`].
    fn open(&self, path: &Path, mode: OpenMode) -> Result<Box<dyn FileIo>>;
    /// Opens a file, or creates it, without a lock: others may read it meanwhile.
    fn open_shared(&self, path: &Path, create: bool) -> Result<Box<dyn FileIo>>;
    fn exists(&self, path: &Path) -> bool;
    /// The files in a folder, in no order. An error if there is no such folder.
    fn list(&self, dir: &Path) -> Result<Vec<PathBuf>>;
    /// Makes a folder, and those above it, unless it exists.
    fn create_dir(&self, dir: &Path) -> Result<()>;
    /// Another handle on the same files.
    fn share(&self) -> Arc<dyn FileSystem>;
    /// Gives a file a new name in one step, replacing a file of that name. After a crash
    /// the names are the old ones or the new ones; once this returns, the new ones.
    /// Neither file may be open.
    fn rename(&self, from: &Path, to: &Path) -> Result<()>;
    /// Deletes a file, which must not be open.
    fn remove(&self, path: &Path) -> Result<()>;
}

/// The operating system's files.
#[derive(Debug, Clone, Copy, Default)]
pub struct OsFs;

#[derive(Debug)]
struct OsFile {
    file: File,
}

impl FileIo for OsFile {
    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.file.seek(SeekFrom::Start(offset))?;
        self.file.read_exact(buf)
    }

    fn write_all_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<()> {
        self.file.seek(SeekFrom::Start(offset))?;
        self.file.write_all(buf)
    }

    fn len(&mut self) -> io::Result<u64> {
        Ok(self.file.metadata()?.len())
    }

    fn set_len(&mut self, len: u64) -> io::Result<()> {
        self.file.set_len(len)
    }

    fn sync(&mut self) -> io::Result<()> {
        self.file.sync_all()
    }
}

impl FileSystem for OsFs {
    fn open(&self, path: &Path, mode: OpenMode) -> Result<Box<dyn FileIo>> {
        let mut options = OpenOptions::new();
        options.read(true).write(true);
        match mode {
            OpenMode::CreateNew => options.create_new(true),
            // Truncated below, after the lock is held.
            OpenMode::CreateOrTruncate => options.create(true),
            OpenMode::Existing => &mut options,
        };
        let file = options.open(path).map_err(|e| {
            if e.kind() == ErrorKind::AlreadyExists {
                Error::InvalidInput(format!("{} already exists", path.display()))
            } else {
                Error::Io(e)
            }
        })?;
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err(locked(path)),
            Err(TryLockError::Error(e)) => return Err(Error::Io(e)),
        }
        if mode == OpenMode::CreateOrTruncate {
            file.set_len(0)?;
        }
        if mode != OpenMode::Existing {
            sync_parent(path)?;
        }
        Ok(Box::new(OsFile { file }))
    }

    fn open_shared(&self, path: &Path, create: bool) -> Result<Box<dyn FileIo>> {
        let mut options = OpenOptions::new();
        let file = options.read(true).write(true).create(create).open(path)?;
        if create {
            sync_parent(path)?;
        }
        Ok(Box::new(OsFile { file }))
    }

    fn exists(&self, path: &Path) -> bool {
        path.exists()
    }

    fn list(&self, dir: &Path) -> Result<Vec<PathBuf>> {
        let mut files = Vec::new();
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            if entry.file_type()?.is_file() {
                files.push(entry.path());
            }
        }
        Ok(files)
    }

    fn create_dir(&self, dir: &Path) -> Result<()> {
        Ok(std::fs::create_dir_all(dir)?)
    }

    fn share(&self) -> Arc<dyn FileSystem> {
        Arc::new(OsFs)
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<()> {
        std::fs::rename(from, to)?;
        sync_parent(to)
    }

    fn remove(&self, path: &Path) -> Result<()> {
        std::fs::remove_file(path)?;
        sync_parent(path)
    }
}

fn locked(path: &Path) -> Error {
    Error::Locked(format!(
        "{} is already open in another RustDB handle or process",
        path.display()
    ))
}

/// Makes a new file's directory entry durable. On Linux a new file can vanish after a
/// power loss unless its folder is synced too; Windows has no such step.
fn sync_parent(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        let parent = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        File::open(parent)?.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// A write not yet forced to disk.
#[derive(Debug, Clone)]
enum Pending {
    Write { offset: u64, bytes: Vec<u8> },
    SetLen(u64),
}

#[derive(Debug, Default, Clone)]
struct MemFile {
    /// What reads see: every write so far.
    current: Vec<u8>,
    /// What survives a crash for certain: the state at the last sync.
    durable: Vec<u8>,
    /// Writes since the last sync, in order. A crash keeps any of them.
    pending: Vec<Pending>,
}

#[derive(Debug, Default)]
struct MemState {
    files: HashMap<PathBuf, MemFile>,
    open: HashSet<PathBuf>,
    /// Writes, length changes and syncs so far, over all files.
    steps: u64,
    /// After this many more steps every write and sync fails, as if the process had
    /// stopped there.
    fail_after: Option<u64>,
    /// Writes to files whose names end like this fail (a full disk of their own).
    full: Option<String>,
    /// See [`MemFs::fail_one_sync_of`].
    bad_sync: Option<String>,
}

/// A simulated disk for tests. Cloning gives another handle on the same disk.
///
/// Reads see every write. [`MemFs::crash`] then keeps what was synced plus a chosen
/// subset of the writes that were not, the last one perhaps torn, and forgets every
/// open handle and lock, as a power loss would.
#[derive(Debug, Clone, Default)]
pub struct MemFs {
    state: Arc<Mutex<MemState>>,
}

/// How [`MemFs::crash`] treats writes that were never synced.
#[derive(Debug, Clone, Copy)]
pub enum Crash {
    /// All of them reach the disk, in order (a killed process).
    KeepAll,
    /// None of them do.
    LoseAll,
    /// The first of each file is lost and the rest are kept: a disk that wrote
    /// them in another order than they were given.
    LoseFirst,
    /// Each one is kept or lost by a coin toss from this seed, and a kept write may be
    /// torn: only its first part (in 512-byte sectors) reaches the disk.
    Random(u64),
}

impl MemFs {
    pub fn new() -> MemFs {
        MemFs::default()
    }

    fn state(&self) -> MutexGuard<'_, MemState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Writes, length changes and syncs done so far.
    pub fn steps(&self) -> u64 {
        self.state().steps
    }

    /// After `steps` more writes, length changes or syncs, all of them fail.
    pub fn fail_after(&self, steps: u64) {
        self.state().fail_after = Some(steps);
    }

    /// The next sync of a file whose name ends like this fails, and only that one.
    pub fn fail_one_sync_of(&self, ending: &str) {
        self.state().bad_sync = Some(ending.to_string());
    }

    /// Lets writes to files whose names end with `ending` fail, or none any more.
    pub fn fill_disk_of(&self, ending: Option<&str>) {
        self.state().full = ending.map(str::to_string);
    }

    /// Ends the failures set by [`MemFs::fail_after`].
    pub fn fail_never(&self) {
        self.state().fail_after = None;
    }

    /// Simulates a power loss: see [`Crash`]. Failures set by `fail_after` end too.
    pub fn crash(&self, how: Crash) {
        let mut state = self.state();
        let mut rng = match how {
            Crash::Random(seed) => seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1,
            _ => 1,
        };
        let mut paths: Vec<PathBuf> = state.files.keys().cloned().collect();
        paths.sort();
        for path in paths {
            let file = state.files.get_mut(&path).expect("listed");
            let mut kept = file.durable.clone();
            for (n, op) in std::mem::take(&mut file.pending).into_iter().enumerate() {
                let (keep, tear) = match how {
                    Crash::KeepAll => (true, None),
                    Crash::LoseAll => (false, None),
                    Crash::LoseFirst => (n > 0, None),
                    Crash::Random(_) => {
                        let r = next(&mut rng);
                        (r.is_multiple_of(2), (r % 7 == 1).then_some(next(&mut rng)))
                    }
                };
                if keep {
                    apply(&mut kept, &op, tear);
                }
            }
            file.current = kept.clone();
            file.durable = kept;
        }
        state.open.clear();
        state.fail_after = None;
    }

    /// A file's bytes as reads see them, if it exists.
    pub fn read(&self, path: impl AsRef<Path>) -> Option<Vec<u8>> {
        let state = self.state();
        state.files.get(path.as_ref()).map(|f| f.current.clone())
    }

    /// Replaces a file's bytes, as synced (to build damaged files in tests).
    pub fn write(&self, path: impl AsRef<Path>, bytes: Vec<u8>) {
        let mut state = self.state();
        let file = state.files.entry(path.as_ref().to_path_buf()).or_default();
        file.current = bytes.clone();
        file.durable = bytes;
        file.pending.clear();
    }

    /// Makes a file vanish, as if somebody deleted it (it must not be open).
    pub fn lose(&self, path: impl AsRef<Path>) {
        self.state().files.remove(path.as_ref());
    }
}

fn next(rng: &mut u64) -> u64 {
    *rng ^= *rng << 13;
    *rng ^= *rng >> 7;
    *rng ^= *rng << 17;
    *rng
}

/// Applies one write to `bytes`. With `tear`, only some leading 512-byte sectors of
/// a write are applied (at least none, at most all but one).
fn apply(bytes: &mut Vec<u8>, op: &Pending, tear: Option<u64>) {
    match op {
        Pending::Write {
            offset,
            bytes: data,
        } => {
            let mut data = &data[..];
            if let Some(r) = tear {
                let sectors = data.len().div_ceil(512);
                if sectors > 1 {
                    let keep = (r % sectors as u64) as usize * 512;
                    data = &data[..keep.min(data.len())];
                }
            }
            let start = *offset as usize;
            let end = start + data.len();
            if bytes.len() < end {
                bytes.resize(end, 0);
            }
            bytes[start..end].copy_from_slice(data);
        }
        Pending::SetLen(len) => bytes.resize(*len as usize, 0),
    }
}

#[derive(Debug)]
struct MemHandle {
    fs: MemFs,
    path: PathBuf,
    locks: bool,
}

impl MemHandle {
    /// Counts one step and fails if the simulated process has stopped.
    fn step(state: &mut MemState) -> io::Result<()> {
        if let Some(left) = state.fail_after.as_mut() {
            if *left == 0 {
                return Err(io::Error::other("simulated crash"));
            }
            *left -= 1;
        }
        state.steps += 1;
        Ok(())
    }

    fn change(&mut self, op: Pending) -> io::Result<()> {
        let mut state = self.fs.state();
        MemHandle::step(&mut state)?;
        let name = self.path.to_string_lossy();
        if state.full.as_ref().is_some_and(|end| name.ends_with(end)) {
            return Err(io::Error::other("simulated full disk"));
        }
        let file = state.files.get_mut(&self.path).expect("open file exists");
        apply(&mut file.current, &op, None);
        file.pending.push(op);
        Ok(())
    }
}

impl FileIo for MemHandle {
    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let state = self.fs.state();
        let data = &state.files[&self.path].current;
        let start = offset as usize;
        match data.get(start..start + buf.len()) {
            Some(bytes) => {
                buf.copy_from_slice(bytes);
                Ok(())
            }
            None => Err(io::Error::from(ErrorKind::UnexpectedEof)),
        }
    }

    fn write_all_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<()> {
        self.change(Pending::Write {
            offset,
            bytes: buf.to_vec(),
        })
    }

    fn len(&mut self) -> io::Result<u64> {
        Ok(self.fs.state().files[&self.path].current.len() as u64)
    }

    fn set_len(&mut self, len: u64) -> io::Result<()> {
        self.change(Pending::SetLen(len))
    }

    fn sync(&mut self) -> io::Result<()> {
        let mut state = self.fs.state();
        MemHandle::step(&mut state)?;
        let bad = state.bad_sync.as_ref();
        if bad.is_some_and(|ending| self.path.to_string_lossy().ends_with(ending)) {
            state.bad_sync = None;
            return Err(io::Error::other("simulated failure to reach the disk"));
        }
        let file = state.files.get_mut(&self.path).expect("open file exists");
        // The same as copying `current`, without copying the unchanged bytes.
        for op in std::mem::take(&mut file.pending) {
            apply(&mut file.durable, &op, None);
        }
        Ok(())
    }
}

impl Drop for MemHandle {
    fn drop(&mut self) {
        if self.locks {
            self.fs.state().open.remove(&self.path);
        }
    }
}

impl FileSystem for MemFs {
    fn open(&self, path: &Path, mode: OpenMode) -> Result<Box<dyn FileIo>> {
        let mut state = self.state();
        let exists = state.files.contains_key(path);
        match (mode, exists) {
            (OpenMode::CreateNew, true) => {
                return Err(Error::InvalidInput(format!(
                    "{} already exists",
                    path.display()
                )))
            }
            (OpenMode::Existing, false) => {
                return Err(Error::Io(io::Error::from(ErrorKind::NotFound)))
            }
            _ => {}
        }
        if state.open.contains(path) {
            return Err(locked(path));
        }
        // Creating a file, like any write, may fail after `fail_after`.
        if mode != OpenMode::Existing {
            MemHandle::step(&mut state)?;
            let file = state.files.entry(path.to_path_buf()).or_default();
            // A new (or emptied) file survives a crash only once synced, but its name
            // does: modelled as an empty durable file.
            if mode == OpenMode::CreateOrTruncate || !exists {
                file.pending.push(Pending::SetLen(0));
                file.current.clear();
            }
        }
        state.open.insert(path.to_path_buf());
        Ok(Box::new(MemHandle {
            fs: self.clone(),
            path: path.to_path_buf(),
            locks: true,
        }))
    }

    fn open_shared(&self, path: &Path, create: bool) -> Result<Box<dyn FileIo>> {
        let mut state = self.state();
        if !state.files.contains_key(path) {
            if !create {
                return Err(Error::Io(io::Error::from(ErrorKind::NotFound)));
            }
            MemHandle::step(&mut state)?;
            state.files.insert(path.to_path_buf(), MemFile::default());
        }
        Ok(Box::new(MemHandle {
            fs: self.clone(),
            path: path.to_path_buf(),
            locks: false,
        }))
    }

    fn exists(&self, path: &Path) -> bool {
        self.state().files.contains_key(path)
    }

    fn list(&self, dir: &Path) -> Result<Vec<PathBuf>> {
        let state = self.state();
        let inside = state.files.keys().filter(|p| p.parent() == Some(dir));
        Ok(inside.cloned().collect())
    }

    fn create_dir(&self, _: &Path) -> Result<()> {
        Ok(())
    }

    fn share(&self) -> Arc<dyn FileSystem> {
        Arc::new(self.clone())
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<()> {
        let mut state = self.state();
        if let Some(open) = [from, to].iter().find(|p| state.open.contains(**p)) {
            return Err(locked(open));
        }
        if !state.files.contains_key(from) {
            return Err(Error::Io(io::Error::from(ErrorKind::NotFound)));
        }
        MemHandle::step(&mut state)?;
        // The name is safe at once; bytes that were never synced are still at risk.
        let file = state.files.remove(from).expect("checked");
        state.files.insert(to.to_path_buf(), file);
        Ok(())
    }

    fn remove(&self, path: &Path) -> Result<()> {
        let mut state = self.state();
        if state.open.contains(path) {
            return Err(locked(path));
        }
        MemHandle::step(&mut state)?;
        match state.files.remove(path) {
            Some(_) => Ok(()),
            None => Err(Error::Io(io::Error::from(ErrorKind::NotFound))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(fs: &MemFs, name: &str, mode: OpenMode) -> Box<dyn FileIo> {
        fs.open(Path::new(name), mode).unwrap()
    }

    #[test]
    fn synced_writes_survive_and_unsynced_ones_may_not() {
        let fs = MemFs::new();
        let mut f = open(&fs, "a", OpenMode::CreateNew);
        f.write_all_at(0, b"hello").unwrap();
        f.sync().unwrap();
        f.write_all_at(5, b" world").unwrap();
        let mut buf = [0u8; 11];
        f.read_exact_at(0, &mut buf).unwrap();
        assert_eq!(&buf, b"hello world");
        drop(f);

        let lose = fs.clone();
        lose.crash(Crash::LoseAll);
        assert_eq!(fs.read("a").unwrap(), b"hello");
        let mut f = open(&fs, "a", OpenMode::Existing);
        f.write_all_at(5, b"!").unwrap();
        drop(f);
        fs.crash(Crash::KeepAll);
        assert_eq!(fs.read("a").unwrap(), b"hello!");
    }

    #[test]
    fn random_crashes_keep_a_subset_and_may_tear() {
        let mut outcomes = HashSet::new();
        for seed in 0..200 {
            let fs = MemFs::new();
            let mut f = open(&fs, "a", OpenMode::CreateNew);
            f.write_all_at(0, &[1u8; 2048]).unwrap();
            f.sync().unwrap();
            f.write_all_at(0, &[2u8; 2048]).unwrap();
            f.write_all_at(2048, &[3u8; 512]).unwrap();
            drop(f);
            fs.crash(Crash::Random(seed));
            let bytes = fs.read("a").unwrap();
            // Synced data is never lost: the file is at least as long, and every
            // sector holds the old or the new value.
            assert!(bytes.len() == 2048 || bytes.len() == 2560, "seed {seed}");
            for sector in bytes[..2048].chunks(512) {
                assert!(sector.iter().all(|&b| b == sector[0]), "seed {seed}");
            }
            let first: Vec<u8> = bytes.chunks(512).map(|s| s[0]).collect();
            outcomes.insert(first);
        }
        // Lost, kept and torn writes all happen.
        assert!(outcomes.contains(&vec![1, 1, 1, 1]));
        assert!(outcomes.contains(&vec![2, 2, 2, 2, 3]));
        assert!(outcomes
            .iter()
            .any(|o| o[..4].contains(&1) && o[..4].contains(&2)));
    }

    #[test]
    fn a_second_handle_is_locked_out_until_the_first_is_dropped() {
        let fs = MemFs::new();
        let f = open(&fs, "a", OpenMode::CreateNew);
        let err = fs.open(Path::new("a"), OpenMode::Existing).unwrap_err();
        assert!(matches!(err, Error::Locked(_)), "{err}");
        drop(f);
        open(&fs, "a", OpenMode::Existing);
        // A crash forgets every handle, as the dead process held them.
        let _held = open(&fs, "a", OpenMode::Existing);
        fs.crash(Crash::KeepAll);
        open(&fs, "a", OpenMode::Existing);
    }

    #[test]
    fn steps_fail_after_the_limit() {
        let fs = MemFs::new();
        let mut f = open(&fs, "a", OpenMode::CreateNew);
        fs.fail_after(2);
        f.write_all_at(0, b"a").unwrap();
        f.sync().unwrap();
        assert!(f.write_all_at(1, b"b").is_err());
        assert!(f.sync().is_err());
        drop(f);
        fs.crash(Crash::KeepAll);
        assert_eq!(fs.read("a").unwrap(), b"a");
        let mut f = open(&fs, "a", OpenMode::Existing);
        f.write_all_at(1, b"b").unwrap();
    }

    #[test]
    fn create_modes() {
        let fs = MemFs::new();
        drop(open(&fs, "a", OpenMode::CreateNew));
        assert!(fs.open(Path::new("a"), OpenMode::CreateNew).is_err());
        assert!(fs.open(Path::new("b"), OpenMode::Existing).is_err());
        let mut f = open(&fs, "a", OpenMode::Existing);
        f.write_all_at(0, b"xyz").unwrap();
        f.sync().unwrap();
        drop(f);
        drop(open(&fs, "a", OpenMode::CreateOrTruncate));
        assert_eq!(fs.read("a").unwrap(), b"");
    }

    #[test]
    fn os_files_lock_and_truncate() {
        let dir = crate::testutil::TempDir::new();
        let path = dir.file("a");
        let mut f = OsFs.open(&path, OpenMode::CreateNew).unwrap();
        f.write_all_at(0, b"abc").unwrap();
        f.sync().unwrap();
        assert!(matches!(
            OsFs.open(&path, OpenMode::Existing),
            Err(Error::Locked(_))
        ));
        drop(f);
        let mut f = OsFs.open(&path, OpenMode::CreateOrTruncate).unwrap();
        assert_eq!(f.len().unwrap(), 0);
    }
}
