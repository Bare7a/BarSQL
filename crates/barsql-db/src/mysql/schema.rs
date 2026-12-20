use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use barsql_core::{Check, ForeignKey, Identity, PrimaryKey, RefAction, StructColumn, StructIndex, TableStructure};
use barsql_core::{
    ColumnInfo, ConnectionStatus, ConstraintInfo, DatabaseInfo, DriverType, FunctionInfo, FunctionKind, FunctionList,
    FunctionSignature, IndexInfo, ObjectKind, ObjectRef, QueryError, ReferencingKey, RoutineInfo, SchemaInfo,
    TableInfo, TableSize, TriggerInfo,
};
use barsql_sql::ddl::{render_constraint, render_create_index, terminate_statement, unsupported_ddl};
use barsql_sql::structure::check_body;
use barsql_sql::{enum_values, qualified_table, quote_ident, quote_ident_list, quote_literal};
use mysql_async::prelude::Queryable;
use mysql_async::{Params, Row, Value as MyValue, params};

use super::{MyEngine, my_error};
use crate::dump::DumpColumn;

const MY: DriverType = DriverType::MySql;
const SYSTEM_SCHEMAS: &[&str] = &["information_schema", "performance_schema", "mysql", "sys"];

pub(super) fn text(row: &Row, i: usize) -> Option<String> {
    match row.as_ref(i)? {
        MyValue::NULL => None,
        MyValue::Bytes(bytes) => Some(String::from_utf8_lossy(bytes).into_owned()),
        MyValue::Int(v) => Some(v.to_string()),
        MyValue::UInt(v) => Some(v.to_string()),
        other => Some(other.as_sql(true).trim_matches('\'').to_string()),
    }
}

fn string(row: &Row, i: usize) -> String {
    text(row, i).unwrap_or_default()
}

impl MyEngine {
    async fn rows(self: &Arc<Self>, sql: &str, params: impl Into<Params>) -> Result<Vec<Row>, QueryError> {
        let mut lease = self.catalog_lease().await?;
        lease.conn.exec(sql, params.into()).await.map_err(my_error)
    }

    async fn text_rows(self: &Arc<Self>, sql: &str) -> Result<(Vec<String>, Vec<Row>), QueryError> {
        let mut lease = self.catalog_lease().await?;
        let mut result = lease.conn.query_iter(sql).await.map_err(my_error)?;
        let columns =
            result.columns().map(|cols| cols.iter().map(|c| c.name_str().into_owned()).collect()).unwrap_or_default();
        let rows = result.collect::<Row>().await.map_err(my_error)?;
        Ok((columns, rows))
    }

    pub async fn connection_info(self: &Arc<Self>) -> Result<ConnectionStatus, QueryError> {
        let (_, rows) = self.text_rows("SELECT DATABASE(), CURRENT_USER(), VERSION()").await?;
        let row = rows.first().ok_or_else(|| QueryError::message("no rows in result set"))?;
        let database = text(row, 0).ok_or_else(|| QueryError::message("no database selected"))?;
        let schema = if self.options.schema.is_empty() { database.clone() } else { self.options.schema.clone() };
        Ok(ConnectionStatus {
            connected: true,
            database,
            schema,
            user: string(row, 1),
            host: self.options.host.clone(),
            version: string(row, 2),
        })
    }

    // Timed from after get_conn, which may open a connection while the pool resets the one just returned.
    pub async fn round_trip(self: &Arc<Self>) -> Result<Duration, QueryError> {
        let mut lease = self.catalog_lease().await?;
        let started = Instant::now();
        lease.conn.ping().await.map_err(my_error)?;
        Ok(started.elapsed())
    }

    pub async fn list_schemas(self: &Arc<Self>) -> Result<Vec<SchemaInfo>, QueryError> {
        let (_, rows) = self.text_rows("SHOW DATABASES").await?;
        Ok(rows
            .iter()
            .map(|r| string(r, 0))
            .filter(|name| !SYSTEM_SCHEMAS.contains(&name.to_lowercase().as_str()))
            .map(|name| SchemaInfo { name })
            .collect())
    }

    // SHOW DATABASES lists only what the login may use.
    pub async fn database_list(self: &Arc<Self>) -> Result<Vec<DatabaseInfo>, QueryError> {
        let (_, rows) = self.text_rows("SHOW DATABASES").await?;
        let info = |name: String| {
            let system = SYSTEM_SCHEMAS.contains(&name.to_lowercase().as_str());
            DatabaseInfo { name, can_connect: true, system }
        };
        Ok(rows.iter().map(|r| info(string(r, 0))).collect())
    }

    pub async fn database_sizes(self: &Arc<Self>) -> Result<HashMap<String, u64>, QueryError> {
        let (_, rows) = self
            .text_rows(
                "SELECT TABLE_SCHEMA, CAST(SUM(DATA_LENGTH + INDEX_LENGTH) AS CHAR)
                FROM information_schema.TABLES GROUP BY TABLE_SCHEMA",
            )
            .await?;
        Ok(rows.iter().filter_map(|r| Some((string(r, 0), string(r, 1).parse().ok()?))).collect())
    }

    pub(crate) async fn dump_columns(
        self: &Arc<Self>,
        schema: &str,
        table: &str,
    ) -> Result<Vec<DumpColumn>, QueryError> {
        let rows = self
            .rows(
                "SELECT COLUMN_NAME, DATA_TYPE, COALESCE(GENERATION_EXPRESSION, '')
                FROM information_schema.COLUMNS
                WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ?
                ORDER BY ORDINAL_POSITION",
                vec![schema, table],
            )
            .await?;
        Ok(rows
            .iter()
            .map(|r| DumpColumn {
                name: string(r, 0),
                data_type: string(r, 1),
                generated: !string(r, 2).is_empty(),
                ..Default::default()
            })
            .collect())
    }

    pub async fn list_tables(self: &Arc<Self>, schema: &str) -> Result<Vec<TableInfo>, QueryError> {
        let schema = self.schema_or(schema).to_string();
        let rows = self
            .rows(
                "SELECT TABLE_NAME,
                    CASE TABLE_TYPE
                        WHEN 'BASE TABLE' THEN 'table'
                        WHEN 'VIEW' THEN 'view'
                        ELSE LOWER(TABLE_TYPE)
                    END
                FROM information_schema.TABLES
                WHERE TABLE_SCHEMA = ?
                  AND TABLE_TYPE IN ('BASE TABLE', 'VIEW')
                ORDER BY TABLE_NAME",
                vec![schema.as_str()],
            )
            .await?;
        Ok(rows
            .iter()
            .map(|r| TableInfo { schema: schema.clone(), name: string(r, 0), kind: string(r, 1).to_lowercase() })
            .collect())
    }

    // MariaDB and 5.7 open every table for this view unless TABLE_SCHEMA names one; only MySQL 8 runs the /*!80000 */.
    pub async fn referencing_keys(
        self: &Arc<Self>,
        schema: &str,
        table: &str,
    ) -> Result<Vec<ReferencingKey>, QueryError> {
        let schema = self.schema_or(schema).to_string();
        let rows = self
            .rows(
                "SELECT TABLE_SCHEMA, TABLE_NAME, CONSTRAINT_NAME, COLUMN_NAME, REFERENCED_COLUMN_NAME
                FROM information_schema.KEY_COLUMN_USAGE
                WHERE REFERENCED_TABLE_SCHEMA = ? AND REFERENCED_TABLE_NAME = ?
                    AND (TABLE_SCHEMA = ? /*!80000 OR TRUE */)
                ORDER BY TABLE_SCHEMA, TABLE_NAME, CONSTRAINT_NAME, ORDINAL_POSITION",
                vec![schema.as_str(), table, schema.as_str()],
            )
            .await?;
        Ok(rows
            .iter()
            .map(|r| ReferencingKey {
                schema: string(r, 0),
                table: string(r, 1),
                key: string(r, 2),
                column: string(r, 3),
                referenced_column: string(r, 4),
            })
            .collect())
    }

    // InnoDB's TABLE_ROWS is an estimate, and MySQL 8 caches these columns for up to a day.
    pub async fn table_sizes(self: &Arc<Self>, schema: &str) -> Result<HashMap<String, TableSize>, QueryError> {
        let schema = self.schema_or(schema).to_string();
        let rows = self
            .rows(
                "SELECT TABLE_NAME, TABLE_ROWS, DATA_LENGTH + INDEX_LENGTH
                FROM information_schema.TABLES
                WHERE TABLE_SCHEMA = ? AND TABLE_TYPE = 'BASE TABLE'",
                vec![schema],
            )
            .await?;
        let number = |r: &Row, i: usize| text(r, i).and_then(|v| v.parse().ok());
        Ok(rows.iter().map(|r| (string(r, 0), TableSize { rows: number(r, 1), bytes: number(r, 2) })).collect())
    }

    pub async fn list_columns(self: &Arc<Self>, schema: &str, table: &str) -> Result<Vec<ColumnInfo>, QueryError> {
        let schema = self.schema_or(schema).to_string();
        // All three take the first key by name, so they agree; constants let MariaDB and 5.7 open only this table.
        let first_key = |field: &str| {
            format!(
                "COALESCE((
                    SELECT k.{field} FROM information_schema.KEY_COLUMN_USAGE k
                    WHERE k.TABLE_SCHEMA = :schema AND k.TABLE_NAME = :table AND k.COLUMN_NAME = c.COLUMN_NAME
                        AND k.REFERENCED_TABLE_NAME IS NOT NULL
                    ORDER BY k.CONSTRAINT_NAME
                    LIMIT 1
                ), '')"
            )
        };
        let sql = format!(
            "SELECT c.COLUMN_NAME, c.DATA_TYPE, c.IS_NULLABLE, COALESCE(c.COLUMN_DEFAULT, ''), c.COLUMN_KEY,
                {}, {}, {},
                c.EXTRA, c.COLUMN_TYPE,
                c.ORDINAL_POSITION = 1 AND EXISTS (
                    SELECT 1 FROM information_schema.TABLE_CONSTRAINTS tc
                    WHERE tc.TABLE_SCHEMA = :schema AND tc.TABLE_NAME = :table AND tc.CONSTRAINT_TYPE = 'CHECK'
                ),
                {}
            FROM information_schema.COLUMNS c
            WHERE c.TABLE_SCHEMA = :schema AND c.TABLE_NAME = :table
            ORDER BY c.ORDINAL_POSITION",
            first_key("REFERENCED_TABLE_NAME"),
            first_key("REFERENCED_COLUMN_NAME"),
            first_key("CONSTRAINT_NAME"),
            first_key("REFERENCED_TABLE_SCHEMA"),
        );
        let rows = self.rows(&sql, params! { "schema" => &schema, "table" => table }).await?;
        // Checks come from the DDL, since MySQL's CHECK_CONSTRAINTS doesn't say which table each is on. Read only for a
        // table that has some.
        let ddl = match rows.first().is_some_and(|r| string(r, 10) == "1") {
            false => String::new(),
            true => {
                let show = format!("SHOW CREATE TABLE {}", qualified_table(&MY, &schema, table));
                self.show_create(&show, "Create Table").await.unwrap_or_default()
            }
        };
        let checks = enum_values::ddl_checks(&ddl, &MY);
        Ok(rows
            .iter()
            .map(|r| {
                let name = string(r, 0);
                let foreign_table = string(r, 5);
                // auto_increment, or VIRTUAL/STORED/PERSISTENT GENERATED. MySQL also tags an expression default
                // DEFAULT_GENERATED, and that column still takes values.
                let extra = string(r, 8).to_lowercase().replace("default_generated", "");
                let mut values = enum_values::from_type(&string(r, 9), &MY);
                if values.is_empty() {
                    values = enum_values::from_checks(&name, &checks, &MY);
                }
                ColumnInfo {
                    name,
                    data_type: string(r, 1),
                    is_nullable: string(r, 2).eq_ignore_ascii_case("YES"),
                    default_val: string(r, 3),
                    is_primary: string(r, 4) == "PRI",
                    is_foreign: !foreign_table.is_empty(),
                    foreign_schema: ColumnInfo::other_schema(&schema, string(r, 11)),
                    foreign_table,
                    foreign_column: string(r, 6),
                    foreign_key: string(r, 7),
                    is_identity: extra.contains("auto_increment"),
                    is_computed: extra.contains("generated"),
                    enum_values: values,
                }
            })
            .collect())
    }

    pub async fn list_indexes(self: &Arc<Self>, schema: &str, table: &str) -> Result<Vec<IndexInfo>, QueryError> {
        let schema = self.schema_or(schema).to_string();
        let rows = self
            .rows(
                "SELECT INDEX_NAME, NON_UNIQUE, INDEX_TYPE, COLUMN_NAME
                FROM information_schema.STATISTICS
                WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ?
                ORDER BY INDEX_NAME, SEQ_IN_INDEX",
                vec![schema.as_str(), table],
            )
            .await?;
        let mut out: Vec<IndexInfo> = Vec::new();
        for r in &rows {
            let name = string(r, 0);
            if !out.iter().any(|idx| idx.name == name) {
                out.push(IndexInfo {
                    is_primary: name == "PRIMARY",
                    is_unique: string(r, 1) == "0",
                    method: string(r, 2).to_lowercase(),
                    name: name.clone(),
                    schema: schema.clone(),
                    table: table.to_string(),
                    columns: Vec::new(),
                });
            }
            if let (Some(column), Some(idx)) = (text(r, 3), out.iter_mut().find(|idx| idx.name == name)) {
                idx.columns.push(column);
            }
        }
        Ok(out)
    }

    pub async fn list_constraints(
        self: &Arc<Self>,
        schema: &str,
        table: &str,
    ) -> Result<Vec<ConstraintInfo>, QueryError> {
        let schema = self.schema_or(schema).to_string();
        let rows = self
            .rows(
                "SELECT tc.CONSTRAINT_NAME, tc.CONSTRAINT_TYPE,
                    kcu.COLUMN_NAME, kcu.REFERENCED_TABLE_NAME, kcu.REFERENCED_COLUMN_NAME
                FROM information_schema.TABLE_CONSTRAINTS tc
                LEFT JOIN information_schema.KEY_COLUMN_USAGE kcu
                    ON kcu.CONSTRAINT_SCHEMA = tc.CONSTRAINT_SCHEMA
                    AND kcu.CONSTRAINT_NAME = tc.CONSTRAINT_NAME
                    AND kcu.TABLE_NAME = tc.TABLE_NAME
                    AND tc.CONSTRAINT_TYPE IN ('PRIMARY KEY', 'UNIQUE', 'FOREIGN KEY')
                    AND (kcu.REFERENCED_TABLE_NAME IS NULL) = (tc.CONSTRAINT_TYPE <> 'FOREIGN KEY')
                WHERE tc.TABLE_SCHEMA = ? AND tc.TABLE_NAME = ?
                ORDER BY tc.CONSTRAINT_TYPE, tc.CONSTRAINT_NAME, kcu.ORDINAL_POSITION",
                vec![schema.as_str(), table],
            )
            .await?;
        let rows = rows.iter().map(|r| (string(r, 0), string(r, 1), text(r, 2), string(r, 3), text(r, 4)));
        let mut out = group_constraints(rows, &schema, table);
        let clauses = self.check_clauses(&schema, table).await;
        for c in out.iter_mut().filter(|c| c.kind == "CHECK") {
            if let Some(clause) = clauses.get(&c.name) {
                c.definition = format!("CHECK {clause}");
            }
        }
        Ok(out)
    }

    // CHECK_CONSTRAINTS only exists on MySQL 8.0.16+ and MariaDB 10.2.22+, so a failure means no clauses. MariaDB
    // names them per table, and only it has the TABLE_NAME column.
    async fn check_clauses(self: &Arc<Self>, schema: &str, table: &str) -> HashMap<String, String> {
        let select = "SELECT CONSTRAINT_NAME, CHECK_CLAUSE FROM information_schema.CHECK_CONSTRAINTS";
        let rows = match self
            .rows(&format!("{select} WHERE CONSTRAINT_SCHEMA = ? AND TABLE_NAME = ?"), vec![schema, table])
            .await
        {
            Ok(rows) => rows,
            Err(_) => {
                self.rows(&format!("{select} WHERE CONSTRAINT_SCHEMA = ?"), vec![schema]).await.unwrap_or_default()
            }
        };
        rows.iter().map(|r| (string(r, 0), string(r, 1))).collect()
    }

    pub async fn list_triggers(self: &Arc<Self>, schema: &str, table: &str) -> Result<Vec<TriggerInfo>, QueryError> {
        let schema = self.schema_or(schema).to_string();
        let rows = self
            .rows(
                "SELECT TRIGGER_NAME, ACTION_TIMING, EVENT_MANIPULATION
                FROM information_schema.TRIGGERS
                WHERE TRIGGER_SCHEMA = ? AND EVENT_OBJECT_TABLE = ?
                ORDER BY TRIGGER_NAME",
                vec![schema.as_str(), table],
            )
            .await?;
        Ok(rows
            .iter()
            .map(|r| TriggerInfo {
                name: string(r, 0),
                schema: schema.clone(),
                table: table.to_string(),
                timing: string(r, 1).to_uppercase(),
                events: string(r, 2).to_uppercase(),
            })
            .collect())
    }

    // Args stay empty because MySQL has no overloading.
    pub async fn list_routines(self: &Arc<Self>, schema: &str) -> Result<Vec<RoutineInfo>, QueryError> {
        let schema = self.schema_or(schema).to_string();
        let rows = self
            .rows(
                "SELECT ROUTINE_NAME, ROUTINE_TYPE, COALESCE(DTD_IDENTIFIER, '')
                FROM information_schema.ROUTINES
                WHERE ROUTINE_SCHEMA = ?
                ORDER BY ROUTINE_TYPE, ROUTINE_NAME",
                vec![schema.as_str()],
            )
            .await?;
        Ok(rows
            .iter()
            .map(|r| {
                let procedure = string(r, 1).eq_ignore_ascii_case("PROCEDURE");
                RoutineInfo {
                    name: string(r, 0),
                    schema: schema.clone(),
                    kind: if procedure { ObjectKind::Procedure } else { ObjectKind::Function },
                    return_type: if procedure { String::new() } else { string(r, 2) },
                    args: String::new(),
                }
            })
            .collect())
    }

    // Stored functions and procedures only, since MySQL doesn't list its built-ins. The sys schema's helpers count as
    // the server's own and need their schema.
    pub async fn list_functions(self: &Arc<Self>) -> Result<FunctionList, QueryError> {
        let (_, about) = self.text_rows("SELECT VERSION(), DATABASE()").await?;
        let (version, database) = about.first().map(|r| (string(r, 0), string(r, 1))).unwrap_or_default();
        let routines = self
            .rows(
                "SELECT ROUTINE_SCHEMA, ROUTINE_NAME, ROUTINE_TYPE, COALESCE(DTD_IDENTIFIER, ''),
                    COALESCE(ROUTINE_COMMENT, '')
                FROM information_schema.ROUTINES
                WHERE ROUTINE_TYPE IN ('FUNCTION', 'PROCEDURE')
                    AND ROUTINE_SCHEMA NOT IN ('information_schema', 'performance_schema', 'mysql')
                ORDER BY ROUTINE_SCHEMA, ROUTINE_NAME, ROUTINE_TYPE",
                (),
            )
            .await?;
        let params = self
            .rows(
                "SELECT SPECIFIC_SCHEMA, SPECIFIC_NAME, ROUTINE_TYPE, COALESCE(PARAMETER_MODE, ''),
                    COALESCE(PARAMETER_NAME, ''), COALESCE(DTD_IDENTIFIER, '')
                FROM information_schema.PARAMETERS
                WHERE ORDINAL_POSITION > 0
                    AND SPECIFIC_SCHEMA NOT IN ('information_schema', 'performance_schema', 'mysql')
                ORDER BY SPECIFIC_SCHEMA, SPECIFIC_NAME, ROUTINE_TYPE, ORDINAL_POSITION",
                (),
            )
            .await?;
        // A function and a procedure may share a name, and only a procedure's parameters show IN, OUT or INOUT.
        let mut args: HashMap<(String, String, String), Vec<String>> = HashMap::new();
        for r in &params {
            let mode = if string(r, 2) == "PROCEDURE" { string(r, 3) } else { String::new() };
            let arg = format!("{mode} {} {}", string(r, 4), string(r, 5)).trim().to_string();
            args.entry((string(r, 0), string(r, 1), string(r, 2))).or_default().push(arg);
        }
        let functions = routines
            .iter()
            .map(|r| {
                let (schema, name, routine_type) = (string(r, 0), string(r, 1), string(r, 2));
                let procedure = routine_type == "PROCEDURE";
                let args = args.remove(&(schema.clone(), name.clone(), routine_type)).unwrap_or_default().join(", ");
                FunctionInfo {
                    kind: if procedure { FunctionKind::Procedure } else { FunctionKind::Scalar },
                    signatures: vec![FunctionSignature { args, returns: string(r, 3) }],
                    description: string(r, 4),
                    qualified_only: schema != database,
                    source: if schema == "sys" { schema.clone() } else { String::new() },
                    name,
                    schema,
                    ..Default::default()
                }
            })
            .collect();
        Ok(FunctionList { functions, combinators: Vec::new(), mariadb: version.contains("MariaDB") })
    }

    pub async fn object_ddl(self: &Arc<Self>, object: &ObjectRef) -> Result<String, QueryError> {
        let schema = self.schema_or(&object.schema).to_string();
        let qualified = qualified_table(&MY, &schema, &object.name);
        match object.kind {
            ObjectKind::Table => self.show_create(&format!("SHOW CREATE TABLE {qualified}"), "Create Table").await,
            ObjectKind::View => self.show_create(&format!("SHOW CREATE VIEW {qualified}"), "Create View").await,
            // Its DDL column isn't named "Create *", and the row also has a "Created" timestamp.
            ObjectKind::Trigger => {
                self.show_create(&format!("SHOW CREATE TRIGGER {qualified}"), "SQL Original Statement").await
            }
            ObjectKind::Function => {
                self.show_create(&format!("SHOW CREATE FUNCTION {qualified}"), "Create Function").await
            }
            ObjectKind::Procedure => {
                self.show_create(&format!("SHOW CREATE PROCEDURE {qualified}"), "Create Procedure").await
            }
            ObjectKind::Index => self.index_ddl(&schema, object).await,
            ObjectKind::Constraint => self.constraint_ddl(&schema, object).await,
            _ => Err(QueryError::message(unsupported_ddl(&MY, &object.kind))),
        }
    }

    // MySQL has no SHOW CREATE INDEX.
    async fn index_ddl(self: &Arc<Self>, schema: &str, object: &ObjectRef) -> Result<String, QueryError> {
        for idx in self.list_indexes(schema, &object.table).await? {
            if idx.name != object.name {
                continue;
            }
            if idx.is_primary {
                return Ok(format!(
                    "ALTER TABLE {} ADD PRIMARY KEY ({});",
                    qualified_table(&MY, schema, &object.table),
                    quote_ident_list(&MY, &idx.columns)
                ));
            }
            let synth = render_create_index(&MY, &idx);
            if !synth.is_empty() {
                return Ok(synth);
            }
        }
        Err(QueryError::message(format!("index {} not found on {}", object.name, object.table)))
    }

    async fn constraint_ddl(self: &Arc<Self>, schema: &str, object: &ObjectRef) -> Result<String, QueryError> {
        for c in self.list_constraints(schema, &object.table).await? {
            if c.name != object.name {
                continue;
            }
            let clause = render_constraint(&MY, &c);
            if clause.is_empty() {
                break;
            }
            return Ok(format!("ALTER TABLE {}\n    ADD {clause};", qualified_table(&MY, schema, &object.table)));
        }
        Err(QueryError::message(format!("constraint {} not found on {}", object.name, object.table)))
    }

    pub async fn table_structure(self: &Arc<Self>, schema: &str, table: &str) -> Result<TableStructure, QueryError> {
        let schema = self.schema_or(schema).to_string();
        let mariadb = self.is_mariadb().await?;
        let params = || vec![MyValue::from(schema.clone()), MyValue::from(table)];
        let rows = self
            .rows(
                "SELECT c.COLUMN_NAME, c.COLUMN_TYPE, c.IS_NULLABLE, c.COLUMN_DEFAULT, c.EXTRA, c.COLUMN_COMMENT,
                    IF(c.COLLATION_NAME <> t.TABLE_COLLATION, c.COLLATION_NAME, ''), COALESCE(c.GENERATION_EXPRESSION, '')
                FROM information_schema.COLUMNS c
                JOIN information_schema.TABLES t ON t.TABLE_SCHEMA = c.TABLE_SCHEMA AND t.TABLE_NAME = c.TABLE_NAME
                WHERE c.TABLE_SCHEMA = ? AND c.TABLE_NAME = ?
                ORDER BY c.ORDINAL_POSITION",
                params(),
            )
            .await?;
        if rows.is_empty() {
            return Err(QueryError::message(format!("table {table} not found")));
        }
        let columns = rows
            .iter()
            .map(|r| {
                let extra = string(r, 4);
                // ASCII only, so offsets found in `lower` slice `extra` at the same place.
                let lower = extra.to_ascii_lowercase();
                let leftover = ["auto_increment", "default_generated", "virtual generated", "stored generated"]
                    .iter()
                    .fold(lower.clone(), |text, flag| text.replace(flag, ""));
                // The leftover in the server's own spelling, like "on update CURRENT_TIMESTAMP".
                let kept = match leftover.trim() {
                    "" => String::new(),
                    rest => lower.find(rest).map(|at| extra[at..at + rest.len()].to_string()).unwrap_or_default(),
                };
                StructColumn {
                    name: string(r, 0),
                    data_type: string(r, 1),
                    nullable: string(r, 2).eq_ignore_ascii_case("YES"),
                    default: column_default(text(r, 3), &lower, &string(r, 1), mariadb),
                    identity: if lower.contains("auto_increment") { Identity::AutoIncrement } else { Identity::None },
                    comment: string(r, 5),
                    collation: string(r, 6),
                    generated: string(r, 7),
                    extra: kept,
                    ..Default::default()
                }
            })
            .collect();
        let keyed = self
            .rows(
                "SELECT k.CONSTRAINT_NAME, k.COLUMN_NAME, COALESCE(k.REFERENCED_TABLE_SCHEMA, ''),
                    COALESCE(k.REFERENCED_TABLE_NAME, ''), COALESCE(k.REFERENCED_COLUMN_NAME, ''),
                    COALESCE(r.UPDATE_RULE, ''), COALESCE(r.DELETE_RULE, '')
                FROM information_schema.KEY_COLUMN_USAGE k
                LEFT JOIN information_schema.REFERENTIAL_CONSTRAINTS r ON r.CONSTRAINT_SCHEMA = k.CONSTRAINT_SCHEMA
                    AND r.CONSTRAINT_NAME = k.CONSTRAINT_NAME AND r.TABLE_NAME = k.TABLE_NAME
                WHERE k.TABLE_SCHEMA = ? AND k.TABLE_NAME = ?
                    AND (k.CONSTRAINT_NAME = 'PRIMARY' OR k.REFERENCED_TABLE_NAME IS NOT NULL)
                ORDER BY k.CONSTRAINT_NAME, k.ORDINAL_POSITION",
                params(),
            )
            .await?;
        let mut key = Vec::new();
        let mut foreign_keys: Vec<ForeignKey> = Vec::new();
        for r in &keyed {
            let name = string(r, 0);
            if name == "PRIMARY" {
                key.push(string(r, 1));
                continue;
            }
            if foreign_keys.last().is_none_or(|fk| fk.name != name) {
                foreign_keys.push(ForeignKey {
                    name,
                    ref_schema: string(r, 2),
                    ref_table: string(r, 3),
                    on_update: RefAction::parse(&string(r, 5)),
                    on_delete: RefAction::parse(&string(r, 6)),
                    ..Default::default()
                });
            }
            let fk = foreign_keys.last_mut().expect("pushed");
            fk.columns.push(string(r, 1));
            fk.ref_columns.push(string(r, 4));
        }
        let primary_key = (!key.is_empty()).then(|| PrimaryKey { name: String::new(), columns: key });
        let ddl = self
            .show_create(&format!("SHOW CREATE TABLE {}", qualified_table(&MY, &schema, table)), "Create Table")
            .await?;
        let statistics = self
            .rows(
                "SELECT INDEX_NAME, NON_UNIQUE, COLUMN_NAME, INDEX_TYPE, SUB_PART, COLLATION
                FROM information_schema.STATISTICS
                WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? AND INDEX_NAME <> 'PRIMARY'
                ORDER BY INDEX_NAME, SEQ_IN_INDEX",
                params(),
            )
            .await?;
        let mut indexes: Vec<StructIndex> = Vec::new();
        for r in &statistics {
            let name = string(r, 0);
            if foreign_keys.iter().any(|fk| fk.name == name) {
                continue;
            }
            if indexes.last().is_none_or(|index| index.name != name) {
                indexes.push(StructIndex { name: name.clone(), unique: string(r, 1) == "0", ..Default::default() });
            }
            let index = indexes.last_mut().expect("pushed");
            let column = text(r, 2);
            // A functional key part has no column, so the index is shown as SHOW CREATE TABLE writes it.
            if column.is_none() || !plain_key_part(&string(r, 3), text(r, 4), text(r, 5)) {
                index.definition = index_line(&ddl, &name);
            }
            index.columns.extend(column);
        }
        let checks = enum_values::ddl_checks(&ddl, &MY)
            .into_iter()
            .map(|expression| Check { name: check_name(&ddl, expression), expression: check_body(expression) })
            .collect();
        Ok(TableStructure {
            schema,
            name: table.to_string(),
            columns,
            primary_key,
            indexes,
            foreign_keys,
            checks,
            ..Default::default()
        })
    }

    async fn is_mariadb(self: &Arc<Self>) -> Result<bool, QueryError> {
        if let Some(&mariadb) = self.mariadb.get() {
            return Ok(mariadb);
        }
        let (_, version) = self.text_rows("SELECT VERSION()").await?;
        Ok(*self.mariadb.get_or_init(|| version.first().is_some_and(|r| string(r, 0).contains("MariaDB"))))
    }

    async fn show_create(self: &Arc<Self>, stmt: &str, def_column: &str) -> Result<String, QueryError> {
        let (columns, rows) = self.text_rows(stmt).await?;
        let target = column_index(&columns, def_column)
            .ok_or_else(|| QueryError::message(format!("no {def_column:?} column in {stmt}")))?;
        let row = rows.first().ok_or_else(|| QueryError::message(format!("no definition returned by {stmt}")))?;
        Ok(terminate_statement(&string(row, target)))
    }
}

// Skip "Created" in the fallback. It holds a timestamp, not DDL.
fn column_index(columns: &[String], def_column: &str) -> Option<usize> {
    columns.iter().position(|c| c.eq_ignore_ascii_case(def_column)).or_else(|| {
        columns.iter().position(|c| {
            let lower = c.to_lowercase();
            lower.starts_with("create") && lower != "created"
        })
    })
}

// MariaDB gives a default as SQL (NULL for none); MySQL gives a bare literal, or a DEFAULT_GENERATED expression.
fn column_default(value: Option<String>, extra: &str, data_type: &str, mariadb: bool) -> String {
    let Some(value) = value else { return String::new() };
    if mariadb {
        return if value.eq_ignore_ascii_case("NULL") { String::new() } else { value };
    }
    let data_type = data_type.to_ascii_lowercase();
    let timestamp = value.to_ascii_uppercase();
    let current_timestamp = match timestamp.strip_prefix("CURRENT_TIMESTAMP") {
        Some(rest) => rest.is_empty() || (rest.starts_with('(') && rest.ends_with(')')),
        None => false,
    };
    // MySQL 5.7 has no DEFAULT_GENERATED, and BIT defaults come as b'...' literals.
    let temporal = data_type.starts_with("timestamp") || data_type.starts_with("datetime");
    let bits = data_type.starts_with("bit")
        && value
            .strip_prefix("b'")
            .and_then(|v| v.strip_suffix('\''))
            .is_some_and(|v| v.bytes().all(|b| b == b'0' || b == b'1'));
    if (current_timestamp && (temporal || extra.contains("default_generated"))) || bits {
        return value;
    }
    if !extra.contains("default_generated") {
        return quote_literal(&value);
    }
    format!("({value})")
}

// SHOW CREATE TABLE names a check just before it, as CONSTRAINT `name` CHECK (...).
fn check_name(ddl: &str, expression: &str) -> String {
    let at = (expression.as_ptr() as usize).saturating_sub(ddl.as_ptr() as usize).min(ddl.len());
    let head = ddl[..at].trim_end().trim_end_matches('(').trim_end();
    let Some(head) = head.strip_suffix("CHECK").map(str::trim_end) else { return String::new() };
    let Some(head) = head.strip_suffix('`') else { return String::new() };
    head.rfind('`').map(|open| head[open + 1..].replace("``", "`")).unwrap_or_default()
}

// One the editor can rebuild from its column: not FULLTEXT or SPATIAL, no prefix length, not DESC.
fn plain_key_part(index_type: &str, sub_part: Option<String>, collation: Option<String>) -> bool {
    matches!(index_type.to_ascii_uppercase().as_str(), "BTREE" | "HASH" | "")
        && sub_part.is_none()
        && collation.as_deref() != Some("D")
}

type ConstraintRow = (String, String, Option<String>, String, Option<String>);

// Name, type, column, referenced table and column. MariaDB names a CHECK per table, so a key may share its name.
fn group_constraints(rows: impl Iterator<Item = ConstraintRow>, schema: &str, table: &str) -> Vec<ConstraintInfo> {
    let mut out: Vec<ConstraintInfo> = Vec::new();
    for (name, kind, column, ref_table, ref_column) in rows {
        let kind = kind.to_uppercase();
        let at = match out.iter().position(|c| c.name == name && c.kind == kind) {
            Some(at) => at,
            None => {
                out.push(ConstraintInfo {
                    name,
                    schema: schema.to_string(),
                    table: table.to_string(),
                    kind,
                    ref_table,
                    ..Default::default()
                });
                out.len() - 1
            }
        };
        out[at].columns.extend(column);
        out[at].ref_columns.extend(ref_column);
    }
    out
}

fn index_line(ddl: &str, name: &str) -> String {
    let marker = format!("KEY {}", quote_ident(&MY, name));
    ddl.lines()
        .find(|line| line.contains(&marker))
        .map(|line| line.trim().trim_end_matches(',').to_string())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_check_and_a_key_sharing_a_name_stay_apart() {
        let row = |name: &str, kind: &str, column: Option<&str>| {
            (name.to_string(), kind.to_string(), column.map(str::to_string), String::new(), None)
        };
        let rows =
            [row("price", "CHECK", None), row("price", "UNIQUE", Some("price")), row("price", "UNIQUE", Some("id"))];
        let grouped = group_constraints(rows.into_iter(), "shop", "items");
        let kinds: Vec<(&str, &[String])> = grouped.iter().map(|c| (c.kind.as_str(), &c.columns[..])).collect();
        assert_eq!(kinds, [("CHECK", &[][..]), ("UNIQUE", &["price".to_string(), "id".to_string()][..])]);
    }

    #[test]
    fn bit_and_mysql_57_timestamp_defaults_stay_sql() {
        let default =
            |value: &str, extra: &str, data_type: &str| column_default(Some(value.into()), extra, data_type, false);
        assert_eq!(default("b'1'", "", "bit(1)"), "b'1'");
        assert_eq!(default("CURRENT_TIMESTAMP", "on update current_timestamp", "timestamp"), "CURRENT_TIMESTAMP");
        assert_eq!(default("CURRENT_TIMESTAMP(3)", "", "datetime(3)"), "CURRENT_TIMESTAMP(3)");
        assert_eq!(default("CURRENT_TIMESTAMP", "default_generated", "timestamp"), "CURRENT_TIMESTAMP");
        assert_eq!(default("(now() + 1)", "default_generated", "datetime"), "((now() + 1))");
        assert_eq!(default("b'1'", "", "varchar(10)"), "'b''1'''");
        assert_eq!(default("CURRENT_TIMESTAMP", "", "varchar(20)"), "'CURRENT_TIMESTAMP'");
        assert_eq!(default("2020-01-01 00:00:00", "", "timestamp"), "'2020-01-01 00:00:00'");
        assert_eq!(column_default(None, "", "bit(1)", false), "");
    }

    #[test]
    fn only_plain_key_parts_are_editable() {
        assert!(plain_key_part("BTREE", None, Some("A".into())));
        assert!(plain_key_part("HASH", None, None));
        assert!(!plain_key_part("FULLTEXT", None, None));
        assert!(!plain_key_part("SPATIAL", None, Some("A".into())));
        assert!(!plain_key_part("BTREE", Some("10".into()), Some("A".into())));
        assert!(!plain_key_part("BTREE", None, Some("D".into())));
    }

    #[test]
    fn finds_the_definition_column() {
        let cols = |names: &[&str]| names.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(column_index(&cols(&["Table", "Create Table"]), "Create Table"), Some(1));
        assert_eq!(
            column_index(
                &cols(&["Trigger", "sql_mode", "SQL Original Statement", "Created"]),
                "SQL Original Statement"
            ),
            Some(2)
        );
        assert_eq!(column_index(&cols(&["Name", "Created", "Create Thing"]), "Create View"), Some(2));
        assert_eq!(column_index(&cols(&["Name", "Created"]), "Create View"), None);
        assert_eq!(column_index(&cols(&["Table", "Create Table"]), "CREATE TABLE"), Some(1));
        assert_eq!(
            column_index(
                &cols(&["View", "Create View", "character_set_client", "collation_connection"]),
                "Create View"
            ),
            Some(1)
        );
        let procedure = [
            "Procedure",
            "sql_mode",
            "Create Procedure",
            "character_set_client",
            "collation_connection",
            "Database Collation",
        ];
        assert_eq!(column_index(&cols(&procedure), "Create Procedure"), Some(2));
    }
}
