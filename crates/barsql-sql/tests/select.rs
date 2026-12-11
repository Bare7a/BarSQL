use barsql_core::SqlDialect::{self, ClickHouse, MySql, Postgres, Sqlite, TSql};
use barsql_sql::select::{
    Expr, ExprKind, FromItem, JoinKind, ParseError, Query, Select, SetExpr, SetOp, TableFactor, parse_query,
};

fn parse(sql: &str, dialect: SqlDialect) -> Query {
    parse_query(sql, dialect).unwrap_or_else(|error| panic!("{sql}: {error:?}"))
}

fn select(query: &Query) -> &Select {
    match &query.body {
        SetExpr::Select(select) => select,
        other => panic!("not a SELECT: {other:?}"),
    }
}

fn names(item: &FromItem) -> Vec<String> {
    let name = |factor: &TableFactor| match factor {
        TableFactor::Table { name, alias, .. } => {
            let name = name.iter().map(|part| part.value.as_str()).collect::<Vec<_>>().join(".");
            alias.as_ref().map_or(name.clone(), |alias| format!("{name} {}", alias.name.value))
        }
        TableFactor::Derived { alias, .. } => format!("({})", alias.as_ref().map_or("", |a| a.name.value.as_str())),
        TableFactor::Function { call, .. } => call.text.clone(),
        TableFactor::Arrays { text, .. } => text.clone(),
        TableFactor::Nested { .. } => "nested".into(),
    };
    [name(&item.factor)].into_iter().chain(item.joins.iter().map(|join| name(&join.factor))).collect()
}

fn texts(exprs: &[Expr]) -> Vec<&str> {
    exprs.iter().map(|e| e.text.as_str()).collect()
}

#[test]
fn every_engine_reads_its_own_select_syntax() {
    let generic = [
        "SELECT u.id, o.total FROM users u JOIN orders o ON o.user_id = u.id LEFT JOIN payments p ON p.order_id = o.id",
        "SELECT t.n FROM (SELECT count(*) AS n FROM orders GROUP BY user_id) t WHERE t.n > 1",
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 10) SELECT n FROM r",
        "SELECT id FROM a UNION SELECT id FROM b EXCEPT SELECT id FROM c",
        "SELECT id, row_number() OVER (PARTITION BY user_id ORDER BY created_at DESC) AS rn FROM orders",
        "SELECT CASE WHEN total > 100 THEN 'big' ELSE 'small' END AS size FROM orders o WHERE status IN ('paid', 'sent') AND EXISTS (SELECT 1 FROM users u WHERE u.id = o.user_id)",
        "SELECT DISTINCT a.x FROM a JOIN b USING (id) NATURAL JOIN c CROSS JOIN d",
    ];
    for dialect in SqlDialect::ALL {
        for sql in generic {
            parse(sql, dialect);
        }
    }
    let own = [
        (Postgres, "SELECT * FROM orders FOR UPDATE SKIP LOCKED"),
        (Postgres, "SELECT DISTINCT ON (user_id) user_id, total FROM orders ORDER BY user_id, created_at DESC"),
        (Postgres, "SELECT u.id, x.total FROM users u CROSS JOIN LATERAL (SELECT sum(total) AS total FROM orders) x"),
        (Postgres, "SELECT data->>'name' AS name, tags::text[] FROM docs WHERE data @> '{\"a\":1}'::jsonb AND id = $1"),
        (Postgres, "SELECT a.id FROM a FULL OUTER JOIN b ON b.id = a.id"),
        (Postgres, "SELECT $$it's$$ AS s, count(*) FILTER (WHERE total > 10) FROM orders"),
        (Postgres, "SELECT * FROM generate_series(1, 3) WITH ORDINALITY AS g(n, i)"),
        (MySql, "SELECT `u`.`id` FROM `users` `u` LIMIT 5, 10"),
        (MySql, "SELECT user_id, sum(total) FROM orders GROUP BY user_id WITH ROLLUP"),
        (MySql, "SELECT * FROM orders USE INDEX (idx_user) WHERE user_id = ?"),
        (MySql, "SELECT \"text\" AS s, 1 <=> NULL, id DIV 2 FROM t"),
        (MySql, "SELECT SQL_CALC_FOUND_ROWS * FROM a STRAIGHT_JOIN b ON b.id = a.id LOCK IN SHARE MODE"),
        (TSql, "SELECT TOP (10) PERCENT WITH TIES id FROM orders ORDER BY total"),
        (TSql, "SELECT u.id, x.total FROM users u OUTER APPLY (SELECT TOP 1 total FROM orders) x"),
        (TSql, "SELECT * FROM orders ORDER BY id OFFSET 10 ROWS FETCH NEXT 5 ROWS ONLY"),
        (TSql, "SELECT [name], N'ünï' AS s FROM [dbo].[users] WITH (NOLOCK) WHERE id = @id OPTION (RECOMPILE)"),
        (TSql, "SELECT total = sum(x) INTO #totals FROM t FOR XML PATH('')"),
        (Sqlite, "SELECT * FROM t WHERE name GLOB 'a*'"),
        (Sqlite, "SELECT * FROM t INDEXED BY idx_name WHERE name = :name"),
        (Sqlite, "SELECT rowid, typeof(x) FROM t NOT INDEXED WHERE x = ?1"),
        (ClickHouse, "SELECT * FROM hits SAMPLE 1/10 OFFSET 1/2 WHERE CounterID = 34"),
        (ClickHouse, "SELECT s, arr FROM t ARRAY JOIN arr"),
        (ClickHouse, "SELECT * FROM hits FINAL PREWHERE EventDate = today() WHERE UserID = 1"),
        (
            ClickHouse,
            "SELECT domain, count() FROM hits GROUP BY domain WITH TOTALS ORDER BY count() DESC LIMIT 5 BY domain",
        ),
        (ClickHouse, "SELECT * FROM hits SETTINGS max_threads = 8 FORMAT JSONEachRow"),
        (ClickHouse, "WITH 10 AS cap SELECT * FROM a FINAL GLOBAL ANY LEFT JOIN b USING id LIMIT cap"),
    ];
    for (dialect, sql) in own {
        parse(sql, dialect);
    }
}

#[test]
fn clauses_land_where_they_belong() {
    let sql = "SELECT u.name, count(*) AS n FROM users u LEFT JOIN orders o ON o.user_id = u.id \
               WHERE u.active AND o.total > 10 GROUP BY u.name HAVING count(*) > 1 ORDER BY n DESC, 1 LIMIT 5 OFFSET 10";
    let query = parse(sql, Postgres);
    let select = select(&query);
    let items: Vec<_> =
        select.items.iter().map(|i| (i.expr.text.as_str(), i.alias.as_ref().map(|a| a.value.as_str()))).collect();
    assert_eq!(items, [("u.name", None), ("count(*)", Some("n"))]);
    assert_eq!(names(&select.from[0]), ["users u", "orders o"]);
    assert_eq!(select.from[0].joins[0].kind, JoinKind::Left);
    assert_eq!(select.from[0].joins[0].on.as_ref().map(|on| on.text.as_str()), Some("o.user_id = u.id"));
    let ExprKind::And(terms) = &select.filter.as_ref().unwrap().kind else { panic!("{:?}", select.filter) };
    assert_eq!(texts(terms), ["u.active", "o.total > 10"]);
    assert_eq!(texts(&select.group_by.as_ref().unwrap().keys), ["u.name"]);
    assert_eq!(select.having.as_ref().map(|h| h.text.as_str()), Some("count(*) > 1"));
    let keys: Vec<_> = query.order_by.iter().map(|k| (k.text.as_str(), k.desc)).collect();
    assert_eq!(keys, [("n DESC", true), ("1", false)]);
    let limit = query.limit.as_ref().unwrap();
    assert_eq!(
        (limit.count.as_ref().map(|c| c.text.as_str()), limit.offset.as_ref().map(|o| o.text.as_str())),
        (Some("5"), Some("10"))
    );
    assert_eq!(&sql[select.from[0].joins[0].span.clone()], "orders o ON o.user_id = u.id");
}

#[test]
fn each_engine_limits_its_own_way() {
    let limit = |sql: &str, dialect| {
        let limit = parse(sql, dialect).limit.unwrap();
        (limit.count.map(|c| c.text), limit.offset.map(|o| o.text))
    };
    let some = |count: &str, offset: Option<&str>| (Some(count.to_string()), offset.map(str::to_string));
    assert_eq!(limit("SELECT * FROM t LIMIT 5, 10", MySql), some("10", Some("5")));
    assert_eq!(limit("SELECT * FROM t LIMIT 10 OFFSET 5", Sqlite), some("10", Some("5")));
    assert_eq!(limit("SELECT * FROM t ORDER BY a OFFSET 5 ROWS FETCH NEXT 10 ROWS ONLY", TSql), some("10", Some("5")));
    assert_eq!(limit("SELECT * FROM t FETCH FIRST 10 ROWS ONLY", Postgres), some("10", None));
    let query = parse("SELECT TOP (10) PERCENT WITH TIES * FROM t ORDER BY a", TSql);
    let top = select(&query).top.as_ref().unwrap();
    assert_eq!((top.count.text.as_str(), top.percent, top.with_ties), ("10", true, true));
    let query = parse("SELECT d, x FROM t ORDER BY x LIMIT 2 BY d LIMIT 10", ClickHouse);
    let by = query.limit_by.as_ref().unwrap();
    assert_eq!((by.count.text.as_str(), texts(&by.by)), ("2", vec!["d"]));
    assert_eq!(query.limit.and_then(|l| l.count).map(|c| c.text), Some("10".into()));
    assert_eq!(limit("SELECT * FROM t FETCH FIRST ROW ONLY", Postgres), some("1", None));
    assert!(parse("SELECT * FROM t ORDER BY a FETCH NEXT 3 ROWS WITH TIES", Postgres).limit.unwrap().with_ties);
    for sql in ["SELECT * FROM t LIMIT 1, 2 BY d", "SELECT * FROM t LIMIT 2 OFFSET 1 BY d"] {
        let by = parse(sql, ClickHouse).limit_by.unwrap();
        assert_eq!((by.count.text.as_str(), by.offset.map(|o| o.text)), ("2", Some("1".into())), "{sql}");
    }
}

#[test]
fn joins_know_their_kind() {
    let kinds = |sql: &str, dialect| -> Vec<(JoinKind, bool)> {
        let query = parse(sql, dialect);
        select(&query).from[0].joins.iter().map(|join| (join.kind, join.natural)).collect()
    };
    use JoinKind::*;
    assert_eq!(
        kinds("SELECT * FROM a LEFT OUTER JOIN b ON true RIGHT JOIN c ON true FULL JOIN d ON true", Postgres),
        [(Left, false), (Right, false), (Full, false)]
    );
    assert_eq!(
        kinds("SELECT * FROM a NATURAL LEFT JOIN b CROSS JOIN c INNER JOIN d USING (id)", Postgres),
        [(Left, true), (Cross, false), (Inner, false)]
    );
    assert_eq!(
        kinds("SELECT * FROM a CROSS APPLY f(a.x) OUTER APPLY (SELECT 1 AS y) b", TSql),
        [(CrossApply, false), (OuterApply, false)]
    );
    assert_eq!(
        kinds("SELECT * FROM a ANY LEFT JOIN b USING (id) LEFT SEMI JOIN c ON true ARRAY JOIN arr", ClickHouse),
        [(Left, false), (Semi, false), (Array, false)]
    );
    let query = parse("SELECT * FROM a JOIN b USING (id, region)", MySql);
    let using: Vec<_> = select(&query).from[0].joins[0].using.iter().map(|c| c.value.as_str()).collect();
    assert_eq!(using, ["id", "region"]);
    assert_eq!(
        kinds("SELECT * FROM a INNER HASH JOIN b ON a.id = b.id LEFT MERGE JOIN c ON c.id = a.id", TSql),
        [(Inner, false), (Left, false)]
    );
    let query = parse("SELECT * FROM f JOIN b ON b.hash = f.hash JOIN c ON c.left = global JOIN d ON true", ClickHouse);
    let conditions: Vec<_> =
        select(&query).from[0].joins.iter().map(|j| j.on.as_ref().unwrap().text.as_str()).collect();
    assert_eq!(conditions, ["b.hash = f.hash", "c.left = global", "true"]);
}

#[test]
fn a_second_on_joins_the_tables_before_it_as_one() {
    let query = parse("SELECT * FROM a LEFT JOIN b JOIN c ON c.id = b.id ON b.id = a.id", Postgres);
    let from = &select(&query).from[0];
    let [join] = from.joins.as_slice() else { panic!("{from:?}") };
    assert_eq!((join.kind, join.on.as_ref().map(|on| on.text.as_str())), (JoinKind::Left, Some("b.id = a.id")));
    let TableFactor::Nested { item, .. } = &join.factor else { panic!("{join:?}") };
    assert_eq!(names(item), ["b", "c"]);
    assert_eq!(item.joins[0].on.as_ref().map(|on| on.text.as_str()), Some("c.id = b.id"));
}

#[test]
fn hints_and_samples_leave_the_table_and_its_alias() {
    let tables = |sql: &str, dialect| names(&select(&parse(sql, dialect)).from[0]);
    assert_eq!(tables("SELECT * FROM [dbo].[users] u WITH (NOLOCK)", TSql), ["dbo.users u"]);
    assert_eq!(tables("SELECT * FROM orders o FORCE INDEX FOR JOIN (idx) JOIN t USING (id)", MySql), ["orders o", "t"]);
    assert_eq!(tables("SELECT * FROM t AS x INDEXED BY idx", Sqlite), ["t x"]);
    assert_eq!(tables("SELECT * FROM hits AS h FINAL SAMPLE 0.1", ClickHouse), ["hits h"]);
    assert_eq!(tables("SELECT * FROM t TABLESAMPLE SYSTEM (10) REPEATABLE (1) AS s", Postgres), ["t s"]);
    assert_eq!(tables("SELECT * FROM ONLY \"Parent\" p", Postgres), ["Parent p"]);
    assert_eq!(tables("SELECT * FROM sales s PIVOT (sum(amount) FOR m IN ([1], [2])) AS p", TSql), ["sales s"]);
    assert_eq!(tables("SELECT * FROM t FOR SYSTEM_TIME AS OF '2024-01-01' AS x", TSql), ["t x"]);
    assert_eq!(tables("SELECT * FROM t FOR SYSTEM_TIME BETWEEN @a AND @b x JOIN u ON u.id = x.id", TSql), ["t x", "u"]);
    assert_eq!(tables("SELECT * FROM OPENJSON(@j) WITH (id int '$.id') AS j", TSql), ["OPENJSON(@j)"]);
    assert_eq!(tables("SELECT * FROM db..t", TSql), ["db..t"]);
    assert_eq!(tables("SELECT * FROM ((SELECT 1 AS id) s JOIN t ON t.id = s.id)", Postgres), ["nested"]);
}

#[test]
fn expressions_say_what_shape_they_are() {
    let kind = |sql: &str, dialect| select(&parse(&format!("SELECT {sql}"), dialect)).items[0].expr.kind.clone();
    let column = |sql: &str| match kind(sql, Postgres) {
        ExprKind::Column { qualifier, name } => {
            qualifier.iter().map(|q| q.value.clone()).chain([name.value]).collect::<Vec<_>>().join("|")
        }
        other => panic!("{sql}: {other:?}"),
    };
    assert_eq!(column("a"), "a");
    assert_eq!(column("s.\"T\".a"), "s|T|a");
    assert!(matches!(kind("t.*", Postgres), ExprKind::Wildcard(q) if q.len() == 1));
    for value in ["NULL", "'x'", "-1", "$1", "DATE '2024-01-01'", "INTERVAL '1' DAY", "E'\\n'", "CURRENT_DATE"] {
        assert_eq!(kind(value, Postgres), ExprKind::Value, "{value}");
    }
    assert_eq!(kind("@id", TSql), ExprKind::Value);
    assert_eq!(kind("?1", Sqlite), ExprKind::Value);
    assert_eq!(kind(":name", Sqlite), ExprKind::Value);
    let ExprKind::Call { name, args } = kind("pg_catalog.round(avg(x), 2)", Postgres) else { panic!() };
    assert_eq!((name.len(), texts(&args)), (2, vec!["avg(x)", "2"]));
    let compare = |sql: &str, dialect| match kind(sql, dialect) {
        ExprKind::Compare { left, op, right } => (left.text, op, right.text),
        other => panic!("{sql}: {other:?}"),
    };
    let three = |a: &str, op: &str, b: &str| (a.to_string(), op.to_string(), b.to_string());
    assert_eq!(compare("a=-1", Postgres), three("a", "=", "-1"));
    assert_eq!(compare("data->>'k' <> 'v'", Postgres), three("data->>'k'", "<>", "'v'"));
    assert_eq!(compare("x NOT LIKE 'a%'", Postgres), three("x", "NOT LIKE", "'a%'"));
    assert_eq!(compare("x IS NOT NULL", Postgres), three("x", "IS NOT", "NULL"));
    assert_eq!(compare("x IN (1, 2)", Postgres), three("x", "IN", "(1, 2)"));
    assert_eq!(compare("a <=> b", MySql), three("a", "<=>", "b"));
    assert_eq!(kind("NOT a = 1", Postgres), ExprKind::Other);
    assert_eq!(kind("a = 1 OR b = 2 AND c = 3", Postgres), ExprKind::Other);
    let and = |sql: &str| match kind(sql, Postgres) {
        ExprKind::And(terms) => terms.into_iter().map(|t| t.text).collect::<Vec<_>>(),
        other => panic!("{sql}: {other:?}"),
    };
    assert_eq!(and("a BETWEEN 1 AND 2 AND b"), ["a BETWEEN 1 AND 2", "b"]);
    assert_eq!(and("CASE WHEN x AND y THEN 1 END = 1 AND z"), ["CASE WHEN x AND y THEN 1 END = 1", "z"]);
    assert_eq!(and("NOT a AND (b OR c)"), ["NOT a", "(b OR c)"]);
}

#[test]
fn items_find_their_aliases() {
    let aliases = |sql: &str, dialect| -> Vec<Option<String>> {
        select(&parse(sql, dialect)).items.iter().map(|i| i.alias.as_ref().map(|a| a.value.clone())).collect()
    };
    assert_eq!(
        aliases("SELECT count(*) n, a AS b, c \"Quoted\", d.e, x::text, y IS NULL FROM t", Postgres),
        [Some("n".into()), Some("b".into()), Some("Quoted".into()), None, None, None]
    );
    assert_eq!(
        aliases("SELECT CASE WHEN a THEN 1 END total, sum(x) OVER w FROM t WINDOW w AS (ORDER BY a)", Postgres),
        [Some("total".into()), None]
    );
    assert_eq!(aliases("SELECT n = count(*), 'x' AS 'label' FROM t", TSql), [Some("n".into()), Some("label".into())]);
    let none = |sql: &str, dialect| assert!(aliases(sql, dialect).iter().all(Option::is_none), "{sql}");
    none("SELECT INTERVAL '1' DAY, ts AT TIME ZONE 'UTC', a IS DISTINCT FROM b, BINARY c FROM t", Postgres);
    none("SELECT now() - INTERVAL 1 DAY, DATE '2024-01-01', 'a' 'b' FROM t", MySql);
    none("SELECT now() - INTERVAL ttl SECOND, d + INTERVAL (a + 1) DAY_HOUR FROM t", MySql);
    assert_eq!(
        aliases("SELECT now() - INTERVAL ttl SECOND s, date_add(d, INTERVAL 1 DAY) day FROM t", MySql),
        [Some("s".into()), Some("day".into())]
    );
    assert_eq!(
        aliases("SELECT x::double precision AS d, y::character varying z, name 'Label' FROM t", MySql),
        [Some("d".into()), Some("z".into()), Some("Label".into())]
    );
}

#[test]
fn names_beyond_ascii_and_clause_words_after_a_dot_stay_names() {
    let query = parse("SELECT café, t.naïve AS größe FROM tablé t JOIN 名前 n ON n.offset = t.limit", Postgres);
    let first = select(&query);
    let items: Vec<_> =
        first.items.iter().map(|i| (i.expr.text.as_str(), i.alias.as_ref().map(|a| a.value.as_str()))).collect();
    assert_eq!(items, [("café", None), ("t.naïve", Some("größe"))]);
    assert_eq!(names(&first.from[0]), ["tablé t", "名前 n"]);
    assert_eq!(first.from[0].joins[0].on.as_ref().map(|on| on.text.as_str()), Some("n.offset = t.limit"));
    let query = parse("SELECT format, k.from FROM t k WHERE window > 1 ORDER BY k.order", ClickHouse);
    let items: Vec<_> = select(&query).items.iter().map(|i| i.expr.text.as_str()).collect();
    assert_eq!(items, ["format", "k.from"]);
    assert_eq!(select(&query).filter.as_ref().map(|f| f.text.as_str()), Some("window > 1"));
    let query = parse("SELECT * EXCEPT (secret), t.* REPLACE (x + 1 AS x) FROM t", ClickHouse);
    assert!(select(&query).items.iter().all(|i| matches!(i.expr.kind, ExprKind::Wildcard(_))));
}

#[test]
fn text_reads_as_written_without_comments() {
    let sql = "SELECT a  +\n  /* why */ b AS s, -- trailing\n  f( x )  FROM t";
    let query = parse(sql, Postgres);
    let items = &select(&query).items;
    assert_eq!((items[0].text.as_str(), items[0].expr.text.as_str()), ("a + b AS s", "a + b"));
    assert_eq!(&sql[items[0].span.clone()], "a  +\n  /* why */ b AS s");
    assert_eq!(items[1].text, "f( x )");
}

#[test]
fn set_operations_follow_each_engines_precedence() {
    let shape = |dialect| match parse("SELECT 1 UNION SELECT 2 INTERSECT SELECT 3", dialect).body {
        SetExpr::SetOp { op, left, right, .. } => {
            (op, matches!(*left, SetExpr::SetOp { .. }), matches!(*right, SetExpr::SetOp { .. }))
        }
        other => panic!("{other:?}"),
    };
    assert_eq!(shape(Postgres), (SetOp::Union, false, true));
    assert_eq!(shape(Sqlite), (SetOp::Intersect, true, false));
    let query = parse("(SELECT a FROM t ORDER BY a LIMIT 1) UNION ALL (SELECT b FROM u)", MySql);
    let SetExpr::SetOp { all: true, left, .. } = &query.body else { panic!("{:?}", query.body) };
    assert!(matches!(&**left, SetExpr::Query(q) if q.limit.is_some() && !q.order_by.is_empty()));
    let query = parse("SELECT a FROM t ORDER BY a LIMIT 1 UNION ALL SELECT b FROM u", ClickHouse);
    assert!(matches!(&query.body, SetExpr::SetOp { left, .. } if matches!(&**left, SetExpr::Query(_))));
    let sql = "SELECT a FROM t UNION ALL SELECT b FROM u ORDER BY b LIMIT 2";
    let query = parse(sql, ClickHouse);
    assert!(query.order_by.is_empty() && query.limit.is_none(), "the last SELECT's own");
    let SetExpr::SetOp { right, .. } = &query.body else { panic!("{:?}", query.body) };
    assert!(matches!(&**right, SetExpr::Query(q) if q.limit.is_some()));
    let query = parse(sql, Postgres);
    assert!(!query.order_by.is_empty() && query.limit.is_some(), "the whole union's");
    assert_eq!(&sql[query.body.span()], "SELECT a FROM t UNION ALL SELECT b FROM u");
}

#[test]
fn queries_nest_with_their_own_parts() {
    let query = parse(
        "WITH a AS (SELECT 1 AS x), b(y) AS MATERIALIZED (SELECT 2) SELECT * FROM a, b, (VALUES (1), (2)) v(z)",
        Postgres,
    );
    let ctes: Vec<_> = query.ctes.iter().map(|c| (c.name.value.as_str(), c.columns.len())).collect();
    assert_eq!(ctes, [("a", 0), ("b", 1)]);
    let from = &select(&query).from;
    let TableFactor::Derived { query: values, alias: Some(alias), .. } = &from[2].factor else { panic!("{from:?}") };
    assert!(matches!(&values.body, SetExpr::Values { rows, .. } if rows.len() == 2));
    assert_eq!(alias.columns[0].value, "z");
    let query = parse("SELECT * FROM (a JOIN b ON a.id = b.id) AS ab LEFT JOIN c ON c.id = ab.id", Postgres);
    assert!(matches!(&select(&query).from[0].factor, TableFactor::Nested { alias: Some(_), .. }));
    assert_eq!(select(&query).from[0].joins.len(), 1);
    let query = parse("SELECT a IS DISTINCT FROM b, percentile_cont(0.5) WITHIN GROUP (ORDER BY x) FROM t", Postgres);
    assert_eq!(select(&query).items.len(), 2);
    assert_eq!(names(&select(&query).from[0]), ["t"]);
}

#[test]
fn half_typed_queries_fail_where_they_stop() {
    let at = |sql: &str| match parse_query(sql, Postgres) {
        Err(ParseError::Syntax { at, .. }) => at,
        other => panic!("{sql}: {other:?}"),
    };
    assert_eq!(at("SELECT u. FROM users u"), 10);
    assert_eq!(at("SELECT * FROM users u JOIN orders o ON "), 39);
    assert_eq!(at("SELECT * FROM users WHERE "), 26);
    assert_eq!(at("SELECT id, FROM users"), 11);
    assert_eq!(at("SELECT * FROM "), 14);
    assert_eq!(at("SELECT count(*) AS FROM t"), 19);
    assert_eq!(at("SELECT 'open FROM t"), 7);
    assert_eq!(at("SELECT a FROM t WHERE (a = 1"), 28);
    assert_eq!(at("SELECT 1 x y"), 11);
    assert_eq!(at("SELECT * FROM t WHERE a = 1 AND"), 31);
    assert_eq!(at("SELECT CASE WHEN a THEN 1 FROM t"), 32);
    assert_eq!(at("SELECT * FROM a JOIN b ON a.id = b. JOIN c"), 36);
}

#[test]
fn every_prefix_parses_or_fails_without_panicking() {
    let queries = [
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 3), s AS MATERIALIZED (VALUES (1, 'a'))\
         SELECT DISTINCT ON (a.x) a.x AS \"X\", count(*) FILTER (WHERE b.y IS NOT NULL) n, CASE WHEN c BETWEEN 1 AND 2 THEN \
         $$it's$$ END FROM a NATURAL LEFT JOIN (b JOIN c USING (id)) bc CROSS JOIN LATERAL f(a.x) WITH ORDINALITY g(v, i) \
         WHERE a.x = -1 AND (b.y OR c.z) AND d->>'k' NOT IN (SELECT k FROM e) GROUP BY ALL HAVING sum(x) > 0 WINDOW w AS \
         (ORDER BY a) ORDER BY 1 DESC NULLS LAST OFFSET 5 ROWS FETCH FIRST 10 ROWS ONLY FOR UPDATE SKIP LOCKED;",
        "SELECT TOP (10) PERCENT WITH TIES t = sum(x), [a].[b] FROM [dbo].[t] x WITH (NOLOCK) OUTER APPLY (SELECT 1 y) z \
         ORDER BY 1 OFFSET 2 ROWS OPTION (RECOMPILE)",
        "SELECT SQL_CALC_FOUND_ROWS `a`, \"s\" FROM t USE INDEX (i) STRAIGHT_JOIN u ON u.id = t.id GROUP BY a WITH ROLLUP \
         LIMIT 5, 10 LOCK IN SHARE MODE",
        "WITH 1 AS one SELECT d, count() FROM hits FINAL SAMPLE 1/10 GLOBAL ANY LEFT JOIN u USING id ARRAY JOIN arr AS a \
         PREWHERE x = 1 WHERE y = 2 GROUP BY d WITH TOTALS ORDER BY d LIMIT 3 BY d LIMIT 10 SETTINGS a = 1 FORMAT JSON",
        "SELECT rowid FROM t INDEXED BY i WHERE x GLOB 'a*' AND y = ?1 UNION SELECT 1 INTERSECT SELECT 2 EXCEPT SELECT :n",
    ];
    for sql in queries {
        for dialect in SqlDialect::ALL {
            for end in (0..=sql.len()).filter(|&end| sql.is_char_boundary(end)) {
                let _ = parse_query(&sql[..end], dialect);
            }
            assert!(parse_query(sql, dialect).is_ok() || dialect != own_dialect(sql), "{dialect:?}: {sql}");
        }
    }
}

// The engine each fixture above is written for.
fn own_dialect(sql: &str) -> SqlDialect {
    match () {
        _ if sql.contains("NOLOCK") => TSql,
        _ if sql.contains("ROLLUP") => MySql,
        _ if sql.contains("FINAL") => ClickHouse,
        _ if sql.contains("GLOB") => Sqlite,
        _ => Postgres,
    }
}

#[test]
fn only_one_query_is_a_query() {
    for sql in
        ["INSERT INTO t VALUES (1)", "WITH x AS (SELECT 1) DELETE FROM t", "SELECT 1; SELECT 2", "", "-- nothing"]
    {
        assert_eq!(parse_query(sql, Postgres), Err(ParseError::NotQuery), "{sql}");
    }
    assert!(matches!(parse_query("SELEC 1", Postgres), Err(ParseError::Syntax { at: 0, .. })));
    assert!(parse_query("SELECT 1;", Postgres).is_ok());
    assert!(parse_query("; SELECT 1", Postgres).is_ok());
    assert!(select(&parse("SELECT FROM t", Postgres)).items.is_empty());
    assert!(parse("WITH gone AS (DELETE FROM t RETURNING *) SELECT * FROM gone", Postgres).ctes.is_empty());
}

#[test]
fn nesting_stops_at_an_error_before_the_stack_does() {
    let deep = format!("SELECT {}1{}", "(".repeat(300), ")".repeat(300));
    assert!(matches!(parse_query(&deep, Postgres), Err(ParseError::Syntax { expected: "a smaller query", .. })));
    let unions = vec!["SELECT 1"; 1002].join(" UNION ");
    assert!(matches!(parse_query(&unions, Postgres), Err(ParseError::Syntax { expected: "a smaller query", .. })));
    for link in [" JOIN ", ", "] {
        let chain = |n: usize| format!("SELECT * FROM {}", vec!["t"; n].join(link));
        assert!(parse_query(&chain(1000), Postgres).is_ok(), "{link}");
        let long = parse_query(&chain(1002), Postgres);
        assert!(matches!(long, Err(ParseError::Syntax { expected: "a smaller query", .. })), "{link}");
    }
    let mixed = format!("{} UNION SELECT * FROM {}", vec!["SELECT 1"; 600].join(" UNION "), vec!["t"; 600].join(", "));
    assert!(matches!(parse_query(&mixed, Postgres), Err(ParseError::Syntax { expected: "a smaller query", .. })));
}
