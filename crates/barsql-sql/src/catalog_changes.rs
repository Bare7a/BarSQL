use barsql_core::DriverType;

use crate::lang::tokens::{Token, TokenKind, tokenize};
use crate::split::split_statements;

// The part of the catalog a statement changes, for what to load again after it runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CatalogPart {
    // Tables and views, with their columns.
    Relations,
    // Indexes, constraints and triggers.
    Objects,
    Routines,
    // The schemas, or a server's databases.
    Schemas,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CatalogChange {
    pub part: CatalogPart,
    // Set when the statement names one object with its schema.
    pub schema: Option<String>,
}

const VERBS: [&str; 7] = ["create", "alter", "drop", "rename", "attach", "detach", "exchange"];
// Modifiers and a MySQL DEFINER clause come between a verb and its object, never this many.
const HEAD_LEN: usize = 16;

fn parts(word: &str) -> &'static [CatalogPart] {
    use CatalogPart::*;
    match word {
        "table" | "tables" | "view" | "dictionary" => &[Relations],
        "index" | "trigger" | "constraint" => &[Objects],
        "function" | "procedure" | "proc" | "aggregate" => &[Routines],
        "schema" | "database" => &[Schemas],
        "extension" => &[Routines, Relations],
        _ => &[],
    }
}

// DDL anywhere in `sql` counts, as behind a T-SQL IF or in a routine's body: a false match only loads again.
pub fn catalog_changes(driver: &DriverType, sql: &str) -> Vec<CatalogChange> {
    let mut changes: Vec<CatalogChange> = Vec::new();
    for statement in split_statements(driver, sql) {
        let tokens: Vec<Token> =
            tokenize(statement.text, Some(driver)).into_iter().filter(|t| t.kind != TokenKind::Comment).collect();
        for (at, token) in tokens.iter().enumerate() {
            let found = if token.is_keyword("sp_rename") {
                vec![CatalogChange { part: CatalogPart::Relations, schema: None }]
            } else if VERBS.iter().any(|verb| token.is_keyword(verb)) {
                changes_after(token, &tokens[at + 1..])
            } else {
                continue;
            };
            for change in found {
                if !changes.contains(&change) {
                    changes.push(change);
                }
            }
        }
    }
    changes
}

fn changes_after(verb: &Token, rest: &[Token]) -> Vec<CatalogChange> {
    let head = rest.iter().take(HEAD_LEN).take_while(|t| !t.is_punct("(") && !t.is_punct(";") && !t.is_keyword("as"));
    let Some((at, found)) =
        head.enumerate().find_map(|(i, t)| Some((i, parts(&t.lower))).filter(|(_, p)| !p.is_empty()))
    else {
        // SQLite's ATTACH takes a file without the word DATABASE.
        let attaches = verb.is_keyword("attach") || verb.is_keyword("detach");
        return attaches.then_some(CatalogChange { part: CatalogPart::Schemas, schema: None }).into_iter().collect();
    };
    let schema = schema_of(&rest[at + 1..]);
    found.iter().map(|&part| CatalogChange { part, schema: schema.clone() }).collect()
}

// The schema of the one name after an object word. None for an unqualified name or a list.
fn schema_of(rest: &[Token]) -> Option<String> {
    let skipped = ["if", "not", "exists", "only", "concurrently"];
    let start = rest.iter().position(|t| !skipped.iter().any(|word| t.is_keyword(word)))?;
    let mut names = Vec::new();
    let mut at = start;
    while let Some(part) = rest.get(at).filter(|t| t.is_ident_like()) {
        names.push(part.ident_text());
        if !rest.get(at + 1).is_some_and(|t| t.is_punct(".")) {
            break;
        }
        at += 2;
    }
    if names.len() < 2 || rest.get(at + 1).is_some_and(|t| t.is_punct(",")) {
        return None;
    }
    Some(names.swap_remove(names.len() - 2))
}

#[cfg(test)]
mod tests {
    use super::*;

    // "Relations sales", or "Relations" without a schema.
    fn changes(driver: DriverType, sql: &str) -> Vec<String> {
        let shown = |c: CatalogChange| format!("{:?} {}", c.part, c.schema.unwrap_or_default()).trim_end().to_string();
        catalog_changes(&driver, sql).into_iter().map(shown).collect()
    }

    #[test]
    fn tables_and_views_name_their_schema_when_qualified() {
        let pg = DriverType::Postgres;
        assert_eq!(changes(pg.clone(), "CREATE TABLE sales.orders (id int)"), ["Relations sales"]);
        assert_eq!(changes(pg.clone(), "create table orders (id int)"), ["Relations"]);
        assert_eq!(
            changes(pg.clone(), "ALTER TABLE IF EXISTS ONLY \"Sales\".\"Orders\" ADD c int"),
            ["Relations Sales"]
        );
        assert_eq!(changes(pg.clone(), "DROP TABLE a.t, b.u"), ["Relations"], "a list names more than one");
        assert_eq!(changes(pg.clone(), "CREATE OR REPLACE VIEW s.v AS SELECT * FROM x.t"), ["Relations s"]);
        assert_eq!(changes(pg.clone(), "CREATE MATERIALIZED VIEW mv AS SELECT 1"), ["Relations"]);
        assert_eq!(changes(DriverType::SqlServer, "CREATE TABLE db.dbo.t (id int)"), ["Relations dbo"]);
    }

    #[test]
    fn each_kind_of_object_changes_its_own_part() {
        let pg = DriverType::Postgres;
        assert_eq!(changes(pg.clone(), "CREATE UNIQUE INDEX CONCURRENTLY i ON t (a)"), ["Objects"]);
        assert_eq!(
            changes(pg.clone(), "CREATE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION f()"),
            ["Objects"]
        );
        assert_eq!(
            changes(pg.clone(), "CREATE OR REPLACE FUNCTION f() RETURNS int AS 'SELECT 1' LANGUAGE sql"),
            ["Routines"]
        );
        assert_eq!(changes(pg.clone(), "DROP PROCEDURE IF EXISTS tidy()"), ["Routines"]);
        assert_eq!(changes(pg.clone(), "CREATE SCHEMA sales"), ["Schemas"]);
        assert_eq!(changes(pg.clone(), "CREATE EXTENSION pgcrypto"), ["Routines", "Relations"]);
        let mysql = "CREATE DEFINER=`root`@`%` PROCEDURE `shop`.`tidy`() BEGIN SELECT 1; END";
        assert_eq!(changes(DriverType::MySql, mysql), ["Routines shop"]);
        let view = "CREATE ALGORITHM=MERGE DEFINER=`app`@`localhost` SQL SECURITY DEFINER VIEW shop.v AS SELECT 1";
        assert_eq!(changes(DriverType::MySql, view), ["Relations shop"]);
        assert_eq!(changes(DriverType::MySql, "RENAME TABLE a TO b, c TO d"), ["Relations"]);
        assert_eq!(changes(DriverType::Sqlite, "ATTACH 'other.db' AS other"), ["Schemas"]);
        assert_eq!(changes(DriverType::ClickHouse, "EXCHANGE TABLES a AND b"), ["Relations"]);
    }

    #[test]
    fn t_sql_ddl_counts_wherever_it_sits() {
        let tsql = DriverType::SqlServer;
        assert_eq!(changes(tsql.clone(), "CREATE OR ALTER PROC dbo.tidy AS SELECT 1"), ["Routines dbo"]);
        let guarded = "IF OBJECT_ID('t') IS NOT NULL DROP TABLE t\nCREATE TABLE t (id int)";
        assert_eq!(changes(tsql.clone(), guarded), ["Relations"]);
        assert_eq!(changes(tsql.clone(), "EXEC sp_rename 'dbo.a', 'b'"), ["Relations"]);
        let body = "CREATE PROCEDURE p AS BEGIN CREATE TABLE #t (id int); SELECT 1; END";
        assert_eq!(changes(tsql, body), ["Routines", "Relations"]);
    }

    #[test]
    fn statements_that_leave_the_catalog_alone_change_nothing() {
        let pg = DriverType::Postgres;
        for sql in [
            "SELECT * FROM t",
            "SELECT created, dropped FROM t",
            "INSERT INTO t VALUES (1)",
            "UPDATE t SET a = 'CREATE TABLE x'",
            "TRUNCATE t",
            "-- CREATE TABLE t\nSELECT 1",
            "CREATE ROLE reader",
            "ALTER SYSTEM SET work_mem = '64MB'",
        ] {
            assert!(catalog_changes(&pg, sql).is_empty(), "{sql}");
        }
        assert_eq!(changes(pg, "SELECT 1; CREATE TABLE a (id int); CREATE TABLE b (id int)"), ["Relations"]);
    }
}
