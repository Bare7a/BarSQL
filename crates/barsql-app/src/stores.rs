use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};

use barsql_core::scope::{base_id, same_connection};
use barsql_core::{HistoryEntry, QueryError, SavedQuery, SharedFolder};
use barsql_storage::{EditorSession, HISTORY_LIMIT, HistoryStore, SetAside, SharedFolderStore};

use crate::BarApp;
use crate::events::{AppEvent, Unsaved};

pub(crate) fn storage_error(err: std::io::Error) -> QueryError {
    QueryError::message(err.to_string())
}

fn saved_query_error(err: std::io::Error) -> QueryError {
    match SharedFolderStore::changed_on_disk(&err) {
        true => QueryError::message(BarApp::FILE_CHANGED_ON_DISK),
        false => storage_error(err),
    }
}

// Bytes of a statement history keeps, as its file is rewritten whole on every run.
pub(crate) const HISTORY_SQL_MAX: usize = 64 * 1024;

pub(crate) fn history_entry(
    connection_id: &str,
    sql: &str,
    duration_ms: i64,
    error: Option<&QueryError>,
) -> HistoryEntry {
    let sql = &sql[..sql.floor_char_boundary(HISTORY_SQL_MAX)];
    HistoryEntry {
        connection_id: connection_id.to_string(),
        sql: mask_secrets(sql).into_owned(),
        duration_ms,
        success: error.is_none(),
        error: error.map(|e| e.message.clone()).unwrap_or_default(),
        ..Default::default()
    }
}

// Per data folder; holding `writing` keeps an older session from landing after a newer one.
#[derive(Default)]
struct SessionWrite {
    latest: Mutex<Option<EditorSession>>,
    writing: Mutex<()>,
}

// Runs' history waiting for its write, oldest first; entries stay listed here until they're in the store.
#[derive(Default)]
struct HistoryWrite {
    pending: Mutex<Vec<HistoryEntry>>,
    writing: Mutex<()>,
}

// Settings waiting for set_setting_soon's write, newest value per key.
#[derive(Default)]
struct SettingsWrite {
    pending: Mutex<BTreeMap<String, String>>,
    writing: Mutex<()>,
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

// A run keeps only what the store would, so a 100,000-statement script holds at most twice that.
pub(crate) fn push_history(history: &mut Vec<HistoryEntry>, entry: HistoryEntry) {
    if history.len() == 2 * HISTORY_LIMIT {
        history.drain(..HISTORY_LIMIT);
    }
    history.push(entry);
}

// Replaces the literal after PASSWORD, SECRET or IDENTIFIED ... BY with '***'.
pub(crate) fn mask_secrets(sql: &str) -> Cow<'_, str> {
    let bytes = sql.as_bytes();
    let (mut out, mut copied) = (String::new(), 0);
    let (mut last, mut identified, mut i) = ("", false, 0);
    while i < bytes.len() {
        match bytes[i] {
            b'-' if bytes.get(i + 1) == Some(&b'-') => {
                i = sql[i..].find('\n').map_or(bytes.len(), |end| i + end);
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i = sql[i + 2..].find("*/").map_or(bytes.len(), |end| i + end + 4);
            }
            quote @ (b'\'' | b'"' | b'`') => {
                let end = literal_end(bytes, i, quote);
                let secret = quote != b'`'
                    && (["PASSWORD", "OLD_PASSWORD", "SECRET"].iter().any(|k| last.eq_ignore_ascii_case(k))
                        || identified && last.eq_ignore_ascii_case("BY"));
                if secret {
                    out.push_str(&sql[copied..i]);
                    out.extend([quote as char, '*', '*', '*', quote as char]);
                    copied = end;
                }
                (last, i) = ("", end);
            }
            b';' => (last, identified, i) = ("", false, i + 1),
            c if c.is_ascii_whitespace() || c == b'=' || c == b'(' => i += 1,
            c if c == b'_' || c.is_ascii_alphanumeric() || c >= 0x80 => {
                let start = i;
                while i < bytes.len() && (bytes[i] == b'_' || bytes[i].is_ascii_alphanumeric() || bytes[i] >= 0x80) {
                    i += 1;
                }
                let word = &sql[start..i];
                // A string prefix like N'...' keeps the keyword before it.
                let prefix = i - start == 1 && matches!(bytes.get(i), Some(b'\'')) && "nNeEbBxX".contains(word);
                if !prefix {
                    last = word;
                    identified |= word.eq_ignore_ascii_case("IDENTIFIED");
                }
            }
            _ => (last, i) = ("", i + 1),
        }
    }
    match copied {
        0 => Cow::Borrowed(sql),
        _ => {
            out.push_str(&sql[copied..]);
            Cow::Owned(out)
        }
    }
}

// Past the closing quote; doubled quotes and backslashes escape. An unclosed literal runs to the end.
fn literal_end(bytes: &[u8], start: usize, quote: u8) -> usize {
    let mut i = start + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if quote != b'`' => i += 2,
            c if c == quote && bytes.get(i + 1) == Some(&quote) => i += 2,
            c if c == quote => return i + 1,
            _ => i += 1,
        }
    }
    bytes.len()
}

impl BarApp {
    // Pending entries are read first, so one written meanwhile shows once.
    pub fn query_history(&self, connection_id: &str, limit: usize) -> Vec<HistoryEntry> {
        let limit = if limit == 0 { 100 } else { limit };
        let mut listed: Vec<HistoryEntry> = locked(&self.history_write().pending)
            .iter()
            .rev()
            .filter(|e| connection_id.is_empty() || same_connection(&e.connection_id, connection_id))
            .take(limit)
            .cloned()
            .collect();
        let stored = self.inner.stores.history.list(connection_id, limit);
        listed.retain(|e| !stored.iter().any(|s| s.id == e.id));
        listed.extend(stored);
        listed.truncate(limit);
        listed
    }

    pub fn last_runs(&self) -> Vec<(String, String)> {
        let mut last: Vec<(String, String)> = Vec::new();
        for entry in locked(&self.history_write().pending).iter().rev() {
            let id = base_id(&entry.connection_id);
            if !last.iter().any(|(seen, _)| seen == id) {
                last.push((id.to_string(), entry.executed_at.clone()));
            }
        }
        for (id, at) in self.inner.stores.history.last_runs() {
            if !last.iter().any(|(seen, _)| *seen == id) {
                last.push((id, at));
            }
        }
        last
    }

    pub(crate) fn record_history(&self, connection_id: &str, sql: &str, duration_ms: i64, error: Option<&QueryError>) {
        self.record_history_all(vec![history_entry(connection_id, sql, duration_ms, error)]);
    }

    // Written on a blocking thread, so a run's Done doesn't wait for the file.
    pub(crate) fn record_history_all(&self, entries: Vec<HistoryEntry>) {
        // Else report() would mark a failing store as saved. MCP mode saves none, as it would overwrite the app's.
        if entries.is_empty() || self.inner.mcp {
            return;
        }
        locked(&self.history_write().pending).extend(entries.into_iter().map(HistoryStore::stamped));
        let app = self.clone();
        self.inner.runtime.spawn_blocking(move || app.flush_history());
    }

    // Returns once every recorded run is on disk; the quit path's flushes call it.
    pub fn flush_history(&self) -> Result<(), QueryError> {
        if self.inner.mcp {
            return Ok(());
        }
        let slot = self.history_write();
        let _writing = locked(&slot.writing);
        let batch = locked(&slot.pending).clone();
        if batch.is_empty() {
            return Ok(());
        }
        let written = batch.len();
        let added = self.inner.stores.history.add_all(batch);
        locked(&slot.pending).drain(..written);
        self.report(Unsaved::History, added).map(drop)
    }

    fn history_write(&self) -> Arc<HistoryWrite> {
        static WRITES: LazyLock<Mutex<HashMap<PathBuf, Arc<HistoryWrite>>>> = LazyLock::new(Default::default);
        locked(&WRITES).entry(self.inner.data_dir.clone()).or_default().clone()
    }

    // Sends NotSaved for the first failure of a run, so a long script on a full disk sends one event.
    fn report<T>(&self, what: Unsaved, result: std::io::Result<T>) -> Result<T, QueryError> {
        let failing = self.inner.unsaved[what as usize].swap(result.is_err(), Ordering::Relaxed);
        if let Err(err) = &result
            && !failing
        {
            self.emit(AppEvent::NotSaved { what, error: err.to_string() });
        }
        result.map_err(storage_error)
    }

    // These three write pending runs first, so they act on what's listed.
    pub fn clear_query_history(&self, connection_id: &str) -> Result<(), QueryError> {
        let _ = self.flush_history();
        self.inner.stores.history.clear(connection_id).map_err(storage_error)
    }

    pub fn delete_query_history_entry(&self, id: &str) -> Result<bool, QueryError> {
        let _ = self.flush_history();
        self.inner.stores.history.delete(id).map_err(storage_error)
    }

    pub fn restore_query_history_entry(&self, entry: HistoryEntry) -> Result<(), QueryError> {
        let _ = self.flush_history();
        self.inner.stores.history.restore(entry).map_err(storage_error)
    }

    // Library queries, then those of the connection's shared folders.
    pub fn list_saved_queries(&self, connection_id: &str) -> Vec<SavedQuery> {
        let mut queries = self.inner.stores.saved_queries.list(connection_id);
        queries.extend(self.inner.stores.shared_folders.list(connection_id));
        queries
    }

    // The message of a shared query's save refused because its file changed on disk.
    pub const FILE_CHANGED_ON_DISK: &'static str = "The file changed on disk since BarSQL last read it.";

    // Shared queries go to their folder's file.
    pub fn save_saved_query(&self, query: SavedQuery) -> Result<SavedQuery, QueryError> {
        let shared = &self.inner.stores.shared_folders;
        match !query.folder_id.is_empty() || shared.owns(&query.id) {
            true => shared.save(query),
            false => self.inner.stores.saved_queries.save(query),
        }
        .map_err(saved_query_error)
    }

    pub fn delete_saved_query(&self, id: &str) -> Result<bool, QueryError> {
        let shared = &self.inner.stores.shared_folders;
        match shared.owns(id) {
            true => shared.delete(id),
            false => self.inner.stores.saved_queries.delete(id),
        }
        .map_err(storage_error)
    }

    // An empty `folder_id` is the library. A failed delete takes the copy back.
    pub fn move_saved_query(
        &self,
        query: SavedQuery,
        folder_id: &str,
        connection_id: &str,
    ) -> Result<SavedQuery, QueryError> {
        self.inner.stores.shared_folders.ensure_current(&query.id).map_err(saved_query_error)?;
        let connection_id = if folder_id.is_empty() { connection_id } else { "" };
        let copy = SavedQuery {
            id: String::new(),
            connection_id: connection_id.to_string(),
            created_at: String::new(),
            folder_id: folder_id.to_string(),
            ..query.clone()
        };
        let moved = self.save_saved_query(copy)?;
        if let Err(error) = self.delete_saved_query(&query.id) {
            let _ = self.delete_saved_query(&moved.id);
            return Err(error);
        }
        Ok(moved)
    }

    pub fn shared_folders(&self) -> Vec<SharedFolder> {
        self.inner.stores.shared_folders.folders()
    }

    pub fn add_shared_folder(&self, path: &Path, connection_id: &str) -> Result<SharedFolder, QueryError> {
        let path = dunce::canonicalize(path).map_err(storage_error)?;
        if !path.is_dir() {
            return Err(QueryError::message(format!("{} isn't a folder", path.display())));
        }
        self.inner.stores.shared_folders.add(&path, connection_id).map_err(storage_error)
    }

    pub fn link_shared_folder(&self, folder_id: &str, connection_id: &str, linked: bool) -> Result<(), QueryError> {
        self.inner.stores.shared_folders.set_linked(folder_id, connection_id, linked).map_err(storage_error)
    }

    // True when a shared folder's queries changed.
    pub fn rescan_shared_folders(&self) -> bool {
        self.inner.stores.shared_folders.rescan()
    }

    pub fn editor_session(&self) -> EditorSession {
        self.inner.stores.session.get()
    }

    // Drops a pending save_editor_session_soon, which is older.
    pub fn save_editor_session(&self, session: EditorSession) -> Result<(), QueryError> {
        let slot = self.session_write();
        let _writing = locked(&slot.writing);
        locked(&slot.latest).take();
        self.report(Unsaved::Session, self.inner.stores.session.save(session))
    }

    // Serializes and writes on a blocking thread; saves made meanwhile collapse into the newest.
    pub fn save_editor_session_soon(&self, session: EditorSession) {
        *locked(&self.session_write().latest) = Some(session);
        let app = self.clone();
        self.inner.runtime.spawn_blocking(move || app.flush_editor_session());
    }

    // Returns once the newest save_editor_session_soon and every recorded run are on disk. Call before quitting.
    pub fn flush_editor_session(&self) -> Result<(), QueryError> {
        let _ = self.flush_history();
        let slot = self.session_write();
        let _writing = locked(&slot.writing);
        let Some(session) = locked(&slot.latest).take() else {
            return Ok(());
        };
        self.report(Unsaved::Session, self.inner.stores.session.save(session))
    }

    fn session_write(&self) -> Arc<SessionWrite> {
        static WRITES: LazyLock<Mutex<HashMap<PathBuf, Arc<SessionWrite>>>> = LazyLock::new(Default::default);
        locked(&WRITES).entry(self.inner.data_dir.clone()).or_default().clone()
    }

    pub fn settings(&self) -> BTreeMap<String, String> {
        let mut all = self.inner.stores.settings.all();
        all.extend(locked(&self.settings_write().pending).clone());
        all
    }

    // One value, without copying the others.
    pub fn setting(&self, key: &str) -> Option<String> {
        let pending = locked(&self.settings_write().pending).get(key).cloned();
        pending.or_else(|| self.inner.stores.settings.get(key))
    }

    // Reads see the value at once; the write runs on a blocking thread, and changes made meanwhile collapse.
    pub fn set_setting_soon(&self, key: &str, value: String) {
        locked(&self.settings_write().pending).insert(key.to_string(), value);
        let app = self.clone();
        self.inner.runtime.spawn_blocking(move || app.flush_settings());
    }

    // Returns once every set_setting_soon and every recorded run are on disk. Call before quitting.
    pub fn flush_settings(&self) -> Result<(), QueryError> {
        let _ = self.flush_history();
        let slot = self.settings_write();
        let _writing = locked(&slot.writing);
        let pending = locked(&slot.pending).clone();
        let mut result = Ok(());
        for (key, value) in &pending {
            result = result.and(self.report(Unsaved::Settings, self.inner.stores.settings.set(key, value)));
            let mut now = locked(&slot.pending);
            if now.get(key) == Some(value) {
                now.remove(key);
            }
        }
        result
    }

    fn settings_write(&self) -> Arc<SettingsWrite> {
        static WRITES: LazyLock<Mutex<HashMap<PathBuf, Arc<SettingsWrite>>>> = LazyLock::new(Default::default);
        locked(&WRITES).entry(self.inner.data_dir.clone()).or_default().clone()
    }

    // Store files of this data folder that didn't parse at open and were set aside, oldest first.
    pub fn set_aside_files(&self) -> Vec<SetAside> {
        let mut files = barsql_storage::set_aside_files();
        files.retain(|aside| aside.file.starts_with(&self.inner.data_dir));
        files
    }

    pub fn dismiss_set_aside(&self, file: &Path) {
        barsql_storage::dismiss_set_aside(file);
    }

    // Keys like "barsql-theme" are opaque here.
    // Both drop an older pending set_setting_soon of the key.
    pub fn set_setting(&self, key: &str, value: &str) -> Result<(), QueryError> {
        let slot = self.settings_write();
        let _writing = locked(&slot.writing);
        locked(&slot.pending).remove(key);
        self.report(Unsaved::Settings, self.inner.stores.settings.set(key, value))
    }

    pub fn delete_setting(&self, key: &str) -> Result<(), QueryError> {
        let slot = self.settings_write();
        let _writing = locked(&slot.writing);
        locked(&slot.pending).remove(key);
        self.inner.stores.settings.delete(key).map_err(storage_error)
    }
}

#[cfg(test)]
mod tests {
    use barsql_core::SavedQuery;
    use barsql_storage::{EditorSession, HISTORY_LIMIT};

    use crate::BarApp;

    #[tokio::test]
    async fn queries_move_between_the_library_and_a_shared_folder() {
        let dir = tempfile::tempdir().unwrap();
        let app = BarApp::open(&dir.path().join("data"), tokio::runtime::Handle::current()).unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        assert!(app.add_shared_folder(&dir.path().join("data").join("settings.json"), "c1").is_err(), "a file");
        let folder = app.add_shared_folder(&repo, "c1").unwrap();
        let mine =
            app.save_saved_query(SavedQuery { name: "Mine".into(), sql: "SELECT 1".into(), ..Default::default() });
        let mine = mine.unwrap();
        let shared = app.move_saved_query(mine, &folder.id, "c1").unwrap();
        assert!(repo.join("Mine.sql").is_file() && shared.folder_id == folder.id);
        let ids: Vec<String> = app.list_saved_queries("c1").into_iter().map(|query| query.id).collect();
        assert_eq!(ids, std::slice::from_ref(&shared.id), "the library's copy is gone");
        assert!(app.list_saved_queries("c2").is_empty(), "c2 doesn't show the folder");
        let back = app.move_saved_query(shared.clone(), "", "c1").unwrap();
        assert!(!repo.join("Mine.sql").exists() && back.folder_id.is_empty() && back.connection_id == "c1");
        assert!(!app.delete_saved_query(&shared.id).unwrap(), "routed to the folder, where it's gone");
        assert!(app.delete_saved_query(&back.id).unwrap());
        assert!(app.list_saved_queries("").is_empty());
    }

    #[tokio::test]
    async fn a_move_whose_original_cant_be_deleted_leaves_no_copy() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let app = BarApp::open(&data, tokio::runtime::Handle::current()).unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let folder = app.add_shared_folder(&repo, "c1").unwrap();
        let mine = app.save_saved_query(SavedQuery { name: "Mine".into(), ..Default::default() }).unwrap();
        // The library's file becomes a folder, so its next write fails.
        std::fs::remove_file(data.join("saved_queries.json")).unwrap();
        std::fs::create_dir(data.join("saved_queries.json")).unwrap();
        assert!(app.move_saved_query(mine.clone(), &folder.id, "c1").is_err());
        assert!(!repo.join("Mine.sql").exists(), "the copy is rolled back");
        let ids: Vec<String> = app.list_saved_queries("").into_iter().map(|query| query.id).collect();
        assert_eq!(ids, [mine.id]);
    }

    #[test]
    fn secrets_are_masked_before_history_keeps_them() {
        let cases = [
            ("ALTER ROLE bob WITH PASSWORD 'hunter2'", "ALTER ROLE bob WITH PASSWORD '***'"),
            ("CREATE USER 'a'@'%' IDENTIFIED BY 'p''w\\'d';", "CREATE USER 'a'@'%' IDENTIFIED BY '***';"),
            (
                "ALTER USER u IDENTIFIED WITH sha256_password BY \"x\"",
                "ALTER USER u IDENTIFIED WITH sha256_password BY \"***\"",
            ),
            ("CREATE LOGIN l WITH PASSWORD = N'Secret1'", "CREATE LOGIN l WITH PASSWORD = N'***'"),
            ("SET PASSWORD = PASSWORD('x') -- 'note'", "SET PASSWORD = PASSWORD('***') -- 'note'"),
            ("OPTIONS (user 'me', password 'pw')", "OPTIONS (user 'me', password '***')"),
            ("ALTER ROLE r PASSWORD 'unclosed", "ALTER ROLE r PASSWORD '***'"),
        ];
        for (sql, masked) in cases {
            assert_eq!(super::mask_secrets(sql), masked);
        }
        for kept in [
            "SELECT 'password' AS password, 'x'",
            "LOAD DATA INFILE 'f' FIELDS TERMINATED BY ','",
            "/* PASSWORD 'a' */ SELECT 1",
        ] {
            assert!(matches!(super::mask_secrets(kept), std::borrow::Cow::Borrowed(_)), "{kept}");
        }
    }

    #[test]
    fn history_entries_are_capped() {
        let sql = format!("INSERT INTO t VALUES ('{}')", "é".repeat(super::HISTORY_SQL_MAX));
        let entry = super::history_entry("c1", &sql, 0, None);
        assert!(entry.sql.len() <= super::HISTORY_SQL_MAX && sql.starts_with(&entry.sql));
    }

    #[test]
    fn a_long_run_keeps_a_bounded_history() {
        let mut history = Vec::new();
        let mut most = 0;
        for i in 0..5 * HISTORY_LIMIT + 7 {
            let entry = barsql_core::HistoryEntry { sql: i.to_string(), ..Default::default() };
            super::push_history(&mut history, entry);
            most = most.max(history.len());
        }
        assert!(most <= 2 * HISTORY_LIMIT);
        let tail: Vec<String> = (4 * HISTORY_LIMIT + 7..5 * HISTORY_LIMIT + 7).map(|i| i.to_string()).collect();
        assert!(history.iter().map(|entry| &entry.sql).rev().take(HISTORY_LIMIT).rev().eq(tail.iter()));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn history_is_written_behind_the_run_and_listed_meanwhile() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let app = BarApp::open(&data, tokio::runtime::Handle::current()).unwrap();
        app.record_history("c1", "SELECT 1", 0, None);
        app.flush_history().unwrap();
        let slot = app.history_write();
        let writing = super::locked(&slot.writing);
        app.record_history("c1/sales", "SELECT 2", 0, None);
        app.record_history("c2", "SELECT 3", 0, None);
        let on_disk = || std::fs::read_to_string(data.join("query_history.json")).unwrap();
        assert!(!on_disk().contains("SELECT 2"), "the caller didn't write");
        let sql = |id: &str| app.query_history(id, 0).into_iter().map(|e| e.sql).collect::<Vec<_>>();
        assert_eq!(sql("c1"), ["SELECT 2", "SELECT 1"]);
        assert_eq!(sql(""), ["SELECT 3", "SELECT 2", "SELECT 1"]);
        assert_eq!(app.query_history("", 2).len(), 2);
        let ids: Vec<String> = app.last_runs().into_iter().map(|(id, _)| id).collect();
        assert_eq!(ids, ["c2", "c1"]);
        drop(writing);
        app.flush_editor_session().unwrap();
        assert!(on_disk().contains("SELECT 3"), "the quit path's flush wrote it");
        assert_eq!(sql(""), ["SELECT 3", "SELECT 2", "SELECT 1"], "listed once");
        let reopened = BarApp::open(&data, tokio::runtime::Handle::current()).unwrap();
        assert_eq!(reopened.query_history("", 0).len(), 3);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn session_saves_soon_collapse_off_the_caller_thread() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let app = BarApp::open(&data, tokio::runtime::Handle::current()).unwrap();
        let session = |active: &str| EditorSession { active_tab: active.into(), ..Default::default() };
        let slot = app.session_write();
        let writing = super::locked(&slot.writing);
        for active in ["a", "b", "c"] {
            app.save_editor_session_soon(session(active));
        }
        assert!(!data.join("editor_session.json").exists(), "the caller didn't write");
        drop(writing);
        app.flush_editor_session().unwrap();
        let reopened = || BarApp::open(&data, tokio::runtime::Handle::current()).unwrap().editor_session();
        assert_eq!(reopened().active_tab, "c");
        app.save_editor_session_soon(session("old"));
        app.save_editor_session(session("new")).unwrap();
        app.flush_editor_session().unwrap();
        assert_eq!(reopened().active_tab, "new", "a pending save never lands after a newer one");
        assert_eq!(app.setting("missing"), None);
        app.set_setting("k", "v").unwrap();
        assert_eq!(app.setting("k").as_deref(), Some("v"));
    }

    #[tokio::test]
    async fn settings_saved_soon_read_back_at_once_and_write_off_the_caller_thread() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let app = BarApp::open(&data, tokio::runtime::Handle::current()).unwrap();
        let on_disk = |key: &str| {
            let raw = std::fs::read_to_string(data.join("settings.json")).unwrap_or_default();
            let all: std::collections::BTreeMap<String, String> = serde_json::from_str(&raw).unwrap_or_default();
            all.get(key).cloned()
        };
        let slot = app.settings_write();
        let writing = super::locked(&slot.writing);
        for value in ["a", "b", "c"] {
            app.set_setting_soon("k", value.into());
        }
        assert_eq!(app.setting("k").as_deref(), Some("c"));
        assert_eq!(app.settings().get("k").map(String::as_str), Some("c"));
        assert_eq!(on_disk("k"), None, "the caller didn't write");
        drop(writing);
        app.flush_settings().unwrap();
        assert_eq!(on_disk("k").as_deref(), Some("c"));
        app.set_setting_soon("k", "old".into());
        app.set_setting("k", "new").unwrap();
        app.flush_settings().unwrap();
        assert_eq!(on_disk("k").as_deref(), Some("new"), "a pending save never lands after a newer one");
    }

    #[tokio::test]
    async fn store_files_set_aside_at_open_are_reported() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("settings.json"), "{ not json").unwrap();
        let app = BarApp::open(&data, tokio::runtime::Handle::current()).unwrap();
        let aside = app.set_aside_files();
        assert_eq!(aside.len(), 1, "only this folder's");
        assert_eq!(aside[0].file, data.join("settings.json"));
        assert!(aside[0].copy.as_ref().is_some_and(|copy| copy.is_file()));
        app.dismiss_set_aside(&aside[0].file);
        assert!(app.set_aside_files().is_empty());
    }

    #[tokio::test]
    async fn deleting_a_connection_unlinks_its_shared_folders() {
        let dir = tempfile::tempdir().unwrap();
        let app = BarApp::open(&dir.path().join("data"), tokio::runtime::Handle::current()).unwrap();
        let cfg = barsql_core::ConnectionConfig {
            name: "shop".into(),
            driver: barsql_core::DriverType::Sqlite,
            file_path: dir.path().join("shop.db").display().to_string(),
            ..Default::default()
        };
        let saved = app.save_connection(cfg).await.unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        app.add_shared_folder(&repo, &saved.id).unwrap();
        assert!(app.delete_connection(&saved.id).await.unwrap());
        assert!(app.shared_folders().is_empty());
    }
}
