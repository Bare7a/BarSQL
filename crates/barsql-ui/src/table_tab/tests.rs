use std::cell::RefCell;
use std::rc::Rc;

use barsql_app::{EditorTab, TableViewRef};
use barsql_core::Value;
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::Root;
use gpui_kit::{AppContext as _, Entity, Modifiers, TestAppContext, VisualTestContext, px, rems};

use super::{TableTab, TableTabEvent};
use crate::form::DIGIT_NUDGE;
use crate::grid::GridEvent;
use crate::query_tab::new_tab_id;
use crate::schema_tree::ROW_PADDING;
use crate::test_support::{Env, settle, type_slowly};
use crate::tokens::ICON_SM;

fn seed(env: &Env, sql: &str) {
    for statement in sql.split(';').map(str::trim).filter(|s| !s.is_empty()) {
        env.runtime.block_on(env.bar.execute_query(&env.connection.id, statement)).unwrap();
    }
}

fn query(env: &Env, sql: &str) -> Vec<Vec<Value>> {
    env.runtime.block_on(env.bar.execute_query(&env.connection.id, sql)).unwrap().rows
}

fn open<'a>(env: &Env, cx: &'a mut TestAppContext, table: &str) -> (Entity<TableTab>, &'a mut VisualTestContext) {
    let tab = EditorTab {
        id: new_tab_id(),
        connection_id: env.connection.id.clone(),
        title: table.into(),
        table_view: Some(TableViewRef { schema: "main".into(), table: table.into(), ..Default::default() }),
        ..Default::default()
    };
    let connection = env.connection.clone();
    let slot = Rc::new(RefCell::new(None));
    let out = slot.clone();
    let window = cx.add_window(move |window, cx| {
        let view = cx.new(|cx| TableTab::new(tab, connection, window, cx));
        *out.borrow_mut() = Some(view.clone());
        Root::new(view, window, cx)
    });
    let cx = VisualTestContext::from_window(window.into(), cx).into_mut();
    let view = slot.borrow_mut().take().unwrap();
    settle(cx, idle(&view));
    (view, cx)
}

fn idle(view: &Entity<TableTab>) -> impl FnMut(&mut VisualTestContext) -> bool + '_ {
    move |cx| cx.update(|_, cx| view.read(cx).loading.is_none())
}

fn rows(view: &Entity<TableTab>, cx: &mut VisualTestContext) -> usize {
    cx.update(|_, cx| view.read(cx).grid.read(cx).set().rows())
}

fn cell(view: &Entity<TableTab>, row: usize, column: usize, cx: &mut VisualTestContext) -> Option<String> {
    cx.update(|_, cx| view.read(cx).grid.read(cx).shown(row, column).display().map(str::to_string))
}

fn grid_event(view: &Entity<TableTab>, event: GridEvent, cx: &mut VisualTestContext) {
    let grid = cx.update(|_, cx| view.read(cx).grid.clone());
    grid.update(cx, |_, cx| cx.emit(event));
    cx.run_until_parked();
}

const PEOPLE: &str = "CREATE TABLE people (id INTEGER PRIMARY KEY, name TEXT, note TEXT);
    INSERT INTO people VALUES (1, 'ann', 'a'), (2, 'bob', NULL), (3, 'cy', 'c')";

const BOOKS: &str = "CREATE TABLE authors (id INTEGER PRIMARY KEY, name TEXT);
    CREATE TABLE books (id INTEGER PRIMARY KEY, author_id INTEGER REFERENCES authors(id), title TEXT);
    INSERT INTO authors VALUES (7, 'ann');
    INSERT INTO books VALUES (1, 7, 'x')";

// A page brings its table's keys ahead of its rows, and the first page shows once its rows are in, so the first frame
// that shows the grid has both.
#[gpui_kit::test]
fn a_tables_first_page_shows_with_its_rows_and_keys(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    seed(&env, BOOKS);
    let frames = Rc::new(RefCell::new(Vec::new()));
    let sink = frames.clone();
    cx.update(|cx| {
        cx.observe_new(move |_: &mut TableTab, _, cx| {
            let sink = sink.clone();
            cx.observe_self(move |tab, cx| {
                if tab.shown {
                    let grid = tab.grid.read(cx);
                    sink.borrow_mut().push((grid.key_icons(), grid.rows_shown()));
                }
            })
            .detach();
        })
        .detach()
    });
    let (_view, _cx) = open(&env, cx, "books");
    let keys = vec![Some(Lucide::KeyRound), Some(Lucide::Link), None];
    assert_eq!(frames.borrow().first(), Some(&(keys, 1)));
}

// While the first page loads, the body shows the progress line a query tab does. Another tab's transaction holds
// SQLite's one connection, so the page waits until it ends.
#[gpui_kit::test]
fn a_first_page_loads_under_the_progress_line(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    env.runtime.block_on(env.bar.begin_transaction(&env.connection.id, "holder")).unwrap();
    let table_view = TableViewRef { schema: "main".into(), table: "things".into(), ..Default::default() };
    let tab = EditorTab {
        id: new_tab_id(),
        connection_id: env.connection.id.clone(),
        table_view: Some(table_view),
        ..Default::default()
    };
    let connection = env.connection.clone();
    let (view, cx) = cx.add_window_view(|window, cx| TableTab::new(tab, connection, window, cx));
    cx.update(|window, cx| window.draw(cx).clear(cx));
    assert!(cx.debug_bounds("run-progress").is_some(), "before its rows");
    env.runtime.block_on(env.bar.rollback_transaction("holder")).unwrap();
    settle(cx, idle(&view));
    cx.update(|window, cx| window.draw(cx).clear(cx));
    assert!(cx.debug_bounds("run-progress").is_none());
    assert_eq!(rows(&view, cx), 100);
}

// Each page brings the catalog anew, so a foreign key added since the tab opened shows on a refresh.
#[gpui_kit::test]
fn a_refresh_shows_a_foreign_key_added_since(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    seed(&env, BOOKS);
    let (view, cx) = open(&env, cx, "books");
    seed(
        &env,
        "DROP TABLE books;
         CREATE TABLE books (id INTEGER PRIMARY KEY, author_id INTEGER REFERENCES authors(id), editor INTEGER REFERENCES authors(id));
         INSERT INTO books VALUES (1, 7, 7)",
    );
    grid_event(&view, GridEvent::Refresh, cx);
    settle(cx, idle(&view));
    let icons = cx.update(|_, cx| view.read(cx).grid.read(cx).key_icons());
    assert_eq!(icons, [Some(Lucide::KeyRound), Some(Lucide::Link), Some(Lucide::Link)]);
}

#[gpui_kit::test]
fn tables_load_a_page_then_more_on_request(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (view, cx) = open(&env, cx, "things");
    assert_eq!(rows(&view, cx), 100);
    assert!(cx.update(|_, cx| view.read(cx).has_more));
    assert!(!cx.update(|_, cx| view.read(cx).editable()), "no primary key, no edits");
    grid_event(&view, GridEvent::LoadMore, cx);
    settle(cx, idle(&view));
    assert_eq!(rows(&view, cx), 200);
    assert_eq!(cell(&view, 150, 0, cx).as_deref(), Some("151"));
}

fn label(view: &Entity<TableTab>, cx: &mut VisualTestContext) -> String {
    cx.update(|_, cx| view.read(cx).rows_label(cx).to_string())
}

// A table that loaded whole says how many rows it has. One with more pages offers to count them, filter and all,
// and a new filter forgets the count.
#[gpui_kit::test]
fn the_row_count_says_how_big_the_table_is(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (view, cx) = open(&env, cx, "things");
    assert_eq!(label(&view, cx), "100 rows loaded");
    cx.run_until_parked();
    let link = cx.debug_bounds("count-rows").expect("a table with more pages offers Count all");
    cx.simulate_click(link.center(), Modifiers::none());
    settle(cx, |cx| label(&view, cx) != "100 rows loaded");
    assert_eq!(label(&view, cx), "100 of 3,000 rows");
    cx.run_until_parked();
    assert!(cx.debug_bounds("count-rows").is_none(), "a counted table doesn't offer it again");

    view.update_in(cx, |view, window, cx| {
        view.filter.update(cx, |state, cx| state.set_value("id > 2960", window, cx));
        view.apply_filter(cx);
    });
    settle(cx, idle(&view));
    assert_eq!(label(&view, cx), "40 rows", "all of them are loaded");
    view.update_in(cx, |view, window, cx| {
        view.filter.update(cx, |state, cx| state.set_value("id > 2800", window, cx));
        view.apply_filter(cx);
    });
    settle(cx, idle(&view));
    assert_eq!(label(&view, cx), "100 rows loaded", "a new filter forgets the count");
    view.update(cx, |view, cx| view.count_total(cx));
    settle(cx, |cx| label(&view, cx) != "100 rows loaded");
    assert_eq!(label(&view, cx), "100 of 200 rows");
}

#[gpui_kit::test]
fn filters_and_sorts_reload_from_the_server(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (view, cx) = open(&env, cx, "things");
    view.update_in(cx, |view, window, cx| {
        view.filter.update(cx, |state, cx| state.set_value("id > 2990", window, cx));
        view.apply_filter(cx);
    });
    settle(cx, idle(&view));
    assert_eq!(rows(&view, cx), 10);
    grid_event(&view, GridEvent::SortRequested(0), cx);
    settle(cx, idle(&view));
    assert_eq!(cell(&view, 0, 0, cx).as_deref(), Some("2991"), "the first sort of a column is ascending");
    grid_event(&view, GridEvent::SortRequested(0), cx);
    settle(cx, idle(&view));
    assert_eq!(cell(&view, 0, 0, cx).as_deref(), Some("3000"));
    let stored = cx.update(|_, cx| view.read(cx).stored(cx).table_view.unwrap());
    assert_eq!(
        (stored.filter.as_str(), stored.order_by.as_str(), stored.order_dir.as_str()),
        ("id > 2990", "id", "DESC")
    );
}

#[gpui_kit::test]
fn staged_edits_show_then_apply_by_primary_key(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    seed(&env, PEOPLE);
    let (view, cx) = open(&env, cx, "people");
    assert!(cx.update(|_, cx| view.read(cx).editable()));
    grid_event(&view, GridEvent::EditCell { row: 0, column: 1, value: Some("anna".into()) }, cx);
    grid_event(&view, GridEvent::EditCell { row: 1, column: 2, value: Some("b".into()) }, cx);
    assert_eq!(cell(&view, 0, 1, cx).as_deref(), Some("anna"), "the grid shows the staged value");
    assert_eq!(cx.update(|_, cx| view.read(cx).staging.edit_count()), 2);
    assert_eq!(
        query(&env, "SELECT name FROM people WHERE id = 1")[0][0],
        Value::Text("ann".into()),
        "nothing applied yet"
    );
    grid_event(&view, GridEvent::Apply, cx);
    settle(cx, |cx| cx.update(|_, cx| !view.read(cx).applying && view.read(cx).loading.is_none()));
    assert_eq!(
        query(&env, "SELECT name, note FROM people WHERE id IN (1, 2) ORDER BY id"),
        [
            vec![Value::Text("anna".into()), Value::Text("a".into())],
            vec![Value::Text("bob".into()), Value::Text("b".into())],
        ]
    );
    assert!(!cx.update(|_, cx| view.read(cx).staging.has_pending()));
    assert_eq!(cell(&view, 0, 1, cx).as_deref(), Some("anna"), "reloaded from the database");
}

#[gpui_kit::test]
fn deletes_undo_redo_and_apply(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    seed(&env, PEOPLE);
    let (view, cx) = open(&env, cx, "people");
    grid_event(&view, GridEvent::ToggleDelete(2), cx);
    let deleted = |cx: &mut VisualTestContext| cx.update(|_, cx| view.read(cx).grid.read(cx).is_deleted(2));
    assert!(deleted(cx));
    grid_event(&view, GridEvent::Undo, cx);
    assert!(!deleted(cx));
    grid_event(&view, GridEvent::Redo, cx);
    assert!(deleted(cx));
    grid_event(&view, GridEvent::Apply, cx);
    settle(cx, |cx| cx.update(|_, cx| !view.read(cx).applying && view.read(cx).loading.is_none()));
    assert_eq!(query(&env, "SELECT count(*) FROM people")[0][0], Value::Int(2));
    assert_eq!(rows(&view, cx), 2);
}

fn applied(view: &Entity<TableTab>, cx: &mut VisualTestContext) {
    settle(cx, |cx| cx.update(|_, cx| !view.read(cx).applying && view.read(cx).loading.is_none()));
}

fn pending(view: &Entity<TableTab>, cx: &mut VisualTestContext) -> (usize, usize) {
    cx.update(|_, cx| view.read(cx).pending())
}

// A delete and an edit go in one transaction, so the edit's failure takes the delete back and both stay staged.
#[gpui_kit::test]
fn a_failed_apply_lands_nothing_and_keeps_what_was_staged(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    seed(
        &env,
        "CREATE TABLE tags (id INTEGER PRIMARY KEY, name TEXT UNIQUE); INSERT INTO tags VALUES (1, 'a'), (2, 'b'), (3, 'c')",
    );
    let (view, cx) = open(&env, cx, "tags");
    grid_event(&view, GridEvent::ToggleDelete(2), cx);
    grid_event(&view, GridEvent::EditCell { row: 0, column: 1, value: Some("b".into()) }, cx);
    grid_event(&view, GridEvent::Apply, cx);
    applied(&view, cx);
    assert_eq!(query(&env, "SELECT count(*) FROM tags")[0][0], Value::Int(3), "the delete was taken back");
    assert_eq!(pending(&view, cx), (1, 1));
    assert!(cx.update(|_, cx| view.read(cx).grid.read(cx).is_deleted(2)), "still marked");
}

// An apply's success clears what was staged, so nothing stages until it's back.
#[gpui_kit::test]
fn edits_wait_until_an_apply_is_back(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    seed(&env, PEOPLE);
    let (view, cx) = open(&env, cx, "people");
    grid_event(&view, GridEvent::EditCell { row: 0, column: 1, value: Some("anna".into()) }, cx);
    let grid = cx.update(|_, cx| view.read(cx).grid.clone());
    cx.update(|_, cx| {
        grid.update(cx, |_, cx| cx.emit(GridEvent::Apply));
        grid.update(cx, |_, cx| cx.emit(GridEvent::EditCell { row: 1, column: 1, value: Some("bobby".into()) }));
    });
    assert_eq!(pending(&view, cx), (1, 0), "the second edit was refused");
    assert!(!cx.update(|_, cx| view.read(cx).stageable()));
    applied(&view, cx);
    assert_eq!(
        query(&env, "SELECT name FROM people WHERE id IN (1, 2) ORDER BY id"),
        [vec![Value::Text("anna".into())], vec![Value::Text("bob".into())]]
    );
    grid_event(&view, GridEvent::EditCell { row: 1, column: 1, value: Some("bobby".into()) }, cx);
    assert_eq!(pending(&view, cx), (1, 0), "editable again");
}

// While a sorted page arrives the grid shows its rows, and an edit made then stages under the row it was made on.
#[gpui_kit::test]
fn an_edit_while_a_page_loads_stages_under_the_row_shown(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    seed(&env, PEOPLE);
    let (view, cx) = open(&env, cx, "people");
    let grid = cx.update(|_, cx| view.read(cx).grid.clone());
    let fired = Rc::new(std::cell::Cell::new(false));
    let (flag, target) = (fired.clone(), grid);
    cx.update(|_, cx| {
        cx.observe(&view, move |view, cx| {
            let tab = view.read(cx);
            let grid = tab.grid.read(cx);
            let first = (grid.set().rows() > 0).then(|| grid.shown(0, 0).display().map(str::to_string)).flatten();
            if tab.loading.is_some() && first.as_deref() == Some("3") && !flag.replace(true) {
                let edit = GridEvent::EditCell { row: 0, column: 1, value: Some("x".into()) };
                target.update(cx, |_, cx| cx.emit(edit));
            }
        })
        .detach()
    });
    grid_event(&view, GridEvent::SortRequested(0), cx);
    settle(cx, idle(&view));
    assert!(fired.get(), "the edit landed mid-load");
    let keys: Vec<String> = cx.update(|_, cx| view.read(cx).staging.pending.edits.keys().cloned().collect());
    assert_eq!(keys, ["{\"id\":3}"]);
    assert_eq!(cell(&view, 0, 1, cx).as_deref(), Some("x"));
}

// Edits are keyed by primary key, so a filter, a sort, a value filter or emptying the filter keeps them and their
// undo history.
#[gpui_kit::test]
fn staged_edits_outlast_filters_and_sorts(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    seed(&env, PEOPLE);
    let (view, cx) = open(&env, cx, "people");
    grid_event(&view, GridEvent::EditCell { row: 0, column: 1, value: Some("anna".into()) }, cx);
    view.update_in(cx, |view, window, cx| {
        view.filter.update(cx, |state, cx| state.set_value("id > 1", window, cx));
        view.apply_filter(cx);
    });
    settle(cx, idle(&view));
    assert_eq!((rows(&view, cx), pending(&view, cx)), (2, (1, 0)), "a filter");
    grid_event(&view, GridEvent::SortRequested(0), cx);
    settle(cx, idle(&view));
    assert_eq!(pending(&view, cx), (1, 0), "a sort");
    grid_event(&view, GridEvent::FilterBy { row: 0, column: 0 }, cx);
    settle(cx, idle(&view));
    assert_eq!((rows(&view, cx), pending(&view, cx)), (1, (1, 0)), "a value filter");
    view.update_in(cx, |view, window, cx| view.filter.update(cx, |state, cx| state.clean(window, cx)));
    settle(cx, idle(&view));
    assert_eq!((rows(&view, cx), pending(&view, cx)), (3, (1, 0)), "an emptied filter");
    assert_eq!(cell(&view, 2, 1, cx).as_deref(), Some("anna"), "shown on its row, last in descending order");
    grid_event(&view, GridEvent::Undo, cx);
    assert_eq!(pending(&view, cx), (0, 0));
}

// A rename keeps staged edits. Pointing the connection elsewhere drops them and reloads, and edits staged after
// that apply.
#[gpui_kit::test]
fn a_connection_pointed_elsewhere_drops_staged_edits_and_reloads(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    seed(&env, PEOPLE);
    let (view, cx) = open(&env, cx, "people");
    grid_event(&view, GridEvent::EditCell { row: 0, column: 1, value: Some("anna".into()) }, cx);
    let renamed = barsql_core::ConnectionConfig { name: "Renamed".into(), ..env.connection.clone() };
    view.update(cx, |view, cx| view.set_connection(renamed.clone(), cx));
    assert_eq!(pending(&view, cx), (1, 0), "a rename keeps them");
    assert!(cx.update(|_, cx| view.read(cx).loading.is_none()));
    let moved = barsql_core::ConnectionConfig { database: "elsewhere".into(), ..renamed };
    view.update(cx, |view, cx| view.set_connection(moved, cx));
    assert_eq!(pending(&view, cx), (0, 0));
    assert!(cx.update(|_, cx| view.read(cx).loading.is_some()), "the rows reload");
    settle(cx, idle(&view));
    grid_event(&view, GridEvent::EditCell { row: 1, column: 1, value: Some("bobby".into()) }, cx);
    grid_event(&view, GridEvent::Apply, cx);
    applied(&view, cx);
    assert_eq!(query(&env, "SELECT name FROM people WHERE id = 2")[0][0], Value::Text("bobby".into()));
}

// The viewer's save names a row by index, which a reload since it opened gives to another record.
#[gpui_kit::test]
fn a_viewer_save_after_a_reload_stages_nothing(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    seed(&env, PEOPLE);
    let (view, cx) = open(&env, cx, "people");
    let grid = cx.update(|_, cx| view.read(cx).grid.clone());
    let save = cx.update(|_, cx| super::viewer_save(&grid, 0, 1, cx));
    cx.update(|window, cx| save(Some("anna".into()), window, cx));
    cx.run_until_parked();
    assert_eq!(pending(&view, cx), (1, 0), "saved while the rows stand");
    let stale = cx.update(|_, cx| super::viewer_save(&grid, 1, 1, cx));
    grid_event(&view, GridEvent::SortRequested(0), cx);
    settle(cx, idle(&view));
    assert_eq!(cell(&view, 1, 0, cx).as_deref(), Some("2"));
    cx.update(|window, cx| stale(Some("x".into()), window, cx));
    cx.run_until_parked();
    assert_eq!(pending(&view, cx), (1, 0), "the row it opened on may be elsewhere now");
}

#[test]
fn a_filter_with_any_or_gets_parenthesised() {
    for filter in ["a = 1 OR b = 2", "a = 1\tor b = 2", "(a = 1)or(b = 2)", "a = 1 OR(b = 2)", "a = 1 || b = 2"] {
        assert!(super::has_or(filter), "{filter}");
    }
    for filter in ["a = 1 AND b = 2", "color = 'orange'", "x_or = 1", "order_id = 3"] {
        assert!(!super::has_or(filter), "{filter}");
    }
}

#[gpui_kit::test]
fn filter_by_value_keeps_an_or_without_spaces_together(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    seed(&env, PEOPLE);
    let (view, cx) = open(&env, cx, "people");
    view.update_in(cx, |view, window, cx| {
        view.filter.update(cx, |state, cx| state.set_value("id = 1 OR(id = 2)", window, cx));
        view.apply_filter(cx);
    });
    settle(cx, idle(&view));
    grid_event(&view, GridEvent::FilterBy { row: 1, column: 1 }, cx);
    settle(cx, idle(&view));
    let filter = cx.update(|_, cx| view.read(cx).applied_filter().to_string());
    assert!(filter.starts_with("(id = 1 OR(id = 2)) AND "), "{filter}");
    assert_eq!(rows(&view, cx), 1);
}

// Refresh reloads the first page, so the pages below it must still load while edits are staged on them.
#[gpui_kit::test]
fn edits_staged_below_the_first_page_show_again_after_a_refresh(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    seed(
        &env,
        "CREATE TABLE many (id INTEGER PRIMARY KEY, v TEXT);
         INSERT INTO many WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 250) SELECT i, 'x' FROM n",
    );
    let (view, cx) = open(&env, cx, "many");
    grid_event(&view, GridEvent::LoadMore, cx);
    settle(cx, idle(&view));
    grid_event(&view, GridEvent::EditCell { row: 150, column: 1, value: Some("y".into()) }, cx);
    grid_event(&view, GridEvent::Refresh, cx);
    settle(cx, idle(&view));
    assert_eq!(rows(&view, cx), 100);
    grid_event(&view, GridEvent::LoadMore, cx);
    settle(cx, idle(&view));
    assert_eq!(rows(&view, cx), 200, "more pages load with edits staged");
    assert_eq!(cell(&view, 150, 1, cx).as_deref(), Some("y"));
    assert_eq!(pending(&view, cx), (1, 0));
}

// A dropped count stops on the server too, and a count stopped on purpose isn't an error.
#[gpui_kit::test]
fn a_dropped_or_stopped_count_ends_quietly(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (view, cx) = open(&env, cx, "things");
    let key = format!("{}:count", cx.update(|_, cx| view.read(cx).id.clone()));
    env.runtime.block_on(env.bar.begin_transaction(&env.connection.id, "holder")).unwrap();
    // Dropped before it reached the runtime, it never starts; the holder would keep a started one waiting.
    let job = super::CountJob { bar: env.bar.clone(), key: key.clone(), stopped: Default::default() };
    let count = job.count(env.connection.id.clone(), "main".into(), "things".into(), String::new());
    drop(job);
    assert!(env.runtime.block_on(count).is_err_and(|error| error.cancelled));
    view.update(cx, |view, cx| view.count_total(cx));
    settle(cx, |_| env.bar.cancel_query(&key));
    env.runtime.block_on(env.bar.rollback_transaction("holder")).unwrap();
    settle(cx, |cx| cx.update(|_, cx| !matches!(view.read(cx).total, super::Total::Counting { .. })));
    assert!(cx.update(|_, cx| matches!(view.read(cx).total, super::Total::Unknown)));
    assert!(cx.update(|_, cx| crate::toast::messages(cx)).is_empty(), "no error for a stopped count");
}

#[gpui_kit::test]
fn pasted_cells_stage_as_one_step(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    seed(&env, PEOPLE);
    let (view, cx) = open(&env, cx, "people");
    let cells = vec![(0, 2, Some("x".into())), (1, 2, None), (2, 2, Some("z".into()))];
    grid_event(&view, GridEvent::PasteCells(cells), cx);
    assert_eq!([0, 1, 2].map(|row| cell(&view, row, 2, cx)), [Some("x".into()), None, Some("z".into())]);
    assert_eq!(cx.update(|_, cx| view.read(cx).staging.edit_count()), 2, "row 2's NULL was already NULL");
    grid_event(&view, GridEvent::Undo, cx);
    assert_eq!(cx.update(|_, cx| view.read(cx).staging.edit_count()), 0);
}

#[gpui_kit::test]
fn foreign_keys_open_the_referenced_row(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    seed(
        &env,
        "CREATE TABLE authors (id INTEGER PRIMARY KEY, name TEXT);
         CREATE TABLE books (id INTEGER PRIMARY KEY, author_id INTEGER REFERENCES authors(id), editor INTEGER REFERENCES authors);
         INSERT INTO authors VALUES (7, 'ann');
         INSERT INTO books VALUES (1, 7, 7)",
    );
    let (view, cx) = open(&env, cx, "books");
    settle(cx, |cx| cx.update(|_, cx| view.read(cx).foreign.len() == 2));
    let opened = Rc::new(RefCell::new(Vec::new()));
    let sink = opened.clone();
    cx.update(|_, cx| {
        cx.subscribe(&view, move |_, event: &TableTabEvent, _| {
            if let TableTabEvent::OpenTable { table, filter, .. } = event {
                sink.borrow_mut().push((table.clone(), filter.clone()));
            }
        })
        .detach()
    });
    grid_event(&view, GridEvent::OpenForeignKey { row: 0, column: 1 }, cx);
    grid_event(&view, GridEvent::OpenForeignKey { row: 0, column: 2 }, cx);
    settle(cx, |_| opened.borrow().len() == 2);
    assert_eq!(*opened.borrow(), [("authors".to_string(), "id = 7".to_string()), ("authors".into(), "id = 7".into())]);
}

// A key into another schema opens the table there, not the same-named one beside the tab's.
#[gpui_kit::test]
fn a_foreign_key_into_another_schema_opens_the_table_there(cx: &mut TestAppContext) {
    use barsql_core::ColumnInfo;

    let env = Env::new(cx);
    seed(&env, BOOKS);
    let (view, cx) = open(&env, cx, "books");
    let key = |name: &str, schema: &str| ColumnInfo {
        name: name.into(),
        is_foreign: true,
        foreign_schema: schema.into(),
        foreign_table: "authors".into(),
        foreign_column: "id".into(),
        ..Default::default()
    };
    let catalog = [ColumnInfo { name: "id".into(), is_primary: true, ..Default::default() }, key("author_id", "lib")];
    view.update(cx, |tab, _| tab.take_catalog(&catalog));
    let opened = Rc::new(RefCell::new(Vec::new()));
    let sink = opened.clone();
    cx.update(|_, cx| {
        cx.subscribe(&view, move |_, event: &TableTabEvent, _| {
            if let TableTabEvent::OpenTable { schema, table, .. } = event {
                sink.borrow_mut().push((schema.clone(), table.clone()));
            }
        })
        .detach()
    });
    grid_event(&view, GridEvent::OpenForeignKey { row: 0, column: 1 }, cx);
    view.update(cx, |tab, _| tab.take_catalog(&[key("author_id", "")]));
    grid_event(&view, GridEvent::OpenForeignKey { row: 0, column: 1 }, cx);
    settle(cx, |_| opened.borrow().len() == 2);
    assert_eq!(*opened.borrow(), [("lib".to_string(), "authors".to_string()), ("main".into(), "authors".into())]);
}

#[gpui_kit::test]
fn the_filter_completes_columns_then_where_keywords(cx: &mut TestAppContext) {
    use futures_util::FutureExt as _;
    use gpui_kit::component::Rope;
    use lsp_types::{CompletionContext, CompletionResponse, CompletionTextEdit, CompletionTriggerKind};

    let env = Env::new(cx);
    seed(&env, "CREATE TABLE odd (id INTEGER PRIMARY KEY, \"user name\" TEXT, note TEXT)");
    let (view, cx) = open(&env, cx, "odd");
    let provider = cx.update(|_, cx| view.read(cx).completion.read(cx).provider()).unwrap();
    let complete = |text: &str, cx: &mut VisualTestContext| {
        let trigger = CompletionContext { trigger_kind: CompletionTriggerKind::INVOKED, trigger_character: None };
        let task = cx.update(|window, cx| provider.completions(&Rope::from(text), text.len(), trigger, window, cx));
        let Ok(CompletionResponse::Array(items)) = task.now_or_never().unwrap() else { panic!("no items") };
        items
            .into_iter()
            .map(|item| match item.text_edit {
                Some(CompletionTextEdit::Edit(edit)) => (item.label, edit.new_text),
                _ => (item.label, String::new()),
            })
            .collect::<Vec<_>>()
    };
    let all = complete("", cx);
    assert_eq!(all[..3].iter().map(|(label, _)| label.as_str()).collect::<Vec<_>>(), ["id", "note", "user name"]);
    assert_eq!(all[2].1, "\"user name\"", "inserted as a quoted identifier");
    assert_eq!(all[3].0, "AND");
    let matches = complete("id > 1 AND no", cx);
    let labels: Vec<&str> = matches.iter().map(|(label, _)| label.as_str()).collect();
    assert_eq!(labels, ["note", "NOT", "NOT BETWEEN", "NOT IN", "NOT LIKE", "IS NOT NULL"], "SQLite's operators");
    let spread: Vec<String> = complete("nt", cx).into_iter().map(|(label, _)| label).collect();
    assert_eq!(spread, ["note"], "columns match spread out");
}

// A click on a SQLite boolean's checkbox stages its flip as 0 or 1, which applies to the row.
#[gpui_kit::test]
fn a_checkbox_flips_a_sqlite_boolean_in_the_table(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    seed(&env, "CREATE TABLE flags (id INTEGER PRIMARY KEY, active BOOLEAN); INSERT INTO flags VALUES (1, 1), (2, 0)");
    let (view, cx) = open(&env, cx, "flags");
    let grid = cx.update(|_, cx| view.read(cx).grid.clone());
    cx.update(|window, cx| window.draw(cx).clear(cx));
    let at = cx.update(|_, cx| grid.read(cx).check_point(0, 1));
    cx.simulate_click(at, Modifiers::none());
    assert_eq!(cell(&view, 0, 1, cx).as_deref(), Some("0"), "staged as the column holds it");
    grid_event(&view, GridEvent::Apply, cx);
    settle(cx, |cx| cx.update(|_, cx| !view.read(cx).applying && view.read(cx).loading.is_none()));
    assert_eq!(query(&env, "SELECT active FROM flags ORDER BY id"), [vec![Value::Int(0)], vec![Value::Int(0)]]);
}

// A CHECK that lists a column's values gives it a list to pick from, and the pick applies to the row.
#[gpui_kit::test]
fn a_column_that_lists_its_values_edits_with_a_picker(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    seed(
        &env,
        "CREATE TABLE reactions (id INTEGER PRIMARY KEY, kind TEXT CHECK (kind IN ('like', 'love'))); \
         INSERT INTO reactions VALUES (1, 'like')",
    );
    let (view, cx) = open(&env, cx, "reactions");
    let grid = cx.update(|_, cx| view.read(cx).grid.clone());
    settle(cx, |cx| cx.update(|_, cx| !view.read(cx).choices.is_empty()));
    cx.update(|window, cx| window.draw(cx).clear(cx));
    let at = cx.update(|_, cx| grid.read(cx).cell_point(0, 1));
    let (button, modifiers) = (gpui_kit::MouseButton::Left, Default::default());
    cx.simulate_event(gpui_kit::MouseDownEvent { button, position: at, modifiers, click_count: 2, first_mouse: false });
    cx.simulate_event(gpui_kit::MouseUpEvent { button, position: at, modifiers, click_count: 2 });
    let listed = cx.update(|_, cx| grid.read(cx).picker());
    assert_eq!(listed, Some((vec![Some("like".into()), Some("love".into()), None], 0)), "the column takes NULL too");
    cx.simulate_keystrokes("down enter");
    grid_event(&view, GridEvent::Apply, cx);
    settle(cx, |cx| cx.update(|_, cx| !view.read(cx).applying && view.read(cx).loading.is_none()));
    assert_eq!(query(&env, "SELECT kind FROM reactions"), [vec![Value::Text("love".into())]]);
}

// Checks that the editor keeps the focus the double-click gave it.
#[gpui_kit::test]
fn a_double_clicked_cell_takes_typing_and_enter_stages_it(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    seed(&env, PEOPLE);
    let (view, cx) = open(&env, cx, "people");
    let grid = cx.update(|_, cx| view.read(cx).grid.clone());
    cx.update(|window, cx| window.draw(cx).clear(cx));
    let at = cx.update(|_, cx| grid.read(cx).cell_point(0, 1));
    for click_count in [1, 2] {
        let (button, modifiers) = (gpui_kit::MouseButton::Left, Default::default());
        cx.simulate_event(gpui_kit::MouseDownEvent {
            button,
            position: at,
            modifiers,
            click_count,
            first_mouse: false,
        });
        cx.simulate_event(gpui_kit::MouseUpEvent { button, position: at, modifiers, click_count });
    }
    cx.update(|window, cx| window.draw(cx).clear(cx));
    cx.simulate_keystrokes(if cfg!(target_os = "macos") { "cmd-a" } else { "ctrl-a" });
    cx.simulate_input("anna");
    cx.update(|window, cx| window.draw(cx).clear(cx));
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert_eq!(cx.update(|_, cx| view.read(cx).staging.edit_count()), 1);
    assert_eq!(cell(&view, 0, 1, cx).as_deref(), Some("anna"));
}

#[gpui_kit::test]
fn the_filter_placeholder_follows_the_language(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    seed(&env, PEOPLE);
    let (view, cx) = open(&env, cx, "people");
    let placeholder = |cx: &mut VisualTestContext| {
        cx.update(|_, cx| view.read(cx).filter.read(cx).presentation().placeholder().to_string())
    };
    let english = placeholder(cx);
    cx.update(|_, cx| cx.set_global(crate::i18n::I18n::new("de")));
    cx.run_until_parked();
    let german = cx.update(|_, cx| crate::i18n::t(cx, "tableView.filterPlaceholder").to_string());
    assert_ne!(english, german);
    assert_eq!(placeholder(cx), german);
}

fn focus_filter(view: &Entity<TableTab>, cx: &mut VisualTestContext) {
    cx.update(|window, cx| gpui_kit::Focusable::focus_handle(view.read(cx).filter.read(cx), cx).focus(window, cx));
}

#[gpui_kit::test]
fn enter_applies_the_filter_unless_a_suggestion_was_picked(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    cx.update(|cx| crate::state::set_setting_bool(cx, crate::completion::ENTER_KEY, false));
    for line in ["name IS NULL", "id > 2990", "name = 'thing 2'"] {
        let (view, cx) = open(&env, cx, "things");
        focus_filter(&view, cx);
        type_slowly(cx, line);
        cx.simulate_keystrokes("enter");
        settle(cx, idle(&view));
        assert_eq!(cx.update(|_, cx| view.read(cx).applied_filter().to_string()), line);
    }
    let (view, cx) = open(&env, cx, "things");
    focus_filter(&view, cx);
    type_slowly(cx, "na");
    cx.simulate_keystrokes("tab");
    let state = cx.update(|_, cx| (view.read(cx).filter_text(cx), view.read(cx).applied_filter().to_string()));
    assert_eq!(state, ("name".to_string(), String::new()));
}

#[gpui_kit::test]
fn by_default_enter_in_the_filter_takes_a_suggestion_that_changes_it(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (view, cx) = open(&env, cx, "things");
    focus_filter(&view, cx);
    type_slowly(cx, "na");
    cx.simulate_keystrokes("enter");
    let state = cx.update(|_, cx| (view.read(cx).filter_text(cx), view.read(cx).applied_filter().to_string()));
    assert_eq!(state, ("name".to_string(), String::new()), "Enter took the suggestion, not the filter");

    let (view, cx) = open(&env, cx, "things");
    focus_filter(&view, cx);
    type_slowly(cx, "name IS NULL");
    cx.simulate_keystrokes("enter");
    settle(cx, idle(&view));
    assert_eq!(cx.update(|_, cx| view.read(cx).applied_filter().to_string()), "name IS NULL");
}

#[gpui_kit::test]
fn the_filter_suggests_nothing_until_a_name_starts(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    for line in ["id ", "id >", "id = 5 AND "] {
        let (view, cx) = open(&env, cx, "things");
        focus_filter(&view, cx);
        type_slowly(cx, line);
        let labels = cx.update(|_, cx| view.read(cx).completion.read(cx).labels(cx));
        assert!(labels.is_empty(), "after {line:?}: {labels:?}");
    }
}

fn filter_state(view: &Entity<TableTab>, cx: &mut VisualTestContext) -> (String, String) {
    cx.update(|_, cx| (view.read(cx).filter_text(cx), view.read(cx).applied_filter().to_string()))
}

#[gpui_kit::test]
fn shift_enter_applies_the_filter_too(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (view, cx) = open(&env, cx, "things");
    focus_filter(&view, cx);
    type_slowly(cx, "id > 2990");
    cx.simulate_keystrokes("shift-enter");
    settle(cx, idle(&view));
    assert_eq!(filter_state(&view, cx), ("id > 2990".to_string(), "id > 2990".to_string()));
}

#[gpui_kit::test]
fn pasted_lines_join_into_one(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (view, cx) = open(&env, cx, "things");
    focus_filter(&view, cx);
    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("id > 1\r\n  AND id < 5".into()));
    cx.simulate_keystrokes(if cfg!(target_os = "macos") { "cmd-v" } else { "ctrl-v" });
    assert_eq!(filter_state(&view, cx).0, "id > 1 AND id < 5");
}

#[gpui_kit::test]
fn the_clear_button_lifts_the_filter(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (view, cx) = open(&env, cx, "things");
    focus_filter(&view, cx);
    type_slowly(cx, "id > 2990");
    cx.simulate_keystrokes("enter");
    settle(cx, idle(&view));
    cx.update(|window, cx| window.draw(cx).clear(cx));
    let clear = cx.debug_bounds("table-filter-clear").expect("a filled filter offers to clear it");
    cx.simulate_click(clear.center(), Modifiers::none());
    settle(cx, idle(&view));
    assert_eq!(filter_state(&view, cx), (String::new(), String::new()));
}

#[gpui_kit::test]
fn a_newline_from_elsewhere_joins_the_line(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (view, cx) = open(&env, cx, "things");
    let filter = cx.update(|_, cx| view.read(cx).filter.clone());
    let line = "id > 1\n  AND id < 5";
    cx.update(|window, cx| filter.update(cx, |state, cx| state.insert(line, window, cx)));
    cx.run_until_parked();
    assert_eq!(filter_state(&view, cx).0, "id > 1 AND id < 5");
}

#[gpui_kit::test]
fn the_filter_text_stays_put_as_focus_comes_and_goes(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (view, cx) = open(&env, cx, "things");
    let filter = cx.update(|_, cx| view.read(cx).filter.clone());
    cx.update(|window, cx| filter.update(cx, |state, cx| state.set_value("id > 5", window, cx)));
    let first = |cx: &mut VisualTestContext| {
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.update(|_, cx| filter.read(cx).range_to_bounds(&(0..1)).expect("laid out").origin)
    };
    let resting = first(cx);
    let field = cx.debug_bounds("table-filter").expect("the filter");
    cx.simulate_click(field.center(), Modifiers::none());
    let focused = first(cx);
    let grid = cx.debug_bounds("grid").expect("the grid");
    cx.simulate_click(grid.center(), Modifiers::none());
    let left = first(cx);
    assert_eq!((focused, left), (resting, resting));
}

// The funnel sits as far in as a search field's icon, and the first letter follows it by an input's 6px. The clear
// button sits as far from the right as the capitals sit from the top. Layout lands on whole pixels, so half a pixel
// either way.
#[gpui_kit::test]
fn the_filter_text_follows_its_icon_and_the_clear_button_keeps_its_inset(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (view, cx) = open(&env, cx, "things");
    let filter = cx.update(|_, cx| view.read(cx).filter.clone());
    cx.update(|window, cx| filter.update(cx, |state, cx| state.set_value("id > 5", window, cx)));
    cx.update(|window, cx| window.draw(cx).clear(cx));
    let field = cx.debug_bounds("table-filter").expect("the filter");
    let clear = cx.debug_bounds("table-filter-clear").expect("the clear button");
    let text = cx.update(|_, cx| filter.read(cx).range_to_bounds(&(0..1)).expect("laid out"));
    let (left, right) = cx.update(|window, _| {
        let rem = window.rem_size();
        ((ROW_PADDING + ICON_SM).to_pixels(rem) + px(6.), rems(0.677).to_pixels(rem))
    });
    let border = px(1.);
    assert!((text.left() - field.left() - left).abs() < px(0.5), "text starts {:?} in", text.left() - field.left());
    assert!(
        (field.right() - border - clear.right() - right).abs() < px(0.5),
        "clear button {:?} in",
        field.right() - clear.right()
    );
}

// The row count's icon sits under the filter's, so its digits line up with the filter's text.
#[gpui_kit::test]
fn the_row_count_starts_where_the_filter_text_does(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (view, cx) = open(&env, cx, "things");
    let filter = cx.update(|_, cx| view.read(cx).filter.clone());
    cx.update(|window, cx| filter.update(cx, |state, cx| state.set_value("id > 5", window, cx)));
    cx.update(|window, cx| window.draw(cx).clear(cx));
    let count = cx.debug_bounds("results-meta").expect("the row count");
    let text = cx.update(|_, cx| filter.read(cx).range_to_bounds(&(0..1)).expect("laid out"));
    let nudge = cx.update(|window, _| DIGIT_NUDGE.to_pixels(window.rem_size()));
    let off = count.left() - text.left() - nudge;
    assert!(off.abs() < px(0.25), "the count starts {off:?} off");
}
