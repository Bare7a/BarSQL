use std::ops::Range;

use barsql_core::{DriverType, ObjectKind, ObjectRef, SqlDialect};

use crate::dialect::Dialect;
use crate::lang::tokens::{Token, TokenKind, tokenize};
use crate::quote::table_ref;

// A routine's DDL as a script that replaces it, or None if the DDL doesn't read as one.
pub fn edit_script(driver: &DriverType, object: &ObjectRef, ddl: &str) -> Option<String> {
    let dialect = Dialect::for_driver(driver).id?;
    // pg_get_functiondef already says CREATE OR REPLACE, with the schema.
    if dialect == SqlDialect::Postgres {
        return Some(ddl.to_string());
    }
    let header = Header::read(driver, ddl)?;
    let (before, after) = (&ddl[..header.create.start], &ddl[header.name.end..]);
    let create = &ddl[header.create.clone()];
    let name = table_ref(driver, &object.schema, &object.name);
    match dialect {
        // As SSMS's Modify does, which keeps the permissions granted on it.
        SqlDialect::TSql => {
            let alter = if create.chars().all(char::is_lowercase) { "alter" } else { "ALTER" };
            Some(format!("{before}{alter} {} {name}{after}", &ddl[header.kind]))
        }
        // MySQL can't replace a routine in place, and a body's own semicolons need another delimiter.
        SqlDialect::MySql => {
            let what = if object.kind == ObjectKind::Procedure { "PROCEDURE" } else { "FUNCTION" };
            let head = &ddl[..header.name.start];
            let body = after.trim_end().strip_suffix(';').unwrap_or(after.trim_end());
            Some(format!("DROP {what} IF EXISTS {name};\nDELIMITER //\n{head}{name}{body}//\nDELIMITER ;\n"))
        }
        // ClickHouse functions belong to the server, not a database.
        SqlDialect::ClickHouse if header.or_replace => Some(ddl.to_string()),
        SqlDialect::ClickHouse => Some(format!("{before}{create} OR REPLACE{}", &ddl[header.create.end..])),
        SqlDialect::Postgres | SqlDialect::Sqlite => None,
    }
}

// Byte ranges of CREATE, the FUNCTION or PROCEDURE keyword and the possibly qualified name after it.
struct Header {
    create: Range<usize>,
    kind: Range<usize>,
    name: Range<usize>,
    or_replace: bool,
}

impl Header {
    fn read(driver: &DriverType, ddl: &str) -> Option<Self> {
        let tokens: Vec<Token> =
            tokenize(ddl, Some(driver)).into_iter().filter(|t| t.kind != TokenKind::Comment).collect();
        let create = tokens.first().filter(|t| t.is_keyword("create"))?;
        let at = tokens.iter().position(|t| ["function", "procedure", "proc"].iter().any(|word| t.is_keyword(word)))?;
        let first = tokens.get(at + 1).filter(|t| t.is_ident_like())?;
        let mut end = first.end;
        let mut next = at + 2;
        while tokens.get(next).is_some_and(|t| t.is_punct("."))
            && tokens.get(next + 1).is_some_and(Token::is_ident_like)
        {
            end = tokens[next + 1].end;
            next += 2;
        }
        Some(Self {
            create: create.start..create.end,
            kind: tokens[at].start..tokens[at].end,
            name: first.start..end,
            or_replace: tokens.get(1).is_some_and(|t| t.is_keyword("or")),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::split_statement_texts;

    fn routine(schema: &str, name: &str, kind: ObjectKind) -> ObjectRef {
        ObjectRef { schema: schema.into(), name: name.into(), kind, ..Default::default() }
    }

    #[test]
    fn postgres_definitions_already_replace_themselves() {
        let ddl =
            "CREATE OR REPLACE FUNCTION public.add(a integer)\n RETURNS integer\n LANGUAGE sql\nAS $f$SELECT a$f$;";
        let add = routine("public", "add", ObjectKind::Function);
        assert_eq!(edit_script(&DriverType::Postgres, &add, ddl).as_deref(), Some(ddl));
    }

    #[test]
    fn sql_server_alters_the_module_by_its_qualified_name() {
        let tidy = routine("erp", "tidy", ObjectKind::Procedure);
        let ddl = "-- Cleans up\r\nCREATE   PROCEDURE tidy\r\nAS\r\nBEGIN\r\n  SELECT 1;\r\n  SELECT 2;\r\nEND";
        let script = edit_script(&DriverType::SqlServer, &tidy, ddl).unwrap();
        assert_eq!(
            script,
            "-- Cleans up\r\nALTER PROCEDURE [erp].[tidy]\r\nAS\r\nBEGIN\r\n  SELECT 1;\r\n  SELECT 2;\r\nEND"
        );
        assert_eq!(split_statement_texts(&DriverType::SqlServer, &script).len(), 1, "the body runs as one batch");

        let ddl = "CREATE OR ALTER PROC [erp].[tidy] @days int AS DELETE FROM log WHERE age > @days";
        let script = edit_script(&DriverType::SqlServer, &tidy, ddl).unwrap();
        assert_eq!(script, "ALTER PROC [erp].[tidy] @days int AS DELETE FROM log WHERE age > @days");

        let add = routine("dbo", "add", ObjectKind::Function);
        let ddl = "create function dbo.add(@a int) returns int as begin return @a end";
        let script = edit_script(&DriverType::SqlServer, &add, ddl).unwrap();
        assert_eq!(script, "alter function [dbo].[add](@a int) returns int as begin return @a end");
    }

    #[test]
    fn mysql_drops_and_creates_it_again_under_its_own_delimiter() {
        let reset = routine("shop", "reset_status", ObjectKind::Procedure);
        let ddl = "CREATE DEFINER=`root`@`%` PROCEDURE `reset_status`(IN target VARCHAR(20))\nBEGIN\n  UPDATE orders SET status = target;\n  SELECT 'a//b';\nEND;";
        let script = edit_script(&DriverType::MySql, &reset, ddl).unwrap();
        assert_eq!(
            script,
            "DROP PROCEDURE IF EXISTS `shop`.`reset_status`;\nDELIMITER //\n\
             CREATE DEFINER=`root`@`%` PROCEDURE `shop`.`reset_status`(IN target VARCHAR(20))\nBEGIN\n  UPDATE orders SET status = target;\n  SELECT 'a//b';\nEND//\nDELIMITER ;\n"
        );
        let statements = split_statement_texts(&DriverType::MySql, &script);
        assert_eq!(statements.len(), 2, "{statements:?}");
        assert!(statements[1].starts_with("CREATE DEFINER") && statements[1].ends_with("END"), "{statements:?}");

        let add = routine("shop", "add", ObjectKind::Function);
        let ddl = "CREATE DEFINER=`app`@`localhost` FUNCTION `add`(a INT, b INT) RETURNS int\n    DETERMINISTIC\nRETURN a + b;";
        let script = edit_script(&DriverType::MySql, &add, ddl).unwrap();
        assert!(script.starts_with("DROP FUNCTION IF EXISTS `shop`.`add`;\n"), "{script}");
        assert!(script.contains("FUNCTION `shop`.`add`(a INT, b INT)"), "{script}");
    }

    #[test]
    fn clickhouse_replaces_its_global_function() {
        let mul = routine("default", "mul", ObjectKind::Function);
        let ddl = "CREATE FUNCTION mul AS (a, b) -> (a * b);";
        let script = edit_script(&DriverType::ClickHouse, &mul, ddl);
        assert_eq!(script.as_deref(), Some("CREATE OR REPLACE FUNCTION mul AS (a, b) -> (a * b);"));
        let replacing = "CREATE OR REPLACE FUNCTION mul AS (a, b) -> (a * b);";
        assert_eq!(edit_script(&DriverType::ClickHouse, &mul, replacing).as_deref(), Some(replacing));
    }

    #[test]
    fn text_that_defines_no_routine_is_left_alone() {
        let tidy = routine("dbo", "tidy", ObjectKind::Procedure);
        assert_eq!(edit_script(&DriverType::SqlServer, &tidy, "SELECT 1"), None);
        assert_eq!(edit_script(&DriverType::MySql, &tidy, "CREATE PROCEDURE"), None);
        assert_eq!(edit_script(&DriverType::Sqlite, &tidy, "CREATE PROCEDURE tidy AS SELECT 1"), None);
    }
}
