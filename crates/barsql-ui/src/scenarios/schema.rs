use barsql_core::{SchemaFilter, Value};
use gpui_kit::component::scroll::Scrollbar;
use gpui_kit::{App, Entity, Modifiers, TestAppContext, point, px};

use super::driver::{Driver, open, selector};
use crate::schema_tree::SchemaTree;

// Table menu positions, counted from Browse data at 0.
const SELECT_IN_NEW_TAB: usize = 2;
const COUNT_ROWS: usize = 4;
const BACKUP: usize = 6;
const COPY_DDL: usize = 7;
const OPEN_DDL: usize = 8;
const RENAME: usize = 12;
const TRUNCATE: usize = 13;
const DROP: usize = 14;
// Column menus start with Insert name and Copy name. Object menus start with Copy DDL, Open DDL and Copy name.
const COLUMN_INSERT: usize = 0;
const COLUMN_RENAME: usize = 2;
const COLUMN_DROP: usize = 3;
const OBJECT_DROP: usize = 3;
// Last in the schema options menu on SQLite, where Collapse all above it comes and goes.
const FILTER_SCHEMAS_FROM_END: usize = 0;

fn tree(app: &mut Driver) -> Entity<SchemaTree> {
    let sidebar = app.sidebar();
    app.cx.update(|_, cx| sidebar.read(cx).panels().0)
}

fn listed(app: &mut Driver) -> Vec<(String, String, String)> {
    let tree = tree(app);
    app.cx.update(|_, cx| tree.read(cx).listed())
}

fn ids(app: &mut Driver) -> Vec<String> {
    listed(app).into_iter().map(|(id, ..)| id).collect()
}

fn has(app: &mut Driver, id: &str) -> bool {
    ids(app).iter().any(|row| row == id)
}

fn open_row(app: &mut Driver, row: &str, id: &str) {
    app.click(selector(format!("tree:{row}")));
    let tree = tree(app);
    let id = id.to_string();
    app.settle(|cx| cx.update(|_, cx| tree.read(cx).listed().iter().any(|(row, ..)| *row == id)));
}

fn clipboard(app: &mut Driver) -> String {
    app.cx.read_from_clipboard().and_then(|item| item.text()).unwrap_or_default()
}

fn prepared<'a>(cx: &'a mut TestAppContext, seed: &str) -> Driver<'a> {
    let mut app = open(cx);
    app.seed(seed);
    app.connect();
    app.refresh_schema();
    app
}

#[gpui_kit::test]
fn the_schema_search_filters_tables_and_says_when_nothing_matches(cx: &mut TestAppContext) {
    let mut app = prepared(cx, "CREATE TABLE e2e_keep (id INTEGER); CREATE TABLE e2e_other (id INTEGER)");
    assert!(has(&mut app, "t:main.e2e_keep") && has(&mut app, "t:main.e2e_other"));
    app.click("schema-search");
    app.type_text("e2e_keep");
    assert!(has(&mut app, "t:main.e2e_keep") && !has(&mut app, "t:main.e2e_other"));
    app.keys("mod-a");
    app.type_text("zzz_definitely_no_such_table");
    let tree = tree(&mut app);
    assert!(app.cx.update(|_, cx| tree.read(cx).says_no_matches()), "No matches");
    app.keys("mod-a backspace");
    app.pause();
    assert!(has(&mut app, "t:main.e2e_keep") && has(&mut app, "t:main.e2e_other"));
}

fn generation(app: &mut Driver) -> u64 {
    let id = app.connection.id.clone();
    let generation = app.cx.update(|_, cx| crate::schema::get(cx, &id).map(|entry| entry.generation()));
    generation.expect("the schema is cached")
}

fn saved_filter(app: &mut Driver) -> SchemaFilter {
    let saved = app.env.bar.list_connections().into_iter().find(|c| c.id == app.connection.id);
    saved.expect("the connection is saved").schema_filter
}

fn toggle_schema_filter(app: &mut Driver, include: Option<&str>, exclude: Option<&str>) {
    app.menu_pick_from_end("schema-options", FILTER_SCHEMAS_FROM_END);
    app.click("schema-filter-enabled");
    for (selector, pattern) in [("schema-filter-include", include), ("schema-filter-exclude", exclude)] {
        if let Some(pattern) = pattern {
            app.click(selector);
            app.type_text(pattern);
        }
    }
}

fn save_schema_filter(app: &mut Driver) {
    app.click("schema-filter-save");
    app.settle_dialog_closed();
}

#[gpui_kit::test]
fn a_saved_schema_filter_hides_schemas_without_reloading_them(cx: &mut TestAppContext) {
    let mut app = prepared(cx, "CREATE TABLE e2e_kept (id INTEGER)");
    let loaded = generation(&mut app);
    toggle_schema_filter(&mut app, None, Some("^main$"));
    save_schema_filter(&mut app);
    listed_row(&mut app, "s:main", false);
    assert_eq!(generation(&mut app), loaded, "the tree keeps what it loaded");
    let tree = tree(&mut app);
    assert!(app.cx.update(|_, cx| tree.read(cx).says_all_filtered(cx)), "the empty tree says why");

    toggle_schema_filter(&mut app, None, None);
    save_schema_filter(&mut app);
    listed_row(&mut app, "t:main.e2e_kept", true);
    let filter = saved_filter(&mut app);
    assert_eq!((filter.enabled, filter.exclude.as_str()), (false, "^main$"), "switching it off keeps the pattern");
}

#[gpui_kit::test]
fn a_filter_switched_off_saves_with_a_broken_pattern(cx: &mut TestAppContext) {
    let mut app = prepared(cx, "CREATE TABLE e2e_kept (id INTEGER)");
    toggle_schema_filter(&mut app, Some("("), None);
    app.click("schema-filter-save");
    assert!(app.dialog_open() && saved_filter(&mut app) == SchemaFilter::default(), "it can't save switched on");
    app.click("schema-filter-enabled");
    save_schema_filter(&mut app);
    let filter = saved_filter(&mut app);
    assert_eq!((filter.enabled, filter.include.as_str()), (false, "("));
    listed_row(&mut app, "t:main.e2e_kept", true);
}

#[gpui_kit::test]
fn select_in_new_tab_opens_the_tables_rows(cx: &mut TestAppContext) {
    let mut app = prepared(
        cx,
        "CREATE TABLE e2e_sel (id INTEGER PRIMARY KEY, name VARCHAR(50)); INSERT INTO e2e_sel VALUES (1, 'Alice')",
    );
    app.context_menu("tree:t:main.e2e_sel", SELECT_IN_NEW_TAB);
    assert_eq!(app.titles().last().map(String::as_str), Some("e2e_sel"));
    app.dispatch(crate::actions::RunAll);
    app.wait_idle();
    assert_eq!(app.cell(0, 0).as_deref(), Some("1"));
}

fn toasted(app: &mut Driver, message: &str) {
    let message = message.to_string();
    app.settle(|cx| cx.update(|_, cx| crate::toast::messages(cx).iter().any(|(_, text)| *text == message)));
}

fn listed_row(app: &mut Driver, id: &str, shown: bool) {
    let tree = tree(app);
    let id = id.to_string();
    app.settle(|cx| cx.update(|_, cx| tree.read(cx).listed().iter().any(|(row, ..)| *row == id) == shown));
}

#[gpui_kit::test]
fn count_rows_says_how_many_without_a_tab(cx: &mut TestAppContext) {
    let mut app = prepared(
        cx,
        "CREATE TABLE e2e_cnt (id INTEGER PRIMARY KEY, name VARCHAR(50)); INSERT INTO e2e_cnt (name) VALUES ('Alice'), ('Bob')",
    );
    let tabs = app.titles().len();
    app.context_menu("tree:t:main.e2e_cnt", COUNT_ROWS);
    toasted(&mut app, "e2e_cnt has 2 rows");
    assert_eq!(app.titles().len(), tabs);
}

#[gpui_kit::test]
fn a_rename_shows_its_sql_as_the_name_is_typed(cx: &mut TestAppContext) {
    let mut app = prepared(cx, "CREATE TABLE e2e_old (id INTEGER PRIMARY KEY)");
    app.context_menu("tree:t:main.e2e_old", RENAME);
    app.type_text("e2e_new");
    let shown = app.cx.update(|_, cx| cx.global::<crate::modal::ShownSql>().0.clone());
    assert!(shown.contains("RENAME") && shown.contains("e2e_new"), "{shown}");
    assert!(app.shown("dialog-sql"));
}

// Rename opens with the name selected, so typing replaces it.
#[gpui_kit::test]
fn a_renamed_table_is_followed_by_the_tree_and_its_view(cx: &mut TestAppContext) {
    let mut app = prepared(cx, "CREATE TABLE e2e_old (id INTEGER PRIMARY KEY); INSERT INTO e2e_old VALUES (1)");
    app.context_menu("tree:t:main.e2e_old", 0);
    assert_eq!(app.titles().last().map(String::as_str), Some("e2e_old"));
    app.context_menu("tree:t:main.e2e_old", RENAME);
    assert!(app.dialog_open());
    app.type_text("e2e_new");
    app.keys("enter");
    app.settle_dialog_closed();
    listed_row(&mut app, "t:main.e2e_new", true);
    assert!(!has(&mut app, "t:main.e2e_old"));
    toasted(&mut app, r#"Renamed "e2e_old" to "e2e_new""#);
    assert_eq!(app.titles().last().map(String::as_str), Some("e2e_new"));
    assert_eq!(app.query("SELECT COUNT(*) FROM e2e_new"), [[Value::Int(1)]]);
}

// A statement wider than the dialog wraps, and its box grows to show all of it.
#[gpui_kit::test]
fn a_long_statement_wraps_in_the_change_dialog(cx: &mut TestAppContext) {
    let mut app = prepared(cx, "CREATE TABLE e2e_wrap (id INTEGER PRIMARY KEY)");
    app.context_menu("tree:t:main.e2e_wrap", RENAME);
    let short = app.bounds("dialog-sql").expect("the SQL shows").size.height;
    app.type_text(&"a_much_longer_name".repeat(6));
    let long = app.bounds("dialog-sql").expect("the SQL shows").size.height;
    assert!(long > short, "the box grew from {short:?} to {long:?}");
}

#[gpui_kit::test]
fn a_dropped_table_leaves_the_tree_and_closes_its_view(cx: &mut TestAppContext) {
    let mut app = prepared(cx, "CREATE TABLE e2e_gone (id INTEGER PRIMARY KEY)");
    app.context_menu("tree:t:main.e2e_gone", 0);
    let tabs = app.titles().len();
    app.context_menu("tree:t:main.e2e_gone", DROP);
    assert!(app.dialog_open());
    app.click("change-confirm");
    app.settle_dialog_closed();
    listed_row(&mut app, "t:main.e2e_gone", false);
    assert_eq!(app.titles().len(), tabs - 1);
    assert!(app.query("SELECT name FROM sqlite_master WHERE name = 'e2e_gone'").is_empty());
}

// Enter presses Drop, as in every dialog.
#[gpui_kit::test]
fn enter_drops_a_table(cx: &mut TestAppContext) {
    let mut app = prepared(cx, "CREATE TABLE e2e_enter (id INTEGER PRIMARY KEY)");
    app.context_menu("tree:t:main.e2e_enter", DROP);
    assert!(app.dialog_open());
    app.keys("enter");
    app.settle_dialog_closed();
    listed_row(&mut app, "t:main.e2e_enter", false);
    assert!(app.query("SELECT name FROM sqlite_master WHERE name = 'e2e_enter'").is_empty());
}

#[gpui_kit::test]
fn truncate_empties_the_table(cx: &mut TestAppContext) {
    let mut app =
        prepared(cx, "CREATE TABLE e2e_trunc (id INTEGER PRIMARY KEY); INSERT INTO e2e_trunc VALUES (1), (2)");
    app.context_menu("tree:t:main.e2e_trunc", TRUNCATE);
    app.click("change-confirm");
    app.settle_dialog_closed();
    toasted(&mut app, r#"Emptied "e2e_trunc""#);
    assert_eq!(app.query("SELECT COUNT(*) FROM e2e_trunc"), [[Value::Int(0)]]);
}

#[gpui_kit::test]
fn columns_rename_and_drop_from_their_menu(cx: &mut TestAppContext) {
    let mut app = prepared(cx, "CREATE TABLE e2e_cols (id INTEGER PRIMARY KEY, old_col TEXT, gone TEXT)");
    open_row(&mut app, "t:main.e2e_cols", "c:main.e2e_cols.old_col");
    app.context_menu("tree:c:main.e2e_cols.old_col", COLUMN_RENAME);
    app.type_text("new_col");
    app.keys("enter");
    app.settle_dialog_closed();
    listed_row(&mut app, "c:main.e2e_cols.new_col", true);
    app.context_menu("tree:c:main.e2e_cols.gone", COLUMN_DROP);
    app.click("change-confirm");
    app.settle_dialog_closed();
    // The columns load again after the drop, so none are listed for a moment.
    let tree = tree(&mut app);
    let columns = |cx: &App| -> Vec<String> {
        let ids = tree.read(cx).listed().into_iter().map(|(id, ..)| id);
        ids.filter_map(|id| id.strip_prefix("c:main.e2e_cols.").map(str::to_string)).collect()
    };
    app.settle(|cx| cx.update(|_, cx| columns(cx) == ["id", "new_col"]));
}

#[gpui_kit::test]
fn an_index_drops_from_its_menu(cx: &mut TestAppContext) {
    let mut app = prepared(
        cx,
        "CREATE TABLE e2e_ix (id INTEGER PRIMARY KEY, name TEXT); CREATE INDEX e2e_ix_name ON e2e_ix (name)",
    );
    open_row(&mut app, "t:main.e2e_ix", "c:main.e2e_ix.name");
    open_row(&mut app, "g:main:e2e_ix:indexes", "o:main:e2e_ix:indexes:e2e_ix_name");
    app.context_menu("tree:o:main:e2e_ix:indexes:e2e_ix_name", OBJECT_DROP);
    app.click("change-confirm");
    app.settle_dialog_closed();
    listed_row(&mut app, "o:main:e2e_ix:indexes:e2e_ix_name", false);
    assert!(app.query("SELECT name FROM sqlite_master WHERE type = 'index' AND name = 'e2e_ix_name'").is_empty());
}

#[gpui_kit::test]
fn a_failed_change_says_why_in_the_dialog(cx: &mut TestAppContext) {
    let mut app = prepared(cx, "CREATE TABLE e2e_taken (id INTEGER); CREATE TABLE e2e_other (id INTEGER)");
    app.context_menu("tree:t:main.e2e_taken", RENAME);
    app.type_text("e2e_other");
    app.keys("enter");
    app.settle(|cx| cx.debug_bounds("change-error").is_some());
    assert!(app.dialog_open());
    assert!(has(&mut app, "t:main.e2e_taken"));
}

#[gpui_kit::test]
fn a_table_backs_up_to_the_picked_file(cx: &mut TestAppContext) {
    let mut app =
        prepared(cx, "CREATE TABLE e2e_bak (id INTEGER PRIMARY KEY, v TEXT); INSERT INTO e2e_bak VALUES (1, 'a')");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("e2e_bak.sql");
    let stub = path.clone();
    app.cx.update(|_, cx| cx.set_global(crate::file_dialogs::Stub(Some(stub))));
    app.context_menu("tree:t:main.e2e_bak", BACKUP);
    assert!(app.dialog_open());
    app.click("backup-save");
    toasted(&mut app, "Backed up 1 row to e2e_bak.sql");
    app.settle_dialog_closed();
    let script = std::fs::read_to_string(&path).unwrap();
    assert!(script.contains("CREATE TABLE e2e_bak") && script.contains(r#"INSERT INTO "e2e_bak" ("id", "v") VALUES"#));
}

#[gpui_kit::test]
fn a_columns_menu_inserts_its_name_into_the_editor(cx: &mut TestAppContext) {
    let mut app = prepared(cx, "CREATE TABLE e2e_col (id INTEGER PRIMARY KEY, distinctive_col TEXT)");
    open_row(&mut app, "t:main.e2e_col", "c:main.e2e_col.distinctive_col");
    app.set_sql("");
    app.click("tree:c:main.e2e_col.distinctive_col");
    assert_eq!(app.sql(), "", "a click only selects it");
    app.context_menu("tree:c:main.e2e_col.distinctive_col", COLUMN_INSERT);
    assert!(app.sql().contains("distinctive_col"), "{}", app.sql());
}

#[gpui_kit::test]
fn a_created_table_shows_in_the_schema_browser_with_its_columns(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    app.run("CREATE TABLE e2e_schema (id INTEGER PRIMARY KEY, name VARCHAR(50));");
    app.refresh_schema();
    assert!(has(&mut app, "t:main.e2e_schema"));
    open_row(&mut app, "t:main.e2e_schema", "c:main.e2e_schema.name");
    assert!(has(&mut app, "c:main.e2e_schema.id"));
}

#[gpui_kit::test]
fn a_tables_indexes_constraints_and_triggers_are_listed(cx: &mut TestAppContext) {
    let mut app = prepared(
        cx,
        "CREATE TABLE ddl_parent (id INTEGER PRIMARY KEY);
         CREATE TABLE ddl_child (id INTEGER PRIMARY KEY, email TEXT NOT NULL UNIQUE, parent_id INTEGER REFERENCES ddl_parent(id));
         CREATE INDEX ddl_child_email_idx ON ddl_child (email)",
    );
    // Each load's rows push the groups below them down, so the next click waits for them.
    open_row(&mut app, "t:main.ddl_child", "c:main.ddl_child.parent_id");
    open_row(&mut app, "g:main:ddl_child:indexes", "o:main:ddl_child:indexes:ddl_child_email_idx");
    app.click("tree:g:main:ddl_child:constraints");
    let tree = tree(&mut app);
    app.settle(|cx| {
        cx.update(|_, cx| tree.read(cx).listed().iter().any(|(id, ..)| id.starts_with("o:main:ddl_child:constraints:")))
    });
    app.click("tree:g:main:ddl_child:triggers");
    app.pause();
    let rows = listed(&mut app);
    let constraints: Vec<&(String, String, String)> =
        rows.iter().filter(|(id, ..)| id.starts_with("o:main:ddl_child:constraints:")).collect();
    assert!(constraints.iter().any(|(_, _, extra)| extra.starts_with("pk ")), "{constraints:?}");
    assert!(
        constraints.iter().any(|(_, _, extra)| extra.starts_with("fk ") && extra.contains("ddl_parent")),
        "{constraints:?}"
    );
    assert!(!rows.iter().any(|(id, ..)| id.starts_with("o:main:ddl_child:triggers:")), "no triggers");
    assert!(rows.iter().any(|(id, label, _)| id == "g:main:ddl_child:triggers" && label == "triggers"));
}

#[gpui_kit::test]
fn a_view_is_marked_apart_from_a_table(cx: &mut TestAppContext) {
    let mut app = prepared(
        cx,
        "CREATE TABLE e2e_ddl_v (id INTEGER PRIMARY KEY, name VARCHAR(50)); CREATE VIEW e2e_ddl_v_view AS SELECT * FROM e2e_ddl_v",
    );
    let kinds: Vec<(String, String)> = listed(&mut app)
        .into_iter()
        .filter(|(id, ..)| id.starts_with("t:main.e2e_ddl_v"))
        .map(|(_, label, kind)| (label, kind.to_lowercase()))
        .collect();
    assert_eq!(kinds, [("e2e_ddl_v".to_string(), "table".to_string()), ("e2e_ddl_v_view".into(), "view".into())]);
}

#[gpui_kit::test]
fn copy_ddl_puts_the_create_table_on_the_clipboard(cx: &mut TestAppContext) {
    let mut app = prepared(cx, "CREATE TABLE e2e_ddl_copy (id INTEGER PRIMARY KEY, email VARCHAR(50) NOT NULL)");
    app.context_menu("tree:t:main.e2e_ddl_copy", COPY_DDL);
    app.settle(|cx| cx.read_from_clipboard().and_then(|item| item.text()).is_some_and(|text| text.contains("CREATE")));
    let ddl = clipboard(&mut app);
    for part in ["CREATE TABLE", "e2e_ddl_copy", "email", "NOT NULL", "PRIMARY KEY"] {
        assert!(ddl.contains(part), "{part} in {ddl}");
    }
}

#[gpui_kit::test]
fn open_ddl_puts_the_create_table_in_a_new_tab(cx: &mut TestAppContext) {
    let mut app = prepared(cx, "CREATE TABLE e2e_ddl_tab (id INTEGER PRIMARY KEY)");
    app.context_menu("tree:t:main.e2e_ddl_tab", OPEN_DDL);
    app.settle(|cx| cx.update(|_, cx| cx.windows().len() == 1));
    let workspace = app.workspace.clone();
    app.settle(|cx| cx.update(|_, cx| workspace.read(cx).titles(cx).len() == 2));
    assert_eq!(app.titles().last().map(String::as_str), Some("DDL: e2e_ddl_tab"));
    let sql = app.sql();
    assert!(sql.contains("CREATE TABLE") && sql.contains("e2e_ddl_tab"), "{sql}");
}

#[gpui_kit::test]
fn copy_ddl_on_an_index_copies_the_create_index(cx: &mut TestAppContext) {
    let mut app = prepared(
        cx,
        "CREATE TABLE e2e_ddl_idx (id INTEGER PRIMARY KEY, name VARCHAR(50)); CREATE INDEX e2e_ddl_idx_name_idx ON e2e_ddl_idx (name)",
    );
    open_row(&mut app, "t:main.e2e_ddl_idx", "c:main.e2e_ddl_idx.name");
    open_row(&mut app, "g:main:e2e_ddl_idx:indexes", "o:main:e2e_ddl_idx:indexes:e2e_ddl_idx_name_idx");
    app.context_menu("tree:o:main:e2e_ddl_idx:indexes:e2e_ddl_idx_name_idx", 0);
    app.settle(|cx| cx.read_from_clipboard().and_then(|item| item.text()).is_some_and(|text| text.contains("CREATE")));
    let ddl = clipboard(&mut app);
    assert!(ddl.contains("CREATE INDEX") && ddl.contains("e2e_ddl_idx_name_idx"), "{ddl}");
}

#[gpui_kit::test]
fn a_long_tree_scrolls_by_its_bar(cx: &mut TestAppContext) {
    let seed: Vec<String> = (0..60).map(|n| format!("CREATE TABLE e2e_long_{n:02} (id INTEGER)")).collect();
    let mut app = prepared(cx, &seed.join(";"));
    assert!(has(&mut app, "t:main.e2e_long_59"));
    app.scrolls_by_its_bar("schema-tree", "tree:s:main");
}

// The tree shows its bar while it's hovered, so a table's Browse button keeps clear of the bar's track.
#[gpui_kit::test]
fn a_long_trees_browse_buttons_keep_clear_of_its_bar(cx: &mut TestAppContext) {
    let seed: Vec<String> = (0..60).map(|n| format!("CREATE TABLE e2e_long_{n:02} (id INTEGER)")).collect();
    let mut app = prepared(cx, &seed.join(";"));
    app.overlay_scrollbars();
    app.hover("tree:t:main.e2e_long_00");
    let tree = app.bounds("schema-tree").expect("the tree is drawn");
    let browse = app.bounds("browse-main-e2e_long_00").expect("hovering shows Browse");
    assert!(tree.right() - browse.right() >= Scrollbar::width() - px(0.5), "{browse:?} is under the bar of {tree:?}");
    let tabs = app.titles().len();
    app.click_at(point(browse.right() - px(2.), browse.center().y), Modifiers::none());
    assert_eq!(app.titles().len(), tabs + 1, "a click at Browse's edge opens the table");
}

#[gpui_kit::test]
fn a_long_tree_shows_its_bar_on_hover(cx: &mut TestAppContext) {
    let seed: Vec<String> = (0..60).map(|n| format!("CREATE TABLE e2e_long_{n:02} (id INTEGER)")).collect();
    let mut app = prepared(cx, &seed.join(";"));
    app.overlay_scrollbars();
    app.shows_its_bar_on_hover("schema-tree", "tree:s:main");
}

fn er_diagram(cx: &mut TestAppContext) -> Driver<'_> {
    let mut app = prepared(
        cx,
        "CREATE TABLE e2e_users (id INTEGER PRIMARY KEY); \
         CREATE TABLE e2e_posts (id INTEGER PRIMARY KEY, user_id INTEGER REFERENCES e2e_users(id))",
    );
    app.context_menu("tree:s:main", 0);
    app.settle(|cx| {
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.debug_bounds("er-table-0").is_some()
    });
    app
}

// The schema menu's ER diagram opens in a tab and draws its tables. A click picks one and its open button opens it in
// a tab of its own, beside the diagram. Enter in the search steps through the matches.
#[gpui_kit::test]
fn the_er_diagram_shows_the_schema_and_opens_a_table(cx: &mut TestAppContext) {
    let mut app = er_diagram(cx);
    assert_eq!(app.titles().last().map(String::as_str), Some("ER diagram · main"));
    let (posts, users) = (app.bounds("er-table-0").unwrap(), app.bounds("er-table-1").unwrap());
    assert!(users.right() < posts.left(), "the referenced table stands left of the one referencing it");
    app.click("er-search");
    app.type_text("users");
    app.keys("enter");
    assert!(app.shown("er-diagram"), "Enter steps through the matches");
    app.click("er-table-0");
    assert!(app.shown("er-diagram"), "a click picks the table");
    app.click("er-open-0");
    assert_eq!(app.titles().last().map(String::as_str), Some("e2e_posts"));
    assert!(app.titles().iter().any(|title| title == "ER diagram · main"), "the diagram stays open");
}

#[gpui_kit::test]
fn a_double_click_in_the_er_diagram_opens_the_table(cx: &mut TestAppContext) {
    let mut app = er_diagram(cx);
    let users = app.bounds("er-table-1").unwrap().center();
    app.double_click_at(users);
    assert_eq!(app.titles().last().map(String::as_str), Some("e2e_users"));
    assert!(app.titles().iter().any(|title| title == "ER diagram · main"), "the diagram stays open");
}

#[gpui_kit::test]
fn the_er_toolbar_lines_up_with_the_sidebar_tabs(cx: &mut TestAppContext) {
    let mut app = er_diagram(cx);
    let toolbar = app.bounds("er-toolbar").expect("the toolbar");
    let tabs = app.bounds("sidebar-tabs").expect("the sidebar's tabs");
    assert_eq!((toolbar.origin.y, toolbar.size.height), (tabs.origin.y, tabs.size.height));
}

// Comparing with another database lists what differs, and its sync script opens in a tab of that database.
#[gpui_kit::test]
fn a_schema_compares_with_another_database_and_opens_the_sync_script(cx: &mut TestAppContext) {
    let mut app = prepared(cx, "CREATE TABLE e2e_cmp (id INTEGER PRIMARY KEY, name TEXT)");
    let path = std::path::Path::new(&app.connection.file_path).with_file_name("other.db");
    let config = barsql_core::ConnectionConfig {
        name: "Other".into(),
        driver: barsql_core::DriverType::Sqlite,
        file_path: path.display().to_string(),
        ..Default::default()
    };
    let other = app.env.runtime.block_on(app.env.bar.save_connection(config)).unwrap();
    for sql in ["CREATE TABLE e2e_cmp (id INTEGER PRIMARY KEY)", "CREATE TABLE e2e_extra (x TEXT)"] {
        app.env.runtime.block_on(app.env.bar.execute_query(&other.id, sql)).unwrap();
    }
    app.context_menu("tree:s:main", 1);
    assert!(app.dialog_open());
    app.menu_pick("diff-target-connection", 1);
    app.settle(|cx| {
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.debug_bounds("diff-compare").is_some()
    });
    // Else the compare polls for the target's tables on a timer the test clock doesn't advance.
    app.settle(|cx| cx.update(|_, cx| crate::schema::get(cx, &other.id).is_some_and(|e| e.tables("main").is_some())));
    app.click("diff-compare");
    app.settle(|cx| {
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.debug_bounds("diff-row-0").is_some()
    });
    app.click("diff-open-script");
    assert!(!app.dialog_open());
    let sql = app.sql();
    assert!(sql.contains(r#"ALTER TABLE "e2e_cmp" ADD COLUMN "name" TEXT;"#), "{sql}");
    assert!(sql.contains(r#"-- Only in the target: DROP TABLE "e2e_extra";"#), "{sql}");
    assert!(sql.contains(r#"CREATE TABLE "main"."things""#), "{sql}");
}
