// The SQLite catalog, over any LiteSource. Pragmas are read through their table-valued forms and joined, so a
// tree expansion is one query even over HTTP.

use std::sync::LazyLock;

use barsql_core::schema::primary_keys;
use std::collections::{HashMap, HashSet};

use barsql_core::{
    Check, ColumnInfo, ConstraintInfo, Dependent, DriverType, ForeignKey, FunctionInfo, FunctionKind, FunctionList,
    Identity, IndexInfo, ObjectKind, ObjectRef, PrimaryKey, QueryError, RefAction, ReferencingKey, StructColumn,
    StructIndex, TableInfo, TableStructure, TriggerInfo,
};
use barsql_sql::ddl::{join_ddl, render_create_index, terminate_statement, unsupported_ddl};
use barsql_sql::enum_values;
use barsql_sql::structure::create_sql::{column_item, item_column, names_in, paren_body, split_create_table};
use regex::Regex;

use super::{LiteRow, LiteSource, LiteValue};
use crate::dump::DumpColumn;

const LITE: DriverType = DriverType::Sqlite;

fn text(value: &str) -> LiteValue {
    LiteValue::Text(value.to_string())
}

// The column as the table spells it. A key naming no column takes a one-column primary key, or is left out.
pub(crate) fn referencing_keys(src: &mut dyn LiteSource, table: &str) -> Result<Vec<ReferencingKey>, QueryError> {
    let rows = src.query(
        "SELECT m.name, f.id, f.\"from\", COALESCE(
                (SELECT name FROM pragma_table_info(?1) WHERE name = f.\"to\" COLLATE NOCASE),
                f.\"to\",
                (SELECT name FROM pragma_table_info(?1) WHERE pk = 1
                    AND (SELECT count(*) FROM pragma_table_info(?1) WHERE pk > 0) = 1))
        FROM sqlite_master m JOIN pragma_foreign_key_list(m.name) f
        WHERE m.type = 'table' AND f.\"table\" = ?1 COLLATE NOCASE
        ORDER BY m.name, f.id, f.seq",
        &[text(table)],
    )?;
    Ok(rows
        .rows
        .iter()
        .filter_map(|r| {
            Some(ReferencingKey {
                schema: "main".into(),
                table: r.text(0),
                key: r.int(1).to_string(),
                column: r.text(2),
                referenced_column: r.opt_text(3)?,
            })
        })
        .collect())
}

pub(crate) fn tables(src: &mut dyn LiteSource) -> Result<Vec<TableInfo>, QueryError> {
    let rows = src.query(
        "SELECT type, name FROM sqlite_master
        WHERE type IN ('table','view') AND lower(substr(name, 1, 7)) <> 'sqlite_'
        ORDER BY name",
        &[],
    )?;
    Ok(rows.rows.iter().map(|r| TableInfo { schema: "main".into(), kind: r.text(0), name: r.text(1) }).collect())
}

// Unlike table_info, table_xinfo lists generated columns: hidden 2 (virtual) or 3 (stored). Hidden 1 is a virtual
// table's hidden column, which SELECT * leaves out too. A column in several foreign keys takes the first. No pragma
// lists the CHECKs, so the first row brings the table's DDL for them.
pub(crate) fn columns(src: &mut dyn LiteSource, table: &str) -> Result<Vec<ColumnInfo>, QueryError> {
    let rows = src.query(
        "SELECT x.name, x.type, x.\"notnull\", x.dflt_value, x.pk, x.hidden, f.\"table\", f.\"to\", f.id,
            EXISTS (SELECT 1 FROM pragma_index_list(?1) WHERE origin = 'pk'),
            CASE WHEN x.cid = 0 THEN (SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?1) END
        FROM pragma_table_xinfo(?1) x
        LEFT JOIN pragma_foreign_key_list(?1) f ON f.\"from\" = x.name
        ORDER BY x.cid, f.id, f.seq",
        &[text(table)],
    )?;
    let ddl = rows.rows.first().and_then(|r| r.opt_text(10)).unwrap_or_default();
    let checks = enum_values::ddl_checks(&ddl, &LITE);
    let mut out: Vec<ColumnInfo> = Vec::new();
    for r in &rows.rows {
        let name = r.text(0);
        let hidden = r.int(5);
        if hidden == 1 || out.last().is_some_and(|c| c.name == name) {
            continue;
        }
        let foreign_table = r.text(6);
        out.push(ColumnInfo {
            enum_values: enum_values::from_checks(&name, &checks, &LITE),
            name,
            data_type: r.text(1),
            is_nullable: r.int(2) == 0,
            is_primary: r.int(4) > 0,
            is_foreign: !foreign_table.is_empty(),
            foreign_column: if foreign_table.is_empty() { String::new() } else { r.text(7) },
            foreign_key: r.text(8),
            foreign_table,
            default_val: r.text(3),
            is_computed: matches!(hidden, 2 | 3),
            ..Default::default()
        });
    }
    // A lone INTEGER PRIMARY KEY is an alias for the rowid, which SQLite fills in. In a WITHOUT ROWID table, or
    // declared INTEGER PRIMARY KEY DESC, it's an ordinary column that SQLite keeps in an index of origin "pk".
    let key_index = rows.rows.first().is_some_and(|r| r.int(9) == 1);
    if !key_index && let [key] = out.iter_mut().filter(|c| c.is_primary).collect::<Vec<_>>().as_mut_slice() {
        key.is_identity = key.data_type.eq_ignore_ascii_case("integer");
    }
    Ok(out)
}

struct IndexEntry {
    name: String,
    unique: bool,
    // "c" for CREATE INDEX, "u" for a UNIQUE constraint, "pk" for PRIMARY KEY.
    origin: String,
    // Expression parts have no name and are left out.
    columns: Vec<String>,
    partial: bool,
    expression: bool,
    sql: String,
}

// In pragma_index_list order.
fn index_entries(src: &mut dyn LiteSource, table: &str) -> Result<Vec<IndexEntry>, QueryError> {
    let rows = src.query(
        "SELECT il.name, il.\"unique\", il.origin, il.partial, ii.name, ii.cid, m.sql
        FROM pragma_index_list(?1) il
        LEFT JOIN pragma_index_info(il.name) ii
        LEFT JOIN sqlite_master m ON m.type = 'index' AND m.name = il.name
        ORDER BY il.seq, ii.seqno",
        &[text(table)],
    )?;
    let mut out: Vec<IndexEntry> = Vec::new();
    for r in &rows.rows {
        let name = r.text(0);
        if out.last().is_none_or(|e| e.name != name) {
            out.push(IndexEntry {
                name,
                unique: r.int(1) == 1,
                origin: r.text(2),
                columns: Vec::new(),
                partial: r.int(3) == 1,
                expression: false,
                sql: r.text(6),
            });
        }
        let entry = out.last_mut().expect("pushed");
        match r.opt_text(4) {
            Some(column) => entry.columns.push(column),
            None if r.int(5) == -2 => entry.expression = true,
            None => {}
        }
    }
    Ok(out)
}

struct ForeignKeyEntry {
    ref_table: String,
    columns: Vec<String>,
    // Empty when the key references the target's primary key implicitly.
    ref_columns: Vec<String>,
    on_update: String,
    on_delete: String,
}

fn foreign_key_entries(src: &mut dyn LiteSource, table: &str) -> Result<Vec<ForeignKeyEntry>, QueryError> {
    let rows = src.query(
        "SELECT id, \"table\", \"from\", \"to\", on_update, on_delete FROM pragma_foreign_key_list(?1) ORDER BY id, seq",
        &[text(table)],
    )?;
    let mut out: Vec<(i64, ForeignKeyEntry)> = Vec::new();
    for r in &rows.rows {
        if out.last().is_none_or(|(id, _)| *id != r.int(0)) {
            let key = ForeignKeyEntry {
                ref_table: r.text(1),
                columns: Vec::new(),
                ref_columns: Vec::new(),
                on_update: r.text(4),
                on_delete: r.text(5),
            };
            out.push((r.int(0), key));
        }
        let key = &mut out.last_mut().expect("pushed").1;
        key.columns.push(r.text(2));
        if let Some(to) = r.opt_text(3) {
            key.ref_columns.push(to);
        }
    }
    Ok(out.into_iter().map(|(_, key)| key).collect())
}

fn index_info(entry: IndexEntry, table: &str) -> IndexInfo {
    IndexInfo {
        name: entry.name,
        schema: "main".into(),
        table: table.to_string(),
        columns: entry.columns,
        is_primary: entry.origin == "pk",
        is_unique: entry.unique,
        method: String::new(),
    }
}

pub(crate) fn indexes(src: &mut dyn LiteSource, table: &str) -> Result<Vec<IndexInfo>, QueryError> {
    Ok(index_entries(src, table)?.into_iter().map(|e| index_info(e, table)).collect())
}

// No pragma lists CHECK constraints, so they only show up in the table's DDL.
pub(crate) fn constraints(src: &mut dyn LiteSource, table: &str) -> Result<Vec<ConstraintInfo>, QueryError> {
    let mut out = Vec::new();
    let pks = primary_keys(&columns(src, table)?);
    if !pks.is_empty() {
        out.push(ConstraintInfo {
            schema: "main".into(),
            table: table.to_string(),
            kind: "PRIMARY KEY".into(),
            columns: pks,
            ..Default::default()
        });
    }
    for e in index_entries(src, table)?.into_iter().filter(|e| e.origin == "u") {
        out.push(ConstraintInfo {
            name: e.name,
            schema: "main".into(),
            table: table.to_string(),
            kind: "UNIQUE".into(),
            columns: e.columns,
            ..Default::default()
        });
    }
    out.extend(foreign_key_entries(src, table)?.into_iter().map(|key| ConstraintInfo {
        schema: "main".into(),
        table: table.to_string(),
        kind: "FOREIGN KEY".into(),
        columns: key.columns,
        ref_table: key.ref_table,
        ref_columns: key.ref_columns,
        ..Default::default()
    }));
    Ok(out)
}

// The pragmas give the shape, the CREATE TABLE the rest: collations, AUTOINCREMENT, generated expressions, checks.
pub(crate) fn structure(src: &mut dyn LiteSource, table: &str) -> Result<TableStructure, QueryError> {
    let master = src.query("SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?1", &[text(table)])?;
    let create_sql = master.rows.first().map(|r| r.text(0)).unwrap_or_default();
    let items: HashMap<String, String> = split_create_table(&create_sql)
        .map(|split| {
            let named =
                split.items.iter().filter_map(|item| Some((item_column(item)?.to_lowercase(), item.to_string())));
            named.collect()
        })
        .unwrap_or_default();
    let rows = src.query(
        "SELECT name, type, \"notnull\", dflt_value, pk, hidden FROM pragma_table_xinfo(?1) ORDER BY cid",
        &[text(table)],
    )?;
    let mut keys: Vec<(i64, String)> = Vec::new();
    let mut columns = Vec::new();
    for r in rows.rows.iter().filter(|r| r.int(5) != 1) {
        let name = r.text(0);
        let parsed = items.get(&name.to_lowercase()).and_then(|item| column_item(item));
        let clause = |kind: &str| parsed.as_ref()?.clauses.iter().find(|(k, _)| k == kind).map(|(_, text)| *text);
        let autoincrement = clause("primary").is_some_and(|text| text.to_ascii_uppercase().contains("AUTOINCREMENT"));
        let collation = clause("collate").map(|text| text[7..].trim().to_string()).unwrap_or_default();
        let generated = clause("generated").or_else(|| clause("as")).and_then(paren_body).unwrap_or_default();
        if r.int(4) > 0 {
            keys.push((r.int(4), name.clone()));
        }
        columns.push(StructColumn {
            name,
            data_type: r.text(1),
            nullable: r.int(2) == 0,
            default: r.text(3),
            identity: if autoincrement { Identity::AutoIncrement } else { Identity::None },
            generated: generated.to_string(),
            collation,
            ..Default::default()
        });
    }
    keys.sort();
    let primary_key = (!keys.is_empty())
        .then(|| PrimaryKey { name: String::new(), columns: keys.into_iter().map(|(_, column)| column).collect() });

    let mut entries = index_entries(src, table)?;
    // The structure editor lists indexes by name.
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    let indexes: Vec<StructIndex> = entries
        .into_iter()
        .filter(|e| e.origin != "pk")
        .map(|e| StructIndex {
            constraint: e.origin == "u",
            unique: e.unique,
            // An expression part has no column, so the index is shown as written.
            definition: if e.partial || e.expression { e.sql } else { String::new() },
            name: e.name,
            columns: e.columns,
            ..Default::default()
        })
        .collect();

    let foreign_keys: Vec<ForeignKey> = foreign_key_entries(src, table)?
        .into_iter()
        .map(|key| ForeignKey {
            ref_table: key.ref_table,
            columns: key.columns,
            ref_columns: key.ref_columns,
            on_update: RefAction::parse(&key.on_update),
            on_delete: RefAction::parse(&key.on_delete),
            ..Default::default()
        })
        .collect();

    let checks = enum_values::ddl_checks(&create_sql, &LITE)
        .into_iter()
        .map(|expression| Check { name: String::new(), expression: expression.to_string() })
        .collect();
    let dependents = src.query(
        "SELECT type, name, sql FROM sqlite_master
        WHERE tbl_name = ?1 AND type IN ('index', 'trigger') AND sql IS NOT NULL
        ORDER BY type, name",
        &[text(table)],
    )?;
    let mut dependents: Vec<Dependent> =
        dependents.rows.iter().map(|r| Dependent { kind: r.text(0), name: r.text(1), sql: r.text(2) }).collect();
    dependents.extend(referring(src, table)?);
    Ok(TableStructure {
        schema: "main".into(),
        name: table.to_string(),
        columns,
        primary_key,
        indexes,
        foreign_keys,
        checks,
        create_sql,
        dependents,
        sorting_key: String::new(),
    })
}

// Views using the table, directly or via other views, in dependency order; then other tables' triggers naming them.
fn referring(src: &mut dyn LiteSource, table: &str) -> Result<Vec<Dependent>, QueryError> {
    let rows = src.query(
        "SELECT type, name, tbl_name, sql FROM sqlite_master WHERE type IN ('view', 'trigger') AND sql IS NOT NULL ORDER BY name",
        &[],
    )?;
    let views: Vec<(String, String, HashSet<String>)> = rows
        .rows
        .iter()
        .filter(|r| r.text(0) == "view")
        .map(|r| (r.text(1), r.text(3), names_in(&r.text(3))))
        .collect();
    let mut named: HashSet<String> = HashSet::from([table.to_lowercase()]);
    let mut used: Vec<usize> = Vec::new();
    while let Some(ix) = (0..views.len()).find(|ix| !used.contains(ix) && !views[*ix].2.is_disjoint(&named)) {
        named.insert(views[ix].0.to_lowercase());
        used.push(ix);
    }
    let mut ordered: Vec<usize> = Vec::new();
    while ordered.len() < used.len() {
        let before = ordered.len();
        for &ix in &used {
            let waits = used.iter().any(|&other| {
                other != ix && !ordered.contains(&other) && views[ix].2.contains(&views[other].0.to_lowercase())
            });
            if !ordered.contains(&ix) && !waits {
                ordered.push(ix);
            }
        }
        // A cycle can't be created, but a stalled pass shouldn't loop.
        if ordered.len() == before {
            ordered.extend(used.iter().filter(|ix| !ordered.contains(ix)).collect::<Vec<_>>());
        }
    }
    let mut out: Vec<Dependent> = ordered
        .into_iter()
        .map(|ix| Dependent { kind: "view".into(), name: views[ix].0.clone(), sql: views[ix].1.clone() })
        .collect();
    let triggers = rows.rows.iter().filter(|r| r.text(0) == "trigger" && !r.text(2).eq_ignore_ascii_case(table));
    for r in triggers.filter(|r| !names_in(&r.text(3)).is_disjoint(&named)) {
        out.push(Dependent { kind: "referring trigger".into(), name: r.text(1), sql: r.text(3) });
    }
    Ok(out)
}

pub(crate) fn triggers(src: &mut dyn LiteSource, table: &str) -> Result<Vec<TriggerInfo>, QueryError> {
    let rows = src.query(
        "SELECT name, COALESCE(sql, '') FROM sqlite_master WHERE type = 'trigger' AND tbl_name = ?1 ORDER BY name",
        &[text(table)],
    )?;
    Ok(rows
        .rows
        .iter()
        .map(|r| {
            let (timing, events) = parse_trigger_head(&r.text(1));
            TriggerInfo { name: r.text(0), schema: "main".into(), table: table.to_string(), timing, events }
        })
        .collect())
}

// One row per calling form, folded by name. Window-capable aggregates and pure window functions share the
// type 'w', so both count as aggregates. Table-valued functions like json_each are modules and aren't listed.
// SQL can't define functions here, so everything listed ships with the build or a loaded extension, whose
// functions the SQLite engine marks as its own. FTS5's bm25 and snippet are listed as not built in only because
// FTS5 registers them late. The JSON operators -> and ->> are listed too.
pub(crate) fn functions(src: &mut dyn LiteSource) -> Result<FunctionList, QueryError> {
    let rows = src.query(
        "SELECT name, MAX(type IN ('a', 'w'))
        FROM pragma_function_list
        WHERE name GLOB '[A-Za-z_]*'
        GROUP BY name
        ORDER BY name",
        &[],
    )?;
    let functions = rows
        .rows
        .iter()
        .map(|r| FunctionInfo {
            name: r.text(0),
            builtin: true,
            kind: if r.int(1) == 1 { FunctionKind::Aggregate } else { FunctionKind::Scalar },
            ..Default::default()
        })
        .collect();
    Ok(FunctionList { functions, ..Default::default() })
}

// Generated columns and a virtual table's hidden columns both take no value.
pub(crate) fn dump_columns(src: &mut dyn LiteSource, table: &str) -> Result<Vec<DumpColumn>, QueryError> {
    let rows = src.query("SELECT name, type, hidden FROM pragma_table_xinfo(?1)", &[text(table)])?;
    Ok(rows
        .rows
        .iter()
        .map(|r| DumpColumn { name: r.text(0), data_type: r.text(1), generated: r.int(2) != 0, ..Default::default() })
        .collect())
}

pub(crate) fn object_ddl(src: &mut dyn LiteSource, object: &ObjectRef) -> Result<String, QueryError> {
    match object.kind {
        ObjectKind::Table | ObjectKind::View => relation_ddl(src, &object.kind, &object.name),
        ObjectKind::Trigger => master_ddl(src, "trigger", &object.name),
        ObjectKind::Index => index_ddl(src, object),
        ObjectKind::Constraint => relation_ddl(src, &ObjectKind::Table, &object.table),
        _ => Err(QueryError::message(unsupported_ddl(&LITE, &object.kind))),
    }
}

// NULL sql gives an empty definition, not an error.
fn master_ddl(src: &mut dyn LiteSource, object_type: &str, name: &str) -> Result<String, QueryError> {
    let rows =
        src.query("SELECT sql FROM sqlite_master WHERE type = ?1 AND name = ?2", &[text(object_type), text(name)])?;
    match rows.rows.first() {
        None => Err(QueryError::message(format!("{object_type} {name} not found"))),
        Some(r) => Ok(terminate_statement(&r.text(0))),
    }
}

// SQLite stores standalone indexes as separate statements, so append them to the table's.
fn relation_ddl(src: &mut dyn LiteSource, kind: &ObjectKind, name: &str) -> Result<String, QueryError> {
    let base = master_ddl(src, kind.as_str(), name)?;
    if *kind != ObjectKind::Table {
        return Ok(base);
    }
    let rows = src.query(
        "SELECT sql FROM sqlite_master WHERE type = 'index' AND tbl_name = ?1 AND sql IS NOT NULL ORDER BY name",
        &[text(name)],
    )?;
    let mut blocks = vec![base];
    blocks.extend(rows.rows.iter().map(|r| terminate_statement(&r.text(0))));
    Ok(join_ddl(&blocks))
}

// Implicit indexes have NULL sql, so synthesize them.
fn index_ddl(src: &mut dyn LiteSource, object: &ObjectRef) -> Result<String, QueryError> {
    let stored = master_ddl(src, "index", &object.name);
    if let Ok(ddl) = &stored
        && !ddl.is_empty()
    {
        return Ok(ddl.clone());
    }
    let Some(entry) = index_entries(src, &object.table)?.into_iter().find(|e| e.name == object.name) else {
        return stored;
    };
    let synth = render_create_index(&LITE, &index_info(entry, &object.table));
    if !synth.is_empty() {
        return Ok(synth);
    }
    Err(QueryError::message(format!("index {} is created implicitly by its constraint", object.name)))
}

static TRIGGER_HEAD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)(?-u:\b)CREATE[\t\n\f\r ]+(?:TEMP(?:ORARY)?[\t\n\f\r ]+)?TRIGGER[\t\n\f\r ]+(?:IF[\t\n\f\r ]+NOT[\t\n\f\r ]+EXISTS[\t\n\f\r ]+)?(.*?)[\t\n\f\r ]+ON[\t\n\f\r ]").unwrap()
});

// Parses timing and event from the stored CREATE TRIGGER. SQLite defaults to BEFORE.
pub(crate) fn parse_trigger_head(ddl: &str) -> (String, String) {
    let Some(caps) = TRIGGER_HEAD.captures(ddl) else {
        return (String::new(), String::new());
    };
    let words: Vec<String> = after_name(&caps[1]).split_whitespace().map(barsql_sql::to_upper).collect();
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    let (timing, rest) = match words.as_slice() {
        ["INSTEAD", "OF", rest @ ..] => ("INSTEAD OF", rest),
        ["AFTER", rest @ ..] => ("AFTER", rest),
        ["BEFORE", rest @ ..] => ("BEFORE", rest),
        rest => ("BEFORE", rest),
    };
    let event = match rest.first() {
        Some(&ev @ ("INSERT" | "UPDATE" | "DELETE")) => ev,
        _ => "",
    };
    (timing.into(), event.into())
}

// Skips the trigger's possibly quoted, possibly schema-qualified name.
fn after_name(head: &str) -> &str {
    let mut rest = head.trim_start();
    loop {
        let close = match rest.chars().next() {
            Some('[') => Some(']'),
            Some(quote @ ('"' | '`' | '\'')) => Some(quote),
            _ => None,
        };
        let end = match close {
            Some(close) => {
                let mut end = rest.len();
                let mut chars = rest.char_indices().skip(1).peekable();
                while let Some((ix, c)) = chars.next() {
                    if c == close {
                        if close != ']' && chars.peek().is_some_and(|&(_, next)| next == close) {
                            chars.next();
                            continue;
                        }
                        end = ix + c.len_utf8();
                        break;
                    }
                }
                end
            }
            None => rest.find(|c: char| c.is_whitespace() || c == '.').unwrap_or(rest.len()),
        };
        rest = &rest[end..];
        match rest.trim_start().strip_prefix('.') {
            Some(next) => rest = next.trim_start(),
            None => return rest,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trigger_heads() {
        let cases = [
            ("CREATE TRIGGER t AFTER INSERT ON x BEGIN SELECT 1; END", ("AFTER", "INSERT")),
            ("create temp trigger if not exists t instead of update of a on v begin end", ("INSTEAD OF", "UPDATE")),
            ("CREATE TRIGGER t DELETE ON x BEGIN END", ("BEFORE", "DELETE")),
            ("CREATE TRIGGER insert_audit AFTER DELETE ON x BEGIN END", ("AFTER", "DELETE")),
            ("CREATE TRIGGER \"after insert\" DELETE ON x BEGIN END", ("BEFORE", "DELETE")),
            ("CREATE TRIGGER main.[instead of] BEFORE INSERT ON x BEGIN END", ("BEFORE", "INSERT")),
            ("CREATE TRIGGER `a``b` UPDATE OF deleted_at, after_x ON x BEGIN END", ("BEFORE", "UPDATE")),
            ("not a trigger", ("", "")),
        ];
        for (ddl, (timing, event)) in cases {
            assert_eq!(parse_trigger_head(ddl), (timing.to_string(), event.to_string()), "{ddl}");
        }
    }
}
