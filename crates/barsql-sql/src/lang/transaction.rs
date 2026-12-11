use barsql_core::{DriverType, SqlDialect};

use super::statements::parse_statements;
use crate::lex::LexRules;
use crate::lex::prim::{char_at, comment_at, is_space};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxnControl {
    Begin,
    Commit,
    Rollback,
}

// Some only when `sql` is a single transaction-control statement, ignoring comments, whitespace and one
// trailing semicolon. Anything else runs normally, including `ROLLBACK TO SAVEPOINT ...` since it stays
// inside the transaction.
pub fn detect_transaction_control(sql: &str, driver: Option<&DriverType>) -> Option<TxnControl> {
    let statements = parse_statements(sql, driver);
    let [statement] = statements.as_slice() else { return None };
    let code = words(statement.text, &LexRules { exec_comments: false, ..LexRules::for_driver(driver) });
    let code = code.strip_suffix(" ;").or_else(|| code.strip_suffix(';')).unwrap_or(&code).to_uppercase();
    match driver.and_then(DriverType::dialect) {
        // A bare BEGIN opens a block in T-SQL.
        Some(SqlDialect::TSql) => match code.as_str() {
            "BEGIN TRAN" | "BEGIN TRANSACTION" => Some(TxnControl::Begin),
            "COMMIT" | "COMMIT WORK" | "COMMIT TRAN" | "COMMIT TRANSACTION" => Some(TxnControl::Commit),
            "ROLLBACK" | "ROLLBACK WORK" | "ROLLBACK TRAN" | "ROLLBACK TRANSACTION" => Some(TxnControl::Rollback),
            _ => None,
        },
        Some(SqlDialect::ClickHouse) => None,
        Some(SqlDialect::Postgres | SqlDialect::MySql | SqlDialect::Sqlite) | None => match code.as_str() {
            "BEGIN" | "BEGIN WORK" | "BEGIN TRANSACTION" | "START TRANSACTION" => Some(TxnControl::Begin),
            "COMMIT" | "COMMIT WORK" | "COMMIT TRANSACTION" => Some(TxnControl::Commit),
            "ROLLBACK" | "ROLLBACK WORK" | "ROLLBACK TRANSACTION" => Some(TxnControl::Rollback),
            _ => None,
        },
    }
}

// The code with each run of whitespace and comments made one space, trimmed.
fn words(text: &str, rules: &LexRules) -> String {
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while let Some(c) = char_at(text, i) {
        // An unclosed /* stays code, so the statement isn't taken for a bare COMMIT.
        let comment = comment_at(text, i, rules).filter(|&(_, closed)| closed || c != '/');
        if is_space(c) || comment.is_some() {
            if !out.is_empty() && !out.ends_with(' ') {
                out.push(' ');
            }
            i = comment.map_or(i + c.len_utf8(), |(end, _)| end);
        } else {
            out.push(c);
            i += c.len_utf8();
        }
    }
    out.truncate(out.trim_end().len());
    out
}
