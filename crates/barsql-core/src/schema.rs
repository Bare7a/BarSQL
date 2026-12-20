use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ColumnInfo {
    pub name: String,
    pub data_type: String,
    pub is_nullable: bool,
    pub is_primary: bool,
    pub is_foreign: bool,
    // Empty when the referenced table is in the column's own schema.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub foreign_schema: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub foreign_table: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub foreign_column: String,
    // The key's name, or SQLite's number for it, which tells two keys to the same table apart.
    #[serde(skip)]
    pub foreign_key: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub default_val: String,
    // Filled in by the server: identity, auto_increment, rowid alias.
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_identity: bool,
    // Generated, computed, MATERIALIZED or ALIAS. It takes no value on insert.
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_computed: bool,
    // The values it takes from a fixed list: an enum's labels, or the ones a CHECK on it lists.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub enum_values: Vec<String>,
}

impl ColumnInfo {
    // What a loader stores for the referenced schema: nothing when it is the column's own.
    pub fn other_schema(own: &str, referenced: String) -> String {
        if referenced == own { String::new() } else { referenced }
    }

    pub fn foreign_schema_in<'a>(&'a self, own: &'a str) -> &'a str {
        if self.foreign_schema.is_empty() { own } else { &self.foreign_schema }
    }

    // Whether this column's key points at `schema.table`, the column living in `own`.
    pub fn references(&self, own: &str, schema: &str, table: &str) -> bool {
        self.is_foreign
            && self.foreign_table.eq_ignore_ascii_case(table)
            && self.foreign_schema_in(own).eq_ignore_ascii_case(schema)
    }
}

fn is_false(v: &bool) -> bool {
    !*v
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableInfo {
    pub schema: String,
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
}

// One row per column of a key pointing at the table; a multi-column key's rows share `key`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReferencingKey {
    pub schema: String,
    pub table: String,
    pub key: String,
    pub column: String,
    pub referenced_column: String,
}

// A table's size as the catalog estimates it: rows, and bytes of data and indexes. None where it keeps no figure.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableSize {
    pub rows: Option<i64>,
    pub bytes: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub enum ObjectKind {
    #[default]
    Table,
    View,
    MaterializedView,
    Index,
    Constraint,
    Trigger,
    Function,
    Procedure,
    Other(String),
}

impl ObjectKind {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Table => "table",
            Self::View => "view",
            Self::MaterializedView => "materialized view",
            Self::Index => "index",
            Self::Constraint => "constraint",
            Self::Trigger => "trigger",
            Self::Function => "function",
            Self::Procedure => "procedure",
            Self::Other(kind) => kind,
        }
    }

    pub fn parse(kind: &str) -> Self {
        match kind {
            "table" => Self::Table,
            "view" => Self::View,
            "materialized view" => Self::MaterializedView,
            "index" => Self::Index,
            "constraint" => Self::Constraint,
            "trigger" => Self::Trigger,
            "function" => Self::Function,
            "procedure" => Self::Procedure,
            other => Self::Other(other.to_string()),
        }
    }

    pub fn is_relation(&self) -> bool {
        matches!(self, Self::Table | Self::View | Self::MaterializedView)
    }

    pub fn for_relation(table_type: &str) -> Self {
        match table_type.to_lowercase().as_str() {
            "view" => Self::View,
            "materialized view" => Self::MaterializedView,
            _ => Self::Table,
        }
    }
}

impl fmt::Display for ObjectKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for ObjectKind {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ObjectKind {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Self::parse(&String::deserialize(deserializer)?))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexInfo {
    pub name: String,
    pub schema: String,
    pub table: String,
    pub columns: Vec<String>,
    pub is_primary: bool,
    pub is_unique: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub method: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConstraintInfo {
    pub name: String,
    pub schema: String,
    pub table: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub columns: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ref_table: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ref_columns: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub definition: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerInfo {
    pub name: String,
    pub schema: String,
    pub table: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub timing: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub events: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutineInfo {
    pub name: String,
    pub schema: String,
    pub kind: ObjectKind,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub return_type: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub args: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FunctionKind {
    #[default]
    Scalar,
    Aggregate,
    Window,
    // Returns rows, so it belongs in FROM.
    Table,
    // Runs with CALL or EXEC, never inside an expression.
    Procedure,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FunctionSignature {
    // Without the parentheses: "target jsonb, path text[]".
    pub args: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub returns: String,
}

// A function as the server lists it. Built-ins and user functions alike.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FunctionInfo {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub schema: String,
    pub kind: FunctionKind,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub signatures: Vec<FunctionSignature>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    pub builtin: bool,
    // ClickHouse names are case-sensitive unless the server marks them otherwise.
    #[serde(default, skip_serializing_if = "is_false")]
    pub case_sensitive: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub alias_to: String,
    // Needs its schema to be called: a T-SQL scalar function, or a Postgres one off the search path.
    #[serde(default, skip_serializing_if = "is_false")]
    pub qualified_only: bool,
    // The extension or origin that provides it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source: String,
}

// What a server says it can call, for completion and hover.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FunctionList {
    pub functions: Vec<FunctionInfo>,
    // ClickHouse aggregate combinator suffixes, like If and State.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub combinators: Vec<String>,
    // A MySQL-protocol server that is MariaDB, which lacks some MySQL functions and has its own.
    #[serde(default, skip_serializing_if = "is_false")]
    pub mariadb: bool,
}

// `table` is only set for indexes, constraints and triggers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectRef {
    pub schema: String,
    pub name: String,
    pub kind: ObjectKind,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub table: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub args: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaInfo {
    pub name: String,
}

// A database on the server, for connections that list them all.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DatabaseInfo {
    pub name: String,
    // The login may connect. Postgres lists databases it can't open.
    pub can_connect: bool,
    // Created by the server, like Postgres' postgres or SQL Server's master. Hidden unless asked for.
    pub system: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaTables {
    pub schema: String,
    pub tables: Vec<TableInfo>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SchemaBundle {
    pub status: ConnectionStatus,
    pub schemas: Vec<SchemaInfo>,
    pub loaded_tables: Vec<SchemaTables>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionStatus {
    pub connected: bool,
    pub database: String,
    pub schema: String,
    pub user: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub host: String,
    // As the server words it, like "17.2 (Debian 17.2-1.pgdg120+1)". Empty where the engine doesn't say.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub version: String,
}

pub fn primary_keys(columns: &[ColumnInfo]) -> Vec<String> {
    columns.iter().filter(|c| c.is_primary).map(|c| c.name.clone()).collect()
}

pub fn column_exists(columns: &[ColumnInfo], name: &str) -> bool {
    columns.iter().any(|c| c.name == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(name: &str, primary: bool) -> ColumnInfo {
        ColumnInfo { name: name.into(), is_primary: primary, ..Default::default() }
    }

    #[test]
    fn primary_keys_keep_column_order() {
        assert_eq!(
            primary_keys(&[column("id", true), column("name", false), column("role_id", true)]),
            ["id", "role_id"]
        );
        assert!(primary_keys(&[column("x", false)]).is_empty());
        assert!(primary_keys(&[]).is_empty());
    }

    #[test]
    fn a_key_into_another_schema_references_that_schemas_table() {
        let local = ColumnInfo { is_foreign: true, foreign_table: "users".into(), ..column("user_id", false) };
        let remote = ColumnInfo { foreign_schema: "auth".into(), ..local.clone() };
        assert!(local.references("public", "public", "Users"));
        assert!(!local.references("public", "auth", "users"));
        assert!(remote.references("public", "auth", "users"));
        assert!(!remote.references("public", "public", "users"));
        assert_eq!(remote.foreign_schema_in("public"), "auth");
        assert_eq!(ColumnInfo::other_schema("public", "public".into()), "");
        assert_eq!(ColumnInfo::other_schema("public", "auth".into()), "auth");
        let json = serde_json::to_value(&remote).unwrap();
        assert_eq!(json["foreignSchema"], "auth");
        assert!(serde_json::to_value(&local).unwrap().get("foreignSchema").is_none());
    }
}
