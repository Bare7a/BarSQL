use barsql_core::SqlDialect;
use barsql_sql::{AlgebraError, AlgebraNode, TableRef, algebra, columns};

fn show(node: &AlgebraNode) -> String {
    let head =
        [node.symbol, node.detail.as_str()].iter().filter(|s| !s.is_empty()).copied().collect::<Vec<_>>().join(" ");
    match node.children.is_empty() {
        true => head,
        false => format!("{head}({})", node.children.iter().map(show).collect::<Vec<_>>().join(", ")),
    }
}

fn tree(sql: &str) -> String {
    show(&algebra(sql, SqlDialect::Postgres).unwrap())
}

#[test]
fn join_filter_group_sort_limit() {
    assert_eq!(
        tree(
            "SELECT u.name, count(*) FROM users u LEFT JOIN orders o ON o.user_id = u.id WHERE u.active GROUP BY u.name HAVING count(*) > 1 ORDER BY 2 DESC LIMIT 5 OFFSET 10"
        ),
        "limit 5 OFFSET 10(τ 2 DESC(π u.name, count(*)(σ count(*) > 1(γ u.name(σ u.active(⋈ LEFT ON o.user_id = u.id(users u, orders o)))))))"
    );
}

#[test]
fn cte_is_inlined_and_set_operations_branch() {
    assert_eq!(
        tree("WITH a AS (SELECT id FROM t) SELECT id FROM a UNION ALL SELECT id FROM b"),
        "∪ ALL(π id(ρ a(π id(t))), π id(b))"
    );
}

#[test]
fn subquery_alias_and_distinct() {
    assert_eq!(tree("SELECT DISTINCT x FROM (SELECT 1 AS x) s, t"), "δ(π x(×(ρ s(π 1 AS x(())), t)))");
}

#[test]
fn distinct_on_keeps_the_first_row_of_the_sort() {
    assert_eq!(tree("SELECT DISTINCT ON (a) a, b FROM t ORDER BY a, b DESC"), "δ ON (a)(τ a, b DESC(π a, b(t)))");
    assert_eq!(tree("SELECT DISTINCT a FROM t ORDER BY a"), "τ a(δ(π a(t)))");
}

#[test]
fn aggregates_without_group_by_make_one_group() {
    assert_eq!(tree("SELECT count(*) + 1 FROM t"), "π count(*) + 1(γ(t))");
    assert_eq!(tree("SELECT 1 FROM t HAVING sum(x) > 0"), "π 1(σ sum(x) > 0(γ(t)))");
    assert_eq!(
        tree("SELECT round(avg(x)), sum(count(*)) OVER () FROM t"),
        "π round(avg(x)), sum(count(*)) OVER ()(γ(t))"
    );
    for sql in [
        "SELECT x, count(*) OVER () FROM t",
        "SELECT sum(x) FILTER (WHERE x > 0) OVER w FROM t",
        "SELECT (SELECT max(y) FROM u) FROM t",
        "SELECT x FROM t",
    ] {
        assert!(!tree(sql).contains('γ'), "{sql}");
    }
}

#[test]
fn rejects_what_is_not_a_query() {
    assert_eq!(algebra("DELETE FROM t", SqlDialect::Sqlite), Err(AlgebraError::NotQuery));
    assert_eq!(algebra("SELECT 1; SELECT 2", SqlDialect::Sqlite), Err(AlgebraError::NotQuery));
    assert_eq!(algebra("SELEC 1", SqlDialect::Sqlite), Err(AlgebraError::Syntax(0)));
}

fn find<'a>(node: &'a AlgebraNode, symbol: &str) -> &'a AlgebraNode {
    fn walk<'a>(node: &'a AlgebraNode, symbol: &str) -> Option<&'a AlgebraNode> {
        if node.symbol == symbol {
            return Some(node);
        }
        node.children.iter().find_map(|child| walk(child, symbol))
    }
    walk(node, symbol).expect(symbol)
}

#[test]
fn operators_point_at_their_text() {
    let sql = "SELECT u.name, count(*) AS n\nFROM users u JOIN orders o ON o.user_id = u.id\nWHERE u.active\nORDER BY n DESC LIMIT 5";
    let root = algebra(sql, SqlDialect::Postgres).unwrap();
    let text = |symbol: &str| &sql[find(&root, symbol).span.clone().unwrap()];
    assert_eq!(text("σ"), "u.active");
    assert_eq!(text("π"), "u.name, count(*) AS n");
    assert_eq!(text("⋈"), "orders o ON o.user_id = u.id");
    assert_eq!(text("τ"), "n DESC");
    assert_eq!(text("limit"), "5");
    let sql = "SELECT 1 FROM a, b UNION SELECT 2";
    let root = algebra(sql, SqlDialect::Postgres).unwrap();
    let text = |symbol: &str| &sql[find(&root, symbol).span.clone().unwrap()];
    assert_eq!((text("∪"), text("×")), (sql, "a, b"));
}

#[test]
fn projections_list_their_items_by_alias() {
    let root = algebra("SELECT a.x, count(*) AS n, b.* FROM a, b", SqlDialect::Sqlite).unwrap();
    let labels: Vec<_> = find(&root, "π").items.iter().map(|i| i.label.as_str()).collect();
    assert_eq!(labels, ["a.x", "n", "b.*"]);
}

#[test]
fn columns_follow_the_operators() {
    let lookup = |table: &TableRef| match table.parts.last()?.to_lowercase().as_str() {
        "users" => Some(vec![("id".to_string(), "integer".to_string()), ("name".to_string(), "text".to_string())]),
        "orders" => Some(vec![("id".to_string(), "integer".to_string()), ("total".to_string(), "real".to_string())]),
        _ => None,
    };
    let names = |sql: &str, symbol: &str| {
        let root = algebra(sql, SqlDialect::Sqlite).unwrap();
        columns(find(&root, symbol), &lookup).into_iter().map(|c| format!("{}.{}", c.table, c.name)).collect::<Vec<_>>()
    };
    let sql = "SELECT u.name, o.total AS t, count(*) FROM users u JOIN orders o ON o.id = u.id";
    assert_eq!(names(sql, "⋈"), ["u.id", "u.name", "o.id", "o.total"]);
    assert_eq!(names(sql, "π"), ["u.name", "o.t", ".count(*)"]);
    assert_eq!(names("WITH u(a, b) AS (SELECT id, name FROM users) SELECT u.* FROM u", "π"), ["u.a", "u.b"]);
    assert_eq!(names("SELECT x.* FROM (SELECT id, name FROM users) AS x(k, v)", "π"), ["x.k", "x.v"]);
    assert_eq!(names("SELECT \"Users\".* FROM main.\"Users\"", "π"), ["Users.id", "Users.name"]);
    let sql = "SELECT count(*) OVER (PARTITION BY id) AS n, sum(total)::int AS s FROM orders";
    let types: Vec<_> =
        columns(&algebra(sql, SqlDialect::Postgres).unwrap(), &lookup).into_iter().map(|c| c.data_type).collect();
    assert_eq!(types, ["number", "number"]);
}

#[test]
fn recursive_ctes_inline_once_and_read_themselves_as_a_leaf() {
    let sql = "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 3) SELECT n FROM r";
    let root = algebra(sql, SqlDialect::Postgres).unwrap();
    assert_eq!(show(&root), "π n(ρ r(∪ ALL(π 1(()), π n + 1(σ n < 3(r)))))");
    let inner = &find(&root, "σ").children[0];
    assert_eq!((inner.detail.as_str(), inner.table.as_ref()), ("r", None));
}

#[test]
fn leaves_keep_their_alias_apart() {
    fn leaves(node: &AlgebraNode) -> Vec<&AlgebraNode> {
        match node.children.is_empty() {
            true => vec![node],
            false => node.children.iter().flat_map(leaves).collect(),
        }
    }
    let root = algebra("SELECT * FROM users AS u, generate_series(1, 3) g, t", SqlDialect::Postgres).unwrap();
    let found: Vec<_> = leaves(&root).into_iter().map(|leaf| (leaf.detail.as_str(), leaf.alias.as_deref())).collect();
    assert_eq!(found, [("users u", Some("u")), ("generate_series(1, 3) g", Some("g")), ("t", None)]);
}

#[test]
fn copies_of_ctes_stop_adding_up() {
    let mut sql = "WITH c0 AS (SELECT * FROM t)".to_string();
    for n in 1..30 {
        sql += &format!(", c{n} AS (SELECT * FROM c{p} x, c{p} y)", p = n - 1);
    }
    sql += " SELECT * FROM c29";
    fn size(node: &AlgebraNode) -> usize {
        1 + node.children.iter().map(size).sum::<usize>()
    }
    assert!(size(&algebra(&sql, SqlDialect::Postgres).unwrap()) < 5000);
}

// On a stack the size of the app's main thread, which the graph is built on.
#[test]
fn nesting_up_to_the_limit_builds_without_running_out_of_stack() {
    let nested = |depth: usize| format!("SELECT * FROM {}t{}", "(SELECT * FROM ".repeat(depth), ") s".repeat(depth));
    let calls = |depth: usize| format!("SELECT {}1{}", "f(".repeat(depth), ")".repeat(depth));
    let deep = [nested(120), calls(120), vec!["SELECT 1"; 1000].join(" UNION ")];
    let main = std::thread::Builder::new().stack_size(8 << 20);
    main.spawn(move || deep.iter().for_each(|sql| drop(algebra(sql, SqlDialect::Postgres).unwrap())))
        .unwrap()
        .join()
        .unwrap();
    for sql in [nested(150), calls(150)] {
        assert!(matches!(algebra(&sql, SqlDialect::Postgres), Err(AlgebraError::Syntax(_))));
    }
}

#[test]
fn engine_clauses_take_their_place_in_the_tree() {
    let tree = |sql: &str, dialect| show(&algebra(sql, dialect).unwrap());
    assert_eq!(tree("SELECT TOP 5 name FROM t ORDER BY name", SqlDialect::TSql), "limit 5(τ name(π name(t)))");
    assert_eq!(
        tree(
            "SELECT d, count() FROM hits PREWHERE x = 1 WHERE y = 2 GROUP BY d ORDER BY d LIMIT 3 BY d LIMIT 10",
            SqlDialect::ClickHouse
        ),
        "limit 10(limit 3 BY d(τ d(π d, count()(γ d(σ y = 2(σ x = 1(hits)))))))"
    );
    assert_eq!(
        tree("SELECT * FROM u CROSS APPLY (SELECT 1 AS x) a", SqlDialect::TSql),
        "π *(⋈ CROSS APPLY(u, ρ a(π 1 AS x(()))))"
    );
    assert_eq!(tree("SELECT * FROM a LIMIT 5, 10", SqlDialect::MySql), "limit 10 OFFSET 5(π *(a))");
    assert_eq!(tree("SELECT * FROM \"My Table\" t", SqlDialect::Postgres), "π *(\"My Table\" t)");
    assert_eq!(
        tree("SELECT * FROM t ORDER BY a FETCH FIRST 3 ROWS WITH TIES", SqlDialect::Postgres),
        "limit 3 WITH TIES(τ a(π *(t)))"
    );
    assert_eq!(tree("SELECT * FROM t LIMIT 1, 2 BY d", SqlDialect::ClickHouse), "limit 2 OFFSET 1 BY d(π *(t))");
    assert_eq!(
        tree(
            "SELECT a FROM t LIMIT 1 UNION ALL SELECT b FROM u LIMIT 1 UNION ALL SELECT c FROM v",
            SqlDialect::ClickHouse
        ),
        "∪ ALL(∪ ALL(limit 1(π a(t)), limit 1(π b(u))), π c(v))"
    );
    let root = algebra("SELECT * FROM (VALUES (1), (2), (3)) v(x)", SqlDialect::Postgres).unwrap();
    let values = &find(&root, "ρ").children[0];
    assert_eq!((values.detail.as_str(), values.rows), ("VALUES", Some(3)));
}

#[test]
fn a_selection_lists_the_conditions_it_requires_together() {
    let root = algebra("SELECT 1 FROM t WHERE a = 1 AND (b = 2 OR c = 3) AND d BETWEEN 1 AND 2", SqlDialect::Postgres)
        .unwrap();
    let items: Vec<_> = find(&root, "σ").items.iter().map(|i| i.expr.as_str()).collect();
    assert_eq!(items, ["a = 1", "(b = 2 OR c = 3)", "d BETWEEN 1 AND 2"]);
}
