use std::sync::LazyLock;

use barsql_core::{DriverType, SqlDialect};
use regex::Regex;
use sqlformat::{Dialect, FormatOptions, QueryParams};

// Reserved on every engine, so never a bare name. sqlformat also upcases words like status, type and key.
const UPPERCASED: &str = "all alter and as asc between by case cast check constraint create cross default delete desc \
    distinct drop else end except exists false foreign from group having in index inner insert intersect into is join \
    left like limit natural not null on or order outer primary recursive references right select set table then true \
    union unique update using values when where with";

static WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[A-Za-z_][A-Za-z0-9_$]*").unwrap());

// Used by the editor's Format query.
pub fn format_query(sql: &str, driver: &DriverType) -> String {
    let dialect = match driver.dialect() {
        Some(SqlDialect::Postgres) => Dialect::PostgreSql,
        Some(SqlDialect::TSql) => Dialect::SQLServer,
        Some(SqlDialect::MySql | SqlDialect::Sqlite | SqlDialect::ClickHouse) | None => Dialect::Generic,
    };
    // Postgres folds bare names to lower case, so upcasing one names the same thing.
    let ignore_case_convert = (dialect != Dialect::PostgreSql).then(|| {
        let mut kept: Vec<&str> = WORD
            .find_iter(sql)
            .map(|word| word.as_str())
            .filter(|word| !UPPERCASED.split_whitespace().any(|kept| kept.eq_ignore_ascii_case(word)))
            .collect();
        kept.sort_unstable();
        kept.dedup();
        kept
    });
    let options = FormatOptions { uppercase: Some(true), dialect, ignore_case_convert, ..Default::default() };
    sqlformat::format(sql, &QueryParams::None, &options)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_query_upcases_keywords_and_keeps_literals() {
        let pg = format_query("select id, 'from x' as t from users where id::text = $1", &DriverType::Postgres);
        assert_eq!(pg, "SELECT\n  id,\n  'from x' AS t\nFROM\n  users\nWHERE\n  id::text = $1");
        let my = format_query("select `order` from t;select 2", &DriverType::MySql);
        assert_eq!(my, "SELECT\n  `order`\nFROM\n  t;\nSELECT\n  2");
    }

    #[test]
    fn format_query_keeps_the_case_of_names_that_sqlformat_reserves() {
        let sql = "select status, type as Level from key_log as key where comment is not null";
        let formatted = format_query(sql, &DriverType::ClickHouse);
        assert_eq!(
            formatted,
            "SELECT\n  status,\n  type AS Level\nFROM\n  key_log AS key\nWHERE\n  comment IS NOT NULL"
        );
        assert!(format_query(sql, &DriverType::Postgres).contains("STATUS"), "Postgres folds bare names anyway");
    }
}
