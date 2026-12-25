use std::cell::RefCell;
use std::rc::Rc;

use barsql_core::{
    ColumnInfo, ConnectionConfig, DriverType, ObjectKind, ObjectRef, RoutineInfo, SchemaFilter, SqlDialect,
};
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{Entity, Modifiers, MouseButton, MouseDownEvent, TestAppContext, VisualTestContext};

use super::per_connection::{GroupKey, GroupState};
use super::{
    DdlUse, SchemaTree, SchemaTreeEvent, column_details, column_icon, column_matches, group_icon, match_ranges,
    relation_look, search_mark, table_matches, type_label, type_needle, unbroken_paths,
};
use crate::assets::AppAssets;
use crate::i18n::I18n;
use crate::schema_objects::{Group, group_key, routine_rows, schema_group_key};
use crate::state;
use crate::test_support::{Env, in_root, settle};

// In Root, so its menus can open.
fn open<'a>(env: &Env, cx: &'a mut TestAppContext) -> (Entity<SchemaTree>, &'a mut VisualTestContext) {
    let (tree, cx) = in_root(cx, SchemaTree::new);
    let connection = env.connection.clone();
    tree.update(cx, |tree, cx| tree.set_connection(Some(connection), cx));
    (tree, cx)
}

fn ids(tree: &Entity<SchemaTree>, cx: &mut VisualTestContext) -> Vec<String> {
    cx.update(|_, cx| tree.read(cx).rows.iter().map(|row| row.id.to_string()).collect())
}

fn has(tree: &Entity<SchemaTree>, id: &str) -> impl FnMut(&mut VisualTestContext) -> bool {
    let (tree, id) = (tree.clone(), id.to_string());
    move |cx| ids(&tree, cx).contains(&id)
}

fn connect(tree: &Entity<SchemaTree>, cx: &mut VisualTestContext) {
    tree.update(cx, |tree, cx| tree.connect(cx));
    settle(cx, has(tree, "s:main"));
}

fn inserts(tree: &Entity<SchemaTree>, cx: &mut VisualTestContext) -> Rc<RefCell<Vec<String>>> {
    let inserted = Rc::new(RefCell::new(Vec::new()));
    let seen = inserted.clone();
    cx.update(|_, cx| {
        cx.subscribe(tree, move |_, event: &SchemaTreeEvent, _| {
            if let SchemaTreeEvent::Insert(text) = event {
                seen.borrow_mut().push(text.clone());
            }
        })
        .detach()
    });
    inserted
}

// Picks item `downs` of the options menu with the keyboard. Separators don't count.
fn pick_option(downs: usize, cx: &mut VisualTestContext) {
    cx.update(|window, cx| window.click("schema-options", cx));
    cx.update(|window, cx| window.draw(cx).clear(cx));
    cx.simulate_keystrokes(&format!("{}enter", "down ".repeat(downs + 1)));
    cx.run_until_parked();
}

#[test]
fn a_windows_path_stays_whole_in_an_error() {
    let error = "ssh tunnel: cannot read private key C:\\Users\\me\\.ssh\\id_ed25519: not found (os error 3)";
    assert_eq!(
        unbroken_paths(error),
        "ssh tunnel: cannot read private key C:\u{2060}\\Users\\me\\.ssh\\id_ed25519: not found (os error 3)"
    );
    assert_eq!(unbroken_paths("a:b\\c and 1:\\d"), "a:b\\c and 1:\\d", "only a drive letter's colon");
}

#[test]
fn search_matches_names_and_column_types() {
    let sqlite = DriverType::Sqlite;
    let column = ColumnInfo { name: "created_at".into(), data_type: "timestamp".into(), ..Default::default() };
    assert!(column_matches(&sqlite, &column, "created"));
    assert!(column_matches(&sqlite, &column, "timest"));
    assert!(!column_matches(&sqlite, &column, "name"));
    assert!(table_matches(&sqlite, "Things", None, "thin"));
    assert!(table_matches(&sqlite, "t", Some(std::slice::from_ref(&column)), "stamp"));
    assert!(!table_matches(&sqlite, "t", Some(&[column]), "zzz"));
}

// The tree shows `varchar(50)`, so searching for what's shown finds it, as does the catalog's own spelling.
fn column(name: &str, data_type: &str) -> ColumnInfo {
    ColumnInfo { name: name.into(), data_type: data_type.into(), ..Default::default() }
}

// A key's icon says it's a key whatever its type, and a column that takes its values from a fixed list says so
// before its type does.
#[test]
fn column_icons_put_keys_first_then_fixed_lists_then_the_type() {
    let pg = Some(SqlDialect::Postgres);
    let statuses = vec!["draft".to_string(), "live".to_string()];
    let key = ColumnInfo { is_primary: true, enum_values: statuses.clone(), ..column("code", "character varying(10)") };
    let link = ColumnInfo { is_foreign: true, ..column("author_id", "uuid") };
    let status = ColumnInfo { enum_values: statuses, ..column("status", "character varying(10)") };
    assert_eq!(column_icon(&key, pg), Lucide::KeyRound);
    assert_eq!(column_icon(&link, pg), Lucide::Link);
    assert_eq!(column_icon(&status, pg), Lucide::List);
    assert_eq!(column_icon(&column("metadata", "jsonb"), pg), Lucide::Braces);
    assert_eq!(column_icon(&column("created_at", "timestamp without time zone"), pg), Lucide::CalendarClock);
    assert_eq!(column_icon(&column("location", "point"), pg), Lucide::Columns3);
}

// An icon the app doesn't ship draws as nothing, so each one the tree can pick has to load.
#[test]
fn every_icon_the_tree_can_draw_is_shipped() {
    use gpui_kit::AssetSource as _;
    let pg = Some(SqlDialect::Postgres);
    let types = ["bigint", "text", "boolean", "date", "time", "timestamp", "jsonb", "uuid", "bytea", "text[]", "point"];
    let mut icons: Vec<Lucide> = types.into_iter().map(|data_type| column_icon(&column("c", data_type), pg)).collect();
    icons.push(column_icon(&ColumnInfo { enum_values: vec!["a".into()], ..column("c", "text") }, pg));
    icons.push(column_icon(&ColumnInfo { is_primary: true, ..column("c", "text") }, pg));
    icons.push(column_icon(&ColumnInfo { is_foreign: true, ..column("c", "text") }, pg));
    icons
        .extend([ObjectKind::Table, ObjectKind::View, ObjectKind::MaterializedView].iter().map(|k| relation_look(k).0));
    icons.extend(Group::TABLE.into_iter().chain(Group::SCHEMA).map(group_icon));
    for icon in icons {
        let path = icon.path();
        assert!(AppAssets.load(&path).ok().flatten().is_some(), "{path}");
    }
}

#[test]
fn nullable_types_end_in_a_question_mark_unless_the_type_says_so() {
    let nullable = |data_type: &str| ColumnInfo { is_nullable: true, ..column("c", data_type) };
    assert_eq!(type_label(&nullable("character varying(255)"), Some(SqlDialect::Postgres)), "varchar(255)?");
    assert_eq!(type_label(&column("id", "bigint"), Some(SqlDialect::Postgres)), "bigint");
    assert_eq!(type_label(&nullable("Nullable(String)"), Some(SqlDialect::ClickHouse)), "Nullable(String)");
}

// A materialized view stores rows and a view doesn't, so they can't share an icon or a badge.
#[test]
fn materialized_views_look_apart_from_views() {
    let en = I18n::new("en");
    let (view_icon, view_badge) = relation_look(&ObjectKind::View);
    let (stored_icon, stored_badge) = relation_look(&ObjectKind::MaterializedView);
    assert_ne!(view_icon, stored_icon);
    let (view_badge, stored_badge) = (view_badge.unwrap(), stored_badge.unwrap());
    assert_ne!(en.t(view_badge), en.t(stored_badge));
    assert_ne!(en.t(stored_badge).as_ref(), stored_badge, "the badge has no English label");
    assert_eq!(relation_look(&ObjectKind::Table), (Lucide::Table2, None));
}

// The needle arrives lowercased, so `ID` matches, and every occurrence is marked, not just the first.
#[test]
fn matches_are_marked_wherever_they_fall_in_any_case() {
    assert_eq!(match_ranges("Post_ID", "id"), vec![5..7]);
    assert_eq!(match_ranges("id_paid", "id"), vec![0..2, 5..7]);
    assert!(match_ranges("users", "id").is_empty());
    assert!(match_ranges("users", "").is_empty());
}

#[test]
fn search_marks_keep_the_rows_font() {
    let color = gpui_kit::hsla(0.6, 0.5, 0.5, 1.);
    let mark = search_mark(color);
    assert_eq!((mark.color, mark.font_weight), (Some(color), None));
    assert_eq!(mark.background_color, Some(color.opacity(crate::tokens::TINT)));
}

// A column found by its name doesn't light up its type too, as `user_id uuid` would for "id". One found by its type,
// like `metadata jsonb` for "json", has the type marked, since that's why it's listed.
#[test]
fn a_type_is_marked_only_when_the_name_did_not_match() {
    assert_eq!(type_needle("user_id", "id"), "");
    assert_eq!(type_needle("metadata", "json"), "json");
}

// `İ` lowercases to two characters, three bytes for two, so a range found in the lowercased name has to be mapped
// back onto the name as written.
#[test]
fn a_match_after_a_letter_that_lowercases_longer_still_lands_on_its_own_bytes() {
    assert_eq!(match_ranges("İd", "d"), vec![2..3]);
    assert_eq!(match_ranges("xİdİ", "i̇d"), vec![1..4]);
}

#[test]
fn search_matches_the_type_as_shown() {
    let column = ColumnInfo { name: "email".into(), data_type: "character varying(50)".into(), ..Default::default() };
    assert!(column_matches(&DriverType::Postgres, &column, "varchar"));
    assert!(column_matches(&DriverType::Postgres, &column, "character var"));
}

#[gpui_kit::test]
fn connecting_loads_and_expands_the_schema_then_tables_open_lazily(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let id = env.connection.id.clone();
    env.runtime.block_on(env.bar.execute_query(&id, "CREATE INDEX things_name ON things(name)")).unwrap();
    let (tree, cx) = open(&env, cx);
    assert!(ids(&tree, cx).is_empty(), "nothing before connecting");
    let events = Rc::new(RefCell::new(Vec::new()));
    let seen = events.clone();
    cx.update(|_, cx| {
        cx.subscribe(&tree, move |_, event: &SchemaTreeEvent, _| {
            if let SchemaTreeEvent::Connected(id) = event {
                seen.borrow_mut().push(id.clone());
            }
        })
        .detach()
    });
    connect(&tree, cx);
    assert_eq!(events.borrow().as_slice(), std::slice::from_ref(&id));
    assert_eq!(ids(&tree, cx)[..2], ["s:main", "t:main.things"], "the loaded schema opens");

    tree.update(cx, |tree, cx| tree.toggle_table("main", "things", cx));
    settle(cx, has(&tree, "c:main.things.name"));
    assert!(ids(&tree, cx).contains(&"c:main.things.id".to_string()));
    let stored = cx.update(|_, cx| state::setting(cx, super::TABLES_EXPANDED_KEY)).unwrap();
    assert_eq!(stored, format!("{{\"{id}:main:things\":true}}"));

    let key = group_key(&id, "main", "things", Group::Indexes);
    tree.update(cx, |tree, cx| tree.toggle_group(GroupKey::table("main", "things", Group::Indexes), cx));
    settle(cx, has(&tree, &format!("o:{key}:things_name")));
}

// The connection switcher connects on its own, then the sidebar hands the tree the connection it already shows.
#[gpui_kit::test]
fn a_connection_made_elsewhere_loads_when_the_sidebar_shows_it_again(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    // Seeding left the connection open.
    env.runtime.block_on(env.bar.disconnect(&env.connection.id));
    let (tree, cx) = open(&env, cx);
    assert!(ids(&tree, cx).is_empty(), "nothing before connecting");
    env.runtime.block_on(env.bar.connect(&env.connection.id)).unwrap();
    let connection = env.connection.clone();
    tree.update(cx, |tree, cx| tree.set_connection(Some(connection), cx));
    settle(cx, has(&tree, "s:main"));
}

#[gpui_kit::test]
fn searching_filters_tables_by_column_and_counts_them(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let id = env.connection.id.clone();
    env.runtime.block_on(env.bar.execute_query(&id, "CREATE TABLE others (id INTEGER, label TEXT)")).unwrap();
    let (tree, cx) = open(&env, cx);
    connect(&tree, cx);
    tree.update(cx, |tree, cx| tree.set_needle("label".into(), cx));
    settle(cx, has(&tree, "c:main.others.label"));
    let rows = ids(&tree, cx);
    assert_eq!(rows, ["s:main", "t:main.others", "c:main.others.label"], "only the matching column, no groups");
    let count = cx.update(|_, cx| match &tree.read(cx).rows[0].kind {
        super::RowKind::Schema { count, .. } => count.clone(),
        _ => None,
    });
    assert_eq!(count.as_deref(), Some("1/2"));

    tree.update(cx, |tree, cx| tree.set_needle("nothing matches this".into(), cx));
    settle(cx, |cx| ids(&tree, cx).is_empty());
}

// A search loads columns a few at a time, and doesn't keep asking for a table whose columns failed.
#[gpui_kit::test]
fn a_search_loads_columns_a_few_at_a_time_and_a_failure_once(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let id = env.connection.id.clone();
    let mut seed: Vec<String> = (0..40).map(|n| format!("CREATE TABLE t{n} (a INTEGER)")).collect();
    seed.extend(
        ["CREATE TABLE gone (a INTEGER)", "CREATE VIEW broken AS SELECT a FROM gone", "DROP TABLE gone"]
            .map(String::from),
    );
    for sql in &seed {
        env.runtime.block_on(env.bar.execute_query(&id, sql)).unwrap();
    }
    let (tree, cx) = open(&env, cx);
    connect(&tree, cx);
    let tables: Vec<String> = cx.update(|_, cx| {
        crate::schema::get(cx, &id).unwrap().tables("main").unwrap().iter().map(|t| t.name.clone()).collect()
    });
    assert!(tables.len() > 40);
    let state = |cx: &mut VisualTestContext| {
        cx.update(|_, cx| {
            let data = crate::schema::get(cx, &id).unwrap();
            let pending = tables.iter().filter(|t| data.columns_loading("main", t)).count();
            let settled = tables.iter().all(|t| data.columns("main", t).is_some() || data.columns_failed("main", t));
            (pending, settled)
        })
    };
    tree.update(cx, |tree, cx| tree.set_needle("zzz".into(), cx));
    assert_eq!(state(cx).0, crate::schema::COLUMN_LOAD_BATCH);
    settle(cx, |cx| {
        let (pending, settled) = state(cx);
        assert!(pending <= crate::schema::COLUMN_LOAD_BATCH, "{pending} in flight");
        settled && pending == 0
    });
    assert!(cx.update(|_, cx| crate::schema::get(cx, &id).unwrap().columns_failed("main", "broken")));
    tree.update(cx, |tree, cx| tree.set_needle("zzzz".into(), cx));
    assert_eq!(state(cx).0, 0, "the failed table isn't asked again");
}

#[gpui_kit::test]
fn only_a_filter_that_empties_the_tree_says_so(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tree, cx) = open(&env, cx);
    connect(&tree, cx);
    assert!(cx.update(|_, cx| tree.read(cx).has_open(cx)), "main opens as it loads");
    let excluding = |pattern: &str| ConnectionConfig {
        schema_filter: SchemaFilter { enabled: true, exclude: pattern.into(), ..Default::default() },
        ..env.connection.clone()
    };
    tree.update(cx, |tree, cx| tree.set_connection(Some(excluding("^MAIN$")), cx));
    settle(cx, |cx| ids(&tree, cx).is_empty());
    tree.update(cx, |tree, cx| tree.set_needle("orders".into(), cx));
    cx.update(|_, cx| {
        let tree = tree.read(cx);
        assert!(tree.says_all_filtered(cx), "a search doesn't hide why the tree is empty");
        assert!(!tree.has_open(cx), "a hidden schema leaves Collapse all nothing to do");
    });
    tree.update(cx, |tree, cx| tree.set_needle(String::new(), cx));

    // A picked MySQL database shows whatever the filter says, and one the list lacks isn't the filter's doing.
    for (picked, shown) in [("main", true), ("unlisted", false)] {
        tree.update(cx, |tree, cx| {
            tree.only_schema = Some(picked.into());
            tree.rebuild(cx);
        });
        assert_eq!(ids(&tree, cx).contains(&"s:main".to_string()), shown, "{picked}");
        assert!(!cx.update(|_, cx| tree.read(cx).says_all_filtered(cx)), "{picked}");
    }
}

#[gpui_kit::test]
fn a_table_filter_hides_tables_inside_a_schema_the_filter_keeps(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let id = env.connection.id.clone();
    env.runtime.block_on(env.bar.execute_query(&id, "CREATE TABLE others (id INTEGER)")).unwrap();
    let (tree, cx) = open(&env, cx);
    connect(&tree, cx);
    assert!(has(&tree, "t:main.things")(cx) && has(&tree, "t:main.others")(cx));
    let with = |include: &str, exclude: &str| ConnectionConfig {
        schema_filter: SchemaFilter {
            enabled: true,
            tables_include: include.into(),
            tables_exclude: exclude.into(),
            ..Default::default()
        },
        ..env.connection.clone()
    };
    tree.update(cx, |tree, cx| tree.set_connection(Some(with("", "^others$")), cx));
    let rows = ids(&tree, cx);
    assert!(rows.contains(&"t:main.things".into()) && !rows.contains(&"t:main.others".into()), "{rows:?}");
    tree.update(cx, |tree, cx| tree.set_connection(Some(with("^zzz$", "")), cx));
    let rows = ids(&tree, cx);
    assert!(rows.contains(&"s:main".into()) && !rows.iter().any(|id| id.starts_with("t:")), "{rows:?}");
}

#[gpui_kit::test]
fn a_closed_row_leaves_the_saved_expansion_and_reads_back_at_once(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tree, cx) = open(&env, cx);
    connect(&tree, cx);
    let key = format!("{}:main", env.connection.id);
    let saved = |cx: &mut VisualTestContext| {
        let raw = cx.update(|_, cx| state::setting(cx, super::SCHEMA_EXPANDED_KEY)).unwrap_or_default();
        serde_json::from_str::<std::collections::BTreeMap<String, bool>>(&raw).unwrap_or_default()
    };
    assert_eq!(saved(cx).get(&key), Some(&true));
    tree.update(cx, |tree, cx| tree.toggle_schema("main", cx));
    assert!(cx.update(|_, cx| tree.read(cx).trees.saved_schemas().is_empty()), "no false entry is kept");
    assert!(saved(cx).is_empty());
    env.bar.flush_settings().unwrap();
    assert!(saved(cx).is_empty());
}

#[gpui_kit::test]
fn toggling_show_all_databases_redraws_the_tree_at_once(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tree, cx) = open(&env, cx);
    connect(&tree, cx);
    let mysql = |all: bool| ConnectionConfig {
        driver: DriverType::MySql,
        database: "other".into(),
        show_all_databases: all,
        ..env.connection.clone()
    };
    tree.update(cx, |tree, cx| tree.set_connection(Some(mysql(false)), cx));
    assert!(ids(&tree, cx).contains(&"s:main".to_string()));
    tree.update(cx, |tree, cx| tree.set_connection(Some(mysql(true)), cx));
    assert!(!ids(&tree, cx).contains(&"s:main".to_string()), "only the picked database shows");
    tree.update(cx, |tree, cx| tree.set_connection(Some(mysql(false)), cx));
    assert!(ids(&tree, cx).contains(&"s:main".to_string()));
}

#[gpui_kit::test]
fn the_filter_takes_a_hidden_schemas_load_error_and_import_with_it(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tree, cx) = open(&env, cx);
    connect(&tree, cx);
    let id = env.connection.id.clone();
    cx.update(|_, cx| crate::schema::add_failed_schema(&id, "audit", cx));
    settle(cx, |cx| cx.update(|_, cx| tree.read(cx).error.is_some()));
    let excluding = |pattern: &str| ConnectionConfig {
        schema_filter: SchemaFilter { enabled: true, exclude: pattern.into(), ..Default::default() },
        ..env.connection.clone()
    };
    tree.update(cx, |tree, cx| tree.set_connection(Some(excluding("^audit$")), cx));
    cx.update(|_, cx| {
        let tree = tree.read(cx);
        assert_eq!(tree.error, None, "audit's failure goes with audit");
        assert_eq!(tree.import_schema(cx).as_deref(), Some("main"));
    });
    tree.update(cx, |tree, cx| tree.set_connection(Some(excluding("^main$")), cx));
    cx.update(|_, cx| {
        let tree = tree.read(cx);
        assert!(tree.error.is_some(), "audit shows again, and so does its failure");
        assert_eq!(tree.import_schema(cx).as_deref(), Some("audit"));
    });
}

#[gpui_kit::test]
fn refresh_reloads_and_forgets_loaded_groups(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let id = env.connection.id.clone();
    let (tree, cx) = open(&env, cx);
    connect(&tree, cx);
    tree.update(cx, |tree, cx| tree.toggle_table("main", "things", cx));
    settle(cx, has(&tree, "c:main.things.id"));
    let key = group_key(&id, "main", "things", Group::Indexes);
    tree.update(cx, |tree, cx| tree.toggle_group(GroupKey::table("main", "things", Group::Indexes), cx));
    settle(cx, has(&tree, &format!("n:{key}")));
    env.runtime.block_on(env.bar.execute_query(&id, "CREATE TABLE later (id INTEGER)")).unwrap();
    tree.update(cx, |tree, cx| tree.refresh(cx));
    settle(cx, has(&tree, "t:main.later"));
    assert!(!ids(&tree, cx).contains(&format!("n:{key}")), "groups start collapsed again");
}

// DDL a query tab ran shows without a Refresh: the lists load again in place, and an open group with them.
#[gpui_kit::test]
fn ddl_from_a_query_tab_reloads_the_lists_and_open_groups_in_place(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let id = env.connection.id.clone();
    let (tree, cx) = open(&env, cx);
    connect(&tree, cx);
    tree.update(cx, |tree, cx| tree.toggle_table("main", "things", cx));
    settle(cx, has(&tree, "c:main.things.id"));
    let key = group_key(&id, "main", "things", Group::Indexes);
    tree.update(cx, |tree, cx| tree.toggle_group(GroupKey::table("main", "things", Group::Indexes), cx));
    settle(cx, has(&tree, &format!("n:{key}")));
    let script = "CREATE TABLE later (id INTEGER); CREATE INDEX things_name ON things(name)";
    for sql in script.split("; ") {
        env.runtime.block_on(env.bar.execute_query(&id, sql)).unwrap();
    }
    let changes = barsql_sql::catalog_changes::catalog_changes(&DriverType::Sqlite, script);
    cx.update(|_, cx| crate::schema::refresh_after_ddl(&id, &changes, cx));
    assert!(has(&tree, "c:main.things.id")(cx), "the rows stay while the lists load");
    settle(cx, has(&tree, "t:main.later"));
    settle(cx, has(&tree, &format!("o:{key}:things_name")));
}

// SQLite stores no routines, so the tree is told it shows a server that does, with these listed in main.
fn show_routines(tree: &Entity<SchemaTree>, env: &Env, cx: &mut VisualTestContext, names: &[(&str, ObjectKind)]) {
    let server = ConnectionConfig { driver: DriverType::Postgres, ..env.connection.clone() };
    let routine = |(name, kind): &(&str, ObjectKind)| RoutineInfo {
        name: name.to_string(),
        schema: "main".into(),
        kind: kind.clone(),
        ..Default::default()
    };
    let id = env.connection.id.clone();
    tree.update(cx, |tree, cx| {
        tree.set_connection(Some(server), cx);
        for (group, rows) in routine_rows(names.iter().map(routine).collect()) {
            tree.trees.entry(&id).groups.insert(GroupKey::schema("main", group), GroupState::Loaded(rows));
        }
        tree.rebuild(cx);
    });
}

#[gpui_kit::test]
fn functions_and_procedures_list_apart_and_a_search_finds_them_by_name(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let id = env.connection.id.clone();
    let (tree, cx) = open(&env, cx);
    connect(&tree, cx);
    let names = [
        ("order_total", ObjectKind::Function),
        ("tidy_text", ObjectKind::Function),
        ("tidy_orders", ObjectKind::Procedure),
        ("purge_logs", ObjectKind::Procedure),
    ];
    show_routines(&tree, &env, cx, &names);
    let (functions, procedures) =
        (schema_group_key(&id, "main", Group::Functions), schema_group_key(&id, "main", Group::Procedures));
    let folders = [format!("g:{functions}"), format!("g:{procedures}")];
    let rows = ids(&tree, cx);
    assert!(rows.ends_with(&folders), "both folders, closed, under the tables: {rows:?}");

    tree.update(cx, |tree, cx| tree.set_needle("tidy".into(), cx));
    let found = [&folders[0], &format!("o:{functions}:tidy_text"), &folders[1], &format!("o:{procedures}:tidy_orders")];
    assert_eq!(ids(&tree, cx), ["s:main"].into_iter().chain(found.map(String::as_str)).collect::<Vec<_>>());
    let counts: Vec<String> = cx.update(|_, cx| {
        let rows = &tree.read(cx).rows;
        rows.iter()
            .filter_map(|row| match &row.kind {
                super::RowKind::Group { count, kept_open: true, .. } => count.clone(),
                _ => None,
            })
            .collect()
    });
    assert_eq!(counts, ["1/2", "1/2"], "each folder held open on what it found");

    tree.update(cx, |tree, cx| tree.set_needle("purge".into(), cx));
    assert_eq!(ids(&tree, cx), ["s:main", &folders[1], &format!("o:{procedures}:purge_logs")]);
    tree.update(cx, |tree, cx| tree.set_needle(String::new(), cx));
    assert!(ids(&tree, cx).ends_with(&folders), "closed again once the search ends");
}

#[gpui_kit::test]
fn a_search_loads_routines_and_a_failed_list_waits_for_its_folder(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let id = env.connection.id.clone();
    let (tree, cx) = open(&env, cx);
    connect(&tree, cx);
    let server = ConnectionConfig { driver: DriverType::Postgres, ..env.connection.clone() };
    tree.update(cx, |tree, cx| tree.set_connection(Some(server), cx));
    let state = |cx: &mut VisualTestContext, group: Group| {
        cx.update(|_, cx| {
            match tree.read(cx).trees.get(&id).and_then(|t| t.groups.get(&GroupKey::schema("main", group))) {
                Some(GroupState::Loading(_)) => "loading",
                Some(GroupState::Loaded(_)) => "loaded",
                Some(GroupState::Failed) => "failed",
                None => "unasked",
            }
        })
    };
    tree.update(cx, |tree, cx| tree.set_needle("tidy".into(), cx));
    assert_eq!(state(cx, Group::Procedures), "loading");
    settle(cx, |cx| state(cx, Group::Functions) == "loaded");

    tree.update(cx, |tree, cx| {
        for group in Group::SCHEMA {
            tree.trees.entry(&id).groups.insert(GroupKey::schema("main", group), GroupState::Failed);
        }
        tree.set_needle("tidy_".into(), cx);
    });
    assert_eq!(state(cx, Group::Procedures), "failed", "the search doesn't ask again");
    tree.update(cx, |tree, cx| {
        tree.set_needle(String::new(), cx);
        tree.toggle_group(GroupKey::schema("main", Group::Procedures), cx);
    });
    assert_eq!(state(cx, Group::Functions), "loading", "one list fills both folders");
    settle(cx, has(&tree, &format!("n:{}", schema_group_key(&id, "main", Group::Procedures))));
}

fn error(tree: &Entity<SchemaTree>, cx: &mut VisualTestContext) -> Option<String> {
    cx.update(|_, cx| tree.read(cx).error.clone())
}

// A failure's own notice doesn't ask again: an open table waits for a toggle, Refresh or reconnect. A load that
// then succeeds takes the error card away.
#[gpui_kit::test]
fn a_failed_column_load_waits_for_the_user_and_a_success_clears_its_error(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let id = env.connection.id.clone();
    for sql in ["CREATE TABLE gone (a INTEGER)", "CREATE VIEW broken AS SELECT a FROM gone", "DROP TABLE gone"] {
        env.runtime.block_on(env.bar.execute_query(&id, sql)).unwrap();
    }
    let (tree, cx) = open(&env, cx);
    connect(&tree, cx);
    tree.update(cx, |tree, cx| tree.toggle_table("main", "broken", cx));
    settle(cx, |cx| error(&tree, cx).is_some());
    let loading = |cx: &mut VisualTestContext| {
        cx.update(|_, cx| crate::schema::get(cx, &id).unwrap().columns_loading("main", "broken"))
    };
    for _ in 0..5 {
        cx.run_until_parked();
        assert!(!loading(cx), "asked again by its own failure");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }

    env.runtime.block_on(env.bar.execute_query(&id, "CREATE TABLE gone (a INTEGER)")).unwrap();
    tree.update(cx, |tree, cx| {
        tree.toggle_table("main", "broken", cx);
        tree.toggle_table("main", "broken", cx);
    });
    settle(cx, has(&tree, "c:main.broken.a"));
    assert_eq!(error(&tree, cx), None);
}

// SQLite lists main's tables for any schema, so a failed schema's retry succeeds.
#[gpui_kit::test]
fn a_failed_table_list_waits_for_a_toggle_and_a_success_clears_its_error(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let id = env.connection.id.clone();
    let (tree, cx) = open(&env, cx);
    connect(&tree, cx);
    tree.update(cx, |tree, _| tree.trees.entry(&id).open_schema("audit"));
    cx.update(|_, cx| crate::schema::add_failed_schema(&id, "audit", cx));
    let loading = cx.update(|_, cx| crate::schema::get(cx, &id).unwrap().tables_loading("audit"));
    assert!(!loading, "asked again by its own failure");
    assert!(error(&tree, cx).is_some());

    tree.update(cx, |tree, cx| {
        tree.toggle_schema("audit", cx);
        tree.toggle_schema("audit", cx);
    });
    settle(cx, |cx| cx.update(|_, cx| crate::schema::get(cx, &id).unwrap().tables("audit").is_some()));
    assert_eq!(error(&tree, cx), None);
}

// A save that reconnects, a disconnect or a database change forgets the schema, and the groups loaded before it go.
#[gpui_kit::test]
fn forgetting_the_schema_forgets_its_object_groups(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let id = env.connection.id.clone();
    env.runtime.block_on(env.bar.execute_query(&id, "CREATE INDEX things_name ON things(name)")).unwrap();
    let (tree, cx) = open(&env, cx);
    connect(&tree, cx);
    tree.update(cx, |tree, cx| tree.toggle_table("main", "things", cx));
    settle(cx, has(&tree, "c:main.things.id"));
    let key = group_key(&id, "main", "things", Group::Indexes);
    let group = GroupKey::table("main", "things", Group::Indexes);
    tree.update(cx, |tree, cx| tree.toggle_group(group.clone(), cx));
    let index = format!("o:{key}:things_name");
    settle(cx, has(&tree, &index));

    env.runtime.block_on(env.bar.execute_query(&id, "DROP INDEX things_name")).unwrap();
    cx.update(|_, cx| crate::schema::reload(&id, DriverType::Sqlite, cx));
    settle(cx, has(&tree, "c:main.things.id"));
    assert!(!ids(&tree, cx).contains(&index), "the dropped index isn't listed from before");
    assert!(cx.update(|_, cx| !tree.read(cx).trees.get(&id).unwrap().groups.contains_key(&group)));
}

// As after a rename, drop or new table: the old rows stay while the new list loads, so the tree keeps its place.
#[gpui_kit::test]
fn reloading_a_schemas_tables_keeps_its_rows_until_the_new_list_is_in(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let id = env.connection.id.clone();
    let (tree, cx) = open(&env, cx);
    connect(&tree, cx);
    tree.update(cx, |tree, cx| tree.toggle_table("main", "things", cx));
    settle(cx, has(&tree, "c:main.things.name"));
    env.runtime.block_on(env.bar.execute_query(&id, "CREATE TABLE later (id INTEGER)")).unwrap();

    tree.update(cx, |tree, cx| tree.refresh_schema("main", cx));
    settle(cx, |cx| {
        let rows = ids(&tree, cx);
        assert!(rows.contains(&"c:main.things.name".to_string()), "{rows:?}");
        rows.contains(&"t:main.later".to_string())
    });
    settle(cx, |cx| cx.update(|_, cx| !crate::schema::get(cx, &id).unwrap().columns_loading("main", "things")));
    assert!(ids(&tree, cx).contains(&"c:main.things.name".to_string()));
}

// Another saved SQLite file, connected and loaded without the tree, with its schema closed.
fn other_connection(env: &Env, dir: &tempfile::TempDir, cx: &mut TestAppContext) -> ConnectionConfig {
    let config = ConnectionConfig {
        name: "Other".into(),
        driver: DriverType::Sqlite,
        file_path: dir.path().join("other.db").display().to_string(),
        ..Default::default()
    };
    let other = env.runtime.block_on(env.bar.save_connection(config)).unwrap();
    env.runtime.block_on(env.bar.execute_query(&other.id, "CREATE TABLE extra (a INTEGER)")).unwrap();
    cx.update(|cx| crate::schema::ensure_loaded(&other.id, DriverType::Sqlite, cx));
    for _ in 0..1000 {
        cx.run_until_parked();
        if cx.update(|cx| crate::schema::get(cx, &other.id).is_some_and(|d| d.schemas().is_some() && !d.loading())) {
            return other;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    panic!("the other connection never loaded");
}

// The tree moved on to another connection before the first one's load and DDL fetch came back.
#[gpui_kit::test]
fn a_late_result_stays_with_its_own_connection(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let dir = tempfile::tempdir().unwrap();
    let other = other_connection(&env, &dir, cx);
    let (tree, cx) = open(&env, cx);
    let opened = Rc::new(RefCell::new(Vec::new()));
    let seen = opened.clone();
    cx.update(|_, cx| {
        cx.subscribe(&tree, move |_, event: &SchemaTreeEvent, _| {
            if let SchemaTreeEvent::OpenScript { connection, .. } = event {
                seen.borrow_mut().push(connection.id.clone());
            }
        })
        .detach()
    });
    let things =
        ObjectRef { schema: "main".into(), name: "things".into(), kind: ObjectKind::Table, ..Default::default() };
    let shown = other;
    tree.update_in(cx, |tree, window, cx| {
        tree.with_ddl(things, DdlUse::Open, window, cx);
        tree.set_connection(Some(shown), cx);
    });
    settle(cx, |_| !opened.borrow().is_empty());
    assert_eq!(*opened.borrow(), std::slice::from_ref(&env.connection.id), "on the table's connection");
    settle(cx, |cx| cx.update(|_, cx| !crate::schema::get(cx, &env.connection.id).unwrap().loading()));
    assert_eq!(ids(&tree, cx), ["s:main"], "the other connection's schema stays closed");
}

#[gpui_kit::test]
fn a_connect_failure_shows_only_on_its_own_connection(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tree, cx) = open(&env, cx);
    let missing = ConnectionConfig { id: "missing".into(), name: "Missing".into(), ..env.connection.clone() };
    tree.update(cx, |tree, cx| {
        tree.set_connection(Some(missing), cx);
        tree.connect(cx);
    });
    let shown = env.connection.clone();
    tree.update(cx, |tree, cx| tree.set_connection(Some(shown), cx));
    settle(cx, |cx| cx.update(|_, cx| tree.read(cx).connecting.is_none()));
    assert_eq!(error(&tree, cx), None);
}

fn cursor(tree: &Entity<SchemaTree>, cx: &mut VisualTestContext) -> Option<String> {
    cx.update(|_, cx| tree.read(cx).cursor.as_ref().map(|id| id.to_string()))
}

#[gpui_kit::test]
fn the_keyboard_walks_and_opens_the_tree(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tree, cx) = open(&env, cx);
    connect(&tree, cx);
    let inserted = inserts(&tree, cx);
    tree.update_in(cx, |tree, window, cx| tree.focus.focus(window, cx));
    cx.run_until_parked();

    cx.simulate_keystrokes("down down");
    assert_eq!(cursor(&tree, cx).as_deref(), Some("t:main.things"));
    cx.simulate_keystrokes("enter");
    settle(cx, has(&tree, "c:main.things.name"));
    cx.simulate_keystrokes("down down");
    assert_eq!(cursor(&tree, cx).as_deref(), Some("c:main.things.name"));
    cx.simulate_keystrokes("space");
    cx.run_until_parked();
    assert_eq!(*inserted.borrow(), ["name"]);

    cx.simulate_keystrokes("home");
    assert_eq!(cursor(&tree, cx).as_deref(), Some("s:main"));
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert_eq!(ids(&tree, cx), ["s:main"], "Enter closes the open schema");
    cx.simulate_keystrokes("end up");
    assert_eq!(cursor(&tree, cx).as_deref(), Some("s:main"), "one row left");
}

#[gpui_kit::test]
fn a_columns_tooltip_spells_out_what_its_row_leaves_out(cx: &mut TestAppContext) {
    let _env = Env::new(cx);
    let author = ColumnInfo {
        name: "author_id".into(),
        data_type: "uuid".into(),
        is_foreign: true,
        foreign_table: "users".into(),
        foreign_column: "id".into(),
        default_val: "gen_random_uuid()".into(),
        ..Default::default()
    };
    let id = ColumnInfo { name: "id".into(), is_primary: true, is_identity: true, ..Default::default() };
    let status = ColumnInfo {
        name: "status".into(),
        is_nullable: true,
        is_computed: true,
        enum_values: vec!["draft".into(), "live".into()],
        ..Default::default()
    };
    let many = ColumnInfo {
        name: "level".into(),
        is_nullable: true,
        enum_values: (1..=14).map(|n| format!("v{n}")).collect(),
        ..Default::default()
    };
    let plain = ColumnInfo { name: "note".into(), is_nullable: true, ..Default::default() };
    cx.update(|cx| {
        assert_eq!(column_details(&author, cx), ["→ users.id · not null · default gen_random_uuid()"]);
        assert_eq!(column_details(&id, cx), ["auto-generated"], "a key is never null, so that goes unsaid");
        assert_eq!(column_details(&status, cx), ["computed", "values: draft, live"]);
        assert_eq!(column_details(&many, cx), ["values: v1, v2, v3, v4, v5, v6, v7, v8, v9, v10, v11, v12, …"]);
        assert!(column_details(&plain, cx).is_empty());
    });
}

#[gpui_kit::test]
fn left_and_right_close_open_and_step_through_the_tree(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tree, cx) = open(&env, cx);
    connect(&tree, cx);
    tree.update_in(cx, |tree, window, cx| tree.focus.focus(window, cx));
    cx.run_until_parked();

    cx.simulate_keystrokes("down down");
    assert_eq!(cursor(&tree, cx).as_deref(), Some("t:main.things"));
    cx.simulate_keystrokes("right");
    settle(cx, has(&tree, "c:main.things.id"));
    assert_eq!(cursor(&tree, cx).as_deref(), Some("t:main.things"), "Right opens the table first");
    cx.simulate_keystrokes("right");
    assert_eq!(cursor(&tree, cx).as_deref(), Some("c:main.things.id"), "then steps onto its first column");
    cx.simulate_keystrokes("right");
    assert_eq!(cursor(&tree, cx).as_deref(), Some("c:main.things.id"), "a column has nothing to open");

    cx.simulate_keystrokes("left");
    assert_eq!(cursor(&tree, cx).as_deref(), Some("t:main.things"), "Left steps up to the parent");
    cx.simulate_keystrokes("left");
    cx.run_until_parked();
    assert!(!ids(&tree, cx).contains(&"c:main.things.id".to_string()), "then closes it");
    cx.simulate_keystrokes("left");
    assert_eq!(cursor(&tree, cx).as_deref(), Some("s:main"));
    cx.simulate_keystrokes("left");
    cx.run_until_parked();
    assert_eq!(ids(&tree, cx), ["s:main"], "and closes the schema");
}

// Other connections' rows stay open.
#[gpui_kit::test]
fn collapse_all_closes_the_tree_and_forgets_only_this_connections_rows(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    cx.update(|cx| state::set_setting(cx, super::SCHEMA_EXPANDED_KEY, "{\"other:main\":true}"));
    let (tree, cx) = open(&env, cx);
    connect(&tree, cx);
    tree.update(cx, |tree, cx| tree.toggle_table("main", "things", cx));
    settle(cx, has(&tree, "c:main.things.id"));

    pick_option(0, cx);
    assert_eq!(ids(&tree, cx), ["s:main"]);
    let schemas = cx.update(|_, cx| state::setting(cx, super::SCHEMA_EXPANDED_KEY));
    assert_eq!(schemas.as_deref(), Some("{\"other:main\":true}"));
    let tables = cx.update(|_, cx| state::setting(cx, super::TABLES_EXPANDED_KEY));
    assert_eq!(tables.as_deref(), Some("{}"));
}

// Without changing what's remembered as open.
#[gpui_kit::test]
fn left_steps_up_from_a_row_the_search_keeps_open(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let id = env.connection.id.clone();
    env.runtime.block_on(env.bar.execute_query(&id, "CREATE TABLE others (id INTEGER, label TEXT)")).unwrap();
    let (tree, cx) = open(&env, cx);
    connect(&tree, cx);
    tree.update(cx, |tree, cx| tree.set_needle("label".into(), cx));
    settle(cx, has(&tree, "c:main.others.label"));
    let remembered = |cx: &mut VisualTestContext| {
        cx.update(|_, cx| [super::SCHEMA_EXPANDED_KEY, super::TABLES_EXPANDED_KEY].map(|key| state::setting(cx, key)))
    };
    let before = remembered(cx);
    tree.update_in(cx, |tree, window, cx| tree.focus.focus(window, cx));
    cx.run_until_parked();

    cx.simulate_keystrokes("down down left");
    assert_eq!(cursor(&tree, cx).as_deref(), Some("s:main"));
    cx.simulate_keystrokes("left");
    cx.run_until_parked();
    assert_eq!(ids(&tree, cx), ["s:main", "t:main.others", "c:main.others.label"]);
    assert_eq!(remembered(cx), before);
}

#[gpui_kit::test]
fn collapse_all_closes_the_tables_a_closed_schema_hides(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tree, cx) = open(&env, cx);
    connect(&tree, cx);
    tree.update(cx, |tree, cx| tree.toggle_table("main", "things", cx));
    settle(cx, has(&tree, "c:main.things.id"));
    tree.update(cx, |tree, cx| tree.toggle_schema("main", cx));
    cx.run_until_parked();
    assert_eq!(ids(&tree, cx), ["s:main"]);

    pick_option(0, cx);
    tree.update(cx, |tree, cx| tree.toggle_schema("main", cx));
    settle(cx, has(&tree, "t:main.things"));
    assert!(!ids(&tree, cx).contains(&"c:main.things.id".to_string()), "the table stays closed");
}

#[gpui_kit::test]
fn a_click_selects_a_column_and_its_menu_inserts_the_name(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tree, cx) = open(&env, cx);
    connect(&tree, cx);
    tree.update(cx, |tree, cx| tree.toggle_table("main", "things", cx));
    settle(cx, has(&tree, "c:main.things.name"));
    let inserted = inserts(&tree, cx);
    let row = cx.debug_bounds("tree:c:main.things.name").expect("the column's row").center();

    cx.simulate_click(row, Modifiers::none());
    cx.run_until_parked();
    assert_eq!(cursor(&tree, cx).as_deref(), Some("c:main.things.name"));
    assert!(inserted.borrow().is_empty(), "{:?}", inserted.borrow());

    let (button, modifiers) = (MouseButton::Right, Modifiers::none());
    cx.simulate_event(MouseDownEvent { button, position: row, modifiers, click_count: 1, first_mouse: false });
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear(cx));
    cx.simulate_keystrokes("down enter");
    cx.run_until_parked();
    assert_eq!(*inserted.borrow(), ["name"]);
}

// A press that slips a few pixels starts a drag, and letting go on the row still opens it.
#[gpui_kit::test]
fn a_click_that_slips_a_little_still_opens_the_table(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tree, cx) = open(&env, cx);
    connect(&tree, cx);
    cx.update(|window, cx| window.draw(cx).clear(cx));
    let row = cx.debug_bounds("tree:t:main.things").expect("the table's row is drawn").center();
    let slipped = row + gpui_kit::point(gpui_kit::px(3.), gpui_kit::px(1.));
    cx.simulate_mouse_down(row, MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_move(slipped, MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_up(slipped, MouseButton::Left, Modifiers::default());
    settle(cx, has(&tree, "c:main.things.name"));
}

// Past 20 entries GPUI Kit caps a menu at half the window and squeezes its rows. Postgres's table menu has 21.
#[gpui_kit::test]
fn the_table_menu_shows_whole_past_twenty_entries(cx: &mut TestAppContext) {
    use gpui_kit::test::TestQueryExt as _;
    use gpui_kit::{Role, px};

    let env = Env::new(cx);
    let (tree, cx) = open(&env, cx);
    connect(&tree, cx);
    let postgres = ConnectionConfig { driver: DriverType::Postgres, ..env.connection.clone() };
    tree.update(cx, |tree, cx| tree.set_connection(Some(postgres), cx));
    cx.update(|window, cx| window.draw(cx).clear(cx));
    let row = cx.debug_bounds("tree:t:main.things").expect("the table's row is drawn").center();
    let (button, modifiers) = (MouseButton::Right, Modifiers::none());
    cx.simulate_event(MouseDownEvent { button, position: row, modifiers, click_count: 1, first_mouse: false });
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear(cx));
    let (tall, items) = cx.update(|window, _| (window.rem_size() * 1.625, window.find_all_by_role(Role::MenuItem)));
    assert!(items.len() > 15, "{} items", items.len());
    let heights: Vec<_> = items.iter().map(|item| item.bounds().size.height).collect();
    assert!(heights.iter().all(|height| *height >= tall - px(1.)), "rows of {tall:?}: {heights:?}");
}
