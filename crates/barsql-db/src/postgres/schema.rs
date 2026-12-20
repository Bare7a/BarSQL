use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use barsql_core::schema::primary_keys;
use barsql_core::{Check, ForeignKey, Identity, PrimaryKey, RefAction, StructColumn, StructIndex, TableStructure};
use barsql_core::{
    ColumnInfo, ConnectionStatus, ConstraintInfo, DatabaseInfo, DriverType, FunctionInfo, FunctionKind, FunctionList,
    FunctionSignature, IndexInfo, ObjectKind, ObjectRef, QueryError, ReferencingKey, RoutineInfo, SchemaInfo,
    SqlDialect, TableInfo, TableSize, TriggerInfo,
};
use barsql_sql::ddl::{
    DdlColumn, compose_create_table, join_ddl, render_constraint, terminate_statement, unsupported_ddl,
};
use barsql_sql::structure::check_body;
use barsql_sql::{enum_values, qualified_table, quote_ident, quote_literal_in};
use tokio_postgres::Row;
use tokio_postgres::types::{FromSql, ToSql};

use super::{PgEngine, decode_error, pg_error};
use crate::dump::DumpColumn;

const PG: DriverType = DriverType::Postgres;

// Everything callable in an expression or FROM, minus the functions that only back operators, casts, types,
// aggregates and index methods, and the ones taking or returning pseudo-types no query can supply.
const FUNCTIONS_SQL: &str = "WITH hidden AS (
        SELECT oprcode::oid AS oid FROM pg_catalog.pg_operator
        UNION SELECT castfunc FROM pg_catalog.pg_cast
        UNION SELECT amproc::oid FROM pg_catalog.pg_amproc
        UNION SELECT unnest(ARRAY[aggtransfn, aggfinalfn, aggcombinefn, aggserialfn, aggdeserialfn, aggmtransfn,
            aggminvtransfn, aggmfinalfn]::oid[]) FROM pg_catalog.pg_aggregate
        UNION SELECT unnest(ARRAY[typinput, typoutput, typreceive, typsend, typmodin, typmodout, typanalyze]::oid[])
            FROM pg_catalog.pg_type
    ), pseudo AS (
        SELECT array_agg(oid) AS oids FROM pg_catalog.pg_type
        WHERE typname IN ('internal', 'cstring', 'trigger', 'event_trigger', 'language_handler', 'fdw_handler',
            'index_am_handler', 'tsm_handler', 'table_am_handler')
    )
    SELECT n.nspname::text,
        p.proname::text,
        p.prokind::text,
        p.proretset,
        COALESCE(pg_catalog.pg_get_function_arguments(p.oid), ''),
        COALESCE(pg_catalog.pg_get_function_result(p.oid), ''),
        COALESCE(pg_catalog.obj_description(p.oid, 'pg_proc'), ''),
        COALESCE(x.extname::text, ''),
        n.nspname = ANY (pg_catalog.current_schemas(true))
    FROM pg_catalog.pg_proc p
    JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace
    CROSS JOIN pseudo
    LEFT JOIN pg_catalog.pg_depend d
        ON d.classid = 'pg_catalog.pg_proc'::regclass AND d.objid = p.oid AND d.deptype = 'e'
    LEFT JOIN pg_catalog.pg_extension x ON x.oid = d.refobjid
    WHERE p.prokind IN ('f', 'a', 'w', 'p')
        AND n.nspname <> 'information_schema'
        AND n.nspname !~ '^pg_(toast|temp_)'
        AND p.proname !~ '^(_|binary_upgrade_)'
        AND NOT (p.prorettype = ANY (pseudo.oids) OR p.proargtypes::oid[] && pseudo.oids)
        AND p.oid NOT IN (SELECT oid FROM hidden)
    ORDER BY 1, 2, p.prokind = 'p', 5";

// A Postgres-compatible server can send other types or NULLs here, which fails the read rather than the app.
fn get<'a, T: FromSql<'a>>(row: &'a Row, ix: usize) -> Result<T, QueryError> {
    row.try_get(ix).map_err(|err| decode_error(&err))
}

// A name's overloads can differ in kind: rank is a window function and a hypothetical-set aggregate.
fn overload_kind(a: FunctionKind, b: FunctionKind) -> FunctionKind {
    match (a, b) {
        (FunctionKind::Window, _) | (_, FunctionKind::Window) => FunctionKind::Window,
        (FunctionKind::Aggregate, _) | (_, FunctionKind::Aggregate) => FunctionKind::Aggregate,
        (FunctionKind::Table, FunctionKind::Table) => FunctionKind::Table,
        (FunctionKind::Procedure, FunctionKind::Procedure) => FunctionKind::Procedure,
        _ => FunctionKind::Scalar,
    }
}

impl PgEngine {
    async fn rows(self: &Arc<Self>, sql: &str, params: &[&(dyn ToSql + Sync)]) -> Result<Vec<Row>, QueryError> {
        let mut lease = self.lease().await?;
        lease.broken = true;
        let rows = lease.client().query(sql, params).await;
        lease.broken = false;
        rows.map_err(|err| pg_error(&err))
    }

    // The simple protocol answers in one round trip, where query() prepares first.
    pub async fn round_trip(self: &Arc<Self>) -> Result<Duration, QueryError> {
        let mut lease = self.lease().await?;
        lease.broken = true;
        let started = Instant::now();
        let answered = lease.client().simple_query("SELECT 1").await;
        lease.broken = false;
        answered.map(|_| started.elapsed()).map_err(|err| pg_error(&err))
    }

    pub async fn connection_info(self: &Arc<Self>) -> Result<ConnectionStatus, QueryError> {
        let sql = "SELECT current_database()::text, current_schema()::text, current_user::text,
            current_setting('server_version')";
        let rows = self.rows(sql, &[]).await?;
        let row = rows.first().ok_or_else(|| QueryError::message("no rows in result set"))?;
        Ok(ConnectionStatus {
            connected: true,
            database: get::<Option<String>>(row, 0)?.unwrap_or_default(),
            schema: get::<Option<String>>(row, 1)?.unwrap_or_default(),
            user: get::<Option<String>>(row, 2)?.unwrap_or_default(),
            host: self.options.host.clone(),
            version: get::<Option<String>>(row, 3)?.unwrap_or_default(),
        })
    }

    pub async fn list_databases(self: &Arc<Self>) -> Result<Vec<String>, QueryError> {
        let rows = self
            .rows(
                "SELECT datname::text FROM pg_catalog.pg_database
                WHERE datallowconn AND NOT datistemplate
                ORDER BY datname",
                &[],
            )
            .await?;
        rows.iter().map(|r| get(r, 0)).collect()
    }

    pub async fn database_list(self: &Arc<Self>) -> Result<Vec<DatabaseInfo>, QueryError> {
        let rows = self
            .rows(
                "SELECT datname::text, has_database_privilege(oid, 'CONNECT'), datname = 'postgres'
                FROM pg_catalog.pg_database
                WHERE datallowconn AND NOT datistemplate
                ORDER BY datname",
                &[],
            )
            .await?;
        rows.iter()
            .map(|r| Ok(DatabaseInfo { name: get(r, 0)?, can_connect: get(r, 1)?, system: get(r, 2)? }))
            .collect()
    }

    // pg_database_size fails without CONNECT, and would fail the whole query.
    pub async fn database_sizes(self: &Arc<Self>) -> Result<HashMap<String, u64>, QueryError> {
        let rows = self
            .rows(
                "SELECT datname::text,
                    CASE WHEN has_database_privilege(oid, 'CONNECT') THEN pg_database_size(oid) END
                FROM pg_catalog.pg_database
                WHERE datallowconn AND NOT datistemplate",
                &[],
            )
            .await?;
        let mut sizes = HashMap::new();
        for row in &rows {
            if let Some(size) = get::<Option<i64>>(row, 1)? {
                sizes.insert(get(row, 0)?, size.max(0) as u64);
            }
        }
        Ok(sizes)
    }

    pub(crate) async fn dump_columns(
        self: &Arc<Self>,
        schema: &str,
        table: &str,
    ) -> Result<Vec<DumpColumn>, QueryError> {
        let rows = self
            .rows(
                "SELECT a.attname::text,
                    a.attgenerated <> '',
                    a.attidentity = 'a',
                    pg_catalog.pg_get_serial_sequence(pg_catalog.format('%I.%I', n.nspname, c.relname), a.attname) IS NOT NULL
                FROM pg_catalog.pg_attribute a
                JOIN pg_catalog.pg_class c ON c.oid = a.attrelid
                JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
                WHERE n.nspname = $1 AND c.relname = $2 AND a.attnum > 0 AND NOT a.attisdropped
                ORDER BY a.attnum",
                &[&schema, &table],
            )
            .await?;
        rows.iter()
            .map(|r| {
                Ok(DumpColumn {
                    name: get(r, 0)?,
                    generated: get(r, 1)?,
                    identity_always: get(r, 2)?,
                    serial: get(r, 3)?,
                    ..Default::default()
                })
            })
            .collect()
    }

    // Fully qualified to pg_catalog, so search_path is irrelevant here. Only pg_ itself is reserved for system
    // schemas, and in a LIKE its _ would match any letter, hiding pgboss and the like.
    pub async fn list_schemas(self: &Arc<Self>) -> Result<Vec<SchemaInfo>, QueryError> {
        let rows = self
            .rows(
                "SELECT nspname FROM pg_catalog.pg_namespace
                WHERE nspname !~ '^pg_'
                  AND nspname NOT IN ('information_schema')
                ORDER BY CASE WHEN nspname = 'public' THEN 0 ELSE 1 END, nspname",
                &[],
            )
            .await?;
        rows.iter().map(|r| Ok(SchemaInfo { name: get(r, 0)? })).collect()
    }

    pub async fn list_tables(self: &Arc<Self>, schema: &str) -> Result<Vec<TableInfo>, QueryError> {
        let schema = self.schema_or(schema).to_string();
        let rows = self
            .rows(
                "SELECT n.nspname, c.relname,
                    CASE c.relkind
                        WHEN 'r' THEN 'table'
                        WHEN 'v' THEN 'view'
                        WHEN 'm' THEN 'materialized view'
                        WHEN 'f' THEN 'foreign table'
                        WHEN 'p' THEN 'partitioned table'
                        ELSE 'table'
                    END
                FROM pg_catalog.pg_class c
                JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
                WHERE n.nspname = $1
                  AND c.relkind IN ('r', 'v', 'm', 'f', 'p')
                ORDER BY c.relname",
                &[&schema],
            )
            .await?;
        rows.iter()
            .map(|r| Ok(TableInfo { schema: get(r, 0)?, name: get(r, 1)?, kind: get::<String>(r, 2)?.to_lowercase() }))
            .collect()
    }

    // Like psql's "Referenced by": partitions' copies of a key are left out, and a partition shows its ancestors' keys.
    // pg_partition_ancestors lists nothing for a plain table, hence the target itself.
    pub async fn referencing_keys(
        self: &Arc<Self>,
        schema: &str,
        table: &str,
    ) -> Result<Vec<ReferencingKey>, QueryError> {
        let (schema, table) = (self.schema_or(schema).to_string(), table.to_string());
        let rows = self
            .rows(
                "WITH target AS (
                    SELECT t.oid FROM pg_catalog.pg_class t
                    JOIN pg_catalog.pg_namespace tn ON tn.oid = t.relnamespace
                    WHERE tn.nspname = $1 AND t.relname = $2
                )
                SELECT n.nspname, c.relname, con.conname, a.attname, r.attname
                FROM pg_catalog.pg_constraint con
                JOIN pg_catalog.pg_class c ON c.oid = con.conrelid
                JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
                CROSS JOIN LATERAL unnest(con.conkey, con.confkey) WITH ORDINALITY AS k(attnum, refnum, ord)
                JOIN pg_catalog.pg_attribute a ON a.attrelid = con.conrelid AND a.attnum = k.attnum
                JOIN pg_catalog.pg_attribute r ON r.attrelid = con.confrelid AND r.attnum = k.refnum
                WHERE con.contype = 'f' AND con.conparentid = 0 AND con.confrelid IN (
                    SELECT oid FROM target
                    UNION ALL SELECT p.relid FROM target, pg_catalog.pg_partition_ancestors(target.oid) p)
                ORDER BY n.nspname, c.relname, con.conname, k.ord",
                &[&schema, &table],
            )
            .await?;
        rows.iter()
            .map(|r| {
                Ok(ReferencingKey {
                    schema: get(r, 0)?,
                    table: get(r, 1)?,
                    key: get(r, 2)?,
                    column: get(r, 3)?,
                    referenced_column: get(r, 4)?,
                })
            })
            .collect()
    }

    // pg_class's page counts take no lock, where pg_total_relation_size waits behind an open ALTER TABLE or TRUNCATE.
    // It also opens the indexes and the TOAST table, and a REINDEX locks just the indexes. The counts are blank until
    // a VACUUM or ANALYZE, which autovacuum leaves until 50 rows change, so such a table is sized exactly while no such
    // lock is held or queued on any of them. A partitioned table keeps no storage of its own.
    pub async fn table_sizes(self: &Arc<Self>, schema: &str) -> Result<HashMap<String, TableSize>, QueryError> {
        let schema = self.schema_or(schema).to_string();
        let rows = self
            .rows(
                "WITH locked AS MATERIALIZED (
                    SELECT relation FROM pg_catalog.pg_locks
                    WHERE locktype = 'relation' AND mode = 'AccessExclusiveLock'
                        AND database = (SELECT oid FROM pg_catalog.pg_database WHERE datname = current_database())
                )
                SELECT c.relname,
                    CASE WHEN c.reltuples >= 0 THEN c.reltuples::bigint
                        ELSE pg_catalog.pg_stat_get_live_tuples(c.oid) END,
                    CASE WHEN c.reltuples >= 0 THEN (c.relpages::bigint + COALESCE(toast.relpages, 0)
                            + (SELECT COALESCE(sum(i.relpages), 0) FROM pg_catalog.pg_index x
                                JOIN pg_catalog.pg_class i ON i.oid = x.indexrelid
                                WHERE x.indrelid IN (c.oid, c.reltoastrelid)))
                            * current_setting('block_size')::bigint
                        WHEN NOT EXISTS (SELECT 1 FROM locked WHERE relation IN (c.oid, c.reltoastrelid)
                                OR relation IN (SELECT x.indexrelid FROM pg_catalog.pg_index x
                                    WHERE x.indrelid IN (c.oid, c.reltoastrelid)))
                            THEN pg_catalog.pg_total_relation_size(c.oid) END
                FROM pg_catalog.pg_class c
                JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
                LEFT JOIN pg_catalog.pg_class toast ON toast.oid = c.reltoastrelid
                WHERE n.nspname = $1 AND c.relkind IN ('r', 'm')",
                &[&schema],
            )
            .await?;
        rows.iter().map(|r| Ok((get(r, 0)?, TableSize { rows: get(r, 1)?, bytes: get(r, 2)? }))).collect()
    }

    pub async fn list_columns(self: &Arc<Self>, schema: &str, table: &str) -> Result<Vec<ColumnInfo>, QueryError> {
        let schema = self.schema_or(schema).to_string();
        let rows = self
            .rows(
                "SELECT a.attname,
                    pg_catalog.format_type(a.atttypid, a.atttypmod),
                    NOT a.attnotnull,
                    COALESCE(pg_catalog.pg_get_expr(ad.adbin, ad.adrelid), ''),
                    EXISTS (
                        SELECT 1 FROM pg_catalog.pg_constraint con
                        WHERE con.conrelid = c.oid AND con.contype = 'p'
                          AND a.attnum = ANY (con.conkey)
                    ),
                    COALESCE(fk.reftable::text, ''),
                    COALESCE(fk.refcolumn::text, ''),
                    COALESCE(fk.conname::text, ''),
                    a.attidentity <> '',
                    a.attgenerated <> '',
                    ARRAY(
                        SELECT e.enumlabel::text FROM pg_catalog.pg_enum e
                        WHERE e.enumtypid = a.atttypid
                        ORDER BY e.enumsortorder
                    ),
                    ARRAY(
                        SELECT pg_catalog.pg_get_constraintdef(con.oid, true) FROM pg_catalog.pg_constraint con
                        WHERE con.conrelid = c.oid AND con.contype = 'c' AND con.conkey = ARRAY[a.attnum]
                        ORDER BY con.conname
                    ),
                    COALESCE(fk.refschema::text, '')
                FROM pg_catalog.pg_attribute a
                JOIN pg_catalog.pg_class c ON a.attrelid = c.oid
                JOIN pg_catalog.pg_namespace n ON c.relnamespace = n.oid
                LEFT JOIN pg_catalog.pg_attrdef ad ON a.attrelid = ad.adrelid AND a.attnum = ad.adnum
                LEFT JOIN LATERAL (
                    SELECT ref.relname AS reftable, refatt.attname AS refcolumn, con.conname,
                        refns.nspname AS refschema
                    FROM pg_catalog.pg_constraint con
                    JOIN pg_catalog.pg_class ref ON ref.oid = con.confrelid
                    JOIN pg_catalog.pg_namespace refns ON refns.oid = ref.relnamespace
                    JOIN pg_catalog.pg_attribute refatt ON refatt.attrelid = con.confrelid
                        AND refatt.attnum = con.confkey[array_position(con.conkey, a.attnum)]
                    WHERE con.conrelid = c.oid AND con.contype = 'f'
                      AND a.attnum = ANY (con.conkey)
                    LIMIT 1
                ) fk ON true
                WHERE n.nspname = $1 AND c.relname = $2
                  AND a.attnum > 0 AND NOT a.attisdropped
                ORDER BY a.attnum",
                &[&schema, &table],
            )
            .await?;
        rows.iter()
            .map(|r| {
                let name: String = get(r, 0)?;
                let foreign_table: String = get(r, 5)?;
                let labels: Vec<String> = get(r, 10)?;
                let enum_values = if labels.is_empty() {
                    enum_values::from_checks(&name, &get::<Vec<String>>(r, 11)?, &PG)
                } else {
                    labels
                };
                Ok(ColumnInfo {
                    name,
                    data_type: get::<Option<String>>(r, 1)?.unwrap_or_default(),
                    is_nullable: get(r, 2)?,
                    default_val: get(r, 3)?,
                    is_primary: get(r, 4)?,
                    is_foreign: !foreign_table.is_empty(),
                    foreign_schema: ColumnInfo::other_schema(&schema, get(r, 12)?),
                    foreign_table,
                    foreign_column: get(r, 6)?,
                    foreign_key: get(r, 7)?,
                    is_identity: get(r, 8)?,
                    is_computed: get(r, 9)?,
                    enum_values,
                })
            })
            .collect()
    }

    // Every index of the table by name, for the index list and the structure editor.
    async fn index_rows(self: &Arc<Self>, schema: &str, table: &str) -> Result<Vec<IndexRow>, QueryError> {
        // `definition` only for an index that is more than its key columns; indclass leaves out INCLUDE columns.
        let rows = self
            .rows(
                "SELECT i.relname::text, ix.indisunique, ix.indisprimary, am.amname::text,
                    ARRAY(SELECT a.attname::text FROM unnest(ix.indkey) WITH ORDINALITY AS k(attnum, ord)
                        JOIN pg_catalog.pg_attribute a ON a.attrelid = t.oid AND a.attnum = k.attnum
                        ORDER BY k.ord),
                    EXISTS (SELECT 1 FROM pg_catalog.pg_constraint c WHERE c.conindid = ix.indexrelid),
                    CASE WHEN ix.indexprs IS NOT NULL OR ix.indpred IS NOT NULL
                        OR cardinality(ix.indclass::oid[]) < cardinality(ix.indkey::int2[])
                        OR 0 <> ANY (ix.indoption::int2[])
                        OR EXISTS (SELECT 1 FROM unnest(ix.indclass::oid[]) AS c(opclass)
                            JOIN pg_catalog.pg_opclass o ON o.oid = c.opclass WHERE NOT o.opcdefault)
                        THEN pg_catalog.pg_get_indexdef(ix.indexrelid) ELSE '' END
                FROM pg_catalog.pg_index ix
                JOIN pg_catalog.pg_class i ON i.oid = ix.indexrelid
                JOIN pg_catalog.pg_class t ON t.oid = ix.indrelid
                JOIN pg_catalog.pg_namespace n ON n.oid = t.relnamespace
                JOIN pg_catalog.pg_am am ON am.oid = i.relam
                WHERE n.nspname = $1 AND t.relname = $2
                ORDER BY i.relname",
                &[&schema, &table],
            )
            .await?;
        rows.iter()
            .map(|r| {
                Ok(IndexRow {
                    name: get(r, 0)?,
                    unique: get(r, 1)?,
                    primary: get(r, 2)?,
                    method: get(r, 3)?,
                    columns: get(r, 4)?,
                    of_constraint: get(r, 5)?,
                    definition: get(r, 6)?,
                })
            })
            .collect()
    }

    // Every constraint of the table, by type and then name.
    async fn constraint_rows(self: &Arc<Self>, schema: &str, table: &str) -> Result<Vec<ConstraintRow>, QueryError> {
        let key_columns = |list: &str, relation: &str| {
            format!(
                "ARRAY(SELECT a.attname::text FROM unnest(con.{list}) WITH ORDINALITY AS k(attnum, ord)
                    JOIN pg_catalog.pg_attribute a ON a.attrelid = con.{relation} AND a.attnum = k.attnum
                    ORDER BY k.ord)"
            )
        };
        let sql = format!(
            "SELECT con.conname::text, con.contype::text, {}, pg_catalog.pg_get_constraintdef(con.oid, true),
                COALESCE(rn.nspname::text, ''), COALESCE(rc.relname::text, ''), {},
                con.confupdtype::text, con.confdeltype::text
            FROM pg_catalog.pg_constraint con
            JOIN pg_catalog.pg_class t ON t.oid = con.conrelid
            JOIN pg_catalog.pg_namespace n ON n.oid = t.relnamespace
            LEFT JOIN pg_catalog.pg_class rc ON rc.oid = con.confrelid
            LEFT JOIN pg_catalog.pg_namespace rn ON rn.oid = rc.relnamespace
            WHERE n.nspname = $1 AND t.relname = $2
            ORDER BY con.contype, con.conname",
            key_columns("conkey", "conrelid"),
            key_columns("confkey", "confrelid"),
        );
        self.rows(&sql, &[&schema, &table])
            .await?
            .iter()
            .map(|r| {
                Ok(ConstraintRow {
                    name: get(r, 0)?,
                    contype: get(r, 1)?,
                    columns: get(r, 2)?,
                    definition: get::<Option<String>>(r, 3)?.unwrap_or_default(),
                    ref_schema: get(r, 4)?,
                    ref_table: get(r, 5)?,
                    ref_columns: get(r, 6)?,
                    on_update: get(r, 7)?,
                    on_delete: get(r, 8)?,
                })
            })
            .collect()
    }

    pub async fn list_indexes(self: &Arc<Self>, schema: &str, table: &str) -> Result<Vec<IndexInfo>, QueryError> {
        let schema = self.schema_or(schema).to_string();
        let rows = self.index_rows(&schema, table).await?;
        Ok(rows
            .into_iter()
            .map(|ix| IndexInfo {
                name: ix.name,
                schema: schema.clone(),
                table: table.to_string(),
                columns: ix.columns,
                is_primary: ix.primary,
                is_unique: ix.unique,
                method: ix.method,
            })
            .collect())
    }

    pub async fn list_constraints(
        self: &Arc<Self>,
        schema: &str,
        table: &str,
    ) -> Result<Vec<ConstraintInfo>, QueryError> {
        let schema = self.schema_or(schema).to_string();
        let rows = self.constraint_rows(&schema, table).await?;
        Ok(rows
            .into_iter()
            .map(|c| ConstraintInfo {
                name: c.name,
                schema: schema.clone(),
                table: table.to_string(),
                kind: constraint_type_name(&c.contype),
                columns: c.columns,
                ref_table: c.ref_table,
                ref_columns: c.ref_columns,
                definition: c.definition,
            })
            .collect())
    }

    pub async fn list_triggers(self: &Arc<Self>, schema: &str, table: &str) -> Result<Vec<TriggerInfo>, QueryError> {
        let schema = self.schema_or(schema).to_string();
        // tgisinternal hides the triggers Postgres creates to enforce foreign keys.
        let rows = self
            .rows(
                "SELECT tg.tgname, tg.tgtype::int
                FROM pg_catalog.pg_trigger tg
                JOIN pg_catalog.pg_class t ON t.oid = tg.tgrelid
                JOIN pg_catalog.pg_namespace n ON n.oid = t.relnamespace
                WHERE n.nspname = $1 AND t.relname = $2 AND NOT tg.tgisinternal
                ORDER BY tg.tgname",
                &[&schema, &table],
            )
            .await?;
        rows.iter()
            .map(|r| {
                let (timing, events) = decode_trigger_type(get(r, 1)?);
                Ok(TriggerInfo { name: get(r, 0)?, schema: schema.clone(), table: table.to_string(), timing, events })
            })
            .collect()
    }

    pub async fn list_routines(self: &Arc<Self>, schema: &str) -> Result<Vec<RoutineInfo>, QueryError> {
        let schema = self.schema_or(schema).to_string();
        let rows = self
            .rows(
                "SELECT p.proname,
                    p.prokind::text,
                    COALESCE(pg_catalog.pg_get_function_result(p.oid), ''),
                    COALESCE(pg_catalog.pg_get_function_identity_arguments(p.oid), '')
                FROM pg_catalog.pg_proc p
                JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace
                WHERE n.nspname = $1 AND p.prokind IN ('f', 'p')
                ORDER BY p.proname, 4",
                &[&schema],
            )
            .await?;
        rows.iter()
            .map(|r| {
                let procedure = get::<String>(r, 1)? == "p";
                Ok(RoutineInfo {
                    name: get(r, 0)?,
                    schema: schema.clone(),
                    kind: if procedure { ObjectKind::Procedure } else { ObjectKind::Function },
                    return_type: if procedure { String::new() } else { get(r, 2)? },
                    args: get(r, 3)?,
                })
            })
            .collect()
    }

    // Overloads fold into one function per schema and name, and a procedure apart from a function of its name.
    pub async fn list_functions(self: &Arc<Self>) -> Result<FunctionList, QueryError> {
        let rows = self.rows(FUNCTIONS_SQL, &[]).await?;
        let mut functions: Vec<FunctionInfo> = Vec::new();
        for r in &rows {
            let (schema, name): (String, String) = (get(r, 0)?, get(r, 1)?);
            let kind = match get::<String>(r, 2)?.as_str() {
                "a" => FunctionKind::Aggregate,
                "w" => FunctionKind::Window,
                "p" => FunctionKind::Procedure,
                _ if get(r, 3)? => FunctionKind::Table,
                _ => FunctionKind::Scalar,
            };
            let signature = FunctionSignature { args: get(r, 4)?, returns: get(r, 5)? };
            let description: String = get(r, 6)?;
            let procedure = |kind: FunctionKind| kind == FunctionKind::Procedure;
            match functions.last_mut() {
                Some(last) if last.schema == schema && last.name == name && procedure(last.kind) == procedure(kind) => {
                    last.kind = overload_kind(last.kind, kind);
                    last.signatures.push(signature);
                    if last.description.is_empty() {
                        last.description = description;
                    }
                }
                _ => functions.push(FunctionInfo {
                    builtin: schema == "pg_catalog",
                    qualified_only: !get::<bool>(r, 8)?,
                    source: get(r, 7)?,
                    name,
                    schema,
                    kind,
                    signatures: vec![signature],
                    description,
                    ..Default::default()
                }),
            }
        }
        Ok(FunctionList { functions, ..Default::default() })
    }

    pub async fn object_ddl(self: &Arc<Self>, object: &ObjectRef) -> Result<String, QueryError> {
        let schema = self.schema_or(&object.schema).to_string();
        match object.kind {
            ObjectKind::Table => Ok(self.table_ddl(&schema, &object.name, false).await?.0),
            ObjectKind::View | ObjectKind::MaterializedView => {
                let def = self
                    .scalar_ddl(
                        "SELECT pg_catalog.pg_get_viewdef(c.oid, true)
                        FROM pg_catalog.pg_class c
                        JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
                        WHERE n.nspname = $1 AND c.relname = $2 AND c.relkind IN ('v', 'm')",
                        "view",
                        &object.name,
                        &[&schema, &object.name],
                    )
                    .await?;
                // A materialized view has no OR REPLACE form.
                let head = if object.kind == ObjectKind::MaterializedView {
                    "CREATE MATERIALIZED VIEW "
                } else {
                    "CREATE OR REPLACE VIEW "
                };
                Ok(format!("{head}{} AS\n{def}", qualified_table(&PG, &schema, &object.name)))
            }
            ObjectKind::Index => {
                self.scalar_ddl(
                    "SELECT pg_catalog.pg_get_indexdef(i.oid)
                    FROM pg_catalog.pg_class i
                    JOIN pg_catalog.pg_namespace n ON n.oid = i.relnamespace
                    WHERE n.nspname = $1 AND i.relname = $2 AND i.relkind IN ('i', 'I')",
                    "index",
                    &object.name,
                    &[&schema, &object.name],
                )
                .await
            }
            ObjectKind::Trigger => {
                self.scalar_ddl(
                    "SELECT pg_catalog.pg_get_triggerdef(tg.oid, true)
                    FROM pg_catalog.pg_trigger tg
                    JOIN pg_catalog.pg_class t ON t.oid = tg.tgrelid
                    JOIN pg_catalog.pg_namespace n ON n.oid = t.relnamespace
                    WHERE n.nspname = $1 AND t.relname = $2 AND tg.tgname = $3",
                    "trigger",
                    &object.name,
                    &[&schema, &object.table, &object.name],
                )
                .await
            }
            ObjectKind::Constraint => {
                let def = self
                    .scalar_ddl(
                        "SELECT pg_catalog.pg_get_constraintdef(con.oid, true)
                        FROM pg_catalog.pg_constraint con
                        JOIN pg_catalog.pg_class t ON t.oid = con.conrelid
                        JOIN pg_catalog.pg_namespace n ON n.oid = t.relnamespace
                        WHERE n.nspname = $1 AND t.relname = $2 AND con.conname = $3",
                        "constraint",
                        &object.name,
                        &[&schema, &object.table, &object.name],
                    )
                    .await?;
                Ok(format!(
                    "ALTER TABLE ONLY {}\n    ADD CONSTRAINT {} {};",
                    qualified_table(&PG, &schema, &object.table),
                    quote_ident(&PG, &object.name),
                    def.strip_suffix(';').unwrap_or(&def)
                ))
            }
            ObjectKind::Function | ObjectKind::Procedure => {
                self.scalar_ddl(
                    "SELECT pg_catalog.pg_get_functiondef(p.oid)
                    FROM pg_catalog.pg_proc p
                    JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace
                    WHERE n.nspname = $1 AND p.proname = $2
                      AND ($3 = '' OR pg_catalog.pg_get_function_identity_arguments(p.oid) = $3)
                    ORDER BY p.oid
                    LIMIT 1",
                    object.kind.as_str(),
                    &object.name,
                    &[&schema, &object.name, &object.args],
                )
                .await
            }
            _ => Err(QueryError::message(unsupported_ddl(&PG, &object.kind))),
        }
    }

    // Postgres has no SHOW CREATE TABLE, so build it from the catalog. `split_foreign_keys` returns the FKs
    // separately so a backup can add them after rows that may reference each other in any order.
    pub(crate) async fn table_ddl(
        self: &Arc<Self>,
        schema: &str,
        table: &str,
        split_foreign_keys: bool,
    ) -> Result<(String, Vec<String>), QueryError> {
        let cols = self.ddl_columns(schema, table, true).await?;
        if cols.is_empty() {
            return Err(QueryError::message(format!("table {table} not found")));
        }
        let constraints = self.list_constraints(schema, table).await?;
        let (foreign, inline): (Vec<_>, Vec<_>) =
            constraints.iter().partition(|c| split_foreign_keys && c.kind.eq_ignore_ascii_case("FOREIGN KEY"));
        let clauses: Vec<String> = inline.iter().map(|c| render_constraint(&PG, c)).filter(|c| !c.is_empty()).collect();
        let foreign_keys = foreign
            .iter()
            .map(|c| render_constraint(&PG, c))
            .filter(|c| !c.is_empty())
            .map(|c| format!("ALTER TABLE {} ADD {c};", qualified_table(&PG, schema, table)))
            .collect();
        let mut blocks = vec![compose_create_table(&PG, schema, table, &cols, &clauses)];
        // As the server writes them, so expressions, predicates and INCLUDE survive. A constraint's index comes with
        // its clause above.
        let indexes = self
            .rows(
                "SELECT pg_catalog.pg_get_indexdef(ix.indexrelid)
                FROM pg_catalog.pg_index ix
                JOIN pg_catalog.pg_class i ON i.oid = ix.indexrelid
                JOIN pg_catalog.pg_class t ON t.oid = ix.indrelid
                JOIN pg_catalog.pg_namespace n ON n.oid = t.relnamespace
                WHERE n.nspname = $1 AND t.relname = $2
                  AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_constraint c
                      WHERE c.conrelid = ix.indrelid AND c.conindid = ix.indexrelid AND c.contype IN ('p', 'u', 'x'))
                ORDER BY i.relname",
                &[&schema, &table],
            )
            .await?;
        for r in &indexes {
            blocks.push(terminate_statement(&get::<Option<String>>(r, 0)?.unwrap_or_default()));
        }
        blocks.push(self.table_comments(schema, table).await?);
        Ok((join_ddl(&blocks), foreign_keys))
    }

    // `serial` folds a nextval() default back into its serial type, for DDL that recreates the sequence too.
    async fn ddl_columns(
        self: &Arc<Self>,
        schema: &str,
        table: &str,
        serial: bool,
    ) -> Result<Vec<DdlColumn>, QueryError> {
        // COLLATE only when it differs from the type's default.
        let rows = self
            .rows(
                "SELECT a.attname,
                    pg_catalog.format_type(a.atttypid, a.atttypmod),
                    a.attnotnull,
                    COALESCE(pg_catalog.pg_get_expr(ad.adbin, ad.adrelid), ''),
                    a.attidentity::text,
                    a.attgenerated::text,
                    COALESCE(co.collname::text, ''),
                    pg_catalog.pg_get_serial_sequence(
                        pg_catalog.quote_ident(n.nspname) || '.' || pg_catalog.quote_ident(c.relname),
                        a.attname) IS NOT NULL
                FROM pg_catalog.pg_attribute a
                JOIN pg_catalog.pg_class c ON c.oid = a.attrelid
                JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
                JOIN pg_catalog.pg_type ty ON ty.oid = a.atttypid
                LEFT JOIN pg_catalog.pg_attrdef ad ON ad.adrelid = a.attrelid AND ad.adnum = a.attnum
                LEFT JOIN pg_catalog.pg_collation co ON co.oid = a.attcollation
                    AND a.attcollation <> ty.typcollation
                WHERE n.nspname = $1 AND c.relname = $2
                  AND a.attnum > 0 AND NOT a.attisdropped
                ORDER BY a.attnum",
                &[&schema, &table],
            )
            .await?;
        rows.iter()
            .map(|r| {
                let data_type: String = get::<Option<String>>(r, 1)?.unwrap_or_default();
                let default_expr: String = get(r, 3)?;
                let identity: String = get::<Option<String>>(r, 4)?.unwrap_or_default();
                let generated: String = get::<Option<String>>(r, 5)?.unwrap_or_default();
                let is_serial: bool = get(r, 7)?;
                let col = DdlColumn {
                    name: get(r, 0)?,
                    data_type,
                    not_null: get(r, 2)?,
                    collation: get(r, 6)?,
                    ..Default::default()
                };
                Ok(with_expression(col, &generated, &identity, default_expr, serial && is_serial))
            })
            .collect()
    }

    pub async fn table_structure(self: &Arc<Self>, schema: &str, table: &str) -> Result<TableStructure, QueryError> {
        let schema = self.schema_or(schema).to_string();
        let comments = self
            .rows(
                "SELECT a.attname::text, COALESCE(pg_catalog.col_description(a.attrelid, a.attnum), '')
                FROM pg_catalog.pg_attribute a
                JOIN pg_catalog.pg_class c ON c.oid = a.attrelid
                JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
                WHERE n.nspname = $1 AND c.relname = $2 AND a.attnum > 0 AND NOT a.attisdropped",
                &[&schema, &table],
            )
            .await?;
        let comments: HashMap<String, String> =
            comments.iter().map(|r| Ok((get(r, 0)?, get(r, 1)?))).collect::<Result<_, QueryError>>()?;
        let columns: Vec<StructColumn> = self
            .ddl_columns(&schema, table, false)
            .await?
            .into_iter()
            .map(|col| StructColumn {
                comment: comments.get(&col.name).cloned().unwrap_or_default(),
                nullable: !col.not_null,
                identity: match col.identity.as_str() {
                    "ALWAYS" => Identity::Always,
                    "BY DEFAULT" => Identity::ByDefault,
                    _ => Identity::None,
                },
                name: col.name,
                data_type: col.data_type,
                default: col.default,
                generated: col.generated,
                generated_virtual: col.generated_virtual,
                collation: col.collation,
                ..Default::default()
            })
            .collect();
        if columns.is_empty() {
            return Err(QueryError::message(format!("table {table} not found")));
        }
        let mut constraints = self.constraint_rows(&schema, table).await?;
        constraints.retain(|c| matches!(c.contype.as_str(), "p" | "u" | "f" | "c"));
        constraints.sort_by(|a, b| a.name.cmp(&b.name));
        let (mut primary_key, mut indexes, mut foreign_keys, mut checks) = (None, Vec::new(), Vec::new(), Vec::new());
        for c in constraints {
            let (name, columns) = (c.name, c.columns);
            match c.contype.as_str() {
                "p" => primary_key = Some(PrimaryKey { name, columns }),
                "u" => {
                    indexes.push(StructIndex { name, columns, unique: true, constraint: true, ..Default::default() })
                }
                "f" => foreign_keys.push(ForeignKey {
                    name,
                    columns,
                    ref_schema: c.ref_schema,
                    ref_table: c.ref_table,
                    ref_columns: c.ref_columns,
                    on_update: RefAction::parse(&c.on_update),
                    on_delete: RefAction::parse(&c.on_delete),
                }),
                _ => checks.push(Check { name, expression: check_body(&c.definition) }),
            }
        }
        // Indexes no constraint stands for, kept as the server writes them when more than their key columns.
        for ix in self.index_rows(&schema, table).await? {
            if ix.primary || ix.of_constraint {
                continue;
            }
            indexes.push(StructIndex {
                name: ix.name,
                unique: ix.unique,
                method: ix.method,
                columns: ix.columns,
                definition: ix.definition,
                constraint: false,
            });
        }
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

    async fn table_comments(self: &Arc<Self>, schema: &str, table: &str) -> Result<String, QueryError> {
        let qualified = qualified_table(&PG, schema, table);
        let rows = self
            .rows(
                "SELECT COALESCE(a.attname::text, ''), d.description
                FROM pg_catalog.pg_class c
                JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
                JOIN pg_catalog.pg_description d ON d.objoid = c.oid
                LEFT JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid AND a.attnum = d.objsubid
                    AND NOT a.attisdropped
                WHERE n.nspname = $1 AND c.relname = $2
                  AND (d.objsubid = 0 OR a.attname IS NOT NULL)
                ORDER BY d.objsubid",
                &[&schema, &table],
            )
            .await?;
        Ok(rows
            .iter()
            .map(|r| {
                let column: String = get(r, 0)?;
                let target = if column.is_empty() {
                    format!("TABLE {qualified}")
                } else {
                    format!("COLUMN {qualified}.{}", quote_ident(&PG, &column))
                };
                Ok(format!("COMMENT ON {target} IS {};", quote_literal_in(SqlDialect::Postgres, &get::<String>(r, 1)?)))
            })
            .collect::<Result<Vec<_>, QueryError>>()?
            .join("\n"))
    }

    async fn scalar_ddl(
        self: &Arc<Self>,
        sql: &str,
        kind: &str,
        name: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<String, QueryError> {
        let rows = self.rows(sql, params).await?;
        match rows.first() {
            None => Err(QueryError::message(format!("{kind} {name} not found"))),
            Some(row) => Ok(terminate_statement(&get::<Option<String>>(row, 0)?.unwrap_or_default())),
        }
    }

    pub async fn primary_keys(
        self: &Arc<Self>,
        schema: &str,
        table: &str,
    ) -> Result<(Vec<ColumnInfo>, Vec<String>), QueryError> {
        let cols = self.list_columns(schema, table).await?;
        let pks = primary_keys(&cols);
        Ok((cols, pks))
    }
}

struct IndexRow {
    name: String,
    unique: bool,
    primary: bool,
    method: String,
    // Expression parts have no column and are left out.
    columns: Vec<String>,
    // A constraint, here or on another table, stands for it.
    of_constraint: bool,
    definition: String,
}

struct ConstraintRow {
    name: String,
    contype: String,
    columns: Vec<String>,
    definition: String,
    ref_schema: String,
    ref_table: String,
    ref_columns: Vec<String>,
    on_update: String,
    on_delete: String,
}

fn constraint_type_name(contype: &str) -> String {
    match contype {
        "p" => "PRIMARY KEY".into(),
        "f" => "FOREIGN KEY".into(),
        "u" => "UNIQUE".into(),
        "c" => "CHECK".into(),
        "x" => "EXCLUDE".into(),
        other => other.to_uppercase(),
    }
}

// pg_trigger.tgtype bit flags, see TRIGGER_TYPE_* in the Postgres source.
fn decode_trigger_type(tgtype: i32) -> (String, String) {
    let timing = if tgtype & (1 << 6) != 0 {
        "INSTEAD OF"
    } else if tgtype & (1 << 1) != 0 {
        "BEFORE"
    } else {
        "AFTER"
    };
    let events: Vec<&str> = [(1 << 2, "INSERT"), (1 << 4, "UPDATE"), (1 << 3, "DELETE"), (1 << 5, "TRUNCATE")]
        .into_iter()
        .filter(|(bit, _)| tgtype & bit != 0)
        .map(|(_, name)| name)
        .collect();
    (timing.into(), events.join(", "))
}

// attgenerated and attidentity decide what pg_attrdef's expression is.
fn with_expression(mut col: DdlColumn, generated: &str, identity: &str, expr: String, serial: bool) -> DdlColumn {
    match (generated, identity) {
        // A generated column's expression sits in pg_attrdef too, but it isn't a DEFAULT. Postgres 18 adds virtual.
        ("s" | "v", _) => {
            col.generated = expr;
            col.generated_virtual = generated == "v";
        }
        (_, "a") => col.identity = "ALWAYS".into(),
        (_, "d") => col.identity = "BY DEFAULT".into(),
        // The sequence is dropped with the table, so a nextval() default would not replay.
        _ if serial && serial_type_for(&col.data_type).is_some() => {
            col.data_type = serial_type_for(&col.data_type).unwrap_or_default().into();
        }
        _ => col.default = expr,
    }
    col
}

fn serial_type_for(data_type: &str) -> Option<&'static str> {
    match data_type {
        "smallint" => Some("smallserial"),
        "integer" => Some("serial"),
        "bigint" => Some("bigserial"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_trigger_types() {
        assert_eq!(decode_trigger_type(0b0000_0110), ("BEFORE".into(), "INSERT".into()));
        assert_eq!(decode_trigger_type((1 << 6) | (1 << 4) | (1 << 3)), ("INSTEAD OF".into(), "UPDATE, DELETE".into()));
        assert_eq!(decode_trigger_type(1 << 5), ("AFTER".into(), "TRUNCATE".into()));
        assert_eq!(decode_trigger_type(16), ("AFTER".into(), "UPDATE".into()));
        assert_eq!(decode_trigger_type((1 << 6) | (1 << 1) | (1 << 3)), ("INSTEAD OF".into(), "DELETE".into()));
        assert_eq!(decode_trigger_type(30), ("BEFORE".into(), "INSERT, UPDATE, DELETE".into()));
        assert_eq!(decode_trigger_type(2), ("BEFORE".into(), String::new()));
        assert_eq!(decode_trigger_type(7), ("BEFORE".into(), "INSERT".into()));
        assert_eq!(constraint_type_name("x"), "EXCLUDE");
        assert_eq!(constraint_type_name("t"), "T");
    }

    #[test]
    fn generated_columns_stored_or_virtual_have_no_default() {
        let col = || DdlColumn { name: "total".into(), data_type: "integer".into(), ..Default::default() };
        for kind in ["s", "v"] {
            let generated = with_expression(col(), kind, "", "(a * 2)".into(), true);
            assert_eq!((generated.generated.as_str(), generated.default.as_str()), ("(a * 2)", ""), "{kind}");
            assert_eq!(generated.generated_virtual, kind == "v");
        }
        let plain = with_expression(col(), "", "", "42".into(), false);
        assert_eq!((plain.generated.as_str(), plain.default.as_str()), ("", "42"));
        assert_eq!(with_expression(col(), "", "d", "x".into(), false).identity, "BY DEFAULT");
        assert_eq!(with_expression(col(), "", "", "nextval('s')".into(), true).data_type, "serial");
    }

    #[test]
    fn integer_columns_map_to_serial_types() {
        assert_eq!(serial_type_for("smallint"), Some("smallserial"));
        assert_eq!(serial_type_for("integer"), Some("serial"));
        assert_eq!(serial_type_for("bigint"), Some("bigserial"));
        for other in ["text", "numeric", ""] {
            assert_eq!(serial_type_for(other), None, "{other}");
        }
    }
}
