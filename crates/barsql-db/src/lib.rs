#![allow(clippy::result_large_err)]

mod boxed;
mod cancel;
pub mod clickhouse;
pub mod display;
mod dump;
mod engine;
mod event;
pub(crate) mod http;
pub mod lite;
pub mod mssql;
pub mod mysql;
mod pool;
pub mod postgres;
pub mod result;
mod script;
mod sources;
pub mod sqlite;
pub mod ssh;
pub mod structure;
mod temporal;
pub mod tls;
pub mod turso;

pub use barsql_core::QueryError;
pub use cancel::{Cancel, join_error};
pub use dump::DumpQuery;
pub use engine::{Engine, Session, TableQuery, is_missing_database};
pub use event::{BATCH_ROWS, MAX_MESSAGES, ScriptEvent, Sink, StatementResult};
pub use result::{Cell, CellKind, ChunkBuilder, ColumnMeta, ColumnOrigin, ResultChunk, ResultSet};
pub use script::{Buffered, StatementRun};
pub use sources::{ColumnSource, ResultSources};
