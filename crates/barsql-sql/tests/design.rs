use barsql_core::DriverType::{self, ClickHouse, MySql, Postgres, SqlServer, Sqlite};
use barsql_sql::design::{
    Aggregate, ColumnRef, Condition, Design, ImportError, Item, JoinKind, Op, Operand, Sort, Table, import, render,
};

fn columns(table: &Table) -> Option<Vec<String>> {
    let names: &[&str] = match table.name.as_str() {
        "users" => &["id", "name", "active", "created_at"],
        "orders" => &["id", "user_id", "total", "status"],
        "payments" => &["id", "order_id", "amount"],
        _ => return None,
    };
    Some(names.iter().map(|name| name.to_string()).collect())
}

fn read(sql: &str, driver: &DriverType) -> Design {
    import(sql, driver, &columns).unwrap_or_else(|error| panic!("{sql}: {error:?}"))
}

fn col(table: usize, name: &str) -> ColumnRef {
    ColumnRef::new(table, name)
}

fn with_tables(names: &[&str]) -> Design {
    let mut design = Design::default();
    for name in names {
        design.add_table(vec![], name);
    }
    design
}

fn users_and_orders() -> Design {
    let mut design = with_tables(&["users", "orders"]);
    assert!(design.link(col(1, "user_id"), col(0, "id")));
    design.set_join_kind(1, JoinKind::Left);
    design.toggle_column(col(0, "name"));
    design.toggle_column(col(1, "id"));
    design.set_aggregate(1, Some(Aggregate::Count));
    design.set_alias(1, "orders".into());
    design.filters.push(Condition::Compare {
        left: Operand::Column(col(0, "active")),
        op: Op::Eq,
        value: "TRUE".into(),
    });
    design.having.push(Condition::Compare {
        left: Operand::Aggregate { func: Aggregate::Count, of: Some(col(1, "id")) },
        op: Op::Gt,
        value: "5".into(),
    });
    design.order_by.push(Sort { by: Operand::Alias("orders".into()), desc: true, extra: String::new() });
    design.limit = Some("100".into());
    design
}

#[test]
fn a_design_reads_as_one_clause_a_line() {
    let want = "\
SELECT users.name, COUNT(orders.id) AS orders
FROM users
LEFT JOIN orders ON orders.user_id = users.id
WHERE users.active = TRUE
GROUP BY users.name
HAVING COUNT(orders.id) > 5
ORDER BY orders DESC
LIMIT 100";
    assert_eq!(render(&users_and_orders(), &Postgres), want);
}

#[test]
fn each_engine_limits_and_quotes_its_own_way() {
    let mut design = Design::default();
    design.add_table(vec!["sales".into()], "Order");
    design.toggle_column(col(0, "group"));
    design.limit = Some("10".into());
    assert_eq!(render(&design, &Postgres), "SELECT \"group\"\nFROM sales.\"Order\"\nLIMIT 10");
    assert_eq!(render(&design, &MySql), "SELECT `group`\nFROM sales.`Order`\nLIMIT 10");
    assert_eq!(render(&design, &SqlServer), "SELECT TOP 10 [group]\nFROM sales.[Order]");
    design.offset = Some("20".into());
    assert_eq!(
        render(&design, &SqlServer),
        "SELECT [group]\nFROM sales.[Order]\nORDER BY (SELECT NULL)\nOFFSET 20 ROWS FETCH NEXT 10 ROWS ONLY"
    );
    design.limit = None;
    assert!(render(&design, &Sqlite).ends_with("\nLIMIT -1 OFFSET 20"));
    assert!(render(&design, &ClickHouse).ends_with("\nOFFSET 20"));
}

#[test]
fn one_table_needs_no_qualifier_and_nothing_picked_is_a_star() {
    let mut design = with_tables(&["users"]);
    assert_eq!(render(&design, &Postgres), "SELECT *\nFROM users");
    design.toggle_column(col(0, "id"));
    assert_eq!(render(&design, &Postgres), "SELECT id\nFROM users");
    design.toggle_column(col(0, "ID"));
    assert_eq!(render(&design, &Postgres), "SELECT *\nFROM users", "a second toggle takes it back");
}

#[test]
fn long_lists_go_one_item_a_line() {
    let mut design = with_tables(&["users"]);
    for name in ["a_rather_long_column_name", "another_long_column_name", "yet_another_long_column_name"] {
        design.toggle_column(col(0, name));
    }
    let sql = render(&design, &Postgres);
    assert!(sql.starts_with("SELECT\n  a_rather_long_column_name,\n  another_long_column_name,\n"), "{sql}");
}

#[test]
fn what_it_writes_reads_back_the_same() {
    let design = users_and_orders();
    for driver in [Postgres, MySql, Sqlite, SqlServer, ClickHouse] {
        let sql = render(&design, &driver);
        let back = read(&sql, &driver);
        assert_eq!(render(&back, &driver), sql, "{driver}");
        assert_eq!(back.tables, design.tables, "{driver}");
        assert_eq!(back.items, design.items, "{driver}");
    }
}

#[test]
fn hand_written_queries_come_apart_into_the_builders_pieces() {
    let sql = "select u.name, count(o.id) as n, upper(u.name) from users u \
               left join orders o on o.user_id = u.id and o.status <> 'void' \
               where u.active and u.created_at >= '2024-01-01' and (u.id = 1 or u.id = 2) \
               group by u.name having count(o.id) > 1 order by n desc nulls last, name limit 5 offset 10";
    let design = read(sql, &Postgres);
    assert_eq!(design.tables[1].alias.as_deref(), Some("o"));
    let join = design.tables[1].join.as_ref().expect("a join");
    assert_eq!(
        (join.kind, join.on.len(), join.extra.as_slice()),
        (JoinKind::Left, 1, &["o.status <> 'void'".to_string()][..])
    );
    assert_eq!(design.items[0], Item::column(col(0, "name")));
    assert_eq!(
        design.items[1],
        Item::Value {
            value: Operand::Aggregate { func: Aggregate::Count, of: Some(col(1, "id")) },
            alias: Some("n".into())
        }
    );
    assert_eq!(design.items[2], Item::Value { value: Operand::Expr("upper(u.name)".into()), alias: None });
    assert_eq!(design.filters[0], Condition::Raw("u.active".into()));
    assert_eq!(
        design.filters[1],
        Condition::Compare { left: Operand::Column(col(0, "created_at")), op: Op::Ge, value: "'2024-01-01'".into() }
    );
    assert_eq!(design.filters[2], Condition::Raw("(u.id = 1 or u.id = 2)".into()));
    assert_eq!(design.order_by[0], Sort { by: Operand::Alias("n".into()), desc: true, extra: "nulls last".into() });
    assert_eq!(design.order_by[1].by, Operand::Column(col(0, "name")), "unqualified, but only users has it");
    assert_eq!((design.limit.as_deref(), design.offset.as_deref()), (Some("5"), Some("10")));
    let sql = render(&design, &Postgres);
    assert!(sql.contains("LEFT JOIN orders o ON o.user_id = u.id AND o.status <> 'void'"), "{sql}");
    assert!(sql.contains("ORDER BY n DESC nulls last, u.name"), "{sql}");
}

#[test]
fn an_or_keeps_its_parentheses_beside_other_conditions() {
    let design = read("SELECT * FROM users WHERE id = 1 OR id = 2", &Postgres);
    assert_eq!(render(&design, &Postgres), "SELECT *\nFROM users\nWHERE id = 1 OR id = 2");
    let mut design = design;
    design.filters.push(Condition::Compare {
        left: Operand::Column(col(0, "active")),
        op: Op::IsNull,
        value: "".into(),
    });
    assert_eq!(render(&design, &Postgres), "SELECT *\nFROM users\nWHERE (id = 1 OR id = 2)\n  AND active IS NULL");
}

#[test]
fn conditions_wait_for_a_value_and_lists_get_parentheses() {
    let mut design = with_tables(&["users"]);
    design.filters.push(Condition::Compare { left: Operand::Column(col(0, "id")), op: Op::In, value: "1, 2".into() });
    design.filters.push(Condition::Compare { left: Operand::Column(col(0, "name")), op: Op::Like, value: " ".into() });
    assert_eq!(render(&design, &Postgres), "SELECT *\nFROM users\nWHERE id IN (1, 2)");
    let back = read("SELECT * FROM users WHERE id IN (1, 2) AND name IS NOT NULL", &Postgres);
    assert_eq!(
        back.filters[0],
        Condition::Compare { left: Operand::Column(col(0, "id")), op: Op::In, value: "(1, 2)".into() }
    );
    assert_eq!(
        back.filters[1],
        Condition::Compare { left: Operand::Column(col(0, "name")), op: Op::IsNotNull, value: "".into() }
    );
}

#[test]
fn unqualified_names_need_the_columns_to_find_their_table() {
    let sql = "SELECT name, total FROM users JOIN orders ON user_id = users.id";
    let known = read(sql, &Postgres);
    assert_eq!(known.items, [Item::column(col(0, "name")), Item::column(col(1, "total"))]);
    let pairs = &known.tables[1].join.as_ref().expect("joined").on;
    assert_eq!((pairs[0].left.clone(), pairs[0].right.clone()), (col(1, "user_id"), col(0, "id")));
    let unknown = import(sql, &Postgres, &|_| None).expect("reads");
    assert_eq!(unknown.items[0], Item::Value { value: Operand::Expr("name".into()), alias: None });
    assert!(unknown.tables[1].join.as_ref().expect("joined").on.is_empty());
    assert_eq!(render(&unknown, &Postgres), "SELECT name, total\nFROM users\nINNER JOIN orders ON user_id = users.id");
}

#[test]
fn names_are_folded_and_quoted_as_each_engine_reads_them() {
    let design = read("SELECT U.Name, \"Odd\" FROM Users AS U", &Postgres);
    assert_eq!((design.tables[0].name.as_str(), design.tables[0].alias.as_deref()), ("users", Some("u")));
    assert_eq!(render(&design, &Postgres), "SELECT name, \"Odd\"\nFROM users u");
    let design = read("SELECT [Order Id] FROM dbo.Orders o WHERE o.[Order Id] > 1", &SqlServer);
    assert_eq!(render(&design, &SqlServer), "SELECT [Order Id]\nFROM dbo.Orders o\nWHERE [Order Id] > 1");
}

#[test]
fn a_cross_join_with_a_condition_keeps_it() {
    for driver in [MySql, Sqlite] {
        let design = read("SELECT * FROM users u CROSS JOIN orders o ON o.user_id = u.id", &driver);
        assert!(render(&design, &driver).ends_with("INNER JOIN orders o ON o.user_id = u.id"), "{driver}");
        let design = read("SELECT * FROM users u CROSS JOIN orders o USING (id)", &driver);
        assert!(render(&design, &driver).ends_with("INNER JOIN orders o USING (id)"), "{driver}");
    }
}

#[test]
fn reserved_words_of_the_engine_stay_quoted() {
    let design = read("SELECT `rank`, `groups` FROM `window`", &MySql);
    assert_eq!(render(&design, &MySql), "SELECT `rank`, `groups`\nFROM `window`");
    let design = read("SELECT \"to\" FROM \"for\"", &Postgres);
    assert_eq!(render(&design, &Postgres), "SELECT \"to\"\nFROM \"for\"");
}

#[test]
fn tops_stars_and_distinct_come_through() {
    let design = read("SELECT DISTINCT TOP (5) o.*, u.name FROM orders o, users u", &SqlServer);
    assert!(design.distinct);
    assert_eq!(design.items[0], Item::All(Some(0)));
    assert_eq!(design.limit.as_deref(), Some("5"));
    assert_eq!(design.tables[1].join, None, "a comma is a cross join");
    assert_eq!(render(&design, &SqlServer), "SELECT DISTINCT TOP 5 o.*, u.name\nFROM orders o\nCROSS JOIN users u");
    let design = read("SELECT count(*), count(DISTINCT user_id), sum(total) FROM orders", &MySql);
    let funcs: Vec<Operand> = design
        .items
        .iter()
        .map(|item| match item {
            Item::Value { value, .. } => value.clone(),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(
        funcs,
        [
            Operand::Aggregate { func: Aggregate::Count, of: None },
            Operand::Aggregate { func: Aggregate::CountDistinct, of: Some(col(0, "user_id")) },
            Operand::Aggregate { func: Aggregate::Sum, of: Some(col(0, "total")) },
        ]
    );
    let back = read("SELECT * FROM users u JOIN orders o USING (id)", &Postgres);
    assert_eq!(back.tables[1].join.as_ref().map(|join| join.using.clone()), Some(vec!["id".to_string()]));
    assert!(render(&back, &Postgres).ends_with("INNER JOIN orders o USING (id)"));
}

#[test]
fn what_the_builder_cannot_show_is_refused_rather_than_dropped() {
    let refused = |sql: &str, driver: &DriverType| match import(sql, driver, &columns) {
        Err(ImportError::Unsupported(what)) => what,
        other => panic!("{sql}: {other:?}"),
    };
    let cases: [(&str, DriverType, &str); 19] = [
        ("WITH t AS (SELECT 1) SELECT * FROM t", Postgres, "WITH"),
        ("SELECT id FROM users UNION SELECT id FROM orders", Postgres, "UNION"),
        ("SELECT * FROM (SELECT 1) t", Postgres, "FROM (SELECT …)"),
        ("SELECT * FROM users u, LATERAL (SELECT 1) x", Postgres, "LATERAL"),
        ("SELECT * FROM users NATURAL JOIN orders", Postgres, "NATURAL JOIN"),
        ("SELECT * FROM users u CROSS APPLY (SELECT 1 AS x) a", SqlServer, "CROSS APPLY"),
        ("SELECT DISTINCT ON (id) * FROM users", Postgres, "DISTINCT ON"),
        ("SELECT TOP 5 PERCENT * FROM users", SqlServer, "TOP … PERCENT"),
        ("SELECT * FROM users FOR UPDATE", Postgres, "FOR UPDATE"),
        ("SELECT * FROM users FINAL", ClickHouse, "FINAL"),
        ("SELECT * FROM users WITH (NOLOCK)", SqlServer, "WITH (…)"),
        ("SELECT * FROM users u USE INDEX (ix) WHERE id = 1", MySql, "USE INDEX"),
        ("SELECT * INTO copy FROM users", SqlServer, "INTO"),
        ("SELECT count(*) OVER w FROM users WINDOW w AS (ORDER BY id)", Postgres, "WINDOW"),
        ("SELECT id, count(*) FROM users GROUP BY id WITH ROLLUP", MySql, "WITH ROLLUP"),
        ("SELECT SQL_CALC_FOUND_ROWS * FROM users", MySql, "SQL_CALC_FOUND_ROWS"),
        ("SELECT * FROM users SETTINGS max_threads = 1", ClickHouse, "SETTINGS"),
        ("SELECT * FROM users OPTION (RECOMPILE)", SqlServer, "OPTION"),
        ("SELECT * FROM ONLY users", Postgres, "ONLY"),
    ];
    for (sql, driver, what) in cases {
        assert_eq!(refused(sql, &driver), what, "{sql}");
    }
    assert_eq!(import("UPDATE users SET a = 1", &Postgres, &columns), Err(ImportError::NotQuery));
    assert_eq!(import("SELECT * FROM users WHERE", &Postgres, &columns), Err(ImportError::Syntax(25)));
    assert_eq!(import("  ", &Postgres, &columns), Ok(Design::default()));
}

// Whatever it reads, it writes back as SQL that reads to the same design, so an edit never drifts.
#[test]
fn every_prefix_imports_or_refuses_and_what_imports_is_stable() {
    let queries = [
        "SELECT DISTINCT u.name AS \"Name\", count(DISTINCT o.id) n, sum(o.total), upper(u.name) FROM public.users u \
         LEFT JOIN orders o ON o.user_id = u.id AND o.total > 0 RIGHT JOIN payments p USING (id) CROSS JOIN orders o2, \
         users WHERE u.active AND (u.id = 1 OR u.id = 2) AND u.name NOT LIKE 'a%' AND o.status IN ('a', 'b') AND \
         p.amount IS NOT NULL GROUP BY u.name, upper(u.name) HAVING count(*) > 1 AND sum(o.total) >= 10 \
         ORDER BY n DESC NULLS LAST, 1, u.name LIMIT 10 OFFSET 5;",
        "SELECT TOP (10) [a].[b], x.* FROM [dbo].[t] x FULL JOIN [u] ON [u].[id] = x.[id] ORDER BY 1 OFFSET 2 ROWS \
         FETCH NEXT 3 ROWS ONLY",
        "SELECT `a`, `t`.`b` FROM `t` JOIN u ON u.id = t.id WHERE `c` = 'it''s' LIMIT 5, 10",
        "SELECT café, \"ünï\" FROM straße s WHERE s.café <> 'x' ORDER BY café",
        "WITH x AS (SELECT 1) SELECT * FROM x UNION SELECT 2 FROM (SELECT 1) t FINAL WHERE a = (SELECT max(b) FROM c)",
    ];
    for sql in queries {
        for driver in [Postgres, MySql, Sqlite, SqlServer, ClickHouse] {
            for end in (0..=sql.len()).filter(|&end| sql.is_char_boundary(end)) {
                let Ok(design) = import(&sql[..end], &driver, &columns) else { continue };
                let written = render(&design, &driver);
                let again = import(&written, &driver, &columns)
                    .unwrap_or_else(|error| panic!("{driver}: {:?} wrote {written:?}: {error:?}", &sql[..end]));
                assert_eq!(render(&again, &driver), written, "{driver}: {:?}", &sql[..end]);
            }
        }
    }
}

#[test]
fn removing_a_table_takes_what_reads_it_and_renumbers_the_rest() {
    let mut design = with_tables(&["users", "orders", "payments"]);
    design.link(col(1, "user_id"), col(0, "id"));
    design.link(col(2, "order_id"), col(1, "id"));
    design.toggle_column(col(0, "name"));
    design.toggle_column(col(2, "amount"));
    design.sort_column(col(2, "amount"), Some(true));
    design.remove_table(0);
    assert_eq!(design.tables[0].name, "orders");
    assert_eq!(design.tables[0].join, None, "the first table joins nothing");
    assert_eq!(design.items, [Item::column(col(1, "amount"))]);
    assert_eq!(design.order_by[0].by, Operand::Column(col(1, "amount")));
    let pairs = &design.tables[1].join.as_ref().expect("still joined").on;
    assert_eq!((pairs[0].left.clone(), pairs[0].right.clone()), (col(1, "order_id"), col(0, "id")));
    design.remove_table(0);
    assert_eq!(design.tables[0].join, None);
    assert_eq!(render(&design, &Postgres), "SELECT amount\nFROM payments\nORDER BY amount DESC");
}

#[test]
fn a_column_counts_as_used_wherever_the_query_reads_it() {
    let design = read(
        "SELECT u.name FROM users u JOIN orders o ON o.user_id = u.id JOIN payments p USING (id)          WHERE u.active GROUP BY u.name, u.created_at ORDER BY o.total",
        &Postgres,
    );
    let used = |table: usize, name: &str| design.uses(&col(table, name));
    assert!(used(0, "name") && used(0, "created_at") && used(1, "total"), "picked, grouped, sorted");
    assert!(used(0, "id") && used(1, "user_id"), "joined on");
    assert!(used(2, "id") && used(1, "id"), "USING names both sides");
    assert!(!used(0, "active"), "a raw condition names no column");
    assert!(!used(2, "amount"));
}

#[test]
fn a_second_copy_of_a_table_gets_its_own_alias_and_joins_once() {
    let mut design = with_tables(&["users", "users"]);
    assert_eq!(design.tables[1].alias.as_deref(), Some("users2"));
    assert!(design.link(col(0, "id"), col(1, "id")));
    assert!(!design.link(col(1, "id"), col(0, "id")), "already joined that way");
    assert!(!design.link(col(1, "id"), col(1, "name")), "not to itself");
    assert!(render(&design, &Postgres).ends_with("INNER JOIN users users2 ON users2.id = users.id"));
    design.tables[1].join = None;
    assert!(render(&design, &Postgres).ends_with("CROSS JOIN users users2"));
}

#[test]
fn an_aggregate_groups_the_rest_and_letting_go_ungroups_them() {
    let mut design = with_tables(&["orders"]);
    design.toggle_column(col(0, "status"));
    design.toggle_column(col(0, "total"));
    design.group_by.push(Operand::Column(col(0, "user_id")));
    design.set_aggregate(1, Some(Aggregate::Sum));
    assert_eq!(design.group_by, [Operand::Column(col(0, "status")), Operand::Column(col(0, "user_id"))]);
    assert_eq!(design.aggregate_of(&col(0, "total")), Some(Aggregate::Sum));
    design.set_aggregate(1, None);
    assert_eq!(design.group_by, [Operand::Column(col(0, "user_id"))], "a key nobody picked stays");
    design.add_item(Item::Value { value: Operand::Aggregate { func: Aggregate::Count, of: None }, alias: None });
    design.set_aggregate(2, None);
    assert_eq!(render(&design, &Postgres).lines().next(), Some("SELECT status, total, COUNT(*)"));
    design.move_item(2, 0);
    assert_eq!(render(&design, &Postgres).lines().next(), Some("SELECT COUNT(*), status, total"));
}

#[test]
fn a_column_made_an_aggregate_stops_grouping() {
    let mut design = read("SELECT status, total, COUNT(*) FROM orders GROUP BY status, total", &Postgres);
    design.set_aggregate(1, Some(Aggregate::Sum));
    assert_eq!(design.group_by, [Operand::Column(col(0, "status"))]);
    let mut design = read("SELECT status, COUNT(*) FROM orders GROUP BY status", &Postgres);
    design.toggle_column(col(0, "total"));
    design.set_aggregate(2, Some(Aggregate::Avg));
    let want = "SELECT status, COUNT(*), AVG(total)\nFROM orders\nGROUP BY status";
    assert_eq!(render(&design, &Postgres), want, "picked first, as a column's Aggregate menu does");
    let mut design = read("SELECT total, total AS again, COUNT(*) FROM orders GROUP BY total", &Postgres);
    design.set_aggregate(0, Some(Aggregate::Max));
    assert_eq!(design.group_by, [Operand::Column(col(0, "total"))], "another item still picks it");
}

// Any aggregate groups, one inside SQL or only in HAVING too; a window function doesn't.
#[test]
fn grouping_follows_every_aggregate_the_query_has() {
    let status = || Operand::Column(col(0, "status"));
    let mut design = read("SELECT status, count(1) AS n FROM orders GROUP BY status", &Postgres);
    design.toggle_column(col(0, "total"));
    assert_eq!(design.group_by, [status(), Operand::Column(col(0, "total"))]);
    let mut design = read("SELECT status FROM orders GROUP BY status HAVING COUNT(*) > 1", &Postgres);
    design.toggle_column(col(0, "total"));
    assert_eq!(design.group_by, [status(), Operand::Column(col(0, "total"))]);
    let mut design = read("SELECT status FROM orders GROUP BY status", &Postgres);
    design.toggle_column(col(0, "total"));
    assert_eq!(design.group_by, [status()], "grouping to de-duplicate stays");
    let mut design = read("SELECT status, SUM(total) OVER () AS running FROM orders", &Postgres);
    design.toggle_column(col(0, "user_id"));
    assert!(design.group_by.is_empty(), "a window function doesn't group");
    let sql = "SELECT status, SUM(total) / COUNT(*) AS mean, COUNT(*) FROM orders GROUP BY status";
    let mut design = read(sql, &Postgres);
    design.toggle_column(col(0, "user_id"));
    assert_eq!(design.group_by, [status(), Operand::Column(col(0, "user_id"))]);
    assert!(with_tables(&["orders"]).group_by.is_empty() && !with_tables(&["orders"]).aggregated());
}

// MySQL's `#` starts a comment, Postgres's is an operator.
#[test]
fn sql_as_written_is_read_in_the_designs_dialect() {
    let commented = || Item::Value { value: Operand::Expr("status # count(id)".into()), alias: None };
    let mut design = read("SELECT status FROM orders", &MySql);
    design.add_item(commented());
    assert!(!design.aggregated() && design.group_by.is_empty());
    let mut design = read("SELECT status FROM orders", &Postgres);
    design.add_item(commented());
    assert!(design.aggregated() && design.group_by == [Operand::Column(col(0, "status"))]);
}

#[test]
fn positions_in_order_by_and_group_by_follow_their_items() {
    let mut design = read("SELECT id, name FROM users ORDER BY 2 DESC", &Postgres);
    assert_eq!(design.order_by[0].by, Operand::Column(col(0, "name")));
    design.move_item(1, 0);
    assert!(render(&design, &Postgres).ends_with("ORDER BY name DESC"));
    let design = read("SELECT status, COUNT(*) FROM orders GROUP BY 1", &Postgres);
    assert_eq!(design.group_by, [Operand::Column(col(0, "status"))]);
}

#[test]
fn a_position_after_a_star_stays_a_position() {
    for sql in [
        "SELECT u.*, o.total FROM users u JOIN orders o ON o.user_id = u.id ORDER BY 2",
        "SELECT *, id FROM users ORDER BY 2",
    ] {
        let design = read(sql, &Postgres);
        assert_eq!(design.order_by[0].by, Operand::Expr("2".into()), "{sql}");
        assert!(render(&design, &Postgres).ends_with("ORDER BY 2"), "{sql}");
    }
    let design = read("SELECT id, u.* FROM users u ORDER BY 1", &Postgres);
    assert_eq!(design.order_by[0].by, Operand::Column(col(0, "id")));
}

#[test]
fn a_comma_before_an_outer_join_is_refused_except_in_sqlite() {
    let sql = "SELECT * FROM users u, orders o RIGHT JOIN payments p ON p.order_id = o.id";
    for driver in [Postgres, MySql, SqlServer] {
        assert_eq!(import(sql, &driver, &columns), Err(ImportError::Unsupported("FROM …, … RIGHT JOIN".into())));
    }
    let full = sql.replace("RIGHT", "FULL");
    assert_eq!(import(&full, &Postgres, &columns), Err(ImportError::Unsupported("FROM …, … FULL JOIN".into())));
    assert!(
        render(&read(sql, &Sqlite), &Sqlite)
            .ends_with("CROSS JOIN orders o\nRIGHT JOIN payments p ON p.order_id = o.id")
    );
    let design = read("SELECT * FROM users u RIGHT JOIN orders o ON o.user_id = u.id, payments p", &Postgres);
    assert_eq!(design.tables.len(), 3);
    let left = read("SELECT * FROM users u, orders o LEFT JOIN payments p ON p.order_id = o.id", &Postgres);
    assert_eq!(left.tables.len(), 3);
}

#[test]
fn a_mysql_double_bar_in_a_join_keeps_the_condition_whole() {
    let sql = "SELECT * FROM users u JOIN orders o ON o.user_id = u.id AND o.total > 1 || o.status = 'x'";
    let design = read(sql, &MySql);
    let join = design.tables[1].join.as_ref().expect("joined");
    assert!(join.on.is_empty());
    assert_eq!(join.extra, ["o.user_id = u.id AND o.total > 1 || o.status = 'x'"]);
    assert!(
        render(&design, &MySql).ends_with("INNER JOIN orders o ON o.user_id = u.id AND o.total > 1 || o.status = 'x'")
    );
}

#[test]
fn an_in_without_brackets_stays_as_written() {
    for (sql, driver) in [
        ("SELECT * FROM users WHERE id IN ids", ClickHouse),
        ("SELECT * FROM users WHERE id NOT IN [1, 2]", ClickHouse),
    ] {
        let design = read(sql, &driver);
        assert!(matches!(design.filters[0], Condition::Raw(_)), "{sql}");
        assert_eq!(render(&design, &driver), sql.replace(" FROM", "\nFROM").replace(" WHERE", "\nWHERE"));
    }
}

// A sort by an item's alias follows the alias, and its value once the alias goes.
#[test]
fn a_name_from_the_select_list_stays_a_name() {
    let mut design = read("SELECT status, COUNT(*) AS n FROM orders GROUP BY status ORDER BY n DESC", &Postgres);
    assert_eq!(design.order_by[0].by, Operand::Alias("n".into()));
    design.add_table(vec![], "users");
    assert!(render(&design, &Postgres).ends_with("ORDER BY n DESC"), "not a column of orders");
    design.set_alias(1, "Total".into());
    assert!(render(&design, &Postgres).ends_with("ORDER BY \"Total\" DESC"));
    design.set_alias(1, String::new());
    assert!(render(&design, &Postgres).ends_with("ORDER BY COUNT(*) DESC"));
    let mut design = read("SELECT name AS who FROM users ORDER BY who", &Postgres);
    design.remove_item(0);
    assert!(design.order_by.is_empty(), "the sort goes with its item");
}

#[test]
fn engine_extras_the_builder_would_drop_are_refused() {
    let refused = |sql: &str, driver: &DriverType| match import(sql, driver, &columns) {
        Err(ImportError::Unsupported(what)) => what,
        other => panic!("{sql}: {other:?}"),
    };
    assert_eq!(refused("SELECT * EXCEPT (name) FROM users", &ClickHouse), "* EXCEPT");
    assert_eq!(refused("SELECT * FROM users u ASOF LEFT JOIN orders o ON o.user_id = u.id", &ClickHouse), "ASOF JOIN");
    assert_eq!(refused("SELECT * FROM users u INNER HASH JOIN orders o ON o.user_id = u.id", &SqlServer), "HASH JOIN");
    assert_eq!(refused("WITH 1 AS one SELECT id FROM users", &ClickHouse), "WITH");
    assert_eq!(refused("WITH gone AS (DELETE FROM users RETURNING id) SELECT id FROM gone", &Postgres), "WITH");
    let names = [
        ("SELECT name, format FROM users", ClickHouse),
        ("SELECT * FROM settings", ClickHouse),
        ("SELECT * FROM users WHERE lock IN (1, 2)", Postgres),
    ];
    for (sql, driver) in names {
        assert!(import(sql, &driver, &columns).is_ok(), "{sql}: names, not clauses");
    }
}

#[test]
fn a_using_join_takes_a_pair_it_has_or_one_more_name() {
    let mut design = read("SELECT * FROM orders o JOIN payments p USING (id)", &Postgres);
    let before = design.clone();
    assert!(!design.link(col(1, "id"), col(0, "id")));
    assert_eq!(design, before, "nothing changes");
    assert!(design.link(col(0, "total"), col(1, "total")));
    assert_eq!(design.tables[1].join.as_ref().map(|join| join.using.clone()), Some(vec!["id".into(), "total".into()]));
}

#[test]
fn each_engine_gets_sql_it_accepts() {
    let mut design = with_tables(&["users"]);
    design.toggle_column(col(0, "name"));
    design.add_item(Item::All(None));
    assert_eq!(render(&design, &MySql), "SELECT name, users.*\nFROM users", "MySQL takes `*` only first");
    assert_eq!(render(&design, &Postgres), "SELECT name, *\nFROM users");
    let mut design = with_tables(&["users"]);
    design.distinct = true;
    design.offset = Some("20".into());
    assert!(render(&design, &SqlServer).ends_with("ORDER BY 1\nOFFSET 20 ROWS"), "DISTINCT sorts by the select list");
    let design = read("SELECT * FROM Клиенти", &Postgres);
    assert_eq!(design.tables[0].name, "Клиенти", "Postgres folds A-Z only");
    let sql = "SELECT * FROM users WHERE name = 'a' || name = 'b' AND id > 5";
    let mut design = read(sql, &MySql);
    assert_eq!(design.filters, [Condition::Raw("name = 'a' || name = 'b' AND id > 5".into())]);
    design.filters.push(Condition::Raw("active".into()));
    assert!(render(&design, &MySql).ends_with("WHERE (name = 'a' || name = 'b' AND id > 5)\n  AND active"));
}
