use std::sync::Arc;

use barsql_core::{
    ColumnInfo, DriverType, FunctionInfo, FunctionKind, FunctionList, FunctionSignature, SchemaInfo, TableInfo,
};
use barsql_sql::lang::quoting::{column_cache_key, identifier_needs_quote};
use barsql_sql::lang::{
    Catalog, ColumnMap, CompletionContext, CompletionItem, CursorSlot, FunctionCatalog, ItemKind, SqlLabels,
    analyze_cursor, at_join_condition_start, bindings_needing_columns, build_completion_items,
    completion_replace_range, current_statement_start, parse_query, parse_statements,
};

const PG: DriverType = DriverType::Postgres;
const ALL_COLS: [&str; 3] = ["id", "email", "name"];

fn col(name: &str, data_type: &str, nullable: bool, primary: bool) -> ColumnInfo {
    ColumnInfo {
        name: name.into(),
        data_type: data_type.into(),
        is_nullable: nullable,
        is_primary: primary,
        ..Default::default()
    }
}

fn user_columns() -> Vec<ColumnInfo> {
    vec![col("id", "int", false, true), col("email", "text", false, false), col("name", "text", true, false)]
}

fn table(name: &str) -> TableInfo {
    TableInfo { schema: "public".into(), name: name.into(), kind: "table".into() }
}

fn tables(names: &[&str]) -> Vec<TableInfo> {
    names.iter().map(|n| table(n)).collect()
}

fn columns(entries: &[(&str, Vec<ColumnInfo>)]) -> ColumnMap {
    entries.iter().map(|(k, v)| (k.to_string(), Arc::new(v.clone()))).collect()
}

struct Setup {
    catalog: Catalog,
    columns: ColumnMap,
    labels: SqlLabels,
}

impl Setup {
    fn new(driver: DriverType, tables: Vec<TableInfo>, columns: ColumnMap) -> Self {
        Self {
            catalog: Catalog::new(driver, vec![SchemaInfo { name: "public".into() }], tables),
            columns,
            labels: SqlLabels::default(),
        }
    }

    fn standard(driver: DriverType) -> Self {
        Self::new(driver, tables(&["users", "orders"]), columns(&[("public.users", user_columns())]))
    }

    fn items_at(&self, text: &str, position: usize, statement_start: usize) -> Vec<CompletionItem> {
        let ctx = CompletionContext {
            catalog: &self.catalog,
            columns_by_table: &self.columns,
            columns: &[],
            labels: &self.labels,
        };
        build_completion_items(&ctx, text, position, &parse_query(text, &self.catalog), statement_start)
    }

    fn items(&self, text: &str) -> Vec<CompletionItem> {
        self.items_at(text, text.len(), 0)
    }

    // Loads only the columns completion asks for, as the editor does.
    fn loaded_items(&self, text: &str) -> Vec<CompletionItem> {
        let parsed = parse_query(text, &self.catalog);
        let mut loaded = ColumnMap::new();
        for b in bindings_needing_columns(text, &parsed, Some(&self.catalog)) {
            let key = column_cache_key(&b.schema, &b.table);
            loaded.insert(key.clone(), self.columns.get(&key).cloned().unwrap_or_default());
        }
        let ctx =
            CompletionContext { catalog: &self.catalog, columns_by_table: &loaded, columns: &[], labels: &self.labels };
        build_completion_items(&ctx, text, text.len(), &parsed, 0)
    }
}

fn complete(text: &str, driver: DriverType) -> Vec<CompletionItem> {
    Setup::standard(driver).items(text)
}

fn labels_in(text: &str, driver: DriverType) -> Vec<String> {
    complete(text, driver).into_iter().map(|i| i.label).collect()
}

fn labels(text: &str) -> Vec<String> {
    labels_in(text, PG)
}

fn column_labels_in(text: &str, driver: DriverType) -> Vec<String> {
    labels_in(text, driver).into_iter().filter(|l| ALL_COLS.contains(&l.as_str())).collect()
}

fn column_labels(text: &str) -> Vec<String> {
    column_labels_in(text, PG)
}

fn insert_for(text: &str, label: &str) -> Option<String> {
    complete(text, PG).into_iter().find(|i| i.label == label).map(|i| i.insert_text)
}

fn has_all(labels: &[String], wanted: &[&str]) -> bool {
    wanted.iter().all(|w| labels.iter().any(|l| l == w))
}

fn has_any(labels: &[String], wanted: &[&str]) -> bool {
    wanted.iter().any(|w| labels.iter().any(|l| l == w))
}

fn has(labels: &[String], wanted: &str) -> bool {
    labels.iter().any(|l| l == wanted)
}

fn slot(sql: &str) -> CursorSlot {
    analyze_cursor(sql, Some(&PG)).slot
}

// Text a chosen item would overwrite. Assumes a single-line statement.
fn replaced(text: &str) -> &str {
    let range = completion_replace_range(text.len(), text, text.len()..text.len(), None);
    &text[range]
}

const BUTTED: [&str; 5] = [
    "SELECT * FROM users AS \"Users\" WHERE",
    "SELECT * FROM \"Users\" WHERE",
    "SELECT * FROM users \"U\" WHERE",
    "SELECT * FROM users ORDER BY",
    "SELECT * FROM \"Users\" ORDER BY",
];

#[test]
fn columns_appear_right_after_a_clause_keyword() {
    for sql in BUTTED {
        assert!(has_all(&column_labels(sql), &ALL_COLS), "{sql}");
        // Caret touches the keyword, so the insert adds the space.
        assert_eq!(insert_for(sql, "email").as_deref(), Some(" email"), "{sql}");
        let range = completion_replace_range(sql.len(), sql, sql.len()..sql.len(), None);
        assert!(range.is_empty(), "{sql} replaces nothing");
    }
}

#[test]
fn butted_keywords_cover_having_from_join_and_set() {
    assert_eq!(slot("SELECT * FROM users GROUP BY x HAVING"), CursorSlot::FilterStart);
    for sql in ["SELECT * FROM", "SELECT * FROM users JOIN"] {
        assert!(matches!(slot(sql), CursorSlot::Table { leading_space: true, .. }), "{sql}");
    }
    assert!(matches!(slot("UPDATE users SET"), CursorSlot::SetColumn { leading_space: true, .. }));
}

#[test]
fn identifiers_ending_in_a_keyword_are_not_the_keyword() {
    assert!(matches!(slot("SELECT brand"), CursorSlot::General { .. }));
    assert!(matches!(slot("SELECT elsewhere"), CursorSlot::General { .. }));
    let person = slot("SELECT * FROM person");
    assert_eq!(person, CursorSlot::Table { prefix: "person".into(), replace_len: 6, leading_space: false });
}

#[test]
fn order_and_group_by_suggest_columns() {
    for sql in ["SELECT * FROM users ORDER BY ", "SELECT * FROM \"Users\" ORDER BY ", "SELECT * FROM users GROUP BY "] {
        assert!(has_all(&column_labels(sql), &ALL_COLS), "{sql}");
        assert_eq!(insert_for(sql, "email").as_deref(), Some("email"), "{sql}");
    }
}

#[test]
fn directions_follow_a_sort_column_only_in_order_by() {
    assert!(!has_any(&labels("SELECT * FROM users ORDER BY "), &["ASC", "DESC"]));
    assert!(has_all(&labels("SELECT * FROM users ORDER BY name "), &["ASC", "DESC"]));
    assert!(!has_any(&labels("SELECT * FROM users GROUP BY name "), &["ASC", "DESC"]));
}

#[test]
fn order_by_filters_and_resolves_alias_qualifiers() {
    assert_eq!(column_labels("SELECT * FROM \"Users\" ORDER BY na"), ["name"]);
    assert!(has_all(&column_labels("SELECT * FROM users \"U\" ORDER BY U."), &ALL_COLS));
}

#[test]
fn a_terminating_clause_ends_the_by_list() {
    assert!(!matches!(slot("SELECT * FROM users GROUP BY id HAVING "), CursorSlot::OrderGroup { .. }));
    assert!(matches!(slot("SELECT * FROM users ORDER BY id LIMIT "), CursorSlot::Limit { .. }));
}

#[test]
fn inserts_use_the_driver_quoting() {
    let setup = Setup::new(
        DriverType::MySql,
        tables(&["users", "orders"]),
        columns(&[("public.users", vec![col("First Name", "text", true, false)])]),
    );
    let items = setup.items("SELECT * FROM users WHERE ");
    assert_eq!(items.iter().find(|i| i.label == "First Name").map(|i| i.insert_text.as_str()), Some("`First Name`"));
}

#[test]
fn existing_contexts_are_unchanged() {
    assert!(has(&labels("SELECT * FROM us"), "users"));
    assert!(has_all(&column_labels("SELECT * FROM users WHERE id = "), &ALL_COLS));
    assert!(matches!(slot("SELECT * FROM users WHERE id ="), CursorSlot::Value { .. }));
    assert!(has_all(&column_labels("UPDATE users SET "), &ALL_COLS));
    assert!(column_labels("UPDATE users SET name = 1 ").is_empty());
    assert!(has(&labels("UPDATE users SET name = 1 "), "WHERE"));
    assert!(has_all(&column_labels("UPDATE users SET name = 1, "), &ALL_COLS));
    assert!(has_all(&column_labels("SELECT * FROM users AS \"Users\" WHERE \"Users\"."), &ALL_COLS));
    assert!(has_all(&labels("SELECT * FROM users "), &["WHERE", "JOIN"]));
}

#[test]
fn bracket_quoted_qualifiers_complete() {
    let setup = Setup::standard(DriverType::SqlServer);
    let cols = |sql: &str| {
        let items = setup.loaded_items(sql);
        items.into_iter().map(|i| i.label).filter(|l| ALL_COLS.contains(&l.as_str())).collect::<Vec<_>>()
    };
    assert_eq!(cols("SELECT * FROM users [o] WHERE [o]."), ALL_COLS);
    assert_eq!(cols("SELECT [public].[users]."), ALL_COLS);
    let tables: Vec<String> = setup.items("SELECT * FROM [public].").into_iter().map(|i| i.label).collect();
    assert!(has_all(&tables, &["users", "orders"]), "{tables:?}");
}

#[test]
fn non_ascii_table_names_complete_past_the_first_letter() {
    let setup = Setup::new(PG, tables(&["заказы", "año"]), ColumnMap::new());
    let labels = |sql: &str| setup.items(sql).into_iter().map(|i| i.label).collect::<Vec<_>>();
    assert!(has(&labels("SELECT * FROM зак"), "заказы"));
    assert!(has(&labels("SELECT * FROM añ"), "año"));
    assert_eq!(
        slot("SELECT * FROM año"),
        CursorSlot::Table { prefix: "año".into(), replace_len: 4, leading_space: false }
    );
}

#[test]
fn closed_subqueries_and_ctes_leave_the_outer_clauses_open() {
    for sql in [
        "WITH r AS (SELECT * FROM orders WHERE id = 1) SELECT * FROM users ",
        "SELECT * FROM users u JOIN (SELECT * FROM orders WHERE id = 1) o ON true ",
    ] {
        assert!(has_all(&labels(sql), &["WHERE", "GROUP BY"]), "{sql}");
    }
    assert!(has(&labels("WITH r AS (SELECT * FROM orders WHERE id = 1) SELECT * FROM users "), "JOIN"));
    assert!(has(&labels("WITH r AS (SELECT * FROM orders) SELECT * "), "FROM"));
    assert!(has(&labels("SELECT * FROM users WHERE id IN (SELECT id FROM orders "), "WHERE"));
}

fn cap_setup() -> Setup {
    Setup::new(PG, vec![table("Users")], columns(&[("public.Users", user_columns())]))
}

#[test]
fn quoted_tables_label_bare_with_a_quoted_filter_text() {
    let setup = cap_setup();
    for sql in ["SELECT * FROM ", "SELECT * FROM \"Users\" WHERE", "SELECT * FROM \"Users\" WHERE Us"] {
        let items = setup.items(sql);
        let found = items.iter().find(|i| i.kind == ItemKind::Class && i.insert_text.trim() == "\"Users\"");
        let found = found.unwrap_or_else(|| panic!("{sql}: {items:?}"));
        assert_eq!(found.label, "Users");
        assert_eq!(found.filter_text.as_deref(), Some("\"Users\""));
    }
}

#[test]
fn the_replace_range_stops_at_an_earlier_closing_quote() {
    assert_eq!(replaced("SELECT * FROM \"Users\" WHERE "), "");
    assert_eq!(replaced("SELECT * FROM \"Users\" WHERE e"), "e");
    assert_eq!(replaced("SELECT * FROM \"Users\" WHERE Us"), "Us");
    // An open quote is part of the range, so it gets replaced instead of duplicated.
    assert_eq!(replaced("SELECT * FROM \"Users\" WHERE \"Us"), "\"Us");
}

fn scoped_labels(text: &str) -> Vec<String> {
    let start = current_statement_start(&parse_statements(text, None), text.len());
    Setup::standard(PG).items_at(text, text.len(), start).into_iter().map(|i| i.label).collect()
}

#[test]
fn statement_scoped_completion_still_suggests_tables() {
    assert!(has_all(&scoped_labels("SELECT * FROM "), &["users", "orders"]));
    assert!(has_all(&scoped_labels("SELECT 1;\nSELECT * FROM "), &["users", "orders"]));
}

#[test]
fn a_schema_qualifier_lists_its_tables() {
    assert!(has_all(&labels("SELECT * FROM public."), &["users", "orders"]));
}

#[test]
fn reserved_words_need_quotes() {
    assert!(identifier_needs_quote("order", &PG));
    assert!(identifier_needs_quote("select", &DriverType::MySql));
    assert!(identifier_needs_quote("user", &DriverType::Sqlite));
    assert!(!identifier_needs_quote("email", &PG));
    assert!(!identifier_needs_quote("created_at", &PG));
}

#[test]
fn each_engine_quotes_its_own_reserved_words() {
    let cases = [
        ("to", PG, true),
        ("window", PG, true),
        ("current_timestamp", PG, true),
        ("rank", PG, false),
        ("rank", DriverType::MySql, true),
        ("groups", DriverType::MySql, true),
        ("interval", DriverType::MySql, true),
        ("sql_calc_found_rows", DriverType::MySql, true),
        ("percent", DriverType::SqlServer, true),
        ("top", DriverType::SqlServer, true),
        ("rank", DriverType::SqlServer, false),
        ("transaction", DriverType::Sqlite, true),
        ("rank", DriverType::ClickHouse, false),
    ];
    for (name, driver, want) in cases {
        assert_eq!(identifier_needs_quote(name, &driver), want, "{driver}: {name}");
    }
}

fn join_setup() -> Setup {
    Setup::new(
        PG,
        tables(&["accounts", "contracts"]),
        columns(&[
            ("public.accounts", vec![col("id", "int", false, true)]),
            (
                "public.contracts",
                vec![
                    col("id", "int", false, true),
                    col("account_id", "int", false, false),
                    col("amount", "numeric", true, false),
                ],
            ),
        ]),
    )
}

fn join_labels(text: &str) -> Vec<String> {
    join_setup().loaded_items(text).into_iter().map(|i| i.label).collect()
}

#[test]
fn join_targets_resolve() {
    let setup = join_setup();
    let parsed = parse_query("SELECT * FROM accounts JOIN contracts ON ", &setup.catalog);
    assert_eq!(parsed.query_tables.iter().map(|t| t.table.as_str()).collect::<Vec<_>>(), ["accounts", "contracts"]);
    assert_eq!(
        join_labels("SELECT * FROM accounts \nJOIN contracts ON \naccounts.id = contracts."),
        ["id", "account_id", "amount"]
    );
    assert_eq!(join_labels("SELECT * FROM accounts JOIN contracts ON contracts."), ["id", "account_id", "amount"]);
    assert_eq!(join_labels("SELECT * FROM accounts a JOIN contracts c ON c."), ["id", "account_id", "amount"]);
    let quoted_alias = parse_query("SELECT * FROM accounts AS \"join\" WHERE ", &setup.catalog);
    assert_eq!(quoted_alias.query_tables.iter().map(|t| t.table.as_str()).collect::<Vec<_>>(), ["accounts"]);
    assert!(has_all(
        &join_labels("SELECT * FROM accounts JOIN contracts ON accounts.id = "),
        &["accounts", "contracts"]
    ));
}

fn ebay_setup() -> Setup {
    Setup::new(
        PG,
        tables(&["Users", "EBayAccounts"]),
        columns(&[
            ("public.Users", vec![col("id", "int", false, true)]),
            ("public.EBayAccounts", vec![col("id", "int", false, true), col("userId", "int", false, false)]),
        ]),
    )
}

const EBAY: &str = "SELECT * FROM \"Users\" JOIN \"EBayAccounts\" ON \"Users\".id = ";

#[test]
fn the_value_side_offers_joined_table_refs_and_columns() {
    let items = ebay_setup().loaded_items(EBAY);
    let labels: Vec<String> = items.iter().map(|i| i.label.clone()).collect();
    assert!(has_all(&labels, &["Users", "EBayAccounts", "userId"]), "{labels:?}");
    let found = items.iter().find(|i| i.kind == ItemKind::Class && i.insert_text.trim() == "\"EBayAccounts\"").unwrap();
    assert_eq!((found.label.as_str(), found.filter_text.as_deref()), ("EBayAccounts", Some("\"EBayAccounts\"")));
    let qualified: Vec<String> =
        ebay_setup().loaded_items(&format!("{EBAY}\"EBayAccounts\".")).into_iter().map(|i| i.label).collect();
    assert!(has(&qualified, "userId"));
}

#[test]
fn limit_and_offset_take_numbers() {
    assert!(labels("SELECT * FROM users LIMIT ").is_empty());
    assert_eq!(labels("SELECT * FROM users LIMIT 100 "), ["OFFSET"]);
    assert!(labels("SELECT * FROM users LIMIT 100 OFFSET ").is_empty());
    assert!(labels("SELECT * FROM users LIMIT 100 OFFSET 5 ").is_empty());
    for sql in ["SELECT * FROM users LIMIT ", "SELECT * FROM users LIMIT 100 "] {
        assert!(!has_any(&labels(sql), &["users", "id", "email", "WHERE", "JOIN"]), "{sql}");
    }
    assert!(has(&labels("SELECT * FROM users "), "LIMIT"));
    assert!(has(&labels("SELECT * FROM users LIMI"), "LIMIT"));
    assert!(has_all(&labels("SELECT * FROM users ORDER BY id "), &["ASC", "DESC"]));
}

#[test]
fn no_snippet_items() {
    for sql in ["SELECT ", "SELECT * FROM users WHERE ", "SELECT * FROM users ORDER BY id ", "SELECT * FROM users "] {
        let snippets: Vec<String> = labels(sql)
            .into_iter()
            .filter(|l| l.contains("(…)") || l.contains("… ON") || l.starts_with("FROM …"))
            .collect();
        assert!(snippets.is_empty(), "{sql}: {snippets:?}");
    }
}

#[test]
fn identifiers_follow_only_identifier_expecting_tokens() {
    for sql in [
        "SELECT * FROM users WHERE ",
        "SELECT * FROM users WHERE id = 1 AND ",
        "SELECT * FROM users WHERE id = 1 OR ",
        "SELECT * FROM users WHERE id >= ",
        "SELECT * FROM users ORDER BY ",
    ] {
        assert!(has_all(&column_labels(sql), &ALL_COLS), "{sql}");
    }
    for sql in [
        "SELECT * FROM users WHERE id ",
        "SELECT * FROM users WHERE id = 5 ",
        "SELECT * FROM users ORDER BY id ",
        "SELECT * FROM users ORDER BY id DESC ",
    ] {
        assert!(column_labels(sql).is_empty(), "{sql}");
    }
    assert_eq!(labels("SELECT * FROM users ORDER BY id DESC "), ["LIMIT", "OFFSET"]);
    assert!(has_all(&labels("SELECT * FROM users WHERE id "), &["AND", "OR"]));
    assert_eq!(labels("SELECT * FROM users ORDER BY id "), ["ASC", "DESC", "LIMIT", "OFFSET"]);
}

#[test]
fn comma_joined_from_tables() {
    let catalog = Setup::standard(PG).catalog;
    let names = |sql: &str| parse_query(sql, &catalog).query_tables.iter().map(|t| t.table.clone()).collect::<Vec<_>>();
    let mut both = names("SELECT * FROM users, orders WHERE ");
    both.sort();
    assert_eq!(both, ["orders", "users"]);
    assert_eq!(names("SELECT * FROM users, orders").iter().filter(|t| *t == "users").count(), 1);
    let parsed = parse_query("SELECT * FROM users u, orders o WHERE ", &catalog);
    assert_eq!(parsed.bindings.get("u").map(|b| b.table.as_str()), Some("users"));
    assert_eq!(parsed.bindings.get("o").map(|b| b.table.as_str()), Some("orders"));
    assert!(has_all(&labels("SELECT * FROM users, orders WHERE "), &["users", "orders"]));
    assert_eq!(names("SELECT * FROM users JOIN orders ON "), ["users", "orders"]);
}

#[test]
fn ctes_from_a_leading_with() {
    let catalog = Setup::standard(PG).catalog;
    assert_eq!(parse_query("WITH recent AS (SELECT 1) SELECT * FROM ", &catalog).ctes, ["recent"]);
    assert_eq!(parse_query("WITH a AS (SELECT 1), b AS (SELECT 2) SELECT * FROM ", &catalog).ctes, ["a", "b"]);
    assert!(parse_query("SELECT a AS x FROM users", &catalog).ctes.is_empty());
    assert!(has(&labels("WITH recent AS (SELECT 1) SELECT * FROM "), "recent"));
    assert!(has(&labels("WITH recent AS (SELECT 1) SELECT * FROM rec"), "recent"));
}

#[test]
fn a_cte_survives_the_item_cap_and_ranks_first() {
    let many: Vec<TableInfo> = (0..150).map(|i| table(&format!("tbl_{i}"))).collect();
    let items =
        Setup::new(PG, many, ColumnMap::new()).items("WITH asd AS (SELECT * FROM users LIMIT 10) SELECT * FROM ");
    assert_eq!(items.len(), 100);
    assert_eq!(items[0].label, "asd");
}

#[test]
fn insert_column_lists() {
    assert!(has_all(&column_labels("INSERT INTO users ("), &ALL_COLS));
    assert!(has_all(&column_labels("INSERT INTO public.users ("), &ALL_COLS));
    assert_eq!(column_labels("INSERT INTO users (id, em"), ["email"]);
    assert_eq!(column_labels("INSERT INTO users (id, "), ["email", "name"]);
    assert!(column_labels("INSERT INTO users (id) VALUES (").is_empty());
    let setup = Setup::standard(PG);
    let text = "INSERT INTO users (";
    let needed = bindings_needing_columns(text, &parse_query(text, &setup.catalog), Some(&setup.catalog));
    assert_eq!(needed.iter().map(|b| column_cache_key(&b.schema, &b.table)).collect::<Vec<_>>(), ["public.users"]);
}

#[test]
fn nothing_inside_comments() {
    assert!(labels("SELECT * FROM users -- WHERE ").is_empty());
    assert!(labels("SELECT * FROM users -- sel").is_empty());
    assert!(labels("SELECT * FROM users /* WHERE ").is_empty());
    assert!(has_all(&labels("SELECT * FROM users /* note */ "), &["WHERE", "JOIN"]));
    let setup = Setup::standard(PG);
    let text = "SELECT * FROM users -- WHERE ";
    assert!(bindings_needing_columns(text, &parse_query(text, &setup.catalog), Some(&setup.catalog)).is_empty());
}

#[test]
fn clause_detection_ignores_comments_and_strings() {
    assert!(column_labels("SELECT * FROM users /* WHERE */ ").is_empty());
    assert!(has_all(&labels("SELECT * FROM users WHERE note = 'a = b' "), &["AND", "OR"]));
}

#[test]
fn the_item_cap_keeps_the_best_ranked_matches() {
    let mut many: Vec<TableInfo> = (0..150).map(|i| table(&format!("also_tbl_{i}"))).collect();
    many.push(table("tbl_exact"));
    let items = Setup::new(PG, many, ColumnMap::new()).items("SELECT * FROM tbl");
    assert_eq!(items.len(), 100);
    assert_eq!(items[0].label, "tbl_exact");
}

#[test]
fn the_item_cap_keeps_tables_in_catalog_order() {
    let many: Vec<TableInfo> = (0..300)
        .flat_map(|i| [table(&format!("x_tbl_{i}")), table(&format!("tbl_{i}")), table(&format!("t_b_l{i}"))])
        .collect();
    let items = Setup::new(PG, many, ColumnMap::new()).items("SELECT * FROM tbl");
    let want: Vec<String> = (0..100).map(|i| format!("tbl_{i}")).collect();
    assert_eq!(items.into_iter().map(|i| i.label).collect::<Vec<_>>(), want);
}

const WHERE_COL: &str = "SELECT * FROM users WHERE name ";

#[test]
fn filter_operators_per_dialect() {
    let (pg, my, lite) =
        (labels_in(WHERE_COL, PG), labels_in(WHERE_COL, DriverType::MySql), labels_in(WHERE_COL, DriverType::Sqlite));
    for l in [&pg, &my, &lite] {
        assert!(has_all(l, &["LIKE", "NOT LIKE", "NOT IN", "NOT BETWEEN"]));
    }
    assert!(has_all(&pg, &["ILIKE", "NOT ILIKE", "SIMILAR TO", "IS DISTINCT FROM", "IS NOT DISTINCT FROM"]));
    assert!(!has_any(&my, &["ILIKE", "GLOB", "MATCH", "IS DISTINCT FROM"]));
    assert!(!has_any(&lite, &["ILIKE", "REGEXP", "IS DISTINCT FROM"]));
    assert!(has_all(&my, &["REGEXP", "RLIKE"]));
    assert!(has_all(&lite, &["GLOB", "MATCH"]));
    assert!(!has_any(&pg, &["REGEXP", "GLOB", "MATCH"]));
    assert!(has(&labels("SELECT * FROM users WHERE name ILI"), "ILIKE"));
    assert!(has(&labels("SELECT * FROM users WHERE name NOT L"), "NOT LIKE"));
    assert!(has(&labels("SELECT * FROM users u JOIN orders o ON u.id "), "ILIKE"));
    assert!(has(&labels("SELECT * FROM users GROUP BY name HAVING name "), "ILIKE"));
    assert!(!has_any(&labels("SELECT * FROM users "), &["ILIKE", "NOT LIKE"]));
    assert!(has_all(&column_labels("SELECT * FROM users WHERE name ILIKE "), &ALL_COLS));
    assert!(has_all(&column_labels("SELECT * FROM users WHERE name SIMILAR TO "), &ALL_COLS));
}

#[test]
fn statement_keywords_per_driver() {
    let pg = labels_in("", PG);
    assert!(has_all(&pg, &["TRUNCATE TABLE", "VACUUM", "EXPLAIN"]));
    assert!(!has_any(&pg, &["REPLACE INTO", "PRAGMA", "SHOW TABLES"]));
    let my = labels_in("", DriverType::MySql);
    assert!(has_all(&my, &["TRUNCATE TABLE", "REPLACE INTO", "SHOW TABLES", "SHOW DATABASES"]));
    assert!(!has_any(&my, &["PRAGMA", "VACUUM"]));
    let lite = labels_in("", DriverType::Sqlite);
    assert!(has_all(&lite, &["PRAGMA", "VACUUM", "REPLACE INTO", "EXPLAIN"]));
    assert!(!has_any(&lite, &["TRUNCATE TABLE", "SHOW TABLES"]));

    assert!(!has_any(&labels_in("SELECT * FROM users ", DriverType::Sqlite), &["PRAGMA", "VACUUM"]));
    assert!(!has(&labels_in("SELECT * FROM users ", DriverType::MySql), "SHOW TABLES"));
    assert!(!has(&labels("SELECT * FROM users "), "EXPLAIN"));

    assert!(has_all(&labels("SELECT * FROM users "), &["FULL JOIN", "CROSS JOIN"]));
    assert!(has(&labels_in("SELECT * FROM users ", DriverType::Sqlite), "FULL JOIN"));
    assert!(!has(&labels_in("SELECT * FROM users ", DriverType::MySql), "FULL JOIN"));
    assert!(has(&labels_in("SELECT * FROM users ", DriverType::MySql), "CROSS JOIN"));
}

#[test]
fn write_statement_tails_per_driver() {
    for sql in ["DELETE FROM users ", "UPDATE users SET name = 1 ", "INSERT INTO users (id) VALUES (1) "] {
        assert!(has(&labels_in(sql, PG), "RETURNING"), "{sql}");
        assert!(has(&labels_in(sql, DriverType::Sqlite), "RETURNING"), "{sql}");
        assert!(!has(&labels_in(sql, DriverType::MySql), "RETURNING"), "{sql}");
    }
    assert!(!has(&labels("SELECT * FROM users "), "RETURNING"));
    let insert = "INSERT INTO users (id) VALUES (1) ";
    assert!(has(&labels_in(insert, PG), "ON CONFLICT"));
    assert!(has(&labels_in(insert, DriverType::Sqlite), "ON CONFLICT"));
    assert!(has(&labels_in(insert, DriverType::MySql), "ON DUPLICATE KEY UPDATE"));
    assert!(!has(&labels_in(insert, DriverType::MySql), "ON CONFLICT"));
    assert!(!has(&labels_in(insert, PG), "ON DUPLICATE KEY UPDATE"));
    assert!(!has(&labels("INSERT INTO users "), "ON CONFLICT"));
    assert!(has(&labels_in("UPDATE users SET name = ", PG), "DEFAULT"));
    assert!(has(&labels_in("UPDATE users SET name = ", DriverType::MySql), "DEFAULT"));
    assert!(!has(&labels_in("UPDATE users SET name = ", DriverType::Sqlite), "DEFAULT"));
}

#[test]
fn is_distinct_from_is_not_a_table_slot() {
    let spaced = "SELECT * FROM users WHERE id IS DISTINCT FROM ";
    assert!(has_all(&column_labels(spaced), &ALL_COLS));
    assert!(!has(&labels(spaced), "orders"));
    let butted = "SELECT * FROM users WHERE id IS DISTINCT FROM";
    assert!(has_all(&column_labels(butted), &ALL_COLS));
    assert_eq!(insert_for(butted, "email").as_deref(), Some(" email"));
    assert!(!has(&labels(butted), "orders"));
    assert!(has_all(&labels("SELECT DISTINCT id FROM "), &["users", "orders"]));
}

fn fk_setup() -> Setup {
    let user_id = ColumnInfo {
        foreign_table: "users".into(),
        foreign_column: "id".into(),
        is_foreign: true,
        ..col("user_id", "int", false, false)
    };
    Setup::new(
        PG,
        tables(&["users", "orders"]),
        columns(&[
            ("public.users", vec![col("id", "int", false, true)]),
            ("public.orders", vec![col("id", "int", false, true), user_id]),
        ]),
    )
}

#[test]
fn foreign_keys_suggest_join_conditions_after_on() {
    let items = fk_setup().loaded_items("SELECT * FROM users JOIN orders ON ");
    assert_eq!(
        (items[0].label.as_str(), items[0].detail.as_deref()),
        ("orders.user_id = users.id", Some("foreign key"))
    );
    assert_eq!(fk_setup().loaded_items("SELECT * FROM users u JOIN orders o ON ")[0].label, "o.user_id = u.id");
    assert_eq!(
        fk_setup().loaded_items("SELECT * FROM users JOIN orders ON")[0].insert_text,
        " orders.user_id = users.id"
    );
    let away = fk_setup().loaded_items("SELECT * FROM users JOIN orders ON orders.user_id = users.id WHERE ");
    assert!(!away.iter().any(|i| i.label.contains('=')));
}

#[test]
fn cte_and_derived_table_projections() {
    let catalog = Setup::standard(PG).catalog;
    let parsed = parse_query(
        "WITH recent AS (SELECT u.id, email AS mail, count(*) AS n FROM users u) SELECT * FROM recent",
        &catalog,
    );
    assert_eq!(parsed.virtual_columns.get("recent").unwrap(), &["id", "mail", "n"]);
    let explicit = parse_query("WITH r (a, b) AS (SELECT 1, 2) SELECT * FROM r", &catalog);
    assert_eq!(explicit.virtual_columns.get("r").unwrap(), &["a", "b"]);

    assert_eq!(
        labels("WITH recent AS (SELECT id, email AS mail FROM users) SELECT * FROM recent WHERE recent."),
        ["id", "mail"]
    );
    assert!(has(&labels("WITH recent AS (SELECT id, email AS mail FROM users) SELECT * FROM recent WHERE "), "mail"));
    assert!(!has(&labels("WITH recent AS (SELECT email AS mail FROM users) SELECT * FROM orders WHERE "), "mail"));

    let derived = "SELECT * FROM (SELECT id, name AS label FROM users) sub WHERE sub.";
    assert_eq!(labels(derived), ["id", "label"]);
    assert_eq!(parse_query(derived, &catalog).virtual_columns.get("sub").unwrap(), &["id", "label"]);
    let listed = parse_query("SELECT * FROM (SELECT 1 AS x) sub, orders WHERE ", &catalog);
    assert!(listed.query_tables.iter().any(|t| t.table == "orders"));
    assert_eq!(listed.virtual_columns.get("sub").unwrap(), &["x"]);
    assert!(labels("WITH r AS (SELECT * FROM users) SELECT * FROM r WHERE r.").is_empty());

    let sql = "WITH recent AS (SELECT id FROM users) SELECT * FROM recent WHERE ";
    let needed = bindings_needing_columns(sql, &parse_query(sql, &catalog), Some(&catalog));
    assert!(!needed.iter().any(|b| b.table == "recent"));
}

#[test]
fn column_details_carry_key_and_null_hints() {
    let items = complete("SELECT * FROM users WHERE ", PG);
    let detail = |l: &str| items.iter().find(|i| i.label == l).and_then(|i| i.detail.clone());
    assert_eq!(detail("id").as_deref(), Some("int · PK"));
    assert_eq!(detail("email").as_deref(), Some("text · not null"));
    assert_eq!(detail("name").as_deref(), Some("text"));
}

// The same short spelling the schema tree and grid headers show.
#[test]
fn column_details_show_types_as_the_tree_does() {
    let setup = Setup::new(
        PG,
        tables(&["users"]),
        columns(&[(
            "public.users",
            vec![
                col("email", "character varying(255)", false, false),
                col("seen", "timestamp with time zone", true, false),
            ],
        )]),
    );
    let items = setup.items("SELECT * FROM users WHERE ");
    let detail = |l: &str| items.iter().find(|i| i.label == l).and_then(|i| i.detail.clone());
    assert_eq!(detail("email").as_deref(), Some("varchar(255) · not null"));
    assert_eq!(detail("seen").as_deref(), Some("timestamptz"));
}

fn ambiguous_labels(text: &str) -> Vec<String> {
    let setup = Setup::new(
        PG,
        tables(&["users", "orders"]),
        columns(&[
            ("public.users", vec![col("id", "int", false, true), col("email", "text", false, false)]),
            ("public.orders", vec![col("id", "int", false, true), col("total", "numeric", true, false)]),
        ]),
    );
    setup.items(text).into_iter().map(|i| i.label).collect()
}

#[test]
fn ambiguous_columns_are_offered_qualified() {
    let labels = ambiguous_labels("SELECT * FROM users u JOIN orders o ON u.id = o.id WHERE ");
    assert!(has_all(&labels, &["u.id", "o.id", "email", "total"]) && !has(&labels, "id"), "{labels:?}");
    let labels = ambiguous_labels("SELECT * FROM users JOIN orders ON ");
    assert!(has_all(&labels, &["users.id", "orders.id"]) && !has(&labels, "id"), "{labels:?}");
    let labels = ambiguous_labels("SELECT * FROM users a JOIN users b ON ");
    assert!(
        has_all(&labels, &["a.id", "b.id", "a.email", "b.email"]) && !has_any(&labels, &["id", "email"]),
        "{labels:?}"
    );
    assert!(has_all(&column_labels("SELECT * FROM users WHERE "), &ALL_COLS));
}

#[test]
fn qualified_inserts_quote_the_qualifier() {
    let shared = vec![col("id", "int", false, true)];
    let setup = Setup::new(
        PG,
        tables(&["Users", "orders"]),
        columns(&[("public.Users", shared.clone()), ("public.orders", shared)]),
    );
    let items = setup.items("SELECT * FROM \"Users\" JOIN orders ON ");
    let insert = |l: &str| items.iter().find(|i| i.label == l).map(|i| i.insert_text.clone());
    assert_eq!(insert("Users.id").as_deref(), Some("\"Users\".id"));
    assert_eq!(insert("orders.id").as_deref(), Some("orders.id"));
}

#[test]
fn the_select_list_offers_the_statements_table_refs() {
    let text = "SELECT  FROM users u";
    let labels: Vec<String> =
        Setup::standard(PG).items_at(text, "SELECT ".len(), 0).into_iter().map(|i| i.label).collect();
    assert!(has_all(&labels, &["u", "users", "id", "email", "name"]), "{labels:?}");
}

#[test]
fn keywords_are_offered_by_position() {
    assert!(has(&labels("SEL"), "SELECT"));
    assert!(!has_any(&labels("SELECT * FROM users "), &["SELECT", "INSERT INTO", "CREATE TABLE", "UPDATE", "DELETE"]));
    assert!(!has(&labels("SELECT * FROM users "), "ON"));
    assert!(has(&labels("SELECT * FROM users JOIN orders "), "ON"));
    assert!(!has_any(&labels("SELECT * FROM users "), &["SET", "VALUES"]));
}

#[test]
fn multi_byte_text_uses_byte_offsets() {
    let text = "SELECT 'ä' AS x FROM users WHERE em";
    assert_eq!(column_labels(text), ["email"]);
    let range = completion_replace_range(text.len(), text, text.len()..text.len(), Some(&PG));
    assert_eq!(&text[range], "em");
}

fn function_items(setup: &Setup, text: &str) -> Vec<CompletionItem> {
    setup.items(text).into_iter().filter(|i| i.kind == ItemKind::Function).collect()
}

fn functions_in(text: &str, driver: DriverType) -> Vec<String> {
    function_items(&Setup::standard(driver), text).into_iter().map(|i| i.label).collect()
}

fn functions(text: &str) -> Vec<String> {
    functions_in(text, PG)
}

#[test]
fn functions_fit_the_clause() {
    // Aggregates where rows are grouped, window functions where rows are listed.
    assert!(has(&functions("SELECT cou"), "count"));
    assert!(has(&functions("SELECT * FROM users GROUP BY id HAVING cou"), "count"));
    assert!(has(&functions("SELECT * FROM users ORDER BY cou"), "count"));
    assert!(!has(&functions("SELECT * FROM users WHERE cou"), "count"));
    assert!(!has(&functions("SELECT * FROM users GROUP BY cou"), "count"));
    assert!(has(&functions("SELECT row_n"), "row_number"));
    assert!(!has(&functions("SELECT * FROM users GROUP BY id HAVING row_n"), "row_number"));
    // A subquery has its own clause, and a call's arguments belong to the clause around it.
    assert!(has(&functions("SELECT * FROM users WHERE id IN (SELECT ma"), "max"));
    assert!(!has(&functions("SELECT * FROM users WHERE id IN (SELECT max(id) FROM orders WHERE ma"), "max"));
    assert!(has(&functions("SELECT sum(coalesce(id, 0)), cou"), "count"));
    // Scalars go anywhere an expression does.
    for text in [
        "SELECT * FROM users WHERE low",
        "SELECT * FROM users WHERE email = low",
        "UPDATE users SET name = low",
        "SELECT * FROM users GROUP BY low",
        "SELECT * FROM users JOIN orders ON low",
    ] {
        assert!(has(&functions(text), "lower"), "{text}");
    }
    // Table functions only in FROM.
    assert!(has(&functions("SELECT * FROM generate_s"), "generate_series"));
    assert!(has(&functions("SELECT * FROM users, generate_s"), "generate_series"));
    assert!(!has(&functions("SELECT generate_s"), "generate_series"));
    assert!(!has(&functions("INSERT INTO generate_s"), "generate_series"));
}

#[test]
fn functions_stay_out_where_no_call_fits() {
    for text in [
        "cou",
        "SELECT ",
        "SELECT * FROM users u WHERE u.low",
        "SELECT * FROM users LIMIT a",
        "INSERT INTO users (low",
        "UPDATE users SET low",
        "SELECT \"low",
        "SELECT id AS low",
    ] {
        assert!(functions(text).is_empty(), "{text}: {:?}", functions(text));
    }
}

#[test]
fn function_inserts_leave_the_caret_inside_the_call() {
    let setup = Setup::standard(PG);
    let insert = |text: &str, label: &str| {
        let item = function_items(&setup, text).into_iter().find(|i| i.label == label)?;
        Some((item.insert_text, item.snippet))
    };
    assert_eq!(insert("SELECT cou", "count"), Some(("count($0)".into(), true)));
    assert_eq!(insert("SELECT no", "now"), Some(("now()".into(), false)));
    assert_eq!(insert("SELECT current_d", "current_date"), Some(("current_date".into(), false)));
    assert_eq!(insert("SELECT COU", "count"), Some(("COUNT($0)".into(), true)), "capitals stay capitals");
    assert_eq!(insert("SELECT ca", "cast"), Some(("cast($0)".into(), true)), "CAST is a function, not a keyword");
    assert!(!has(&labels("SELECT ca"), "CAST"));
    // With the parenthesis already there, only the name goes in.
    let text = "SELECT cou(*) FROM users";
    let items = setup.items_at(text, "SELECT cou".len(), 0);
    let count = items.iter().find(|i| i.label == "count").unwrap();
    assert_eq!((count.insert_text.as_str(), count.snippet), ("count", false));
    assert_eq!(count.label_detail.as_deref(), Some("(*)"));
    assert!(count.detail.as_deref().is_some_and(|d| d.starts_with("aggregate")), "{:?}", count.detail);
}

#[test]
fn function_names_follow_the_dialect() {
    // T-SQL spells shared names in capitals. ClickHouse keeps camelCase even when capitals are typed.
    assert!(has(&functions_in("SELECT cou", DriverType::SqlServer), "COUNT"));
    let items = function_items(&Setup::standard(DriverType::ClickHouse), "SELECT TOSTARTOFD");
    let item = items.iter().find(|i| i.label == "toStartOfDay").expect("toStartOfDay");
    assert_eq!(item.insert_text, "toStartOfDay($0)");
    let items = function_items(&Setup::standard(DriverType::ClickHouse), "SELECT COU");
    assert!(items.iter().any(|i| i.insert_text == "COUNT($0)"), "count ignores case on ClickHouse");
}

fn server_function(name: &str, schema: &str, qualified_only: bool) -> FunctionInfo {
    FunctionInfo {
        name: name.into(),
        schema: schema.into(),
        kind: FunctionKind::Scalar,
        signatures: vec![FunctionSignature { args: "a integer".into(), returns: "integer".into() }],
        qualified_only,
        ..Default::default()
    }
}

#[test]
fn user_functions_rank_first_and_carry_their_schema_when_needed() {
    let mut setup = Setup::standard(PG);
    let list = FunctionList {
        functions: vec![server_function("add_tax", "billing", true), server_function("add_one", "public", false)],
        ..Default::default()
    };
    let functions = Arc::new(FunctionCatalog::with_server(&PG, list));
    setup.catalog =
        Catalog::new(PG, setup.catalog.schemas.clone(), setup.catalog.tables.clone()).with_functions(functions);
    let mut items = function_items(&setup, "SELECT * FROM users WHERE add");
    items.retain(|i| i.label.starts_with("add"));
    items.sort_by(|a, b| a.sort_text.cmp(&b.sort_text));
    let found: Vec<(&str, &str)> = items.iter().map(|i| (i.label.as_str(), i.insert_text.as_str())).collect();
    assert_eq!(found, [("add_one", "add_one($0)"), ("add_tax", "billing.add_tax($0)")]);
    assert_eq!(items[1].detail.as_deref(), Some("user function · integer · billing"));
    let mut all = setup.items("SELECT * FROM users WHERE a");
    all.sort_by(|a, b| a.sort_text.cmp(&b.sort_text));
    let first_builtin = all.iter().position(|i| i.label == "abs").unwrap();
    let first_user = all.iter().position(|i| i.label == "add_one").unwrap();
    assert!(first_user < first_builtin, "user functions before built-ins");
}

#[test]
fn nothing_is_offered_where_an_alias_goes() {
    for sql in ["SELECT id AS i", "SELECT id AS ", "SELECT * FROM users AS u", "SELECT * FROM users u JOIN orders AS o"]
    {
        assert_eq!(slot(sql), CursorSlot::None, "{sql}");
        assert!(labels(sql).is_empty(), "{sql}");
    }
    assert_ne!(slot("CREATE VIEW v AS SEL"), CursorSlot::None, "a view's body still completes");
}

#[test]
fn a_join_condition_starts_after_on_and_a_space() {
    let on = |sql: &str| at_join_condition_start(sql, Some(&PG));
    assert!(on("SELECT * FROM users u JOIN orders o ON "));
    assert!(on("SELECT * FROM users u LEFT JOIN orders o ON "));
    assert!(!on("SELECT * FROM users u JOIN orders o ON"), "the space isn't typed yet");
    assert!(!on("SELECT * FROM users u JOIN orders o ON o"));
    assert!(!on("SELECT * FROM users u JOIN orders o "));
    assert!(!on("SELECT * FROM users WHERE "));
}

#[test]
fn filter_keywords_follow_the_dialect() {
    use barsql_sql::lang::suggestions::filter_keywords;
    let offers = |driver: DriverType, kw: &str| filter_keywords(Some(&driver)).contains(&kw);
    for kw in ["AND", "NOT LIKE", "NOT IN", "ILIKE", "NOT ILIKE", "SIMILAR TO", "IS DISTINCT FROM", "TRUE", "FALSE"] {
        assert!(offers(DriverType::Postgres, kw), "Postgres lacks {kw}");
    }
    assert!(offers(DriverType::ClickHouse, "ILIKE") && offers(DriverType::ClickHouse, "NOT ILIKE"));
    assert!(offers(DriverType::MySql, "REGEXP") && offers(DriverType::MySql, "RLIKE"));
    assert!(!offers(DriverType::MySql, "ILIKE"), "MySQL has no ILIKE");
    assert!(offers(DriverType::Sqlite, "GLOB") && offers(DriverType::Sqlite, "MATCH"));
    for driver in [DriverType::Postgres, DriverType::MySql, DriverType::Sqlite, DriverType::ClickHouse] {
        for clause in ["LIMIT", "OFFSET", "ORDER BY", "GROUP BY", "RETURNING"] {
            assert!(!offers(driver.clone(), clause), "{driver:?} offers {clause}");
        }
    }
}

#[test]
fn names_match_letters_in_order_from_a_word_start() {
    use barsql_sql::lang::suggestions::name_score;
    let cases = [
        ("user_id", "uid", Some(2)),
        ("users", "usr", Some(2)),
        ("parent_id", "pid", Some(2)),
        ("createdAt", "cat", Some(2)),
        ("user name", "\"un", Some(2)),
        ("posts", "po", Some(0)),
        ("post_reactions", "re", Some(1)),
        ("is_locked", "sl", None),
        ("users", "x", None),
    ];
    for (label, typed, want) in cases {
        assert_eq!(name_score(label, typed), want, "{typed:?} in {label:?}");
    }
}

#[test]
fn spread_out_letters_find_tables_and_columns() {
    let setup = Setup::standard(PG);
    let offered = |sql: &str| setup.loaded_items(sql).into_iter().map(|i| i.label).collect::<Vec<_>>();
    assert!(has(&offered("SELECT * FROM usr"), "users"));
    assert!(has(&offered("SELECT * FROM users WHERE eml"), "email"));
    assert!(!has(&offered("SELECT * FROM users WHERE ad"), "AND"), "keywords stay prefix and substring");
    let mut items = Setup::new(PG, tables(&["user_roles", "url_map"]), ColumnMap::new()).items("SELECT * FROM ur");
    items.sort_by(|a, b| a.sort_text.cmp(&b.sort_text));
    let order: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
    assert_eq!(order, ["url_map", "user_roles"], "a prefix outranks spread letters");
}

fn server_procedure(name: &str, schema: &str, args: &str, qualified_only: bool) -> FunctionInfo {
    FunctionInfo {
        name: name.into(),
        schema: schema.into(),
        kind: FunctionKind::Procedure,
        signatures: vec![FunctionSignature { args: args.into(), returns: String::new() }],
        qualified_only,
        ..Default::default()
    }
}

// Two procedures callable as they are, one that needs its schema, and a function with a name like theirs.
fn routines(driver: DriverType, schema: &str) -> Setup {
    let mut setup = Setup::standard(driver.clone());
    let list = FunctionList {
        functions: vec![
            server_procedure("archive_orders", schema, "days integer", false),
            server_procedure("refresh_stats", schema, "", false),
            server_procedure("close_period", "billing", "year integer", true),
            server_function("archive_count", schema, false),
        ],
        ..Default::default()
    };
    let functions = Arc::new(FunctionCatalog::with_server(&driver, list));
    let schemas = setup.catalog.schemas.clone();
    setup.catalog = Catalog::new(driver, schemas, setup.catalog.tables.clone()).with_functions(functions);
    setup
}

fn procedures_at(setup: &Setup, text: &str) -> Vec<(String, String)> {
    let mut found: Vec<(String, String)> = setup
        .items(text)
        .into_iter()
        .filter(|i| i.kind == ItemKind::Procedure)
        .map(|i| (i.label, i.insert_text))
        .collect();
    found.sort();
    found
}

fn pairs(expected: &[(&str, &str)]) -> Vec<(String, String)> {
    expected.iter().map(|(label, insert)| (label.to_string(), insert.to_string())).collect()
}

#[test]
fn call_offers_procedures_with_their_parentheses() {
    let setup = routines(PG, "public");
    let all = [
        ("archive_orders", "archive_orders($0)"),
        ("close_period", "billing.close_period($0)"),
        ("refresh_stats", "refresh_stats()"),
    ];
    assert_eq!(procedures_at(&setup, "CALL "), pairs(&all));
    let offered: Vec<String> = setup.items("CALL ").into_iter().map(|i| i.label).collect();
    assert!(!has(&offered, "archive_count"), "a function doesn't run with CALL");
    assert!(has(&offered, "public"), "schemas to qualify a name with");
    assert_eq!(procedures_at(&setup, "call arc"), pairs(&[all[0]]));
    assert_eq!(procedures_at(&setup, "CALL billing.cl"), pairs(&[("close_period", "close_period($0)")]));
    assert_eq!(procedures_at(&setup, "SELECT 1; CALL ref"), pairs(&[all[2]]));
    assert_eq!(procedures_at(&setup, "CREATE PROCEDURE p() BEGIN CALL ref"), pairs(&[all[2]]), "a step of a body");
    let item = setup.items("CALL arc").into_iter().find(|i| i.label == "archive_orders").unwrap();
    assert_eq!(
        (item.label_detail.as_deref(), item.detail.as_deref()),
        (Some("(days integer)"), Some("procedure · public"))
    );
    assert!(item.snippet);
    let text = "CALL arc";
    assert_eq!(&text[completion_replace_range(text.len(), text, 0..0, Some(&PG))], "arc");
    assert_eq!(procedures_at(&routines(DriverType::MySql, "shop"), "CALL ref"), pairs(&[all[2]]));
}

#[test]
fn procedures_stay_out_of_everything_but_a_call() {
    let setup = routines(PG, "public");
    for text in ["SELECT arc", "SELECT * FROM arc", "SELECT call ", "CALL archive_orders(", "CALL archive_orders(1, "] {
        assert!(procedures_at(&setup, text).is_empty(), "{text}: {:?}", procedures_at(&setup, text));
    }
    assert!(has(&functions("SELECT * FROM users WHERE abs"), "abs"), "functions are unaffected");
    for driver in [DriverType::Sqlite, DriverType::ClickHouse] {
        assert!(procedures_at(&routines(driver.clone(), "main"), "EXEC ").is_empty(), "{driver:?}");
    }
}

#[test]
fn exec_offers_procedures_without_parentheses_on_sql_server() {
    let setup = routines(DriverType::SqlServer, "dbo");
    let found = procedures_at(&setup, "EXEC ");
    for wanted in [("archive_orders", "archive_orders"), ("close_period", "billing.close_period"), ("sp_who", "sp_who")]
    {
        assert!(found.contains(&(wanted.0.into(), wanted.1.into())), "{wanted:?} in {found:?}");
    }
    let labels = |text: &str| procedures_at(&setup, text).into_iter().map(|(label, _)| label).collect::<Vec<_>>();
    assert_eq!(labels("EXEC sp_help"), ["sp_help", "sp_helpdb", "sp_helpindex", "sp_helptext"]);
    assert_eq!(labels("EXECUTE @rc = arc"), ["archive_orders"]);
    assert_eq!(labels("INSERT INTO log EXEC arc"), ["archive_orders"]);
    assert!(labels("GRANT EXECUTE ").is_empty() && labels("CREATE PROCEDURE p WITH EXECUTE ").is_empty());
    let item = setup.items("EXEC arc").into_iter().find(|i| i.label == "archive_orders").unwrap();
    assert_eq!((item.label_detail.as_deref(), item.snippet), (Some(" days integer"), false));
}

#[test]
fn statements_can_start_with_call_or_exec() {
    assert!(has(&labels("CAL"), "CALL"));
    assert!(has(&labels_in("CAL", DriverType::MySql), "CALL"));
    assert!(has(&labels_in("EXE", DriverType::SqlServer), "EXEC"));
    assert!(!has(&labels("EXE"), "EXEC") && !has(&labels_in("CAL", DriverType::Sqlite), "CALL"));
    assert!(!has(&labels("SELECT * FROM users WHERE cal"), "CALL"), "only at the start");
}

// The editor hands over the schema cache's column lists; completion reads them in place.
#[test]
fn loaded_columns_are_shared_not_copied() {
    let cached = Arc::new(user_columns());
    let columns = ColumnMap::from([("public.users".to_string(), cached.clone())]);
    let setup = Setup::new(PG, tables(&["users"]), columns);
    let offered: Vec<String> = setup.items("SELECT * FROM users WHERE ").into_iter().map(|i| i.label).collect();
    assert!(has_all(&offered, &ALL_COLS), "{offered:?}");
    assert!(Arc::ptr_eq(&setup.columns["public.users"], &cached));
}
