mod connections;
mod history;
mod json_file;
mod saved_queries;
mod session;
mod settings;
mod shared_folders;

use std::io;
use std::path::Path;

pub use connections::{ConnectionFolder, ConnectionStore, ConnectionsFile, DEFAULT_COLOR, load_connections};
pub use history::{HISTORY_LIMIT, HistoryStore};
pub(crate) use json_file::JsonStore;
pub use json_file::{SetAside, dismiss_set_aside, load_json_file, save_json_file, set_aside_files, write_file_atomic};
pub use saved_queries::SavedQueriesStore;
pub use session::{
    BuilderRef, DiagramRef, EditorSession, EditorTab, SessionStore, StructureRef, TablePlace, TableViewRef,
};
pub use settings::SettingsStore;
pub use shared_folders::{MAX_FILE_BYTES, SharedFolderStore};

pub struct Stores {
    pub connections: ConnectionStore,
    pub history: HistoryStore,
    pub saved_queries: SavedQueriesStore,
    pub session: SessionStore,
    pub settings: SettingsStore,
    pub shared_folders: SharedFolderStore,
}

impl Stores {
    pub fn open(data_dir: &Path) -> io::Result<Self> {
        Ok(Self {
            connections: ConnectionStore::open(data_dir)?,
            history: HistoryStore::open(data_dir)?,
            saved_queries: SavedQueriesStore::open(data_dir)?,
            session: SessionStore::open(data_dir)?,
            settings: SettingsStore::open(data_dir)?,
            shared_folders: SharedFolderStore::open(data_dir)?,
        })
    }
}

// A directory where the store's file goes, so every write fails at the rename, even for root.
#[cfg(test)]
pub(crate) fn block_writes(data_dir: &Path, file: &str) {
    let path = data_dir.join(file);
    let _ = std::fs::remove_file(&path);
    std::fs::create_dir(&path).unwrap();
}
