use std::sync::Arc;
use std::time::Instant;

use barsql_core::{MessageLevel, QueryError, ResultSummary, ServerMessage};
use barsql_sql::QueryPlan;

use crate::script::{StatementRun, summary_for_exec, summary_for_rows};
use crate::{ChunkBuilder, ColumnMeta, ResultChunk};

pub const BATCH_ROWS: usize = 5000;
// Per statement. Past it, messages are only counted.
pub const MAX_MESSAGES: usize = 1000;

// Every result set ends with a Result. A plan statement sends just one Result, carrying the plan and no rows.
// Messages can come before their statement's Result, in more than one event, or after it: MySQL's arrive once
// the statement is done.
#[derive(Debug)]
pub enum ScriptEvent {
    // `statement` is the text its Result will carry, so the rows can be traced to a table while they stream.
    // `statement_start` is the result_index of its statement's first result: a SQL Server batch gives several.
    Meta { result_index: usize, statement_start: usize, columns: Arc<[ColumnMeta]>, statement: String },
    Rows { result_index: usize, chunk: Arc<ResultChunk> },
    // `dropped` counts the messages past MAX_MESSAGES since the last event.
    Messages { result_index: usize, messages: Vec<ServerMessage>, dropped: usize },
    Result(Box<StatementResult>),
}

#[derive(Debug, Clone, Default)]
pub struct StatementResult {
    pub result_index: usize,
    pub statement: String,
    pub summary: Option<ResultSummary>,
    pub plan: Option<QueryPlan>,
    pub error: Option<QueryError>,
}

pub type Sink = async_channel::Sender<ScriptEvent>;

pub(crate) async fn emit(sink: &Sink, event: ScriptEvent) {
    let _ = sink.send(event).await;
}

// One statement's messages as they arrive, kept up to MAX_MESSAGES.
#[derive(Debug, Default)]
pub(crate) struct MessageBuffer {
    pending: Vec<ServerMessage>,
    sent: usize,
    dropped: usize,
}

impl MessageBuffer {
    pub(crate) fn push(&mut self, message: ServerMessage) {
        if self.sent + self.pending.len() < MAX_MESSAGES {
            self.pending.push(message);
        } else {
            self.dropped += 1;
        }
    }

    // For the next statement.
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }

    // What arrived since the last call, as an event for `result_index`.
    pub(crate) fn take(&mut self, result_index: usize) -> Option<ScriptEvent> {
        if self.pending.is_empty() && self.dropped == 0 {
            return None;
        }
        let messages = std::mem::take(&mut self.pending);
        self.sent += messages.len();
        Some(ScriptEvent::Messages { result_index, messages, dropped: std::mem::take(&mut self.dropped) })
    }
}

// BarSQL's own notes on how it ran a statement, sent before its Result.
pub(crate) async fn emit_notes(sink: &Sink, result_index: usize, notes: Vec<String>) {
    if !notes.is_empty() {
        let messages = notes.into_iter().map(|note| ServerMessage::new(MessageLevel::Warning, note)).collect();
        emit(sink, ScriptEvent::Messages { result_index, messages, dropped: 0 }).await;
    }
}

// One statement's result as it streams in, for engines that read rows themselves. `K` is how each column is read.
pub(crate) struct Streaming<'s, K> {
    pub(crate) index: usize,
    pub(crate) stmt: &'s str,
    batch_rows: usize,
    sink: &'s Sink,
    started: Instant,
    columns: Option<Arc<[ColumnMeta]>>,
    kinds: Vec<K>,
    builder: ChunkBuilder,
    rows: usize,
}

impl<'s, K> Streaming<'s, K> {
    pub(crate) fn new(index: usize, stmt: &'s str, batch_rows: usize, sink: &'s Sink) -> Self {
        Self {
            index,
            stmt,
            batch_rows,
            sink,
            started: Instant::now(),
            columns: None,
            kinds: Vec::new(),
            builder: ChunkBuilder::new(0, 1),
            rows: 0,
        }
    }

    pub(crate) fn width(&self) -> usize {
        self.kinds.len()
    }

    pub(crate) async fn begin(&mut self, columns: Vec<ColumnMeta>, kind: impl Fn(&ColumnMeta) -> K) {
        self.kinds = columns.iter().map(kind).collect();
        self.builder = ChunkBuilder::new(columns.len(), self.batch_rows.min(1024));
        let columns: Arc<[ColumnMeta]> = columns.into();
        let (result_index, statement) = (self.index, self.stmt.into());
        let meta =
            ScriptEvent::Meta { result_index, statement_start: result_index, columns: columns.clone(), statement };
        let _ = self.sink.send(meta).await;
        self.columns = Some(columns);
    }

    // `push` writes the cell of column `i`.
    pub(crate) async fn row(&mut self, mut push: impl FnMut(usize, &K, &mut ChunkBuilder)) {
        for (i, kind) in self.kinds.iter().enumerate() {
            push(i, kind, &mut self.builder);
        }
        self.builder.end_row();
        self.rows += 1;
        if self.builder.rows() >= self.batch_rows {
            self.flush().await;
        }
    }

    async fn flush(&mut self) {
        if self.builder.is_empty() {
            return;
        }
        let width = self.kinds.len();
        let full = std::mem::replace(&mut self.builder, ChunkBuilder::new(width, self.batch_rows.min(1024)));
        let _ = self.sink.send(ScriptEvent::Rows { result_index: self.index, chunk: Arc::new(full.finish()) }).await;
    }

    pub(crate) async fn end(&mut self, affected: u64, notes: Vec<String>, error: Option<QueryError>) -> StatementRun {
        self.flush().await;
        let summary = match &self.columns {
            Some(columns) => Some(summary_for_rows(columns, self.rows, self.started)),
            None if error.is_none() => Some(summary_for_exec(affected, self.started)),
            None => None,
        };
        emit_notes(self.sink, self.index, notes).await;
        let result = StatementResult {
            result_index: self.index,
            statement: self.stmt.into(),
            summary,
            error: error.clone(),
            ..Default::default()
        };
        let _ = self.sink.send(ScriptEvent::Result(Box::new(result))).await;
        StatementRun { sets: 1, error }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_statement_keeps_its_first_messages_and_counts_the_rest() {
        let mut buffer = MessageBuffer::default();
        assert!(buffer.take(0).is_none());
        for n in 0..MAX_MESSAGES - 1 {
            buffer.push(ServerMessage::new(MessageLevel::Notice, n.to_string()));
        }
        let Some(ScriptEvent::Messages { messages, dropped: 0, .. }) = buffer.take(3) else { panic!() };
        assert_eq!(messages.len(), MAX_MESSAGES - 1);
        for _ in 0..3 {
            buffer.push(ServerMessage::new(MessageLevel::Warning, "w"));
        }
        let Some(ScriptEvent::Messages { result_index: 3, messages, dropped: 2 }) = buffer.take(3) else { panic!() };
        assert_eq!(messages.len(), 1);
        buffer.reset();
        buffer.push(ServerMessage::new(MessageLevel::Info, "next statement"));
        assert!(matches!(buffer.take(4), Some(ScriptEvent::Messages { dropped: 0, .. })));
    }
}
