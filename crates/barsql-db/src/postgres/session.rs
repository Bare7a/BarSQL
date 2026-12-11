use std::sync::Arc;
use std::time::{Duration, Instant};

use barsql_core::{DriverType, QueryError, ResultSummary, Value};
use barsql_sql::{first_keyword, strip_leading_comments};
use bytes::BytesMut;
use futures_util::{StreamExt, pin_mut};
use jiff::tz::TimeZone;
use tokio_postgres::types::{Format, IsNull, ToSql, Type, to_sql_checked};
use tokio_postgres::{SimpleColumn, SimpleQueryMessage, SimpleQueryRow};

use super::{PgLease, READ_ONLY_SETUP, decode_error, pg_error, search_path_setup, type_name};
use crate::cancel::mark_cancelled;
use crate::event::{ScriptEvent, Sink, StatementResult, emit};
use crate::script::{
    self, Buffered, StatementRun, StatementRunner, summary_for_exec, summary_for_rows, touches_transaction,
};
use crate::{Cancel, ChunkBuilder, ColumnMeta, ColumnOrigin};

use super::values::Decoder;

// A cancelled statement may keep streaming this long before its connection is abandoned.
const CANCEL_GRACE: Duration = Duration::from_secs(5);
const RUN_SAVEPOINT: &str = "barsql_run";
// An import uses up to three texts: full batches, the last one, and single rows.
const PREPARED_KEPT: usize = 4;

pub struct PgSession {
    lease: PgLease,
    in_transaction: bool,
    reporting: bool,
    prepared: Prepared<tokio_postgres::Statement>,
}

impl PgSession {
    pub(crate) async fn new(lease: PgLease) -> Result<Self, QueryError> {
        let setup = search_path_setup(&lease.engine().options.schema);
        let session = Self { lease, in_transaction: false, reporting: false, prepared: Prepared::default() };
        session.simple(&setup).await?;
        Ok(session)
    }

    pub fn is_broken(&self) -> bool {
        self.lease.broken || self.lease.client().is_closed()
    }

    pub fn in_transaction(&self) -> bool {
        self.in_transaction
    }

    pub fn read_only(&self) -> bool {
        self.lease.engine().read_only()
    }

    // Inside a transaction each run gets a savepoint, so a cancel undoes just that run, not the transaction. It stays
    // when the run moves savepoints itself: RELEASE drops later ones, and a failing one aborts the transaction.
    pub async fn run_script(
        &mut self,
        statements: &[String],
        sink: &Sink,
        cancel: &Cancel,
    ) -> Result<usize, QueryError> {
        // A script may DEALLOCATE or DISCARD them.
        self.prepared.clear();
        let guarded = self.in_transaction && self.simple(&format!("SAVEPOINT {RUN_SAVEPOINT}")).await.is_ok();
        let result = script::run_script(self, statements, sink, cancel).await;
        if guarded {
            let kept = !statements.iter().any(|s| moves_savepoints(s));
            // An aborted transaction recovers only this way, so try even if the savepoint may be gone.
            let rewind = cut_short(cancel.is_cancelled(), &result)
                && (kept || self.transaction_state().await == TxState::Aborted);
            let rewound = rewind && self.simple(&format!("ROLLBACK TO SAVEPOINT {RUN_SAVEPOINT}")).await.is_ok();
            if kept || rewound {
                let _ = self.simple(&format!("RELEASE SAVEPOINT {RUN_SAVEPOINT}")).await;
            }
        }
        if self.in_transaction || statements.iter().any(|s| touches_transaction(s)) {
            self.probe_transaction().await;
        }
        result
    }

    pub async fn buffered(&mut self, sql: &str, cancel: &Cancel) -> Result<Buffered, QueryError> {
        script::buffered(self, sql, cancel).await
    }

    // A transaction pooler may hand the transaction a server without the statements prepared before it.
    pub async fn begin(&mut self) -> Result<(), QueryError> {
        self.prepared.clear();
        self.simple("BEGIN").await?;
        self.in_transaction = true;
        Ok(())
    }

    // Postgres turns COMMIT of an aborted transaction into a silent rollback, so report that as an error.
    pub async fn commit(&mut self) -> Result<(), QueryError> {
        let aborted = self.transaction_state().await == TxState::Aborted;
        let result = self.simple("COMMIT").await;
        self.probe_transaction().await;
        match result {
            Ok(()) if aborted => Err(QueryError::message("commit unexpectedly resulted in rollback")),
            other => other,
        }
    }

    pub async fn rollback(&mut self) -> Result<(), QueryError> {
        let result = self.simple("ROLLBACK").await;
        self.probe_transaction().await;
        result
    }

    // now() is the transaction start, so it differs from statement_timestamp() inside an explicit transaction.
    // In an aborted one the probe itself fails with 25P02.
    async fn transaction_state(&self) -> TxState {
        match self.lease.client().simple_query("SELECT now() <> statement_timestamp()").await {
            Ok(messages)
                if messages.iter().any(
                    |m| matches!(m, SimpleQueryMessage::Row(row) if row.try_get(0).is_ok_and(|v| v == Some("t"))),
                ) =>
            {
                TxState::Open
            }
            Err(err) if err.as_db_error().is_some_and(|db| db.code().code() == "25P02") => TxState::Aborted,
            _ => TxState::Idle,
        }
    }

    async fn probe_transaction(&mut self) {
        self.in_transaction = self.transaction_state().await != TxState::Idle;
    }

    async fn simple(&self, sql: &str) -> Result<(), QueryError> {
        self.lease.client().batch_execute(sql).await.map_err(|err| pg_error(&err))
    }

    pub async fn execute_params(&mut self, sql: &str, params: &[Value]) -> Result<u64, QueryError> {
        let params: Vec<TextParam> = params.iter().map(TextParam::from).collect();
        let refs: Vec<&(dyn ToSql + Sync)> = params.iter().map(|p| p as &(dyn ToSql + Sync)).collect();
        let cached = self.prepared.get(sql);
        let reused = cached.is_some();
        let statement = match cached {
            Some(statement) => statement,
            None => self.prepare_kept(sql).await?,
        };
        match self.lease.client().execute(&statement, &refs).await {
            // Failing before it ran, so outside a transaction it can run again.
            Err(err)
                if reused
                    && !self.in_transaction
                    && err.as_db_error().is_some_and(|db| stale_statement(db.code().code(), db.message())) =>
            {
                self.prepared.remove(sql);
                let statement = self.prepare_kept(sql).await?;
                self.lease.client().execute(&statement, &refs).await.map_err(|err| pg_error(&err))
            }
            result => result.map_err(|err| {
                if err.as_db_error().is_some_and(|db| stale_statement(db.code().code(), db.message())) {
                    self.prepared.remove(sql);
                }
                pg_error(&err)
            }),
        }
    }

    async fn prepare_kept(&mut self, sql: &str) -> Result<tokio_postgres::Statement, QueryError> {
        let statement = self.lease.client().prepare(sql).await.map_err(|err| pg_error(&err))?;
        self.prepared.insert(sql, statement.clone());
        Ok(statement)
    }

    // The statement's notices so far. Dropped when no script is running.
    async fn send_notices(&self, result_index: usize, sink: &Sink) {
        let event = self.lease.notices().take(result_index);
        if let Some(event) = event.filter(|_| self.reporting) {
            emit(sink, event).await;
        }
    }
}

impl StatementRunner for PgSession {
    fn driver(&self) -> DriverType {
        DriverType::Postgres
    }

    fn set_reporting(&mut self, on: bool) {
        self.reporting = on;
    }

    async fn stream_statement(
        &mut self,
        stmt: &str,
        first_index: usize,
        batch_rows: usize,
        sink: &Sink,
        cancel: &Cancel,
    ) -> StatementRun {
        let run = self.stream_one(stmt, first_index, batch_rows, sink, cancel).await;
        // A cancel that came too late for its statement would otherwise stop the next one.
        if !self.lease.pending_cancel().settle(CANCEL_GRACE).await {
            self.lease.broken = true;
        }
        run
    }
}

impl PgSession {
    async fn stream_one(
        &mut self,
        stmt: &str,
        first_index: usize,
        batch_rows: usize,
        sink: &Sink,
        cancel: &Cancel,
    ) -> StatementRun {
        let started = Instant::now();
        let server_cancel = self.lease.engine().server_cancel(self.lease.cancel_token(), self.lease.pending_cancel());
        let _server_cancel = cancel.on_server(server_cancel);
        let local = self.lease.engine().options.local.clone();
        // Ones raised by the session's own setup and probes.
        self.lease.notices().reset();
        let fail = |error: QueryError, summary: Option<ResultSummary>| {
            statement_result(sink, first_index, stmt, summary, Some(error))
        };

        let (types, origins) = match self.column_types(stmt, first_index, sink, cancel).await {
            Ok(typed) => typed,
            Err(error) => return fail(error, None).await,
        };
        let stream = match self.lease.client().simple_query_raw(stmt).await {
            Ok(stream) => stream,
            Err(err) => {
                self.send_notices(first_index, sink).await;
                return fail(mark_cancelled(pg_error(&err), cancel), None).await;
            }
        };
        pin_mut!(stream);

        let mut set: Option<SetState> = None;
        let mut cancelled_at: Option<Instant> = None;
        loop {
            let message = match cancelled_at {
                None => tokio::select! {
                    biased;
                    message = stream.next() => message,
                    _ = cancel.cancelled() => {
                        cancelled_at = Some(Instant::now());
                        continue;
                    }
                    // Shown while a long statement still runs.
                    _ = self.lease.notices().arrived(), if self.reporting => {
                        self.send_notices(first_index, sink).await;
                        continue;
                    }
                },
                Some(at) => {
                    match tokio::time::timeout(CANCEL_GRACE.saturating_sub(at.elapsed()), stream.next()).await {
                        Ok(message) => message,
                        Err(_) => {
                            self.lease.broken = true;
                            let summary = close_set(set.take(), first_index, sink, started).await;
                            self.send_notices(first_index, sink).await;
                            return fail(QueryError::cancelled(), summary).await;
                        }
                    }
                }
            };
            match message {
                Some(Ok(SimpleQueryMessage::RowDescription(described))) => {
                    let (columns, decoders) = described_columns(&described, &types, &origins);
                    emit(
                        sink,
                        ScriptEvent::Meta {
                            result_index: first_index,
                            statement_start: first_index,
                            columns: columns.clone(),
                            statement: stmt.into(),
                        },
                    )
                    .await;
                    let width = columns.len();
                    set = Some((columns, decoders, ChunkBuilder::new(width, batch_rows.min(1024)), 0));
                }
                Some(Ok(SimpleQueryMessage::Row(row))) => {
                    let Some(open) = set.as_mut() else { continue };
                    match push_row(open, &row, &local, batch_rows) {
                        Ok(Some(full)) => {
                            emit(sink, ScriptEvent::Rows { result_index: first_index, chunk: Arc::new(full.finish()) })
                                .await;
                        }
                        Ok(None) => {}
                        Err(err) => {
                            let summary = close_set(set.take(), first_index, sink, started).await;
                            self.send_notices(first_index, sink).await;
                            return fail(decode_error(&err), summary).await;
                        }
                    }
                }
                Some(Ok(SimpleQueryMessage::CommandComplete(affected))) => {
                    let summary = match close_set(set.take(), first_index, sink, started).await {
                        Some(summary) => summary,
                        None => summary_for_exec(affected, started),
                    };
                    self.send_notices(first_index, sink).await;
                    return statement_result(sink, first_index, stmt, Some(summary), None).await;
                }
                Some(Ok(_)) => {}
                Some(Err(err)) => {
                    let summary = close_set(set.take(), first_index, sink, started).await;
                    self.send_notices(first_index, sink).await;
                    return fail(mark_cancelled(pg_error(&err), cancel), summary).await;
                }
                None => return StatementRun { sets: 0, error: None },
            }
        }
    }

    // The simple protocol reports no column types or origins, so prepare the statement to get them.
    async fn column_types(
        &mut self,
        stmt: &str,
        first_index: usize,
        sink: &Sink,
        cancel: &Cancel,
    ) -> Result<(Vec<Type>, Vec<Option<ColumnOrigin>>), QueryError> {
        // set_config() can turn read-only off, so each statement turns it on again, pipelined with the prepare.
        let read_only = async {
            if self.read_only() {
                let _ = self.simple(READ_ONLY_SETUP).await;
            }
        };
        let prepare =
            async { if may_return_rows(stmt) { Some(self.lease.client().prepare(stmt).await) } else { None } };
        let (_, prepared) = tokio::join!(read_only, prepare);
        Ok(match prepared {
            None => (Vec::new(), Vec::new()),
            Some(Ok(prepared)) => prepared.columns().iter().map(|c| (c.type_().clone(), origin(c))).unzip(),
            // The driver can't prepare its type lookup again, so this connection is replaced after the run.
            Some(Err(err))
                if err.as_db_error().is_some_and(|db| lost_driver_statement(db.code().code(), db.message(), stmt)) =>
            {
                self.lease.broken = true;
                (Vec::new(), Vec::new())
            }
            Some(Err(err)) if err.as_db_error().is_some() || self.lease.client().is_closed() => {
                self.send_notices(first_index, sink).await;
                return Err(mark_cancelled(pg_error(&err), cancel));
            }
            Some(Err(_)) => (Vec::new(), Vec::new()),
        })
    }
}

async fn statement_result(
    sink: &Sink,
    result_index: usize,
    stmt: &str,
    summary: Option<ResultSummary>,
    error: Option<QueryError>,
) -> StatementRun {
    let result =
        StatementResult { result_index, statement: stmt.into(), summary, error: error.clone(), ..Default::default() };
    emit(sink, ScriptEvent::Result(Box::new(result))).await;
    StatementRun { sets: 1, error }
}

fn described_columns(
    described: &[SimpleColumn],
    types: &[Type],
    origins: &[Option<ColumnOrigin>],
) -> (Arc<[ColumnMeta]>, Vec<Decoder>) {
    let columns: Arc<[ColumnMeta]> = described
        .iter()
        .enumerate()
        .map(|(i, c)| ColumnMeta {
            name: c.name().to_string(),
            type_name: types.get(i).map(type_name).unwrap_or_default(),
            origin: origins.get(i).cloned().flatten(),
        })
        .collect();
    let decoders =
        (0..columns.len()).map(|i| types.get(i).map_or(Decoder::Text, |t| Decoder::for_oid(t.oid()))).collect();
    (columns, decoders)
}

// After a SET client_encoding, like a LATIN1 dump's, the server's text may not be UTF-8.
fn push_row(
    set: &mut SetState,
    row: &SimpleQueryRow,
    local: &TimeZone,
    batch_rows: usize,
) -> Result<Option<ChunkBuilder>, tokio_postgres::Error> {
    let (columns, decoders, builder, rows) = set;
    decoders.iter().enumerate().try_for_each(|(i, decoder)| {
        decoder.push(row.try_get(i)?, local, builder);
        Ok(())
    })?;
    builder.end_row();
    *rows += 1;
    let full = builder.rows() >= batch_rows;
    Ok(full.then(|| std::mem::replace(builder, ChunkBuilder::new(columns.len(), batch_rows.min(1024)))))
}

type SetState = (Arc<[ColumnMeta]>, Vec<Decoder>, ChunkBuilder, usize);

// Zero for an expression's column, or none at all.
fn origin(column: &tokio_postgres::Column) -> Option<ColumnOrigin> {
    match (column.table_oid(), column.column_id()) {
        (Some(table), Some(column)) if table != 0 && column > 0 => Some(ColumnOrigin::Oid { table, column }),
        _ => None,
    }
}

// Rows that came before an error or a cancel still show, so the count matches the grid.
async fn close_set(set: Option<SetState>, result_index: usize, sink: &Sink, started: Instant) -> Option<ResultSummary> {
    let (columns, _, builder, rows) = set?;
    if !builder.is_empty() {
        emit(sink, ScriptEvent::Rows { result_index, chunk: Arc::new(builder.finish()) }).await;
    }
    Some(summary_for_rows(&columns, rows, started))
}

#[derive(PartialEq, Eq)]
enum TxState {
    Idle,
    Open,
    Aborted,
}

// Statements that may drop RUN_SAVEPOINT, or add savepoints its RELEASE would drop.
fn moves_savepoints(stmt: &str) -> bool {
    matches!(
        first_keyword(strip_leading_comments(stmt)).as_str(),
        "SAVEPOINT" | "RELEASE" | "ROLLBACK" | "ABORT" | "COMMIT" | "END" | "BEGIN" | "START" | "PREPARE"
    )
}

// Statements that can't return rows skip the prepare. RETURNING anywhere, even in a string, keeps it.
fn may_return_rows(stmt: &str) -> bool {
    let keyword = first_keyword(strip_leading_comments(stmt));
    let rowless = matches!(
        keyword.as_str(),
        "INSERT"
            | "UPDATE"
            | "DELETE"
            | "MERGE"
            | "CREATE"
            | "ALTER"
            | "DROP"
            | "TRUNCATE"
            | "COMMENT"
            | "GRANT"
            | "REVOKE"
            | "SET"
            | "RESET"
            | "BEGIN"
            | "START"
            | "COMMIT"
            | "END"
            | "ROLLBACK"
            | "ABORT"
            | "SAVEPOINT"
            | "RELEASE"
            | "LOCK"
            | "DISCARD"
            | "VACUUM"
            | "CLUSTER"
            | "REINDEX"
            | "REFRESH"
            | "LISTEN"
            | "UNLISTEN"
            | "NOTIFY"
            | "CHECKPOINT"
            | "DO"
    );
    !rowless || stmt.split(|c: char| !c.is_alphanumeric() && c != '_').any(|w| w.eq_ignore_ascii_case("returning"))
}

// The driver's own statements are named s1, s2...; DISCARD ALL or a transaction pooler drops them on the server.
fn lost_driver_statement(code: &str, message: &str, stmt: &str) -> bool {
    let name = message.strip_prefix("prepared statement \"").and_then(|rest| rest.strip_suffix("\" does not exist"));
    code == "26000"
        && name.is_some_and(|name| {
            name.strip_prefix('s').is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
                && !stmt.split(|c: char| !c.is_alphanumeric() && c != '_').any(|w| w.eq_ignore_ascii_case(name))
        })
}

// Gone from the server (DEALLOCATE, DISCARD ALL, another pooled server) or invalidated by a schema change.
fn stale_statement(code: &str, message: &str) -> bool {
    code == "26000" || (code == "0A000" && message.starts_with("cached plan must not change result type"))
}

// The statements execute_params prepared last, newest first.
struct Prepared<S> {
    kept: Vec<(String, S)>,
}

impl<S> Default for Prepared<S> {
    fn default() -> Self {
        Self { kept: Vec::new() }
    }
}

impl<S: Clone> Prepared<S> {
    fn get(&mut self, sql: &str) -> Option<S> {
        let at = self.kept.iter().position(|(text, _)| text == sql)?;
        let entry = self.kept.remove(at);
        let statement = entry.1.clone();
        self.kept.insert(0, entry);
        Some(statement)
    }

    fn insert(&mut self, sql: &str, statement: S) {
        self.remove(sql);
        self.kept.insert(0, (sql.to_owned(), statement));
        self.kept.truncate(PREPARED_KEPT);
    }

    fn remove(&mut self, sql: &str) {
        self.kept.retain(|(text, _)| text != sql);
    }

    fn clear(&mut self) {
        self.kept.clear();
    }
}

// A run that finished stays, even when Stop came too late to cut it short.
fn cut_short(cancel_requested: bool, result: &Result<usize, QueryError>) -> bool {
    cancel_requested && matches!(result, Err(error) if error.cancelled)
}

// Sent as text so the server converts the UI's strings and numbers to whatever the statement needs.
#[derive(Debug)]
pub(crate) struct TextParam(Option<String>);

impl From<&Value> for TextParam {
    fn from(value: &Value) -> Self {
        Self(match value {
            Value::Null => None,
            Value::Bool(b) => Some(b.to_string()),
            Value::Int(i) => Some(i.to_string()),
            Value::Float(f) => Some(f.to_string()),
            Value::Text(s) => Some(s.clone()),
        })
    }
}

impl ToSql for TextParam {
    fn to_sql(&self, _: &Type, out: &mut BytesMut) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        match &self.0 {
            None => Ok(IsNull::Yes),
            Some(text) => {
                out.extend_from_slice(text.as_bytes());
                Ok(IsNull::No)
            }
        }
    }

    fn accepts(_: &Type) -> bool {
        true
    }

    fn encode_format(&self, _: &Type) -> Format {
        Format::Text
    }

    to_sql_checked!();
}

// Always quoted so the server types it from context. For statements whose rows must come back as text.
pub(crate) fn pg_literal(value: &Value) -> String {
    match value {
        Value::Null => "NULL".into(),
        Value::Bool(b) => format!("'{b}'"),
        Value::Int(i) => format!("'{i}'"),
        Value::Float(f) => format!("'{f}'"),
        Value::Text(s) if s.contains('\\') => format!("E'{}'", s.replace('\\', "\\\\").replace('\'', "''")),
        Value::Text(s) => format!("'{}'", s.replace('\'', "''")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn savepoints_and_transaction_ends_keep_the_run_savepoint() {
        for stmt in [
            "SAVEPOINT a",
            "release a",
            "ROLLBACK TO SAVEPOINT a",
            "COMMIT",
            "-- note\nBEGIN",
            "end",
            "ABORT",
            "START TRANSACTION",
            "PREPARE TRANSACTION 'x'",
        ] {
            assert!(moves_savepoints(stmt), "{stmt}");
        }
        for stmt in ["SELECT 1", "UPDATE t SET a = 1", "CALL p()", "DO $$ BEGIN NULL; END $$"] {
            assert!(!moves_savepoints(stmt), "{stmt}");
        }
    }

    #[test]
    fn only_a_run_cut_short_by_its_cancel_is_rewound() {
        assert!(!cut_short(true, &Ok(3)));
        assert!(cut_short(true, &Err(QueryError::cancelled())));
        assert!(!cut_short(false, &Err(QueryError::message("syntax error"))));
        assert!(!cut_short(true, &Err(QueryError::message("syntax error"))));
    }

    #[test]
    fn only_statements_that_may_return_rows_are_prepared() {
        for stmt in [
            "INSERT INTO t VALUES (1)",
            "-- seed\ninsert into t select * from s",
            "UPDATE t SET a = 1",
            "DELETE FROM t",
            "CREATE TABLE t AS SELECT 1",
            "ALTER TABLE t ADD c int",
            "SET search_path = x",
            "DO $$ BEGIN NULL; END $$",
            "COMMIT",
        ] {
            assert!(!may_return_rows(stmt), "{stmt}");
        }
        for stmt in [
            "SELECT 1",
            "WITH d AS (DELETE FROM t RETURNING *) SELECT * FROM d",
            "INSERT INTO t VALUES (1) RETURNING id",
            "update t set a = 1\nreturning\n*",
            "MERGE INTO t USING s ON true WHEN MATCHED THEN DELETE RETURNING *",
            "DELETE FROM t WHERE note = 'returning'",
            "VALUES (1)",
            "TABLE t",
            "SHOW search_path",
            "EXPLAIN INSERT INTO t VALUES (1)",
            "CALL p()",
            "FETCH ALL FROM c",
            "EXECUTE q",
            "COPY t TO STDOUT",
            "",
        ] {
            assert!(may_return_rows(stmt), "{stmt}");
        }
    }

    #[test]
    fn a_driver_statement_dropped_by_the_server_is_told_apart() {
        let lost = |name: &str| format!("prepared statement \"{name}\" does not exist");
        assert!(lost_driver_statement("26000", &lost("s1"), "SELECT * FROM t"));
        assert!(lost_driver_statement("26000", &lost("s12"), "SELECT 1"));
        assert!(!lost_driver_statement("26000", &lost("s1"), "EXECUTE s1"));
        assert!(!lost_driver_statement("26000", &lost("s1"), "explain execute S1(2)"));
        assert!(!lost_driver_statement("26000", &lost("mine"), "EXECUTE mine"));
        assert!(!lost_driver_statement("26000", &lost("s"), "SELECT 1"));
        assert!(!lost_driver_statement("42P01", &lost("s1"), "SELECT 1"));
    }

    #[test]
    fn prepared_statements_are_reused_and_bounded() {
        let mut prepared = Prepared::default();
        let prepares = std::cell::Cell::new(0);
        let run = |prepared: &mut Prepared<usize>, sql: &str| {
            prepared.get(sql).unwrap_or_else(|| {
                prepares.set(prepares.get() + 1);
                prepared.insert(sql, prepares.get());
                prepares.get()
            })
        };
        let batch = "INSERT INTO t VALUES ($1), ($2)";
        let first = run(&mut prepared, batch);
        for _ in 0..1000 {
            assert_eq!(run(&mut prepared, batch), first);
        }
        assert_eq!(prepares.get(), 1);

        for i in 0..PREPARED_KEPT {
            run(&mut prepared, &format!("INSERT INTO t{i} VALUES ($1)"));
        }
        assert_eq!(prepared.kept.len(), PREPARED_KEPT);
        assert!(prepared.get(batch).is_none(), "the oldest text is dropped");
        prepared.remove("INSERT INTO t3 VALUES ($1)");
        assert!(prepared.get("INSERT INTO t3 VALUES ($1)").is_none());
        prepared.clear();
        assert!(prepared.kept.is_empty());
    }

    #[test]
    fn a_statement_the_server_lost_or_invalidated_is_stale() {
        assert!(stale_statement("26000", "prepared statement \"s3\" does not exist"));
        assert!(stale_statement("0A000", "cached plan must not change result type"));
        assert!(!stale_statement("0A000", "cannot insert into column \"id\""));
        assert!(!stale_statement("23505", "duplicate key value violates unique constraint \"t_pkey\""));
    }

    #[test]
    fn literals_are_quoted_safely() {
        assert_eq!(pg_literal(&Value::Null), "NULL");
        assert_eq!(pg_literal(&Value::Int(4)), "'4'");
        assert_eq!(pg_literal(&Value::from("it's")), "'it''s'");
        assert_eq!(pg_literal(&Value::from(r"a\'b")), r"E'a\\''b'");
    }
}
