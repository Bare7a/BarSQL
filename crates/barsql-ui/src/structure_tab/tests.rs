use std::cell::Cell;
use std::rc::Rc;

use barsql_app::{EditorTab, StructureRef};
use barsql_core::{ConnectionConfig, DriverType, QueryError, StructColumn, StructIndex, Value};
use barsql_db::structure::StepFailure;
use barsql_sql::structure::{ChangePlan, ColumnRow, Row, Section, Step};
use gpui_kit::{Entity, Modifiers, TestAppContext, VisualTestContext};

use super::{Load, StructureTab, StructureTabEvent};
use crate::grid::GridEvent;
use crate::schema;
use crate::schema_actions::step_message;
use crate::test_support::{Env, in_root, settle};

fn stored(env: &Env, table: &str) -> EditorTab {
    EditorTab {
        id: "structure-1".into(),
        connection_id: env.connection.id.clone(),
        title: table.into(),
        color: env.connection.color.clone(),
        structure: Some(StructureRef { schema: "main".into(), table: table.into() }),
        ..Default::default()
    }
}

#[gpui_kit::test]
fn a_structure_tab_restores_from_the_session(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tab, connection) = (stored(&env, "things"), env.connection.clone());
    let (view, cx) = in_root(cx, |window, cx| StructureTab::new(tab.clone(), connection, window, cx));
    assert_eq!(cx.update(|_, cx| view.read(cx).stored(cx)), tab);
    assert!(cx.update(|_, cx| view.read(cx).persisted()));
}

#[gpui_kit::test]
fn a_new_table_tab_is_not_stored(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tab, connection) = (stored(&env, ""), env.connection.clone());
    let (view, cx) = in_root(cx, |window, cx| StructureTab::new(tab, connection, window, cx));
    assert_eq!(cx.update(|_, cx| view.read(cx).stored(cx)).structure, None);
    assert!(!cx.update(|_, cx| view.read(cx).persisted()));
}

// The `things` tab, loaded.
fn opened<'a>(env: &Env, cx: &'a mut TestAppContext) -> (Entity<StructureTab>, &'a mut VisualTestContext) {
    let (tab, connection) = (stored(env, "things"), env.connection.clone());
    let (view, cx) = in_root(cx, |window, cx| {
        let mut tab = StructureTab::new(tab, connection, window, cx);
        tab.load(window, cx);
        tab
    });
    settle(cx, |cx| view.read_with(cx, |tab, _| matches!(tab.load, Load::Ready)));
    (view, cx)
}

fn query(env: &Env, sql: &str) -> Vec<Vec<Value>> {
    env.runtime.block_on(env.bar.execute_query(&env.connection.id, sql)).unwrap().rows
}

fn columns(env: &Env) -> Vec<Vec<Value>> {
    query(env, "SELECT name, \"notnull\" FROM pragma_table_info('things')")
}

fn confirm(cx: &mut VisualTestContext) {
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear(cx));
    let at = cx.debug_bounds("change-confirm").expect("the apply dialog").center();
    cx.simulate_click(at, Modifiers::none());
}

#[gpui_kit::test]
fn a_connection_moved_to_another_database_reloads_and_drops_the_draft(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let dir = tempfile::tempdir().unwrap();
    let other = dir.path().join("other.db").display().to_string();
    let seed = ConnectionConfig {
        name: "Other".into(),
        driver: DriverType::Sqlite,
        file_path: other.clone(),
        ..Default::default()
    };
    let seed = env.runtime.block_on(env.bar.save_connection(seed)).unwrap();
    let create = "CREATE TABLE things (id INTEGER, name TEXT, extra TEXT)";
    env.runtime.block_on(env.bar.execute_query(&seed.id, create)).unwrap();
    let (view, cx) = opened(&env, cx);
    view.update_in(cx, |tab, window, cx| {
        tab.draft.columns[1].column.name = "full_name".into();
        tab.changed(window, cx);
    });
    assert!(view.read_with(cx, |tab, _| tab.has_changes()));
    let moved = ConnectionConfig { file_path: other, ..env.connection.clone() };
    let moved = env.runtime.block_on(env.bar.save_connection(moved)).unwrap();
    view.update(cx, |tab, cx| tab.set_connection(moved, cx));
    assert!(!view.read_with(cx, |tab, _| tab.can_apply()), "nothing applies while it reloads");
    let names = |cx: &mut VisualTestContext| {
        view.read_with(cx, |tab, _| tab.draft.columns.iter().map(|row| row.column.name.clone()).collect::<Vec<_>>())
    };
    settle(cx, |cx| view.read_with(cx, |tab, _| matches!(tab.load, Load::Ready)) && names(cx).len() == 3);
    assert_eq!(names(cx), ["id", "name", "extra"]);
    assert!(!view.read_with(cx, |tab, _| tab.has_changes()));
}

// A SQLite rebuild planned from the structure as it loaded would drop the column added since.
#[gpui_kit::test]
fn a_table_changed_since_it_loaded_refuses_the_apply(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (view, cx) = opened(&env, cx);
    view.update_in(cx, |tab, window, cx| {
        // The seed's CREATE TABLE AS leaves both columns untyped.
        tab.draft.columns[0].column.data_type = "INTEGER".into();
        tab.draft.columns[1].column.data_type = "TEXT".into();
        tab.changed(window, cx);
    });
    assert!(view.read_with(cx, |tab, _| tab.can_apply()), "{:?}", view.read_with(cx, |tab, _| tab.plan.clone()));
    query(&env, "ALTER TABLE things ADD COLUMN extra TEXT");
    view.update_in(cx, |tab, window, cx| tab.apply(window, cx));
    confirm(cx);
    settle(cx, |cx| view.read_with(cx, |tab, _| tab.stale));
    assert!(cx.debug_bounds("change-error").is_some(), "the dialog says why");
    assert!(!view.read_with(cx, |tab, _| tab.can_apply()), "a stale tab doesn't apply");
    let want = [("id", 0), ("name", 0), ("extra", 0)].map(|(name, nn)| vec![Value::Text(name.into()), Value::Int(nn)]);
    assert_eq!(columns(&env), want);
}

#[gpui_kit::test]
fn dropping_an_added_column_leaves_the_others_their_indexes(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (view, cx) = opened(&env, cx);
    let columns = view.update_in(cx, |tab, window, cx| {
        for name in ["a", "p", "q"] {
            let column = StructColumn { name: name.into(), data_type: "TEXT".into(), ..Default::default() };
            tab.draft.columns.push(ColumnRow { origin: None, dropped: false, column, primary: false });
        }
        let index = StructIndex { name: "q_idx".into(), columns: vec!["q".into()], ..Default::default() };
        tab.draft.indexes.push(Row::added(index));
        tab.draft.rename_column(3, "q".into());
        tab.drop_rows(Section::Columns, &[2], window, cx);
        tab.draft.rename_column(3, "r".into());
        tab.draft.indexes[0].value.columns.clone()
    });
    assert_eq!(columns, ["r"]);
}

// Engines without transactional DDL keep the statements before the one that failed.
#[gpui_kit::test]
fn a_plan_that_failed_partway_marks_the_tab_stale(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (view, cx) = opened(&env, cx);
    let plan = ChangePlan {
        steps: vec![
            Step::sql("ALTER TABLE things ADD COLUMN extra TEXT"),
            Step::sql("ALTER TABLE nowhere ADD COLUMN extra TEXT"),
        ],
        warnings: Vec::new(),
    };
    view.update(cx, |tab, _| tab.plan = Ok(plan));
    view.update_in(cx, |tab, window, cx| tab.apply(window, cx));
    confirm(cx);
    settle(cx, |cx| view.read_with(cx, |tab, _| tab.stale));
    assert_eq!(columns(&env).len(), 3, "the first statement stayed");
    assert!(!view.read_with(cx, |tab, _| tab.can_apply()));
}

#[gpui_kit::test]
fn a_failure_names_the_statement_and_the_ones_that_stayed(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (_, cx) = opened(&env, cx);
    let sql = "ALTER TABLE things ADD COLUMN extra TEXT".to_string();
    let error = QueryError::message("Duplicate column name 'extra'");
    let failure = StepFailure { error, step: 2, sql, completed_kept: true };
    let text = cx.update(|_, cx| step_message(&failure, 4, cx));
    assert_eq!(
        text,
        "Statement 3 of 4 failed: ALTER TABLE things ADD COLUMN extra TEXT\nDuplicate column name 'extra'\n\
         2 statements before it stayed applied. The tab now shows the table as it is."
    );
    let rolled_back = StepFailure { completed_kept: false, ..failure };
    assert!(!cx.update(|_, cx| step_message(&rolled_back, 4, cx)).contains("stayed"));
}

// Without transactional DDL the draft would repeat the statements that ran.
#[gpui_kit::test]
fn statements_that_stayed_applied_reload_the_tab_and_the_tree(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (view, cx) = opened(&env, cx);
    let applied = Rc::new(Cell::new(0));
    let seen = applied.clone();
    cx.update(|_, cx| {
        cx.subscribe(&view, move |_, event: &StructureTabEvent, _| {
            if matches!(event, StructureTabEvent::Applied { created: None }) {
                seen.set(seen.get() + 1);
            }
        })
        .detach()
    });
    view.update(cx, |tab, cx| tab.apply_failed(0, cx));
    cx.run_until_parked();
    assert_eq!(applied.get(), 0, "nothing ran: the tab keeps its draft");
    view.update(cx, |tab, cx| tab.apply_failed(2, cx));
    cx.run_until_parked();
    assert_eq!(applied.get(), 1);
}

#[gpui_kit::test]
fn a_viewer_opened_before_a_reload_saves_nothing(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (view, cx) = opened(&env, cx);
    let grid = view.read_with(cx, |tab, _| tab.grid());
    grid.update(cx, |_, cx| cx.emit(GridEvent::EditInViewer { row: 1, column: 0 }));
    query(&env, "ALTER TABLE things RENAME COLUMN name TO title");
    view.update_in(cx, |tab, window, cx| tab.load(window, cx));
    let renamed = |cx: &mut VisualTestContext| {
        view.read_with(cx, |tab, _| matches!(tab.load, Load::Ready) && tab.draft.columns[1].column.name == "title")
    };
    settle(cx, renamed);
    cx.update(|window, cx| window.draw(cx).clear(cx));
    let at = cx.debug_bounds("cell-viewer-set-null").expect("the cell viewer").center();
    cx.simulate_click(at, Modifiers::none());
    cx.run_until_parked();
    assert!(!view.read_with(cx, |tab, _| tab.has_changes()), "the save would have cleared the renamed column's name");
}

#[gpui_kit::test]
fn a_schema_cache_wake_that_changes_nothing_leaves_the_sheets_alone(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (view, cx) = opened(&env, cx);
    let grid = view.read_with(cx, |tab, _| tab.grid());
    let notified = Rc::new(Cell::new(0));
    let count = notified.clone();
    cx.update(|_, cx| cx.observe(&grid, move |_, _| count.set(count.get() + 1)).detach());
    cx.update(|_, cx| {
        cx.global_mut::<schema::Schemas>();
    });
    cx.run_until_parked();
    assert_eq!(notified.get(), 0);
    let id = env.connection.id.clone();
    cx.update(|_, cx| drop(schema::columns(&id, "main", "things", cx)));
    settle(cx, |_| notified.get() > 0);
}
