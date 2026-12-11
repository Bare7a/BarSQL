use std::path::PathBuf;
use std::time::Duration;

use barsql_app::{BuilderRef, DiagramRef, EditorSession, EditorTab, TablePlace, TableViewRef};
use barsql_core::{ConnectionConfig, DatabaseInfo, DriverType, HistoryEntry, SavedQuery};
use gpui_kit::component::{Root, WindowExt};
use gpui_kit::{
    AppContext as _, Entity, ExternalPaths, FileDropEvent, Modifiers, MouseButton, MouseDownEvent, MouseUpEvent,
    Pixels, TestAppContext, VisualTestContext, point, px, size,
};

use super::Workspace;
use crate::actions::{ToggleEnterAcceptsSuggestions, ToggleJsonPanel, ToggleSidebar};
use crate::connections_panel::DisconnectGuard;
use crate::dialogs::Alerted;
use crate::query_tab::{QueryTab, QueryTabEvent, TxnState};
use crate::saved_queries;
use crate::schema_actions::{Applied, Change, Options};
use crate::schema_tree::TableChange;
use crate::sidebar::SidebarEvent;
use crate::test_support::{Env, settle};
use crate::{toast, window_state};

fn tab(id: &str, connection_id: &str, sql: &str) -> EditorTab {
    EditorTab {
        id: id.into(),
        connection_id: connection_id.into(),
        title: id.into(),
        sql: sql.into(),
        ..Default::default()
    }
}

// Wrapped in Root like the app, so dialogs can open.
fn open(cx: &mut TestAppContext) -> (Entity<Workspace>, &mut VisualTestContext) {
    let mut workspace = None;
    let window = cx.add_window(|window, cx| {
        let view = cx.new(|cx| Workspace::new(window, cx));
        workspace = Some(view.clone());
        Root::new(view, window, cx)
    });
    (workspace.unwrap(), VisualTestContext::from_window(window.into(), cx).into_mut())
}

fn active(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> Entity<QueryTab> {
    cx.update(|_, cx| workspace.read(cx).active_query().cloned().unwrap())
}

fn modifier() -> &'static str {
    if cfg!(target_os = "macos") { "cmd" } else { "ctrl" }
}

fn end_of_text() -> &'static str {
    if cfg!(target_os = "macos") { "cmd-down" } else { "ctrl-end" }
}

// Session saves are written off the UI thread.
fn stored_session(env: &Env) -> EditorSession {
    let _ = env.bar.flush_editor_session();
    env.bar.editor_session()
}

fn ids(session: &EditorSession) -> Vec<&str> {
    session.tabs.iter().map(|t| t.id.as_str()).collect()
}

// The ER diagram is a tab: the session brings it back, and opening it again goes to that tab.
#[gpui_kit::test]
fn the_er_diagram_is_a_tab_that_the_session_keeps(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let id = env.connection.id.clone();
    let diagram = EditorTab {
        id: "er".into(),
        connection_id: id.clone(),
        title: "ER diagram · main".into(),
        diagram: Some(DiagramRef { schema: "main".into() }),
        ..Default::default()
    };
    let session = EditorSession { tabs: vec![tab("a", &id, "SELECT 1"), diagram], active_tab: "er".into() };
    env.bar.save_editor_session(session).unwrap();
    let (workspace, cx) = open(cx);
    cx.run_until_parked();
    assert!(cx.debug_bounds("er-diagram").is_some(), "the restored diagram is drawn");
    let connection = env.connection.clone();
    workspace.update_in(cx, |ws, window, cx| {
        ws.activate(0, window, cx);
        ws.open_diagram(connection, "main".into(), window, cx);
    });
    let (count, active) = cx.update(|_, cx| (workspace.read(cx).tabs.len(), workspace.read(cx).active));
    assert_eq!((count, active), (2, 1), "opening it again goes back to its tab");
    workspace.update(cx, |ws, cx| ws.save_session(cx));
    let saved = stored_session(&env);
    assert_eq!(saved.tabs[1].diagram.as_ref().map(|d| d.schema.as_str()), Some("main"));
}

// A restored diagram that isn't the active tab asks its server nothing until it's first shown.
#[gpui_kit::test]
fn a_restored_diagram_loads_when_first_activated(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let other = ConnectionConfig { id: String::new(), name: "Other".into(), ..env.connection.clone() };
    let other = env.runtime.block_on(env.bar.save_connection(other)).unwrap();
    let diagram =
        EditorTab { diagram: Some(DiagramRef { schema: "main".into() }), pinned: true, ..tab("er", &other.id, "") };
    let session =
        EditorSession { tabs: vec![diagram, tab("a", &env.connection.id, "SELECT 1")], active_tab: "a".into() };
    env.bar.save_editor_session(session).unwrap();
    let (workspace, cx) = open(cx);
    cx.run_until_parked();
    let asked = |cx: &mut VisualTestContext| cx.update(|_, cx| crate::schema::get(cx, &other.id).is_some());
    assert!(!asked(cx), "nothing loads for the hidden diagram");
    let kept = cx.update(|_, cx| workspace.read(cx).session(cx).tabs.remove(0));
    let kept = (kept.id, kept.connection_id, kept.diagram.map(|d| d.schema), kept.pinned);
    assert_eq!(kept, ("er".into(), other.id.clone(), Some("main".into()), true), "saved back unchanged");

    workspace.update_in(cx, |ws, window, cx| ws.activate(0, window, cx));
    cx.run_until_parked();
    assert!(asked(cx), "showing it loads it");
}

// Hidden restored table, SQL and builder tabs ask their servers nothing until first shown; an import reloading the
// table waits for that, and a foreign-key jump into it loads it with the jump's filter.
#[gpui_kit::test]
fn restored_table_and_query_tabs_load_when_first_shown(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let save = |name: &str| {
        let other = ConnectionConfig { id: String::new(), name: name.into(), ..env.connection.clone() };
        env.runtime.block_on(env.bar.save_connection(other)).unwrap()
    };
    let (tables, queries, builders) = (save("Tables"), save("Queries"), save("Builders"));
    let view = TableViewRef {
        schema: "main".into(),
        table: "things".into(),
        filter: "id > 2990".into(),
        hidden_columns: vec!["name".into()],
        ..Default::default()
    };
    let table =
        EditorTab { table_view: Some(view), color: tables.color.clone(), pinned: true, ..tab("t", &tables.id, "") };
    let query = EditorTab { color: queries.color.clone(), ..tab("q", &queries.id, "SELECT * FROM things") };
    let places = vec![TablePlace { table: "things".into(), x: 10, y: 20 }];
    let builder = EditorTab {
        builder: Some(BuilderRef { tables: places, sql_view: false }),
        color: builders.color.clone(),
        ..tab("b", &builders.id, "SELECT * FROM things")
    };
    let tabs = vec![table, tab("a", &env.connection.id, "SELECT 1"), query, builder];
    env.bar.save_editor_session(EditorSession { tabs: tabs.clone(), active_tab: "a".into() }).unwrap();
    let (workspace, cx) = open(cx);
    cx.run_until_parked();
    let asked = |id: &str, cx: &mut VisualTestContext| cx.update(|_, cx| crate::schema::get(cx, id).is_some());
    let view = |ix: usize, cx: &mut VisualTestContext| cx.update(|_, cx| workspace.read(cx).tabs[ix].view.clone());
    let super::TabView::Table(table) = view(0, cx) else { panic!("a table tab") };
    workspace.update(cx, |ws, cx| ws.rows_imported(&tables.id, "main", "things", cx));
    cx.run_until_parked();
    for id in [&tables.id, &queries.id, &builders.id] {
        assert!(!asked(id, cx), "nothing loads for a hidden tab");
    }
    assert!(cx.update(|_, cx| !table.read(cx).is_loading() && !table.read(cx).is_loaded()), "no page fetched");
    let saved = cx.update(|_, cx| workspace.read(cx).session(cx));
    assert_eq!((saved.tabs, saved.active_tab.as_str()), (tabs, "a"), "saved back unchanged");
    assert!(cx.update(|_, cx| workspace.read(cx).tabs[3].view.query().unwrap().read(cx).is_builder()));

    workspace.update_in(cx, |ws, window, cx| {
        ws.open_table(tables.clone(), "main".into(), "things".into(), Some("id = 5".into()), window, cx)
    });
    settle(cx, |cx| cx.update(|_, cx| table.read(cx).is_loaded()));
    let rows = cx.update(|_, cx| table.read(cx).grid().read(cx).set().rows());
    let hidden = cx.update(|_, cx| table.read(cx).stored(cx).table_view.unwrap().hidden_columns);
    assert_eq!((rows, hidden), (1, vec!["name".to_string()]), "loads once, with the jump's filter");
    assert!(asked(&tables.id, cx));

    workspace.update_in(cx, |ws, window, cx| ws.activate(2, window, cx));
    cx.run_until_parked();
    assert!(asked(&queries.id, cx), "showing a SQL tab loads its schema");
    workspace.update_in(cx, |ws, window, cx| ws.activate(3, window, cx));
    cx.run_until_parked();
    assert!(asked(&builders.id, cx));
    let builder = cx.update(|_, cx| workspace.read(cx).tabs[3].view.query().unwrap().read(cx).builder());
    assert!(builder.is_some(), "the builder is built once shown");
}

// A tab on another database of a connection comes back with the session, follows its connection's settings, stays on
// its database when the connection's own changes, and Edit connection opens the saved connection.
#[gpui_kit::test]
fn a_tab_on_another_database_follows_its_connection(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let server = ConnectionConfig {
        name: "Server".into(),
        driver: DriverType::Postgres,
        host: "127.0.0.1".into(),
        database: "forum".into(),
        username: "u".into(),
        show_all_databases: true,
        ..Default::default()
    };
    let server = env.runtime.block_on(env.bar.save_connection(server)).unwrap();
    let sales = format!("{}/sales", server.id);
    let tabs = vec![tab("a", &sales, "SELECT 1"), tab("b", &server.id, "SELECT 2")];
    env.bar.save_editor_session(EditorSession { tabs, active_tab: "a".into() }).unwrap();
    let (workspace, cx) = open(cx);
    cx.run_until_parked();
    let on = |cx: &mut VisualTestContext| -> Vec<(String, bool)> {
        cx.update(|_, cx| {
            let ws = workspace.read(cx);
            ws.tabs.iter().map(|t| (t.view.connection(cx).id.clone(), t.view.connection(cx).read_only)).collect()
        })
    };
    assert_eq!(on(cx), [(sales.clone(), false), (server.id.clone(), false)], "both tabs come back");
    let shown = cx.update(|_, cx| workspace.read(cx).sidebar().read(cx).selected().map(|c| c.id));
    assert_eq!(shown, Some(sales.clone()), "the tree shows the active tab's database");

    let form = workspace.update_in(cx, |ws, window, cx| {
        let connection = ws.active_tab().unwrap().connection(cx).clone();
        ws.sidebar().update(cx, |sidebar, cx| sidebar.edit_connection(Some(connection), window, cx))
    });
    assert_eq!(cx.update(|_, cx| form.read(cx).editing_id().to_string()), server.id, "Edit opens the saved connection");
    cx.update(|window, cx| window.close_dialog(cx));

    let read_only = ConnectionConfig { read_only: true, ..server.clone() };
    env.runtime.block_on(env.bar.save_connection(read_only.clone())).unwrap();
    workspace.update(cx, |ws, cx| ws.sidebar().update(cx, |sidebar, cx| sidebar.reload_connections(cx)));
    cx.run_until_parked();
    assert_eq!(on(cx), [(sales, true), (server.id.clone(), true)], "both take the connection's settings");

    let moved = ConnectionConfig { database: "sales".into(), ..read_only };
    env.runtime.block_on(env.bar.save_connection(moved)).unwrap();
    workspace.update(cx, |ws, cx| ws.sidebar().update(cx, |sidebar, cx| sidebar.reload_connections(cx)));
    cx.run_until_parked();
    let forum = format!("{}/forum", server.id);
    assert_eq!(on(cx), [(server.id, true), (forum, true)], "each tab stays on its database");
}

// After a rename the tab and the tree follow the database. After a drop the tab stays, and the tree goes back to the
// connection's own database.
#[gpui_kit::test]
fn tabs_follow_a_renamed_database_and_stay_on_a_dropped_one(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let server = ConnectionConfig {
        name: "Server".into(),
        driver: DriverType::Postgres,
        host: "127.0.0.1".into(),
        port: 9,
        database: "forum".into(),
        username: "u".into(),
        show_all_databases: true,
        ..Default::default()
    };
    let server = env.runtime.block_on(env.bar.save_connection(server)).unwrap();
    let sales = format!("{}/sales", server.id);
    let tabs = vec![tab("a", &sales, "SELECT 1"), tab("b", &server.id, "SELECT 2")];
    env.bar.save_editor_session(EditorSession { tabs, active_tab: "a".into() }).unwrap();
    let (workspace, cx) = open(cx);
    cx.run_until_parked();
    let on = |cx: &mut VisualTestContext| -> (Vec<String>, Option<String>) {
        cx.update(|_, cx| {
            let ws = workspace.read(cx);
            let tabs = ws.tabs.iter().map(|t| t.view.connection(cx).id.clone()).collect();
            (tabs, ws.sidebar().read(cx).selected().map(|c| c.id))
        })
    };
    let applied = |change: Change, new_name: &str| Applied {
        connection_id: server.id.clone(),
        driver: DriverType::Postgres,
        change,
        new_name: new_name.into(),
        options: Options::default(),
    };
    let archive = format!("{}/archive", server.id);
    let rename = applied(Change::RenameDatabase { database: "sales".into() }, "archive");
    workspace.update(cx, |ws, cx| ws.database_changed(&rename, cx));
    assert_eq!(on(cx), (vec![archive.clone(), server.id.clone()], Some(archive.clone())));
    let drop = applied(Change::DropDatabase { database: "archive".into() }, "");
    workspace.update(cx, |ws, cx| ws.database_changed(&drop, cx));
    assert_eq!(on(cx), (vec![archive, server.id.clone()], Some(server.id.clone())));
}

// A rename or drop closes the database's pool, so a tab in a transaction there holds it back, named by its title.
#[gpui_kit::test]
fn a_tab_in_a_transaction_holds_back_its_database(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let id = env.connection.id.clone();
    env.bar.save_editor_session(EditorSession { tabs: vec![tab("a", &id, "BEGIN;")], active_tab: "a".into() }).unwrap();
    let (workspace, cx) = open(cx);
    cx.run_until_parked();
    let busy = |cx: &mut VisualTestContext| cx.update(|_, cx| workspace.read(cx).busy_tab(&id, cx).map(String::from));
    assert_eq!(busy(cx), None);
    let tab = active(&workspace, cx);
    tab.update_in(cx, |tab, window, cx| tab.run_all(window, cx));
    settle(cx, |cx| cx.update(|_, cx| tab.read(cx).txn_state() == TxnState::Active));
    assert_eq!(busy(cx).as_deref(), Some("a"));
}

// Disconnecting would roll the transaction back, so the connections panel is told to ask, naming the tab.
#[gpui_kit::test]
fn a_tab_in_a_transaction_makes_disconnecting_ask(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let id = env.connection.id.clone();
    env.bar.save_editor_session(EditorSession { tabs: vec![tab("a", &id, "BEGIN;")], active_tab: "a".into() }).unwrap();
    let (workspace, cx) = open(cx);
    cx.run_until_parked();
    let ask = |cx: &mut VisualTestContext| {
        cx.update(|_, cx| {
            let guard = cx.global::<DisconnectGuard>().0.clone();
            guard(&id, cx).map(|confirm| (confirm.title.to_string(), confirm.detail.map(String::from)))
        })
    };
    assert_eq!(ask(cx), None);
    let tab = active(&workspace, cx);
    tab.update_in(cx, |tab, window, cx| tab.run_all(window, cx));
    settle(cx, |cx| cx.update(|_, cx| tab.read(cx).txn_state() == TxnState::Active));
    assert_eq!(ask(cx), Some(("Roll back and disconnect?".into(), Some("a".into()))));
}

// A teammate's newer version of a shared file isn't overwritten. The tab offers it instead.
#[gpui_kit::test]
fn saving_over_a_shared_file_changed_on_disk_keeps_the_newer_version(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let repo = tempfile::tempdir().unwrap();
    let file = repo.path().join("top.sql");
    std::fs::write(&file, "SELECT 1").unwrap();
    env.bar.add_shared_folder(repo.path(), &env.connection.id).unwrap();
    env.bar.rescan_shared_folders();
    let saved = env.bar.list_saved_queries("").into_iter().find(|query| query.name == "top").unwrap();
    let (workspace, cx) = open(cx);
    cx.update(|_, cx| saved_queries::refresh(cx));
    workspace.update_in(cx, |ws, window, cx| ws.open_saved(saved, window, cx));
    cx.simulate_keystrokes(end_of_text());
    cx.simulate_input(" + 1");
    std::fs::write(&file, "SELECT 1 -- a teammate's edit").unwrap();
    cx.simulate_keystrokes(&format!("{}-s", modifier()));
    cx.run_until_parked();
    let alerted = cx.update(|_, cx| cx.try_global::<Alerted>().map(|alert| alert.1.to_string()));
    assert!(alerted.is_some_and(|message| message.contains("so nothing was written")));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "SELECT 1 -- a teammate's edit");
    cx.update(|window, cx| window.close_all_dialogs(cx));
    settle(cx, |cx| cx.debug_bounds("disk-changed").is_some());
}

// A click on a database shows it in the tree without a tab; a double-click opens a query tab on it.
#[gpui_kit::test]
fn the_databases_list_browses_on_a_click_and_opens_on_a_double_click(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let server = ConnectionConfig {
        name: "Server".into(),
        driver: DriverType::Postgres,
        host: "127.0.0.1".into(),
        port: 9,
        database: "forum".into(),
        username: "u".into(),
        show_all_databases: true,
        ..Default::default()
    };
    let server = env.runtime.block_on(env.bar.save_connection(server)).unwrap();
    let (workspace, cx) = open(cx);
    cx.run_until_parked();
    let sidebar = cx.update(|_, cx| workspace.read(cx).sidebar());
    sidebar.update(cx, |sidebar, cx| sidebar.set_selected(&server.id, cx));
    let listed = ["forum", "sales"].map(|name| DatabaseInfo { name: name.into(), can_connect: true, system: false });
    let locked = DatabaseInfo { name: "payroll".into(), can_connect: false, system: false };
    let pane = cx.update(|_, cx| sidebar.read(cx).database_pane());
    pane.update(cx, |pane, cx| pane.show_list(listed.into_iter().chain([locked]).collect(), cx));
    let click = |selector: &'static str, click_count: usize, cx: &mut VisualTestContext| {
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let position = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is not drawn")).center();
        let (button, modifiers) = (MouseButton::Left, Modifiers::none());
        cx.simulate_event(MouseDownEvent { button, position, modifiers, click_count, first_mouse: false });
        cx.simulate_event(MouseUpEvent { button, position, modifiers, click_count });
        cx.run_until_parked();
    };
    let tabs = |cx: &mut VisualTestContext| {
        cx.update(|_, cx| workspace.read(cx).tabs.iter().map(|t| t.view.connection(cx).id.clone()).collect::<Vec<_>>())
    };
    let shown = |cx: &mut VisualTestContext| cx.update(|_, cx| sidebar.read(cx).selected().map(|c| c.id));
    let sales = format!("{}/sales", server.id);

    click("database:sales", 1, cx);
    assert_eq!(shown(cx), Some(sales.clone()), "the tree shows sales");
    assert!(tabs(cx).is_empty(), "browsing opens no tab");
    click("database:payroll", 1, cx);
    assert_eq!(shown(cx), Some(sales.clone()), "a database this login can't open stays shut");
    click("database:sales", 2, cx);
    assert_eq!(tabs(cx), [sales], "a double-click opens a query tab on it");
}

// With no tab open, the main area is the way in: with a connection there, that's a query tab on it.
#[gpui_kit::test]
fn the_welcome_screen_opens_a_query_tab(cx: &mut TestAppContext) {
    let _env = Env::new(cx);
    let (workspace, cx) = open(cx);
    cx.run_until_parked();
    assert_eq!(cx.update(|_, cx| workspace.read(cx).tabs.len()), 0);
    let button = cx.debug_bounds("welcome-new-query").expect("the welcome screen offers a new query");
    cx.simulate_click(button.center(), Modifiers::none());
    cx.run_until_parked();
    assert_eq!(cx.update(|_, cx| workspace.read(cx).tabs.len()), 1);
}

#[gpui_kit::test]
fn the_welcome_screen_lists_recent_connections_by_their_last_query(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let file = std::path::Path::new(&env.connection.file_path).with_file_name("second.db");
    let second = ConnectionConfig {
        name: "Second".into(),
        driver: DriverType::Sqlite,
        file_path: file.display().to_string(),
        ..Default::default()
    };
    let second = env.runtime.block_on(env.bar.save_connection(second)).unwrap();
    let entry = HistoryEntry {
        id: "h1".into(),
        connection_id: second.id.clone(),
        sql: "SELECT 1".into(),
        executed_at: "2026-11-20T09:00:00.000Z".into(),
        success: true,
        ..Default::default()
    };
    // The seed query ran on the first connection.
    env.bar.clear_query_history(&env.connection.id).unwrap();
    env.bar.restore_query_history_entry(entry).unwrap();
    let (workspace, cx) = open(cx);
    cx.run_until_parked();
    let row = cx.debug_bounds("welcome-connection-0").expect("the welcome screen lists the connections");
    cx.simulate_click(row.center(), Modifiers::none());
    cx.run_until_parked();
    let opened = cx.update(|_, cx| workspace.read(cx).active_query().map(|tab| tab.read(cx).connection.id.clone()));
    assert_eq!(opened, Some(second.id), "the one a query last ran on comes first, though it was saved second");
}

#[gpui_kit::test]
fn table_views_restore_and_orphaned_tabs_stay_in_the_session(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let id = env.connection.id.clone();
    let table_view = EditorTab {
        table_view: Some(TableViewRef { schema: "main".into(), table: "things".into(), ..Default::default() }),
        ..tab("view", &id, "")
    };
    let session = EditorSession {
        tabs: vec![tab("first", &id, "SELECT 1"), table_view, tab("orphan", "gone", "SELECT 2")],
        active_tab: "first".into(),
    };
    env.bar.save_editor_session(session).unwrap();
    let (workspace, cx) = open(cx);
    assert_eq!(cx.update(|_, cx| workspace.read(cx).tabs.len()), 2);
    assert!(cx.update(|_, cx| matches!(workspace.read(cx).tabs[1].view, super::TabView::Table(_))));

    let connection = env.connection.clone();
    workspace.update_in(cx, |ws, window, cx| ws.open_query_tab(connection, window, cx));
    let saved = stored_session(&env);
    let new_id = cx.update(|_, cx| workspace.read(cx).tabs[2].view.id(cx).to_string());
    assert_eq!(ids(&saved), ["first", "view", "orphan", new_id.as_str()]);
    assert_eq!(saved.active_tab, new_id);
    assert!(saved.tabs[1].table_view.is_some());
    assert_eq!(saved.tabs[3].color, env.connection.color);
}

// Deleting a connection closes its tabs, so the session drops them. Orphans from before stay.
#[gpui_kit::test]
fn deleting_a_connection_closes_its_tabs_and_drops_them_from_the_session(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let id = env.connection.id.clone();
    let other = ConnectionConfig { name: "Other".into(), ..env.connection.clone() };
    let other = env.runtime.block_on(env.bar.save_connection(ConnectionConfig { id: String::new(), ..other })).unwrap();
    let tabs = vec![tab("a", &id, ""), tab("b", &other.id, ""), tab("orphan", "gone", "")];
    env.bar.save_editor_session(EditorSession { tabs, active_tab: "a".into() }).unwrap();
    let (workspace, cx) = open(cx);
    cx.run_until_parked();
    env.runtime.block_on(env.bar.delete_connection(&other.id)).unwrap();
    workspace.update(cx, |ws, cx| ws.sidebar().update(cx, |sidebar, cx| sidebar.reload_connections(cx)));
    cx.run_until_parked();
    assert_eq!(cx.update(|_, cx| workspace.read(cx).titles(cx)), ["a"]);
    workspace.update(cx, |ws, cx| ws.save_session(cx));
    assert_eq!(ids(&stored_session(&env)), ["a", "orphan"]);
}

// A store file that couldn't be read is told once after the window opens.
#[gpui_kit::test]
fn an_unreadable_store_file_is_told_once(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let data = env.bar.data_dir().to_path_buf();
    std::fs::write(data.join("connections.json"), "{ not json").unwrap();
    let reopened = env.runtime.block_on(async { barsql_app::BarApp::open(&data, tokio::runtime::Handle::current()) });
    drop(reopened.unwrap());
    let (_workspace, cx) = open(cx);
    cx.run_until_parked();
    let shown = cx.update(|_, cx| cx.try_global::<Alerted>().map(|alerted| alerted.1.to_string()));
    assert!(shown.is_some_and(|message| message.contains("connections.json")), "the user is told");
    assert!(env.bar.set_aside_files().is_empty(), "and the notice is dismissed");
}

// The strip isn't laid out yet when the session comes back, and still scrolls to the active tab on its first frame.
#[gpui_kit::test]
fn a_restored_session_scrolls_to_its_active_tab(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let id = env.connection.id.clone();
    let tabs: Vec<EditorTab> =
        (0..40).map(|n| tab(&format!("a query with a long title {n}"), &id, "SELECT 1")).collect();
    let active_tab = tabs[39].id.clone();
    env.bar.save_editor_session(EditorSession { tabs, active_tab }).unwrap();
    let (workspace, cx) = open(cx);
    cx.update(|window, cx| window.draw(cx).clear(cx));
    assert!(cx.update(|_, cx| workspace.read(cx).tab_scroll.offset().x) < px(0.));
}

#[gpui_kit::test]
fn a_session_that_opens_on_a_table_view_fills_the_sidebar_tree(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let id = env.connection.id.clone();
    // Seeding left the connection open, and the app starts with none.
    env.runtime.block_on(env.bar.disconnect(&id));
    let table_view = EditorTab {
        table_view: Some(TableViewRef { schema: "main".into(), table: "things".into(), ..Default::default() }),
        ..tab("view", &id, "")
    };
    env.bar.save_editor_session(EditorSession { tabs: vec![table_view], active_tab: "view".into() }).unwrap();
    let (workspace, cx) = open(cx);
    let tree = cx.update(|_, cx| workspace.read(cx).sidebar().read(cx).panels().0);
    crate::test_support::settle(cx, |cx| {
        cx.update(|_, cx| tree.read(cx).listed().iter().any(|(row, _, _)| row == "s:main"))
    });
}

// A session with a query tab and a table tab on `things`, which is active, once the tree lists that table.
fn open_on_things<'a>(env: &Env, cx: &'a mut TestAppContext) -> (Entity<Workspace>, &'a mut VisualTestContext) {
    let id = env.connection.id.clone();
    let table_view = EditorTab {
        table_view: Some(TableViewRef { schema: "main".into(), table: "things".into(), ..Default::default() }),
        ..tab("view", &id, "")
    };
    let session = EditorSession { tabs: vec![tab("query", &id, "SELECT 1"), table_view], active_tab: "view".into() };
    env.bar.save_editor_session(session).unwrap();
    let (workspace, cx) = open(cx);
    wait_for_row(&workspace, "t:main.things", cx);
    (workspace, cx)
}

fn wait_for_row(workspace: &Entity<Workspace>, row: &str, cx: &mut VisualTestContext) {
    let tree = cx.update(|_, cx| workspace.read(cx).sidebar().read(cx).panels().0);
    settle(cx, |cx| cx.update(|_, cx| tree.read(cx).listed().iter().any(|(id, _, _)| id == row)));
}

// Whether the tree's row with this selector carries the active tab's mark.
fn marks(row: &'static str, cx: &mut VisualTestContext) -> bool {
    cx.update(|window, cx| window.draw(cx).clear(cx));
    let row = cx.debug_bounds(row).expect("the table's row is drawn");
    cx.debug_bounds("open-table").is_some_and(|mark| row.contains(&mark.center()))
}

// The tree marks the table the active tab shows, and no table while a query tab is active.
#[gpui_kit::test]
fn the_tree_marks_the_table_open_in_the_active_tab(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (workspace, cx) = open_on_things(&env, cx);
    assert!(marks("tree:t:main.things", cx), "the table tab's table is marked");
    workspace.update_in(cx, |ws, window, cx| ws.activate(0, window, cx));
    assert!(!marks("tree:t:main.things", cx), "a query tab marks no table");
}

// A renamed table keeps its tab, and the mark goes with it to the new name.
#[gpui_kit::test]
fn the_mark_follows_a_renamed_table(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let id = env.connection.id.clone();
    let (workspace, cx) = open_on_things(&env, cx);
    env.runtime.block_on(env.bar.execute_query(&id, "ALTER TABLE things RENAME TO stuff")).unwrap();
    let renamed = TableChange::Renamed("stuff".into());
    workspace.update_in(cx, |ws, window, cx| ws.table_changed(&id, "main", "things", &renamed, window, cx));
    cx.update(|_, cx| crate::schema::reload_tables(&id, "main", cx));
    wait_for_row(&workspace, "t:main.stuff", cx);
    assert!(marks("tree:t:main.stuff", cx));
}

// Staged cell edits live only in the tab, so closing it asks first, as a Structure draft does.
#[gpui_kit::test]
fn closing_a_table_tab_with_staged_edits_asks_to_discard(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let id = env.connection.id.clone();
    let seed = "CREATE TABLE people (id INTEGER PRIMARY KEY, name TEXT)";
    env.runtime.block_on(env.bar.execute_query(&id, seed)).unwrap();
    env.runtime.block_on(env.bar.execute_query(&id, "INSERT INTO people VALUES (1, 'ann')")).unwrap();
    let table_view = EditorTab {
        table_view: Some(TableViewRef { schema: "main".into(), table: "people".into(), ..Default::default() }),
        ..tab("view", &id, "")
    };
    let session = EditorSession { tabs: vec![tab("query", &id, "SELECT 1"), table_view], active_tab: "view".into() };
    env.bar.save_editor_session(session).unwrap();
    let (workspace, cx) = open(cx);
    let table = cx.update(|_, cx| match &workspace.read(cx).tabs[1].view {
        super::TabView::Table(tab) => tab.clone(),
        _ => panic!("a table tab"),
    });
    settle(cx, |cx| cx.update(|_, cx| table.read(cx).is_loaded()));
    let grid = cx.update(|_, cx| table.read(cx).grid());
    // Staged once the key columns are known.
    settle(cx, |cx| {
        let edit = crate::grid::GridEvent::EditCell { row: 0, column: 1, value: Some("anna".into()) };
        grid.update(cx, |_, cx| cx.emit(edit));
        cx.run_until_parked();
        cx.update(|_, cx| table.read(cx).has_pending())
    });

    workspace.update_in(cx, |ws, window, cx| ws.request_close(1, window, cx));
    cx.run_until_parked();
    assert!(dialog_open(cx), "staged edits ask first");
    assert_eq!(cx.update(|_, cx| workspace.read(cx).tabs.len()), 2);
    cx.update(|window, cx| window.draw(cx).clear(cx));
    let ok = cx.debug_bounds("confirm-ok").expect("a Discard button");
    cx.simulate_click(ok.center(), Modifiers::none());
    cx.run_until_parked();
    assert_eq!(cx.update(|_, cx| workspace.read(cx).tabs.len()), 1, "discarding closes it");
}

// Rows an import loaded into a table open in a tab show there, and edits staged in the tab stay.
#[gpui_kit::test]
fn an_import_into_an_open_table_reloads_its_tab(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let id = env.connection.id.clone();
    let seed = "CREATE TABLE people (id INTEGER PRIMARY KEY, name TEXT)";
    env.runtime.block_on(env.bar.execute_query(&id, seed)).unwrap();
    env.runtime.block_on(env.bar.execute_query(&id, "INSERT INTO people VALUES (1, 'ann')")).unwrap();
    let table_view = EditorTab {
        table_view: Some(TableViewRef { schema: "main".into(), table: "people".into(), ..Default::default() }),
        ..tab("view", &id, "")
    };
    let session = EditorSession { tabs: vec![tab("query", &id, "SELECT 1"), table_view], active_tab: "view".into() };
    env.bar.save_editor_session(session).unwrap();
    let (workspace, cx) = open(cx);
    let table = cx.update(|_, cx| match &workspace.read(cx).tabs[1].view {
        super::TabView::Table(tab) => tab.clone(),
        _ => panic!("a table tab"),
    });
    settle(cx, |cx| cx.update(|_, cx| table.read(cx).is_loaded()));
    let grid = cx.update(|_, cx| table.read(cx).grid());
    settle(cx, |cx| {
        let edit = crate::grid::GridEvent::EditCell { row: 0, column: 1, value: Some("anna".into()) };
        grid.update(cx, |_, cx| cx.emit(edit));
        cx.run_until_parked();
        cx.update(|_, cx| table.read(cx).has_pending())
    });
    env.runtime.block_on(env.bar.execute_query(&id, "INSERT INTO people VALUES (2, 'bob')")).unwrap();
    cx.update(|_, cx| {
        let hook = cx.global::<crate::import_dialog::TableImported>().0.clone();
        hook(&id, "main", "elsewhere", cx);
    });
    cx.run_until_parked();
    assert_eq!(cx.update(|_, cx| grid.read(cx).set().rows()), 1, "another table's import changes nothing");
    cx.update(|_, cx| {
        let hook = cx.global::<crate::import_dialog::TableImported>().0.clone();
        hook(&id, "main", "people", cx);
    });
    settle(cx, |cx| cx.update(|_, cx| grid.read(cx).set().rows() == 2));
    assert!(cx.update(|_, cx| table.read(cx).has_pending()), "the staged edit stays");
}

#[gpui_kit::test]
fn edits_are_saved_after_a_pause_and_closing_saves_at_once(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let id = env.connection.id.clone();
    let session =
        EditorSession { tabs: vec![tab("a", &id, "SELECT 1"), tab("b", &id, "SELECT 2")], active_tab: "b".into() };
    env.bar.save_editor_session(session).unwrap();
    let (workspace, cx) = open(cx);

    cx.simulate_keystrokes(end_of_text());
    cx.simulate_input(" + 1");
    cx.run_until_parked();
    assert_eq!(stored_session(&env).tabs[1].sql, "SELECT 2", "not before the debounce");
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert_eq!(stored_session(&env).tabs[1].sql, "SELECT 2 + 1");

    workspace.update_in(cx, |ws, window, cx| ws.close_tab(1, window, cx));
    let saved = stored_session(&env);
    assert_eq!((ids(&saved), saved.active_tab.as_str()), (vec!["a"], "a"));

    workspace.update_in(cx, |ws, window, cx| ws.reopen_closed_tab(window, cx));
    let saved = stored_session(&env);
    assert_eq!(ids(&saved), ["a", "b"]);
    assert_eq!(saved.tabs[1].sql, "SELECT 2 + 1");
}

#[gpui_kit::test]
fn steady_typing_still_saves_within_the_maximum_wait(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let session = EditorSession { tabs: vec![tab("a", &env.connection.id, "SELECT 1")], active_tab: "a".into() };
    env.bar.save_editor_session(session).unwrap();
    let (_workspace, cx) = open(cx);
    cx.simulate_keystrokes(end_of_text());
    for _ in 0..20 {
        cx.simulate_input(" ");
        cx.executor().advance_clock(Duration::from_millis(500));
        cx.run_until_parked();
    }
    assert_ne!(stored_session(&env).tabs[0].sql, "SELECT 1", "saved while the typing goes on");
}

#[gpui_kit::test]
fn saved_queries_open_linked_tabs_that_track_changes(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let query = SavedQuery {
        name: "Top things".into(),
        connection_id: env.connection.id.clone(),
        sql: "SELECT 1".into(),
        ..Default::default()
    };
    let saved = env.bar.save_saved_query(query).unwrap();
    let (workspace, cx) = open(cx);
    cx.update(|_, cx| saved_queries::refresh(cx));
    workspace.update_in(cx, |ws, window, cx| ws.open_saved(saved.clone(), window, cx));
    let tab = active(&workspace, cx);
    let (title, linked, dirty) = cx.update(|_, cx| {
        (tab.read(cx).title.to_string(), tab.read(cx).saved_query_id().to_string(), tab.read(cx).is_dirty(cx))
    });
    assert_eq!((title.as_str(), linked.as_str(), dirty), ("Top things", saved.id.as_str(), false));

    cx.simulate_keystrokes(end_of_text());
    cx.simulate_input(" + 1");
    assert!(cx.update(|_, cx| tab.read(cx).is_dirty(cx)));
    cx.run_until_parked();
    assert!(cx.debug_bounds("unsaved-tab-0").is_some(), "an unsaved tab shows a dot");
    cx.simulate_keystrokes(&format!("{}-s", modifier()));
    assert!(!cx.update(|_, cx| tab.read(cx).is_dirty(cx)));
    cx.run_until_parked();
    assert!(cx.debug_bounds("unsaved-tab-0").is_none(), "saving clears it");
    assert_eq!(env.bar.list_saved_queries("")[0].sql, "SELECT 1 + 1");
    assert_eq!(cx.update(|_, cx| saved_queries::list(cx)[0].sql.clone()), "SELECT 1 + 1");

    workspace.update_in(cx, |ws, window, cx| ws.open_saved(saved.clone(), window, cx));
    assert_eq!(cx.update(|_, cx| workspace.read(cx).tabs.len()), 1, "the linked tab is reused");

    cx.simulate_input(" -- more");
    workspace.update_in(cx, |ws, window, cx| ws.request_close(0, window, cx));
    assert!(cx.update(|window, cx| window.has_active_dialog(cx)), "unsaved changes ask first");
    assert_eq!(cx.update(|_, cx| workspace.read(cx).tabs.len()), 1);
}

#[gpui_kit::test]
fn history_sql_lands_in_the_plain_query_tab(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (workspace, cx) = open(cx);
    let connection = env.connection;
    workspace.update_in(cx, |ws, window, cx| ws.open_sql(connection.clone(), "SELECT 1".into(), window, cx));
    workspace.update_in(cx, |ws, window, cx| ws.open_sql(connection.clone(), "SELECT 2".into(), window, cx));
    let (count, title, sql) = cx.update(|_, cx| {
        let ws = workspace.read(cx);
        let tab = ws.active_query().unwrap().read(cx);
        (ws.tabs.len(), tab.title.to_string(), tab.sql(cx).to_string())
    });
    assert_eq!((count, title.as_str(), sql.as_str()), (1, "Query 1", "SELECT 2"));
    // Once edited, the tab keeps its text and the next entry gets a tab of its own.
    let tab = cx.update(|_, cx| workspace.read(cx).active_query().cloned().unwrap());
    tab.update_in(cx, |tab, window, cx| tab.set_sql("SELECT 2 -- mine".into(), window, cx));
    workspace.update_in(cx, |ws, window, cx| ws.open_sql(connection.clone(), "SELECT 3".into(), window, cx));
    let (count, kept) = cx.update(|_, cx| (workspace.read(cx).tabs.len(), tab.read(cx).sql(cx).to_string()));
    assert_eq!((count, kept.as_str()), (2, "SELECT 2 -- mine"));
}

fn shown(tab: &Entity<QueryTab>, cx: &mut VisualTestContext) -> (String, String, bool) {
    cx.update(|_, cx| {
        let tab = tab.read(cx);
        (tab.title.to_string(), tab.sql(cx).to_string(), tab.is_builder())
    })
}

// Mod+Shift+B copies a SQL tab's statement into a builder tab; Insert and Open in editor go to SQL tabs.
#[gpui_kit::test]
fn the_builder_opens_in_a_tab_of_its_own(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let id = env.connection.id.clone();
    let session = EditorSession { tabs: vec![tab("a", &id, "SELECT name FROM things")], active_tab: "a".into() };
    env.bar.save_editor_session(session).unwrap();
    let (workspace, cx) = open(cx);
    cx.run_until_parked();
    let sql_tab = active(&workspace, cx);
    let shortcut = format!("{}-shift-b", modifier());
    cx.update(|window, cx| sql_tab.update(cx, |tab, cx| tab.focus_editor(window, cx)));
    cx.simulate_keystrokes(&shortcut);
    cx.run_until_parked();
    let builder = active(&workspace, cx);
    assert_eq!(shown(&builder, cx), ("Builder 1 · Local".into(), "SELECT name FROM things".into(), true));
    assert_eq!(shown(&sql_tab, cx).1, "SELECT name FROM things", "the SQL tab keeps its statement");
    cx.simulate_keystrokes(&shortcut);
    cx.run_until_parked();
    let sql = cx.update(|_, cx| builder.read(cx).shows_sql());
    assert!(sql && active(&workspace, cx) == builder, "in a builder tab it shows the SQL");
    cx.simulate_keystrokes(&shortcut);
    cx.run_until_parked();
    assert!(!cx.update(|_, cx| builder.read(cx).shows_sql()), "and the canvas again");
    workspace.update_in(cx, |ws, window, cx| ws.insert_into_editor("things", window, cx));
    assert_eq!(active(&workspace, cx), sql_tab, "Insert goes to a SQL tab");
    builder.update(cx, |_, cx| cx.emit(QueryTabEvent::OpenSql("SELECT 2".into())));
    cx.run_until_parked();
    let opened = active(&workspace, cx);
    assert_eq!(shown(&opened, cx), ("Query 2 · Local".into(), "SELECT 2".into(), false), "numbered among SQL tabs");
    opened.update_in(cx, |tab, window, cx| tab.set_sql("SELECT 1 UNION SELECT 2".into(), window, cx));
    cx.update(|window, cx| opened.update(cx, |tab, cx| tab.focus_editor(window, cx)));
    let before = cx.update(|_, cx| workspace.read(cx).tabs.len());
    cx.simulate_keystrokes(&shortcut);
    cx.run_until_parked();
    assert_eq!(cx.update(|_, cx| workspace.read(cx).tabs.len()), before, "a UNION opens nothing");
    let toasts = cx.update(|_, cx| toast::messages(cx));
    assert!(toasts.iter().any(|(_, message)| message.contains("UNION")), "{toasts:?}");
}

#[gpui_kit::test]
fn a_table_from_the_tree_opens_a_builder_tab_on_it(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (workspace, cx) = open(cx);
    cx.run_until_parked();
    let sidebar = cx.update(|_, cx| workspace.read(cx).sidebar.clone());
    let event = SidebarEvent::OpenBuilder { connection: env.connection, schema: "main".into(), table: "things".into() };
    sidebar.update(cx, |_, cx| cx.emit(event));
    cx.run_until_parked();
    let builder = active(&workspace, cx);
    assert_eq!(shown(&builder, cx), ("Builder 1 · Local".into(), "SELECT *\nFROM things".into(), true));
}

#[gpui_kit::test]
fn panel_widths_come_back_no_narrower_than_their_least_and_drags_store_them(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    env.bar.set_setting("barsql-sidebar-w", "150").unwrap();
    env.bar.set_setting("barsql-json-w", "wide").unwrap();
    let (workspace, cx) = open(cx);
    let widths = cx.update(|_, cx| {
        let workspace = workspace.read(cx);
        (workspace.side.sidebar_width, workspace.side.json_width)
    });
    assert_eq!(widths, (px(200.), px(320.)));

    workspace.update(cx, |workspace, cx| {
        workspace.side.json_open = true;
        workspace.panels_resized(&[px(301.4), px(600.), px(250.6)], cx);
    });
    let settings = env.bar.settings();
    assert_eq!(settings.get("barsql-sidebar-w").map(String::as_str), Some("301"));
    assert_eq!(settings.get("barsql-json-w").map(String::as_str), Some("251"));
}

// The sidebar's and the JSON panel's widths, for those that are open, once the panels have settled.
fn panel_widths(cx: &mut VisualTestContext) -> (Option<Pixels>, Option<Pixels>) {
    // A resize or a toggle settles on the frame after.
    for _ in 0..2 {
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
    }
    let sidebar = cx.debug_bounds("sidebar").map(|bounds| bounds.size.width);
    let json = cx.debug_bounds("json-panel-header").map(|bounds| bounds.size.width);
    (sidebar, json)
}

// The side panels keep their widths while the window resizes. The editor between them takes the difference.
#[gpui_kit::test]
fn the_side_panels_keep_their_widths_when_the_window_resizes(cx: &mut TestAppContext) {
    let _env = Env::new(cx);
    let (workspace, cx) = open(cx);
    workspace.update_in(cx, |workspace, window, cx| workspace.toggle_json_panel(window, cx));
    cx.simulate_resize(size(px(1200.), px(800.)));
    let given = panel_widths(cx);
    assert_eq!(given.0, Some(px(280.)));
    assert!(given.1.is_some(), "the JSON panel is open");
    for width in [1800., 1000.] {
        cx.simulate_resize(size(px(width), px(800.)));
        assert_eq!(panel_widths(cx), given, "at {width}px");
    }
}

// Side panels grow while the editor keeps 400px; a width that doesn't fit waits for a wider window.
#[gpui_kit::test]
fn side_panels_grow_as_long_as_the_editor_keeps_its_room(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    env.bar.set_setting("barsql-sidebar-w", "1500").unwrap();
    env.bar.set_setting("barsql-json-w", "2000").unwrap();
    let (workspace, cx) = open(cx);
    cx.simulate_resize(size(px(1200.), px(800.)));
    assert_eq!(panel_widths(cx), (Some(px(800.)), None), "all but the editor's 400px");
    cx.simulate_resize(size(px(2400.), px(800.)));
    assert_eq!(panel_widths(cx), (Some(px(1500.)), None), "its own width once there's room");
    workspace.update_in(cx, |workspace, window, cx| workspace.toggle_json_panel(window, cx));
    // 500px, and its header is inside its 1px border.
    assert_eq!(panel_widths(cx), (Some(px(1500.)), Some(px(499.))), "the JSON panel takes what's left");
}

// A drag saves only the panel it moved, so the other keeps a width the window cut short.
#[gpui_kit::test]
fn a_drag_leaves_the_other_panels_saved_width_alone(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    env.bar.set_setting("barsql-json-w", "2000").unwrap();
    let (workspace, cx) = open(cx);
    workspace.update_in(cx, |workspace, window, cx| workspace.toggle_json_panel(window, cx));
    cx.simulate_resize(size(px(1600.), px(800.)));
    assert_eq!(panel_widths(cx).1, Some(px(919.)), "920px, all the editor leaves");
    workspace.update(cx, |workspace, cx| workspace.panels_resized(&[px(300.), px(400.), px(920.)], cx));
    let settings = env.bar.settings();
    let saved = |key: &str| settings.get(key).map(String::as_str);
    assert_eq!((saved("barsql-sidebar-w"), saved("barsql-json-w")), (Some("300"), Some("2000")));
}

// Without room for the editor beside both side panels, the JSON panel steps aside, and comes back at its own width.
#[gpui_kit::test]
fn the_json_panel_steps_aside_on_a_narrow_window(cx: &mut TestAppContext) {
    let _env = Env::new(cx);
    let (workspace, cx) = open(cx);
    workspace.update_in(cx, |workspace, window, cx| workspace.toggle_json_panel(window, cx));
    cx.simulate_resize(size(px(1200.), px(800.)));
    let given = panel_widths(cx);
    assert!(given.1.is_some(), "the JSON panel is open");
    cx.simulate_resize(size(px(800.), px(600.)));
    assert_eq!(panel_widths(cx), (given.0, None), "no room for it at 800px");
    cx.simulate_resize(size(px(1200.), px(800.)));
    assert_eq!(panel_widths(cx), given, "back at its own width");
}

// Closing the sidebar leaves the JSON panel as wide as it was, and opening it again, by its toggle or the connection
// switcher, brings back both widths.
#[gpui_kit::test]
fn the_json_panel_keeps_its_width_while_the_sidebar_closes_and_opens(cx: &mut TestAppContext) {
    let _env = Env::new(cx);
    let (workspace, cx) = open(cx);
    cx.simulate_resize(size(px(1400.), px(800.)));
    workspace.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(ToggleJsonPanel), cx));
    let (sidebar, json) = panel_widths(cx);
    assert_eq!(sidebar, Some(px(280.)));
    assert!(json.is_some(), "the JSON panel is open");

    workspace.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(ToggleSidebar), cx));
    assert_eq!(panel_widths(cx), (None, json), "with the sidebar closed");
    workspace.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(ToggleSidebar), cx));
    assert_eq!(panel_widths(cx), (sidebar, json), "with the sidebar open again");

    // The status bar's connection chip opens the sidebar on its switcher.
    workspace.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(ToggleSidebar), cx));
    assert_eq!(panel_widths(cx), (None, json), "with the sidebar closed again");
    workspace.update_in(cx, |workspace, window, cx| workspace.open_switcher(window, cx));
    assert_eq!(panel_widths(cx), (sidebar, json), "with the switcher opening the sidebar");
}

#[gpui_kit::test]
fn window_moves_and_resizes_are_saved_after_a_pause(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (workspace, cx) = open(cx);
    workspace.update_in(cx, |workspace, window, cx| workspace.track_window(None, window, cx));
    cx.simulate_resize(size(px(1000.), px(700.)));
    cx.run_until_parked();
    assert_eq!(env.bar.settings().get(window_state::KEY), None, "not before the pause");

    cx.executor().advance_clock(Duration::from_millis(500));
    cx.run_until_parked();
    let saved = env.bar.settings().get(window_state::KEY).and_then(|raw| window_state::parse(raw)).unwrap();
    assert_eq!((saved.mode, saved.width, saved.height), (window_state::WindowMode::Normal, 1000, 700));
}

#[gpui_kit::test]
fn closing_the_window_saves_what_waits_on_a_pause(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let session = EditorSession { tabs: vec![tab("a", &env.connection.id, "SELECT 1")], active_tab: "a".into() };
    env.bar.save_editor_session(session).unwrap();
    let (workspace, cx) = open(cx);
    workspace.update_in(cx, |workspace, window, cx| workspace.track_window(None, window, cx));
    cx.simulate_keystrokes(end_of_text());
    cx.simulate_input(" + 1");
    cx.simulate_resize(size(px(1000.), px(700.)));
    cx.run_until_parked();
    assert_eq!(stored_session(&env).tabs[0].sql, "SELECT 1", "not before the pause");

    cx.simulate_close();
    assert_eq!(stored_session(&env).tabs[0].sql, "SELECT 1 + 1");
    let saved = env.bar.settings().get(window_state::KEY).and_then(|raw| window_state::parse(raw)).unwrap();
    assert_eq!((saved.width, saved.height), (1000, 700));
}

// The deactivation that follows a close reaches the window state as a bounds change. On macOS closing quits instead.
#[cfg(not(target_os = "macos"))]
#[gpui_kit::test]
fn a_closed_window_keeps_the_state_it_closed_in(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (workspace, cx) = open(cx);
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    let maximised =
        window_state::WindowState { mode: window_state::WindowMode::Maximised, width: 1200, height: 800, x: 10, y: 20 };
    workspace.update_in(cx, |workspace, window, cx| workspace.track_window(Some(maximised.clone()), window, cx));
    assert!(cx.simulate_close());
    cx.deactivate_window();
    let saved = env.bar.settings().get(window_state::KEY).and_then(|raw| window_state::parse(raw));
    assert_eq!(saved, Some(maximised));
}

fn dialog_open(cx: &mut VisualTestContext) -> bool {
    cx.update(|window, cx| window.has_active_dialog(cx))
}

// Second launches and Finder opens both go through open_sqlite.
#[gpui_kit::test]
fn a_sqlite_file_from_the_os_opens_a_filled_in_connection(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (_workspace, cx) = open(cx);
    cx.run_until_parked();
    assert!(!dialog_open(cx));
    env.bar.open_sqlite("/tmp/notes.sqlite");
    crate::test_support::settle(cx, dialog_open);
}

#[gpui_kit::test]
fn dropping_files_opens_the_first_sqlite_one(cx: &mut TestAppContext) {
    let _env = Env::new(cx);
    let (_workspace, cx) = open(cx);
    cx.run_until_parked();
    let drop = |cx: &mut VisualTestContext, paths: &[&str]| {
        let position = point(px(400.), px(300.));
        let paths = ExternalPaths(paths.iter().map(PathBuf::from).collect());
        cx.simulate_event(FileDropEvent::Entered { position, paths });
        cx.simulate_event(FileDropEvent::Pending { position });
        cx.simulate_event(FileDropEvent::Submit { position });
        cx.run_until_parked();
    };
    drop(cx, &["/tmp/readme.txt"]);
    assert!(!dialog_open(cx), "no SQLite file, no dialog");
    drop(cx, &["/tmp/readme.txt", "/tmp/shop.db"]);
    assert!(dialog_open(cx));
}

fn checked(menus: &[gpui_kit::OwnedMenu], name: &str) -> Option<bool> {
    menus.iter().find_map(|menu| {
        menu.items.iter().find_map(|item| match item {
            gpui_kit::OwnedMenuItem::Action { name: item_name, checked, .. } if item_name == name => Some(*checked),
            gpui_kit::OwnedMenuItem::Submenu(submenu) => checked(std::slice::from_ref(submenu), name),
            _ => None,
        })
    })
}

#[gpui_kit::test]
fn the_menus_tick_what_is_on(cx: &mut TestAppContext) {
    let _env = Env::new(cx);
    let (workspace, cx) = open(cx);
    let menus = |cx: &mut VisualTestContext| cx.update(|_, cx| cx.get_menus().unwrap_or_default());
    let current = menus(cx);
    assert_eq!(checked(&current, "Match system"), Some(true));
    assert_eq!(checked(&current, "English"), Some(true));
    assert_eq!(checked(&current, "Sidebar"), Some(true));
    assert_eq!(checked(&current, "JSON viewer"), Some(false));

    // Windows and Linux draw these in the title bar from GPUI Kit's copy.
    let drawn = |cx: &mut VisualTestContext| {
        cx.update(|_, cx| gpui_kit::component::GlobalState::global(cx).app_menus().to_vec())
    };
    let names: Vec<String> = drawn(cx).iter().map(|menu| menu.name.to_string()).collect();
    for name in ["File", "Edit", "View", "Help"] {
        assert!(names.iter().any(|menu| menu == name), "{name} in {names:?}");
    }

    workspace.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(crate::actions::ToggleSidebar), cx));
    cx.run_until_parked();
    assert_eq!(checked(&menus(cx), "Sidebar"), Some(false));
    assert_eq!(checked(&drawn(cx), "Sidebar"), Some(false));
    if cfg!(target_os = "macos") {
        assert!(menus(cx).iter().any(|menu| menu.name.as_ref() == "Window"), "AppKit's Window menu");
    }
}

#[gpui_kit::test]
fn tabs_drag_into_a_new_order(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let id = env.connection.id.clone();
    let session = EditorSession {
        tabs: vec![tab("a", &id, "SELECT 1"), tab("b", &id, "SELECT 2"), tab("c", &id, "SELECT 3")],
        active_tab: "b".into(),
    };
    env.bar.save_editor_session(session).unwrap();
    let (_workspace, cx) = open(cx);
    cx.run_until_parked();
    let drag = |cx: &mut VisualTestContext, from: &'static str, to: &'static str| {
        let (start, end) = (cx.debug_bounds(from).unwrap().center(), cx.debug_bounds(to).unwrap().center());
        cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_move(start + point(px(8.), px(0.)), MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_move(end, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::default());
        cx.run_until_parked();
    };
    drag(cx, "editor-tab-0", "editor-tab-2");
    let saved = stored_session(&env);
    assert_eq!((ids(&saved), saved.active_tab.as_str()), (vec!["b", "c", "a"], "b"));
    drag(cx, "editor-tab-2", "editor-tab-0");
    assert_eq!(ids(&stored_session(&env)), ["a", "b", "c"]);
}

#[gpui_kit::test]
fn a_closed_table_view_reopens_with_its_filter_and_sort(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (workspace, cx) = open(cx);
    let connection = env.connection;
    workspace.update_in(cx, |ws, window, cx| {
        ws.open_table(connection, "main".into(), "things".into(), Some("id > 2990".into()), window, cx)
    });
    let table = cx.update(|_, cx| match &workspace.read(cx).tabs.last().unwrap().view {
        super::TabView::Table(table) => table.clone(),
        _ => panic!("a table view"),
    });
    crate::test_support::settle(cx, |cx| cx.update(|_, cx| table.read(cx).is_loaded()));
    table.update_in(cx, |table, window, cx| table.sort_by(1, window, cx));
    crate::test_support::settle(cx, |cx| cx.update(|_, cx| table.read(cx).is_loaded()));
    let before = cx.update(|_, cx| table.read(cx).stored(cx).table_view.unwrap());
    assert_eq!((before.filter.as_str(), before.order_by.as_str()), ("id > 2990", "name"));

    let last = cx.update(|_, cx| workspace.read(cx).tab_count() - 1);
    workspace.update_in(cx, |ws, window, cx| ws.close_tab(last, window, cx));
    workspace.update_in(cx, |ws, window, cx| ws.reopen_closed_tab(window, cx));
    let reopened = cx.update(|_, cx| workspace.read(cx).tabs.last().unwrap().view.stored(cx).table_view.unwrap());
    assert_eq!(reopened, before);
}

// A pinned tab comes back pinned, and a deleted connection's closed tabs don't block the ones before them.
#[gpui_kit::test]
fn reopening_keeps_pins_and_skips_tabs_of_deleted_connections(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let id = env.connection.id.clone();
    let tabs = vec![EditorTab { pinned: true, ..tab("p", &id, "") }, tab("a", &id, ""), tab("b", &id, "")];
    env.bar.save_editor_session(EditorSession { tabs, active_tab: "a".into() }).unwrap();
    let (workspace, cx) = open(cx);
    let shown = |cx: &mut VisualTestContext| -> Vec<(String, bool)> {
        cx.update(|_, cx| workspace.read(cx).tabs.iter().map(|t| (t.view.id(cx).to_string(), t.pinned)).collect())
    };
    workspace.update_in(cx, |ws, window, cx| ws.close_tab(0, window, cx));
    workspace.update_in(cx, |ws, window, cx| ws.reopen_closed_tab(window, cx));
    assert_eq!(shown(cx), [("p".into(), true), ("a".into(), false), ("b".into(), false)]);
    assert_eq!(cx.update(|_, cx| workspace.read(cx).active), 0, "the reopened tab is active");

    workspace.update_in(cx, |ws, window, cx| {
        ws.close_tab(1, window, cx);
        ws.closed.push(tab("x", "gone", ""));
        ws.reopen_closed_tab(window, cx);
    });
    assert_eq!(shown(cx), [("p".into(), true), ("b".into(), false), ("a".into(), false)]);
    assert!(cx.update(|_, cx| workspace.read(cx).closed.is_empty()));
}

// A table picked in the diagram opens on the database the diagram follows after a rename.
#[gpui_kit::test]
fn a_diagram_opens_tables_on_its_renamed_database(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let server = ConnectionConfig {
        name: "Server".into(),
        driver: DriverType::Postgres,
        host: "127.0.0.1".into(),
        port: 9,
        database: "forum".into(),
        username: "u".into(),
        show_all_databases: true,
        ..Default::default()
    };
    let server = env.runtime.block_on(env.bar.save_connection(server)).unwrap();
    let sales = format!("{}/sales", server.id);
    let diagram = EditorTab {
        id: "er".into(),
        connection_id: sales,
        title: "ER".into(),
        diagram: Some(DiagramRef { schema: "public".into() }),
        ..Default::default()
    };
    env.bar.save_editor_session(EditorSession { tabs: vec![diagram], active_tab: "er".into() }).unwrap();
    let (workspace, cx) = open(cx);
    let rename = Applied {
        connection_id: server.id.clone(),
        driver: DriverType::Postgres,
        change: Change::RenameDatabase { database: "sales".into() },
        new_name: "archive".into(),
        options: Options::default(),
    };
    workspace.update(cx, |ws, cx| ws.database_changed(&rename, cx));
    workspace.update_in(cx, |ws, window, cx| ws.open_from_diagram("er", "public", "orders".into(), window, cx));
    let opened = cx.update(|_, cx| {
        let ws = workspace.read(cx);
        ws.tabs
            .iter()
            .filter(|t| matches!(t.view, super::TabView::Table(_)))
            .map(|t| t.view.connection(cx).id.clone())
            .collect::<Vec<_>>()
    });
    assert_eq!(opened, [format!("{}/archive", server.id)]);
}

// An import stops between batches when the app quits, so quitting asks first, and the close button too.
#[gpui_kit::test]
fn quitting_during_an_import_asks_first(cx: &mut TestAppContext) {
    let _env = Env::new(cx);
    let (workspace, cx) = open(cx);
    let quits =
        |cx: &mut VisualTestContext| cx.update(|_, cx| cx.try_global::<super::QuitRequests>().map_or(0, |q| q.0));
    cx.update(|_, cx| cx.set_global(super::RunningImports(1)));
    workspace.update_in(cx, |ws, window, cx| ws.quit(window, cx));
    cx.run_until_parked();
    assert!(dialog_open(cx), "asks before stopping the import");
    let asked = cx.update(|_, cx| cx.global::<crate::dialogs::Asked>().0.to_string());
    assert_eq!(asked, "Stop the import and quit?");
    cx.update(|window, cx| window.close_dialog(cx));
    assert_eq!(quits(cx), 0, "Cancel keeps the app running");
    assert!(!cx.simulate_close(), "the window stays open");
    cx.run_until_parked();
    assert!(dialog_open(cx), "the close button asks too");
    let ok = cx.debug_bounds("confirm-ok").unwrap().center();
    cx.simulate_click(ok, Modifiers::none());
    cx.run_until_parked();
    assert_eq!(quits(cx), 1);
}

// Writes queued off the UI thread land before the window closes.
#[gpui_kit::test]
fn closing_the_window_flushes_queued_writes(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (_workspace, cx) = open(cx);
    env.bar.set_setting_soon("barsql-test-key", "kept".into());
    cx.simulate_close();
    let raw = std::fs::read_to_string(env.bar.data_dir().join("settings.json")).unwrap_or_default();
    assert!(raw.contains("barsql-test-key"), "{raw}");
}

#[gpui_kit::test]
fn the_view_menu_toggles_whether_enter_accepts_suggestions(cx: &mut TestAppContext) {
    let _env = Env::new(cx);
    let (workspace, cx) = open(cx);
    let on = |cx: &mut VisualTestContext| cx.update(|_, cx| crate::completion::enter_accepts_suggestions(cx));
    assert!(on(cx), "on until switched off");
    workspace.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(ToggleEnterAcceptsSuggestions), cx));
    assert!(!on(cx));
    workspace.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(ToggleEnterAcceptsSuggestions), cx));
    assert!(on(cx));
}
