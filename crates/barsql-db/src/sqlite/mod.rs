mod extensions;
mod schema;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use barsql_core::{ConnectionConfig, DriverType, QueryError, Value};
use barsql_sql::{ExplainStrategy, PlanRows};
use rusqlite::types::{ToSqlOutput, ValueRef};
use rusqlite::{Connection, InterruptHandle, OpenFlags, ToSql, params_from_iter};
use tokio::sync::{Mutex, OwnedMutexGuard};

use crate::cancel::mark_cancelled;
use crate::event::{ScriptEvent, Sink, StatementResult, emit};
use crate::lite::{LiteRef, LiteRows, LiteSource, LiteValue, values};
use crate::script::{self, Buffered, StatementRun, StatementRunner, summary_for_exec, summary_for_rows};
use crate::{Cancel, ChunkBuilder, ColumnMeta, ColumnOrigin, join_error};

pub use crate::lite::values::parse_time;

#[derive(Debug, Clone)]
pub struct SqliteConnectOptions {
    pub path: PathBuf,
    pub read_only: bool,
    pub extensions: Vec<PathBuf>,
}

impl SqliteConnectOptions {
    // A file: URI's query is dropped, so a stored path cannot smuggle in open flags or pragmas.
    pub fn from_config(cfg: &ConnectionConfig) -> Self {
        let uri = cfg.file_path.get(..5).is_some_and(|scheme| scheme.eq_ignore_ascii_case("file:"));
        let path = if uri { cfg.file_path.split('?').next().unwrap_or_default() } else { &cfg.file_path };
        let extensions = cfg.active_extensions().map(PathBuf::from).collect();
        Self { path: PathBuf::from(path), read_only: cfg.read_only, extensions }
    }
}

type Guard = OwnedMutexGuard<Connection>;

// One connection per file. Runs and transactions hold it exclusively.
pub struct SqliteEngine {
    pub(crate) options: SqliteConnectOptions,
    conn: Arc<Mutex<Connection>>,
    interrupt: Arc<InterruptHandle>,
    // Lowercase function name, and the extension that added it.
    extension_functions: HashMap<String, String>,
}

impl SqliteEngine {
    pub async fn connect(options: SqliteConnectOptions) -> Result<Arc<Self>, QueryError> {
        let opened = options.clone();
        let (conn, added) = tokio::task::spawn_blocking(move || -> Result<_, QueryError> {
            let mut flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
            if !opened.read_only {
                flags |= OpenFlags::SQLITE_OPEN_CREATE;
            }
            let conn = Connection::open_with_flags(&opened.path, flags).map_err(|err| lite_error(&err))?;
            conn.execute_batch("PRAGMA foreign_keys = ON").map_err(|err| lite_error(&err))?;
            if opened.read_only {
                conn.execute_batch("PRAGMA query_only = true").map_err(|err| lite_error(&err))?;
            }
            // Reads the header, so a file that isn't a database fails here.
            conn.query_row("SELECT count(*) FROM sqlite_master", [], |_| Ok(())).map_err(|err| lite_error(&err))?;
            // After query_only, so an extension setting itself up can't write to a read-only file.
            // A later failure must still tear down the ones that loaded.
            let added = extensions::load(&conn, &opened.extensions).inspect_err(|_| extensions::finalize(&conn))?;
            Ok((conn, added))
        })
        .await
        .map_err(join_error)??;
        let interrupt = Arc::new(conn.get_interrupt_handle());
        let extension_functions = added.into_iter().collect();
        Ok(Arc::new(Self { options, conn: Arc::new(Mutex::new(conn)), interrupt, extension_functions }))
    }

    pub fn read_only(&self) -> bool {
        self.options.read_only
    }

    pub fn default_schema(&self) -> &str {
        "main"
    }

    pub async fn session(self: &Arc<Self>) -> Result<SqliteSession, QueryError> {
        Ok(SqliteSession { engine: self.clone(), guard: None, in_transaction: false })
    }

    pub(crate) async fn with_conn<T: Send + 'static>(
        self: &Arc<Self>,
        work: impl FnOnce(&Connection) -> Result<T, QueryError> + Send + 'static,
    ) -> Result<T, QueryError> {
        let guard = self.conn.clone().lock_owned().await;
        tokio::task::spawn_blocking(move || work(&guard)).await.map_err(join_error)?
    }

    fn server_cancel(&self) -> impl Fn() + Send + Sync + 'static {
        let interrupt = self.interrupt.clone();
        move || interrupt.interrupt()
    }
}

impl Drop for SqliteEngine {
    fn drop(&mut self) {
        // Sessions hold the engine, so with it gone nothing else holds the connection.
        if !self.options.extensions.is_empty()
            && let Some(conn) = Arc::get_mut(&mut self.conn)
        {
            extensions::finalize(conn.get_mut());
        }
    }
}

pub struct SqliteSession {
    engine: Arc<SqliteEngine>,
    guard: Option<Guard>,
    in_transaction: bool,
}

impl SqliteSession {
    pub fn is_broken(&self) -> bool {
        false
    }

    pub fn in_transaction(&self) -> bool {
        self.in_transaction
    }

    pub fn read_only(&self) -> bool {
        self.engine.read_only()
    }

    async fn hold(&mut self) {
        if self.guard.is_none() {
            self.guard = Some(self.engine.conn.clone().lock_owned().await);
        }
    }

    pub(crate) fn release(&mut self) {
        if !self.in_transaction {
            self.guard = None;
        }
    }

    async fn blocking<T: Send + 'static>(
        &mut self,
        work: impl FnOnce(&mut Connection) -> T + Send + 'static,
    ) -> Result<T, QueryError> {
        self.hold().await;
        let mut guard = self.guard.take().expect("connection held");
        let (guard, out) = tokio::task::spawn_blocking(move || {
            let out = work(&mut guard);
            (guard, out)
        })
        .await
        .map_err(join_error)?;
        self.in_transaction = !guard.is_autocommit();
        self.guard = Some(guard);
        Ok(out)
    }

    pub async fn run_script(
        &mut self,
        statements: &[String],
        sink: &Sink,
        cancel: &Cancel,
    ) -> Result<usize, QueryError> {
        let result = script::run_script(self, statements, sink, cancel).await;
        self.release();
        result
    }

    pub async fn buffered(&mut self, sql: &str, cancel: &Cancel) -> Result<Buffered, QueryError> {
        let result = script::buffered(self, sql, cancel).await;
        self.release();
        result
    }

    pub async fn plan_rows(&mut self, strategy: &ExplainStrategy, cancel: &Cancel) -> Result<PlanRows, QueryError> {
        let result = script::plan_rows(self, strategy, cancel).await;
        self.release();
        result
    }

    pub async fn begin(&mut self) -> Result<(), QueryError> {
        self.blocking(|conn| conn.execute_batch("BEGIN")).await?.map_err(|err| lite_error(&err))?;
        self.in_transaction = true;
        Ok(())
    }

    pub async fn commit(&mut self) -> Result<(), QueryError> {
        let result = self.blocking(|conn| conn.execute_batch("COMMIT")).await?.map_err(|err| lite_error(&err));
        self.release();
        result
    }

    pub async fn rollback(&mut self) -> Result<(), QueryError> {
        let result = self.blocking(|conn| conn.execute_batch("ROLLBACK")).await?.map_err(|err| lite_error(&err));
        self.release();
        result
    }

    // A transaction keeps the connection from the engine's own catalog reads.
    pub async fn list_columns(&mut self, table: &str) -> Result<Vec<barsql_core::ColumnInfo>, QueryError> {
        let table = table.to_string();
        let result = self.blocking(move |conn| crate::lite::catalog::columns(&mut Rusqlite(conn), &table)).await;
        self.release();
        result?
    }

    pub async fn execute_params(&mut self, sql: &str, params: &[Value]) -> Result<u64, QueryError> {
        let sql = sql.to_string();
        let params: Vec<rusqlite::types::Value> = params.iter().map(lite_value).collect();
        let result = self
            .blocking(move |conn| conn.execute(&sql, params_from_iter(params.iter())).map(|n| n as u64))
            .await?
            .map_err(|err| lite_error(&err));
        self.release();
        result
    }
}

impl Drop for SqliteSession {
    fn drop(&mut self) {
        // A session dropped mid-transaction must not leave the shared connection inside it.
        if let Some(guard) = self.guard.take()
            && !guard.is_autocommit()
        {
            let _ = guard.execute_batch("ROLLBACK");
        }
    }
}

impl StatementRunner for SqliteSession {
    fn driver(&self) -> DriverType {
        DriverType::Sqlite
    }

    async fn stream_statement(
        &mut self,
        stmt: &str,
        first_index: usize,
        batch_rows: usize,
        sink: &Sink,
        cancel: &Cancel,
    ) -> StatementRun {
        // Another session's transaction keeps the connection for as long as it lasts, so a cancel ends the wait.
        tokio::select! {
            biased;
            () = self.hold() => {}
            _ = cancel.cancelled() => {
                let error = QueryError::cancelled();
                let result = StatementResult {
                    result_index: first_index,
                    statement: stmt.into(),
                    error: Some(error.clone()),
                    ..Default::default()
                };
                emit(sink, ScriptEvent::Result(Box::new(result))).await;
                return StatementRun { sets: 1, error: Some(error) };
            }
        }
        // Only once the connection is this session's, since an interrupt stops whatever runs on it.
        let _server_cancel = cancel.on_server(self.engine.server_cancel());
        let stmt = stmt.to_string();
        let sink = sink.clone();
        let cancel = cancel.clone();
        match self.blocking(move |conn| stream_statement(conn, &stmt, first_index, batch_rows, &sink, &cancel)).await {
            Ok(run) => run,
            Err(error) => StatementRun { sets: 0, error: Some(error) },
        }
    }
}

fn stream_statement(
    conn: &mut Connection,
    stmt: &str,
    index: usize,
    batch_rows: usize,
    sink: &Sink,
    cancel: &Cancel,
) -> StatementRun {
    let started = Instant::now();
    // sqlite3_interrupt is cleared when a statement starts, so a cancel landing just before it would be lost.
    // The progress handler polls the token for the whole run instead.
    let watch = cancel.clone();
    let _ = conn.progress_handler(PROGRESS_OPS, Some(move || watch.is_cancelled()));
    let conn = ProgressGuard(conn);
    let emit = |event: ScriptEvent| {
        let _ = sink.send_blocking(event);
    };
    let fail = |error: QueryError, summary| {
        let error = mark_cancelled(error, cancel);
        emit(ScriptEvent::Result(Box::new(StatementResult {
            result_index: index,
            statement: stmt.into(),
            summary,
            error: Some(error.clone()),
            ..Default::default()
        })));
        StatementRun { sets: 1, error: Some(error) }
    };
    if cancel.is_cancelled() {
        return fail(QueryError::cancelled(), None);
    }
    let mut prepared = match conn.prepare(stmt) {
        Ok(prepared) => prepared,
        Err(err) => return fail(lite_error(&err), None),
    };
    let width = prepared.column_count();
    if width == 0 {
        let before = conn.total_changes();
        return match prepared.raw_execute() {
            Ok(_) => {
                emit(ScriptEvent::Result(Box::new(StatementResult {
                    result_index: index,
                    statement: stmt.into(),
                    summary: Some(summary_for_exec(changes_since(&conn, before), started)),
                    ..Default::default()
                })));
                StatementRun { sets: 1, error: None }
            }
            Err(err) => fail(lite_error(&err), None),
        };
    }
    let heads = column_heads(&conn, stmt).unwrap_or_default();
    let columns: Arc<[ColumnMeta]> = (0..width)
        .map(|i| {
            let (name, decl_type) = heads.get(i).cloned().unwrap_or_default();
            ColumnMeta { name, type_name: decl_type.to_uppercase(), origin: origin(&prepared, i) }
        })
        .collect();
    let statement = stmt.into();
    emit(ScriptEvent::Meta { result_index: index, statement_start: index, columns: columns.clone(), statement });
    let time_columns: Vec<bool> = columns.iter().map(|c| values::is_time_type(&c.type_name)).collect();
    let mut rows = prepared.raw_query();
    let mut builder = ChunkBuilder::new(width, batch_rows.min(1024));
    let mut count = 0usize;
    let failed = loop {
        match rows.next() {
            Ok(Some(row)) => {
                for (i, time) in time_columns.iter().enumerate() {
                    match row.get_ref(i) {
                        Ok(value) => values::push(lite_ref(value), *time, &mut builder),
                        Err(_) => builder.push_null(),
                    }
                }
                builder.end_row();
                count += 1;
                if builder.rows() >= batch_rows {
                    let full = std::mem::replace(&mut builder, ChunkBuilder::new(width, batch_rows.min(1024)));
                    emit(ScriptEvent::Rows { result_index: index, chunk: Arc::new(full.finish()) });
                }
            }
            Ok(None) => break None,
            Err(err) => break Some(lite_error(&err)),
        }
    };
    // Rows that came before an error or a cancel still show, so the count matches the grid.
    if !builder.is_empty() {
        emit(ScriptEvent::Rows { result_index: index, chunk: Arc::new(builder.finish()) });
    }
    if let Some(error) = failed {
        return fail(error, Some(summary_for_rows(&columns, count, started)));
    }
    emit(ScriptEvent::Result(Box::new(StatementResult {
        result_index: index,
        statement: stmt.into(),
        summary: Some(summary_for_rows(&columns, count, started)),
        ..Default::default()
    })));
    StatementRun { sets: 1, error: None }
}

// changes() keeps the last INSERT, UPDATE or DELETE's count through DDL, so it counts only if total_changes() moved.
fn changes_since(conn: &Connection, before: u64) -> u64 {
    if conn.total_changes() == before { 0 } else { conn.changes() }
}

const PROGRESS_OPS: i32 = 1000;

// Holds the connection while the handler is set, and removes the handler however the statement ends.
struct ProgressGuard<'c>(&'c mut Connection);

impl std::ops::Deref for ProgressGuard<'_> {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        self.0
    }
}

impl Drop for ProgressGuard<'_> {
    fn drop(&mut self) {
        let _ = self.0.progress_handler(0, None::<fn() -> bool>);
    }
}

pub(crate) fn lite_value(value: &Value) -> rusqlite::types::Value {
    use rusqlite::types::Value as V;
    match value {
        Value::Null => V::Null,
        Value::Bool(b) => V::Integer(i64::from(*b)),
        Value::Int(i) => V::Integer(*i),
        Value::Float(f) => V::Real(*f),
        Value::Text(s) => V::Text(s.clone()),
    }
}

fn lite_ref(value: ValueRef<'_>) -> LiteRef<'_> {
    match value {
        ValueRef::Null => LiteRef::Null,
        ValueRef::Integer(i) => LiteRef::Integer(i),
        ValueRef::Real(f) => LiteRef::Real(f),
        ValueRef::Text(bytes) => LiteRef::Text(bytes),
        ValueRef::Blob(bytes) => LiteRef::Blob(bytes),
    }
}

fn owned(value: ValueRef<'_>) -> LiteValue {
    match value {
        ValueRef::Null => LiteValue::Null,
        ValueRef::Integer(i) => LiteValue::Integer(i),
        ValueRef::Real(f) => LiteValue::Real(f),
        ValueRef::Text(bytes) => LiteValue::Text(String::from_utf8_lossy(bytes).into_owned()),
        ValueRef::Blob(bytes) => LiteValue::Blob(bytes.to_vec()),
    }
}

struct Param<'a>(&'a LiteValue);

impl ToSql for Param<'_> {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(ToSqlOutput::Borrowed(match self.0 {
            LiteValue::Null => ValueRef::Null,
            LiteValue::Integer(i) => ValueRef::Integer(*i),
            LiteValue::Real(f) => ValueRef::Real(*f),
            LiteValue::Text(s) => ValueRef::Text(s.as_bytes()),
            LiteValue::Blob(b) => ValueRef::Blob(b),
        }))
    }
}

// The file's connection as the catalog's source.
pub(crate) struct Rusqlite<'c>(pub(crate) &'c Connection);

impl LiteSource for Rusqlite<'_> {
    fn query(&mut self, sql: &str, params: &[LiteValue]) -> Result<LiteRows, QueryError> {
        let mut stmt = self.0.prepare(sql).map_err(|e| lite_error(&e))?;
        let columns: Vec<String> = stmt.column_names().map(String::from).collect();
        let width = columns.len();
        let mut rows = stmt.query(params_from_iter(params.iter().map(Param))).map_err(|e| lite_error(&e))?;
        let mut out = LiteRows { columns, rows: Vec::new() };
        while let Some(row) = rows.next().map_err(|e| lite_error(&e))? {
            out.rows.push((0..width).map(|i| row.get_ref(i).map_or(LiteValue::Null, owned)).collect());
        }
        Ok(out)
    }
}

// Formatted as "<errstr>: <errmsg> (<extended code>)".
pub(crate) fn lite_error(err: &rusqlite::Error) -> QueryError {
    let (code, text) = match err {
        rusqlite::Error::SqliteFailure(code, message) => (code, message.clone().unwrap_or_else(|| code.to_string())),
        rusqlite::Error::SqlInputError { error, msg, .. } => (error, msg.clone()),
        other => return QueryError::message(other.to_string()),
    };
    let extended = code.extended_code;
    QueryError {
        message: format!("{}: {text} ({extended})", error_string(extended & 0xff)),
        code: extended.to_string(),
        ..Default::default()
    }
}

fn error_string(primary: i32) -> &'static str {
    match primary {
        1 => "SQL logic error",
        2 => "internal logic error",
        3 => "access permission denied",
        4 => "query aborted",
        5 => "database is locked",
        6 => "database table is locked",
        7 => "out of memory",
        8 => "attempt to write a readonly database",
        9 => "interrupted",
        10 => "disk I/O error",
        11 => "database disk image is malformed",
        12 => "unknown operation",
        13 => "database or disk is full",
        14 => "unable to open database file",
        15 => "locking protocol",
        17 => "database schema has changed",
        18 => "string or blob too big",
        19 => "constraint failed",
        20 => "datatype mismatch",
        21 => "bad parameter or other API misuse",
        23 => "authorization denied",
        25 => "column index out of range",
        26 => "file is not a database",
        _ => "unknown error",
    }
}

// Names and declared types, read lossily: rusqlite's columns() panics on bytes that aren't UTF-8.
fn column_heads(conn: &Connection, sql: &str) -> Option<Vec<(String, String)>> {
    use rusqlite::ffi;
    let lossy = |text: *const std::ffi::c_char| match text.is_null() {
        true => String::new(),
        // SAFETY: SQLite returns a NUL-terminated string that lives until the statement is finalized.
        false => unsafe { std::ffi::CStr::from_ptr(text) }.to_string_lossy().into_owned(),
    };
    let len = std::ffi::c_int::try_from(sql.len()).ok()?;
    let mut stmt = std::ptr::null_mut();
    // SAFETY: the handle lives as long as conn, and the statement is finalized before returning.
    unsafe {
        let prepared =
            ffi::sqlite3_prepare_v2(conn.handle(), sql.as_ptr().cast(), len, &mut stmt, std::ptr::null_mut());
        if prepared != ffi::SQLITE_OK || stmt.is_null() {
            return None;
        }
        let heads = (0..ffi::sqlite3_column_count(stmt))
            .map(|i| (lossy(ffi::sqlite3_column_name(stmt, i)), lossy(ffi::sqlite3_column_decltype(stmt, i))))
            .collect();
        ffi::sqlite3_finalize(stmt);
        Some(heads)
    }
}

// Not columns_with_metadata, which panics on a name that isn't UTF-8.
fn origin(prepared: &rusqlite::Statement<'_>, column: usize) -> Option<ColumnOrigin> {
    let (schema, table, name, ..) = prepared.column_metadata(column).ok().flatten()?;
    Some(ColumnOrigin::Named {
        schema: schema.to_str().ok()?.to_string(),
        table: table.to_str().ok()?.to_string(),
        column: name.to_str().ok()?.to_string(),
    })
}
