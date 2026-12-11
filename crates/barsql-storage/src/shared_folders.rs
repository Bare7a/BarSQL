use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use barsql_core::SavedQuery;
use barsql_core::clock::{file_rfc3339, now_rfc3339};
use barsql_core::scope::{base_id, same_connection};
use barsql_core::shared::{self, SharedFolder};

use crate::json_file::{unix_nanos, write_atomic};
use crate::{load_json_file, save_json_file};

// Bigger files are skipped, as theme files are.
pub const MAX_FILE_BYTES: u64 = 1024 * 1024;
const MAX_DEPTH: usize = 8;
const MAX_FILES: usize = 5000;
// No queries, but thousands of files when a whole repo is linked.
const SKIPPED: [&str; 2] = ["node_modules", "target"];
// Saves write hidden temp files; a scan deletes ones a crash left, once this old.
const TMP_MARK: &str = ".barsql-tmp-";
const STALE_TMP: Duration = Duration::from_secs(60);

// `rescan` keeps what it read, so the next one reads only changed files.
pub struct SharedFolderStore {
    path: PathBuf,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    folders: Vec<SharedFolder>,
    files: HashMap<String, Files>,
    // A scan that ran alongside a write starts over.
    writes: u64,
}

// Shared, so a rescan copies no text it already has.
type Files = BTreeMap<String, Arc<File>>;

#[derive(Clone, PartialEq)]
struct File {
    len: u64,
    modified: Option<SystemTime>,
    crlf: bool,
    bom: bool,
    query: SavedQuery,
}

impl File {
    fn differs(&self, meta: &fs::Metadata) -> bool {
        self.len != meta.len() || self.modified != meta.modified().ok()
    }
}

// A write refused because the file is no longer what was read, as when a teammate saved a newer version.
#[derive(Debug)]
struct ChangedOnDisk;

impl std::fmt::Display for ChangedOnDisk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the file changed on disk since it was read")
    }
}

impl std::error::Error for ChangedOnDisk {}

impl SharedFolderStore {
    pub fn changed_on_disk(error: &io::Error) -> bool {
        error.get_ref().is_some_and(|inner| inner.is::<ChangedOnDisk>())
    }

    // Fails with `changed_on_disk` when the query's file no longer matches what was read.
    pub fn ensure_current(&self, id: &str) -> io::Result<()> {
        let Some((folder_id, file)) = shared::split_query_id(id) else { return Ok(()) };
        let state = self.lock();
        let root = state.folders.iter().find(|folder| folder.id == folder_id).map(|folder| PathBuf::from(&folder.path));
        let cached = state.files.get(folder_id).and_then(|files| files.get(file));
        let meta = root.and_then(|root| inside(&root, file)).and_then(|path| fs::metadata(path).ok());
        match cached.zip(meta) {
            Some((cached, meta)) if cached.differs(&meta) => Err(io::Error::other(ChangedOnDisk)),
            _ => Ok(()),
        }
    }

    pub fn open(data_dir: &Path) -> io::Result<Self> {
        let path = data_dir.join("shared_folders.json");
        let folders = load_json_file(&path)?;
        Ok(Self { path, state: Mutex::new(State { folders, ..Default::default() }) })
    }

    pub fn folders(&self) -> Vec<SharedFolder> {
        self.lock().folders.clone()
    }

    // Every folder's when `connection_id` is empty.
    pub fn list(&self, connection_id: &str) -> Vec<SavedQuery> {
        let state = self.lock();
        let shown = state.folders.iter().filter(|folder| connection_id.is_empty() || folder.shows_on(connection_id));
        shown
            .filter_map(|folder| state.files.get(&folder.id))
            .flat_map(|files| files.values().map(|file| file.query.clone()))
            .collect()
    }

    pub fn owns(&self, id: &str) -> bool {
        shared::split_query_id(id).is_some_and(|(folder, _)| self.lock().folders.iter().any(|f| f.id == folder))
    }

    // Adds the folder if it's new.
    pub fn add(&self, path: &Path, connection_id: &str) -> io::Result<SharedFolder> {
        let shown = path.display().to_string();
        let mut added = SharedFolder::default();
        self.change_folders(|folders| {
            let ix = folders.iter().position(|folder| same_path(&folder.path, &shown)).unwrap_or_else(|| {
                let id = uuid::Uuid::new_v4().to_string();
                folders.push(SharedFolder { id, path: shown.clone(), connections: Vec::new() });
                folders.len() - 1
            });
            if !folders[ix].shows_on(connection_id) {
                folders[ix].connections.push(base_id(connection_id).to_string());
            }
            added = folders[ix].clone();
        })?;
        Ok(added)
    }

    // A folder left on no connection is forgotten; its files stay.
    pub fn set_linked(&self, folder_id: &str, connection_id: &str, linked: bool) -> io::Result<()> {
        self.change_folders(|folders| {
            let Some(folder) = folders.iter_mut().find(|folder| folder.id == folder_id) else { return };
            folder.connections.retain(|other| !same_connection(other, connection_id));
            if linked {
                folder.connections.push(base_id(connection_id).to_string());
            }
            folders.retain(|folder| !folder.connections.is_empty());
        })
    }

    // For a deleted connection. Folders left on no connection are forgotten.
    pub fn unlink_everywhere(&self, connection_id: &str) -> io::Result<()> {
        if !self.lock().folders.iter().any(|folder| folder.shows_on(connection_id)) {
            return Ok(());
        }
        self.change_folders(|folders| {
            for folder in folders.iter_mut() {
                folder.connections.retain(|other| !same_connection(other, connection_id));
            }
            folders.retain(|folder| !folder.connections.is_empty());
        })
    }

    fn change_folders(&self, change: impl FnOnce(&mut Vec<SharedFolder>)) -> io::Result<()> {
        let mut state = self.lock();
        let mut folders = state.folders.clone();
        change(&mut folders);
        save_json_file(&self.path, &folders)?;
        state.files.retain(|id, _| folders.iter().any(|folder| &folder.id == id));
        state.folders = folders;
        state.writes += 1;
        Ok(())
    }

    // True when the listed queries changed.
    pub fn rescan(&self) -> bool {
        let snapshot = |state: &State| (state.folders.clone(), state.files.clone(), state.writes);
        let (mut folders, mut before, mut writes) = snapshot(&self.lock());
        // Writes keep racing it: the last try holds the lock.
        let mut tries = 1;
        loop {
            let mut after = scan_all(&folders, &before);
            let mut state = self.lock();
            if state.writes != writes {
                if tries < 3 {
                    tries += 1;
                    (folders, before, writes) = snapshot(&state);
                    continue;
                }
                let folders = state.folders.clone();
                after = scan_all(&folders, &state.files);
            }
            let changed = !same_files(&state.files, &after);
            state.files = after;
            return changed;
        }
    }

    // Renames the file only when the name changed. A taken name gets " 2", " 3"…
    pub fn save(&self, query: SavedQuery) -> io::Result<SavedQuery> {
        let mut state = self.lock();
        let (folder_id, old) = match shared::split_query_id(&query.id) {
            Some((folder, file)) => (folder.to_string(), Some(file.to_string())),
            None => (query.folder_id.clone(), None),
        };
        let folder = state.folders.iter().find(|folder| folder.id == folder_id).cloned();
        let folder = folder.ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "the shared folder isn't listed"))?;
        let root = PathBuf::from(&folder.path);
        let files = state.files.entry(folder.id.clone()).or_default();
        let file = target_file(&root, files, &query.name, old.as_deref())?;
        let previous = old.as_deref().and_then(|old| files.get(old)).cloned();
        let from = old.as_deref().and_then(|old| inside(&root, old));
        // Uncached, the file itself has the line endings to keep.
        let (crlf, bom) = match &previous {
            Some(previous) => (previous.crlf, previous.bom),
            None => from.as_deref().and_then(|from| fs::read(from).ok()).map_or_default(|bytes| line_style(&bytes)),
        };
        let path = root.join(&file);
        let sql = query.sql.replace("\r\n", "\n");
        let on_disk = from.as_deref().and_then(|from| fs::metadata(from).ok());
        let stale = previous.as_ref().zip(on_disk.as_ref()).is_some_and(|(previous, meta)| previous.differs(meta));
        let same_sql = previous.as_ref().is_some_and(|previous| previous.query.sql == sql);
        if stale && !same_sql {
            return Err(io::Error::other(ChangedOnDisk));
        }
        let moved = from.filter(|_| old.as_deref() != Some(file.as_str()));
        if same_sql && on_disk.is_some() {
            // Only the name changed: the file moves as it is, a newer version on disk included.
            if let Some(moved) = moved {
                move_file(&moved, &path)?;
            }
            let meta = fs::metadata(&path)?;
            let fresh =
                read(&folder, &file, &path, &meta).ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))?;
            let created_at = previous.map(|previous| previous.query.created_at.clone()).filter(|at| !at.is_empty());
            let saved =
                SavedQuery { created_at: created_at.unwrap_or(fresh.query.created_at.clone()), ..fresh.query.clone() };
            if let Some(old) = old {
                files.remove(&old);
            }
            files.insert(file, Arc::new(File { query: saved.clone(), ..fresh }));
            state.writes += 1;
            return Ok(saved);
        }
        let meta = write_file(moved, &path, &sql, crlf, bom)?;
        let modified = meta.modified().ok();
        let created_at = previous.map(|previous| previous.query.created_at.clone()).filter(|at| !at.is_empty());
        let saved = SavedQuery {
            id: shared::query_id(&folder.id, &file),
            name: shared::name_of(&file),
            connection_id: String::new(),
            sql,
            created_at: created_at.unwrap_or_else(now_rfc3339),
            updated_at: modified.map(file_rfc3339).unwrap_or_else(now_rfc3339),
            folder_id: folder.id,
        };
        if let Some(old) = old {
            files.remove(&old);
        }
        files.insert(file, Arc::new(File { len: meta.len(), modified, crlf, bom, query: saved.clone() }));
        state.writes += 1;
        Ok(saved)
    }

    // False when the file was already gone.
    pub fn delete(&self, id: &str) -> io::Result<bool> {
        let Some((folder_id, file)) = shared::split_query_id(id) else { return Ok(false) };
        let mut state = self.lock();
        let root = state.folders.iter().find(|folder| folder.id == folder_id).map(|folder| PathBuf::from(&folder.path));
        let Some(path) = root.and_then(|root| inside(&root, file)) else { return Ok(false) };
        let existed = match fs::remove_file(&path) {
            Ok(()) => true,
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => return Err(error),
        };
        if let Some(files) = state.files.get_mut(folder_id) {
            files.remove(file);
        }
        state.writes += 1;
        Ok(existed)
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

// Its current file while the name is unchanged, even one `file_for` would spell differently.
fn target_file(root: &Path, files: &Files, name: &str, old: Option<&str>) -> io::Result<String> {
    if let Some(old) = old.filter(|old| name == shared::name_of(old)) {
        return Ok(old.to_string());
    }
    let wanted = shared::file_for(name)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "the name has nothing a file name can hold"))?;
    Ok(free_name(root, files, on_disk_folders(root, &wanted), old))
}

// Folders spelled as a scan will find them, where the file system ignores case.
fn on_disk_folders(root: &Path, file: &str) -> String {
    let mut parts: Vec<String> = file.split('/').map(str::to_string).collect();
    let mut dir = root.to_path_buf();
    let last = parts.len() - 1;
    for part in &mut parts[..last] {
        if !dir.join(&*part).is_dir() {
            break;
        }
        let entries = fs::read_dir(&dir).into_iter().flatten().flatten();
        let names: Vec<String> = entries.filter_map(|entry| entry.file_name().into_string().ok()).collect();
        if !names.contains(part)
            && let Some(name) = names.into_iter().find(|name| name.to_lowercase() == part.to_lowercase())
        {
            *part = name;
        }
        dir.push(&*part);
    }
    parts.join("/")
}

fn move_file(from: &Path, path: &Path) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    match fs::rename(from, path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

// Moves `from` to `path` first, if given.
fn write_file(from: Option<PathBuf>, path: &Path, sql: &str, crlf: bool, bom: bool) -> io::Result<fs::Metadata> {
    let mut text = if crlf { sql.replace('\n', "\r\n") } else { sql.to_string() };
    if bom {
        text.insert(0, '\u{feff}');
    }
    if text.len() as u64 > MAX_FILE_BYTES {
        return Err(io::Error::new(io::ErrorKind::FileTooLarge, "a shared query can't be larger than 1 MB"));
    }
    match from {
        Some(from) => move_file(&from, path)?,
        None => {
            if let Some(dir) = path.parent() {
                fs::create_dir_all(dir)?;
            }
        }
    }
    let path = &written_path(path);
    let name = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    let tmp_name = format!(".{name}{TMP_MARK}{}", unix_nanos());
    write_atomic(path, text.as_bytes(), &tmp_name, |written| keep_permissions(path, written))?;
    fs::metadata(path)
}

// A linked file is written where it points, so the link stays.
fn written_path(path: &Path) -> PathBuf {
    let link = fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink());
    link.then(|| fs::canonicalize(path).ok()).flatten().unwrap_or_else(|| path.to_path_buf())
}

fn same_files(a: &HashMap<String, Files>, b: &HashMap<String, Files>) -> bool {
    let same = |x: &Files, y: &Files| {
        x.len() == y.len() && x.iter().zip(y).all(|((xk, xv), (yk, yv))| xk == yk && (Arc::ptr_eq(xv, yv) || xv == yv))
    };
    a.len() == b.len() && a.iter().all(|(id, files)| b.get(id).is_some_and(|other| same(files, other)))
}

fn scan_all(folders: &[SharedFolder], before: &HashMap<String, Files>) -> HashMap<String, Files> {
    folders.iter().map(|folder| (folder.id.clone(), scan(folder, before.get(&folder.id)))).collect()
}

// A folder that's gone lists nothing.
fn scan(folder: &SharedFolder, before: Option<&Files>) -> Files {
    let root = Path::new(&folder.path);
    let mut found = Vec::new();
    walk(root, root, 0, &mut HashSet::new(), &mut found);
    let entry = |(file, path, meta): (String, PathBuf, fs::Metadata)| {
        let modified = meta.modified().ok();
        let kept =
            before.and_then(|before| before.get(&file)).filter(|old| old.len == meta.len() && old.modified == modified);
        let read = match kept {
            Some(old) => Arc::clone(old),
            None => Arc::new(read(folder, &file, &path, &meta)?),
        };
        Some((file, read))
    };
    found.into_iter().filter_map(entry).collect()
}

// Follows links, visiting each real folder once. Skips hidden entries, names that aren't UTF-8 and `SKIPPED`.
fn walk(
    root: &Path,
    dir: &Path,
    depth: usize,
    seen: &mut HashSet<PathBuf>,
    found: &mut Vec<(String, PathBuf, fs::Metadata)>,
) {
    if !fs::canonicalize(dir).is_ok_and(|real| seen.insert(real)) {
        return;
    }
    let Ok(read) = fs::read_dir(dir) else { return };
    let mut entries: Vec<_> = read.flatten().collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        if found.len() >= MAX_FILES {
            return;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_string) else { continue };
        let Ok(kind) = entry.file_type() else { continue };
        let path = entry.path();
        if name.starts_with('.') {
            if name.contains(TMP_MARK) && kind.is_file() {
                remove_if_stale(&path);
            }
            continue;
        }
        // Read as `save` reads it, since a directory entry's copy can lag on Windows.
        let Ok(meta) = fs::metadata(&path) else { continue };
        if meta.is_dir() {
            if depth + 1 < MAX_DEPTH && !SKIPPED.contains(&name.as_str()) {
                walk(root, &path, depth + 1, seen, found);
            }
            continue;
        }
        let sql = name.len() > 4 && name.to_ascii_lowercase().ends_with(".sql");
        if !meta.is_file() || !sql || meta.len() > MAX_FILE_BYTES {
            continue;
        }
        let Ok(relative) = path.strip_prefix(root) else { continue };
        let parts: Vec<_> = relative.components().map(|part| part.as_os_str().to_string_lossy()).collect();
        found.push((parts.join("/"), path, meta));
    }
}

fn remove_if_stale(path: &Path) {
    let modified = fs::metadata(path).and_then(|meta| meta.modified());
    if modified.is_ok_and(|at| at.elapsed().is_ok_and(|age| age > STALE_TMP)) {
        let _ = fs::remove_file(path);
    }
}

// (CRLF, BOM)
fn line_style(bytes: &[u8]) -> (bool, bool) {
    (bytes.windows(2).any(|pair| pair == b"\r\n"), bytes.starts_with("\u{feff}".as_bytes()))
}

// Files that aren't UTF-8 are skipped, as saving them would mangle them.
fn read(folder: &SharedFolder, file: &str, path: &Path, meta: &fs::Metadata) -> Option<File> {
    let bytes = fs::read(path).ok()?;
    let (crlf, bom) = line_style(&bytes);
    let text = String::from_utf8(bytes).ok()?;
    let body = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let modified = meta.modified().ok();
    let updated_at = modified.map(file_rfc3339).unwrap_or_default();
    let created_at = meta.created().ok().map(file_rfc3339).unwrap_or_else(|| updated_at.clone());
    let query = SavedQuery {
        id: shared::query_id(&folder.id, file),
        name: shared::name_of(file),
        connection_id: String::new(),
        sql: body.replace("\r\n", "\n"),
        created_at,
        updated_at,
        folder_id: folder.id.clone(),
    };
    Some(File { len: meta.len(), modified, crlf, bom, query })
}

// Names differing only in case clash, as on Windows. On disk, `current` in another case may be itself.
fn free_name(root: &Path, files: &Files, wanted: String, current: Option<&str>) -> String {
    let same = |a: &str, b: &str| a.to_lowercase() == b.to_lowercase();
    let taken = |file: &str| {
        files.keys().any(|other| Some(other.as_str()) != current && same(other, file))
            || (root.join(file).exists() && current.is_none_or(|current| !same(current, file)))
    };
    if !taken(&wanted) {
        return wanted;
    }
    let stem = &wanted[..wanted.len() - ".sql".len()];
    (2..).map(|n| format!("{stem} {n}.sql")).find(|file| !taken(file)).unwrap_or(wanted)
}

// `file` under `root`, unless it would step out of it.
fn inside(root: &Path, file: &str) -> Option<PathBuf> {
    let relative = Path::new(file);
    relative.components().all(|part| matches!(part, Component::Normal(_))).then(|| root.join(relative))
}

fn same_path(a: &str, b: &str) -> bool {
    if cfg!(windows) { a.to_lowercase() == b.to_lowercase() } else { a == b }
}

// The repo's file keeps its permissions, unlike BarSQL's own files.
#[cfg(unix)]
fn keep_permissions(path: &Path, written: &Path) -> io::Result<()> {
    match fs::metadata(path) {
        Ok(meta) => fs::set_permissions(written, meta.permissions()),
        Err(_) => Ok(()),
    }
}

#[cfg(not(unix))]
fn keep_permissions(_: &Path, _: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Setup {
        _tmp: tempfile::TempDir,
        data: PathBuf,
        root: PathBuf,
        store: SharedFolderStore,
        folder: SharedFolder,
    }

    fn setup() -> Setup {
        let tmp = tempfile::tempdir().unwrap();
        let (data, root) = (tmp.path().join("data"), tmp.path().join("repo").join("sql"));
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&root).unwrap();
        let store = SharedFolderStore::open(&data).unwrap();
        let folder = store.add(&root, "c1").unwrap();
        Setup { _tmp: tmp, data, root, store, folder }
    }

    fn write(root: &Path, file: &str, body: impl AsRef<[u8]>) {
        let path = root.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }

    fn names(store: &SharedFolderStore) -> Vec<String> {
        store.list("").into_iter().map(|query| query.name).collect()
    }

    fn new_query(folder: &SharedFolder, name: &str, sql: &str) -> SavedQuery {
        SavedQuery { name: name.into(), sql: sql.into(), folder_id: folder.id.clone(), ..Default::default() }
    }

    #[test]
    fn lists_sql_files_and_skips_the_rest() {
        let s = setup();
        write(&s.root, "a.sql", "SELECT 1");
        write(&s.root, "reports/b.SQL", "SELECT 2");
        write(&s.root, ".hidden.sql", "x");
        write(&s.root, ".git/c.sql", "x");
        write(&s.root, "node_modules/d.sql", "x");
        write(&s.root, "target/e.sql", "x");
        write(&s.root, "notes.txt", "x");
        write(&s.root, "latin1.sql", [0xe9u8, 0x20]);
        write(&s.root, "big.sql", vec![b' '; MAX_FILE_BYTES as usize + 1]);
        write(&s.root, &format!("{}deep.sql", "d/".repeat(MAX_DEPTH)), "x");
        assert!(s.store.rescan());
        assert_eq!(names(&s.store), ["a", "reports/b"]);
        let query = &s.store.list("c1")[0];
        assert_eq!(
            (query.id.as_str(), query.folder_id.as_str()),
            (format!("{}:a.sql", s.folder.id).as_str(), s.folder.id.as_str())
        );
        assert!(query.connection_id.is_empty() && !query.updated_at.is_empty() && !query.created_at.is_empty());
        assert!(s.store.list("c2").is_empty(), "only the linked connection shows it");
        assert!(s.store.owns(&query.id) && !s.store.owns("other:a.sql") && !s.store.owns("1b4e28ba"));
    }

    #[test]
    fn line_endings_and_a_bom_survive_a_save() {
        let s = setup();
        write(&s.root, "crlf.sql", "\u{feff}SELECT 1\r\nFROM t\r\n");
        s.store.rescan();
        let query = s.store.list("").remove(0);
        assert_eq!(query.sql, "SELECT 1\nFROM t\n", "the editor gets plain newlines");
        s.store.save(SavedQuery { sql: "SELECT 2\nFROM t\n".into(), ..query }).unwrap();
        assert_eq!(fs::read(s.root.join("crlf.sql")).unwrap(), "\u{feff}SELECT 2\r\nFROM t\r\n".as_bytes());
        let new = s.store.save(new_query(&s.folder, "fresh", "SELECT 3\nFROM t")).unwrap();
        assert_eq!(fs::read_to_string(s.root.join("fresh.sql")).unwrap(), "SELECT 3\nFROM t");
        assert_eq!((new.name.as_str(), new.sql.as_str()), ("fresh", "SELECT 3\nFROM t"));
        assert!(!s.store.rescan(), "its own writes don't count as changes");
    }

    #[test]
    fn new_files_take_a_free_name() {
        let s = setup();
        let saved: Vec<String> = ["Report", "Report", "REPORT", "Top: 10", "reports/Churn"]
            .into_iter()
            .map(|name| s.store.save(new_query(&s.folder, name, "SELECT 1")).unwrap().name)
            .collect();
        assert_eq!(saved, ["Report", "Report 2", "REPORT 3", "Top- 10", "reports/Churn"]);
        assert!(s.root.join("reports").join("Churn.sql").is_file());
        let error = s.store.save(new_query(&s.folder, " / ", "SELECT 1")).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        let gone = SavedQuery { folder_id: "missing".into(), ..new_query(&s.folder, "x", "") };
        assert_eq!(s.store.save(gone).unwrap_err().kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn a_new_name_moves_the_file() {
        let s = setup();
        let saved = s.store.save(new_query(&s.folder, "Before", "SELECT 1")).unwrap();
        let moved = s.store.save(SavedQuery { name: "reports/After".into(), ..saved }).unwrap();
        assert_eq!(moved.id, shared::query_id(&s.folder.id, "reports/After.sql"));
        assert!(!s.root.join("Before.sql").exists() && s.root.join("reports/After.sql").is_file());
        assert_eq!(names(&s.store), ["reports/After"]);
        let recased = s.store.save(SavedQuery { name: "reports/after".into(), ..moved }).unwrap();
        assert_eq!(recased.name, "reports/after", "only the case changes, without a suffix");
        let listed: Vec<_> = fs::read_dir(s.root.join("reports")).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(listed, ["after.sql"]);
    }

    // Where case matters, both files can be listed.
    #[test]
    fn a_case_change_keeps_clear_of_a_file_differing_only_in_case() {
        let s = setup();
        let file = |name: &str| {
            let query = SavedQuery { name: name.into(), ..Default::default() };
            (format!("{name}.sql"), Arc::new(File { len: 0, modified: None, crlf: false, bom: false, query }))
        };
        let both = Files::from([file("report"), file("Report")]);
        assert_eq!(target_file(&s.root, &both, "Report", Some("report.sql")).unwrap(), "Report 2.sql");
        let alone = Files::from([file("report")]);
        assert_eq!(target_file(&s.root, &alone, "Report", Some("report.sql")).unwrap(), "Report.sql");
    }

    #[test]
    fn case_is_ignored_beyond_ascii() {
        let s = setup();
        let saved = s.store.save(new_query(&s.folder, "café", "SELECT 1")).unwrap();
        let recased = s.store.save(SavedQuery { name: "CAFÉ".into(), ..saved }).unwrap();
        assert_eq!(recased.name, "CAFÉ", "only the case changes, without a suffix");
        let file = |name: &str| {
            let query = SavedQuery { name: name.into(), ..Default::default() };
            (format!("{name}.sql"), Arc::new(File { len: 0, modified: None, crlf: false, bom: false, query }))
        };
        let other = Files::from([file("über")]);
        assert_eq!(target_file(&s.root, &other, "Über", None).unwrap(), "Über 2.sql");
    }

    #[test]
    fn a_query_too_large_to_list_isnt_saved() {
        let s = setup();
        let big = " ".repeat(MAX_FILE_BYTES as usize + 1);
        let error = s.store.save(new_query(&s.folder, "big", &big)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::FileTooLarge);
        assert!(!s.root.join("big.sql").exists());
        write(&s.root, "a.sql", "SELECT 1\r\n");
        s.store.rescan();
        let query = s.store.list("").remove(0);
        let lines = "\n".repeat(MAX_FILE_BYTES as usize / 2 + 1);
        let error = s.store.save(SavedQuery { name: "b".into(), sql: lines, ..query }).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::FileTooLarge, "CRLF counts");
        assert_eq!(fs::read_to_string(s.root.join("a.sql")).unwrap(), "SELECT 1\r\n");
        assert_eq!(names(&s.store), ["a"]);
    }

    #[test]
    fn a_rescan_keeps_the_text_it_already_has() {
        let s = setup();
        write(&s.root, "a.sql", "SELECT 1");
        s.store.rescan();
        s.store.save(new_query(&s.folder, "b", "SELECT 2")).unwrap();
        let held = |store: &SharedFolderStore| -> Vec<Arc<File>> {
            store.lock().files[&s.folder.id].values().cloned().collect()
        };
        let before = held(&s.store);
        assert!(!s.store.rescan());
        assert!(before.iter().zip(held(&s.store)).all(|(a, b)| Arc::ptr_eq(a, &b)), "nothing copied");
        assert_eq!(Arc::strong_count(&before[0]), 2, "the store and this test hold it");
    }

    #[test]
    fn delete_removes_the_file_and_stays_in_the_folder() {
        let s = setup();
        write(s.root.parent().unwrap(), "outside.sql", "x");
        let saved = s.store.save(new_query(&s.folder, "Doomed", "SELECT 1")).unwrap();
        assert!(s.store.delete(&saved.id).unwrap());
        assert!(!s.root.join("Doomed.sql").exists() && names(&s.store).is_empty());
        assert!(!s.store.delete(&saved.id).unwrap(), "already gone");
        assert!(!s.store.delete(&shared::query_id(&s.folder.id, "../outside.sql")).unwrap());
        assert!(s.root.parent().unwrap().join("outside.sql").exists());
    }

    #[test]
    fn rescans_read_what_changed_on_disk() {
        let s = setup();
        write(&s.root, "a.sql", "SELECT 1");
        assert!(s.store.rescan());
        assert!(!s.store.rescan(), "nothing changed");
        write(&s.root, "a.sql", "SELECT 1 + 1");
        write(&s.root, "b.sql", "SELECT 2");
        assert!(s.store.rescan());
        let sql: Vec<String> = s.store.list("").into_iter().map(|query| query.sql).collect();
        assert_eq!(sql, ["SELECT 1 + 1", "SELECT 2"]);
        fs::remove_file(s.root.join("a.sql")).unwrap();
        assert!(s.store.rescan());
        assert_eq!(names(&s.store), ["b"]);
        fs::remove_dir_all(&s.root).unwrap();
        assert!(s.store.rescan());
        assert!(names(&s.store).is_empty(), "a folder that's gone lists nothing");
    }

    #[test]
    fn folders_are_linked_per_connection_and_kept() {
        let s = setup();
        let again = s.store.add(&s.root, "c2").unwrap();
        assert_eq!(again.id, s.folder.id, "the same folder isn't added twice");
        assert_eq!(s.store.add(&s.root, "c1/analytics").unwrap().connections, ["c1", "c2"]);
        write(&s.root, "a.sql", "SELECT 1");
        s.store.rescan();
        assert_eq!(s.store.list("c1/analytics").len(), 1, "every database of a linked connection shows it");
        s.store.set_linked(&s.folder.id, "c1", false).unwrap();
        let reopened = SharedFolderStore::open(&s.data).unwrap();
        assert_eq!(reopened.folders()[0].connections, ["c2"]);
        s.store.set_linked(&s.folder.id, "c3", true).unwrap();
        s.store.set_linked(&s.folder.id, "c2", false).unwrap();
        s.store.set_linked(&s.folder.id, "c3", false).unwrap();
        assert!(s.store.folders().is_empty() && s.store.list("").is_empty());
        assert!(s.root.join("a.sql").exists(), "forgetting a folder keeps its files");
        assert!(SharedFolderStore::open(&s.data).unwrap().folders().is_empty());
    }

    #[test]
    fn a_deleted_connection_is_unlinked_from_every_folder() {
        let s = setup();
        let other = s.root.parent().unwrap().join("other");
        fs::create_dir_all(&other).unwrap();
        s.store.add(&other, "c1/sales").unwrap();
        s.store.add(&other, "c2").unwrap();
        s.store.unlink_everywhere("c1").unwrap();
        let folders = SharedFolderStore::open(&s.data).unwrap().folders();
        assert_eq!(folders.len(), 1, "the folder only c1 had is forgotten");
        assert_eq!(folders[0].connections, ["c2"]);
    }

    // Where case doesn't matter, the new file joins the folder already there.
    #[test]
    fn a_new_file_takes_the_folders_spelling_on_disk() {
        let s = setup();
        fs::create_dir_all(s.root.join("reports")).unwrap();
        let saved = s.store.save(new_query(&s.folder, "Reports/Churn", "SELECT 1")).unwrap();
        s.store.rescan();
        let ids: Vec<String> = s.store.list("").into_iter().map(|query| query.id).collect();
        assert_eq!(ids, [saved.id]);
    }

    // A name `file_for` would spell differently keeps its file.
    #[test]
    fn an_unchanged_name_keeps_its_file() {
        let s = setup();
        write(&s.root, "Report.SQL", "SELECT 1");
        #[cfg(unix)]
        write(&s.root, "what?.sql", "SELECT 2");
        s.store.rescan();
        for query in s.store.list("") {
            let saved = s.store.save(SavedQuery { sql: format!("{} -- edited", query.sql), ..query.clone() }).unwrap();
            assert_eq!(saved.id, query.id, "{}", query.name);
        }
        let mut files: Vec<_> = fs::read_dir(&s.root).unwrap().map(|e| e.unwrap().file_name()).collect();
        files.sort();
        #[cfg(unix)]
        assert_eq!(files, ["Report.SQL", "what?.sql"]);
        #[cfg(not(unix))]
        assert_eq!(files, ["Report.SQL"]);
        assert_eq!(fs::read_to_string(s.root.join("Report.SQL")).unwrap(), "SELECT 1 -- edited");
    }

    #[cfg(unix)]
    #[test]
    fn links_are_followed_once() {
        use std::os::unix::fs::symlink;
        let s = setup();
        let common = s.root.parent().unwrap().join("common");
        write(&common, "x.sql", "SELECT 1");
        symlink(&common, s.root.join("shared")).unwrap();
        symlink(common.join("x.sql"), s.root.join("y.sql")).unwrap();
        symlink(&s.root, s.root.join("again")).unwrap();
        s.store.rescan();
        assert_eq!(names(&s.store), ["shared/x", "y"], "a link back up isn't walked again");
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_query_is_saved_where_it_points() {
        use std::os::unix::fs::symlink;
        let s = setup();
        let common = s.root.parent().unwrap().join("common");
        write(&common, "x.sql", "SELECT 1");
        symlink(common.join("x.sql"), s.root.join("y.sql")).unwrap();
        s.store.rescan();
        let query = s.store.list("").remove(0);
        s.store.save(SavedQuery { sql: "SELECT 2".into(), ..query }).unwrap();
        assert!(fs::symlink_metadata(s.root.join("y.sql")).unwrap().file_type().is_symlink());
        assert_eq!(fs::read_to_string(common.join("x.sql")).unwrap(), "SELECT 2");
        assert_eq!(fs::read_dir(&common).unwrap().count(), 1, "no temp file left");
        assert!(!s.store.rescan());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn names_that_arent_utf8_are_skipped() {
        use std::os::unix::ffi::OsStrExt;
        let s = setup();
        write(&s.root, "ok.sql", "SELECT 1");
        fs::write(s.root.join(std::ffi::OsStr::from_bytes(b"r\xe9sum\xe9.sql")), "SELECT 2").unwrap();
        s.store.rescan();
        assert_eq!(names(&s.store), ["ok"]);
    }

    #[test]
    fn a_save_before_the_first_scan_keeps_the_line_endings() {
        let s = setup();
        write(&s.root, "x.sql", "\u{feff}SELECT 1\r\nFROM t\r\n");
        let query = SavedQuery { id: shared::query_id(&s.folder.id, "x.sql"), name: "x".into(), ..Default::default() };
        s.store.save(SavedQuery { sql: "SELECT 2\nFROM t\n".into(), ..query }).unwrap();
        assert_eq!(fs::read(s.root.join("x.sql")).unwrap(), "\u{feff}SELECT 2\r\nFROM t\r\n".as_bytes());
    }

    #[test]
    fn a_newer_version_on_disk_is_never_overwritten() {
        let s = setup();
        write(&s.root, "a.sql", "SELECT 1");
        s.store.rescan();
        let query = s.store.list("").remove(0);
        write(&s.root, "a.sql", "SELECT 1 -- a teammate's edit");
        let error = s.store.save(SavedQuery { sql: "SELECT 2".into(), ..query.clone() }).unwrap_err();
        assert!(SharedFolderStore::changed_on_disk(&error), "{error}");
        assert!(SharedFolderStore::changed_on_disk(&s.store.ensure_current(&query.id).unwrap_err()));
        assert_eq!(fs::read_to_string(s.root.join("a.sql")).unwrap(), "SELECT 1 -- a teammate's edit");

        let renamed = s.store.save(SavedQuery { name: "b".into(), ..query }).unwrap();
        assert!(!s.root.join("a.sql").exists());
        assert_eq!(fs::read_to_string(s.root.join("b.sql")).unwrap(), "SELECT 1 -- a teammate's edit", "moved as is");
        assert_eq!(renamed.sql, "SELECT 1 -- a teammate's edit");
        s.store.ensure_current(&renamed.id).unwrap();
        s.store.save(SavedQuery { sql: "SELECT 3".into(), ..renamed }).unwrap();
        assert_eq!(fs::read_to_string(s.root.join("b.sql")).unwrap(), "SELECT 3");
    }

    #[test]
    fn saves_leave_no_temp_files_and_scans_sweep_old_ones() {
        let s = setup();
        let saved = s.store.save(new_query(&s.folder, "a", "SELECT 1")).unwrap();
        s.store.save(SavedQuery { sql: "SELECT 2".into(), ..saved }).unwrap();
        let listed = |root: &Path| {
            let mut files: Vec<_> = fs::read_dir(root).unwrap().map(|e| e.unwrap().file_name()).collect();
            files.sort();
            files
        };
        assert_eq!(listed(&s.root), ["a.sql"]);
        write(&s.root, ".a.sql.barsql-tmp-1", "left by a crash");
        write(&s.root, ".a.sql.barsql-tmp-2", "being written");
        let old = SystemTime::now() - STALE_TMP * 2;
        fs::File::options().write(true).open(s.root.join(".a.sql.barsql-tmp-1")).unwrap().set_modified(old).unwrap();
        s.store.rescan();
        assert_eq!(listed(&s.root), [".a.sql.barsql-tmp-2", "a.sql"], "only the old one goes");
        assert_eq!(names(&s.store), ["a"]);
    }
}
