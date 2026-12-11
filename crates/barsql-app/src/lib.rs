#![allow(clippy::result_large_err)]

mod backup;
mod boxed;
mod connections;
mod edits;
mod events;
mod files;
mod import;
mod info;
mod jobs;
pub mod mcp;
mod runs;
mod stores;
mod structure;
mod tabs;
pub mod update;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use barsql_core::{ConnectionConfig, QueryError, scope};
use barsql_db::Engine;
use barsql_storage::Stores;

pub use backup::{BackupOutcome, BackupRequest};
pub use barsql_db::tls::install_default_provider;
pub use barsql_io::{CsvOptions, FileFormat, ImportPreview, JsonShape, detect_format};
pub use barsql_storage::{
    BuilderRef, ConnectionFolder, DiagramRef, EditorSession, EditorTab, HISTORY_LIMIT, SetAside, StructureRef,
    TablePlace, TableViewRef,
};
pub use edits::{
    ApplyError, ResultEdits, ResultTable, TableEdits, TableEditsApplied, traced_beside_run, traced_select,
};
pub use events::{
    AppEvent, ImportDone, ImportEvent, ImportHandle, ImportProgress, RunEvent, RunHandle, RunResult, Unsaved,
};
pub use files::{find_sqlite_arg, is_sqlite_file, path_from_file_url, sqlite_file_payload};
pub use import::{ImportResult, SqlImportRequest, TableFormat, TableImportRequest};
pub use info::{AppInfo, PathDefaults, app_info, path_defaults};
pub use runs::BufferedResult;
pub(crate) use runs::ChangeOutcome;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

// Pool key suffix of the writable engine MCP changes run on.
pub(crate) const CHANGE_ENGINE: &str = "\0change";

// Stack for the runtime's workers. A debug build gives every future a match arm makes a stack slot of its own, and
// the engine dispatch makes one per engine, so deep calls can outgrow tokio's default 2 MiB.
pub const WORKER_STACK: usize = 8 << 20;

// Kept free of GPUI. Methods run on the tokio runtime and streaming ones return a handle with a channel.
#[derive(Clone)]
pub struct BarApp {
    inner: Arc<Inner>,
}

struct Inner {
    data_dir: PathBuf,
    stores: Stores,
    runtime: tokio::runtime::Handle,
    engines: Mutex<HashMap<String, PooledEngine>>,
    connect_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    tabs: tabs::Tabs,
    jobs: jobs::Jobs,
    events: (async_channel::Sender<AppEvent>, async_channel::Receiver<AppEvent>),
    listened: AtomicBool,
    pending_file: Mutex<Option<String>>,
    // Per Unsaved store, set while its writes fail, so a run of failures is reported once.
    unsaved: [AtomicBool; 3],
    mcp: bool,
}

#[derive(Clone)]
struct PooledEngine {
    engine: Engine,
    fingerprint: String,
    last_used: Instant,
}

impl BarApp {
    pub fn open(data_dir: &Path, runtime: tokio::runtime::Handle) -> std::io::Result<Self> {
        Self::open_as(data_dir, runtime, false)
    }

    // For `BarSQL --mcp`: shared connections only, read-only, and no saving, as the app may use the same folder.
    pub(crate) fn open_for_mcp(data_dir: &Path, runtime: tokio::runtime::Handle) -> std::io::Result<Self> {
        Self::open_as(data_dir, runtime, true)
    }

    fn open_as(data_dir: &Path, runtime: tokio::runtime::Handle, mcp: bool) -> std::io::Result<Self> {
        install_default_provider();
        let app = Self {
            inner: Arc::new(Inner {
                data_dir: data_dir.to_path_buf(),
                stores: Stores::open(data_dir)?,
                runtime,
                engines: Mutex::new(HashMap::new()),
                connect_locks: Mutex::new(HashMap::new()),
                tabs: tabs::Tabs::default(),
                jobs: jobs::Jobs::default(),
                events: async_channel::unbounded(),
                listened: AtomicBool::new(false),
                pending_file: Mutex::new(None),
                unsaved: Default::default(),
                mcp,
            }),
        };
        app.spawn_idle_sweep();
        Ok(app)
    }

    // Holds only a weak reference, so it ends with the app.
    fn spawn_idle_sweep(&self) {
        let inner = Arc::downgrade(&self.inner);
        self.inner.runtime.spawn(async move {
            let mut tick = tokio::time::interval(tabs::TAB_SWEEP_INTERVAL);
            tick.tick().await;
            loop {
                tick.tick().await;
                let Some(inner) = inner.upgrade() else { return };
                let app = BarApp { inner };
                app.release_idle_tabs(tabs::TAB_IDLE_TIMEOUT);
                app.close_idle_databases(tabs::TAB_IDLE_TIMEOUT).await;
            }
        });
    }

    pub fn runtime(&self) -> &tokio::runtime::Handle {
        &self.inner.runtime
    }

    pub fn data_dir(&self) -> &Path {
        &self.inner.data_dir
    }

    pub fn events(&self) -> async_channel::Receiver<AppEvent> {
        self.inner.listened.store(true, Ordering::Relaxed);
        self.inner.events.1.clone()
    }

    pub(crate) fn emit(&self, event: AppEvent) {
        let _ = self.inner.events.0.try_send(event);
    }

    // Queued until something first listens; false once every listener is gone (Inner holds a receiver of its own).
    pub(crate) fn deliver(&self, event: AppEvent) -> bool {
        let sender = &self.inner.events.0;
        let listening = !self.inner.listened.load(Ordering::Relaxed) || sender.receiver_count() > 1;
        listening && sender.try_send(event).is_ok()
    }

    // Every connect and run goes through here, so MCP mode's limits can't be bypassed. An assistant reaches another
    // database only where the connection lists them all.
    pub(crate) fn config(&self, connection_id: &str) -> Result<ConnectionConfig, QueryError> {
        let connections = &self.inner.stores.connections;
        let cfg = scope::resolve_with(connection_id, |id| connections.get(id))
            .filter(|cfg| !self.inner.mcp || cfg.mcp && (cfg.scoped_database().is_none() || cfg.shows_all_databases()))
            .ok_or_else(|| QueryError::message("connection not found"))?;
        Ok(if self.inner.mcp { for_mcp(cfg) } else { cfg })
    }

    // Rolls back open transactions before the pools close. All tabs at once, as in close_tab_sessions.
    pub(crate) async fn shutdown_inner(&self) {
        self.inner.jobs.cancel_all();
        let tab_ids = self.inner.tabs.ids();
        futures_util::future::join_all(tab_ids.iter().map(|tab_id| self.cleanup_tab(tab_id))).await;
        let engines: Vec<Engine> =
            self.inner.engines.lock().unwrap_or_else(|e| e.into_inner()).drain().map(|(_, p)| p.engine).collect();
        for engine in engines {
            engine.close().await;
        }
    }
}

// An assistant only reads, and changes data only where allowed on a connection that isn't read-only.
pub(crate) fn for_mcp(mut cfg: ConnectionConfig) -> ConnectionConfig {
    cfg.mcp_changes &= !cfg.read_only;
    cfg.read_only = true;
    cfg
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}
