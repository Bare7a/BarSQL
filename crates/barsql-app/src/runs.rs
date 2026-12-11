use std::panic::AssertUnwindSafe;
use std::time::Instant;

use barsql_core::clock::now_rfc3339;
use barsql_core::{ConnectionConfig, DriverType, HistoryEntry, QueryError, SqlDialect, TableDataRequest, Value};
use barsql_db::{Cancel, ScriptEvent, Session, Sink};
use barsql_sql::plan::{NOTE_ROLLED_BACK, NOTE_TAB_TRANSACTION};
use barsql_sql::{
    ExplainStrategy, QueryPlan, ServerVersion, assert_read_only, build_explain, controls_transactions, first_keyword,
    is_read_only, parse_plan, single_statement, split_statements, strip_leading_comments,
};
use futures_util::FutureExt as _;
use serde::Serialize;

use crate::events::{RunEvent, RunHandle, RunResult};
use crate::jobs::Running;
use crate::stores::history_entry;
use crate::tabs::Slot;
use crate::{BarApp, CHANGE_ENGINE};

const RUN_CHANNEL: usize = 16;
const NO_TRANSACTIONS: &str =
    "leave out BEGIN, COMMIT, ROLLBACK and transaction settings: BarSQL runs each call in its own session";
// Statements MySQL commits at once, with what came before them. A CALL may run any of them.
const COMMITS_AT_ONCE: &[&str] = &[
    "ALTER",
    "ANALYZE",
    "CACHE",
    "CALL",
    "CHECK",
    "CREATE",
    "DROP",
    "FLUSH",
    "GRANT",
    "INSTALL",
    "LOAD",
    "LOCK",
    "OPTIMIZE",
    "RENAME",
    "REPAIR",
    "RESET",
    "REVOKE",
    "TRUNCATE",
    "UNINSTALL",
    "UNLOCK",
];

// Only used by the tests.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BufferedResult {
    pub columns: Vec<String>,
    pub column_types: Vec<String>,
    pub rows: Vec<Vec<Value>>,
    pub row_count: i64,
    pub affected_rows: i64,
    pub message: String,
    pub duration_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangeOutcome {
    pub statements: usize,
    pub affected_rows: i64,
    pub committed: bool,
}

impl BarApp {
    pub(crate) fn guard_execute(&self, connection_id: &str, sql: &str) -> Result<DriverType, QueryError> {
        let cfg = self.config(connection_id)?;
        if cfg.read_only {
            assert_read_only(&cfg.driver, sql).map_err(QueryError::message)?;
        }
        // An assistant's BEGIN or COMMIT could only get around the read-only session.
        if self.inner.mcp && controls_transactions(&cfg.driver, sql) {
            return Err(QueryError::message(NO_TRANSACTIONS));
        }
        Ok(cfg.driver)
    }

    // Runs on the tab's own session and ends with Done. A new run cancels the tab's previous one.
    pub(crate) async fn execute_query_stream_inner(
        &self,
        connection_id: &str,
        tab_id: &str,
        sql: &str,
    ) -> Result<RunHandle, QueryError> {
        if tab_id.is_empty() {
            return Err(QueryError::message("tab id is required"));
        }
        let driver = self.guard_execute(connection_id, sql)?;
        // Split with the connection's dialect so the boundaries match the editor's run glyphs.
        let statements = segments(&driver, sql);
        let stateful = driver.capabilities().session_state
            && statements.iter().flat_map(|(texts, _)| texts).any(|stmt| leaves_session_state(stmt));
        // Both before the connect, so Stop and closing the tab reach a run that is still connecting.
        let slot = self.inner.tabs.slot(tab_id);
        let job = self.inner.jobs.start(tab_id, connection_id);
        let cancel = job.cancel.clone();
        self.engine_unless_cancelled(connection_id, &cancel).await?;
        let (tab, connection) = (tab_id.to_string(), connection_id.to_string());
        Ok(self.spawn_run(tab_id, job, Some(slot.clone()), move |app, tx| async move {
            match app.run_batch(&tab, slot, &connection, &statements, stateful, &tx, &cancel).await {
                Ok(result_count) => RunEvent::Done { result_count, error: None },
                Err(error) => RunEvent::Done { result_count: 0, error: Some(error) },
            }
        }))
    }

    // Ends with Done even when `work` panics. A bug can leave the tab's session mid-run, so the session goes too.
    fn spawn_run<F, Fut>(&self, tab_id: &str, job: Running, slot: Option<Slot>, work: F) -> RunHandle
    where
        F: FnOnce(BarApp, async_channel::Sender<RunEvent>) -> Fut + Send + 'static,
        Fut: Future<Output = RunEvent> + Send,
    {
        let stream_id = job.id;
        let (tx, rx) = async_channel::bounded(RUN_CHANNEL);
        let app = self.clone();
        let tab = tab_id.to_string();
        self.inner.runtime.spawn(async move {
            let work = AssertUnwindSafe(work(app.clone(), tx.clone()));
            let done = match work.catch_unwind().await {
                Ok(done) => done,
                Err(panic) => RunEvent::Done { result_count: 0, error: Some(QueryError::from_panic(panic)) },
            };
            if let (RunEvent::Done { error: Some(error), .. }, Some(slot)) = (&done, slot)
                && error.bug
            {
                app.end_bugged_session(&tab, slot).await;
            }
            // Ended first, so a cancel after Done finds nothing running.
            drop(job);
            let _ = tx.send(done).await;
        });
        RunHandle { stream_id, events: rx }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_batch(
        &self,
        tab_id: &str,
        slot: Slot,
        connection_id: &str,
        statements: &[(Vec<String>, u32)],
        stateful: bool,
        events: &async_channel::Sender<RunEvent>,
        cancel: &Cancel,
    ) -> Result<usize, QueryError> {
        let mut slot = self.tab_session(tab_id, slot, connection_id, cancel).await?;
        slot.keeps_state |= stateful;
        let session = slot.session.as_mut().expect("tab session");
        let (inner_tx, inner_rx) = async_channel::bounded(RUN_CHANNEL);
        let run = async move {
            let result = run_segments(session, statements, &inner_tx, cancel).await;
            drop(inner_tx);
            result
        };
        let forward = async {
            let mut history = Vec::new();
            let mut result_count = 0;
            let mut reported = false;
            while let Ok(event) = inner_rx.recv().await {
                let event = match event {
                    ScriptEvent::Meta { result_index, statement_start, columns, statement } => RunEvent::Meta {
                        result_index,
                        statement_start,
                        columns,
                        statement,
                        catalog: Default::default(),
                    },
                    ScriptEvent::Rows { result_index, chunk } => RunEvent::Rows { result_index, chunk },
                    ScriptEvent::Messages { result_index, messages, dropped } => {
                        RunEvent::Messages { result_index, messages, dropped }
                    }
                    ScriptEvent::Result(result) => {
                        result_count = result.result_index + 1;
                        reported |= result.error.is_some();
                        let duration = result.summary.as_ref().map_or(0, |s| s.duration_ms);
                        let entry = history_entry(connection_id, &result.statement, duration, result.error.as_ref());
                        crate::stores::push_history(&mut history, HistoryEntry { executed_at: now_rfc3339(), ..entry });
                        RunEvent::Result(Box::new(RunResult {
                            result_index: result.result_index,
                            summary: result.summary,
                            plan: result.plan,
                            statement: result.statement,
                            error: result.error,
                        }))
                    }
                };
                // A dropped handle cancels the run rather than letting it finish.
                if events.send(event).await.is_err() {
                    cancel.cancel();
                }
            }
            (result_count, history, reported)
        };
        let (ran, (mut result_count, history, reported)) = tokio::join!(run, forward);
        self.sync_transaction(tab_id, &mut slot);
        drop(slot);
        // A failure no result carried, like a panicked worker, gets its own result: Done's error would hide the others.
        if let Err(error) = ran
            && !reported
        {
            let result = RunResult { result_index: result_count, error: Some(error), ..Default::default() };
            result_count += 1;
            let _ = events.send(RunEvent::Result(Box::new(result))).await;
        }
        // After the script, so storage writes stay off the connection.
        self.record_history_all(history);
        Ok(result_count)
    }

    pub fn cancel_query(&self, key: &str) -> bool {
        self.inner.jobs.cancel(key)
    }

    // Always one result set, with the primary keys attached for editing.
    pub(crate) async fn query_table_stream_inner(
        &self,
        connection_id: &str,
        tab_id: &str,
        mut req: TableDataRequest,
    ) -> Result<RunHandle, QueryError> {
        if tab_id.is_empty() {
            return Err(QueryError::message("tab id is required"));
        }
        if req.limit <= 0 {
            req.limit = 100;
        }
        let job = self.inner.jobs.start(tab_id, connection_id);
        let cancel = job.cancel.clone();
        let (connection, tab) = (connection_id.to_string(), tab_id.to_string());
        Ok(self.spawn_run(tab_id, job, None, move |app, tx| async move {
            // So Stop works while the connection is still opening.
            match app.engine_unless_cancelled(&connection, &cancel).await {
                Err(error) => RunEvent::Done { result_count: 0, error: Some(error) },
                Ok(engine) => {
                    let query = app.table_page_query(&engine, &tab, &connection, &req).await;
                    let streamed = match query {
                        Ok(query) => app.stream_table_page(&engine, query, &req, &tx, &cancel).await,
                        Err(error) => Err(error),
                    };
                    if let Err(error) = streamed {
                        let result = RunResult { error: Some(error), ..Default::default() };
                        let _ = tx.send(RunEvent::Result(Box::new(result))).await;
                    }
                    RunEvent::Done { result_count: 1, error: None }
                }
            }
        }))
    }

    // A later page of the table the tab's first page read reuses its columns. A first page reads them anew.
    async fn table_page_query(
        &self,
        engine: &barsql_db::Engine,
        tab_id: &str,
        connection_id: &str,
        req: &TableDataRequest,
    ) -> Result<barsql_db::TableQuery, QueryError> {
        let tabs = &self.inner.tabs;
        if req.offset > 0
            && let Some(columns) = tabs.table_columns(tab_id, connection_id, req)
        {
            return engine.table_query_over(req, columns);
        }
        let query = engine.table_query(req).await?;
        tabs.keep_table_columns(tab_id, connection_id, req, query.columns.clone());
        Ok(query)
    }

    async fn stream_table_page(
        &self,
        engine: &barsql_db::Engine,
        query: barsql_db::TableQuery,
        req: &TableDataRequest,
        events: &async_channel::Sender<RunEvent>,
        cancel: &Cancel,
    ) -> Result<(), QueryError> {
        let mut session = engine.pooled_session().await?;
        let (inner_tx, inner_rx) = async_channel::bounded(RUN_CHANNEL);
        let run = async {
            let result = session.stream(&query.sql, &inner_tx, cancel).await;
            drop(inner_tx);
            result
        };
        let forward = async {
            while let Ok(event) = inner_rx.recv().await {
                let event = match event {
                    ScriptEvent::Meta { result_index, statement_start, columns, statement } => {
                        let catalog = query.columns.clone().into();
                        RunEvent::Meta { result_index, statement_start, columns, statement, catalog }
                    }
                    ScriptEvent::Rows { result_index, chunk } => RunEvent::Rows { result_index, chunk },
                    // Pages are the app's own SQL.
                    ScriptEvent::Messages { .. } => continue,
                    ScriptEvent::Result(result) => {
                        let mut summary = result.summary.unwrap_or_default();
                        summary.primary_keys = query.primary_keys.clone();
                        summary.table_name = req.table.clone();
                        summary.schema_name = query.schema.clone();
                        RunEvent::Result(Box::new(RunResult {
                            result_index: 0,
                            summary: Some(summary),
                            error: result.error,
                            ..Default::default()
                        }))
                    }
                };
                if events.send(event).await.is_err() {
                    cancel.cancel();
                }
            }
        };
        // Errors already went out on the Result event.
        let _ = tokio::join!(run, forward);
        Ok(())
    }

    pub(crate) async fn begin_transaction_inner(&self, connection_id: &str, tab_id: &str) -> Result<(), QueryError> {
        if tab_id.is_empty() {
            return Err(QueryError::message("tab id is required"));
        }
        if self.inner.tabs.in_transaction(tab_id) {
            return Err(QueryError::message("transaction already active on this tab"));
        }
        self.guard_execute(connection_id, "BEGIN")?;
        let mut slot = self.tab_session(tab_id, self.inner.tabs.slot(tab_id), connection_id, &Cancel::new()).await?;
        let session = slot.session.as_mut().expect("tab session");
        if session.in_transaction() {
            self.sync_transaction(tab_id, &mut slot);
            return Err(QueryError::message("transaction already active on this tab"));
        }
        let result = session.begin().await;
        self.sync_transaction(tab_id, &mut slot);
        result
    }

    pub(crate) async fn commit_transaction_inner(&self, tab_id: &str) -> Result<(), QueryError> {
        self.finish_transaction(tab_id, true).await
    }

    pub(crate) async fn rollback_transaction_inner(&self, tab_id: &str) -> Result<(), QueryError> {
        self.finish_transaction(tab_id, false).await
    }

    async fn finish_transaction(&self, tab_id: &str, commit: bool) -> Result<(), QueryError> {
        let missing = || QueryError::message("no active transaction on this tab");
        let slot = self.inner.tabs.existing(tab_id).ok_or_else(missing)?;
        let mut slot = slot.lock_owned().await;
        let Some(session) = slot.session.as_mut().filter(|s| s.in_transaction()) else {
            return Err(missing());
        };
        let result = if commit { session.commit().await } else { session.rollback().await };
        self.sync_transaction(tab_id, &mut slot);
        result
    }

    pub fn transaction_status(&self, tab_id: &str) -> bool {
        self.inner.tabs.in_transaction(tab_id)
    }

    // Whether quitting would roll back a transaction. Reads no tab's slot, so it answers at once while runs go on.
    pub fn any_transaction_open(&self) -> bool {
        self.inner.tabs.any_in_transaction()
    }

    // A measured plan of a write runs in a transaction that is always rolled back. A tab with an open
    // transaction explains inside it instead.
    pub(crate) async fn explain_query_inner(
        &self,
        connection_id: &str,
        tab_id: &str,
        sql: &str,
        analyze: bool,
    ) -> Result<QueryPlan, QueryError> {
        let cfg = self.config(connection_id)?;
        let stmt = single_statement(&cfg.driver, sql).map_err(QueryError::message)?;
        if cfg.read_only {
            assert_read_only(&cfg.driver, &stmt).map_err(QueryError::message)?;
        }
        if self.inner.mcp && controls_transactions(&cfg.driver, &stmt) {
            return Err(QueryError::message(NO_TRANSACTIONS));
        }
        let key = if tab_id.is_empty() { format!("explain:{connection_id}") } else { tab_id.to_string() };
        let job = self.inner.jobs.start(&key, connection_id);
        let cancel = &job.cancel;
        if tab_id.is_empty() {
            let mut session = self.engine(connection_id).await?.session().await?;
            return explain_in(&mut session, &cfg.driver, &stmt, analyze, cancel).await;
        }
        let mut slot = self.tab_session(tab_id, self.inner.tabs.slot(tab_id), connection_id, cancel).await?;
        let session = slot.session.as_mut().expect("tab session");
        let result = explain_in(session, &cfg.driver, &stmt, analyze, cancel).await;
        self.sync_transaction(tab_id, &mut slot);
        result
    }

    // Sidebar-built SQL such as a rename, drop or truncate. Runs on a session of its own.
    pub(crate) async fn execute_statement_inner(
        &self,
        connection_id: &str,
        job: &str,
        sql: &str,
    ) -> Result<(), QueryError> {
        let driver = self.guard_execute(connection_id, sql)?;
        let running = self.inner.jobs.start(job, connection_id);
        let cancel = running.cancel.clone();
        let started = Instant::now();
        let result = async {
            let mut session = self.engine(connection_id).await?.session().await?;
            for (stmt, repeat) in runs(&driver, sql) {
                for _ in 0..repeat {
                    session.buffered(stmt, &cancel).await?;
                }
            }
            Ok(())
        }
        .await;
        drop(running);
        self.record_history(connection_id, sql, started.elapsed().as_millis() as i64, result.as_ref().err());
        result
    }

    // Lets the AI app check a change before asking the user about it.
    pub(crate) fn check_change(&self, connection_id: &str, sql: &str, preview: bool) -> Result<(), QueryError> {
        self.plan_change(connection_id, sql, preview).map(|_| ())
    }

    // MCP mode: runs on a writable engine of its own, in one transaction where the database has them.
    pub(crate) async fn apply_change(
        &self,
        connection_id: &str,
        job: &str,
        sql: &str,
        preview: bool,
        confirmed: bool,
    ) -> Result<ChangeOutcome, QueryError> {
        let (cfg, statements) = self.plan_change(connection_id, sql, preview)?;
        if cfg.confirm_changes && !confirmed {
            return Err(QueryError::message("this connection asks before every change"));
        }
        let transactional = cfg.driver.capabilities().interactive_transactions;
        let running = self.inner.jobs.start(job, connection_id);
        let cancel = running.cancel.clone();
        let result = async {
            let key = format!("{connection_id}{CHANGE_ENGINE}");
            let mut session = self.pooled_engine(&key, cfg.clone()).await?.session().await?;
            if transactional {
                session.begin().await?;
            }
            let mut affected_rows = 0;
            for (ix, (stmt, repeat)) in statements.iter().enumerate() {
                for ran in 0..*repeat {
                    match session.buffered(stmt, &cancel).await {
                        Ok(done) => affected_rows += done.summary.map_or(0, |summary| summary.affected_rows.max(0)),
                        Err(error) => {
                            if transactional {
                                let _ = session.rollback().await;
                            }
                            let mut done = statements[..ix].to_vec();
                            done.push((stmt.clone(), ran));
                            return Err(left_applied(error, &cfg.driver, &done, Some(stmt)));
                        }
                    }
                }
            }
            match (transactional, preview) {
                (true, true) => session.rollback().await?,
                (true, false) => {
                    session.commit().await.map_err(|error| left_applied(error, &cfg.driver, &statements, None))?
                }
                _ => {}
            }
            let ran = statements.iter().map(|(_, repeat)| *repeat as usize).sum();
            Ok(ChangeOutcome { statements: ran, affected_rows, committed: !preview })
        }
        .await;
        drop(running);
        result
    }

    fn plan_change(
        &self,
        connection_id: &str,
        sql: &str,
        preview: bool,
    ) -> Result<(ConnectionConfig, Vec<(String, u32)>), QueryError> {
        let mut cfg = self.config(connection_id)?;
        if !self.inner.mcp || !cfg.mcp_changes {
            return Err(QueryError::message(
                "this connection doesn't let AI assistants change data; the user can allow it in BarSQL",
            ));
        }
        // Safe: for_mcp() clears mcp_changes on read-only connections.
        cfg.read_only = false;
        // A COMMIT in it would end the transaction early, preview or not.
        if controls_transactions(&cfg.driver, sql) {
            return Err(QueryError::message(NO_TRANSACTIONS));
        }
        let statements: Vec<(String, u32)> =
            runs(&cfg.driver, sql).into_iter().map(|(stmt, repeat)| (stmt.to_string(), repeat)).collect();
        // ATTACH could reach any file on this machine.
        if cfg.driver == DriverType::Sqlite
            && statements
                .iter()
                .any(|(stmt, _)| matches!(first_keyword(strip_leading_comments(stmt)).as_str(), "ATTACH" | "DETACH"))
        {
            return Err(QueryError::message("ATTACH and DETACH are refused: a change stays in this database"));
        }
        if preview && !cfg.driver.capabilities().interactive_transactions {
            return Err(QueryError::message("this database can't roll back, so a change can't be previewed"));
        }
        if preview && statements.iter().any(|(stmt, _)| commits_at_once(&cfg.driver, stmt)) {
            return Err(QueryError::message(
                "this database commits schema changes at once, so they can't be previewed",
            ));
        }
        Ok((cfg, statements))
    }

    // Test support. Runs on a fresh session and returns the last result set.
    pub(crate) async fn execute_query_inner(
        &self,
        connection_id: &str,
        sql: &str,
    ) -> Result<BufferedResult, QueryError> {
        let driver = self.guard_execute(connection_id, sql)?;
        let started = Instant::now();
        let result = async {
            let mut session = self.engine(connection_id).await?.session().await?;
            let mut last = BufferedResult::default();
            for stmt in
                runs(&driver, sql).into_iter().flat_map(|(stmt, repeat)| std::iter::repeat_n(stmt, repeat as usize))
            {
                let res = session.buffered(stmt, &Cancel::new()).await?;
                let summary = res.summary.clone().unwrap_or_default();
                last = BufferedResult {
                    columns: res.columns.iter().map(|c| c.name.clone()).collect(),
                    column_types: res.columns.iter().map(|c| c.type_name.clone()).collect(),
                    rows: res.values(),
                    row_count: summary.row_count,
                    affected_rows: summary.affected_rows,
                    message: summary.message,
                    duration_ms: started.elapsed().as_millis() as i64,
                };
            }
            Ok(last)
        }
        .await;
        let duration = result.as_ref().map_or(0, |r| r.duration_ms);
        self.record_history(connection_id, sql, duration, result.as_ref().err());
        result
    }
}

// Statements in order, each held once with the times it runs: `GO n` repeats its batch without copying it.
fn runs<'a>(driver: &DriverType, sql: &'a str) -> Vec<(&'a str, u32)> {
    split_statements(driver, sql).into_iter().map(|stmt| (stmt.text, stmt.repeat)).collect()
}

// Statements that run once share a segment, so a script without `GO n` is one run_script call.
fn segments(driver: &DriverType, sql: &str) -> Vec<(Vec<String>, u32)> {
    let mut out: Vec<(Vec<String>, u32)> = Vec::new();
    for (text, repeat) in runs(driver, sql) {
        match out.last_mut() {
            Some((texts, 1)) if repeat == 1 => texts.push(text.to_string()),
            _ => out.push((vec![text.to_string()], repeat)),
        }
    }
    out
}

// Stops at the first error, so Stop ends a repeating batch at its next run.
async fn run_segments(
    session: &mut Session,
    segments: &[(Vec<String>, u32)],
    sink: &Sink,
    cancel: &Cancel,
) -> Result<usize, QueryError> {
    let mut next = 0;
    for (texts, repeat) in segments {
        for _ in 0..*repeat {
            next = run_from(session, texts, next, sink, cancel).await?;
        }
    }
    Ok(next)
}

// Runs `statements` with result indexes counted on from `base`; returns the next free index.
async fn run_from(
    session: &mut Session,
    statements: &[String],
    base: usize,
    sink: &Sink,
    cancel: &Cancel,
) -> Result<usize, QueryError> {
    if base == 0 {
        return session.run_script(statements, sink, cancel).await;
    }
    let (tx, rx) = async_channel::bounded(RUN_CHANNEL);
    let run = async {
        let result = session.run_script(statements, &tx, cancel).await;
        drop(tx);
        result
    };
    let relay = async {
        while let Ok(event) = rx.recv().await {
            let _ = sink.send(shifted(event, base)).await;
        }
    };
    let (ran, ()) = tokio::join!(run, relay);
    ran.map(|next| base + next)
}

fn shifted(event: ScriptEvent, base: usize) -> ScriptEvent {
    match event {
        ScriptEvent::Meta { result_index, statement_start, columns, statement } => ScriptEvent::Meta {
            result_index: base + result_index,
            statement_start: base + statement_start,
            columns,
            statement,
        },
        ScriptEvent::Rows { result_index, chunk } => ScriptEvent::Rows { result_index: base + result_index, chunk },
        ScriptEvent::Messages { result_index, messages, dropped } => {
            ScriptEvent::Messages { result_index: base + result_index, messages, dropped }
        }
        ScriptEvent::Result(mut result) => {
            result.result_index += base;
            ScriptEvent::Result(result)
        }
    }
}

fn commits_at_once(driver: &DriverType, stmt: &str) -> bool {
    !driver.capabilities().transactional_ddl
        && COMMITS_AT_ONCE.contains(&first_keyword(strip_leading_comments(stmt)).as_str())
}

// Whether the statement may leave state on the session that a fresh one wouldn't have. Unknown statements may.
fn leaves_session_state(stmt: &str) -> bool {
    let stmt = strip_leading_comments(stmt);
    let upper = stmt.to_ascii_uppercase();
    let mut words = upper.split(|c: char| !c.is_ascii_alphanumeric() && c != '_').filter(|w| !w.is_empty());
    // MySQL user variables.
    if upper.contains(":=") {
        return true;
    }
    match first_keyword(stmt).as_str() {
        "" => false,
        "SELECT" | "WITH" | "VALUES" | "TABLE" => {
            words.any(|w| w == "INTO") || ["SET_CONFIG", "ADVISORY", "GET_LOCK"].iter().any(|f| upper.contains(f))
        }
        "CREATE" => upper.contains('#') || words.take(6).any(|w| w == "TEMP" || w == "TEMPORARY"),
        "PRAGMA" => upper.contains(['=', '(']),
        "INSERT" | "UPDATE" | "DELETE" | "MERGE" | "REPLACE" | "UPSERT" | "ALTER" | "DROP" | "TRUNCATE" | "RENAME"
        | "COMMENT" | "GRANT" | "REVOKE" | "SHOW" | "DESCRIBE" | "DESC" | "EXPLAIN" | "ANALYZE" | "VACUUM"
        | "REINDEX" | "OPTIMIZE" | "CHECK" | "REPAIR" | "CLUSTER" | "REFRESH" | "COPY" | "BEGIN" | "START"
        | "COMMIT" | "END" | "ROLLBACK" | "ABORT" | "SAVEPOINT" | "RELEASE" => false,
        _ => true,
    }
}

// Notes what the rollback couldn't undo; `failing` is None for a failed COMMIT. A failing schema statement may or may
// not have committed what came before it.
fn left_applied(
    mut error: QueryError,
    driver: &DriverType,
    done: &[(String, u32)],
    failing: Option<&String>,
) -> QueryError {
    let ran = |stmts: &[(String, u32)]| stmts.iter().map(|(_, repeat)| u64::from(*repeat)).sum::<u64>();
    let total = ran(done);
    let committed = done
        .iter()
        .rposition(|(stmt, repeat)| *repeat > 0 && commits_at_once(driver, stmt))
        .map_or(0, |last| ran(&done[..=last]));
    let failing_commits = failing.is_some_and(|stmt| commits_at_once(driver, stmt));
    let (kept, sure) = match (driver.capabilities().interactive_transactions, failing_commits) {
        (false, _) => (total, true),
        (true, true) => (total, committed == total),
        (true, false) => (committed, true),
    };
    let stay = match (sure, kept) {
        (false, _) => "may stay",
        (true, 1) => "stays",
        (true, _) => "stay",
    };
    match kept {
        0 => {}
        1 => error.message += &format!("; the first statement {stay} applied"),
        n => error.message += &format!("; the first {n} statements {stay} applied"),
    }
    error
}

async fn explain_in(
    session: &mut Session,
    driver: &DriverType,
    stmt: &str,
    analyze: bool,
    cancel: &Cancel,
) -> Result<QueryPlan, QueryError> {
    // First, so a plan the server can't give opens no transaction.
    let strategy = explain_strategy(session, driver, stmt, analyze, cancel).await?;
    let note = if session.in_transaction() {
        Some(NOTE_TAB_TRANSACTION)
    } else if analyze && !is_read_only(driver, stmt) {
        Some(NOTE_ROLLED_BACK)
    } else {
        None
    };
    let isolate = note == Some(NOTE_ROLLED_BACK);
    if isolate {
        session.begin().await?;
    }
    let plan = plan_of(session, driver, stmt, &strategy, analyze, cancel).await;
    if isolate {
        let _ = session.rollback().await;
    }
    let mut plan = plan?;
    if let Some(note) = note {
        plan.add_note(note);
    }
    Ok(plan)
}

async fn explain_strategy(
    session: &mut Session,
    driver: &DriverType,
    stmt: &str,
    analyze: bool,
    cancel: &Cancel,
) -> Result<ExplainStrategy, QueryError> {
    // MariaDB and MySQL ask for a measured plan differently.
    let version = if driver.dialect() == Some(SqlDialect::MySql) && analyze {
        let res = session.buffered("SELECT VERSION()", cancel).await?;
        ServerVersion::parse(res.text(0, 0).unwrap_or_default())
    } else {
        ServerVersion::default()
    };
    build_explain(driver, version, stmt, analyze).map_err(QueryError::message)
}

async fn plan_of(
    session: &mut Session,
    driver: &DriverType,
    stmt: &str,
    strategy: &ExplainStrategy,
    analyze: bool,
    cancel: &Cancel,
) -> Result<QueryPlan, QueryError> {
    let started = Instant::now();
    let rows = session.plan_rows(strategy, cancel).await?;
    let mut plan = parse_plan(driver, stmt, &strategy.display_sql(), analyze, &rows).map_err(QueryError::message)?;
    plan.duration_ms = started.elapsed().as_millis() as i64;
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use barsql_core::{ConnectionConfig, DriverType, QueryError, TableDataRequest, Value};
    use barsql_db::{Cancel, ScriptEvent};

    use super::{leaves_session_state, left_applied, run_segments, segments};
    use crate::BarApp;
    use crate::connections::tests::setup;
    use crate::events::{AppEvent, RunEvent, RunHandle};

    async fn boom<T>() -> T {
        panic!("boom")
    }

    async fn drain(run: RunHandle) -> Vec<RunEvent> {
        let mut events = Vec::new();
        while let Ok(event) = run.events.recv().await {
            events.push(event);
        }
        events
    }

    // Each result carries where its statement's results start, past a segment's offset too.
    #[tokio::test]
    async fn the_same_statement_twice_starts_twice() {
        let (app, id, _dir) = setup().await;
        let events = drain(app.execute_query_stream(&id, "tab", "SELECT 1 AS a; SELECT 1 AS a").await.unwrap()).await;
        let starts: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                RunEvent::Meta { result_index, statement_start, .. } => Some((*result_index, *statement_start)),
                _ => None,
            })
            .collect();
        assert_eq!(starts, [(0, 0), (1, 1)]);
        let meta = ScriptEvent::Meta {
            result_index: 2,
            statement_start: 1,
            columns: Default::default(),
            statement: "".into(),
        };
        let ScriptEvent::Meta { result_index, statement_start, .. } = super::shifted(meta, 10) else { unreachable!() };
        assert_eq!((result_index, statement_start), (12, 11));
    }

    #[tokio::test]
    async fn a_run_that_panics_ends_with_a_bug_and_rolls_back_its_tab() {
        let (app, id, _dir) = setup().await;
        let notices = app.events();
        app.begin_transaction(&id, "tab").await.unwrap();
        drain(app.execute_query_stream(&id, "tab", "CREATE TABLE t (a INTEGER)").await.unwrap()).await;
        let job = app.inner.jobs.start("tab", &id);
        let events = drain(app.spawn_run("tab", job, Some(app.inner.tabs.slot("tab")), |_, _| boom())).await;
        assert!(matches!(events.as_slice(), [RunEvent::Done { error: Some(error), .. }] if error.bug), "{events:?}");
        assert!(!app.cancel_query("tab"), "the run's job ended");
        assert!(!app.transaction_status("tab"));
        assert_eq!(notices.try_recv(), Ok(AppEvent::TransactionsEnded { tab_ids: vec!["tab".into()] }));
        let count = app.execute_query(&id, "SELECT count(*) FROM sqlite_master WHERE name = 't'");
        let made = tokio::time::timeout(Duration::from_secs(5), count).await.expect("the tab kept the connection");
        assert_eq!(made.unwrap().rows, [[Value::Int(0)]], "the tab's transaction was rolled back");
    }

    async fn page_catalog(app: &BarApp, id: &str, tab: &str, table: &str, offset: i64) -> usize {
        let req =
            TableDataRequest { schema: "main".into(), table: table.into(), offset, limit: 5, ..Default::default() };
        let events = drain(app.query_table_stream(id, tab, req).await.unwrap()).await;
        let catalog = events.iter().find_map(|event| match event {
            RunEvent::Meta { catalog, .. } => Some(catalog.len()),
            _ => None,
        });
        catalog.expect("a page has its columns")
    }

    // A column added after the first page shows only where the catalog was read again.
    #[tokio::test]
    async fn a_tables_later_pages_reuse_the_columns_its_first_page_read() {
        let (app, id, _dir) = setup().await;
        for sql in ["CREATE TABLE t (id INTEGER PRIMARY KEY, a TEXT)", "CREATE TABLE u (id INTEGER PRIMARY KEY)"] {
            app.execute_query(&id, sql).await.unwrap();
        }
        app.execute_query(&id, "INSERT INTO t (a) VALUES ('x'), ('x'), ('x'), ('x'), ('x'), ('x'), ('x')")
            .await
            .unwrap();
        assert_eq!(page_catalog(&app, &id, "tab", "t", 0).await, 2);
        app.execute_query(&id, "ALTER TABLE t ADD COLUMN b TEXT").await.unwrap();
        assert_eq!(page_catalog(&app, &id, "tab", "t", 5).await, 2, "a later page");
        assert_eq!(page_catalog(&app, &id, "other", "t", 5).await, 3, "another tab");
        assert_eq!(page_catalog(&app, &id, "tab", "u", 5).await, 1, "another table");
        assert_eq!(page_catalog(&app, &id, "tab", "t", 5).await, 3, "back to t after u");
        app.execute_query(&id, "ALTER TABLE t ADD COLUMN c TEXT").await.unwrap();
        assert_eq!(page_catalog(&app, &id, "tab", "t", 0).await, 4, "a refresh");
        let req = TableDataRequest { schema: "main".into(), table: "t".into(), ..Default::default() };
        assert!(app.inner.tabs.table_columns("tab", &id, &req).is_some());
        app.cleanup_tab("tab").await;
        assert!(app.inner.tabs.table_columns("tab", &id, &req).is_none(), "a closed tab forgets them");
    }

    #[test]
    fn statements_that_leave_session_state() {
        for stmt in [
            "SET search_path TO app",
            "USE shop",
            "-- note\nCREATE TEMP TABLE t (a int)",
            "CREATE GLOBAL TEMPORARY TABLE t (a int)",
            "CREATE TABLE #t (a int)",
            "DECLARE c CURSOR FOR SELECT 1",
            "PREPARE p AS SELECT 1",
            "LOCK TABLES t WRITE",
            "ATTACH 'x.db' AS x",
            "PRAGMA foreign_keys = ON",
            "SELECT a INTO @v FROM t",
            "SELECT *\nINTO #copy FROM t",
            "SELECT @n := 1",
            "SELECT set_config('app.user', 'x', false)",
            "SELECT pg_advisory_lock(1)",
            "CALL refresh()",
            "LISTEN news",
        ] {
            assert!(leaves_session_state(stmt), "{stmt}");
        }
        for stmt in [
            "SELECT * FROM t",
            "select point_into from t",
            "WITH x AS (SELECT 1) SELECT * FROM x",
            "INSERT INTO t VALUES (1)",
            "UPDATE t SET a = 1",
            "CREATE TABLE temps (a int)",
            "DROP TABLE t",
            "PRAGMA foreign_keys",
            "EXPLAIN SELECT 1",
            "",
        ] {
            assert!(!leaves_session_state(stmt), "{stmt}");
        }
    }

    fn left(driver: DriverType, statements: &[&str]) -> String {
        let statements: Vec<(String, u32)> = statements.iter().map(|stmt| (stmt.to_string(), 1)).collect();
        let (failing, done) = statements.split_last().unwrap();
        left_applied(QueryError::message("failed"), &driver, done, Some(&failing.0)).message
    }

    #[test]
    fn a_repeated_batch_counts_each_run_it_left_applied() {
        let done = |runs: &[(&str, u32)]| runs.iter().map(|(s, n)| (s.to_string(), *n)).collect::<Vec<_>>();
        let failing = "INSERT INTO missing VALUES (1)".to_string();
        let message = |driver, runs| left_applied(QueryError::message("failed"), &driver, &done(runs), Some(&failing));
        assert_eq!(
            message(DriverType::Turso, &[("INSERT INTO a VALUES (1)", 3)]).message,
            "failed; the first 3 statements stay applied"
        );
        let ddl = [("CREATE TABLE a (id int)", 2), ("INSERT INTO a VALUES (1)", 5)];
        assert_eq!(message(DriverType::MySql, &ddl).message, "failed; the first 2 statements stay applied");
        let not_run = [("INSERT INTO a VALUES (1)", 1), ("CREATE TABLE a (id int)", 0)];
        assert_eq!(message(DriverType::MySql, &not_run).message, "failed");
    }

    #[test]
    fn a_go_count_is_held_once_however_large() {
        let got = segments(&DriverType::SqlServer, "SELECT 1\nGO\nSELECT 2\nGO 50000\nSELECT 3\nGO\nSELECT 4");
        let want: [(&[&str], u32); 3] = [(&["SELECT 1"], 1), (&["SELECT 2"], 50_000), (&["SELECT 3", "SELECT 4"], 1)];
        assert_eq!(got.len(), want.len(), "{got:?}");
        for ((texts, repeat), (want_texts, want_repeat)) in got.iter().zip(want) {
            assert_eq!(texts.as_slice(), want_texts);
            assert_eq!(*repeat, want_repeat);
        }
        assert_eq!(segments(&DriverType::Sqlite, "SELECT 1; SELECT 2").len(), 1, "a script without GO n is one call");
    }

    #[tokio::test]
    async fn a_repeated_batch_runs_with_running_result_indexes_and_stops() {
        let (app, id, _dir) = setup().await;
        let mut session = app.engine(&id).await.unwrap().session().await.unwrap();
        let one = |sql: &str, repeat| (vec![sql.to_string()], repeat);
        let script = [
            one("CREATE TABLE t (a INTEGER)", 1),
            one("INSERT INTO t VALUES (1)", 3),
            one("SELECT count(*) FROM t", 1),
        ];
        let (tx, rx) = async_channel::unbounded();
        let next = run_segments(&mut session, &script, &tx, &Cancel::new()).await.unwrap();
        assert_eq!(next, 5);
        let mut indexes = Vec::new();
        while let Ok(event) = rx.try_recv() {
            if let ScriptEvent::Result(result) = event {
                assert!(result.error.is_none(), "{result:?}");
                indexes.push(result.result_index);
            }
        }
        assert_eq!(indexes, [0, 1, 2, 3, 4]);

        let cancel = Cancel::new();
        let (tx, rx) = async_channel::bounded(1);
        let stop = async {
            for _ in 0..2 {
                let _ = rx.recv().await;
            }
            cancel.cancel();
            while rx.recv().await.is_ok() {}
        };
        let run = async {
            let result = run_segments(&mut session, &[one("INSERT INTO t VALUES (2)", 1_000_000)], &tx, &cancel).await;
            drop(tx);
            result
        };
        let (ran, ()) = tokio::join!(run, stop);
        assert!(ran.unwrap_err().cancelled, "Stop ends the repeat");
        let count = session.buffered("SELECT count(*) FROM t WHERE a = 2", &Cancel::new()).await.unwrap();
        assert!(matches!(count.values()[0][0], Value::Int(n) if n < 100), "{:?}", count.values());
    }

    #[tokio::test]
    async fn an_assistant_cannot_explain_a_transaction_statement() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let app = BarApp::open(&data, tokio::runtime::Handle::current()).unwrap();
        let cfg = ConnectionConfig {
            name: "shop".into(),
            driver: DriverType::Sqlite,
            file_path: dir.path().join("a.db").display().to_string(),
            mcp: true,
            ..Default::default()
        };
        let id = app.save_connection(cfg).await.unwrap().id;
        app.execute_query(&id, "CREATE TABLE t (a INTEGER)").await.unwrap();
        let mcp = BarApp::open_for_mcp(&data, tokio::runtime::Handle::current()).unwrap();
        for sql in ["COMMIT", "BEGIN", "ROLLBACK"] {
            let error = mcp.explain_query_inner(&id, "", sql, false).await.unwrap_err();
            assert!(error.message.contains("BEGIN, COMMIT, ROLLBACK"), "{sql}: {}", error.message);
        }
        mcp.explain_query_inner(&id, "", "SELECT * FROM t", false).await.unwrap();
    }

    #[test]
    fn a_failed_change_says_what_its_rollback_left_applied() {
        let ddl_then_bad = ["CREATE TABLE a (id int)", "INSERT INTO a VALUES (1)", "INSERT INTO missing VALUES (1)"];
        assert_eq!(left(DriverType::Postgres, &ddl_then_bad), "failed");
        assert_eq!(left(DriverType::MySql, &ddl_then_bad), "failed; the first statement stays applied");
        let no_commit = ["SET @x = 1", "INSERT INTO a VALUES (@x)", "SELECT 1", "INSERT INTO missing VALUES (1)"];
        assert_eq!(left(DriverType::MySql, &no_commit), "failed");
        let failing_ddl = ["INSERT INTO a VALUES (1)", "ALTER TABLE missing ADD c int"];
        assert_eq!(left(DriverType::MySql, &failing_ddl), "failed; the first statement may stay applied");
        let ddl_only = ["CREATE TABLE a (id int)", "CREATE TABLE b (id int)", "CREATE TABLE a (id int)"];
        assert_eq!(left(DriverType::MySql, &ddl_only), "failed; the first 2 statements stay applied");
        let no_transactions =
            ["INSERT INTO a VALUES (1)", "INSERT INTO a VALUES (2)", "INSERT INTO missing VALUES (1)"];
        assert_eq!(left(DriverType::Turso, &no_transactions), "failed; the first 2 statements stay applied");
        let done = [("CREATE TABLE a (id int)".to_string(), 1), ("INSERT INTO a VALUES (1)".to_string(), 1)];
        let commit = left_applied(QueryError::message("failed"), &DriverType::MySql, &done, None);
        assert_eq!(commit.message, "failed; the first statement stays applied");
    }
}
