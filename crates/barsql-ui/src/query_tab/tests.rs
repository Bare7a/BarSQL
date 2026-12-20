use barsql_app::EditorTab;
use gpui_kit::component::Theme;
use gpui_kit::component::scroll::ScrollbarMode;
use gpui_kit::{
    AppContext as _, BorrowAppContext as _, Entity, Modifiers, MouseButton, Pixels, Point, TestAppContext,
    VisualTestContext, point, px,
};

use super::glyphs::{GLYPH_INSET, glyph_strip, visible_run_lines};
use super::{
    QueryTab, TxnState, char_offset, dotted_title, editor_floor, misspelt_range, new_tab_id, results_share, word_range,
};
use crate::results::ResultStatus;
use crate::schema;
use crate::test_support::{Env, settle, type_slowly};

fn open<'a>(env: &Env, cx: &'a mut TestAppContext, sql: &str) -> (Entity<QueryTab>, &'a mut VisualTestContext) {
    let tab =
        EditorTab { id: new_tab_id(), connection_id: env.connection.id.clone(), sql: sql.into(), ..Default::default() };
    let connection = env.connection.clone();
    let (tab, cx) = cx.add_window_view(|window, cx| QueryTab::new(tab, connection, window, cx));
    cx.update(|window, cx| tab.update(cx, |tab, cx| tab.focus_editor(window, cx)));
    (tab, cx)
}

// Tabs saved before titles took a middle dot keep their default title, in any language, but not a name of their own.
#[test]
fn old_default_titles_take_the_dot() {
    assert_eq!(dotted_title("Query 1 - Forum", "Forum").as_deref(), Some("Query 1 · Forum"));
    assert_eq!(dotted_title("Заявка 12 - Forum", "Forum").as_deref(), Some("Заявка 12 · Forum"));
    assert_eq!(dotted_title("Backup - Forum", "Forum"), None, "a name of its own");
    assert_eq!(dotted_title("Query 1 - Other", "Forum"), None, "another connection's");
    assert_eq!(dotted_title("Query 1 · Forum", "Forum"), None);
}

// Postgres points at the quote that opens a quoted name.
#[test]
fn the_misspelt_name_is_found_at_its_position_or_inside_its_quote() {
    let sql = "SELECT \"usernme\", usernme FROM users";
    assert_eq!(misspelt_range(sql, 7, "usernme"), Some(8..15));
    assert_eq!(misspelt_range(sql, 18, "USERNME"), Some(18..25));
    assert_eq!(misspelt_range(sql, 0, "usernme"), None);
}

#[test]
fn positions_count_characters_not_utf16_units() {
    let stmt = "SELECT 'héllo 🌍' AS v, nope";
    let offset = char_offset(stmt, 24).unwrap();
    assert_eq!(&stmt[offset..], "nope");
    assert_eq!(char_offset("SELECT 1 WHERE", 15), Some(14));
    assert_eq!(char_offset("SELECT", 8), None);
    assert_eq!(char_offset("SELECT", 0), None);
}

#[test]
fn the_squiggle_covers_the_word_at_the_position() {
    let text = "SELECT nope, x FROM t";
    assert_eq!(&text[word_range(text, 7)], "nope");
    assert_eq!(&text[word_range(text, 11)], "nope");
    assert_eq!(&text[word_range(text, 12)], " ");
    assert_eq!(word_range(text, text.len()), 20..21);
    assert_eq!(word_range("a; ", 3), 3..3);
}

fn idle(tab: &Entity<QueryTab>) -> impl FnMut(&mut VisualTestContext) -> bool + '_ {
    move |cx| cx.update(|_, cx| tab.read(cx).idle(cx))
}

fn status(tab: &Entity<QueryTab>, cx: &mut VisualTestContext) -> (usize, ResultStatus) {
    cx.update(|_, cx| {
        let results = tab.read(cx).results.read(cx);
        (results.result_count(), results.status(cx))
    })
}

fn text(tab: &Entity<QueryTab>, cx: &mut VisualTestContext) -> String {
    cx.update(|_, cx| tab.read(cx).sql(cx).to_string())
}

fn set_text(tab: &Entity<QueryTab>, sql: &str, cx: &mut VisualTestContext) {
    cx.update(|window, cx| {
        tab.update(cx, |tab, cx| tab.set_value(sql, window, cx));
    });
}

fn modifier() -> &'static str {
    if cfg!(target_os = "macos") { "cmd" } else { "ctrl" }
}

#[gpui_kit::test]
fn run_all_streams_every_result_set(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tab, cx) = open(&env, cx, "SELECT * FROM things;\nSELECT count(*) FROM things;");
    tab.update_in(cx, |tab, window, cx| tab.run_all(window, cx));
    settle(cx, idle(&tab));
    let (sets, first) = status(&tab, cx);
    assert_eq!(sets, 2);
    assert!(matches!(first, ResultStatus::Rows { count: 3000, .. }), "{:?}", matches!(first, ResultStatus::Empty));
}

#[gpui_kit::test]
fn a_failing_statement_shows_its_error(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tab, cx) = open(&env, cx, "SELECT nope FROM things");
    tab.update_in(cx, |tab, window, cx| tab.run_all(window, cx));
    settle(cx, idle(&tab));
    let (_, status) = status(&tab, cx);
    let ResultStatus::Error(message) = status else { panic!("expected an error") };
    assert!(message.contains("nope"), "{message}");
}

// SQLite doesn't say where an unknown column is. It's found in the statement anyway, and the name it likely meant is
// offered from the table's columns.
#[gpui_kit::test]
fn a_misspelt_column_is_found_and_the_meant_one_offered(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tab, cx) = open(&env, cx, "SELECT id, nmae FROM things");
    let connection_id = env.connection.id.clone();
    settle(cx, |cx| cx.update(|_, cx| schema::catalog(cx, &connection_id).is_some()));
    tab.update_in(cx, |tab, window, cx| tab.run_all(window, cx));
    settle(cx, idle(&tab));
    let shown = |cx: &mut VisualTestContext| cx.update(|_, cx| tab.read(cx).results.read(cx).shown_error());
    settle(cx, |cx| shown(cx).is_some_and(|error| !error.hint.is_empty()));
    let error = shown(cx).unwrap();
    assert_eq!(error.position, 12, "where nmae starts");
    assert_eq!(error.hint, "Did you mean name?");
}

// A failed run underlines where it failed straight away, and the caret stays where it was.
#[gpui_kit::test]
fn a_failed_run_underlines_the_unknown_name_in_place(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tab, cx) = open(&env, cx, "SELECT id, nmae FROM things");
    let caret = |cx: &mut VisualTestContext| cx.update(|_, cx| tab.read(cx).editor.read(cx).cursor());
    let before = caret(cx);
    tab.update_in(cx, |tab, window, cx| tab.run_all(window, cx));
    settle(cx, idle(&tab));
    let marked = cx.update(|_, cx| tab.read(cx).query_error.as_ref().map(|(range, _)| range.clone()));
    assert_eq!(marked, Some(11..15), "nmae");
    assert_eq!(caret(cx), before);
}

// "Did you mean name?" has a button that puts the name in the SQL, as one edit to undo.
#[gpui_kit::test]
fn the_meant_name_replaces_the_misspelt_one(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tab, cx) = open(&env, cx, "SELECT id, nmae FROM things");
    let connection_id = env.connection.id.clone();
    settle(cx, |cx| cx.update(|_, cx| schema::catalog(cx, &connection_id).is_some()));
    tab.update_in(cx, |tab, window, cx| tab.run_all(window, cx));
    settle(cx, idle(&tab));
    let meant = |cx: &mut VisualTestContext| cx.update(|_, cx| tab.read(cx).results.read(cx).shown_fix());
    settle(cx, |cx| meant(cx).is_some());
    let fix = meant(cx).unwrap();
    tab.update_in(cx, |tab, window, cx| tab.apply_fix(&fix, window, cx));
    assert_eq!(text(&tab, cx), "SELECT id, name FROM things");
}

#[gpui_kit::test]
fn lone_transaction_statements_drive_the_tab_transaction(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tab, cx) = open(&env, cx, "BEGIN;");
    tab.update_in(cx, |tab, window, cx| tab.run_all(window, cx));
    settle(cx, |cx| cx.update(|_, cx| tab.read(cx).txn == TxnState::Active));
    let tab_id = cx.update(|_, cx| tab.read(cx).id.clone());
    assert!(env.bar.transaction_status(&tab_id));
    let (_, status) = status(&tab, cx);
    assert!(matches!(status, ResultStatus::Affected { count: 0, .. }));

    set_text(&tab, "DELETE FROM things WHERE id > 10", cx);
    tab.update_in(cx, |tab, window, cx| tab.run_all(window, cx));
    settle(cx, idle(&tab));
    set_text(&tab, "ROLLBACK", cx);
    tab.update_in(cx, |tab, window, cx| tab.run_all(window, cx));
    settle(cx, |cx| cx.update(|_, cx| tab.read(cx).txn == TxnState::Idle));
    assert!(!env.bar.transaction_status(&tab_id));
    let count = env.runtime.block_on(env.bar.execute_query(&env.connection.id, "SELECT count(*) FROM things")).unwrap();
    assert_eq!(count.rows[0][0], barsql_core::Value::Int(3000), "the rollback kept every row");
}

fn listed(env: &Env, table: &str, cx: &mut VisualTestContext) -> bool {
    let id = env.connection.id.clone();
    cx.update(|_, cx| {
        schema::get(cx, &id).and_then(|data| data.tables("main")).is_some_and(|t| t.iter().any(|t| t.name == table))
    })
}

fn run(tab: &Entity<QueryTab>, sql: &str, cx: &mut VisualTestContext) {
    set_text(tab, sql, cx);
    tab.update_in(cx, |tab, window, cx| tab.run_all(window, cx));
    settle(cx, idle(tab));
}

// A table made in a tab shows in the schema without a Refresh.
#[gpui_kit::test]
fn a_runs_ddl_loads_the_schema_again(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tab, cx) = open(&env, cx, "");
    settle(cx, |cx| listed(&env, "things", cx));
    run(&tab, "CREATE TABLE later (id INTEGER)", cx);
    settle(cx, |cx| listed(&env, "later", cx));
}

// SQLite rolls DDL back with its transaction, so the schema loads again once the transaction commits.
#[gpui_kit::test]
fn ddl_in_a_transaction_waits_for_the_commit(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tab, cx) = open(&env, cx, "");
    settle(cx, |cx| listed(&env, "things", cx));
    let pending = |cx: &mut VisualTestContext| cx.update(|_, cx| tab.read(cx).ddl_pending.len());
    for (end, kept) in [("ROLLBACK", false), ("COMMIT", true)] {
        run(&tab, "BEGIN;", cx);
        settle(cx, |cx| cx.update(|_, cx| tab.read(cx).txn == TxnState::Active));
        run(&tab, &format!("CREATE TABLE made_before_{end} (id INTEGER)"), cx);
        assert_eq!(pending(cx), 1, "held until {end}");
        run(&tab, end, cx);
        settle(cx, |cx| cx.update(|_, cx| tab.read(cx).txn == TxnState::Idle));
        assert_eq!(pending(cx), 0);
        if kept {
            settle(cx, |cx| listed(&env, "made_before_COMMIT", cx));
        }
    }
    assert!(!listed(&env, "made_before_ROLLBACK", cx));
}

// A SQLite file stands in for another database: the move is the tab's connection id, its suggestions and its
// results, and an open transaction keeps the tab where it is.
#[gpui_kit::test]
fn a_tab_moves_to_another_database_unless_a_transaction_is_open(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tab, cx) = open(&env, cx, "SELECT count(*) FROM things");
    tab.update_in(cx, |tab, window, cx| tab.run_all(window, cx));
    settle(cx, idle(&tab));
    let other = format!("{}/other", env.connection.id);
    let on = |cx: &mut VisualTestContext| {
        cx.update(|_, cx| {
            let tab = tab.read(cx);
            (tab.connection.id.clone(), tab.language.connection_id(), tab.results.read(cx).result_count())
        })
    };
    tab.update(cx, |tab, cx| tab.move_to_database("other", cx));
    assert_eq!(on(cx), (other.clone(), other.clone(), 0), "the tab, its suggestions and its results moved");
    tab.update_in(cx, |tab, window, cx| tab.run_all(window, cx));
    settle(cx, idle(&tab));
    assert!(env.bar.is_connected(&other), "it ran on the other database's pool");

    set_text(&tab, "BEGIN;", cx);
    tab.update_in(cx, |tab, window, cx| tab.run_all(window, cx));
    settle(cx, |cx| cx.update(|_, cx| tab.read(cx).txn == TxnState::Active));
    tab.update(cx, |tab, cx| tab.move_to_database("third", cx));
    assert_eq!(on(cx).0, other, "an open transaction keeps the tab where it is");
}

#[gpui_kit::test]
fn mod_enter_runs_without_typing_a_newline(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tab, cx) = open(&env, cx, "SELECT id FROM things WHERE id <= 5");
    let before = text(&tab, cx);
    // Nothing selected runs the statement at the caret.
    cx.simulate_keystrokes(&format!("{}-enter", modifier()));
    settle(cx, |cx| status(&tab, cx).0 == 1 && cx.update(|_, cx| tab.read(cx).running.is_none()));
    assert_eq!(text(&tab, cx), before, "no newline");
    assert!(matches!(status(&tab, cx).1, ResultStatus::Rows { count: 5, .. }));

    cx.simulate_keystrokes(&format!("{m}-a {m}-enter", m = modifier()));
    settle(cx, |cx| status(&tab, cx).0 == 1 && cx.update(|_, cx| tab.read(cx).running.is_none()));
    assert_eq!(text(&tab, cx), before);
    assert!(matches!(status(&tab, cx).1, ResultStatus::Rows { count: 5, .. }));
}

#[gpui_kit::test]
fn completion_offers_tables_then_their_columns(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tab, cx) = open(&env, cx, "");
    let connection_id = env.connection.id.clone();
    settle(cx, |cx| cx.update(|_, cx| schema::catalog(cx, &connection_id).is_some()));
    let labels = |cx: &mut VisualTestContext| cx.update(|_, cx| tab.read(cx).completion.read(cx).labels(cx));
    cx.simulate_input("SELECT * FROM th");
    settle(cx, |cx| labels(cx).iter().any(|l| l == "things"));

    cx.simulate_input("ings WHERE na");
    settle(cx, |cx| labels(cx).iter().any(|l| l == "name"));
}

#[gpui_kit::test]
fn unknown_tables_are_flagged_once_the_schema_loads(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tab, cx) = open(&env, cx, "SELECT * FROM things;\nSELECT * FROM nothing_here;");
    let connection_id = env.connection.id.clone();
    settle(cx, |cx| cx.update(|_, cx| schema::catalog(cx, &connection_id).is_some()));
    cx.executor().advance_clock(super::DIAGNOSTICS_DEBOUNCE);
    cx.run_until_parked();
    let messages = cx.update(|_, cx| {
        let editor = tab.read(cx).editor.clone();
        editor.update(cx, |state, _| {
            state.diagnostics_mut().map(|set| set.iter().map(|d| d.message.to_string()).collect::<Vec<_>>())
        })
    });
    assert_eq!(messages, Some(vec!["Unknown table \"nothing_here\"".to_string()]));
}

fn warnings(tab: &Entity<QueryTab>, cx: &mut VisualTestContext) -> Vec<String> {
    cx.update(|_, cx| {
        let editor = tab.read(cx).editor.clone();
        editor.update(cx, |state, _| {
            state.diagnostics_mut().map_or_else(Vec::new, |set| set.iter().map(|d| d.message.to_string()).collect())
        })
    })
}

// A name typed last isn't flagged while the caret touches it, but is once the caret moves away.
#[gpui_kit::test]
fn a_typed_unknown_table_is_flagged_once_the_caret_leaves_it(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tab, cx) = open(&env, cx, "SELECT * FROM ");
    let connection_id = env.connection.id.clone();
    settle(cx, |cx| cx.update(|_, cx| schema::catalog(cx, &connection_id).is_some()));
    cx.simulate_keystrokes(end_of_text());
    cx.simulate_input("nothing_here");
    cx.simulate_keystrokes("escape");
    cx.executor().advance_clock(super::DIAGNOSTICS_DEBOUNCE);
    cx.run_until_parked();
    assert_eq!(warnings(&tab, cx), [] as [String; 0], "withheld under the caret");
    cx.simulate_keystrokes("home");
    cx.run_until_parked();
    cx.executor().advance_clock(super::DIAGNOSTICS_DEBOUNCE);
    cx.run_until_parked();
    assert_eq!(warnings(&tab, cx), ["Unknown table \"nothing_here\""]);
}

// Save and the rename of a linked tab write the saved query off the UI thread.
#[gpui_kit::test]
fn saving_and_renaming_a_linked_tab_write_off_the_ui_thread(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tab, cx) = open(&env, cx, "SELECT 1");
    let query = barsql_core::SavedQuery {
        name: "Alpha".into(),
        connection_id: env.connection.id.clone(),
        sql: "SELECT 1".into(),
        ..Default::default()
    };
    let saved = env.bar.save_saved_query(query).unwrap();
    cx.update(|_, cx| crate::saved_queries::refresh(cx));
    tab.update(cx, |tab, cx| tab.link(&saved, "SELECT 1".into(), cx));
    cx.simulate_keystrokes(end_of_text());
    cx.simulate_input(" + 1");
    let stored = |env: &Env| env.bar.list_saved_queries("").into_iter().map(|q| (q.name, q.sql)).collect::<Vec<_>>();
    tab.update_in(cx, |tab, window, cx| tab.save(window, cx));
    assert_eq!(stored(&env), [("Alpha".to_string(), "SELECT 1".to_string())], "nothing written by the caller");
    cx.run_until_parked();
    assert_eq!(stored(&env), [("Alpha".to_string(), "SELECT 1 + 1".to_string())]);
    assert!(!cx.update(|_, cx| tab.read(cx).is_dirty(cx)));

    tab.update_in(cx, |tab, window, cx| tab.apply_rename("Beta".into(), window, cx));
    assert_eq!(stored(&env)[0].0, "Alpha");
    cx.run_until_parked();
    assert_eq!(stored(&env)[0].0, "Beta");
    assert_eq!(cx.update(|_, cx| tab.read(cx).title.to_string()), "Beta");
}

#[gpui_kit::test]
fn jumping_to_an_error_finds_its_statement_after_the_run(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let sql = "SELECT 1;\n\nSELECT 'héllo 🌍', nope FROM things;";
    let (tab, cx) = open(&env, cx, sql);
    tab.update_in(cx, |tab, window, cx| tab.run_all(window, cx));
    settle(cx, idle(&tab));
    let statement = "SELECT 'héllo 🌍', nope FROM things;";
    tab.update_in(cx, |tab, window, cx| tab.jump_to_error(statement, 19, "no such column", window, cx));
    let (cursor, error) = cx.update(|_, cx| {
        let tab = tab.read(cx);
        (tab.editor.read(cx).cursor(), tab.query_error.clone())
    });
    assert_eq!(&sql[cursor..cursor + 4], "nope");
    assert_eq!(error.map(|(range, _)| &sql[range]), Some("nope"));
}

#[gpui_kit::test]
fn format_rewrites_the_text_and_undo_brings_it_back(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tab, cx) = open(&env, cx, "select id from things where id = 1");
    cx.dispatch_action(crate::actions::FormatQuery);
    cx.run_until_parked();
    assert_eq!(text(&tab, cx), "SELECT\n  id\nFROM\n  things\nWHERE\n  id = 1");
    cx.simulate_keystrokes(&format!("{}-z", modifier()));
    assert_eq!(text(&tab, cx), "select id from things where id = 1");
}

// Formatted text isn't replaced, so the caret and the undo history stay.
#[gpui_kit::test]
fn formatting_formatted_text_changes_nothing(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let sql = "SELECT\n  id\nFROM\n  things";
    let (tab, cx) = open(&env, cx, sql);
    cx.simulate_keystrokes(end_of_text());
    let caret = |cx: &mut VisualTestContext| cx.update(|_, cx| tab.read(cx).editor.read(cx).cursor());
    assert_eq!(caret(cx), sql.len());
    cx.dispatch_action(crate::actions::FormatQuery);
    cx.run_until_parked();
    assert_eq!((text(&tab, cx).as_str(), caret(cx)), (sql, sql.len()));
}

fn end_of_text() -> &'static str {
    if cfg!(target_os = "macos") { "cmd-down" } else { "ctrl-end" }
}

// Ctrl+Z after a fix puts the caret back, with nothing selected for the next key to replace.
#[gpui_kit::test]
fn undoing_a_fix_leaves_nothing_selected(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tab, cx) = open(&env, cx, "SELECT id, nmae FROM things");
    let fix = crate::results::Fix {
        statement: "SELECT id, nmae FROM things".into(),
        position: 12,
        name: "nmae".into(),
        meant: "name".into(),
    };
    tab.update_in(cx, |tab, window, cx| tab.apply_fix(&fix, window, cx));
    assert_eq!(text(&tab, cx), "SELECT id, name FROM things");
    cx.simulate_keystrokes(&format!("{}-z", modifier()));
    assert_eq!(text(&tab, cx), "SELECT id, nmae FROM things");
    let selected = cx.update(|_, cx| tab.read(cx).editor.read(cx).selected_range());
    assert!(selected.is_empty(), "{selected:?}");
}

#[test]
fn only_the_laid_out_rows_get_run_glyphs() {
    let lines = [1, 3, 4, 9, 20];
    assert_eq!(visible_run_lines(&lines, 0..3), [1, 3]);
    assert_eq!(visible_run_lines(&lines, 3..9), [4, 9]);
    assert_eq!(visible_run_lines(&lines, 20..30), [] as [usize; 0]);
    assert_eq!(visible_run_lines(&lines, 5..5), [] as [usize; 0]);
}

// The run lines and the unsaved state are kept as the text changes, not worked out per frame.
#[gpui_kit::test]
fn run_lines_and_the_unsaved_state_follow_edits(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tab, cx) = open(&env, cx, "SELECT 1;");
    let lines = |cx: &mut VisualTestContext| cx.update(|_, cx| tab.read(cx).run_lines.to_vec());
    assert_eq!(lines(cx), [1]);
    tab.update(cx, |tab, _| (tab.link.id, tab.link.baseline) = ("q".into(), "SELECT 1;".into()));
    cx.simulate_keystrokes(end_of_text());
    cx.simulate_input("\n\nSELECT 2; SELECT 3;");
    assert_eq!(lines(cx), [1, 3]);
    assert!(cx.update(|_, cx| tab.read(cx).is_dirty(cx)));
    while text(&tab, cx) != "SELECT 1;" {
        cx.simulate_keystrokes(&format!("{}-z", modifier()));
    }
    assert_eq!(lines(cx), [1]);
    assert!(!cx.update(|_, cx| tab.read(cx).is_dirty(cx)));
}

// The status bar counts selected characters, not bytes.
#[gpui_kit::test]
fn the_caret_counts_selected_characters(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let sql = "SELECT 'héllo 🌍'";
    let (tab, cx) = open(&env, cx, sql);
    cx.update(|_, cx| {
        let editor = tab.read(cx).editor.clone();
        editor.update(cx, |state, cx| state.set_selected_range(sql.find('h').unwrap()..sql.len() - 1, cx));
    });
    let caret = cx.update(|_, cx| tab.read(cx).caret(cx));
    assert_eq!((caret.selected, caret.selections), (7, 1));
}

// A tab that isn't drawn leaves its text alone when schemas or the language change, until it shows.
#[gpui_kit::test]
fn a_hidden_tab_analyses_its_text_once_it_shows(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (shown, cx) = open(&env, cx, "SELECT * FROM things");
    let editor_tab = EditorTab {
        id: new_tab_id(),
        connection_id: env.connection.id.clone(),
        sql: "SELECT 1".into(),
        ..Default::default()
    };
    let connection = env.connection.clone();
    let hidden = cx.update(|window, cx| cx.new(|cx| QueryTab::new(editor_tab, connection, window, cx)));
    let connection_id = env.connection.id.clone();
    settle(cx, |cx| cx.update(|_, cx| schema::catalog(cx, &connection_id).is_some()));
    for _ in 0..3 {
        cx.update(|_, cx| cx.update_global::<crate::i18n::I18n, _>(|_, _| {}));
        cx.executor().advance_clock(super::DIAGNOSTICS_DEBOUNCE);
        cx.run_until_parked();
    }
    let analyses = |tab: &Entity<QueryTab>, cx: &mut VisualTestContext| cx.update(|_, cx| tab.read(cx).analyses);
    assert_eq!(analyses(&hidden, cx), 0);
    assert!(analyses(&shown, cx) >= 1);
}

#[gpui_kit::test]
fn a_run_publishes_the_focused_row_for_the_json_panel(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tab, cx) = open(&env, cx, "SELECT id, name FROM things ORDER BY id LIMIT 3");
    let published = std::rc::Rc::new(std::cell::Cell::new(0));
    let counter = published.clone();
    cx.update(|_, cx| {
        cx.subscribe(&tab, move |_, event: &super::QueryTabEvent, _| {
            if matches!(event, super::QueryTabEvent::FocusedRowChanged) {
                counter.set(counter.get() + 1);
            }
        })
        .detach()
    });
    tab.update_in(cx, |tab, window, cx| tab.run_all(window, cx));
    settle(cx, idle(&tab));
    assert!(published.get() > 0);
    let row = cx.update(|_, cx| tab.read(cx).focused_row(cx)).expect("the first row is focused");
    assert_eq!((row.row, row.columns), (0, vec![0, 1]));
    assert_eq!(row.set.display(0, 1), Some("thing 1"));
}

// The editor's height once a frame has drawn, against the least it keeps.
fn editor_and_floor(cx: &mut VisualTestContext) -> (Pixels, Pixels) {
    cx.update(|window, cx| window.draw(cx).clear(cx));
    let editor = cx.debug_bounds("query-editor").expect("the editor is drawn").size.height;
    (editor, cx.update(|_, cx| editor_floor(cx)))
}

// The 1px splitter grabs 4px either side; at the editor's floor the results are maximized.
#[gpui_kit::test]
fn the_results_splitter_drags_from_fifteen_percent_to_the_editors_last_lines(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (_tab, cx) = open(&env, cx, "SELECT 1");
    cx.run_until_parked();
    assert_eq!(cx.update(|_, cx| results_share(cx)), 40.);
    let drag = |cx: &mut VisualTestContext, from: f32, y: f32| {
        let pane = cx.debug_bounds("results-pane").expect("the results are drawn");
        let start = point(pane.center().x, pane.top() + px(from));
        cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_move(start + point(px(0.), px(-5.)), MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_move(point(start.x, px(y)), MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_up(point(start.x, px(y)), MouseButton::Left, Modifiers::default());
        cx.run_until_parked();
        cx.update(|_, cx| results_share(cx))
    };
    let height = cx.update(|window, _| window.bounds().size.height);
    let half = drag(cx, 0., (height / 2.).as_f32());
    assert!((half - 50.).abs() < 1., "{half}");
    assert_eq!(drag(cx, -3., 0.), 100.);
    let (editor, floor) = editor_and_floor(cx);
    assert!((editor - floor).abs() < px(1.), "{editor:?} tall, keeping {floor:?}");
    assert_eq!(drag(cx, 3., height.as_f32()), 15.);
}

// A double click on the splitter gives the results all the room they may have, and another gives the editor back.
#[gpui_kit::test]
fn a_double_click_on_the_splitter_maximizes_the_results_and_restores_them(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (_tab, cx) = open(&env, cx, "SELECT 1");
    cx.run_until_parked();
    let double_click = |cx: &mut VisualTestContext| {
        let pane = cx.debug_bounds("results-pane").expect("the results are drawn");
        let at = point(pane.center().x, pane.top());
        for click_count in [1, 2] {
            let modifiers = Modifiers::default();
            cx.simulate_event(gpui_kit::MouseDownEvent {
                button: MouseButton::Left,
                position: at,
                modifiers,
                click_count,
                first_mouse: false,
            });
            cx.simulate_event(gpui_kit::MouseUpEvent {
                button: MouseButton::Left,
                position: at,
                modifiers,
                click_count,
            });
        }
        cx.run_until_parked();
        cx.update(|_, cx| results_share(cx))
    };
    assert_eq!(double_click(cx), 100.);
    let (editor, floor) = editor_and_floor(cx);
    assert!((editor - floor).abs() < px(1.), "{editor:?} tall, keeping {floor:?}");
    assert_eq!(double_click(cx), 40., "back to where they were");
}

// The middle of the glyph strip on the line that starts at `line_start`, where a run glyph goes.
fn glyph_spot(tab: &Entity<QueryTab>, line_start: usize, cx: &mut VisualTestContext) -> Point<Pixels> {
    cx.update(|_, cx| {
        let editor = tab.read(cx).editor.read(cx);
        let line = editor.range_to_bounds(&(line_start..line_start)).unwrap();
        point(editor.input_bounds().left() + GLYPH_INSET + glyph_strip(cx) / 2., line.center().y)
    })
}

fn ran(tab: &Entity<QueryTab>, cx: &mut VisualTestContext) -> Option<String> {
    cx.update(|_, cx| tab.read(cx).run_origin.as_ref().map(|origin| origin.text.clone()))
}

#[gpui_kit::test]
fn the_run_glyph_runs_its_statement(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let sql = "SELECT 1 AS one;\nSELECT 2 AS two;";
    let (tab, cx) = open(&env, cx, sql);
    cx.run_until_parked();
    let start = "SELECT 1 AS one;\n".len();
    let spot = glyph_spot(&tab, start, cx);
    cx.simulate_click(spot, Modifiers::default());
    let (flashed, second) = (cx.update(|_, cx| tab.read(cx).flash.get_ranges(cx)), start..sql.len());
    assert_eq!(flashed, [second], "it marks the statement, as Mod+Enter does");
    settle(cx, idle(&tab));
    assert_eq!(ran(&tab, cx).as_deref(), Some("SELECT 2 AS two;"));
    assert_eq!(status(&tab, cx).0, 1);
}

// GPUI Kit keeps room for three digits, but the glyph strip gives back what a shorter count leaves empty, so the gutter
// grows one digit at a time and the numbers always start just after the glyphs.
#[gpui_kit::test]
fn the_gutter_grows_one_digit_at_a_time(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let mut gutters = Vec::new();
    for lines in [1, 10, 100, 1000] {
        let (tab, cx) = open(&env, cx, &vec!["SELECT 1;"; lines].join("\n"));
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
        gutters.push(cx.update(|_, cx| tab.read(cx).editor.read(cx).text_origin_offset().unwrap()));
    }
    let steps: Vec<Pixels> = gutters.windows(2).map(|pair| pair[1] - pair[0]).collect();
    assert!(steps[0] > px(0.) && steps.iter().all(|step| (*step - steps[0]).abs() < px(0.01)), "{gutters:?}");
}

// Comments before a statement don't start it, so its glyph is on the line where its code begins.
#[gpui_kit::test]
fn the_run_glyph_sits_where_the_code_starts(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let sql = "-- first\n/* second */\nSELECT 3 AS three;";
    let (tab, cx) = open(&env, cx, sql);
    cx.run_until_parked();
    let comment = glyph_spot(&tab, 0, cx);
    cx.simulate_click(comment, Modifiers::default());
    cx.run_until_parked();
    assert_eq!(ran(&tab, cx), None, "the comment's line has no glyph");
    let code = glyph_spot(&tab, sql.find("SELECT").unwrap(), cx);
    cx.simulate_click(code, Modifiers::default());
    settle(cx, idle(&tab));
    assert_eq!(ran(&tab, cx).as_deref(), Some(sql));
}

#[gpui_kit::test]
fn result_tabs_count_rows_affected_rows_or_nothing(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tab, cx) = open(
        &env,
        cx,
        "SELECT 1 AS a UNION ALL SELECT 2;\nUPDATE things SET name = name WHERE id <= 3;\nCREATE TABLE more (x INTEGER);\n\
         SELECT nope FROM nowhere;",
    );
    cx.dispatch_action(crate::actions::RunAll);
    settle(cx, idle(&tab));
    let counts = cx.update(|_, cx| tab.read(cx).results.read(cx).tab_counts(cx));
    assert_eq!(counts, [Some(2), Some(3), None, None], "DDL counts no rows");
}

fn hover_lines(tab: &Entity<QueryTab>, cx: &mut VisualTestContext) -> Vec<String> {
    cx.update(|_, cx| tab.read(cx).hover.read(cx).lines())
}

// Rests the pointer on the first character of the first `text` long enough for GPUI Kit to ask for a hover, then
// waits for the card.
fn rest_on(tab: &Entity<QueryTab>, text: &str, cx: &mut VisualTestContext) -> gpui_kit::Point<gpui_kit::Pixels> {
    cx.update(|window, cx| window.draw(cx).clear(cx));
    let at = cx.update(|_, cx| {
        let editor = tab.read(cx).editor.read(cx);
        let start = editor.value().find(text).expect("the text is in the editor");
        let bounds = editor.range_to_bounds(&(start..start + 1)).expect("the text is laid out");
        point(bounds.left() + px(2.), bounds.center().y)
    });
    cx.simulate_mouse_move(at, None, Modifiers::none());
    cx.executor().advance_clock(std::time::Duration::from_millis(200));
    let name = text.split(|c: char| !c.is_alphanumeric() && c != '_').next().unwrap_or_default();
    settle(cx, |cx| hover_lines(tab, cx).first().is_some_and(|line| line.starts_with(&format!("{name} "))));
    cx.update(|window, cx| window.draw(cx).clear(cx));
    at
}

fn wide_table(env: &Env) {
    let middle: Vec<String> = (1..=38).map(|i| format!("c{i} TEXT NOT NULL DEFAULT 'x'")).collect();
    let sql = format!(
        "CREATE TABLE hover_wide (id INTEGER PRIMARY KEY, {}, parent_id INTEGER REFERENCES hover_wide (id))",
        middle.join(", ")
    );
    env.runtime.block_on(env.bar.execute_query(&env.connection.id, &sql)).unwrap();
}

fn wait_for_table(env: &Env, table: &str, cx: &mut VisualTestContext) {
    let connection_id = env.connection.id.clone();
    settle(cx, |cx| {
        cx.update(|_, cx| schema::catalog(cx, &connection_id).is_some_and(|c| c.tables.iter().any(|t| t.name == table)))
    });
}

#[gpui_kit::test]
fn hovering_a_table_lists_every_column_and_scrolls(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    wide_table(&env);
    let (tab, cx) = open(&env, cx, "SELECT * FROM hover_wide;");
    wait_for_table(&env, "hover_wide", cx);
    rest_on(&tab, "hover_wide", cx);
    let lines = hover_lines(&tab, cx);
    assert_eq!(lines[0], "hover_wide table · main");
    assert_eq!(lines.len(), 41, "the header and all 40 columns");
    assert_eq!(lines[1], "id INTEGER PK");
    assert_eq!(lines[2], "c1 TEXT not null · default 'x'");
    assert_eq!(lines[40], "parent_id INTEGER FK → hover_wide.id");

    let card = cx.debug_bounds("hover-card").expect("the card is drawn");
    let row = cx.debug_bounds("hover-row-0").expect("the first row is drawn");
    assert_eq!(row.size.height, gpui_kit::px(20.), "one line per column at the editor's 13px");
    assert!(cx.debug_bounds("hover-row-39").is_none(), "the last column is below the fold");
    cx.simulate_mouse_move(card.center(), None, Modifiers::none());
    cx.simulate_event(gpui_kit::ScrollEvent {
        position: card.center(),
        delta: gpui_kit::ScrollDelta::Pixels(point(px(0.), px(-2000.))),
        ..Default::default()
    });
    cx.update(|window, cx| window.draw(cx).clear(cx));
    assert!(cx.debug_bounds("hover-row-39").is_some(), "the list scrolls to the last column");
    assert_eq!(hover_lines(&tab, cx).len(), 41, "moving onto the card and scrolling keeps it open");

    // GPUI Kit asks about the `;` the pointer crossed only once it's on the card, which must not close it.
    let semicolon = cx.update(|_, cx| {
        let editor = tab.read(cx).editor.read(cx);
        let at = editor.value().find(';').unwrap();
        editor.range_to_bounds(&(at..at + 1)).unwrap().center()
    });
    cx.simulate_mouse_move(semicolon, None, Modifiers::none());
    cx.simulate_mouse_move(card.center(), None, Modifiers::none());
    cx.executor().advance_clock(std::time::Duration::from_millis(200));
    cx.run_until_parked();
    assert_eq!(hover_lines(&tab, cx).len(), 41, "a late request from the text doesn't replace the card");

    cx.simulate_mouse_move(card.bottom_right() + point(px(40.), px(40.)), None, Modifiers::none());
    assert!(hover_lines(&tab, cx).is_empty(), "leaving the name and the card closes it");

    // Even where bars only show while scrolling, a fresh card shows its bar, so a click low on the track jumps down.
    cx.update(|_, cx| Theme::set_scrollbar_mode(ScrollbarMode::Scrolling, cx));
    rest_on(&tab, "hover_wide", cx);
    let card = cx.debug_bounds("hover-card").expect("the card is drawn again");
    assert!(cx.debug_bounds("hover-row-39").is_none(), "a new card starts at the top");
    cx.simulate_click(point(card.right() - px(6.), card.bottom() - px(12.)), Modifiers::none());
    cx.update(|window, cx| window.draw(cx).clear(cx));
    assert!(cx.debug_bounds("hover-row-39").is_some(), "the bar was there to click");
}

#[gpui_kit::test]
fn hovering_a_column_or_alias_describes_it_and_typing_closes_the_card(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    wide_table(&env);
    let (tab, cx) = open(&env, cx, "SELECT w.parent_id FROM hover_wide w;");
    wait_for_table(&env, "hover_wide", cx);
    rest_on(&tab, "parent_id", cx);
    assert_eq!(hover_lines(&tab, cx), ["parent_id column of main.hover_wide", "INTEGER FK → hover_wide.id"]);

    let at = rest_on(&tab, "w;", cx);
    let lines = hover_lines(&tab, cx);
    assert_eq!(lines[0], "w alias for hover_wide · table · main");
    assert_eq!(lines.len(), 41);
    cx.simulate_mouse_move(at, None, Modifiers::none());
    cx.simulate_input("x");
    assert!(hover_lines(&tab, cx).is_empty(), "an edit closes the card");
}

#[gpui_kit::test]
fn accepting_a_function_leaves_the_caret_between_its_parentheses(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tab, cx) = open(&env, cx, "");
    let connection_id = env.connection.id.clone();
    settle(cx, |cx| cx.update(|_, cx| schema::catalog(cx, &connection_id).is_some()));
    let labels = |cx: &mut VisualTestContext| cx.update(|_, cx| tab.read(cx).completion.read(cx).labels(cx));
    cx.simulate_input("SELECT unixep");
    settle(cx, |cx| labels(cx) == ["unixepoch"]);
    cx.simulate_keystrokes("tab");
    assert_eq!(text(&tab, cx), "SELECT unixepoch()");
    cx.simulate_input("1");
    assert_eq!(text(&tab, cx), "SELECT unixepoch(1)");
}

#[gpui_kit::test]
fn hovering_a_function_shows_its_calls_and_docs(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tab, cx) = open(&env, cx, "SELECT group_concat(name) FROM things;");
    wait_for_table(&env, "things", cx);
    rest_on(&tab, "group_concat", cx);
    assert_eq!(
        hover_lines(&tab, cx),
        [
            "group_concat aggregate",
            "group_concat(value [, separator]) → text",
            "",
            "Non-null values of the group joined as text, by commas or the separator.",
        ]
    );
}

fn enter_after_picking(cx: &mut TestAppContext) {
    cx.update(|cx| crate::state::set_setting_bool(cx, crate::completion::ENTER_KEY, false));
}

fn catalog_ready(env: &Env, cx: &mut VisualTestContext) {
    let id = env.connection.id.clone();
    settle(cx, |cx| cx.update(|_, cx| schema::catalog(cx, &id).is_some()));
}

fn labels_of(tab: &Entity<QueryTab>, cx: &mut VisualTestContext) -> Vec<String> {
    cx.update(|_, cx| tab.read(cx).completion.read(cx).labels(cx))
}

#[gpui_kit::test]
fn nothing_is_suggested_until_a_name_starts(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    for line in ["SELECT * FROM things ", "SELECT * FROM things;", "SELECT id,", "SELECT count(*", "SELECT 1"] {
        let (tab, cx) = open(&env, cx, "");
        catalog_ready(&env, cx);
        type_slowly(cx, line);
        assert!(labels_of(&tab, cx).is_empty(), "after {line:?}: {:?}", labels_of(&tab, cx));
    }
    let (tab, cx) = open(&env, cx, "");
    catalog_ready(&env, cx);
    type_slowly(cx, "SELECT * FROM thi");
    assert_eq!(labels_of(&tab, cx), ["things"]);
}

#[gpui_kit::test]
fn spread_out_letters_suggest_a_table(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tab, cx) = open(&env, cx, "");
    catalog_ready(&env, cx);
    type_slowly(cx, "SELECT * FROM thngs");
    assert_eq!(labels_of(&tab, cx), ["things"]);
}

#[gpui_kit::test]
fn a_caret_move_or_a_paste_closes_the_list(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tab, cx) = open(&env, cx, "");
    catalog_ready(&env, cx);
    type_slowly(cx, "SELECT * FROM thi");
    cx.simulate_keystrokes("left");
    assert!(labels_of(&tab, cx).is_empty(), "moving left closed it");
    cx.simulate_keystrokes("right");
    assert!(labels_of(&tab, cx).is_empty(), "coming back doesn't reopen it");

    let (tab, cx) = open(&env, cx, "");
    catalog_ready(&env, cx);
    type_slowly(cx, "SELECT * FROM thi");
    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("ngs".into()));
    cx.simulate_keystrokes(&format!("{}-v", modifier()));
    assert!(labels_of(&tab, cx).is_empty(), "a paste closed it");
}

#[gpui_kit::test]
fn stepping_over_a_closing_paren_closes_the_list(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tab, cx) = open(&env, cx, "");
    catalog_ready(&env, cx);
    type_slowly(cx, "SELECT * FROM things WHERE coalesce(na");
    settle(cx, |cx| labels_of(&tab, cx).iter().any(|l| l == "name"));
    type_slowly(cx, ")");
    assert_eq!(text(&tab, cx), "SELECT * FROM things WHERE coalesce(na)");
    assert!(labels_of(&tab, cx).is_empty());
}

#[gpui_kit::test]
fn backspace_brings_the_list_back_after_a_typo(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tab, cx) = open(&env, cx, "");
    catalog_ready(&env, cx);
    type_slowly(cx, "SELECT * FROM thinx");
    assert!(labels_of(&tab, cx).is_empty());
    cx.simulate_keystrokes("backspace");
    settle(cx, |cx| labels_of(&tab, cx) == ["things"]);
}

#[gpui_kit::test]
fn a_name_may_start_with_any_letter(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tab, cx) = open(&env, cx, "");
    let provider = cx.update(|_, cx| tab.read(cx).completion.read(cx).provider()).unwrap();
    let trigger = |s: &str, cx: &mut VisualTestContext| cx.update(|_, cx| provider.is_completion_trigger(0, s, cx));
    assert!(trigger("é", cx) && trigger("_", cx) && trigger(".", cx));
    assert!(trigger(" ", cx), "a space asks too, for the join conditions after ON");
    assert!(!trigger(",", cx) && !trigger("=", cx) && !trigger("1", cx));
}

fn join_tables(env: &Env) {
    for sql in [
        "CREATE TABLE parents (id INTEGER PRIMARY KEY, name TEXT)",
        "CREATE TABLE kids (id INTEGER PRIMARY KEY, parent_id INTEGER REFERENCES parents (id))",
    ] {
        env.runtime.block_on(env.bar.execute_query(&env.connection.id, sql)).unwrap();
    }
}

fn columns_cached(env: &Env, tables: &[&str], cx: &mut VisualTestContext) {
    let id = env.connection.id.clone();
    settle(cx, |cx| {
        cx.update(|_, cx| {
            schema::get(cx, &id).is_some_and(|entry| tables.iter().all(|t| entry.columns("main", t).is_some()))
        })
    });
    cx.run_until_parked();
}

#[gpui_kit::test]
fn a_space_after_join_on_offers_the_foreign_key_join(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    enter_after_picking(cx);
    join_tables(&env);
    let line = "SELECT * FROM kids k JOIN parents p ON ";
    let (tab, cx) = open(&env, cx, "");
    wait_for_table(&env, "kids", cx);
    type_slowly(cx, line);
    settle(cx, |cx| labels_of(&tab, cx) == ["k.parent_id = p.id"]);
    cx.simulate_keystrokes("tab");
    assert_eq!(text(&tab, cx), format!("{line}k.parent_id = p.id"));

    let (tab, cx) = open(&env, cx, "");
    wait_for_table(&env, "kids", cx);
    type_slowly(cx, line);
    settle(cx, |cx| !labels_of(&tab, cx).is_empty());
    cx.simulate_keystrokes("enter");
    assert_eq!(text(&tab, cx), format!("{line}\n"), "Enter still ends the line");

    let (tab, cx) = open(&env, cx, "");
    wait_for_table(&env, "kids", cx);
    type_slowly(cx, "SELECT * FROM things t JOIN parents p ON ");
    columns_cached(&env, &["things", "parents"], cx);
    assert!(labels_of(&tab, cx).is_empty(), "no foreign key, no list: {:?}", labels_of(&tab, cx));
}

#[gpui_kit::test]
fn enter_ends_the_line_unless_a_row_was_picked(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    enter_after_picking(cx);
    for line in [
        "SELECT * FROM things",
        "SELECT * FROM thin",
        "SELECT * FROM things ORDER BY id DESC",
        "SELECT * FROM things u",
        "SELECT * FROM things WHERE coalesce(na)",
    ] {
        let (tab, cx) = open(&env, cx, "");
        catalog_ready(&env, cx);
        type_slowly(cx, line);
        cx.simulate_keystrokes("enter");
        assert_eq!(text(&tab, cx), format!("{line}\n"));
    }
}

#[gpui_kit::test]
fn tab_arrows_or_ctrl_space_take_the_suggestion(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    enter_after_picking(cx);
    let (tab, cx) = open(&env, cx, "");
    catalog_ready(&env, cx);
    type_slowly(cx, "SELECT * FROM thin");
    cx.simulate_keystrokes("tab");
    assert_eq!(text(&tab, cx), "SELECT * FROM things");

    let (tab, cx) = open(&env, cx, "");
    catalog_ready(&env, cx);
    type_slowly(cx, "SELECT * FROM thin");
    cx.simulate_keystrokes("down enter");
    assert_eq!(text(&tab, cx), "SELECT * FROM things", "picked with the arrows");

    let (tab, cx) = open(&env, cx, "");
    catalog_ready(&env, cx);
    type_slowly(cx, "SELECT * FROM thi");
    cx.simulate_keystrokes("down");
    type_slowly(cx, "n");
    cx.simulate_keystrokes("enter");
    assert_eq!(text(&tab, cx), "SELECT * FROM thin\n", "typing after the arrows unpicks");

    let (tab, cx) = open(&env, cx, "");
    catalog_ready(&env, cx);
    type_slowly(cx, "SELECT * FROM thin");
    cx.simulate_keystrokes("escape ctrl-space");
    settle(cx, |cx| labels_of(&tab, cx) == ["things"]);
    cx.simulate_keystrokes("enter");
    assert_eq!(text(&tab, cx), "SELECT * FROM things", "Ctrl+Space lists take Enter");
}

#[gpui_kit::test]
fn keys_the_list_cant_use_reach_the_editor(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    enter_after_picking(cx);
    let (tab, cx) = open(&env, cx, "");
    catalog_ready(&env, cx);
    type_slowly(cx, "SELECT * FROM thi");
    cx.simulate_keystrokes("space tab");
    assert!(!text(&tab, cx).contains("things"), "{:?}", text(&tab, cx));

    let (tab, cx) = open(&env, cx, "");
    catalog_ready(&env, cx);
    type_slowly(cx, "SELECT * FROM thi");
    cx.simulate_keystrokes("n tab");
    assert_eq!(text(&tab, cx), "SELECT * FROM things", "a list one key behind replaces the whole word");

    let (tab, cx) = open(&env, cx, "");
    catalog_ready(&env, cx);
    type_slowly(cx, "SELECT * FROM thi");
    cx.simulate_keystrokes(&format!("{}-z enter", modifier()));
    let after = text(&tab, cx);
    assert!(after.ends_with('\n') && !after.contains("things"), "undo then Enter: {after:?}");

    let (tab, cx) = open(&env, cx, "");
    catalog_ready(&env, cx);
    type_slowly(cx, "SELECT * FROM thi");
    cx.simulate_keystrokes("shift-left shift-left");
    type_slowly(cx, "u");
    cx.simulate_keystrokes("enter");
    assert_eq!(text(&tab, cx), "SELECT * FROM tu\n", "typing over a selection");
}

#[gpui_kit::test]
fn accepting_a_suggestion_leaves_the_list_closed(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tab, cx) = open(&env, cx, "");
    catalog_ready(&env, cx);
    type_slowly(cx, "SELECT * FROM thing");
    cx.simulate_keystrokes("tab");
    assert_eq!(text(&tab, cx), "SELECT * FROM things");
    assert!(labels_of(&tab, cx).is_empty(), "{:?}", labels_of(&tab, cx));
}

#[gpui_kit::test]
fn a_preview_shows_its_suggestions(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tab, cx) = open(&env, cx, "SELECT 1");
    catalog_ready(&env, cx);
    let completion = cx.update(|_, cx| tab.read(cx).completion());
    cx.update(|window, cx| completion.update(cx, |this, cx| this.preview("SELECT * FROM thi", window, cx)));
    settle(cx, |cx| labels_of(&tab, cx) == ["things"]);
}

fn caret_left(tab: &Entity<QueryTab>, cx: &mut VisualTestContext) -> f32 {
    cx.update(|_, cx| {
        let state = tab.read(cx).editor.read(cx);
        f32::from(state.range_to_bounds(&(state.cursor()..state.cursor())).unwrap().left())
    })
}

#[gpui_kit::test]
fn the_list_follows_the_cursor(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tab, cx) = open(&env, cx, "");
    catalog_ready(&env, cx);
    let left = |cx: &mut VisualTestContext| f32::from(cx.debug_bounds("completion").expect("list drawn").left());
    type_slowly(cx, "SELECT * FROM t");
    let (first, caret) = (left(cx), caret_left(&tab, cx));
    assert!((first - caret).abs() < 1., "{first} vs caret at {caret}");
    type_slowly(cx, "hin");
    let (moved, caret) = (left(cx), caret_left(&tab, cx));
    assert!((moved - caret).abs() < 1. && moved > first, "{moved} vs caret at {caret}, from {first}");
}

#[gpui_kit::test]
fn by_default_enter_takes_a_suggestion_that_changes_the_text(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    join_tables(&env);
    for (line, after) in [
        ("SELECT * FROM thin", "SELECT * FROM things"),
        ("SELECT * FROM things", "SELECT * FROM things\n"),
        ("select * from things order by id desc", "select * from things order by id desc\n"),
        ("SELECT * FROM kids k JOIN parents p ON ", "SELECT * FROM kids k JOIN parents p ON k.parent_id = p.id"),
    ] {
        let (tab, cx) = open(&env, cx, "");
        wait_for_table(&env, "kids", cx);
        type_slowly(cx, line);
        settle(cx, |cx| !labels_of(&tab, cx).is_empty());
        assert!(cx.debug_bounds("completion-tab-hint").is_none(), "no Tab hint after {line:?}");
        cx.simulate_keystrokes("enter");
        assert_eq!(text(&tab, cx), after, "Enter after {line:?}");
    }
}

#[gpui_kit::test]
fn every_frame_draws_the_list_at_the_cursor(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tab, cx) = open(&env, cx, "");
    catalog_ready(&env, cx);
    type_slowly(cx, "SELECT * FROM thi");
    crate::completion::take_placements();
    cx.update(|window, cx| crate::theme::set_editor_font_size(18., window, cx));
    cx.run_until_parked();
    let want = caret_left(&tab, cx);
    let placed: Vec<f32> = crate::completion::take_placements().into_iter().map(f32::from).collect();
    assert!(
        !placed.is_empty() && placed.iter().all(|x| (x - want).abs() < 1.),
        "placed at {placed:?}, caret at {want}"
    );
}

#[gpui_kit::test]
fn the_tab_hint_shows_until_enter_would_take_the_row(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    enter_after_picking(cx);
    let (_tab, cx) = open(&env, cx, "");
    catalog_ready(&env, cx);
    type_slowly(cx, "SELECT * FROM thin");
    assert!(cx.debug_bounds("completion-tab-hint").is_some());
    cx.simulate_keystrokes("down");
    cx.update(|window, cx| window.draw(cx).clear(cx));
    assert!(cx.debug_bounds("completion-tab-hint").is_none());
}

// Past 20 entries GPUI Kit caps a menu at half the window and squeezes its rows; the database picker keeps them.
#[gpui_kit::test]
fn a_long_database_picker_keeps_its_row_height(cx: &mut TestAppContext) {
    use barsql_core::{ConnectionConfig, DatabaseInfo, DriverType};
    use gpui_kit::Role;
    use gpui_kit::test::TestQueryExt as _;

    let env = Env::new(cx);
    let connection =
        ConnectionConfig { driver: DriverType::Postgres, show_all_databases: true, ..env.connection.clone() };
    let databases: Vec<_> =
        (1..=25).map(|n| DatabaseInfo { name: format!("db_{n:02}"), can_connect: true, system: false }).collect();
    cx.update(|cx| crate::database_pane::keep_list(&connection.id, &databases, cx));
    let tab = EditorTab { id: new_tab_id(), connection_id: connection.id.clone(), ..Default::default() };
    let (_tab, cx) = crate::test_support::in_root(cx, |window, cx| QueryTab::new(tab, connection, window, cx));
    cx.update(|window, cx| window.draw(cx).clear(cx));
    let picker = cx.debug_bounds("tab-database").expect("the picker is drawn").center();
    cx.simulate_click(picker, Modifiers::none());
    cx.update(|window, cx| window.draw(cx).clear(cx));
    let (tall, items) = cx.update(|window, _| (window.rem_size() * 1.625, window.find_all_by_role(Role::MenuItem)));
    assert_eq!(items.len(), 25);
    let heights: Vec<_> = items.iter().map(|item| item.bounds().size.height).collect();
    assert!(heights.iter().all(|height| *height >= tall - px(1.)), "rows of {tall:?}: {heights:?}");
}
