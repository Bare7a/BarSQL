// The relational algebra graph: drawn in its query tab's results, where a pick marks the query above.
use gpui_kit::{Entity, TestAppContext};

use super::driver::{Driver, open};
use crate::algebra_graph::AlgebraGraph;
use crate::i18n::t;

const JOIN: &str = "SELECT * FROM things t JOIN things u ON u.id = t.id";

fn graph(app: &mut Driver) -> Option<Entity<AlgebraGraph>> {
    let results = app.results();
    app.cx.update(|_, cx| results.read(cx).algebra().cloned())
}

// From Explain's menu (SQLite too) or Ctrl+Shift+R, in place of the results until a run.
#[gpui_kit::test]
fn explains_menu_and_a_shortcut_draw_the_graph_in_the_results(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    app.set_sql(JOIN);
    assert!(!app.shown("algebra"), "no button of its own");
    app.menu_pick("explain-menu", 1);
    assert!(app.shown("ra-node-0"), "Explain, then the graph");
    assert_eq!(app.titles().len(), 1, "in the query's results, not a tab");
    let first = graph(&mut app).expect("the results show the graph").downgrade();
    app.set_sql("SELECT id FROM things");
    app.keys("mod-shift-r");
    assert!(first.upgrade().is_none(), "the new graph frees the old one");
    assert!(graph(&mut app).is_some(), "drawn again for the statement as it is now");
    app.click("ra-node-0");
    let query = app.tab();
    assert!(app.cx.update(|_, cx| query.read(cx).marked()), "a pick marks the query");
    app.click("run");
    app.wait_idle();
    assert!(graph(&mut app).is_none(), "the run's rows take its place");
    assert!(!app.cx.update(|_, cx| query.read(cx).marked()), "and its mark goes with it");
}

// A builder tab's Explain menu draws its whole query, and a pick marks it behind the canvas.
#[gpui_kit::test]
fn a_builder_tabs_explain_menu_draws_its_query(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    app.set_sql(JOIN);
    app.keys("mod-shift-b");
    let builder = app.tab();
    assert!(app.cx.update(|_, cx| builder.read(cx).is_builder()), "the statement went to a builder tab");
    app.menu_pick("explain-menu", 1);
    assert!(app.shown("ra-node-0") && graph(&mut app).is_some(), "drawn in the builder tab's results");
    app.click("ra-node-1");
    assert!(app.cx.update(|_, cx| builder.read(cx).marked()), "the pick marks its SQL");
}

// A pick keeps the keys in the editor; a caret move or an edit drops the mark and the pick.
#[gpui_kit::test]
fn a_pick_marks_the_query_until_the_caret_moves_or_the_text_changes(cx: &mut TestAppContext) {
    let mut app = open(cx);
    let query = app.connect();
    app.set_sql(JOIN);
    app.keys("mod-shift-r");
    let graph = graph(&mut app).expect("the results show the graph");
    let state = |app: &mut Driver| app.cx.update(|_, cx| (query.read(cx).marked(), graph.read(cx).selected()));
    app.click("ra-node-1");
    assert_eq!(state(&mut app), (true, Some(1)), "the join is marked");
    app.keys("right");
    assert_eq!(state(&mut app), (false, None), "the caret moved on");
    app.click("ra-node-1");
    assert_eq!(state(&mut app), (true, Some(1)), "picked again, it's marked again");
    app.keys("delete");
    assert_eq!(state(&mut app), (false, None), "the text changed under a caret that stayed");
}

// A pick in a graph of an edited statement says so and lets go.
#[gpui_kit::test]
fn a_pick_in_a_graph_of_an_edited_statement_asks_for_a_new_one(cx: &mut TestAppContext) {
    let mut app = open(cx);
    let query = app.connect();
    app.set_sql(JOIN);
    app.keys("mod-shift-r");
    let graph = graph(&mut app).expect("the results show the graph");
    app.set_sql("SELECT * FROM things a JOIN things u ON u.id = a.id");
    app.click("ra-node-1");
    let state = app.cx.update(|_, cx| (query.read(cx).marked(), graph.read(cx).selected()));
    assert_eq!(state, (false, None));
    let stale = app.cx.update(|_, cx| t(cx, "algebra.stale").to_string());
    assert!(app.error_toasts().contains(&stale), "{:?}", app.error_toasts());
}
