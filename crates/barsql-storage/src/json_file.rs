use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde::de::DeserializeOwned;

const STALE_TMP: Duration = Duration::from_secs(60 * 60);

// A store file that didn't parse and was loaded as defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetAside {
    pub file: PathBuf,
    // None: the file couldn't be moved, so it stays in place and writes to it are refused.
    pub copy: Option<PathBuf>,
    pub error: String,
}

static SET_ASIDE: Mutex<Vec<SetAside>> = Mutex::new(Vec::new());
static KEPT: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Mutex::default);

// What this process has set aside, oldest first; dismissing an entry still leaves its writes refused.
pub fn set_aside_files() -> Vec<SetAside> {
    lock(&SET_ASIDE).clone()
}

pub fn dismiss_set_aside(file: &Path) {
    lock(&SET_ASIDE).retain(|r| r.file != file);
}

// An unparseable file is moved to a .corrupt-* sibling so the next write can't destroy it. Other read
// errors are returned so the caller can refuse to overwrite the file later.
pub fn load_json_file<T: DeserializeOwned + Default>(path: &Path) -> io::Result<T> {
    load_or_set_aside(path, &corrupt_copy_path(path))
}

fn load_or_set_aside<T: DeserializeOwned + Default>(path: &Path, copy: &Path) -> io::Result<T> {
    sweep_stale_tmp(path);
    let data = match fs::read(path) {
        Ok(data) => data,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            lock(&KEPT).remove(path);
            return Ok(T::default());
        }
        Err(err) => return Err(err),
    };
    let data = data.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&data);
    match serde_json::from_slice::<Option<T>>(data) {
        Ok(value) => {
            lock(&KEPT).remove(path);
            Ok(value.unwrap_or_default())
        }
        Err(err) => {
            let moved = fs::rename(path, copy).is_ok();
            if !moved {
                lock(&KEPT).insert(path.to_path_buf());
            }
            let mut records = lock(&SET_ASIDE);
            records.retain(|r| r.file != path);
            records.push(SetAside {
                file: path.to_path_buf(),
                copy: moved.then(|| copy.to_path_buf()),
                error: err.to_string(),
            });
            Ok(T::default())
        }
    }
}

pub fn save_json_file<T: Serialize + ?Sized>(path: &Path, value: &T) -> io::Result<()> {
    let data = serde_json::to_vec_pretty(value).map_err(io::Error::other)?;
    write_file_atomic(path, &data)
}

// A store's file and its state. Changes are kept only once they're on disk, so a failed write leaves the
// state as the file is.
pub(crate) struct JsonStore<T> {
    path: PathBuf,
    state: Mutex<T>,
}

pub(crate) struct Locked<'a, T> {
    path: &'a Path,
    state: std::sync::MutexGuard<'a, T>,
}

impl<T: Serialize + DeserializeOwned + Default> JsonStore<T> {
    pub(crate) fn open(path: PathBuf) -> io::Result<Self> {
        let state = load_json_file(&path)?;
        Ok(Self { path, state: Mutex::new(state) })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn read<R>(&self, read: impl FnOnce(&T) -> R) -> R {
        read(&lock(&self.state))
    }

    pub(crate) fn lock(&self) -> Locked<'_, T> {
        Locked { path: &self.path, state: lock(&self.state) }
    }

    pub(crate) fn update<R>(&self, change: impl FnOnce(&mut T) -> R) -> io::Result<R>
    where
        T: Clone,
    {
        self.lock().update(change)
    }
}

impl<T: Serialize> Locked<'_, T> {
    pub(crate) fn update<R>(&mut self, change: impl FnOnce(&mut T) -> R) -> io::Result<R>
    where
        T: Clone,
    {
        let mut next = self.state.clone();
        let out = change(&mut next);
        save_json_file(self.path, &next)?;
        *self.state = next;
        Ok(out)
    }

    // Keeps the change even when the write fails, for a value the caller has already applied.
    pub(crate) fn apply(&mut self, change: impl FnOnce(&mut T)) -> io::Result<()> {
        change(&mut self.state);
        save_json_file(self.path, &*self.state)
    }

    // Writes the state as a following `commit` will leave it, without copying it.
    pub(crate) fn write<V: Serialize + ?Sized>(&self, next: &V) -> io::Result<()> {
        save_json_file(self.path, next)
    }

    // Only after a `write` of the result succeeded, or for a state read from the file itself.
    pub(crate) fn commit(&mut self, change: impl FnOnce(&mut T)) {
        change(&mut self.state);
    }
}

impl<T> std::ops::Deref for Locked<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.state
    }
}

// Write-then-rename, so a crash mid-write never leaves a truncated file.
pub fn write_file_atomic(path: &Path, data: &[u8]) -> io::Result<()> {
    if lock(&KEPT).contains(path) {
        return Err(io::Error::other(format!(
            "{} couldn't be read or set aside, so it isn't overwritten",
            path.display()
        )));
    }
    write_with(path, data, &format!("{}{}", tmp_prefix(path), unix_nanos()), create_private, restrict_permissions)
}

// `prepare` gets the temp file before it replaces `path`.
pub(crate) fn write_atomic(
    path: &Path,
    data: &[u8],
    tmp_name: &str,
    prepare: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<()> {
    write_with(path, data, tmp_name, |tmp| File::create_new(tmp), prepare)
}

fn write_with(
    path: &Path,
    data: &[u8],
    tmp_name: &str,
    create: impl FnOnce(&Path) -> io::Result<File>,
    prepare: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<()> {
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let tmp_path = dir.join(tmp_name);
    let result = (|| {
        let mut tmp = create(&tmp_path)?;
        tmp.write_all(data)?;
        tmp.sync_all()?;
        drop(tmp);
        prepare(&tmp_path)?;
        fs::rename(&tmp_path, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    result?;
    if let Ok(dir) = File::open(dir) {
        let _ = dir.sync_all();
    }
    Ok(())
}

fn create_private(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

#[cfg(unix)]
fn restrict_permissions(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
fn restrict_permissions(_: &Path) -> io::Result<()> {
    Ok(())
}

fn tmp_prefix(path: &Path) -> String {
    let file_name = path.file_name().map(|n| n.to_string_lossy()).unwrap_or_default();
    format!("{file_name}.tmp-")
}

// Temp files left by a crash; young ones may belong to another running copy.
fn sweep_stale_tmp(path: &Path) {
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let prefix = tmp_prefix(path);
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let stale = entry.metadata().is_ok_and(|meta| {
            meta.is_file() && meta.modified().is_ok_and(|at| at.elapsed().is_ok_and(|age| age > STALE_TMP))
        });
        if stale && entry.file_name().to_string_lossy().starts_with(&prefix) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn corrupt_copy_path(path: &Path) -> PathBuf {
    let mut copy = path.as_os_str().to_owned();
    copy.push(format!(".corrupt-{}", unix_nanos()));
    PathBuf::from(copy)
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(crate) fn unix_nanos() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_write_creates_and_overwrites_without_leftovers() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("out.json");
        write_file_atomic(&path, b"hello").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"hello");
        write_file_atomic(&path, b"new content").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new content");
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn atomic_write_fails_on_a_missing_directory() {
        assert!(write_file_atomic(Path::new("/no/such/dir/out.json"), b"x").is_err());
    }

    #[test]
    fn null_and_missing_files_load_as_default() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("settings.json");
        assert_eq!(load_json_file::<Vec<String>>(&path).unwrap(), Vec::<String>::new());
        fs::write(&path, "null").unwrap();
        assert_eq!(load_json_file::<Vec<String>>(&path).unwrap(), Vec::<String>::new());
        assert!(path.exists(), "a literal null is valid, not corrupt");
    }

    fn record_for(path: &Path) -> Option<SetAside> {
        set_aside_files().into_iter().find(|r| r.file == path)
    }

    #[test]
    fn a_file_with_a_bom_loads() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("settings.json");
        fs::write(&path, b"\xEF\xBB\xBF[\"a\"]").unwrap();
        assert_eq!(load_json_file::<Vec<String>>(&path).unwrap(), ["a"]);
        assert!(record_for(&path).is_none());
    }

    #[test]
    fn a_corrupt_file_is_set_aside_and_recorded() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("history.json");
        fs::write(&path, "{broken").unwrap();
        assert_eq!(load_json_file::<Vec<String>>(&path).unwrap(), Vec::<String>::new());
        let record = record_for(&path).unwrap();
        let copy = record.copy.unwrap();
        assert_eq!(fs::read_to_string(&copy).unwrap(), "{broken");
        assert!(copy.file_name().unwrap().to_string_lossy().starts_with("history.json.corrupt-"));
        assert!(!record.error.is_empty());
        save_json_file(&path, &["new"]).unwrap();
        dismiss_set_aside(&path);
        assert!(record_for(&path).is_none());
    }

    #[test]
    fn a_file_that_cant_be_set_aside_is_never_overwritten() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("connections.json");
        fs::write(&path, "{broken").unwrap();
        let copy = tmp.path().join("missing").join("copy");
        assert_eq!(load_or_set_aside::<Vec<String>>(&path, &copy).unwrap(), Vec::<String>::new());
        assert_eq!(record_for(&path).unwrap().copy, None);
        assert!(save_json_file(&path, &["new"]).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "{broken");

        fs::write(&path, "[]").unwrap();
        load_json_file::<Vec<String>>(&path).unwrap();
        save_json_file(&path, &["new"]).unwrap();
    }

    #[test]
    fn stale_temp_files_are_swept_on_load() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("session.json");
        let old = SystemTime::now() - STALE_TMP * 2;
        for name in ["session.json.tmp-1", "session.json.tmp-2", "other.json.tmp-1"] {
            fs::write(tmp.path().join(name), "x").unwrap();
        }
        for name in ["session.json.tmp-1", "other.json.tmp-1"] {
            File::options().write(true).open(tmp.path().join(name)).unwrap().set_modified(old).unwrap();
        }
        load_json_file::<Vec<String>>(&path).unwrap();
        let mut left: Vec<_> = fs::read_dir(tmp.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        left.sort();
        assert_eq!(left, ["other.json.tmp-1", "session.json.tmp-2"]);
    }

    #[test]
    fn temp_files_are_private_from_creation() {
        let tmp = tempfile::tempdir().unwrap();
        let file = create_private(&tmp.path().join("t")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        }
        drop(file);
    }
}
