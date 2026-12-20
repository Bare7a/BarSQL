use barsql_app::{BackupOutcome, BackupRequest, SqlImportRequest};
use barsql_core::{ObjectKind, ObjectRef};
use barsql_sql::alter::{self, ConstraintKind};
use barsql_sql::routine::edit_script;

use crate::harness::{E2e, Kind, run, unique_table};
use crate::support::{import_outcome, text};

async fn snapshot(e: &E2e, sql: &str) -> Vec<Vec<String>> {
    e.query(sql).await.rows.iter().map(|row| row.iter().map(text).collect()).collect()
}

async fn change(e: &E2e, sql: &str) {
    if let Err(err) = e.app.execute_statement(&e.id, "e2e-change", sql).await {
        panic!("[{}] {sql}: {err:?}", e.kind.name());
    }
}

async fn tables(e: &E2e) -> Vec<String> {
    e.app.list_tables(&e.id, &e.schema()).await.unwrap().into_iter().map(|t| t.name).collect()
}

async fn columns(e: &E2e, table: &str) -> Vec<String> {
    e.app.list_columns(&e.id, &e.schema(), table).await.unwrap().into_iter().map(|c| c.name).collect()
}

async fn restore(e: &E2e, path: &str) {
    let req = SqlImportRequest { path: path.into(), stop_on_error: true };
    let (_, done) = import_outcome(e.app.import_sql(&e.id, "e2e-restore", req).await.unwrap()).await;
    assert!(
        done.result.is_some(),
        "[{}] restore: {}\n{}",
        e.kind.name(),
        done.error,
        std::fs::read_to_string(path).unwrap_or_default()
    );
}

// A missing database falls back to the server's list, but a bad password is an error.
each_engine!(async fn the_database_list_names_the_test_database(e) {
    require!(e, database_picker);
    let mut cfg = e.kind.config();
    let listed = e.app.list_databases(cfg.clone()).await.unwrap();
    assert!(listed.contains(&cfg.database), "{listed:?}");
    assert!(!listed.iter().any(|d| d == "information_schema" || d.starts_with("template")), "{listed:?}");
    cfg.database = String::new();
    assert_eq!(e.app.list_databases(cfg.clone()).await.unwrap(), listed, "no database named yet");
    cfg.database = "barsql_no_such_database".into();
    assert_eq!(e.app.list_databases(cfg.clone()).await.unwrap(), listed, "a missing database falls back");
    cfg.schema = "barsql_no_such_schema".into();
    assert_eq!(e.app.list_databases(cfg.clone()).await.unwrap(), listed, "MySQL's browse schema is left out");
    cfg.password = "not-the-password".into();
    assert!(e.app.list_databases(cfg).await.is_err());
});

// Restores through the SQL import. The next generated id has to follow the restored rows.
each_engine!(async fn a_backup_restores_the_table_exactly(e) {
    let table = unique_table("backup");
    let q = e.qualified(&table);
    let (ddl, insert, select) = if e.is_clickhouse() {
        (
            format!(
                "CREATE TABLE {q} (
                    id UInt32,
                    name String,
                    price Nullable(Decimal(10, 2)),
                    ratio Nullable(Float64),
                    active Nullable(Bool),
                    raw Nullable(String),
                    at Nullable(DateTime64(3, 'UTC')),
                    day Nullable(Date),
                    tags Array(String),
                    pair Tuple(UInt8, String),
                    shout String MATERIALIZED upper(name)
                ) ENGINE = MergeTree ORDER BY id"
            ),
            format!(
                "INSERT INTO {q} (id, name, price, ratio, active, raw, at, day, tags, pair) VALUES
                    (1, 'it''s a \\\\ backslash', 12.50, 0.1, true, unhex('DEADBEEF'), '2024-01-02 03:04:05.123',
                        '2024-02-29', ['a', 'b c'], (1, 'x')),
                    (2, 'line\\nbreak ünï', NULL, 1e-300, false, '', NULL, NULL, [], (0, '')),
                    (3, 'third', 0, nan, NULL, NULL, NULL, NULL, ['\\'q'], (2, 'y'))"
            ),
            format!(
                "SELECT id, name, toString(price), toString(ratio), toString(active), hex(raw), toString(at),
                    toString(day), toString(tags), toString(pair), shout FROM {q} ORDER BY id"
            ),
        )
    } else if e.is_lite() {
        (
            format!(
                "CREATE TABLE {q} (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    name TEXT NOT NULL,
                    price NUMERIC,
                    ratio REAL,
                    active BOOLEAN,
                    raw BLOB,
                    at DATETIME,
                    doc TEXT,
                    shout TEXT GENERATED ALWAYS AS (upper(name)) STORED
                )"
            ),
            format!(
                "INSERT INTO {q} (name, price, ratio, active, raw, at, doc) VALUES
                    ('it''s a \\ backslash', 12.5, 0.1, 1, X'DEADBEEF', '2024-01-02 03:04:05.123',
                        '{{\"a\": [1, \"x\"]}}'),
                    ('line' || char(10) || 'break ünï', NULL, 1e-300, 0, X'', NULL, 'null'),
                    ('third', 0, NULL, NULL, NULL, NULL, NULL)"
            ),
            format!(
                "SELECT id, name, quote(price), quote(ratio), quote(active), hex(raw), at, doc, shout,
                    typeof(raw) FROM {q} ORDER BY id"
            ),
        )
    } else if e.is_sqlserver() {
        (
            format!(
                "CREATE TABLE {q} (
                    id INT IDENTITY(1, 1) PRIMARY KEY,
                    name NVARCHAR(100) NOT NULL,
                    price DECIMAL(10, 2),
                    ratio FLOAT,
                    active BIT,
                    raw VARBINARY(16),
                    at DATETIME2(7),
                    day DATE,
                    stamp DATETIMEOFFSET(3),
                    cost MONEY,
                    guid UNIQUEIDENTIFIER,
                    shout AS (UPPER(name)) PERSISTED
                )"
            ),
            format!(
                "INSERT INTO {q} (name, price, ratio, active, raw, at, day, stamp, cost, guid) VALUES
                    (N'it''s a \\ backslash', 12.50, 0.1, 1, 0xDEADBEEF, '2024-01-02 03:04:05.1234567', '2024-02-29',
                        '2024-03-31 01:30:00.250 +02:00', 12.3456, '6F9619FF-8B86-D011-B42D-00C04FC964FF'),
                    (N'line' + CHAR(10) + N'break ünï', NULL, 1e-300, 0, 0x, NULL, NULL, NULL, NULL, NULL),
                    (N'third', 0, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL)"
            ),
            format!(
                "SELECT id, name, CAST(price AS varchar(40)), CONVERT(varchar(40), ratio, 3), CAST(active AS varchar(5)),
                    CONVERT(varchar(40), raw, 1), CONVERT(varchar(40), at, 126), CONVERT(varchar(40), day, 126),
                    CONVERT(varchar(40), stamp, 126), CONVERT(varchar(40), cost, 2), CAST(guid AS char(36)), shout
                FROM {q} ORDER BY id"
            ),
        )
    } else if e.is_postgres() {
        (
            format!(
                "CREATE TABLE {q} (
                    id INTEGER GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
                    name TEXT NOT NULL,
                    price NUMERIC(10, 2),
                    ratio DOUBLE PRECISION,
                    active BOOLEAN,
                    raw BYTEA,
                    at TIMESTAMPTZ,
                    day DATE,
                    doc JSONB,
                    tags TEXT[],
                    shout TEXT GENERATED ALWAYS AS (upper(name)) STORED
                )"
            ),
            format!(
                "INSERT INTO {q} (name, price, ratio, active, raw, at, day, doc, tags) VALUES
                    ('it''s a \\ backslash', 12.50, 0.1, true, '\\xdeadbeef', '2024-01-02 03:04:05.123456+00',
                        '2024-02-29', '{{\"a\": [1, \"x\"]}}', '{{a,\"b c\"}}'),
                    (E'line\\nbreak ünï', NULL, 1e-300, false, '', NULL, NULL, 'null', '{{}}'),
                    ('third', 0, 'NaN', NULL, NULL, 'infinity', 'infinity', NULL, NULL)"
            ),
            format!(
                "SELECT id, name, price::text, ratio::text, active::text, encode(raw, 'hex'), at::text, day::text,
                    doc::text, tags::text, shout FROM {q} ORDER BY id"
            ),
        )
    } else {
        (
            format!(
                "CREATE TABLE {q} (
                    id INT AUTO_INCREMENT PRIMARY KEY,
                    name VARCHAR(100) NOT NULL,
                    price DECIMAL(10, 2),
                    ratio DOUBLE,
                    active TINYINT(1),
                    raw VARBINARY(16),
                    at DATETIME(6),
                    day DATE,
                    doc JSON,
                    flags BIT(8),
                    mood ENUM('ok', 'meh'),
                    weight FLOAT,
                    seen TIMESTAMP(3) NULL,
                    shout VARCHAR(100) AS (UPPER(name)) STORED
                )"
            ),
            format!(
                "INSERT INTO {q} (name, price, ratio, active, raw, at, day, doc, flags, mood, weight, seen) VALUES
                    ('it''s a \\\\ backslash', 12.50, 0.1, 1, X'DEADBEEF', '2024-01-02 03:04:05.123456',
                        '2024-02-29', '{{\"a\": [1, \"x\"]}}', b'10100101', 'ok', 1234567, '2024-03-31 01:30:00.250'),
                    ('line\\nbreak ünï', NULL, 1e-300, 0, X'', NULL, NULL, 'null', b'0', 'meh', 12345.67, NULL),
                    ('third', 0, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL)"
            ),
            format!(
                "SELECT id, name, CAST(price AS CHAR), CAST(ratio AS CHAR), active, HEX(raw), CAST(at AS CHAR),
                    CAST(day AS CHAR), CAST(doc AS CHAR), CAST(flags + 0 AS CHAR), mood, shout,
                    CAST(weight + 0E0 AS CHAR), UNIX_TIMESTAMP(seen) FROM {q} ORDER BY id"
            ),
        )
    };
    e.create_temp_table(&ddl, &table).await;
    e.exec(&insert).await;
    let before = snapshot(&e, &select).await;
    assert_eq!(before.len(), 3);

    let path = e.write(&format!("{table}.sql"), "");
    let req = BackupRequest { schema: e.schema(), table: table.clone(), structure: true, data: true, path: path.clone().into() };
    let (tx, _rx) = async_channel::unbounded();
    let outcome = e.app.backup_table(&e.id, "e2e-backup", req, tx).await.unwrap();
    assert_eq!(outcome, BackupOutcome { rows: 3, cancelled: false });

    e.exec(&format!("DROP TABLE {q}")).await;
    restore(&e, &path).await;
    assert_eq!(snapshot(&e, &select).await, before, "{}", std::fs::read_to_string(&path).unwrap());
    // ClickHouse has no generated ids to continue.
    if !e.is_clickhouse() {
        e.exec(&format!("INSERT INTO {q} (name) VALUES ('next')")).await;
        assert_eq!(snapshot(&e, &format!("SELECT MAX(id) FROM {q}")).await, [["4"]]);
    }
});

each_engine!(async fn table_and_column_changes_run(e) {
    let (driver, schema) = (e.driver(), e.schema());
    let table = unique_table("change");
    let renamed = format!("{table}_r");
    let (view, view_renamed) = (unique_table("change_v"), unique_table("change_w"));
    e.create_temp_table(&e.auto_pk_table(&e.qualified(&table)), &table).await;
    e.defer(format!("DROP TABLE IF EXISTS {}", e.qualified(&renamed)));
    let add = if e.is_sqlserver() { "ADD" } else { "ADD COLUMN" };
    e.exec(&format!("ALTER TABLE {} {add} extra INT", e.qualified(&table))).await;
    e.exec(&format!("INSERT INTO {} (name) VALUES ('a'), ('b')", e.qualified(&table))).await;

    change(&e, &alter::rename_column(&driver, &schema, &table, "name", "label")).await;
    change(&e, &alter::drop_column(&driver, &schema, &table, "extra", false)).await;
    assert_eq!(columns(&e, &table).await, ["id", "label"]);

    change(&e, &alter::truncate_table(&driver, &schema, &table, true, false)).await;
    assert_eq!(e.app.count_rows(&e.id, &schema, &table).await.unwrap(), 0);
    e.exec(&format!("INSERT INTO {} (label) VALUES ('c')", e.qualified(&table))).await;
    // ClickHouse ids come from snowflakes rather than a counter.
    if !e.is_clickhouse() {
        assert_eq!(snapshot(&e, &format!("SELECT id FROM {}", e.qualified(&table))).await, [["1"]], "the ids restart");
    }

    change(&e, &alter::rename_relation(&driver, &ObjectKind::Table, &schema, &table, &renamed).unwrap()).await;
    let listed = tables(&e).await;
    assert!(listed.contains(&renamed) && !listed.contains(&table), "{listed:?}");

    e.exec(&format!("CREATE VIEW {} AS SELECT id FROM {}", e.qualified(&view), e.qualified(&renamed))).await;
    e.defer(format!("DROP VIEW IF EXISTS {}", e.qualified(&view)));
    e.defer(format!("DROP VIEW IF EXISTS {}", e.qualified(&view_renamed)));
    // SQLite can't rename a view.
    match alter::rename_relation(&driver, &ObjectKind::View, &schema, &view, &view_renamed) {
        Some(rename) => change(&e, &rename).await,
        None => {
            assert!(e.is_lite());
            e.exec(&format!("DROP VIEW {}", e.qualified(&view))).await;
            let body = format!("SELECT id FROM {}", e.qualified(&renamed));
            e.exec(&format!("CREATE VIEW {} AS {body}", e.qualified(&view_renamed))).await;
        }
    }
    assert!(tables(&e).await.contains(&view_renamed));
    change(&e, &alter::drop_relation(&driver, &ObjectKind::View, &schema, &view_renamed, false)).await;
    change(&e, &alter::drop_relation(&driver, &ObjectKind::Table, &schema, &renamed, false)).await;
    let listed = tables(&e).await;
    assert!(!listed.contains(&renamed) && !listed.contains(&view_renamed), "{listed:?}");
});

// Postgres refuses to drop a table a view depends on unless the drop cascades.
each_engine!(async fn a_cascading_drop_takes_the_dependents(e) {
    if !e.is_postgres() {
        return;
    }
    let (driver, schema) = (e.driver(), e.schema());
    let (table, view) = (unique_table("cascade"), unique_table("cascade_v"));
    e.create_temp_table(&e.auto_pk_table(&e.qualified(&table)), &table).await;
    e.exec(&format!("CREATE VIEW {} AS SELECT id FROM {}", e.qualified(&view), e.qualified(&table))).await;
    e.defer(format!("DROP VIEW IF EXISTS {}", e.qualified(&view)));
    let plain = alter::drop_relation(&driver, &ObjectKind::Table, &schema, &table, false);
    let err = e.app.execute_statement(&e.id, "e2e-change", &plain).await.unwrap_err();
    assert_eq!(err.code, "2BP01", "{err:?}");
    change(&e, &alter::drop_relation(&driver, &ObjectKind::Table, &schema, &table, true)).await;
    let listed = tables(&e).await;
    assert!(!listed.contains(&table) && !listed.contains(&view), "{listed:?}");
});

each_engine!(async fn object_drops_run(e) {
    // ClickHouse has no constraints or triggers; clickhouse_skip_indexes_and_functions_drop covers the rest.
    if e.is_clickhouse() {
        return;
    }
    let (driver, schema, lite) = (e.driver(), e.schema(), e.is_lite());
    let (parent, child) = (unique_table("objp"), unique_table("objc"));
    let (pq, cq) = (e.qualified(&parent), e.qualified(&child));
    e.create_temp_table(&e.auto_pk_table(&pq), &parent).await;
    e.create_temp_table(
        &format!(
            "CREATE TABLE {cq} (id INT PRIMARY KEY, email VARCHAR(100), parent_id INT, qty INT,
                CONSTRAINT {child}_uq UNIQUE (email),
                CONSTRAINT {child}_ck CHECK (qty > 0),
                CONSTRAINT {child}_fk FOREIGN KEY (parent_id) REFERENCES {pq} (id))"
        ),
        &child,
    )
    .await;
    e.exec(&format!("CREATE INDEX {child}_idx ON {cq} (qty)")).await;
    let (touch, add, tidy) = (format!("{child}_touch"), format!("{child}_add"), format!("{child}_tidy"));
    if lite {
        e.exec(&format!("CREATE TRIGGER {child}_trg BEFORE INSERT ON {cq} FOR EACH ROW BEGIN SELECT 1; END")).await;
    } else if e.is_postgres() {
        e.exec(&format!("CREATE FUNCTION {touch}() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$")).await;
        e.defer(format!("DROP FUNCTION IF EXISTS {touch}()"));
        e.exec(&format!("CREATE TRIGGER {child}_trg BEFORE INSERT ON {cq} FOR EACH ROW EXECUTE FUNCTION {touch}()")).await;
        e.exec(&format!("CREATE FUNCTION {add}(a integer, b integer) RETURNS integer LANGUAGE sql AS 'SELECT a + b'")).await;
        e.exec(&format!("CREATE PROCEDURE {tidy}() LANGUAGE sql AS 'SELECT 1'")).await;
    } else if e.is_sqlserver() {
        e.exec(&format!("CREATE TRIGGER {child}_trg ON {cq} AFTER INSERT AS SET NOCOUNT ON")).await;
        e.exec(&format!("CREATE FUNCTION {add}(@a INT, @b INT) RETURNS INT AS BEGIN RETURN @a + @b END")).await;
        e.exec(&format!("CREATE PROCEDURE {tidy} AS SELECT 1")).await;
    } else {
        e.exec(&format!("CREATE TRIGGER {child}_trg BEFORE INSERT ON {cq} FOR EACH ROW SET NEW.qty = NEW.qty")).await;
        e.exec(&format!("CREATE FUNCTION {add}(a INT, b INT) RETURNS INT DETERMINISTIC RETURN a + b")).await;
        e.exec(&format!("CREATE PROCEDURE {tidy}() SELECT 1")).await;
    }
    if !lite {
        e.defer(format!("DROP FUNCTION IF EXISTS {add}{}", if e.is_postgres() { "(integer, integer)" } else { "" }));
        e.defer(format!("DROP PROCEDURE IF EXISTS {tidy}{}", if e.is_postgres() { "()" } else { "" }));
    }
    let drop = |object: &ObjectRef, kind: ConstraintKind| {
        alter::drop_object(&driver, object, kind, false).unwrap_or_else(|| panic!("no DROP for {object:?}"))
    };

    let index = e.app.list_indexes(&e.id, &schema, &child).await.unwrap().into_iter().find(|i| i.name == format!("{child}_idx"));
    let index = index.expect("the index is listed");
    let object = ObjectRef { schema: index.schema, name: index.name, kind: ObjectKind::Index, table: index.table, args: String::new() };
    change(&e, &drop(&object, ConstraintKind::Other)).await;
    assert!(!e.app.list_indexes(&e.id, &schema, &child).await.unwrap().iter().any(|i| i.name == object.name));

    let trigger = e.app.list_triggers(&e.id, &schema, &child).await.unwrap().remove(0);
    let object = ObjectRef { schema: trigger.schema, name: trigger.name, kind: ObjectKind::Trigger, table: trigger.table, args: String::new() };
    change(&e, &drop(&object, ConstraintKind::Other)).await;
    assert!(e.app.list_triggers(&e.id, &schema, &child).await.unwrap().is_empty());

    // SQLite can't drop a constraint or define a routine, so the rest is for the others.
    if lite {
        assert!(alter::drop_object(&driver, &ObjectRef { kind: ObjectKind::Constraint, name: "x".into(), ..Default::default() }, ConstraintKind::Unique, false).is_none());
        return;
    }
    // Drop the foreign key first since MySQL's uses an index the other constraints may share.
    for kind in ["FOREIGN KEY", "UNIQUE", "CHECK", "PRIMARY KEY"] {
        let constraints = e.app.list_constraints(&e.id, &schema, &child).await.unwrap();
        let found = constraints.into_iter().find(|c| c.kind == kind).unwrap_or_else(|| panic!("no {kind} listed"));
        let object = ObjectRef { schema: found.schema, name: found.name, kind: ObjectKind::Constraint, table: found.table, args: String::new() };
        change(&e, &drop(&object, ConstraintKind::parse(kind))).await;
        let left = e.app.list_constraints(&e.id, &schema, &child).await.unwrap();
        assert!(!left.iter().any(|c| c.kind == kind), "[{}] {kind} still listed: {left:?}", e.kind.name());
    }

    for name in [&add, &tidy] {
        let routine = e.app.list_routines(&e.id, &schema).await.unwrap().into_iter().find(|r| &r.name == name);
        let routine = routine.unwrap_or_else(|| panic!("{name} is listed"));
        let object = ObjectRef { schema: routine.schema, name: routine.name, kind: routine.kind, table: String::new(), args: routine.args };
        change(&e, &drop(&object, ConstraintKind::Other)).await;
        assert!(!e.app.list_routines(&e.id, &schema).await.unwrap().iter().any(|r| &r.name == name));
    }
});

// The tree's Edit script, changed and run whole as the editor runs it, replaces the routine.
each_engine!(async fn an_edited_routine_script_replaces_the_routine(e) {
    if e.is_lite() {
        return;
    }
    let (driver, schema) = (e.driver(), e.schema());
    let (add, tidy) = (unique_table("edit_fn"), unique_table("edit_proc"));
    let (create_function, create_procedure) = if e.is_postgres() {
        (
            format!("CREATE FUNCTION {add}(a integer) RETURNS integer LANGUAGE sql AS 'SELECT a + 1'"),
            Some(format!("CREATE PROCEDURE {tidy}() LANGUAGE sql AS 'SELECT 1 + 1'")),
        )
    } else if e.is_sqlserver() {
        (
            format!("CREATE FUNCTION {add}(@a INT) RETURNS INT AS BEGIN RETURN @a + 1 END"),
            Some(format!("CREATE PROCEDURE {tidy} AS BEGIN SELECT 1; SELECT 1 + 1; END")),
        )
    } else if e.is_clickhouse() {
        (format!("CREATE FUNCTION {add} AS (a) -> a + 1"), None)
    } else {
        (
            format!("CREATE FUNCTION {add}(a INT) RETURNS INT DETERMINISTIC RETURN a + 1"),
            Some(format!("DELIMITER //\nCREATE PROCEDURE {tidy}() BEGIN SELECT 1; SELECT 1 + 1; END//\nDELIMITER ;")),
        )
    };
    e.exec(&create_function).await;
    e.defer(format!("DROP FUNCTION IF EXISTS {add}{}", if e.is_postgres() { "(integer)" } else { "" }));
    let mut names = vec![add];
    if let Some(create) = create_procedure {
        e.exec(&create).await;
        e.defer(format!("DROP PROCEDURE IF EXISTS {tidy}{}", if e.is_postgres() { "()" } else { "" }));
        names.push(tidy);
    }
    for name in names {
        let routine = e.app.list_routines(&e.id, &schema).await.unwrap().into_iter().find(|r| r.name == name);
        let routine = routine.unwrap_or_else(|| panic!("[{}] {name} is listed", e.kind.name()));
        let object = ObjectRef { schema: routine.schema, name, kind: routine.kind, table: String::new(), args: routine.args };
        let ddl = e.app.object_ddl(&e.id, &object).await.unwrap();
        let script = edit_script(&driver, &object, &ddl).unwrap_or_else(|| panic!("[{}] {ddl}", e.kind.name()));
        assert!(script.contains("+ 1"), "[{}] {script}", e.kind.name());
        e.exec(&script.replace("+ 1", "+ 2")).await;
        let edited = e.app.object_ddl(&e.id, &object).await.unwrap();
        assert!(edited.contains("+ 2") && !edited.contains("+ 1"), "[{}] {edited}", e.kind.name());
    }
});

each_engine!(async fn a_backup_reads_the_schema_it_was_asked_for(e) {
    // libSQL has the one schema.
    if e.is_lite() {
        return;
    }
    let other = unique_table("backup_schema");
    let table = unique_table("twin");
    // MySQL's and ClickHouse's schemas are databases. SQL Server's live inside one, and drop only once empty.
    let create = match e.kind {
        Kind::Postgres | Kind::SqlServer => format!("CREATE SCHEMA {other}"),
        _ => format!("CREATE DATABASE {other}"),
    };
    e.exec(&create).await;
    e.defer(match e.kind {
        Kind::Postgres => format!("DROP SCHEMA IF EXISTS {other} CASCADE"),
        Kind::SqlServer => format!("DROP SCHEMA IF EXISTS {other}"),
        _ => format!("DROP DATABASE IF EXISTS {other}"),
    });
    let (here, there) = (e.qualified(&table), barsql_sql::qualified_table(&e.driver(), &other, &table));
    e.create_temp_table(&format!("CREATE TABLE {here} (v VARCHAR(20))"), &table).await;
    e.exec(&format!("INSERT INTO {here} VALUES ('default')")).await;
    e.exec(&format!("CREATE TABLE {there} (v VARCHAR(20))")).await;
    e.defer(format!("DROP TABLE IF EXISTS {there}"));
    e.exec(&format!("INSERT INTO {there} VALUES ('other')")).await;
    let path = e.write(&format!("{table}.sql"), "");
    let req = BackupRequest { schema: other.clone(), table: table.clone(), structure: false, data: true, path: path.clone().into() };
    let (tx, _rx) = async_channel::unbounded();
    e.app.backup_table(&e.id, "e2e-backup", req, tx).await.unwrap();
    let script = std::fs::read_to_string(&path).unwrap();
    assert!(script.contains("'other'") && !script.contains("'default'"), "{script}");
});

// Postgres adds its foreign keys after the data, and MySQL turns the checks off while the file runs.
each_engine!(async fn a_self_referencing_table_restores(e) {
    // ClickHouse has no foreign keys to restore.
    if e.is_clickhouse() {
        return;
    }
    let table = unique_table("staff");
    let q = e.qualified(&table);
    e.create_temp_table(&format!("CREATE TABLE {q} (id INT PRIMARY KEY, manager_id INT, FOREIGN KEY (manager_id) REFERENCES {q} (id))"), &table).await;
    // InnoDB checks each row, so insert the manager first. The backup still writes it last, since MySQL
    // reads rows by id and the UPDATE moves it to the end of the Postgres heap.
    e.exec(&format!("INSERT INTO {q} VALUES (250, NULL)")).await;
    let rows: Vec<String> = (1..250).map(|i| format!("({i}, 250)")).collect();
    e.exec(&format!("INSERT INTO {q} VALUES {}", rows.join(", "))).await;
    e.exec(&format!("UPDATE {q} SET manager_id = NULL WHERE id = 250")).await;
    let path = e.write(&format!("{table}.sql"), "");
    let req = BackupRequest { schema: e.schema(), table: table.clone(), structure: true, data: true, path: path.clone().into() };
    let (tx, _rx) = async_channel::unbounded();
    e.app.backup_table(&e.id, "e2e-backup", req, tx).await.unwrap();
    e.exec(&format!("DROP TABLE {q}")).await;
    restore(&e, &path).await;
    assert_eq!(e.count(&table).await, 250);
    let constraints = e.app.list_constraints(&e.id, &e.schema(), &table).await.unwrap();
    assert!(constraints.iter().any(|c| c.kind == "FOREIGN KEY"), "the key is back: {constraints:?}");
});

// MySQL can't quote a value over max_allowed_packet, so the backup must fail rather than write NULL.
each_engine!(async fn an_oversized_value_fails_the_backup(e) {
    if !e.is_mysql() {
        return;
    }
    let packet = snapshot(&e, "SELECT @@max_allowed_packet").await[0][0].parse::<u64>().unwrap();
    let table = unique_table("huge");
    let q = e.qualified(&table);
    e.create_temp_table(&format!("CREATE TABLE {q} (b LONGBLOB)"), &table).await;
    e.exec(&format!("INSERT INTO {q} VALUES (REPEAT('x', {}))", packet / 2 + 1)).await;
    let path = e.write(&format!("{table}.sql"), "untouched");
    let req = BackupRequest { schema: e.schema(), table, structure: false, data: true, path: path.clone().into() };
    let (tx, _rx) = async_channel::unbounded();
    let err = e.app.backup_table(&e.id, "e2e-backup", req, tx).await.unwrap_err();
    assert!(err.message.contains("max_allowed_packet"), "{err:?}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "untouched");
});

// A data-skipping index belongs to its table, and a SQL function to the server.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clickhouse_skip_indexes_and_functions_drop() {
    run(Kind::ClickHouse, |e| async move {
        let (driver, schema) = (e.driver(), e.schema());
        let (table, function) = (unique_table("chobj"), unique_table("chfn"));
        let q = e.qualified(&table);
        e.create_temp_table(
            &format!("CREATE TABLE {q} (id UInt32, tag String) ENGINE = MergeTree ORDER BY id"),
            &table,
        )
        .await;
        e.exec(&format!("ALTER TABLE {q} ADD INDEX {table}_tag tag TYPE set(100) GRANULARITY 1")).await;
        let indexes = e.app.list_indexes(&e.id, &schema, &table).await.unwrap();
        assert_eq!(
            indexes.iter().map(|i| (i.name.as_str(), i.is_primary)).collect::<Vec<_>>(),
            [("PRIMARY", true), (format!("{table}_tag").as_str(), false)]
        );
        let skip = indexes.into_iter().find(|i| !i.is_primary).unwrap();
        let object = ObjectRef {
            schema: skip.schema,
            name: skip.name,
            kind: ObjectKind::Index,
            table: skip.table,
            args: String::new(),
        };
        let ddl = e.app.object_ddl(&e.id, &object).await.unwrap();
        assert!(ddl.contains("ADD INDEX") && ddl.contains("TYPE set(100)"), "{ddl}");
        change(&e, &alter::drop_object(&driver, &object, ConstraintKind::Other, false).unwrap()).await;
        assert_eq!(e.app.list_indexes(&e.id, &schema, &table).await.unwrap().len(), 1, "only the primary key is left");

        e.exec(&format!("CREATE FUNCTION {function} AS (a, b) -> a * b")).await;
        e.defer(format!("DROP FUNCTION IF EXISTS {function}"));
        let routines = e.app.list_routines(&e.id, &schema).await.unwrap();
        let routine = routines.into_iter().find(|r| r.name == function).expect("the function is listed");
        let object = ObjectRef {
            schema: routine.schema,
            name: routine.name,
            kind: routine.kind,
            table: String::new(),
            args: routine.args,
        };
        // The server keeps its own formatting of the body.
        let ddl = e.app.object_ddl(&e.id, &object).await.unwrap();
        assert!(ddl.contains("(a, b) -> (a * b)"), "{ddl}");
        change(&e, &alter::drop_object(&driver, &object, ConstraintKind::Other, false).unwrap()).await;
        assert!(!e.app.list_routines(&e.id, &schema).await.unwrap().iter().any(|r| r.name == function));
    })
    .await
}
