// Boxed, so the engines' async code compiles once here, not again in every code unit that awaits it.

use std::collections::HashMap;
use std::time::Duration;

use barsql_core::{
    ColumnInfo, ConnectionConfig, ConnectionStatus, ConstraintInfo, DatabaseInfo, FunctionList, IndexInfo, ObjectRef,
    QueryError, ReferencingKey, RoutineInfo, Row, RowDelete, RowUpdate, SchemaInfo, TableDataRequest, TableInfo,
    TableSize, TableStructure, TriggerInfo, Value,
};
use barsql_sql::{ExplainStrategy, PlanRows};
use futures_util::future::BoxFuture;

use crate::dump::DumpQuery;
use crate::event::Sink;
use crate::script::Buffered;
use crate::{Cancel, ColumnMeta, Engine, ResultSources, Session, TableQuery};

impl Engine {
    pub fn connect(cfg: &ConnectionConfig) -> BoxFuture<'_, Result<Self, QueryError>> {
        Box::pin(Self::connect_inner(cfg))
    }

    pub fn connect_in_zone(
        cfg: &ConnectionConfig,
        local: jiff::tz::TimeZone,
    ) -> BoxFuture<'_, Result<Self, QueryError>> {
        Box::pin(Self::connect_in_zone_inner(cfg, local))
    }

    pub fn test(cfg: &ConnectionConfig) -> BoxFuture<'_, Result<(), QueryError>> {
        Box::pin(Self::test_inner(cfg))
    }

    pub fn databases(cfg: &ConnectionConfig) -> BoxFuture<'_, Result<Vec<String>, QueryError>> {
        Box::pin(Self::databases_inner(cfg))
    }

    pub fn session(&self) -> BoxFuture<'_, Result<Session, QueryError>> {
        Box::pin(self.session_inner())
    }

    pub fn pooled_session(&self) -> BoxFuture<'_, Result<Session, QueryError>> {
        Box::pin(self.pooled_session_inner())
    }

    pub fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(self.close_inner())
    }

    pub fn ping(&self) -> BoxFuture<'_, Result<(), QueryError>> {
        Box::pin(self.ping_inner())
    }

    pub fn connection_info(&self) -> BoxFuture<'_, Result<ConnectionStatus, QueryError>> {
        Box::pin(self.connection_info_inner())
    }

    pub fn round_trip(&self) -> BoxFuture<'_, Result<Option<Duration>, QueryError>> {
        Box::pin(self.round_trip_inner())
    }

    pub fn list_schemas(&self) -> BoxFuture<'_, Result<Vec<SchemaInfo>, QueryError>> {
        Box::pin(self.list_schemas_inner())
    }

    pub fn list_tables<'a>(&'a self, schema: &'a str) -> BoxFuture<'a, Result<Vec<TableInfo>, QueryError>> {
        Box::pin(self.list_tables_inner(schema))
    }

    pub fn list_columns<'a>(
        &'a self,
        schema: &'a str,
        table: &'a str,
    ) -> BoxFuture<'a, Result<Vec<ColumnInfo>, QueryError>> {
        Box::pin(self.list_columns_inner(schema, table))
    }

    pub fn referencing_keys<'a>(
        &'a self,
        schema: &'a str,
        table: &'a str,
    ) -> BoxFuture<'a, Result<Vec<ReferencingKey>, QueryError>> {
        Box::pin(self.referencing_keys_inner(schema, table))
    }

    pub fn table_sizes<'a>(&'a self, schema: &'a str) -> BoxFuture<'a, Result<HashMap<String, TableSize>, QueryError>> {
        Box::pin(self.table_sizes_inner(schema))
    }

    pub fn list_indexes<'a>(
        &'a self,
        schema: &'a str,
        table: &'a str,
    ) -> BoxFuture<'a, Result<Vec<IndexInfo>, QueryError>> {
        Box::pin(self.list_indexes_inner(schema, table))
    }

    pub fn list_constraints<'a>(
        &'a self,
        schema: &'a str,
        table: &'a str,
    ) -> BoxFuture<'a, Result<Vec<ConstraintInfo>, QueryError>> {
        Box::pin(self.list_constraints_inner(schema, table))
    }

    pub fn table_structure<'a>(
        &'a self,
        schema: &'a str,
        table: &'a str,
    ) -> BoxFuture<'a, Result<TableStructure, QueryError>> {
        Box::pin(self.table_structure_inner(schema, table))
    }

    pub fn list_triggers<'a>(
        &'a self,
        schema: &'a str,
        table: &'a str,
    ) -> BoxFuture<'a, Result<Vec<TriggerInfo>, QueryError>> {
        Box::pin(self.list_triggers_inner(schema, table))
    }

    pub fn list_routines<'a>(&'a self, schema: &'a str) -> BoxFuture<'a, Result<Vec<RoutineInfo>, QueryError>> {
        Box::pin(self.list_routines_inner(schema))
    }

    pub fn list_functions(&self) -> BoxFuture<'_, Result<FunctionList, QueryError>> {
        Box::pin(self.list_functions_inner())
    }

    pub fn object_ddl<'a>(&'a self, object: &'a ObjectRef) -> BoxFuture<'a, Result<String, QueryError>> {
        Box::pin(self.object_ddl_inner(object))
    }

    pub fn list_databases(&self) -> BoxFuture<'_, Result<Vec<String>, QueryError>> {
        Box::pin(self.list_databases_inner())
    }

    pub fn database_list(&self) -> BoxFuture<'_, Result<Vec<DatabaseInfo>, QueryError>> {
        Box::pin(self.database_list_inner())
    }

    pub fn database_sizes(&self) -> BoxFuture<'_, Result<HashMap<String, u64>, QueryError>> {
        Box::pin(self.database_sizes_inner())
    }

    pub fn dump_query<'a>(&'a self, schema: &'a str, table: &'a str) -> BoxFuture<'a, Result<DumpQuery, QueryError>> {
        Box::pin(self.dump_query_inner(schema, table))
    }

    pub fn backup_ddl<'a>(
        &'a self,
        schema: &'a str,
        table: &'a str,
    ) -> BoxFuture<'a, Result<(String, Vec<String>), QueryError>> {
        Box::pin(self.backup_ddl_inner(schema, table))
    }

    pub fn table_query<'a>(&'a self, req: &'a TableDataRequest) -> BoxFuture<'a, Result<TableQuery, QueryError>> {
        Box::pin(self.table_query_inner(req))
    }

    pub fn update_row<'a>(&'a self, update: &'a RowUpdate) -> BoxFuture<'a, Result<(), QueryError>> {
        Box::pin(self.update_row_inner(update))
    }

    pub fn update_rows<'a>(&'a self, updates: &'a [RowUpdate]) -> BoxFuture<'a, Result<(), QueryError>> {
        Box::pin(self.update_rows_inner(updates))
    }

    pub fn delete_rows<'a>(&'a self, delete: &'a RowDelete) -> BoxFuture<'a, (i64, Option<QueryError>)> {
        Box::pin(self.delete_rows_inner(delete))
    }

    pub fn apply_table_edits<'a>(
        &'a self,
        delete: &'a RowDelete,
        updates: &'a [RowUpdate],
    ) -> BoxFuture<'a, Result<i64, QueryError>> {
        Box::pin(self.apply_table_edits_inner(delete, updates))
    }

    pub fn insert_row<'a>(
        &'a self,
        schema: &'a str,
        table: &'a str,
        values: &'a Row,
    ) -> BoxFuture<'a, Result<Row, QueryError>> {
        Box::pin(self.insert_row_inner(schema, table, values))
    }

    pub fn execute_params<'a>(&'a self, sql: &'a str, params: &'a [Value]) -> BoxFuture<'a, Result<u64, QueryError>> {
        Box::pin(self.execute_params_inner(sql, params))
    }
}

impl Session {
    pub fn run_script<'a>(
        &'a mut self,
        statements: &'a [String],
        sink: &'a Sink,
        cancel: &'a Cancel,
    ) -> BoxFuture<'a, Result<usize, QueryError>> {
        Box::pin(self.run_script_inner(statements, sink, cancel))
    }

    pub fn stream<'a>(
        &'a mut self,
        sql: &'a str,
        sink: &'a Sink,
        cancel: &'a Cancel,
    ) -> BoxFuture<'a, Result<(), QueryError>> {
        Box::pin(self.stream_inner(sql, sink, cancel))
    }

    pub fn buffered<'a>(&'a mut self, sql: &'a str, cancel: &'a Cancel) -> BoxFuture<'a, Result<Buffered, QueryError>> {
        Box::pin(self.buffered_inner(sql, cancel))
    }

    pub fn plan_rows<'a>(
        &'a mut self,
        strategy: &'a ExplainStrategy,
        cancel: &'a Cancel,
    ) -> BoxFuture<'a, Result<PlanRows, QueryError>> {
        Box::pin(self.plan_rows_inner(strategy, cancel))
    }

    pub fn execute_params<'a>(
        &'a mut self,
        sql: &'a str,
        params: &'a [Value],
    ) -> BoxFuture<'a, Result<u64, QueryError>> {
        Box::pin(self.execute_params_inner(sql, params))
    }

    pub fn begin(&mut self) -> BoxFuture<'_, Result<(), QueryError>> {
        Box::pin(self.begin_inner())
    }

    pub fn commit(&mut self) -> BoxFuture<'_, Result<(), QueryError>> {
        Box::pin(self.commit_inner())
    }

    pub fn rollback(&mut self) -> BoxFuture<'_, Result<(), QueryError>> {
        Box::pin(self.rollback_inner())
    }

    pub fn column_sources<'a>(
        &'a mut self,
        statement: &'a str,
        columns: &'a [ColumnMeta],
        cancel: &'a Cancel,
    ) -> BoxFuture<'a, Result<ResultSources, QueryError>> {
        Box::pin(self.column_sources_inner(statement, columns, cancel))
    }

    pub fn list_columns<'a>(
        &'a mut self,
        engine: &'a Engine,
        schema: &'a str,
        table: &'a str,
    ) -> BoxFuture<'a, Result<Vec<ColumnInfo>, QueryError>> {
        Box::pin(self.list_columns_inner(engine, schema, table))
    }

    pub fn current_database(&mut self) -> BoxFuture<'_, Result<String, QueryError>> {
        Box::pin(self.current_database_inner())
    }

    pub fn apply_row_edits<'a>(
        &'a mut self,
        delete: &'a RowDelete,
        updates: &'a [RowUpdate],
        columns: &'a [ColumnInfo],
    ) -> BoxFuture<'a, Result<i64, QueryError>> {
        Box::pin(self.apply_row_edits_inner(delete, updates, columns))
    }
}
