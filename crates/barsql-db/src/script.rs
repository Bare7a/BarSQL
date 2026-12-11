use std::sync::Arc;
use std::time::Instant;

use barsql_core::{DriverType, QueryError, ResultSummary, Value};
use barsql_sql::{ExplainStrategy, PlanRows, detect_plan_request, first_keyword, parse_plan, strip_leading_comments};

use crate::event::{BATCH_ROWS, ScriptEvent, Sink, StatementResult, emit};
use crate::{Cancel, ColumnMeta, ResultChunk};

#[derive(Debug, Default)]
pub struct StatementRun {
    pub sets: usize,
    pub error: Option<QueryError>,
}

pub(crate) trait StatementRunner {
    fn driver(&self) -> DriverType;

    // On while a script runs. Off, a statement sends no messages, and MySQL skips the extra SHOW WARNINGS.
    fn set_reporting(&mut self, _on: bool) {}

    // The session's state is unknown, so it must not be used again.
    fn mark_broken(&mut self) {}

    // Emits Meta, Rows and Result per result set, numbered from `first_index`.
    async fn stream_statement(
        &mut self,
        stmt: &str,
        first_index: usize,
        batch_rows: usize,
        sink: &Sink,
        cancel: &Cancel,
    ) -> StatementRun;
}

// Most sessions are boxed in `Session`.
impl<T: StatementRunner> StatementRunner for Box<T> {
    fn driver(&self) -> DriverType {
        (**self).driver()
    }

    fn set_reporting(&mut self, on: bool) {
        (**self).set_reporting(on);
    }

    fn mark_broken(&mut self) {
        (**self).mark_broken();
    }

    async fn stream_statement(
        &mut self,
        stmt: &str,
        first_index: usize,
        batch_rows: usize,
        sink: &Sink,
        cancel: &Cancel,
    ) -> StatementRun {
        (**self).stream_statement(stmt, first_index, batch_rows, sink, cancel).await
    }
}

// Held in memory, so only for plans, catalog reads and small helper queries.
#[derive(Debug, Default)]
pub struct Buffered {
    pub columns: Arc<[ColumnMeta]>,
    pub chunk: ResultChunk,
    pub summary: Option<ResultSummary>,
}

impl Buffered {
    pub fn rows(&self) -> usize {
        self.chunk.rows()
    }

    pub fn values(&self) -> Vec<Vec<Value>> {
        (0..self.chunk.rows())
            .map(|r| (0..self.chunk.columns()).map(|c| self.chunk.cell(r, c).to_value()).collect())
            .collect()
    }

    pub fn text(&self, row: usize, col: usize) -> Option<&str> {
        self.chunk.display(row, col)
    }

    pub fn column(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|c| c.name.eq_ignore_ascii_case(name))
    }

    pub fn plan_rows(&self) -> PlanRows {
        PlanRows { columns: self.columns.iter().map(|c| c.name.clone()).collect(), rows: self.values() }
    }
}

pub(crate) async fn buffered<R: StatementRunner>(
    runner: &mut R,
    sql: &str,
    cancel: &Cancel,
) -> Result<Buffered, QueryError> {
    let (tx, rx) = async_channel::unbounded();
    let run = runner.stream_statement(sql, 0, usize::MAX, &tx, cancel).await;
    drop(tx);
    let mut out = Buffered::default();
    let mut sets = 0;
    while let Ok(event) = rx.try_recv() {
        match event {
            ScriptEvent::Meta { columns, .. } if sets == 0 => out.columns = columns,
            ScriptEvent::Rows { chunk, .. } if sets == 0 => out.chunk = Arc::try_unwrap(chunk).unwrap_or_default(),
            ScriptEvent::Result(result) => {
                if sets == 0 {
                    out.summary = result.summary;
                }
                sets += 1;
            }
            _ => {}
        }
    }
    match run.error {
        Some(err) => Err(err),
        None => Ok(out),
    }
}

// The rows a plan comes in. A session option is always turned back off, even after a failure or a cancel. A
// session where that fails is broken, since it would only plan every later statement.
pub(crate) async fn plan_rows<R: StatementRunner>(
    runner: &mut R,
    strategy: &ExplainStrategy,
    cancel: &Cancel,
) -> Result<PlanRows, QueryError> {
    let (setup, statement, teardown, plan_column) = match strategy {
        ExplainStrategy::Query(sql) => return Ok(buffered(runner, sql, cancel).await?.plan_rows()),
        ExplainStrategy::Session { setup, statement, teardown, plan_column } => {
            (setup, statement, teardown, plan_column)
        }
    };
    let mut result = Ok(PlanRows::default());
    for sql in setup {
        if let Err(error) = buffered(runner, sql, cancel).await {
            result = Err(error);
            break;
        }
    }
    if result.is_ok() {
        result = plan_set(runner, statement, plan_column, cancel).await;
    }
    for sql in teardown {
        if buffered(runner, sql, &Cancel::new()).await.is_err() {
            runner.mark_broken();
        }
    }
    result
}

// The result sets holding `column`, one per planned statement of a batch. A measured plan comes after each
// statement's own results, which are dropped as they arrive.
async fn plan_set<R: StatementRunner>(
    runner: &mut R,
    sql: &str,
    column: &str,
    cancel: &Cancel,
) -> Result<PlanRows, QueryError> {
    let (tx, rx) = async_channel::bounded(16);
    let run = async {
        let run = runner.stream_statement(sql, 0, BATCH_ROWS, &tx, cancel).await;
        drop(tx);
        run
    };
    let collect = async {
        let mut plan: Option<PlanRows> = None;
        let mut sets = Vec::new();
        while let Ok(event) = rx.recv().await {
            match event {
                ScriptEvent::Meta { result_index, columns, .. } if columns.iter().any(|c| c.name == column) => {
                    sets.push(result_index);
                    let names = || columns.iter().map(|c| c.name.clone()).collect();
                    plan.get_or_insert_with(|| PlanRows { columns: names(), rows: Vec::new() });
                }
                ScriptEvent::Rows { result_index, chunk } if sets.contains(&result_index) => {
                    let rows = &mut plan.as_mut().expect("opened by its Meta").rows;
                    for r in 0..chunk.rows() {
                        rows.push((0..chunk.columns()).map(|c| chunk.cell(r, c).to_value()).collect());
                    }
                }
                _ => {}
            }
        }
        plan
    };
    let (run, plan) = tokio::join!(run, collect);
    match (run.error, plan) {
        (Some(error), _) => Err(error),
        (None, Some(rows)) => Ok(rows),
        (None, None) => Err(QueryError::message("the server returned no plan")),
    }
}

// Stops at the first failing statement. Result indexes keep counting across statements.
pub(crate) async fn run_script<R: StatementRunner>(
    runner: &mut R,
    statements: &[String],
    sink: &Sink,
    cancel: &Cancel,
) -> Result<usize, QueryError> {
    runner.set_reporting(true);
    let result = run_statements(runner, statements, sink, cancel).await;
    runner.set_reporting(false);
    result
}

async fn run_statements<R: StatementRunner>(
    runner: &mut R,
    statements: &[String],
    sink: &Sink,
    cancel: &Cancel,
) -> Result<usize, QueryError> {
    let driver = runner.driver();
    let mut next_index = 0;
    for stmt in statements {
        if cancel.is_cancelled() {
            let error = QueryError::cancelled();
            emit(
                sink,
                ScriptEvent::Result(Box::new(StatementResult {
                    result_index: next_index,
                    statement: stmt.clone(),
                    error: Some(error.clone()),
                    ..Default::default()
                })),
            )
            .await;
            return Err(error);
        }
        if let Some(request) = detect_plan_request(&driver, stmt) {
            let error = run_plan(runner, &driver, stmt, &request.sql, request.analyze, next_index, sink, cancel).await;
            next_index += 1;
            if let Some(error) = error {
                return Err(error);
            }
            continue;
        }
        let run = runner.stream_statement(stmt, next_index, BATCH_ROWS, sink, cancel).await;
        next_index += run.sets;
        if let Some(error) = run.error {
            return Err(error);
        }
    }
    Ok(next_index)
}

// Sends the normalized plan instead of rows. Output the parsers don't recognize falls back to the
// engine's own rows.
#[allow(clippy::too_many_arguments)]
async fn run_plan<R: StatementRunner>(
    runner: &mut R,
    driver: &DriverType,
    stmt: &str,
    explain_sql: &str,
    analyze: bool,
    index: usize,
    sink: &Sink,
    cancel: &Cancel,
) -> Option<QueryError> {
    let started = Instant::now();
    let res = match buffered(runner, explain_sql, cancel).await {
        Ok(res) => res,
        Err(error) => {
            emit(
                sink,
                ScriptEvent::Result(Box::new(StatementResult {
                    result_index: index,
                    statement: stmt.into(),
                    error: Some(error.clone()),
                    ..Default::default()
                })),
            )
            .await;
            return Some(error);
        }
    };
    match parse_plan(driver, stmt, explain_sql, analyze, &res.plan_rows()) {
        Ok(mut plan) => {
            plan.duration_ms = started.elapsed().as_millis() as i64;
            emit(
                sink,
                ScriptEvent::Result(Box::new(StatementResult {
                    result_index: index,
                    statement: stmt.into(),
                    plan: Some(plan),
                    ..Default::default()
                })),
            )
            .await;
        }
        Err(_) => {
            let (columns, statement) = (res.columns.clone(), stmt.into());
            let meta = ScriptEvent::Meta { result_index: index, statement_start: index, columns, statement };
            emit(sink, meta).await;
            let summary = res.summary.clone();
            if res.rows() > 0 {
                emit(sink, ScriptEvent::Rows { result_index: index, chunk: Arc::new(res.chunk) }).await;
            }
            emit(
                sink,
                ScriptEvent::Result(Box::new(StatementResult {
                    result_index: index,
                    statement: stmt.into(),
                    summary,
                    ..Default::default()
                })),
            )
            .await;
        }
    }
    None
}

pub(crate) fn summary_for_rows(columns: &[ColumnMeta], rows: usize, started: Instant) -> ResultSummary {
    ResultSummary {
        columns: columns.iter().map(|c| c.name.clone()).collect(),
        column_types: columns.iter().map(|c| c.type_name.clone()).collect(),
        row_count: rows as i64,
        duration_ms: started.elapsed().as_millis() as i64,
        ..Default::default()
    }
}

pub(crate) fn summary_for_exec(affected: u64, started: Instant) -> ResultSummary {
    ResultSummary {
        affected_rows: affected as i64,
        duration_ms: started.elapsed().as_millis() as i64,
        message: format!("{affected} row(s) affected"),
        ..Default::default()
    }
}

// After any of these the session re-checks its transaction state.
pub(crate) fn touches_transaction(stmt: &str) -> bool {
    matches!(
        first_keyword(strip_leading_comments(stmt)).as_str(),
        "BEGIN"
            | "START"
            | "COMMIT"
            | "END"
            | "ROLLBACK"
            | "ABORT"
            | "PREPARE"
            | "SAVEPOINT"
            | "RELEASE"
            | "SET"
            | "CALL"
            | "DO"
    )
}

#[cfg(test)]
mod tests {
    use barsql_sql::SHOWPLAN_COLUMN;

    use super::*;
    use crate::ChunkBuilder;

    // STATISTICS XML on a two-statement batch: each statement's rows, then its plan.
    struct Measured;

    impl StatementRunner for Measured {
        fn driver(&self) -> DriverType {
            DriverType::SqlServer
        }

        async fn stream_statement(&mut self, _: &str, first: usize, _: usize, sink: &Sink, _: &Cancel) -> StatementRun {
            let sets = [("id", "1"), (SHOWPLAN_COLUMN, "<a/>"), ("n", "2"), (SHOWPLAN_COLUMN, "<b/>")];
            for (i, (name, value)) in sets.into_iter().enumerate() {
                let columns: Arc<[ColumnMeta]> = vec![ColumnMeta { name: name.into(), ..Default::default() }].into();
                let meta = ScriptEvent::Meta {
                    result_index: first + i,
                    statement_start: first,
                    columns,
                    statement: "".into(),
                };
                emit(sink, meta).await;
                let mut builder = ChunkBuilder::new(1, 1);
                builder.push_text(|s| s.push_str(value));
                builder.end_row();
                emit(sink, ScriptEvent::Rows { result_index: first + i, chunk: Arc::new(builder.finish()) }).await;
            }
            StatementRun { sets: sets.len(), error: None }
        }
    }

    #[tokio::test]
    async fn a_measured_batch_keeps_every_statements_plan() {
        let plan = plan_set(&mut Measured, "SELECT 1; SELECT 2", SHOWPLAN_COLUMN, &Cancel::new()).await.unwrap();
        assert_eq!(plan.columns, [SHOWPLAN_COLUMN]);
        assert_eq!(plan.rows, [vec![Value::Text("<a/>".into())], vec![Value::Text("<b/>".into())]]);
    }
}
