use std::collections::HashMap;

use barsql_core::SqlDialect;
use barsql_db::Cell;
use barsql_sql::dml::{hex_digits, is_binary_type, is_bit_column, is_bit_string};
use barsql_sql::{Dialect, quote_ident_in, quote_literal_in};
use serde::de::{Deserialize, Deserializer, MapAccess, Visitor};
use serde_json::Value as Json;
use serde_json::value::RawValue;

pub const EXPORT_CHUNK_ROWS: usize = 5000;
// SQL INSERTs go into this table when none is named.
pub const DEFAULT_TABLE: &str = "results";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExportFormat {
    Text,
    Csv,
    Json,
    Markdown,
    Sql,
}

pub const EXPORT_FORMATS: [ExportFormat; 5] =
    [ExportFormat::Text, ExportFormat::Csv, ExportFormat::Json, ExportFormat::Markdown, ExportFormat::Sql];

impl ExportFormat {
    pub fn id(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Csv => "csv",
            Self::Json => "json",
            Self::Markdown => "markdown",
            Self::Sql => "sql",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Text => "Text",
            Self::Csv => "CSV",
            Self::Json => "JSON",
            Self::Markdown => "Markdown",
            Self::Sql => "SQL INSERT",
        }
    }

    pub fn ext(self) -> &'static str {
        match self {
            Self::Text => "txt",
            Self::Csv => "csv",
            Self::Json => "json",
            Self::Markdown => "md",
            Self::Sql => "sql",
        }
    }

    pub fn parse(id: &str) -> Option<Self> {
        EXPORT_FORMATS.into_iter().find(|f| f.id() == id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportChunk {
    pub text: String,
    // Rows in this chunk, not cumulative.
    pub rows: usize,
}

// Emits a chunk every `rows_per_chunk` rows. Joining every chunk's text gives the whole export.
pub struct Exporter {
    format: ExportFormat,
    json_keys: Vec<String>,
    // Column indices in the order their keys are written.
    json_order: Vec<usize>,
    json_columns: Vec<bool>,
    // MySQL reads a quoted literal into a BIT column as bytes, so its digits go as a b'1010' literal instead.
    bit_columns: Vec<bool>,
    // Bytes show as \x hex, which would go back as that text, so they go as the dialect's binary literal.
    binary_columns: Vec<bool>,
    sql_prefix: String,
    // SQL INSERTs are written for this dialect, or as ANSI SQL without one.
    dialect: Option<SqlDialect>,
    pending: String,
    pending_rows: usize,
    written: usize,
    rows_per_chunk: usize,
}

impl Exporter {
    pub fn new(
        format: ExportFormat,
        columns: &[String],
        column_types: &[String],
        table_name: Option<&str>,
        dialect: Option<SqlDialect>,
        rows_per_chunk: usize,
    ) -> Self {
        let header = match format {
            ExportFormat::Csv => columns.iter().map(|c| escape_csv(c)).collect::<Vec<_>>().join(","),
            ExportFormat::Markdown => format!(
                "| {} |\n| {} |",
                columns.iter().map(|c| md_cell(c)).collect::<Vec<_>>().join(" | "),
                columns.iter().map(|_| "---").collect::<Vec<_>>().join(" | ")
            ),
            _ => String::new(),
        };
        let quote = |id: &str| match dialect {
            Some(dialect) => quote_ident_in(Dialect::of(dialect), id),
            None => format!("\"{}\"", id.replace('"', "\"\"")),
        };
        let table = table_name.filter(|t| !t.is_empty()).unwrap_or(DEFAULT_TABLE);
        let sql_prefix = format!(
            "INSERT INTO {} ({}) VALUES (",
            quote(table),
            columns.iter().map(|c| quote(c)).collect::<Vec<_>>().join(", ")
        );
        // JSON columns nest instead of being string-wrapped, as in the row JSON viewer.
        let json_columns = (0..columns.len())
            .map(|i| column_types.get(i).is_some_and(|t| t.to_ascii_lowercase().contains("json")))
            .collect();
        let bit_columns =
            (0..columns.len()).map(|i| column_types.get(i).is_some_and(|t| is_bit_column(dialect, t))).collect();
        let binary_columns =
            (0..columns.len()).map(|i| column_types.get(i).is_some_and(|t| is_binary_column(dialect, t))).collect();
        let json_keys = json_keys(columns);
        Self {
            format,
            json_order: key_order(json_keys.iter().map(String::as_str)),
            json_keys,
            json_columns,
            bit_columns,
            binary_columns,
            sql_prefix,
            dialect,
            pending: header,
            pending_rows: 0,
            written: 0,
            rows_per_chunk: rows_per_chunk.max(1),
        }
    }

    pub fn push(&mut self, cells: &[Cell<'_>]) -> Option<ExportChunk> {
        let (open, sep) = match self.format {
            ExportFormat::Json => ("[\n", ",\n"),
            ExportFormat::Csv | ExportFormat::Markdown => ("\n", "\n"),
            ExportFormat::Sql | ExportFormat::Text => ("", "\n"),
        };
        let mut pending = std::mem::take(&mut self.pending);
        pending.push_str(if self.written == 0 { open } else { sep });
        self.write_row(cells, &mut pending);
        self.pending = pending;
        self.written += 1;
        self.pending_rows += 1;
        if self.written.is_multiple_of(self.rows_per_chunk) {
            return Some(self.take());
        }
        None
    }

    pub fn finish(mut self) -> Option<ExportChunk> {
        let (close, empty) = match self.format {
            ExportFormat::Json => ("\n]", "[]"),
            _ => ("", ""),
        };
        self.pending.push_str(if self.written == 0 { empty } else { close });
        (!self.pending.is_empty()).then(|| self.take())
    }

    fn take(&mut self) -> ExportChunk {
        let chunk = ExportChunk { text: std::mem::take(&mut self.pending), rows: self.pending_rows };
        self.pending_rows = 0;
        chunk
    }

    fn write_row(&self, cells: &[Cell<'_>], out: &mut String) {
        match self.format {
            ExportFormat::Text => {
                for (i, cell) in cells.iter().enumerate() {
                    if i > 0 {
                        out.push('\t');
                    }
                    out.push_str(cell.display().unwrap_or_default());
                }
            }
            ExportFormat::Csv => {
                for (i, cell) in cells.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    if let Some(s) = cell.display() {
                        push_csv(out, s);
                    }
                }
            }
            ExportFormat::Markdown => {
                out.push_str("| ");
                for (i, cell) in cells.iter().enumerate() {
                    if i > 0 {
                        out.push_str(" | ");
                    }
                    push_md(out, cell.display().unwrap_or_default());
                }
                out.push_str(" |");
            }
            ExportFormat::Sql => {
                out.push_str(&self.sql_prefix);
                for (i, c) in cells.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    let value = match c {
                        Cell::Text(s) if self.binary_columns.get(i) == Some(&true) => binary_literal(s, self.dialect),
                        _ => None,
                    }
                    .unwrap_or_else(|| sql_literal(*c, self.dialect, self.bit_columns.get(i) == Some(&true)));
                    out.push_str(&value);
                }
                out.push_str(");");
            }
            ExportFormat::Json if self.json_keys.is_empty() => out.push_str("  {}"),
            ExportFormat::Json => {
                out.push_str("  {\n");
                for (n, &i) in self.json_order.iter().enumerate() {
                    if n > 0 {
                        out.push_str(",\n");
                    }
                    out.push_str("    ");
                    write_json_string(out, &self.json_keys[i]);
                    out.push_str(": ");
                    match cells.get(i).copied().unwrap_or(Cell::Null) {
                        Cell::Text(s) if self.json_columns[i] => match JsonValue::parse(s) {
                            Some(value) => value.write(out, "    "),
                            None => write_json_string(out, s),
                        },
                        Cell::Null => out.push_str("null"),
                        Cell::Bool(b) => out.push_str(if b { "true" } else { "false" }),
                        Cell::Number("NaN" | "Infinity" | "-Infinity") => out.push_str("null"),
                        Cell::Number(s) => out.push_str(s),
                        Cell::Text(s) => write_json_string(out, s),
                    }
                }
                out.push_str("\n  }");
            }
        }
    }
}

pub fn export_to_string<'a>(
    format: ExportFormat,
    columns: &[String],
    column_types: &[String],
    table_name: Option<&str>,
    dialect: Option<SqlDialect>,
    rows: impl IntoIterator<Item = Vec<Cell<'a>>>,
) -> String {
    let mut exporter = Exporter::new(format, columns, column_types, table_name, dialect, EXPORT_CHUNK_ROWS);
    let mut out = String::new();
    for row in rows {
        if let Some(chunk) = exporter.push(&row) {
            out.push_str(&chunk.text);
        }
    }
    if let Some(chunk) = exporter.finish() {
        out.push_str(&chunk.text);
    }
    out
}

// A repeated name gains _2, _3…, so a join's second `id` keeps its value.
fn json_keys(columns: &[String]) -> Vec<String> {
    let mut taken = std::collections::HashSet::new();
    columns
        .iter()
        .map(|column| {
            let (mut key, mut n) = (column.clone(), 1);
            while !taken.insert(key.clone()) {
                n += 1;
                key = format!("{column}_{n}");
            }
            key
        })
        .collect()
}

// Same text the grid shows. None for NULL.
pub fn cell_text(cell: Cell<'_>) -> Option<String> {
    cell.display().map(str::to_string)
}

pub fn escape_csv(cell: &str) -> String {
    // Quote '' too so re-import can tell it apart from NULL.
    let needs_quote = cell.is_empty()
        || cell == "\\."
        || cell.contains(['"', ',', '\n', '\r'])
        || cell.chars().next().is_some_and(is_space);
    if needs_quote { format!("\"{}\"", cell.replace('"', "\"\"")) } else { cell.to_string() }
}

// Defuses formula injection in cells starting with = + - @, also behind tabs and carriage returns, but leaves plain
// numbers like -5 alone.
pub fn defuse_csv_formula(s: &str) -> String {
    if needs_formula_guard(s) { format!("'{s}") } else { s.to_string() }
}

// Text that already looks guarded is guarded again, so import can always strip one '.
pub fn needs_formula_guard(s: &str) -> bool {
    let s = s.trim_start_matches('\'');
    s.trim_start_matches(['\t', '\r']).starts_with(['=', '+', '-', '@']) && !number_is_finite(s)
}

// escape_csv(defuse_csv_formula(s)) without the copies.
fn push_csv(out: &mut String, s: &str) {
    let guard = needs_formula_guard(s);
    let quote = s.contains(['"', ',', '\n', '\r'])
        || !guard && (s.is_empty() || s == "\\." || s.chars().next().is_some_and(is_space));
    if quote {
        out.push('"');
    }
    if guard {
        out.push('\'');
    }
    for (i, part) in s.split('"').enumerate() {
        if i > 0 {
            out.push_str("\"\"");
        }
        out.push_str(part);
    }
    if quote {
        out.push('"');
    }
}

fn md_cell(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    push_md(&mut out, s);
    out
}

fn push_md(out: &mut String, s: &str) {
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '|' => out.push_str("\\|"),
            '\r' => {
                chars.next_if_eq(&'\n');
                out.push(' ');
            }
            '\n' => out.push(' '),
            c => out.push(c),
        }
    }
}

pub fn sql_literal(cell: Cell<'_>, dialect: Option<SqlDialect>, bit_column: bool) -> String {
    match (cell, dialect) {
        (Cell::Null, _) => "NULL".into(),
        (Cell::Text(s), _) if bit_column && is_bit_string(s) => format!("b'{s}'"),
        // T-SQL has no TRUE or FALSE, and its bit columns take 1 and 0.
        (Cell::Bool(b), Some(SqlDialect::TSql)) => if b { "1" } else { "0" }.into(),
        (Cell::Bool(true), _) => "TRUE".into(),
        (Cell::Bool(false), _) => "FALSE".into(),
        (Cell::Number(s @ ("NaN" | "Infinity" | "-Infinity")), dialect) => non_finite_literal(s, dialect),
        (Cell::Number(s), _) => s.to_string(),
        (Cell::Text(s), Some(dialect)) => quote_literal_in(dialect, s),
        (Cell::Text(s), None) => format!("'{}'", s.replace('\'', "''")),
    }
}

// SQLite counts a declared BLOB, ClickHouse a FixedString, which holds raw bytes more often than a String does.
pub fn is_binary_column(dialect: Option<SqlDialect>, data_type: &str) -> bool {
    match dialect {
        Some(SqlDialect::Sqlite) => {
            let t = data_type.to_ascii_uppercase();
            t.contains("BLOB") && !["INT", "CHAR", "CLOB", "TEXT"].iter().any(|k| t.contains(k))
        }
        Some(SqlDialect::ClickHouse) => data_type.contains("FixedString"),
        _ => is_binary_type(dialect, data_type),
    }
}

// As row edits bind bytes: MySQL and SQL Server binary takes any text as its bytes, SQLite and ClickHouse only \x hex.
// Postgres reads '\x..' into bytea as it is.
fn binary_literal(text: &str, dialect: Option<SqlDialect>) -> Option<String> {
    let hex = match (hex_digits(text), dialect) {
        (Some(hex), _) => hex.to_ascii_uppercase(),
        (None, Some(SqlDialect::MySql | SqlDialect::TSql)) => text.bytes().map(|b| format!("{b:02X}")).collect(),
        (None, _) => return None,
    };
    match dialect? {
        SqlDialect::MySql | SqlDialect::Sqlite => Some(format!("X'{hex}'")),
        SqlDialect::TSql => Some(format!("0x{hex}")),
        SqlDialect::ClickHouse => Some(format!("unhex('{hex}')")),
        SqlDialect::Postgres => None,
    }
}

// NaN and ±Infinity aren't SQL. Postgres takes them quoted, ClickHouse as nan and inf, and SQLite stores NaN as NULL
// and reads 9e999 as infinity.
fn non_finite_literal(shown: &str, dialect: Option<SqlDialect>) -> String {
    match (dialect, shown) {
        (Some(SqlDialect::ClickHouse), "NaN") => "nan".into(),
        (Some(SqlDialect::ClickHouse), "Infinity") => "inf".into(),
        (Some(SqlDialect::ClickHouse), _) => "-inf".into(),
        (Some(SqlDialect::Sqlite), "NaN") => "NULL".into(),
        (Some(SqlDialect::Sqlite), "Infinity") => "9e999".into(),
        (Some(SqlDialect::Sqlite), _) => "-9e999".into(),
        _ => format!("'{shown}'"),
    }
}

// Matches \t \n \v \f \r, the Zs space separators, U+2028, U+2029 and U+FEFF.
pub fn is_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}'
    )
}

// True for blank text or a finite decimal number. No hex, no Infinity.
fn number_is_finite(s: &str) -> bool {
    let trimmed = s.trim_matches(is_space);
    if trimmed.is_empty() {
        return true;
    }
    let unsigned = trimmed.strip_prefix(['+', '-']).unwrap_or(trimmed);
    let (mantissa, exponent) = match unsigned.find(['e', 'E']) {
        Some(ix) => (&unsigned[..ix], Some(&unsigned[ix + 1..])),
        None => (unsigned, None),
    };
    let (int, frac) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = |p: &str| p.bytes().all(|b| b.is_ascii_digit());
    let mantissa_ok = digits(int) && digits(frac) && !(int.is_empty() && frac.is_empty());
    let exponent_ok = exponent.is_none_or(|e| {
        let e = e.strip_prefix(['+', '-']).unwrap_or(e);
        !e.is_empty() && digits(e)
    });
    mantissa_ok && exponent_ok && trimmed.parse::<f64>().is_ok_and(f64::is_finite)
}

// Two-space indents when `pretty`, compact otherwise. None if the text isn't valid JSON.
pub fn restringify_json(text: &str, pretty: bool) -> Option<String> {
    let value = JsonValue::from_json(serde_json::from_str::<Json>(text).ok()?);
    let mut out = String::new();
    if pretty {
        value.write(&mut out, "");
    } else {
        value.write_compact(&mut out);
    }
    Some(out)
}

// Renders with two-space indents and writes non-finite numbers as null.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum JsonValue {
    Null,
    Bool(bool),
    Number(f64),
    // Already formatted, straight from the grid.
    NumberText(String),
    String(String),
    Array(Vec<JsonValue>),
    Object(JsonObject),
}

// Integer-index keys come first in ascending order, then the rest in insertion order. A repeated key
// keeps its first position but its last value.
#[derive(Debug, Clone, Default)]
pub(crate) struct JsonObject {
    entries: Vec<(String, JsonValue)>,
    // Key to entry position, built once the object outgrows a linear scan.
    index: Option<HashMap<String, usize>>,
}

const INDEX_FROM: usize = 16;

impl PartialEq for JsonObject {
    fn eq(&self, other: &Self) -> bool {
        self.entries == other.entries
    }
}

impl JsonObject {
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(crate) fn insert(&mut self, key: String, value: JsonValue) {
        let found = match &self.index {
            Some(index) => index.get(&key).copied(),
            None => self.entries.iter().position(|(k, _)| *k == key),
        };
        if let Some(ix) = found {
            self.entries[ix].1 = value;
            return;
        }
        if let Some(index) = &mut self.index {
            index.insert(key.clone(), self.entries.len());
        } else if self.entries.len() + 1 >= INDEX_FROM {
            let keys = self.entries.iter().map(|(k, _)| k.clone()).chain([key.clone()]);
            self.index = Some(keys.enumerate().map(|(i, k)| (k, i)).collect());
        }
        self.entries.push((key, value));
    }

    pub(crate) fn ordered(&self) -> Vec<&(String, JsonValue)> {
        key_order(self.entries.iter().map(|(k, _)| k.as_str())).into_iter().map(|i| &self.entries[i]).collect()
    }
}

// Positions of integer-index keys in ascending order, then the rest in insertion order.
fn key_order<'a>(keys: impl Iterator<Item = &'a str>) -> Vec<usize> {
    let (mut indexed, mut rest) = (Vec::new(), Vec::new());
    for (i, key) in keys.enumerate() {
        match array_index(key) {
            Some(n) => indexed.push((n, i)),
            None => rest.push(i),
        }
    }
    indexed.sort_by_key(|&(n, _)| n);
    indexed.into_iter().map(|(_, i)| i).chain(rest).collect()
}

// An object's members in their order, repeats included, each value as its text.
struct RawEntries<'a>(Vec<(String, &'a RawValue)>);

impl<'de> Deserialize<'de> for RawEntries<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Members;
        impl<'de> Visitor<'de> for Members {
            type Value = RawEntries<'de>;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a JSON object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut entries = Vec::new();
                while let Some(entry) = map.next_entry::<String, &'de RawValue>()? {
                    entries.push(entry);
                }
                Ok(RawEntries(entries))
            }
        }
        deserializer.deserialize_map(Members)
    }
}

fn array_index(key: &str) -> Option<u32> {
    let n: u32 = key.parse().ok()?;
    (n != u32::MAX && n.to_string() == key).then_some(n)
}

impl JsonValue {
    pub(crate) fn from_cell(cell: Cell<'_>) -> Self {
        match cell {
            Cell::Null => Self::Null,
            Cell::Bool(b) => Self::Bool(b),
            Cell::Number(s) => Self::NumberText(s.to_string()),
            Cell::Text(s) => Self::String(s.to_string()),
        }
    }

    // Numbers keep their text, which an f64 would round. None if the text isn't valid JSON.
    pub(crate) fn parse(text: &str) -> Option<Self> {
        Self::from_raw(serde_json::from_str::<&RawValue>(text).ok()?.get(), 0)
    }

    // Each level reads its children's text again. Past serde_json's nesting limit, or out of f64 range, it's not JSON.
    fn from_raw(raw: &str, depth: usize) -> Option<Self> {
        if depth > 128 {
            return None;
        }
        Some(match raw.as_bytes().first()? {
            b'{' => {
                let mut object = JsonObject::default();
                for (key, value) in serde_json::from_str::<RawEntries>(raw).ok()?.0 {
                    object.insert(key, Self::from_raw(value.get(), depth + 1)?);
                }
                Self::Object(object)
            }
            b'[' => {
                let items = serde_json::from_str::<Vec<&RawValue>>(raw).ok()?;
                let items = items.into_iter().map(|item| Self::from_raw(item.get(), depth + 1));
                Self::Array(items.collect::<Option<_>>()?)
            }
            b'"' => Self::String(serde_json::from_str(raw).ok()?),
            b't' => Self::Bool(true),
            b'f' => Self::Bool(false),
            b'n' => Self::Null,
            _ if raw.parse::<f64>().is_ok_and(f64::is_finite) => Self::NumberText(raw.to_string()),
            _ => return None,
        })
    }

    // Integers keep every digit, since an f64 rounds a bigint id past 2^53.
    pub(crate) fn from_json(json: Json) -> Self {
        match json {
            Json::Null => Self::Null,
            Json::Bool(b) => Self::Bool(b),
            Json::Number(n) if n.is_i64() || n.is_u64() => Self::NumberText(n.to_string()),
            Json::Number(n) => Self::Number(n.as_f64().unwrap_or(f64::NAN)),
            Json::String(s) => Self::String(s),
            Json::Array(items) => Self::Array(items.into_iter().map(Self::from_json).collect()),
            Json::Object(map) => {
                let mut object = JsonObject::default();
                for (k, v) in map {
                    object.insert(k, Self::from_json(v));
                }
                Self::Object(object)
            }
        }
    }

    pub(crate) fn write(&self, out: &mut String, indent: &str) {
        match self {
            Self::Null => out.push_str("null"),
            Self::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Self::Number(f) if f.is_finite() => out.push_str(ryu_js::Buffer::new().format(*f)),
            Self::Number(_) => out.push_str("null"),
            Self::NumberText(s) if matches!(s.as_str(), "NaN" | "Infinity" | "-Infinity") => out.push_str("null"),
            Self::NumberText(s) => out.push_str(s),
            Self::String(s) => write_json_string(out, s),
            Self::Array(items) if items.is_empty() => out.push_str("[]"),
            Self::Array(items) => {
                let inner = format!("{indent}  ");
                out.push_str("[\n");
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push_str(",\n");
                    }
                    out.push_str(&inner);
                    item.write(out, &inner);
                }
                out.push('\n');
                out.push_str(indent);
                out.push(']');
            }
            Self::Object(object) if object.entries.is_empty() => out.push_str("{}"),
            Self::Object(object) => {
                let inner = format!("{indent}  ");
                out.push_str("{\n");
                for (i, (key, value)) in object.ordered().into_iter().enumerate() {
                    if i > 0 {
                        out.push_str(",\n");
                    }
                    out.push_str(&inner);
                    write_json_string(out, key);
                    out.push_str(": ");
                    value.write(out, &inner);
                }
                out.push('\n');
                out.push_str(indent);
                out.push('}');
            }
        }
    }
}

impl JsonValue {
    pub(crate) fn write_compact(&self, out: &mut String) {
        match self {
            Self::Array(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    item.write_compact(out);
                }
                out.push(']');
            }
            Self::Object(object) => {
                out.push('{');
                for (i, (key, value)) in object.ordered().into_iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write_json_string(out, key);
                    out.push(':');
                    value.write_compact(out);
                }
                out.push('}');
            }
            scalar => scalar.write(out, ""),
        }
    }
}

fn write_json_string(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_restringifies() {
        let text = r#" {"b": 1.50, "2": [true, null, -0, 1e21], "a": {"x": "q\"\u0001"}, "1": {}, "b": 2} "#;
        assert_eq!(
            restringify_json(text, true).unwrap(),
            "{\n  \"1\": {},\n  \"2\": [\n    true,\n    null,\n    0,\n    1e+21\n  ],\n  \"b\": 2,\n  \"a\": {\n    \"x\": \"q\\\"\\u0001\"\n  }\n}"
        );
        assert_eq!(
            restringify_json(text, false).unwrap(),
            r#"{"1":{},"2":[true,null,0,1e+21],"b":2,"a":{"x":"q\"\u0001"}}"#
        );
        assert_eq!(restringify_json("[]", true).unwrap(), "[]");
        assert_eq!(restringify_json("[1,]", true), None);
    }

    #[test]
    fn json_keeps_whole_integers_past_2_pow_53() {
        assert_eq!(
            restringify_json(
                r#"{"id": 9007199254740993, "n": -9223372036854775808, "u": 18446744073709551615}"#,
                false
            )
            .unwrap(),
            r#"{"id":9007199254740993,"n":-9223372036854775808,"u":18446744073709551615}"#
        );
        let out = export_to_string(
            ExportFormat::Json,
            &["doc".into()],
            &["jsonb".into()],
            None,
            None,
            [vec![Cell::Text(r#"{"tweet_id": 1234567890123456789, "ratio": 0.5}"#)]],
        );
        assert!(out.contains(r#""tweet_id": 1234567890123456789"#) && out.contains(r#""ratio": 0.5"#), "{out}");
    }

    #[test]
    fn json_export_keeps_the_text_of_numbers_inside_json_cells() {
        let cells = [r#"{"pi": 0.123456789012345678, "big": 1e+21, "n": [1.50]}"#, r#"{"huge": 1e400}"#];
        let out = export_to_string(
            ExportFormat::Json,
            &["doc".into()],
            &["jsonb".into()],
            None,
            None,
            cells.map(|cell| vec![Cell::Text(cell)]),
        );
        assert!(out.contains(r#""pi": 0.123456789012345678"#) && out.contains(r#""big": 1e+21"#), "{out}");
        assert!(out.contains("1.50") && out.contains(r#""doc": "{\"huge\": 1e400}""#), "{out}");
    }

    #[test]
    fn sql_export_writes_floats_that_arent_finite_as_each_dialect_reads_them() {
        let insert = |dialect, shown| sql_literal(Cell::Number(shown), dialect, false);
        assert_eq!(insert(Some(SqlDialect::Postgres), "NaN"), "'NaN'");
        assert_eq!(insert(Some(SqlDialect::Postgres), "-Infinity"), "'-Infinity'");
        assert_eq!(insert(Some(SqlDialect::ClickHouse), "Infinity"), "inf");
        assert_eq!(insert(Some(SqlDialect::ClickHouse), "NaN"), "nan");
        assert_eq!(insert(Some(SqlDialect::Sqlite), "Infinity"), "9e999");
        assert_eq!(insert(Some(SqlDialect::Sqlite), "NaN"), "NULL");
        assert_eq!(insert(None, "Infinity"), "'Infinity'");
        assert_eq!(insert(Some(SqlDialect::Postgres), "1.5"), "1.5");
    }

    #[test]
    fn sql_export_doubles_quotes_in_identifiers() {
        let out = export_to_string(
            ExportFormat::Sql,
            &["wei\"rd".into()],
            &[String::new()],
            Some("tab\"le"),
            None,
            [vec![Cell::Number("1")]],
        );
        assert!(out.contains(r#"INSERT INTO "tab""le" ("wei""rd") VALUES (1)"#), "{out}");
    }

    #[test]
    fn sql_export_writes_the_connections_dialect() {
        let row = || [vec![Cell::Text(r"it's a\b"), Cell::Bool(true), Cell::Number("2"), Cell::Null]];
        let columns: Vec<String> = ["note", "flag", "n", "gone"].map(String::from).to_vec();
        let insert = |dialect| export_to_string(ExportFormat::Sql, &columns, &[], Some("t"), Some(dialect), row());
        let cases = [
            (
                SqlDialect::Postgres,
                r#"INSERT INTO "t" ("note", "flag", "n", "gone") VALUES (E'it''s a\\b', TRUE, 2, NULL);"#,
            ),
            (
                SqlDialect::MySql,
                "INSERT INTO `t` (`note`, `flag`, `n`, `gone`) VALUES (_utf8mb4 X'6974277320615C62', TRUE, 2, NULL);",
            ),
            (
                SqlDialect::Sqlite,
                r#"INSERT INTO "t" ("note", "flag", "n", "gone") VALUES ('it''s a\b', TRUE, 2, NULL);"#,
            ),
            (SqlDialect::TSql, r"INSERT INTO [t] ([note], [flag], [n], [gone]) VALUES (N'it''s a\b', 1, 2, NULL);"),
            (
                SqlDialect::ClickHouse,
                r"INSERT INTO `t` (`note`, `flag`, `n`, `gone`) VALUES ('it\'s a\\b', TRUE, 2, NULL);",
            ),
        ];
        for (dialect, expected) in cases {
            assert_eq!(insert(dialect), expected, "{dialect:?}");
        }
    }

    #[test]
    fn sql_export_writes_mysql_bits_as_bit_literals() {
        let columns: Vec<String> = ["b", "n", "edited"].map(String::from).to_vec();
        let types: Vec<String> = ["BIT", "INT", "BIT"].map(String::from).to_vec();
        let row = || [vec![Cell::Text("0101"), Cell::Number("2"), Cell::Text("12")]];
        let insert = |dialect| export_to_string(ExportFormat::Sql, &columns, &types, Some("t"), Some(dialect), row());
        // A staged edit that isn't digits stays quoted, for the server to refuse.
        assert_eq!(insert(SqlDialect::MySql), "INSERT INTO `t` (`b`, `n`, `edited`) VALUES (b'0101', 2, '12');");
        assert_eq!(insert(SqlDialect::Postgres), r#"INSERT INTO "t" ("b", "n", "edited") VALUES ('0101', 2, '12');"#);
    }

    #[test]
    fn sql_export_writes_bytes_as_binary_literals() {
        let columns: Vec<String> = ["bin", "note", "word"].map(String::from).to_vec();
        let row = || [vec![Cell::Text(r"\xdeadbeef"), Cell::Text(r"\xdeadbeef"), Cell::Text("hi")]];
        let insert = |dialect, binary: &str, text: &str| {
            let types = [binary, text, binary].map(String::from).to_vec();
            export_to_string(ExportFormat::Sql, &columns, &types, Some("t"), Some(dialect), row())
        };
        assert_eq!(
            insert(SqlDialect::MySql, "VARBINARY", "VARCHAR"),
            r"INSERT INTO `t` (`bin`, `note`, `word`) VALUES (X'DEADBEEF', _utf8mb4 X'5C786465616462656566', X'6869');"
        );
        assert_eq!(
            insert(SqlDialect::Sqlite, "BLOB", "TEXT"),
            r#"INSERT INTO "t" ("bin", "note", "word") VALUES (X'DEADBEEF', '\xdeadbeef', 'hi');"#
        );
        assert_eq!(
            insert(SqlDialect::TSql, "varbinary", "nvarchar"),
            r"INSERT INTO [t] ([bin], [note], [word]) VALUES (0xDEADBEEF, N'\xdeadbeef', 0x6869);"
        );
        assert_eq!(
            insert(SqlDialect::ClickHouse, "Nullable(FixedString(4))", "String"),
            r"INSERT INTO `t` (`bin`, `note`, `word`) VALUES (unhex('DEADBEEF'), '\\xdeadbeef', 'hi');"
        );
        assert_eq!(
            insert(SqlDialect::Postgres, "bytea", "text"),
            r#"INSERT INTO "t" ("bin", "note", "word") VALUES (E'\\xdeadbeef', E'\\xdeadbeef', 'hi');"#
        );
    }

    #[test]
    fn markdown_export_flattens_carriage_returns() {
        let out = export_to_string(
            ExportFormat::Markdown,
            &["v".into()],
            &[String::new()],
            None,
            None,
            [vec![Cell::Text("a\r\nb")], vec![Cell::Text("c\rd")]],
        );
        assert!(out.contains("| a b |") && out.contains("| c d |") && !out.contains('\r'), "{out:?}");
    }

    #[test]
    fn formula_defusing_leaves_numbers_alone() {
        let cases = [
            ("=SUM(A1)", "'=SUM(A1)"),
            ("+1", "+1"),
            ("-5", "-5"),
            ("-x", "'-x"),
            ("@cmd", "'@cmd"),
            ("-1e3", "-1e3"),
            ("-.5", "-.5"),
            ("-5.", "-5."),
            ("-0x10", "'-0x10"),
            ("-Infinity", "'-Infinity"),
            ("-1e400", "'-1e400"),
            ("- 5", "'- 5"),
            ("-5 ", "-5 "),
            ("-", "'-"),
            ("\t=cmd", "'\t=cmd"),
            ("\r@x", "'\r@x"),
            ("\t-5", "\t-5"),
            ("\tx", "\tx"),
            ("'=x", "''=x"),
            ("'-1'::integer", "''-1'::integer"),
            ("'-5", "'-5"),
            ("'plain", "'plain"),
        ];
        for (input, want) in cases {
            assert_eq!(defuse_csv_formula(input), want, "{input:?}");
        }
    }

    #[test]
    fn json_export_keeps_every_column_of_a_repeated_name() {
        let columns: Vec<String> = ["id", "id", "id_2", "Id"].map(String::from).to_vec();
        let row = [vec![Cell::Number("1"), Cell::Number("2"), Cell::Number("3"), Cell::Number("4")]];
        let out = export_to_string(ExportFormat::Json, &columns, &[], None, None, row);
        assert_eq!(out, "[\n  {\n    \"id\": 1,\n    \"id_2\": 2,\n    \"id_2_2\": 3,\n    \"Id\": 4\n  }\n]");
    }

    #[test]
    fn object_key_order() {
        let mut object = JsonObject::default();
        for key in ["b", "10", "a", "2", "01", "b"] {
            object.insert(key.to_string(), JsonValue::Null);
        }
        let keys: Vec<&str> = object.ordered().iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, ["2", "10", "b", "a", "01"]);
    }

    #[test]
    fn large_objects_find_keys_through_an_index() {
        let mut object = JsonObject::default();
        for i in 0..1000 {
            object.insert(format!("k{i}"), JsonValue::Bool(false));
        }
        object.insert("k3".into(), JsonValue::Null);
        object.insert("7".into(), JsonValue::Null);
        assert_eq!(object.index.as_ref().map(HashMap::len), Some(1001));
        let ordered = object.ordered();
        let keys: Vec<&str> = ordered.iter().take(5).map(|(k, _)| k.as_str()).collect();
        assert_eq!((ordered.len(), keys), (1001, vec!["7", "k0", "k1", "k2", "k3"]));
        assert_eq!(ordered[4].1, JsonValue::Null, "a repeated key keeps its place and takes the last value");
    }

    #[test]
    fn row_writing_matches_the_value_model() {
        let columns: Vec<String> = ["a", "2", "doc", "n", "f", "x|y"].map(String::from).to_vec();
        let types: Vec<String> = ["text", "int", "json", "float", "bool", "text"].map(String::from).to_vec();
        let rows = || {
            [
                vec![
                    Cell::Text("=1,\"q\"\r\n"),
                    Cell::Number("2"),
                    Cell::Text(r#"{"z": [1, {"y": null}], "1": "w"}"#),
                    Cell::Number("NaN"),
                    Cell::Bool(true),
                    Cell::Text("a|b\r\nc\rd\ne"),
                ],
                vec![Cell::Text(" "), Cell::Null, Cell::Text("{bad"), Cell::Number("-1.5"), Cell::Null, Cell::Text("")],
                vec![Cell::Text("\\."), Cell::Text("'-x"), Cell::Null],
            ]
        };
        let out = |format| export_to_string(format, &columns, &types, None, None, rows());
        let joined = |cell: &dyn Fn(&str) -> String, sep: &str| -> Vec<String> {
            rows()
                .iter()
                .map(|row| row.iter().map(|c| c.display().map(cell).unwrap_or_default()).collect::<Vec<_>>().join(sep))
                .collect()
        };
        let csv = joined(&|s| escape_csv(&defuse_csv_formula(s)), ",");
        assert_eq!(out(ExportFormat::Csv), format!("a,2,doc,n,f,x|y\n{}", csv.join("\n")));
        let md = joined(&|s| s.replace('|', "\\|").replace("\r\n", " ").replace(['\r', '\n'], " "), " | ");
        let md: Vec<String> = md.iter().map(|row| format!("| {row} |")).collect();
        assert_eq!(
            out(ExportFormat::Markdown),
            format!("| a | 2 | doc | n | f | x\\|y |\n| --- | --- | --- | --- | --- | --- |\n{}", md.join("\n"))
        );
        assert!(csv[0].starts_with("\"'=1,\"\"q\"\"\r\n\",2,") && csv[2] == "\"\\.\",''-x,", "{csv:?}");
        let mut object = JsonObject::default();
        for (column, cell) in columns.iter().zip(rows()[0].clone()) {
            let value = match cell {
                Cell::Text(s) if column == "doc" => JsonValue::parse(s).unwrap(),
                other => JsonValue::from_cell(other),
            };
            object.insert(column.clone(), value);
        }
        let mut want = String::new();
        JsonValue::Object(object).write(&mut want, "");
        let json = out(ExportFormat::Json);
        assert!(json.starts_with(&format!("[\n  {},\n  {{\n    \"2\": null,", want.replace('\n', "\n  "))), "{json}");
        assert!(json.ends_with("\"x|y\": null\n  }\n]"), "{json}");
        assert_eq!(export_to_string(ExportFormat::Json, &[], &[], None, None, [vec![]]), "[\n  {}\n]");
    }
}
