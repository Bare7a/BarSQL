use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use barsql_app::update::{Asset, Release, Staged};
use barsql_core::{ConnectionConfig, Value};
use barsql_io::ExportFormat;
use gpui_kit::{Entity, Modifiers, ScrollDelta, ScrollEvent, TestAppContext, point, px};

use super::driver::{Driver, open, open_with};
use crate::actions::{PrevTab, Quit};
use crate::dialogs::Asked;
use crate::query_tab::TxnState;
use crate::results::ResultStatus;
use crate::status_bar::AiAccess;
use crate::status_bar::server::Detail;
use crate::update_dialog::{self, UpdateDialog, UpdateState};
use crate::workspace::QuitRequests;

#[gpui_kit::test]
fn a_simple_query_shows_its_row(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    app.run("SELECT 1 AS one;");
    assert_eq!(app.cell(0, 0).as_deref(), Some("1"));
}

#[gpui_kit::test]
fn two_statements_fill_two_result_tabs_to_switch_between(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    app.run("SELECT 1 AS a; SELECT 2 AS b;");
    assert_eq!(app.result_tabs(), 2);
    app.click("result-tab-0");
    assert_eq!(app.cell(0, 0).as_deref(), Some("1"));
    app.click("result-tab-1");
    assert_eq!(app.cell(0, 0).as_deref(), Some("2"));
}

#[gpui_kit::test]
fn run_takes_only_the_selected_statement(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    app.set_sql("SELECT 1 AS first;\nSELECT 7 AS sel;");
    app.keys(if cfg!(target_os = "macos") { "cmd-down shift-home" } else { "ctrl-end shift-home" });
    app.click("run");
    app.wait_idle();
    assert_eq!(app.result_tabs(), 1);
    assert_eq!(app.cell(0, 0).as_deref(), Some("7"));
}

#[gpui_kit::test]
fn run_with_nothing_selected_takes_the_statement_at_the_caret(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    app.set_sql("SELECT 1 AS first;\nSELECT 7 AS second;\nSELECT 9 AS third;");
    select(&mut app, 25..25);
    app.keys("mod-enter");
    app.wait_idle();
    assert_eq!(app.result_tabs(), 1);
    assert_eq!(app.cell(0, 0).as_deref(), Some("7"));
    // The editor menu's first item does the same.
    select(&mut app, 45..45);
    app.input_menu("query-editor", 0);
    app.wait_idle();
    assert_eq!(app.cell(0, 0).as_deref(), Some("9"));
}

#[gpui_kit::test]
fn the_toolbar_runs_the_statement_at_the_caret_or_all(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    app.set_sql("SELECT 1 AS first;\nSELECT 7 AS second;");
    select(&mut app, 25..25);
    app.click("run");
    app.wait_idle();
    assert_eq!((app.result_tabs(), app.cell(0, 0).as_deref()), (1, Some("7")));
    app.click("run-all");
    app.wait_idle();
    assert_eq!(app.result_tabs(), 2);
}

#[gpui_kit::test]
fn the_editors_right_click_menu_selects_all(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    app.set_sql("SELECT 1 AS first;\nSELECT 2 AS second;");
    app.cx.update(|_, cx| cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("x".into())));
    // Run statement, Run all, Explain, Relational algebra, Open in builder, Go to definition, Change all occurrences,
    // Toggle comment, Format SQL, Cut, Copy, Paste, Find, Replace, then Select all. SQLite has no Explain analyze.
    app.input_menu("query-editor", 14);
    let tab = app.tab();
    let selected = app.cx.update(|_, cx| tab.read(cx).editor().read(cx).selected_text().to_string());
    assert_eq!(selected, "SELECT 1 AS first;\nSELECT 2 AS second;");
}

#[gpui_kit::test]
fn vs_code_line_commands_edit_the_current_line(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    app.set_sql("one\ntwo\nthree");
    let tab = app.tab();
    let editor = app.cx.update(|_, cx| tab.read(cx).editor());
    let caret = |app: &mut super::driver::Driver, at: usize| {
        app.cx.update(|_, cx| editor.update(cx, |state, cx| state.set_selected_range(at..at, cx)))
    };
    caret(&mut app, 5);
    app.keys("alt-down");
    assert_eq!(app.sql(), "one\nthree\ntwo");
    app.keys("alt-up");
    assert_eq!(app.sql(), "one\ntwo\nthree");
    app.keys("shift-alt-down");
    assert_eq!(app.sql(), "one\ntwo\ntwo\nthree");
    app.keys("mod-shift-k");
    assert_eq!(app.sql(), "one\ntwo\nthree");
    app.keys("mod-/");
    assert_eq!(app.sql(), "one\ntwo\n-- three");
    app.keys("mod-/");
    assert_eq!(app.sql(), "one\ntwo\nthree");
    caret(&mut app, 5);
    app.keys("mod-x");
    assert_eq!(app.sql(), "one\nthree");
    let copied = app.cx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()));
    assert_eq!(copied.as_deref(), Some("two\n"));
    app.keys("mod-d");
    let selected = app.cx.update(|_, cx| editor.read(cx).selected_text().to_string());
    assert_eq!(selected, "three");
    caret(&mut app, 6);
    app.keys("mod-v");
    assert_eq!(app.sql(), "one\ntwo\nthree", "a cut line pastes above the caret's line");
    assert_eq!(app.cx.update(|_, cx| editor.read(cx).cursor()), 10, "the caret keeps its place");
    caret(&mut app, 1);
    app.keys("mod-c mod-v");
    assert_eq!(app.sql(), "one\none\ntwo\nthree");
    assert_eq!(app.cx.update(|_, cx| editor.read(cx).cursor()), 5);
    app.cx.update(|_, cx| cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("X".into())));
    caret(&mut app, 0);
    app.keys("mod-v");
    assert_eq!(app.sql(), "Xone\none\ntwo\nthree", "other text pastes at the caret");
}

fn select(app: &mut super::driver::Driver, range: std::ops::Range<usize>) {
    let tab = app.tab();
    app.cx.update(|_, cx| tab.read(cx).editor().update(cx, |state, cx| state.set_selected_range(range, cx)));
    app.cx.run_until_parked();
}

// As in VS Code, Ctrl+Backspace and Ctrl+Delete stop at a line break, so blank lines don't take a word with them.
#[gpui_kit::test]
fn word_deletes_stop_at_line_breaks(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    let word = if cfg!(target_os = "macos") { "alt" } else { "ctrl" };
    let (back, forward) = (format!("{word}-backspace"), format!("{word}-delete"));
    app.set_sql("SELECT 1;\n  \n\t\n");
    select(&mut app, 15..15);
    for left in ["SELECT 1;\n  \n\t", "SELECT 1;\n  \n", "SELECT 1;\n  ", "SELECT 1;\n", "SELECT 1;", "SELECT 1"] {
        app.keys(&back);
        assert_eq!(app.sql(), left);
    }
    app.keys("mod-z");
    let tab = app.tab();
    let editor = app.cx.update(|_, cx| tab.read(cx).editor());
    assert_eq!(app.sql(), "SELECT 1;");
    assert_eq!(app.cx.update(|_, cx| editor.read(cx).selected_range()), 9..9, "undo puts the caret back");

    app.set_sql("SELECT 1\n\n    FROM t");
    select(&mut app, 8..8);
    app.keys(&forward);
    assert_eq!(app.sql(), "SELECT 1\n    FROM t");
    app.keys(&forward);
    assert_eq!(app.sql(), "SELECT 1FROM t", "the next line's indent goes with its line break");

    select(&mut app, 7..8);
    app.keys(&back);
    assert_eq!(app.sql(), "SELECT FROM t", "a selection goes as it is");
    app.keys("mod-f");
    app.type_text("a b");
    app.keys(&back);
    assert_eq!(app.sql(), "SELECT FROM t", "the find box keeps it");
}

// As in VS Code, Ctrl+Backspace in a pair the editor just closed deletes the pair, as Backspace does.
#[gpui_kit::test]
fn ctrl_backspace_inside_an_empty_pair_deletes_both(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    let back = if cfg!(target_os = "macos") { "alt-backspace" } else { "ctrl-backspace" };
    app.set_sql("SELECT ");
    select(&mut app, 7..7);
    for (open, closed) in [("(", "SELECT ()"), ("'", "SELECT ''"), ("[", "SELECT []")] {
        app.type_text(open);
        assert_eq!(app.sql(), closed);
        app.keys(back);
        assert_eq!(app.sql(), "SELECT ");
    }
}

// As in VS Code, undo puts the caret back, so the next key doesn't replace the lines it brought back.
#[gpui_kit::test]
fn undoing_a_line_command_puts_the_caret_back(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    let tab = app.tab();
    let editor = app.cx.update(|_, cx| tab.read(cx).editor());
    for keys in ["alt-down", "alt-up", "shift-alt-down", "mod-shift-k", "mod-/", "mod-x", "mod-c mod-v"] {
        app.set_sql("one\ntwo\nthree");
        select(&mut app, 5..5);
        app.keys(keys);
        app.keys("mod-z");
        assert_eq!(app.sql(), "one\ntwo\nthree", "{keys}");
        assert_eq!(app.cx.update(|_, cx| editor.read(cx).selected_range()), 5..5, "{keys}");
    }
}

// The older clipboard keys do what Ctrl+X, C and V do, which stay the ones the menus show.
#[cfg(not(target_os = "macos"))]
#[gpui_kit::test]
fn the_insert_and_delete_keys_take_whole_lines(cx: &mut TestAppContext) {
    use crate::actions::keystroke_label;
    use crate::editor_commands::{CopyLine, CutLine, PasteLine};

    let mut app = open(cx);
    app.connect();
    app.set_sql("one\ntwo\nthree");
    select(&mut app, 5..5);
    app.keys("shift-delete");
    assert_eq!(app.sql(), "one\nthree");
    app.keys("shift-insert");
    assert_eq!(app.sql(), "one\ntwo\nthree", "a cut line pastes above the caret's line");
    select(&mut app, 1..1);
    app.keys("ctrl-insert shift-insert");
    assert_eq!(app.sql(), "one\none\ntwo\nthree");
    select(&mut app, 0..2);
    app.keys("shift-delete");
    assert_eq!(app.sql(), "e\none\ntwo\nthree", "a selection goes alone");

    let tab = app.tab();
    let shown = app.cx.update(|window, cx| {
        let focus = gpui_kit::Focusable::focus_handle(tab.read(cx).editor().read(cx), cx);
        let actions: [&dyn gpui_kit::Action; 3] = [&CutLine, &CopyLine, &PasteLine];
        actions.map(|action| {
            let binding = window.highest_precedence_binding_for_action_in(action, &focus).expect("bound");
            keystroke_label(&binding.keystrokes()[0])
        })
    });
    assert_eq!(shown, ["Ctrl+X", "Ctrl+C", "Ctrl+V"]);
}

// The find box is inside the editor's key context, but the line commands are the editor's alone.
#[gpui_kit::test]
fn the_find_box_keeps_its_own_keys(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    app.set_sql("one\ntwo");
    select(&mut app, 1..1);
    app.keys("mod-f");
    app.type_text("zz");
    app.keys("mod-shift-k alt-down mod-/ mod-d mod-l");
    assert_eq!(app.sql(), "one\ntwo");
    app.keys("mod-a mod-x");
    let cut = app.cx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()));
    assert_eq!(cut.as_deref(), Some("zz"), "the find box cut its own text");
    assert_eq!(app.sql(), "one\ntwo");
}

#[gpui_kit::test]
fn select_next_occurrence_adds_a_cursor_on_each_whole_word_match(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    app.set_sql("SELECT id, user_id FROM t WHERE id > 1 OR ID < 9 AND id <> 4");
    select(&mut app, 8..8);
    // The first press selects the word, then each adds the next one. The last wraps round to it and adds nothing.
    app.keys("mod-d mod-d mod-d mod-d");
    app.type_text("uid");
    assert_eq!(app.sql(), "SELECT uid, user_id FROM t WHERE uid > 1 OR ID < 9 AND uid <> 4");
}

#[gpui_kit::test]
fn selected_text_is_found_anywhere_in_any_case(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    app.set_sql("id user_id ID");
    select(&mut app, 0..2);
    app.keys("mod-shift-l");
    app.type_text("k");
    assert_eq!(app.sql(), "k user_k k");
    app.set_sql("id user_id ID");
    select(&mut app, 0..2);
    app.keys("mod-d");
    app.type_text("k");
    assert_eq!(app.sql(), "k user_k ID");
}

#[gpui_kit::test]
fn occurrences_can_be_skipped_taken_back_and_dropped(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    app.set_sql("a b a b a b a");
    select(&mut app, 0..0);
    // Add the second a, swap it for the third, add the fourth, then take that back.
    app.keys("mod-d mod-d mod-k mod-d mod-d mod-u");
    app.type_text("X");
    assert_eq!(app.sql(), "X b a b X b a");
    app.set_sql("a a a");
    select(&mut app, 0..0);
    app.keys("mod-d mod-d mod-d escape");
    // Escape left the first a selected, so the next press starts over from it.
    app.keys("mod-d");
    app.type_text("X");
    assert_eq!(app.sql(), "X X a");
}

// Ctrl+Backspace and Ctrl+Delete act at every caret by the same rules as at one, and undo in one step.
#[gpui_kit::test]
fn word_deletes_act_at_every_caret(cx: &mut TestAppContext) {
    use gpui_kit::component::input::{DeleteToNextWordEnd, DeleteToPreviousWordStart};

    let mut app = open(cx);
    app.connect();
    app.set_sql("one two\nthree four");
    let tab = app.tab();
    let add_caret = |app: &mut super::driver::Driver, at: usize| {
        app.cx.update(|_, cx| tab.read(cx).editor().update(cx, |state, cx| state.add_selection(at..at, cx)));
    };
    let carets = |app: &mut super::driver::Driver| app.cx.update(|_, cx| tab.read(cx).editor().read(cx).selections());
    select(&mut app, 7..7);
    add_caret(&mut app, 18);
    app.dispatch(DeleteToPreviousWordStart);
    assert_eq!(app.sql(), "one \nthree ");
    assert_eq!(carets(&mut app), [(4..4, false), (11..11, false)]);
    app.type_text("X");
    app.keys("mod-z");
    assert_eq!(app.sql(), "one \nthree ");
    app.keys("mod-z");
    assert_eq!(app.sql(), "one two\nthree four", "one undo step for both deletions");
    assert_eq!(carets(&mut app), [(7..7, false), (18..18, false)], "undo puts the carets back");
    // The caret at the end has nothing to delete, and stays.
    select(&mut app, 18..18);
    add_caret(&mut app, 0);
    app.dispatch(DeleteToNextWordEnd);
    assert_eq!(app.sql(), " two\nthree four");
    assert_eq!(carets(&mut app), [(15..15, false), (0..0, false)]);
    app.keys("mod-z");
    assert_eq!(carets(&mut app), [(18..18, false), (0..0, false)]);
}

// A cursor added by hand, as Alt+click adds one, stays when an occurrence is skipped, and the status bar counts it.
#[gpui_kit::test]
fn occurrence_commands_keep_a_cursor_added_by_hand(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    app.set_sql("a b a b a b a");
    select(&mut app, 0..1);
    let tab = app.tab();
    app.cx.update(|_, cx| {
        let editor = tab.read(cx).editor();
        editor.update(cx, |state, cx| state.add_selection(2..3, cx));
    });
    // Add the next a, then swap it for the one after.
    app.keys("mod-d mod-k mod-d");
    assert_eq!(app.cx.update(|_, cx| tab.read(cx).caret(cx)).selections, 3);
    app.type_text("X");
    assert_eq!(app.sql(), "X X a b X b a");
}

#[gpui_kit::test]
fn the_status_bar_follows_the_caret_and_the_selections(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    app.set_sql("SELECT 1;\nSELECT id, id FROM t;");
    let tab = app.tab();
    let caret = |app: &mut super::driver::Driver| app.cx.update(|_, cx| tab.read(cx).caret(cx));
    select(&mut app, 17..17);
    let at = caret(&mut app);
    assert_eq!((at.line, at.column, at.selected, at.selections), (2, 8, 0, 1));
    select(&mut app, 10..16);
    assert_eq!(caret(&mut app).selected, 6);
    select(&mut app, 18..18);
    app.keys("mod-d mod-d");
    assert_eq!(caret(&mut app).selections, 2, "Select Next Occurrence added a second");
}

#[gpui_kit::test]
fn the_word_at_the_caret_is_marked_wherever_it_stands(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    let sql = "SELECT id, user_id FROM t WHERE id > 1 OR ID < 9";
    app.set_sql(sql);
    let tab = app.tab();
    let marks = |app: &mut super::driver::Driver| {
        app.pause();
        app.cx.update(|_, cx| tab.read(cx).occurrence_marks(cx))
    };
    let at = |needle: &str, nth: usize| {
        let start = sql.match_indices(needle).nth(nth).unwrap().0;
        start..start + needle.len()
    };
    assert!(marks(&mut app).is_empty(), "nothing is marked before the caret moves");
    // Whole words in the same case, the one at the caret too. Not user_id's or ID.
    select(&mut app, 9..9);
    assert_eq!(marks(&mut app), vec![at("id", 0), at("id", 2)]);
    // Selected text is marked wherever else it appears, in any case and inside other words.
    select(&mut app, at("id", 0));
    assert_eq!(marks(&mut app), vec![at("id", 1), at("id", 2), at("ID", 0)]);
    // Typing clears the marks until the caret moves again.
    select(&mut app, 9..9);
    app.type_text("x");
    assert!(marks(&mut app).is_empty());
    select(&mut app, 0..0);
    assert_eq!(marks(&mut app), vec![0..6], "a word found once is still marked");
}

#[gpui_kit::test]
fn marks_follow_what_select_next_occurrence_will_pick(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    app.set_sql("id user_id id");
    select(&mut app, 0..0);
    app.keys("mod-d");
    app.pause();
    let tab = app.tab();
    let marks = app.cx.update(|_, cx| tab.read(cx).occurrence_marks(cx));
    assert_eq!(marks, vec![11..13], "whole words only, as the next press will add");
}

// The editor draws tabs too narrowly to show them, so Text copies from the results line up in columns there.
#[gpui_kit::test]
fn a_text_copy_of_results_pastes_into_the_editor_in_columns(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    app.run("SELECT 1 AS id, 'Ann' AS name, NULL AS note UNION ALL SELECT 22, 'Bartholomew', 'x';");
    app.cx.update(|_, cx| crate::grid::set_copy_format(ExportFormat::Text, cx));
    let grid = app.grid().expect("a grid");
    let at = app.grid_point(&grid, |grid| grid.cell_point(0, 0));
    app.click_at(at, Modifiers::none());
    app.keys("mod-a mod-c");
    let copied = app.cx.read_from_clipboard().and_then(|item| item.text());
    assert_eq!(copied.as_deref(), Some("1\tAnn\t\n22\tBartholomew\tx"), "other apps get tabs");
    app.set_sql("");
    app.keys("mod-v");
    assert_eq!(app.sql(), "1   Ann\n22  Bartholomew  x");
}

// On Linux GPUI Kit's own keys duplicate the line, so VS Code's Ctrl+Shift+Down is used there.
#[gpui_kit::test]
fn a_cursor_added_below_types_on_both_lines(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    app.set_sql("ab\ncd");
    app.keys(if cfg!(target_os = "macos") {
        "cmd-alt-down"
    } else if cfg!(target_os = "windows") {
        "ctrl-alt-down"
    } else {
        "ctrl-shift-down"
    });
    app.type_text("X");
    assert_eq!(app.sql(), "Xab\nXcd");
}

// The card says what failed, so the status bar doesn't repeat it.
#[gpui_kit::test]
fn a_failing_query_shows_its_error_card(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    app.run("SELECT * FROM definitely_missing_table_e2e;");
    let error = app.error().expect("an error card");
    assert!(error.message.contains("definitely_missing_table_e2e"), "{}", error.message);
    assert!(error.info.is_some());
    assert_eq!(app.status_bar().live, None);
}

// The status bar speaks for what has the focus: the editor's caret, or the grid's selection. Never both.
#[gpui_kit::test]
fn the_status_bar_follows_the_focus(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    app.run("SELECT 1 AS n UNION ALL SELECT 2;");
    let shown = |app: &mut Driver| {
        let status = app.status_bar();
        (status.caret.is_some(), status.aggregate.is_some())
    };
    let tab = app.tab();
    let focus_editor =
        |app: &mut Driver| app.cx.update(|window, cx| tab.update(cx, |tab, cx| tab.focus_editor(window, cx)));
    focus_editor(&mut app);
    assert_eq!(shown(&mut app), (true, false), "the editor");
    let grid = app.grid().expect("a grid");
    let header = app.grid_point(&grid, |grid| grid.header_point(0));
    app.click_at(header, Modifiers::none());
    assert_eq!(shown(&mut app), (false, true), "the grid");
    focus_editor(&mut app);
    assert_eq!(shown(&mut app), (true, false), "the editor again, though the column is still selected");
}

// Only what's happening now. Once a query is done, the results say how it went.
#[gpui_kit::test]
fn the_status_bar_shows_a_query_only_while_it_runs(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    assert_eq!(app.status_bar().live, None, "no Ready");
    app.run("SELECT 1;");
    assert_eq!(app.status_bar().live, None, "no row count, the results header has it");
    app.set_sql("WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n) SELECT count(*) FROM n;");
    app.dispatch(crate::actions::RunAll);
    let live = app.status_bar().live.expect("a running query").to_string();
    assert!(live.starts_with("Running"), "{live}");
    app.click("stop");
    app.wait_idle();
    assert_eq!(app.status_bar().live, None);
}

// Ctrl+G asks for a line, or a line and a column, as VS Code's Go to Line does. So does a click on the caret's place.
#[gpui_kit::test]
fn go_to_line_moves_the_caret(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    app.set_sql("SELECT 1;\nSELECT 2;\nSELECT 3;");
    let tab = app.tab();
    let caret = |app: &mut Driver| {
        let at = app.cx.update(|_, cx| tab.read(cx).caret(cx));
        (at.line, at.column)
    };
    app.keys("ctrl-g");
    assert!(app.dialog_open(), "Ctrl+G asks for the line");
    app.type_text("3:4");
    app.keys("enter");
    assert_eq!(caret(&mut app), (3, 4));
    app.click("status-caret");
    app.type_text("99");
    app.keys("enter");
    assert_eq!(caret(&mut app), (3, 1), "a line past the end goes to the last one");
}

// The connection opens the switcher, and the chip saying it asks first opens its settings.
#[gpui_kit::test]
fn the_status_bar_connection_opens_the_switcher_and_its_chip_the_settings(cx: &mut TestAppContext) {
    let mut app = open_with(cx, |env| {
        let config = ConnectionConfig { confirm_changes: true, ..env.connection.clone() };
        env.runtime.block_on(env.bar.save_connection(config)).unwrap()
    });
    app.connect();
    app.click("status-connection");
    assert!(app.shown("connection-switcher-menu"));
    app.keys("escape");
    app.click("status-protected");
    assert!(app.dialog_open(), "the connection's settings");
}

// A thin moving line along the top of the results says a run is going, and goes when it ends.
#[gpui_kit::test]
fn a_running_query_draws_a_progress_line(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    assert!(!app.shown("run-progress"));
    app.set_sql("WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n) SELECT count(*) FROM n;");
    app.dispatch(crate::actions::RunAll);
    // Read before stopping: a run that never ends would keep the test from ending if it failed first.
    let running = app.shown("run-progress");
    app.click("stop");
    app.wait_idle();
    assert!(running, "drawn while the query runs");
    assert!(!app.shown("run-progress"));
}

// Stop in the status bar ends the run, as the toolbar's does.
#[gpui_kit::test]
fn the_status_bar_stops_a_running_query(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    app.set_sql("WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n) SELECT count(*) FROM n;");
    app.dispatch(crate::actions::RunAll);
    app.click("status-stop");
    app.wait_idle();
    assert_eq!(app.error().expect("a cancelled card").message.as_ref(), "Query cancelled.");
}

// The tab's connection and its engine. With no tab open, the sidebar's.
#[gpui_kit::test]
fn the_status_bar_names_the_connection_and_its_engine(cx: &mut TestAppContext) {
    let mut app = open(cx);
    // Seeding the test database connected it, and the tree's first load would connect it again.
    app.wait_schema();
    // The functions and round-trip loads that follow it connect too.
    app.wait_background();
    app.env.runtime.block_on(app.env.bar.disconnect(&app.connection.id));
    let connection = |app: &mut Driver| {
        let shown = app.status_bar().connection.expect("a connection");
        (shown.name.to_string(), shown.engine.to_string(), shown.connected)
    };
    assert_eq!(connection(&mut app), ("Local".into(), "SQLite".into(), false), "the sidebar's, not connected");
    app.connect();
    assert_eq!(connection(&mut app), ("Local".into(), "SQLite".into(), true));
}

// Once the server has answered, the version it runs takes the engine's place. Disconnected, the engine is back.
#[gpui_kit::test]
fn the_status_bar_names_the_server_version(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    app.wait_schema();
    let shown = |app: &mut Driver| app.status_bar().connection.expect("a connection");
    let connected = shown(&mut app);
    assert!(connected.product.as_deref().is_some_and(|p| p.starts_with("SQLite 3.")), "{:?}", connected.product);
    assert!(connected.details.iter().any(|d| matches!(d, Detail::Address(path) if path.ends_with("ui.db"))));
    app.wait_background();
    app.env.runtime.block_on(app.env.bar.disconnect(&app.connection.id));
    assert_eq!(shown(&mut app).product, None);
}

// The bar's ends show and hide the side panels, as View > Sidebar and View > JSON viewer do.
#[gpui_kit::test]
fn the_status_bar_toggles_the_side_panels(cx: &mut TestAppContext) {
    let mut app = open(cx);
    assert!(app.shown("sidebar") && app.status_bar().sidebar_open);
    app.click("status-toggle-sidebar");
    assert!(!app.shown("sidebar") && !app.status_bar().sidebar_open);
    app.click("status-toggle-sidebar");
    assert!(app.shown("sidebar"));
    assert!(!app.shown("json-panel"));
    app.click("status-toggle-json");
    assert!(app.shown("json-panel") && app.status_bar().json_open);
    app.click("status-toggle-json");
    assert!(!app.shown("json-panel"));
}

// The AI chip says the connection is shared over MCP, and opens its settings.
#[gpui_kit::test]
fn the_ai_chip_opens_the_connection_settings(cx: &mut TestAppContext) {
    let mut app = open_with(cx, |env| {
        let config = ConnectionConfig { mcp: true, mcp_changes: true, ..env.connection.clone() };
        env.runtime.block_on(env.bar.save_connection(config)).unwrap()
    });
    app.connect();
    assert_eq!(app.status_bar().ai, Some(AiAccess::Write));
    app.click("status-ai");
    assert!(app.dialog_open(), "the connection's settings");
}

// A read-only connection never lets assistants write, whatever its file says, so its chip doesn't claim they can.
#[gpui_kit::test]
fn a_read_only_connection_never_shows_ai_writes(cx: &mut TestAppContext) {
    let mut app = open_with(cx, |env| {
        let config = ConnectionConfig { read_only: true, mcp: true, mcp_changes: true, ..env.connection.clone() };
        env.runtime.block_on(env.bar.save_connection(config)).unwrap()
    });
    app.connect();
    assert_eq!(app.status_bar().ai, Some(AiAccess::Read));
}

#[gpui_kit::test]
fn a_stopped_query_is_reported_calmly_without_an_error_code(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    app.set_sql("WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n) SELECT count(*) FROM n;");
    app.dispatch(crate::actions::RunAll);
    assert!(app.shown("stop"));
    assert!(!app.shown("run") && !app.shown("run-all"), "Stop stands in for both");
    app.click("stop");
    app.wait_idle();
    let error = app.error().expect("a cancelled card");
    assert_eq!(error.message.as_ref(), "Query cancelled.");
    assert!(error.info.is_none(), "no code chip");
}

#[gpui_kit::test]
fn tabs_open_switch_and_close_from_the_keyboard(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    assert_eq!(app.titles().len(), 1);
    app.click("new-tab");
    assert_eq!((app.titles().len(), app.active()), (2, 1));
    app.keys("ctrl-shift-tab");
    assert_eq!(app.active(), 0);
    app.keys("ctrl-tab");
    assert_eq!(app.active(), 1);
    app.keys("mod-w");
    assert_eq!(app.titles().len(), 1);
}

// Keys skip a menu's disabled items, so the picks below count only the enabled ones.
#[gpui_kit::test]
fn a_tabs_menu_pins_closes_its_neighbours_and_duplicates(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    app.set_sql("SELECT 42;");
    app.keys("mod-t mod-t");
    assert_eq!(app.titles().len(), 3);
    // Close, Close others, Close to the right, Close all, then Pin tab.
    app.context_menu("editor-tab-0", 4);
    assert!(app.shown("unpin-tab-0"), "a pinned tab shows its pin");
    // Close others leaves the pinned tab.
    app.context_menu("editor-tab-1", 1);
    assert_eq!(app.titles().len(), 2);
    // Close, Close all.
    app.context_menu("editor-tab-1", 1);
    assert_eq!(app.titles().len(), 1, "the pinned tab stays");
    let _ = app.env.bar.flush_editor_session();
    let session = app.env.bar.editor_session();
    assert!(session.tabs[0].pinned, "the pin is saved");
    // Close, Reopen closed tab, Unpin tab, then Duplicate.
    app.context_menu("editor-tab-0", 3);
    assert_eq!(app.titles().len(), 2);
    assert_eq!(app.sql(), "SELECT 42;");
}

// A vertical wheel scrolls the strip sideways.
#[gpui_kit::test]
fn the_tab_strip_follows_the_active_tab_and_the_wheel(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    for _ in 0..19 {
        app.keys("mod-t");
    }
    let strip = app.bounds("editor-tabs").expect("the tab strip");
    let last = app.bounds("editor-tab-19").expect("the newest tab");
    assert!(last.left() >= strip.left() && last.right() <= strip.right(), "the newest tab is in view");
    assert!(app.bounds("editor-tab-0").unwrap().left() < strip.left(), "the first tab scrolled out");
    app.keys("ctrl-tab");
    let first = app.bounds("editor-tab-0").unwrap();
    assert!(first.left() >= strip.left(), "cycling round brings the first tab back");
    app.cx.simulate_event(ScrollEvent {
        position: strip.center(),
        delta: ScrollDelta::Pixels(point(px(0.), px(-200.))),
        modifiers: Modifiers::none(),
        ..Default::default()
    });
    assert!(app.bounds("editor-tab-0").unwrap().left() < first.left(), "the wheel scrolled the strip");
}

#[gpui_kit::test]
fn a_tab_closes_from_its_close_button(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    app.click("new-tab");
    assert_eq!(app.titles().len(), 2);
    app.click("close-tab-1");
    assert_eq!(app.titles().len(), 1);
}

#[gpui_kit::test]
fn open_tabs_that_cannot_be_saved_say_so_once(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    app.set_sql("");
    // Typing saves after a second's pause, and opening a tab saves at once, both off the UI thread.
    let landed = |app: &mut Driver| {
        let _ = app.env.bar.flush_editor_session();
        app.cx.run_until_parked();
    };
    let edit = |app: &mut Driver, text: &str| {
        app.type_text(text);
        app.cx.executor().advance_clock(Duration::from_secs(1));
        app.cx.run_until_parked();
        landed(app);
    };
    app.env.block_writes("editor_session.json");
    edit(&mut app, "1");
    let shown = app.error_toasts();
    assert!(shown.len() == 1 && shown[0].starts_with("Open tabs could not be saved"), "{shown:?}");
    edit(&mut app, "2");
    app.click("new-tab");
    landed(&mut app);
    assert_eq!(app.error_toasts().len(), 1, "once while saving keeps failing");
    app.env.unblock_writes("editor_session.json");
    edit(&mut app, "3");
    let saved: Vec<String> = app.env.bar.editor_session().tabs.into_iter().map(|tab| tab.sql).collect();
    assert_eq!(saved, ["12", "3"], "the next change saves what failed before");
    app.env.block_writes("editor_session.json");
    app.click("new-tab");
    landed(&mut app);
    assert_eq!(app.error_toasts().len(), 2, "again once a save got through in between");
}

#[gpui_kit::test]
fn the_toolbar_rolls_back_and_commits(cx: &mut TestAppContext) {
    let mut app = open(cx);
    let tab = app.connect();
    app.run("CREATE TABLE e2e_txn (id INTEGER PRIMARY KEY, name VARCHAR(50));");
    let in_txn = |app: &mut super::driver::Driver, expected: bool| {
        app.settle(|cx| cx.update(|_, cx| tab.read(cx).in_transaction() == expected));
    };

    app.click("begin-txn");
    in_txn(&mut app, true);
    assert!(app.shown("commit-txn"), "the transaction badge and its buttons");
    app.run("INSERT INTO e2e_txn (id, name) VALUES (1, 'temp');");
    assert!(matches!(app.status(), ResultStatus::Affected { count: 1, .. }));
    app.click("rollback-txn");
    in_txn(&mut app, false);
    assert!(!app.shown("commit-txn"));
    app.run("SELECT COUNT(*) FROM e2e_txn;");
    assert_eq!(app.cell(0, 0).as_deref(), Some("0"));

    app.click("begin-txn");
    in_txn(&mut app, true);
    app.run("INSERT INTO e2e_txn (id, name) VALUES (2, 'kept');");
    app.click("commit-txn");
    in_txn(&mut app, false);
    app.run("SELECT COUNT(*) FROM e2e_txn;");
    assert_eq!(app.cell(0, 0).as_deref(), Some("1"));
}

fn txn(app: &mut Driver) -> TxnState {
    let tab = app.tab();
    app.cx.update(|_, cx| tab.read(cx).txn_state())
}

// SQLite has one connection, which an open transaction holds, so the table is read only once it has ended.
#[gpui_kit::test]
fn a_batch_that_begins_or_commits_moves_the_transaction_badge(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    app.run("BEGIN; DELETE FROM things WHERE id > 10;");
    assert_eq!(txn(&mut app), TxnState::Active);
    assert!(app.shown("commit-txn") && !app.shown("begin-txn"), "the badge, with Commit and Rollback");
    app.run("DELETE FROM things WHERE id > 5; COMMIT;");
    assert_eq!(txn(&mut app), TxnState::Idle);
    assert!(app.shown("begin-txn") && !app.shown("commit-txn"));
    assert_eq!(app.query("SELECT count(*) FROM things")[0][0], Value::Int(5));

    app.run("BEGIN; INSERT INTO nope VALUES (1);");
    assert_eq!(txn(&mut app), TxnState::Error, "the statement after BEGIN failed");
    app.click("rollback-txn");
    let tab = app.tab();
    app.settle(|cx| cx.update(|_, cx| tab.read(cx).txn_state() == TxnState::Idle));
}

// A deferred foreign key fails the COMMIT, and SQLite keeps the transaction open, so Begin would fail.
#[gpui_kit::test]
fn a_failed_commit_keeps_the_transaction_badge(cx: &mut TestAppContext) {
    let mut app = open(cx);
    let tab = app.connect();
    app.seed(
        "CREATE TABLE parents (id INTEGER PRIMARY KEY);
         CREATE TABLE children (parent INTEGER REFERENCES parents (id) DEFERRABLE INITIALLY DEFERRED)",
    );
    app.click("begin-txn");
    app.settle(|cx| cx.update(|_, cx| tab.read(cx).in_transaction()));
    app.run("INSERT INTO children VALUES (42);");
    app.click("commit-txn");
    let results = app.results();
    app.settle(|cx| cx.update(|_, cx| results.read(cx).active_error().is_some()));
    assert_eq!(txn(&mut app), TxnState::Active);
    assert!(app.shown("commit-txn") && !app.shown("begin-txn"));
    app.click("rollback-txn");
    app.settle(|cx| cx.update(|_, cx| !tab.read(cx).in_transaction()));
    assert_eq!(app.query("SELECT count(*) FROM children")[0][0], Value::Int(0));
}

#[gpui_kit::test]
fn a_rollback_the_connection_forces_is_said(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    app.run("BEGIN; DELETE FROM things WHERE id > 10;");
    let (bar, connection) = (app.env.bar.clone(), app.env.connection.clone());
    let folder = bar.save_folder(barsql_app::ConnectionFolder { id: String::new(), name: "Work".into() }).unwrap();
    let moved = ConnectionConfig { folder_id: folder.id, ..connection.clone() };
    app.env.runtime.block_on(bar.save_connection(moved)).unwrap();
    app.pause();
    assert_eq!(txn(&mut app), TxnState::Active, "a folder is no reason to roll back");

    app.env.runtime.block_on(bar.disconnect(&connection.id));
    let said = |text: &String| text.contains("rolled back");
    app.settle(|cx| cx.update(|_, cx| crate::toast::messages(cx).iter().any(|(_, text)| said(text))));
    assert_eq!(txn(&mut app), TxnState::Idle);
}

#[gpui_kit::test]
fn closing_a_tab_with_an_open_transaction_asks_first(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    app.run("BEGIN; DELETE FROM things WHERE id > 10;");
    app.keys("mod-w");
    assert!(app.dialog_open(), "asks before rolling back");
    app.keys("escape");
    assert_eq!(app.titles().len(), 1);
    assert_eq!(txn(&mut app), TxnState::Active);

    app.keys("mod-t");
    // Close, Close others, Close to the right, then Close all.
    app.context_menu("editor-tab-0", 3);
    assert!(app.dialog_open(), "closing several tabs asks too");
    app.keys("escape");
    assert_eq!(app.titles().len(), 2);
    app.context_menu("editor-tab-0", 3);
    app.confirm_dialog();
    assert!(app.titles().is_empty());
    assert_eq!(app.query("SELECT count(*) FROM things")[0][0], Value::Int(3000), "rolled back");
}

fn quits(app: &mut Driver) -> usize {
    app.cx.update(|_, cx| cx.try_global::<QuitRequests>().map_or(0, |quits| quits.0))
}

#[gpui_kit::test]
fn quitting_with_an_open_transaction_asks_first(cx: &mut TestAppContext) {
    let mut app = open(cx);
    let tab = app.connect();
    // The close button quits on macOS, and elsewhere the window closes, which quits.
    app.dispatch(Quit);
    let closes = app.close_window();
    assert_eq!(closes, !cfg!(target_os = "macos"));
    let quit = quits(&mut app);
    assert_eq!(quit, if closes { 1 } else { 2 });
    assert!(!app.dialog_open());

    app.run("BEGIN; DELETE FROM things WHERE id > 10;");
    app.keys("mod-t");
    let titles = app.titles();
    app.dispatch(Quit);
    assert!(app.dialog_open(), "asks before rolling back");
    let asked = app.asked();
    assert_eq!(asked, ("Roll back and quit?".into(), Some(titles[0].clone())), "lists the tab with the transaction");
    app.dispatch(Quit);
    app.keys("escape");
    assert!(!app.dialog_open(), "Quit again didn't stack a second confirmation");

    assert!(!app.close_window(), "the window stays open");
    assert!(app.dialog_open(), "the close button asks too");
    app.keys("escape");
    assert_eq!(quits(&mut app), quit, "Cancel keeps the app running");
    assert_eq!(app.titles(), titles);
    assert_eq!(app.cx.update(|_, cx| tab.read(cx).txn_state()), TxnState::Active);
    app.dispatch(PrevTab);
    app.run("SELECT count(*) FROM things");
    assert_eq!(app.cell(0, 0).as_deref(), Some("10"), "the tab's transaction still holds its deletes");

    app.dispatch(Quit);
    app.confirm_dialog();
    assert_eq!(quits(&mut app), quit + 1);
}

// The real helper would start this test binary again, so every dialog gets this stand-in before any click.
fn staged_update(app: &mut Driver, handed: &Rc<RefCell<Vec<PathBuf>>>, dir: &Path) -> Entity<UpdateDialog> {
    let release = Release {
        version: "9.9.9".into(),
        name: "BarSQL v9.9.9".into(),
        notes: String::new(),
        html_url: String::new(),
        asset: Asset::default(),
        digest: None,
    };
    let ready = UpdateState::Ready(release, Staged { path: dir.join("BarSQL"), dir: dir.to_path_buf() });
    let dialog = app.cx.update(|window, cx| update_dialog::open_in(String::new(), Some(ready), window, cx));
    let handed = handed.clone();
    dialog.update(app.cx, |dialog, _| {
        dialog.set_apply(move |_, path, _| {
            handed.borrow_mut().push(path.to_path_buf());
            Ok(())
        })
    });
    dialog
}

#[gpui_kit::test]
fn restarting_for_an_update_with_an_open_transaction_asks_first(cx: &mut TestAppContext) {
    let mut app = open(cx);
    let tab = app.connect();
    let dir = tempfile::tempdir().unwrap();
    let handed: Rc<RefCell<Vec<PathBuf>>> = Rc::default();
    staged_update(&mut app, &handed, dir.path());
    app.click("update-restart");
    assert_eq!((handed.borrow().len(), quits(&mut app)), (1, 1));
    assert!(!app.cx.update(|_, cx| cx.has_global::<Asked>()), "nothing to ask about");
    app.keys("escape");

    app.run("BEGIN; DELETE FROM things WHERE id > 10;");
    app.keys("mod-t");
    let titles = app.titles();
    let dialog = staged_update(&mut app, &handed, dir.path());
    app.click("update-restart");
    assert!(app.shown("confirm-ok"), "asks before rolling back");
    let asked = app.asked();
    assert_eq!(asked, ("Roll back and quit?".into(), Some(titles[0].clone())), "lists the tab with the transaction");
    app.dispatch(Quit);
    app.keys("escape");
    // The update dialog under the confirmation gets focus back after GPUI Kit's close delay.
    app.pause();
    assert!(!app.shown("confirm-ok"), "Quit didn't stack a second confirmation");
    assert!(app.shown("update-restart"), "Cancel goes back to the update");
    assert!(matches!(app.cx.update(|_, cx| dialog.read(cx).state().clone()), UpdateState::Ready(..)));
    assert_eq!((handed.borrow().len(), quits(&mut app)), (1, 1), "Cancel keeps the app running");

    app.keys("enter");
    assert!(app.shown("confirm-ok"));
    assert_eq!(handed.borrow().len(), 1);
    app.keys("escape");
    app.pause();
    app.keys("escape");
    assert!(!app.dialog_open());
    assert_eq!(app.titles(), titles);
    assert_eq!(app.cx.update(|_, cx| tab.read(cx).txn_state()), TxnState::Active);
    app.dispatch(PrevTab);
    app.run("SELECT count(*) FROM things");
    assert_eq!(app.cell(0, 0).as_deref(), Some("10"), "the tab's transaction still holds its deletes");

    staged_update(&mut app, &handed, dir.path());
    app.click("update-restart");
    app.confirm_dialog();
    assert_eq!(*handed.borrow(), [dir.path().join("BarSQL"), dir.path().join("BarSQL")]);
    assert_eq!(quits(&mut app), 2);
}

#[cfg(target_os = "macos")]
#[gpui_kit::test]
fn the_docks_quit_asks_before_rolling_back(cx: &mut TestAppContext) {
    use crate::system_quit::{Reply, should_terminate};

    let mut app = open(cx);
    app.connect();
    let bar = app.env.bar.clone();
    let system = app.cx.update(|_, cx| cx.to_async());
    assert_eq!(should_terminate(&bar, &system), Reply::Now);
    app.cx.run_until_parked();
    assert!(!app.dialog_open());

    app.run("BEGIN; DELETE FROM things WHERE id > 10;");
    let titles = app.titles();
    assert!(!app.cx.update(|window, _| window.is_window_active()));
    assert_eq!(should_terminate(&bar, &system), Reply::Cancel);
    app.cx.run_until_parked();
    assert!(app.cx.update(|window, _| window.is_window_active()), "the window comes to the front");
    assert!(app.dialog_open(), "asks the way Quit does");
    let asked = app.asked().1;
    assert_eq!(asked, Some(titles[0].clone()));
    assert_eq!(should_terminate(&bar, &system), Reply::Cancel);
    app.cx.run_until_parked();
    app.keys("escape");
    assert!(!app.dialog_open(), "asking again didn't stack a second confirmation");
    assert_eq!(quits(&mut app), 0, "Cancel keeps the app running");
    assert!(bar.any_transaction_open(), "and the transaction open");

    assert_eq!(should_terminate(&bar, &system), Reply::Cancel);
    app.cx.run_until_parked();
    app.confirm_dialog();
    assert_eq!(quits(&mut app), 1);
    assert_eq!(should_terminate(&bar, &system), Reply::Now, "OK's quit goes through");
}

pub(super) fn suggestions(app: &mut super::driver::Driver) -> Vec<String> {
    let tab = app.tab();
    app.cx.update(|_, cx| tab.read(cx).completion().read(cx).labels(cx))
}

pub(super) fn suggest(app: &mut super::driver::Driver, sql: &str, expected: &str) -> Vec<String> {
    app.set_sql("");
    app.type_text(sql);
    app.keys("escape");
    assert!(suggestions(app).is_empty(), "Escape closed the menu");
    for _ in 0..50 {
        app.keys("ctrl-space");
        let labels = suggestions(app);
        if labels.iter().any(|label| label == expected) {
            return labels;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    panic!("no {expected:?} in {:?}", suggestions(app));
}

#[gpui_kit::test]
fn ctrl_space_suggests_keywords_for_a_prefix(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    let labels = suggest(&mut app, "SEL", "SELECT");
    assert!(!labels.is_empty());
}

#[gpui_kit::test]
fn completion_offers_a_table_its_columns_and_the_foreign_key_join(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.seed(
        "CREATE TABLE ac_parent (id INTEGER PRIMARY KEY, name TEXT);
         CREATE TABLE ac_child (id INTEGER PRIMARY KEY, parent_id INTEGER REFERENCES ac_parent (id))",
    );
    app.connect();
    app.refresh_schema();
    suggest(&mut app, "SELECT * FROM ac_par", "ac_parent");
    suggest(&mut app, "SELECT * FROM ac_parent WHERE na", "name");
    suggest(&mut app, "SELECT * FROM ac_parent JOIN ac_child ON ", "ac_child.parent_id = ac_parent.id");
}

#[gpui_kit::test]
fn the_suggestion_list_takes_the_arrow_keys_and_enter(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.seed("CREATE TABLE ac_parent (id INTEGER PRIMARY KEY); CREATE TABLE ac_child (id INTEGER PRIMARY KEY)");
    app.connect();
    app.refresh_schema();
    let labels = suggest(&mut app, "SELECT * FROM ac_", "ac_parent");
    app.keys("down down up enter");
    assert_eq!(app.sql(), format!("SELECT * FROM {}", labels[1]));
    assert!(suggestions(&mut app).is_empty(), "accepting closed the list");
    suggest(&mut app, "SELECT * FROM ac_", "ac_parent");
    app.click("query-editor");
    assert!(suggestions(&mut app).is_empty(), "a click in the editor closed the list");
}

// As in VS Code, undoing a suggestion puts the caret back after the word, so the next key doesn't replace it.
#[gpui_kit::test]
fn undoing_a_suggestion_leaves_the_typed_word_unselected(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    suggest(&mut app, "SEL", "SELECT");
    app.keys("tab");
    assert_ne!(app.sql(), "SEL");
    app.keys("mod-z");
    assert_eq!(app.sql(), "SEL");
    let tab = app.tab();
    assert_eq!(app.cx.update(|_, cx| tab.read(cx).editor().read(cx).selected_range()), 3..3);
}

// After overlay_scrollbars, the bar shows while the pointer is over the editor, and typing there keeps it.
#[gpui_kit::test]
fn the_editor_shows_its_bar_while_hovered(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    app.set_sql(&(0..200).map(|n| format!("SELECT {n};")).collect::<Vec<_>>().join("\n"));
    app.overlay_scrollbars();
    let frame = app.bounds("query-editor").expect("the editor is drawn");
    let track = point(frame.right() - px(8.), frame.center().y);
    let tab = app.tab();
    let top = |app: &mut Driver| app.cx.update(|_, cx| tab.read(cx).editor().read(cx).scroll_offset().y);
    let before = top(&mut app);
    app.hover_at(point(frame.left() - px(40.), frame.center().y));
    app.click_at(track, Modifiers::none());
    assert_eq!(top(&mut app), before, "away from the editor, its bar is hidden");
    app.hover_at(frame.center());
    app.keys("home");
    // A hover change seen while drawing shows on the frame after.
    app.draw();
    app.draw();
    app.click_at(track, Modifiers::none());
    assert!((top(&mut app) - before).abs() > px(200.), "hovering the editor shows its bar");
}

// `:name` placeholders ask for values before the run. Values are SQL, an empty one runs as NULL, and the next run
// offers the same values again.
#[gpui_kit::test]
fn placeholders_ask_for_values_and_remember_them(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    app.set_sql("SELECT :n + 1 AS v, :label IS NULL AS missing, ':skip' AS s;");
    app.keys("mod-enter");
    assert!(app.dialog_open(), "the run waits for its parameters");
    app.type_text("41");
    app.keys("enter");
    app.wait_idle();
    assert!(!app.dialog_open());
    let row = |app: &mut Driver| (app.cell(0, 0), app.cell(0, 1), app.cell(0, 2));
    assert_eq!(row(&mut app), (Some("42".into()), Some("1".into()), Some(":skip".into())));
    app.set_sql("SELECT :n * 2 AS v;");
    app.keys("mod-enter");
    assert!(app.dialog_open());
    app.keys("enter");
    app.wait_idle();
    assert_eq!(app.cell(0, 0).as_deref(), Some("82"), "the last value came back");
}

// An UPDATE or DELETE without a WHERE asks first, and backing out leaves the table alone.
#[gpui_kit::test]
fn a_write_to_every_row_asks_first(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    app.seed("CREATE TABLE marks (n INTEGER); INSERT INTO marks VALUES (1), (2)");
    let total = |app: &mut Driver| app.query("SELECT sum(n) FROM marks")[0][0].clone();
    app.set_sql("UPDATE marks SET n = 0;");
    app.keys("mod-enter");
    assert!(app.dialog_open(), "asks before changing every row");
    app.keys("escape");
    assert!(!app.dialog_open());
    assert_eq!(total(&mut app), Value::Int(3));
    app.keys("mod-enter");
    app.confirm_dialog();
    app.wait_idle();
    assert_eq!(total(&mut app), Value::Int(0));
    app.set_sql("UPDATE marks SET n = 5 WHERE n = 0;");
    app.keys("mod-enter");
    assert!(!app.dialog_open(), "a WHERE runs straight away");
    app.wait_idle();
    assert_eq!(total(&mut app), Value::Int(10));
}

// A connection that asks before changes confirms a write from the editor, but not a read.
#[gpui_kit::test]
fn a_connection_that_asks_confirms_writes_only(cx: &mut TestAppContext) {
    let mut app = open_with(cx, |env| {
        let config = ConnectionConfig { confirm_changes: true, ..env.connection.clone() };
        env.runtime.block_on(env.bar.save_connection(config)).unwrap()
    });
    app.connect();
    app.run("SELECT 1 AS one;");
    assert_eq!(app.cell(0, 0).as_deref(), Some("1"));
    app.set_sql("INSERT INTO things (id, name) VALUES (9001, 'new');");
    app.keys("mod-enter");
    assert!(app.dialog_open());
    app.confirm_dialog();
    app.wait_idle();
    assert_eq!(app.query("SELECT count(*) FROM things WHERE id = 9001")[0][0], Value::Int(1));
}

// Enter presses Run in the confirmation, on a connection that asks and for a write to every row.
#[gpui_kit::test]
fn enter_confirms_a_write(cx: &mut TestAppContext) {
    let mut app = open_with(cx, |env| {
        let config = ConnectionConfig { confirm_changes: true, ..env.connection.clone() };
        env.runtime.block_on(env.bar.save_connection(config)).unwrap()
    });
    app.connect();
    app.set_sql("INSERT INTO things (id, name) VALUES (9001, 'new');");
    app.keys("mod-enter");
    assert!(app.dialog_open());
    app.keys("enter");
    app.wait_idle();
    assert!(!app.dialog_open());
    assert_eq!(app.query("SELECT count(*) FROM things WHERE id = 9001")[0][0], Value::Int(1));
    app.set_sql("DELETE FROM things;");
    app.keys("mod-enter");
    assert!(app.dialog_open(), "asks before changing every row");
    app.keys("enter");
    app.wait_idle();
    assert_eq!(app.query("SELECT count(*) FROM things")[0][0], Value::Int(0));
}

// F12 on an alias jumps to where FROM declares it, and on a table opens that table.
#[gpui_kit::test]
fn go_to_definition_jumps_to_an_alias_or_opens_a_table(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    app.wait_schema();
    let sql = "SELECT t.name FROM things t;";
    app.set_sql(sql);
    let tab = app.tab();
    let selected = |app: &mut Driver| app.cx.update(|_, cx| tab.read(cx).editor().read(cx).selected_range());
    select(&mut app, 7..7);
    app.keys("f12");
    app.cx.run_until_parked();
    let declared = sql.rfind(" t;").unwrap() + 1;
    assert_eq!(selected(&mut app), declared..declared + 1, "the alias's declaration is selected");
    select(&mut app, sql.find("things").unwrap()..sql.find("things").unwrap());
    app.keys("f12");
    app.cx.run_until_parked();
    assert_eq!(app.titles().last().map(String::as_str), Some("things"), "the table opened in its own tab");
}
