use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use barsql_core::TableStructure;
use barsql_core::schema::primary_keys;
use barsql_core::{
    ColumnInfo, ConnectionConfig, ConnectionStatus, ConstraintInfo, DatabaseInfo, DriverType, FunctionList, IndexInfo,
    ObjectKind, ObjectRef, QueryError, ReferencingKey, RoutineInfo, Row, RowDelete, RowUpdate, SchemaInfo,
    TableDataRequest, TableInfo, TableSize, TriggerInfo, Value,
};
use barsql_sql::dml::{build_insert, build_insert_with, build_table_select};
use barsql_sql::{
    ExplainStrategy, PlanRows, READ_ONLY_ERROR, assert_read_only, quote_ident, table_ref, validate_table_filter,
};
use mysql_async::prelude::Queryable;

use crate::clickhouse::{ChEngine, ChOptions, ChSession};
use crate::dump::{DumpQuery, dump_query};
use crate::event::{ScriptEvent, Sink, StatementResult};
use crate::mssql::{MsEngine, MsOptions, MsSession};
use crate::mysql::{MyConnectOptions, MyEngine, MySession};
use crate::postgres::{PgConnectOptions, PgEngine, PgSession};
use crate::script::{Buffered, StatementRunner};
use crate::sqlite::{SqliteConnectOptions, SqliteEngine, SqliteSession};
use crate::turso::{TursoEngine, TursoOptions, TursoSession};
use crate::{Cancel, ChunkBuilder, ResultChunk};

// Postgres' invalid_catalog_name, MySQL's ER_BAD_DB_ERROR, ClickHouse's UNKNOWN_DATABASE, SQL Server's "Cannot open
// database".
pub fn is_missing_database(error: &QueryError) -> bool {
    matches!(error.code.as_str(), "3D000" | "1049" | "81" | "4060")
}

// The connection's port, or the engine's default for 0.
pub(crate) fn port_or(port: i64, default: u16) -> Result<u16, QueryError> {
    if port == 0 {
        return Ok(default);
    }
    u16::try_from(port).map_err(|_| QueryError::message(format!("invalid port {port}")))
}

// A pool for Postgres, MySQL and SQL Server, a single connection for SQLite, an HTTP client for Turso and
// ClickHouse.
#[derive(Clone)]
pub enum Engine {
    Postgres(Arc<PgEngine>),
    MySql(Arc<MyEngine>),
    Sqlite(Arc<SqliteEngine>),
    Turso(Arc<TursoEngine>),
    ClickHouse(Arc<ChEngine>),
    SqlServer(Arc<MsEngine>),
}

// One per editor tab, import or transaction.
pub enum Session {
    Postgres(Box<PgSession>),
    MySql(Box<MySession>),
    Sqlite(SqliteSession),
    Turso(Box<TursoSession>),
    ClickHouse(Box<ChSession>),
    SqlServer(Box<MsSession>),
}

#[derive(Debug, Clone)]
pub struct TableQuery {
    pub sql: String,
    pub schema: String,
    pub columns: Vec<ColumnInfo>,
    pub primary_keys: Vec<String>,
}

macro_rules! dispatch {
    ($self:expr, $engine:ident => $body:expr) => {
        match $self {
            Engine::Postgres($engine) => $body,
            Engine::MySql($engine) => $body,
            Engine::Sqlite($engine) => $body,
            Engine::Turso($engine) => $body,
            Engine::ClickHouse($engine) => $body,
            Engine::SqlServer($engine) => $body,
        }
    };
}

macro_rules! dispatch_session {
    ($self:expr, $session:ident => $body:expr) => {
        match $self {
            Session::Postgres($session) => $body,
            Session::MySql($session) => $body,
            Session::Sqlite($session) => $body,
            Session::Turso($session) => $body,
            Session::ClickHouse($session) => $body,
            Session::SqlServer($session) => $body,
        }
    };
}

impl Engine {
    pub(crate) async fn connect_inner(cfg: &ConnectionConfig) -> Result<Self, QueryError> {
        Self::connect_in_zone(cfg, jiff::tz::TimeZone::system()).await
    }

    // Only Postgres uses `local`, to render timestamptz values.
    pub(crate) async fn connect_in_zone_inner(
        cfg: &ConnectionConfig,
        local: jiff::tz::TimeZone,
    ) -> Result<Self, QueryError> {
        crate::tls::install_default_provider();
        let mut cfg = cfg.clone();
        cfg.normalize();
        cfg.validate().map_err(QueryError::message)?;
        Ok(match cfg.driver {
            DriverType::Postgres => {
                let mut options = PgConnectOptions::from_config(&cfg)?;
                options.local = local;
                Self::Postgres(PgEngine::connect(options).await?)
            }
            DriverType::MySql => Self::MySql(MyEngine::connect(MyConnectOptions::from_config(&cfg)?).await?),
            DriverType::Sqlite => Self::Sqlite(SqliteEngine::connect(SqliteConnectOptions::from_config(&cfg)).await?),
            DriverType::Turso => Self::Turso(TursoEngine::connect(TursoOptions::from_config(&cfg)?).await?),
            DriverType::ClickHouse => Self::ClickHouse(ChEngine::connect(ChOptions::from_config(&cfg)?).await?),
            DriverType::SqlServer => Self::SqlServer(MsEngine::connect(MsOptions::from_config(&cfg)?).await?),
            DriverType::Other(_) | DriverType::Unset => {
                return Err(QueryError::message(format!("unsupported driver: {}", cfg.driver)));
            }
        })
    }

    pub(crate) async fn test_inner(cfg: &ConnectionConfig) -> Result<(), QueryError> {
        let engine = Self::connect(cfg).await?;
        let result = engine.ping().await;
        engine.close().await;
        result
    }

    // Falls back to databases every server has when the configured one is empty or missing.
    pub(crate) async fn databases_inner(cfg: &ConnectionConfig) -> Result<Vec<String>, QueryError> {
        let mut cfg = cfg.clone();
        cfg.normalize();
        let caps = cfg.driver.capabilities();
        if !caps.database_picker {
            return Err(QueryError::message(format!("{} has no databases to list", cfg.driver)));
        }
        let fallbacks = caps.database_fallbacks;
        let typed = Some(cfg.database.clone()).filter(|d| !d.is_empty());
        let mut missing = None;
        // MySQL would connect to the browse schema instead of the database.
        cfg.schema.clear();
        for database in typed.into_iter().chain(fallbacks.iter().map(|d| d.to_string())) {
            cfg.database = database;
            let listed = async {
                let engine = Self::connect(&cfg).await?;
                let listed = engine.list_databases().await;
                engine.close().await;
                listed
            }
            .await;
            match listed {
                Err(error) if is_missing_database(&error) => missing = Some(error),
                other => return other,
            }
        }
        Err(missing.unwrap_or_else(|| QueryError::message("no database to connect to")))
    }

    pub fn driver(&self) -> DriverType {
        match self {
            Self::Postgres(_) => DriverType::Postgres,
            Self::MySql(_) => DriverType::MySql,
            Self::Sqlite(_) => DriverType::Sqlite,
            Self::Turso(_) => DriverType::Turso,
            Self::ClickHouse(_) => DriverType::ClickHouse,
            Self::SqlServer(_) => DriverType::SqlServer,
        }
    }

    pub fn read_only(&self) -> bool {
        dispatch!(self, e => e.read_only())
    }

    pub fn default_schema(&self) -> String {
        dispatch!(self, e => e.default_schema().to_string())
    }

    fn schema_or(&self, schema: &str) -> String {
        if schema.is_empty() { self.default_schema() } else { schema.to_string() }
    }

    pub(crate) async fn session_inner(&self) -> Result<Session, QueryError> {
        Ok(match self {
            Self::Postgres(e) => Session::Postgres(Box::new(e.session().await?)),
            Self::MySql(e) => Session::MySql(Box::new(e.session().await?)),
            Self::Sqlite(e) => Session::Sqlite(e.session().await?),
            Self::Turso(e) => Session::Turso(Box::new(e.session().await?)),
            Self::ClickHouse(e) => Session::ClickHouse(Box::new(e.session().await?)),
            Self::SqlServer(e) => Session::SqlServer(Box::new(e.session().await?)),
        })
    }

    // Only for SQL the app generates, since the connection goes back to the pool.
    pub(crate) async fn pooled_session_inner(&self) -> Result<Session, QueryError> {
        match self {
            Self::Postgres(e) => Ok(Session::Postgres(Box::new(e.pooled_session().await?))),
            Self::ClickHouse(e) => Ok(Session::ClickHouse(Box::new(e.pooled_session().await?))),
            Self::SqlServer(e) => Ok(Session::SqlServer(Box::new(e.pooled_session().await?))),
            Self::MySql(_) | Self::Sqlite(_) | Self::Turso(_) => self.session().await,
        }
    }

    pub(crate) async fn close_inner(&self) {
        match self {
            Self::Postgres(e) => e.close(),
            Self::SqlServer(e) => e.close(),
            Self::MySql(e) => e.close().await,
            Self::Sqlite(_) | Self::Turso(_) | Self::ClickHouse(_) => {}
        }
    }

    pub(crate) async fn ping_inner(&self) -> Result<(), QueryError> {
        let mut session = self.session().await?;
        session.buffered("SELECT 1", &Cancel::new()).await.map(|_| ())
    }

    pub(crate) async fn connection_info_inner(&self) -> Result<ConnectionStatus, QueryError> {
        dispatch!(self, e => e.connection_info().await)
    }

    pub(crate) async fn round_trip_inner(&self) -> Result<Option<Duration>, QueryError> {
        Ok(Some(match self {
            Engine::Postgres(e) => e.round_trip().await?,
            Engine::MySql(e) => e.round_trip().await?,
            Engine::SqlServer(e) => e.round_trip().await?,
            Engine::ClickHouse(e) => e.round_trip().await?,
            Engine::Turso(e) => e.round_trip().await?,
            Engine::Sqlite(_) => return Ok(None),
        }))
    }

    pub(crate) async fn list_schemas_inner(&self) -> Result<Vec<SchemaInfo>, QueryError> {
        dispatch!(self, e => e.list_schemas().await)
    }

    pub(crate) async fn list_tables_inner(&self, schema: &str) -> Result<Vec<TableInfo>, QueryError> {
        dispatch!(self, e => e.list_tables(schema).await)
    }

    pub(crate) async fn list_columns_inner(&self, schema: &str, table: &str) -> Result<Vec<ColumnInfo>, QueryError> {
        dispatch!(self, e => e.list_columns(schema, table).await)
    }

    // ClickHouse keeps no foreign keys.
    pub(crate) async fn referencing_keys_inner(
        &self,
        schema: &str,
        table: &str,
    ) -> Result<Vec<ReferencingKey>, QueryError> {
        match self {
            Engine::Postgres(e) => e.referencing_keys(schema, table).await,
            Engine::MySql(e) => e.referencing_keys(schema, table).await,
            Engine::SqlServer(e) => e.referencing_keys(schema, table).await,
            Engine::Sqlite(e) => e.referencing_keys(schema, table).await,
            Engine::Turso(e) => e.referencing_keys(schema, table).await,
            Engine::ClickHouse(_) => Ok(Vec::new()),
        }
    }

    // SQLite and Turso keep no figures short of counting every row.
    pub(crate) async fn table_sizes_inner(&self, schema: &str) -> Result<HashMap<String, TableSize>, QueryError> {
        match self {
            Engine::Postgres(e) => e.table_sizes(schema).await,
            Engine::MySql(e) => e.table_sizes(schema).await,
            Engine::SqlServer(e) => e.table_sizes(schema).await,
            Engine::ClickHouse(e) => e.table_sizes(schema).await,
            Engine::Sqlite(_) | Engine::Turso(_) => Ok(HashMap::new()),
        }
    }

    pub(crate) async fn list_indexes_inner(&self, schema: &str, table: &str) -> Result<Vec<IndexInfo>, QueryError> {
        dispatch!(self, e => e.list_indexes(schema, table).await)
    }

    pub(crate) async fn list_constraints_inner(
        &self,
        schema: &str,
        table: &str,
    ) -> Result<Vec<ConstraintInfo>, QueryError> {
        dispatch!(self, e => e.list_constraints(schema, table).await)
    }

    pub(crate) async fn table_structure_inner(&self, schema: &str, table: &str) -> Result<TableStructure, QueryError> {
        dispatch!(self, e => e.table_structure(schema, table).await)
    }

    pub(crate) async fn list_triggers_inner(&self, schema: &str, table: &str) -> Result<Vec<TriggerInfo>, QueryError> {
        dispatch!(self, e => e.list_triggers(schema, table).await)
    }

    pub(crate) async fn list_routines_inner(&self, schema: &str) -> Result<Vec<RoutineInfo>, QueryError> {
        dispatch!(self, e => e.list_routines(schema).await)
    }

    // Every schema at once, built-ins included where the server lists them.
    pub(crate) async fn list_functions_inner(&self) -> Result<FunctionList, QueryError> {
        dispatch!(self, e => e.list_functions().await)
    }

    // Reads the catalog only, so it stays available on read-only connections.
    pub(crate) async fn object_ddl_inner(&self, object: &ObjectRef) -> Result<String, QueryError> {
        if object.name.is_empty() {
            return Err(QueryError::message("object name is required"));
        }
        dispatch!(self, e => e.object_ddl(object).await)
    }

    pub(crate) async fn list_databases_inner(&self) -> Result<Vec<String>, QueryError> {
        match self {
            Self::Postgres(e) => e.list_databases().await,
            Self::MySql(e) => Ok(e.list_schemas().await?.into_iter().map(|s| s.name).collect()),
            Self::ClickHouse(e) => e.list_databases().await,
            Self::SqlServer(e) => e.list_databases().await,
            Self::Sqlite(_) | Self::Turso(_) => Ok(Vec::new()),
        }
    }

    pub(crate) async fn database_list_inner(&self) -> Result<Vec<DatabaseInfo>, QueryError> {
        match self {
            Self::Postgres(e) => e.database_list().await,
            Self::MySql(e) => e.database_list().await,
            Self::ClickHouse(e) => e.database_list().await,
            Self::SqlServer(e) => e.database_list().await,
            Self::Sqlite(_) | Self::Turso(_) => Ok(Vec::new()),
        }
    }

    pub(crate) async fn database_sizes_inner(&self) -> Result<HashMap<String, u64>, QueryError> {
        match self {
            Self::Postgres(e) => e.database_sizes().await,
            Self::MySql(e) => e.database_sizes().await,
            Self::ClickHouse(e) => e.database_sizes().await,
            Self::SqlServer(e) => e.database_sizes().await,
            Self::Sqlite(_) | Self::Turso(_) => Ok(HashMap::new()),
        }
    }

    pub(crate) async fn dump_query_inner(&self, schema: &str, table: &str) -> Result<DumpQuery, QueryError> {
        let schema = self.schema_or(schema);
        let driver = self.driver();
        let (columns, target) = match self {
            Self::Postgres(e) => (e.dump_columns(&schema, table).await?, table_ref(&driver, &schema, table)),
            Self::MySql(e) => (e.dump_columns(&schema, table).await?, quote_ident(&driver, table)),
            Self::Sqlite(e) => (e.dump_columns(table).await?, quote_ident(&driver, table)),
            Self::Turso(e) => (e.dump_columns(table).await?, quote_ident(&driver, table)),
            Self::ClickHouse(e) => (e.dump_columns(&schema, table).await?, quote_ident(&driver, table)),
            Self::SqlServer(e) => (e.dump_columns(&schema, table).await?, table_ref(&driver, &schema, table)),
        };
        if columns.is_empty() {
            return Err(QueryError::message(format!("table {table} not found")));
        }
        dump_query(&driver, &table_ref(&driver, &schema, table), &target, &columns).map_err(QueryError::message)
    }

    // Postgres returns its foreign keys separately, to add after the rows. The other engines' files turn FK
    // checks off instead.
    pub(crate) async fn backup_ddl_inner(
        &self,
        schema: &str,
        table: &str,
    ) -> Result<(String, Vec<String>), QueryError> {
        let schema = self.schema_or(schema);
        match self {
            Self::Postgres(e) => e.table_ddl(&schema, table, true).await,
            Self::SqlServer(e) => e.table_ddl(&schema, table, true).await,
            _ => {
                let object =
                    ObjectRef { schema, name: table.to_string(), kind: ObjectKind::Table, ..Default::default() };
                Ok((self.object_ddl(&object).await?, Vec::new()))
            }
        }
    }

    // Validated even on writable connections so the filter can never escape the WHERE clause.
    pub(crate) async fn table_query_inner(&self, req: &TableDataRequest) -> Result<TableQuery, QueryError> {
        validate_table_filter(&self.driver(), &req.filter).map_err(QueryError::message)?;
        let schema = self.schema_or(&req.schema);
        let columns = self.list_columns(&schema, &req.table).await?;
        self.table_query_over(req, columns)
    }

    // A later page of a table whose columns the caller already read, without reading the catalog again.
    pub fn table_query_over(&self, req: &TableDataRequest, columns: Vec<ColumnInfo>) -> Result<TableQuery, QueryError> {
        validate_table_filter(&self.driver(), &req.filter).map_err(QueryError::message)?;
        let schema = self.schema_or(&req.schema);
        let pks = primary_keys(&columns);
        let sql = build_table_select(&self.driver(), &schema, req, &columns, &pks);
        Ok(TableQuery { sql, schema, columns, primary_keys: pks })
    }

    pub(crate) async fn update_row_inner(&self, update: &RowUpdate) -> Result<(), QueryError> {
        self.update_rows(std::slice::from_ref(update)).await
    }

    // A failure keeps the rows already updated.
    pub(crate) async fn update_rows_inner(&self, updates: &[RowUpdate]) -> Result<(), QueryError> {
        self.require_writable()?;
        if updates.is_empty() {
            return Ok(());
        }
        let mut session = self.pooled_session().await?;
        let mut catalog: Option<(String, String, Vec<ColumnInfo>)> = None;
        for update in updates {
            let schema = self.schema_or(&update.schema);
            if !catalog.as_ref().is_some_and(|(s, t, _)| *s == schema && *t == update.table) {
                catalog =
                    Some((schema.clone(), update.table.clone(), self.list_columns(&schema, &update.table).await?));
            }
            let Some((_, _, columns)) = &catalog else { unreachable!("read above") };
            session.update_row(&schema, update, columns).await?;
        }
        Ok(())
    }

    // A statement per batch of keys. A failure keeps the batches already deleted.
    pub(crate) async fn delete_rows_inner(&self, delete: &RowDelete) -> (i64, Option<QueryError>) {
        if let Err(err) = self.require_writable() {
            return (0, Some(err));
        }
        let schema = self.schema_or(&delete.schema);
        let columns = match self.list_columns(&schema, &delete.table).await {
            Ok(columns) => columns,
            Err(err) => return (0, Some(err)),
        };
        let pks = primary_keys(&columns);
        if pks.is_empty() {
            return (0, Some(QueryError::message("table has no primary key")));
        }
        let mut session = match self.pooled_session().await {
            Ok(session) => session,
            Err(err) => return (0, Some(err)),
        };
        let mut total = 0;
        let keys: Vec<&Row> = delete.primary_keys.iter().collect();
        for keys in keys.chunks(crate::sources::key_batch(0, &columns)) {
            match session.delete_keys(&schema, &delete.table, keys, &columns).await {
                Ok(n) => total += n as i64,
                Err(err) => return (total, Some(err)),
            }
        }
        (total, None)
    }

    // A table's deletes and updates in one transaction, batched like a result's. Returns the deletes that found no row.
    pub(crate) async fn apply_table_edits_inner(
        &self,
        delete: &RowDelete,
        updates: &[RowUpdate],
    ) -> Result<i64, QueryError> {
        self.require_writable()?;
        if delete.primary_keys.is_empty() && updates.is_empty() {
            return Ok(0);
        }
        let schema = self.schema_or(&delete.schema);
        if updates.iter().any(|u| u.table != delete.table || self.schema_or(&u.schema) != schema) {
            return Err(QueryError::message("edits for more than one table"));
        }
        let columns = self.list_columns(&schema, &delete.table).await?;
        if primary_keys(&columns).is_empty() {
            return Err(QueryError::message("table has no primary key"));
        }
        let delete = RowDelete { schema: schema.clone(), ..delete.clone() };
        let updates: Vec<RowUpdate> =
            updates.iter().map(|u| RowUpdate { schema: schema.clone(), ..u.clone() }).collect();
        self.pooled_session().await?.apply_row_edits(&delete, &updates, &columns).await
    }

    // Returns the stored row with defaults and computed columns, like Postgres RETURNING *.
    pub(crate) async fn insert_row_inner(&self, schema: &str, table: &str, values: &Row) -> Result<Row, QueryError> {
        self.require_writable()?;
        let driver = self.driver();
        match self {
            Self::Postgres(_) => {
                let schema = self.schema_or(schema);
                let sql = postgres_insert_sql(&schema, table, values)?;
                let mut session = self.pooled_session().await?;
                let res = session.buffered(&format!("{sql} RETURNING *"), &Cancel::new()).await?;
                Ok(first_row(&res))
            }
            // The catalog comes first, to find the BIT columns, whose values need converting.
            Self::MySql(engine) => {
                let schema = self.schema_or(schema);
                let cols = self.list_columns(&schema, table).await?;
                let (sql, args) = build_insert(&driver, &schema, table, values, &cols).map_err(QueryError::message)?;
                let mut session = engine.session().await?;
                session.execute_params(&sql, &args).await?;
                let id = session.conn().last_insert_id().unwrap_or(0);
                if id == 0 {
                    return Ok(Row::new());
                }
                // The id is the AUTO_INCREMENT column's, which the catalog marks as the identity.
                let Some(identity) = cols.into_iter().find(|c| c.is_identity) else {
                    return Ok(Row::from([("id".to_string(), Value::Int(id as i64))]));
                };
                match reselect_mysql(&mut session, &schema, table, &identity.name, id as i64).await {
                    Some(row) => Ok(row),
                    None => Ok(Row::from([(identity.name, Value::Int(id as i64))])),
                }
            }
            // A table with triggers takes no plain OUTPUT (error 334), so an identity key finds the row instead, in
            // the same scope as the insert.
            Self::SqlServer(engine) => {
                let schema = self.schema_or(schema);
                let cols = self.list_columns(&schema, table).await.unwrap_or_default();
                let (sql, args) = build_insert(&driver, &schema, table, values, &cols).map_err(QueryError::message)?;
                let (output, _) = build_insert_with(&driver, &schema, table, values, &cols, Some("OUTPUT INSERTED.*"))
                    .map_err(QueryError::message)?;
                let mut session = engine.session().await?;
                match session.query_params(&output, &args).await {
                    Ok(res) => Ok(first_row(&res)),
                    Err(error) if error.code == "334" => {
                        let Some(pk) = cols.iter().find(|c| c.is_primary && c.is_identity) else {
                            session.execute_params(&sql, &args).await?;
                            return Ok(Row::new());
                        };
                        let target = table_ref(&driver, &schema, table);
                        let reselect = format!(
                            "{sql}; SELECT * FROM {target} WHERE {} = SCOPE_IDENTITY()",
                            quote_ident(&driver, &pk.name)
                        );
                        Ok(first_row(&session.query_params(&reselect, &args).await?))
                    }
                    Err(error) => Err(error),
                }
            }
            // No RETURNING and no unique keys to look the row up by, so the view reloads instead.
            Self::ClickHouse(_) => {
                let schema = self.schema_or(schema);
                let (sql, args) = build_insert(&driver, &schema, table, values, &[]).map_err(QueryError::message)?;
                self.execute_params(&sql, &args).await?;
                Ok(Row::new())
            }
            // libSQL has RETURNING, so the stored row comes back with the insert.
            Self::Turso(engine) => {
                let cols = self.list_columns(schema, table).await.unwrap_or_default();
                let (sql, args) = build_insert(&driver, schema, table, values, &cols).map_err(QueryError::message)?;
                let mut session = engine.session().await?;
                let res = session.buffered_params(&format!("{sql} RETURNING *"), &args).await?;
                Ok(first_row(&res))
            }
            // The rowid finds the stored row. An insert through a view's trigger or into a WITHOUT ROWID table leaves
            // last_insert_rowid at an earlier insert's, so those rows are looked up by what was written.
            Self::Sqlite(engine) => {
                let cols = self.list_columns(schema, table).await.unwrap_or_default();
                let (sql, args) = build_insert(&driver, schema, table, values, &cols).map_err(QueryError::message)?;
                let params: Vec<rusqlite::types::Value> = args.iter().map(crate::sqlite::lite_value).collect();
                let name = table.to_string();
                let rowid = engine
                    .with_conn(move |conn| {
                        conn.execute(&sql, rusqlite::params_from_iter(params.iter()))
                            .map_err(|err| crate::sqlite::lite_error(&err))?;
                        // An unqualified name finds a temp table first, as the INSERT did.
                        let has_rowid = conn.query_row(
                            "SELECT type <> 'view' AND NOT wr FROM pragma_table_list(?1) ORDER BY schema = 'temp' DESC",
                            [&name],
                            |r| r.get::<_, bool>(0),
                        );
                        Ok(has_rowid.unwrap_or(false).then(|| conn.last_insert_rowid()))
                    })
                    .await?;
                let filters = match (rowid, rowid_name(&cols)) {
                    (Some(rowid), Some(name)) => vec![format!("{name} = {rowid}")],
                    _ => sqlite_written_filters(&cols, values),
                };
                let sql = format!(
                    "SELECT * FROM {} WHERE {} LIMIT 1",
                    table_ref(&driver, schema, table),
                    filters.join(" AND ")
                );
                let mut session = self.session().await?;
                Ok(session.buffered(&sql, &Cancel::new()).await.map(|res| first_row(&res)).unwrap_or_default())
            }
        }
    }

    // Parameters can't change the statement, but the read-only gate still applies.
    pub(crate) async fn execute_params_inner(&self, sql: &str, params: &[Value]) -> Result<u64, QueryError> {
        if self.read_only() {
            assert_read_only(&self.driver(), sql).map_err(QueryError::message)?;
        }
        self.session().await?.execute_params(sql, params).await
    }

    fn require_writable(&self) -> Result<(), QueryError> {
        if self.read_only() { Err(QueryError::message(READ_ONLY_ERROR)) } else { Ok(()) }
    }
}

impl Session {
    pub fn driver(&self) -> DriverType {
        dispatch_session!(self, s => s.driver())
    }

    pub fn read_only(&self) -> bool {
        dispatch_session!(self, s => s.read_only())
    }

    // Repeats the app's gate for read-only sessions. Internal `buffered` queries aren't user SQL and skip it.
    fn assert_allowed(&self, sql: &str) -> Result<(), QueryError> {
        if self.read_only() { assert_read_only(&self.driver(), sql).map_err(QueryError::message) } else { Ok(()) }
    }

    pub(crate) async fn run_script_inner(
        &mut self,
        statements: &[String],
        sink: &Sink,
        cancel: &Cancel,
    ) -> Result<usize, QueryError> {
        if let Some((stmt, error)) = statements.iter().find_map(|s| self.assert_allowed(s).err().map(|e| (s, e))) {
            let result = StatementResult { statement: stmt.clone(), error: Some(error.clone()), ..Default::default() };
            crate::event::emit(sink, ScriptEvent::Result(Box::new(result))).await;
            return Err(error);
        }
        dispatch_session!(self, s => s.run_script(statements, sink, cancel).await)
    }

    // One statement as typed, no plan detection. For table pages and helpers.
    pub(crate) async fn stream_inner(&mut self, sql: &str, sink: &Sink, cancel: &Cancel) -> Result<(), QueryError> {
        self.assert_allowed(sql)?;
        let run =
            dispatch_session!(self, s => s.stream_statement(sql, 0, crate::event::BATCH_ROWS, sink, cancel).await);
        if let Self::Sqlite(s) = self {
            s.release();
        }
        match run.error {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    pub(crate) async fn buffered_inner(&mut self, sql: &str, cancel: &Cancel) -> Result<Buffered, QueryError> {
        dispatch_session!(self, s => s.buffered(sql, cancel).await)
    }

    pub(crate) async fn plan_rows_inner(
        &mut self,
        strategy: &ExplainStrategy,
        cancel: &Cancel,
    ) -> Result<PlanRows, QueryError> {
        // SQLite's session gives the file's one connection back afterwards, as its `buffered` does.
        if let Self::Sqlite(s) = self {
            return s.plan_rows(strategy, cancel).await;
        }
        dispatch_session!(self, s => crate::script::plan_rows(s, strategy, cancel).await)
    }

    pub(crate) async fn execute_params_inner(&mut self, sql: &str, params: &[Value]) -> Result<u64, QueryError> {
        dispatch_session!(self, s => s.execute_params(sql, params).await)
    }

    pub(crate) async fn begin_inner(&mut self) -> Result<(), QueryError> {
        dispatch_session!(self, s => s.begin().await)
    }

    pub(crate) async fn commit_inner(&mut self) -> Result<(), QueryError> {
        dispatch_session!(self, s => s.commit().await)
    }

    pub(crate) async fn rollback_inner(&mut self) -> Result<(), QueryError> {
        dispatch_session!(self, s => s.rollback().await)
    }

    pub fn in_transaction(&self) -> bool {
        dispatch_session!(self, s => s.in_transaction())
    }

    pub fn is_broken(&self) -> bool {
        dispatch_session!(self, s => s.is_broken())
    }
}

pub(crate) fn row_not_found(key: &Row) -> QueryError {
    let key: Vec<String> =
        key.iter().map(|(column, value)| format!("{column} = {}", crate::lite::literal(value))).collect();
    QueryError::message(format!(
        "no row matches {}; it may have been changed or deleted since it was loaded",
        key.join(", ")
    ))
}

fn first_row(res: &Buffered) -> Row {
    if res.rows() == 0 {
        return Row::new();
    }
    res.columns.iter().enumerate().map(|(i, c)| (c.name.clone(), res.chunk.cell(0, i).to_value())).collect()
}

// Inlined literals, not parameters, so RETURNING comes back as server text instead of binary.
fn postgres_insert_sql(schema: &str, table: &str, values: &Row) -> Result<String, QueryError> {
    if values.is_empty() {
        return Err(QueryError::message("no column values provided"));
    }
    let driver = DriverType::Postgres;
    let cols: Vec<String> = values.keys().map(|c| quote_ident(&driver, c)).collect();
    let literals: Vec<String> = values.values().map(crate::postgres::pg_literal).collect();
    Ok(format!(
        "INSERT INTO {} ({}) VALUES ({})",
        table_ref(&driver, schema, table),
        cols.join(", "),
        literals.join(", ")
    ))
}

// The first of SQLite's names for the rowid that no column has taken.
fn rowid_name(cols: &[ColumnInfo]) -> Option<&'static str> {
    ["rowid", "_rowid_", "oid"].into_iter().find(|name| !cols.iter().any(|c| c.name.eq_ignore_ascii_case(name)))
}

// A WITHOUT ROWID table's key is unique and NOT NULL, so when fully written it alone finds the row. IS matches NULLs.
fn sqlite_written_filters(cols: &[ColumnInfo], values: &Row) -> Vec<String> {
    let keys = primary_keys(cols);
    let keyed = !keys.is_empty() && keys.iter().all(|key| values.contains_key(key));
    values
        .iter()
        .filter(|(col, _)| !keyed || keys.contains(col))
        .map(|(col, value)| format!("{} IS {}", quote_ident(&DriverType::Sqlite, col), crate::lite::literal(value)))
        .collect()
}

// Goes through a prepared statement, so values arrive in the binary protocol.
async fn reselect_mysql(session: &mut MySession, schema: &str, table: &str, column: &str, id: i64) -> Option<Row> {
    let driver = DriverType::MySql;
    let sql = format!(
        "SELECT * FROM {} WHERE {} = ? LIMIT 1",
        table_ref(&driver, schema, table),
        quote_ident(&driver, column)
    );
    let zone = session.time_zone().clone();
    let mut result = session.conn().exec_iter(sql, vec![mysql_async::Value::Int(id)]).await.ok()?;
    let columns = result.columns()?;
    let decoders: Vec<crate::mysql::Decoder> = columns.iter().map(crate::mysql::Decoder::for_column).collect();
    let rows: Vec<mysql_async::Row> = result.collect().await.ok()?;
    let row = rows.first()?;
    let mut builder = ChunkBuilder::new(columns.len(), 1);
    for (i, decoder) in decoders.iter().enumerate() {
        match row.as_ref(i) {
            Some(value) => crate::mysql::push_binary_value(value, decoder, &zone, &mut builder),
            None => builder.push_null(),
        }
    }
    builder.end_row();
    let chunk: ResultChunk = builder.finish();
    Some(columns.iter().enumerate().map(|(i, c)| (c.name_str().into_owned(), chunk.cell(0, i).to_value())).collect())
}
