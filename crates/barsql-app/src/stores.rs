use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::Ordering;

use barsql_core::{HistoryEntry, QueryError, SavedQuery, SharedFolder};
use barsql_storage::EditorSession;

use crate::BarApp;
use crate::events::{AppEvent, Unsaved};

pub(crate) fn storage_error(err: std::io::Error) -> QueryError {
    QueryError::message(err.to_string())
}

pub(crate) fn history_entry(
    connection_id: &str,
    sql: &str,
    duration_ms: i64,
    error: Option<&QueryError>,
) -> HistoryEntry {
    HistoryEntry {
        connection_id: connection_id.to_string(),
        sql: sql.to_string(),
        duration_ms,
        success: error.is_none(),
        error: error.map(|e| e.message.clone()).unwrap_or_default(),
        ..Default::default()
    }
}

impl BarApp {
    pub fn query_history(&self, connection_id: &str, limit: usize) -> Vec<HistoryEntry> {
        self.inner.stores.history.list(connection_id, limit)
    }

    pub fn last_runs(&self) -> Vec<(String, String)> {
        self.inner.stores.history.last_runs()
    }

    pub(crate) fn record_history(&self, connection_id: &str, sql: &str, duration_ms: i64, error: Option<&QueryError>) {
        self.record_history_all(vec![history_entry(connection_id, sql, duration_ms, error)]);
    }

    pub(crate) fn record_history_all(&self, entries: Vec<HistoryEntry>) {
        // Else report() would mark a failing store as saved. MCP mode saves none, as it would overwrite the app's.
        if entries.is_empty() || self.inner.mcp {
            return;
        }
        let added = self.inner.stores.history.add_all(entries);
        let _ = self.report(Unsaved::History, added);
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

    pub fn clear_query_history(&self, connection_id: &str) -> Result<(), QueryError> {
        self.inner.stores.history.clear(connection_id).map_err(storage_error)
    }

    pub fn delete_query_history_entry(&self, id: &str) -> Result<bool, QueryError> {
        self.inner.stores.history.delete(id).map_err(storage_error)
    }

    pub fn restore_query_history_entry(&self, entry: HistoryEntry) -> Result<(), QueryError> {
        self.inner.stores.history.restore(entry).map_err(storage_error)
    }

    // Library queries, then those of the connection's shared folders.
    pub fn list_saved_queries(&self, connection_id: &str) -> Vec<SavedQuery> {
        let mut queries = self.inner.stores.saved_queries.list(connection_id);
        queries.extend(self.inner.stores.shared_folders.list(connection_id));
        queries
    }

    // Shared queries go to their folder's file.
    pub fn save_saved_query(&self, query: SavedQuery) -> Result<SavedQuery, QueryError> {
        let shared = &self.inner.stores.shared_folders;
        match !query.folder_id.is_empty() || shared.owns(&query.id) {
            true => shared.save(query),
            false => self.inner.stores.saved_queries.save(query),
        }
        .map_err(storage_error)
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

    pub fn save_editor_session(&self, session: EditorSession) -> Result<(), QueryError> {
        self.report(Unsaved::Session, self.inner.stores.session.save(session))
    }

    pub fn settings(&self) -> BTreeMap<String, String> {
        self.inner.stores.settings.all()
    }

    // Keys like "barsql-theme" are opaque here.
    pub fn set_setting(&self, key: &str, value: &str) -> Result<(), QueryError> {
        self.report(Unsaved::Settings, self.inner.stores.settings.set(key, value))
    }

    pub fn delete_setting(&self, key: &str) -> Result<(), QueryError> {
        self.inner.stores.settings.delete(key).map_err(storage_error)
    }
}

#[cfg(test)]
mod tests {
    use barsql_core::SavedQuery;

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
        let shared = app.move_saved_query(mine.clone(), &folder.id, "c1").unwrap();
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
}
