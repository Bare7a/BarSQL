use std::cell::RefCell;
use std::rc::Rc;

use barsql_app::{BuilderRef, EditorTab};
use barsql_sql::design::{Condition, ImportError, Item};
use gpui_kit::component::RopeExt;
use gpui_kit::component::scroll::Scrollbar;
use gpui_kit::{Entity, Focusable as _, Modifiers, MouseButton, TestAppContext, VisualTestContext, point, px, size};

use super::{Place, QueryBuilder};
use crate::er_diagram::layout::BODY_PAD;
use crate::er_diagram::link::Mark;
use crate::query_tab::{QueryTab, QueryTabEvent, new_tab_id};
use crate::results::ResultStatus;
use crate::schema;
use crate::test_support::{Env, chord, settle};

fn window<'a>(env: &Env, cx: &'a mut TestAppContext, tab: EditorTab) -> (Entity<QueryTab>, &'a mut VisualTestContext) {
    let connection = env.connection.clone();
    let (tab, cx) = cx.add_window_view(|window, cx| QueryTab::new(tab, connection, window, cx));
    cx.simulate_resize(size(px(1400.), px(900.)));
    cx.update(|window, cx| tab.update(cx, |tab, cx| tab.focus_editor(window, cx)));
    draw(cx);
    (tab, cx)
}

// A builder tab on `sql`.
fn open<'a>(
    env: &Env,
    cx: &'a mut TestAppContext,
    sql: &str,
) -> (Entity<QueryTab>, Entity<QueryBuilder>, &'a mut VisualTestContext) {
    let tab = EditorTab {
        id: new_tab_id(),
        connection_id: env.connection.id.clone(),
        sql: sql.into(),
        builder: Some(BuilderRef::default()),
        ..Default::default()
    };
    let (tab, cx) = window(env, cx, tab);
    let builder = cx.update(|_, cx| tab.read(cx).builder()).expect("a builder tab");
    (tab, builder, cx)
}

fn open_sql<'a>(env: &Env, cx: &'a mut TestAppContext, sql: &str) -> (Entity<QueryTab>, &'a mut VisualTestContext) {
    let tab =
        EditorTab { id: new_tab_id(), connection_id: env.connection.id.clone(), sql: sql.into(), ..Default::default() };
    window(env, cx, tab)
}

fn seed(env: &Env, sql: &str) {
    env.runtime.block_on(env.bar.execute_query(&env.connection.id, sql)).unwrap();
}

fn text(tab: &Entity<QueryTab>, cx: &mut VisualTestContext) -> String {
    cx.update(|_, cx| tab.read(cx).sql(cx).to_string())
}

fn type_sql(tab: &Entity<QueryTab>, sql: &str, cx: &mut VisualTestContext) {
    cx.update(|window, cx| {
        let editor = tab.read(cx).editor();
        editor.update(cx, |state, cx| state.replace_all(sql.to_string(), window, cx));
    });
    draw(cx);
}

fn show_sql(tab: &Entity<QueryTab>, show: bool, cx: &mut VisualTestContext) {
    cx.update(|window, cx| tab.update(cx, |tab, cx| tab.show_builder_sql(show, window, cx)));
    draw(cx);
}

fn draw(cx: &mut VisualTestContext) {
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear(cx));
}

// Waits for the tables' columns, which the cards list.
fn columns_of(builder: &Entity<QueryBuilder>, tables: usize, cx: &mut VisualTestContext) {
    settle(cx, |cx| cx.update(|_, cx| (0..tables).all(|ix| builder.read(cx).columns(ix, cx).is_some())));
    draw(cx);
}

// The SQL the tab hands on to a new SQL tab.
fn opened_sql(tab: &Entity<QueryTab>, cx: &mut VisualTestContext) -> Rc<RefCell<Vec<String>>> {
    let opened = Rc::new(RefCell::new(Vec::new()));
    let seen = opened.clone();
    cx.update(|_, cx| {
        cx.subscribe(tab, move |_, event: &QueryTabEvent, _| {
            if let QueryTabEvent::OpenSql(sql) = event {
                seen.borrow_mut().push(sql.clone());
            }
        })
        .detach()
    });
    opened
}

#[gpui_kit::test]
fn a_sql_tab_hands_the_builder_its_selection_or_the_statement_at_the_caret(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let sql = "SELECT 1;\n\n-- the things\nSELECT id, name FROM things WHERE id > 5;\n\nSELECT 1 UNION SELECT 2";
    let (tab, cx) = open_sql(&env, cx, sql);
    let at = |offset: usize, cx: &mut VisualTestContext| {
        cx.update(|window, cx| {
            let editor = tab.read(cx).editor();
            editor
                .update(cx, |state, cx| state.set_cursor_position(state.text().offset_to_position(offset), window, cx));
            tab.read(cx).builder_source(cx)
        })
    };
    assert_eq!(at(40, cx).as_deref(), Ok("SELECT id, name FROM things WHERE id > 5"), "less its comment and `;`");
    let union = at(sql.len(), cx).expect_err("the builder can't show a UNION");
    assert!(union.contains("UNION"), "{union}");
    let selected = cx.update(|_, cx| {
        let editor = tab.read(cx).editor();
        editor.update(cx, |state, cx| state.set_selected_range(25..52, cx));
        tab.read(cx).builder_source(cx)
    });
    assert_eq!(selected.as_deref(), Ok("SELECT id, name FROM things"), "a selection goes as it is");
    let (empty, cx) = open_sql(&env, cx, "");
    assert_eq!(cx.update(|_, cx| empty.read(cx).builder_source(cx)).as_deref(), Ok(""));
}

#[gpui_kit::test]
fn a_builder_tab_draws_its_query_in_the_editors_place(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (_, builder, cx) = open(&env, cx, "SELECT id, name FROM things WHERE id > 5");
    let design = cx.update(|_, cx| builder.read(cx).design.clone());
    assert_eq!((design.tables.len(), design.items.len(), design.filters.len()), (1, 2, 1));
    assert!(cx.debug_bounds("qb-card-0").is_some(), "the table is on the canvas");
    assert!(cx.debug_bounds("view-sql").is_some(), "its SQL is a switch away");
    assert_eq!(cx.debug_bounds("query-editor").map(|b| b.size.height), Some(px(0.)), "no SQL to edit");
    let focused = cx.update(|window, cx| builder.read(cx).focus.contains_focused(window, cx));
    assert!(focused, "keys go to the canvas, not the hidden editor");
    assert!(cx.debug_bounds("run").is_some() && cx.debug_bounds("qb-toolbar").is_some(), "one toolbar has both");
    for absent in ["run-all", "open-builder", "save-query", "begin-txn"] {
        assert!(cx.debug_bounds(absent).is_none(), "{absent} is a SQL tab's");
    }
}

#[gpui_kit::test]
fn picks_on_the_canvas_rewrite_the_query_and_undo_reads_it_back(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tab, builder, cx) = open(&env, cx, "");
    assert!(cx.debug_bounds("qb-empty").is_some(), "an empty canvas says how to start");
    cx.update(|_, cx| builder.update(cx, |builder, cx| builder.add_table("main", "things", None, cx)));
    assert_eq!(text(&tab, cx), "SELECT *\nFROM things");
    columns_of(&builder, 1, cx);
    let name = cx.debug_bounds("qb-column-0-1").expect("the name column is drawn");
    cx.simulate_click(name.center(), Modifiers::default());
    draw(cx);
    assert_eq!(text(&tab, cx), "SELECT name\nFROM things");
    cx.simulate_keystrokes(&chord("mod-z"));
    draw(cx);
    assert_eq!(text(&tab, cx), "SELECT *\nFROM things");
    assert!(cx.update(|_, cx| builder.read(cx).design.items.is_empty()), "the canvas follows its undo");
    cx.simulate_keystrokes(&chord("mod-shift-z"));
    draw(cx);
    assert_eq!(text(&tab, cx), "SELECT name\nFROM things");
}

// A panel field with nothing to take back leaves the canvas's history alone.
#[gpui_kit::test]
fn undo_in_an_untouched_panel_field_stays_in_the_field(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tab, builder, cx) = open(&env, cx, "");
    cx.update(|_, cx| builder.update(cx, |builder, cx| builder.add_table("main", "things", None, cx)));
    columns_of(&builder, 1, cx);
    let name = cx.debug_bounds("qb-column-0-1").expect("the name column is drawn");
    cx.simulate_click(name.center(), Modifiers::default());
    draw(cx);
    let alias = cx.debug_bounds("qb-alias-0").expect("the alias field is drawn");
    cx.simulate_click(alias.center(), Modifiers::default());
    cx.simulate_keystrokes(&chord("mod-z"));
    draw(cx);
    assert_eq!(text(&tab, cx), "SELECT name\nFROM things");
}

#[gpui_kit::test]
fn run_takes_the_whole_query(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tab, _, cx) = open(&env, cx, "SELECT name\nFROM things\nWHERE id <= 3");
    let run = cx.debug_bounds("run").expect("Run is drawn");
    cx.simulate_click(run.center(), Modifiers::default());
    settle(cx, |cx| cx.update(|_, cx| tab.read(cx).idle(cx)));
    let rows = cx.update(|_, cx| match tab.read(cx).results().read(cx).status(cx) {
        ResultStatus::Rows { count } => Some(count),
        _ => None,
    });
    assert_eq!(rows, Some(3));
}

#[gpui_kit::test]
fn the_sql_view_edits_the_query_and_the_canvas_follows(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tab, builder, cx) = open(&env, cx, "SELECT name\nFROM things");
    let opened = opened_sql(&tab, cx);
    let switch = cx.debug_bounds("view-sql").expect("the switch is drawn");
    cx.simulate_click(switch.center(), Modifiers::default());
    draw(cx);
    let height = cx.debug_bounds("query-editor").map(|bounds| bounds.size.height);
    assert!(height.is_some_and(|h| h > px(100.)) && cx.debug_bounds("qb-canvas").is_none(), "in the canvas's place");
    assert!(cx.update(|window, cx| tab.read(cx).editor_has_focus(window, cx)), "keys go to the SQL");
    let copy = cx.debug_bounds("copy-sql").expect("Copy is drawn");
    cx.simulate_click(copy.center(), Modifiers::default());
    let copied = cx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()));
    assert_eq!(copied.as_deref(), Some("SELECT name\nFROM things"));
    let open = cx.debug_bounds("open-sql").expect("Open in editor is drawn");
    cx.simulate_click(open.center(), Modifiers::default());
    cx.run_until_parked();
    assert_eq!(*opened.borrow(), ["SELECT name\nFROM things"]);
    cx.update(|window, cx| {
        let editor = tab.read(cx).editor();
        editor.update(cx, |state, cx| {
            let end = state.text().offset_to_position(state.value().len());
            state.set_cursor_position(end, window, cx);
            state.focus(window, cx);
        });
    });
    cx.simulate_input(" WHERE id > 5");
    draw(cx);
    assert!(cx.update(|_, cx| builder.read(cx).design.filters.is_empty()), "the canvas waits till it shows");
    cx.update(|window, cx| tab.update(cx, |tab, cx| tab.toggle_builder_view(window, cx)));
    draw(cx);
    assert!(cx.debug_bounds("qb-canvas").is_some());
    assert_eq!(cx.update(|_, cx| builder.read(cx).design.filters.len()), 1, "redrawn from the edit");
    cx.simulate_keystrokes(&chord("mod-z"));
    draw(cx);
    assert_eq!(text(&tab, cx), "SELECT name\nFROM things", "undo on the canvas takes the edit back");
    assert!(cx.update(|_, cx| builder.read(cx).design.filters.is_empty()));
}

// SQL the canvas can't show greys it out, and Edit SQL goes back to fix it.
#[gpui_kit::test]
fn sql_the_canvas_cannot_show_waits_to_be_fixed(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tab, builder, cx) = open(&env, cx, "SELECT id FROM things");
    show_sql(&tab, true, cx);
    let sql = "SELECT id FROM things UNION SELECT 1";
    type_sql(&tab, sql, cx);
    show_sql(&tab, false, cx);
    let problem = cx.update(|_, cx| builder.read(cx).problem.clone());
    assert_eq!(problem, Some(ImportError::Unsupported("UNION".into())));
    assert!(cx.debug_bounds("qb-problem").is_some() && cx.debug_bounds("qb-blocked").is_some());
    cx.update(|_, cx| builder.update(cx, |builder, cx| builder.add_table("main", "things", None, cx)));
    assert_eq!(text(&tab, cx), sql, "nothing is written over SQL it can't read");
    let edit = cx.debug_bounds("qb-problem-edit").expect("the bar offers the SQL");
    cx.simulate_click(edit.center(), Modifiers::default());
    draw(cx);
    assert!(cx.update(|_, cx| tab.read(cx).shows_sql()));
    type_sql(&tab, "SELECT id FROM things", cx);
    show_sql(&tab, false, cx);
    assert!(cx.update(|_, cx| builder.read(cx).problem.is_none()), "fixed, it draws again");
}

#[gpui_kit::test]
fn a_table_joins_the_others_by_its_foreign_key(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    seed(&env, "CREATE TABLE owners (id INTEGER PRIMARY KEY, name TEXT)");
    seed(&env, "CREATE TABLE pets (id INTEGER PRIMARY KEY, owner_id INTEGER REFERENCES owners(id), name TEXT)");
    let (tab, builder, cx) = open(&env, cx, "");
    settle(cx, |cx| cx.update(|_, cx| schema::get(cx, &env.connection.id).is_some_and(|s| s.tables("main").is_some())));
    cx.update(|_, cx| builder.update(cx, |builder, cx| builder.add_table("main", "owners", None, cx)));
    columns_of(&builder, 1, cx);
    cx.update(|_, cx| builder.update(cx, |builder, cx| builder.add_table("main", "pets", None, cx)));
    settle(cx, |_| true);
    columns_of(&builder, 2, cx);
    settle(cx, |cx| text(&tab, cx).contains("JOIN"));
    assert_eq!(text(&tab, cx), "SELECT *\nFROM owners\nINNER JOIN pets ON pets.owner_id = owners.id");
    assert!(cx.debug_bounds("qb-join-1").is_some(), "the join's kind sits on its line");
}

#[gpui_kit::test]
fn a_column_dragged_onto_another_tables_joins_them(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    seed(&env, "CREATE TABLE tags (id INTEGER PRIMARY KEY, thing INTEGER, label TEXT)");
    let (tab, builder, cx) = open(&env, cx, "SELECT * FROM things CROSS JOIN tags");
    columns_of(&builder, 2, cx);
    assert!(cx.debug_bounds("qb-column-1-1").is_none(), "a folded card lists only keys and used columns");
    for more in ["qb-more-0", "qb-more-1"] {
        let row = cx.debug_bounds(more).expect("a folded card offers the rest");
        cx.simulate_click(row.center(), Modifiers::default());
        draw(cx);
    }
    let from = cx.debug_bounds("qb-column-1-1").expect("tags.thing is drawn");
    let to = cx.debug_bounds("qb-column-0-0").expect("things.id is drawn");
    cx.simulate_mouse_down(from.center(), MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_move(from.center() + gpui_kit::point(px(10.), px(0.)), MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_move(to.center(), MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_up(to.center(), MouseButton::Left, Modifiers::default());
    draw(cx);
    assert_eq!(text(&tab, cx), "SELECT *\nFROM things\nINNER JOIN tags ON tags.thing = things.id");
}

// Laid out before their columns load, two cards in one column are laid out again once they have.
#[gpui_kit::test]
fn cards_laid_out_before_their_columns_load_never_overlap(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    seed(&env, "CREATE TABLE tags (id INTEGER PRIMARY KEY, thing INTEGER, label TEXT, a TEXT, b TEXT, c TEXT)");
    let sql = "SELECT * FROM things t JOIN tags a ON a.thing = t.id JOIN tags b ON b.thing = t.id";
    let (tab, builder, cx) = open(&env, cx, sql);
    columns_of(&builder, 3, cx);
    let (places, heights) = cx.update(|_, cx| (builder.read(cx).places.clone(), builder.read(cx).heights(cx)));
    assert!(!overlap(&places, &heights), "{places:?} {heights:?}");
    // Reopened with the tab, before the schema has loaded.
    let stored = cx.update(|_, cx| tab.read(cx).stored(cx));
    cx.update(|_, cx| schema::forget(&env.connection.id, cx));
    let connection = env.connection.clone();
    let (again, cx) = cx.add_window_view(|window, cx| QueryTab::new(stored, connection, window, cx));
    let builder = cx.update(|_, cx| again.read(cx).builder()).expect("reopened as a builder tab");
    columns_of(&builder, 3, cx);
    let (places, heights) = cx.update(|_, cx| (builder.read(cx).places.clone(), builder.read(cx).heights(cx)));
    assert!(!overlap(&places, &heights), "{places:?} {heights:?}");
}

fn overlap(places: &[Place], heights: &[f32]) -> bool {
    let apart = |a: usize, b: usize| {
        let (p, q) = (places[a], places[b]);
        p.x + super::CARD_W <= q.x || q.x + super::CARD_W <= p.x || p.y + heights[a] <= q.y || q.y + heights[b] <= p.y
    };
    (0..places.len()).any(|a| (a + 1..places.len()).any(|b| !apart(a, b)))
}

// A row's height alone rounds to whole pixels, an error that would build up down a long card.
#[gpui_kit::test]
fn an_unfolded_cards_last_row_ends_at_its_bottom_at_any_zoom(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let columns: Vec<String> = (0..40).map(|c| format!("c{c} INTEGER")).collect();
    seed(&env, &format!("CREATE TABLE wide ({})", columns.join(", ")));
    let (_, builder, cx) = open(&env, cx, "SELECT * FROM wide");
    columns_of(&builder, 1, cx);
    cx.update(|_, cx| builder.update(cx, |builder, cx| builder.toggle_rows(0, cx)));
    for zoom in [0.75, 0.9, 1.1] {
        cx.update(|window, cx| {
            builder.update(cx, |builder, cx| {
                builder.viewport.zoom_to(zoom, None, window.rem_size());
                cx.notify();
            })
        });
        draw(cx);
        let card = cx.debug_bounds("qb-card-0").expect("the card is drawn");
        let last = cx.debug_bounds("qb-more-0").expect("Show fewer is drawn");
        let pad = cx.update(|window, _| window.rem_size()) * (zoom * BODY_PAD);
        let gap = card.bottom() - px(1.) - pad - last.bottom();
        assert!(gap.abs() <= px(1.), "at {zoom} the last row ends {gap:?} off its padding above the card's bottom");
    }
}

// The bars lie over the canvas's right and bottom edges while the pointer is on it.
#[gpui_kit::test]
fn a_card_at_the_canvas_end_stays_clear_of_the_bars(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (_, builder, cx) = open(&env, cx, "");
    let far = Place::new(150., 80.);
    cx.update(|_, cx| builder.update(cx, |builder, cx| builder.add_table("main", "things", Some(far), cx)));
    columns_of(&builder, 1, cx);
    cx.update(|window, cx| {
        builder.update(cx, |builder, cx| {
            builder.viewport.zoom_to(0.5, None, window.rem_size());
            builder.viewport.scroll.set_offset(point(px(-100_000.), px(-100_000.)));
            cx.notify();
        })
    });
    draw(cx);
    let canvas = cx.debug_bounds("qb-canvas").expect("the canvas is drawn");
    let card = cx.debug_bounds("qb-card-0").expect("the card is drawn");
    let bar = Scrollbar::width();
    assert!(canvas.right() - card.right() >= bar, "{card:?} is under the bar of {canvas:?}");
    assert!(canvas.bottom() - card.bottom() >= bar, "{card:?} is under the bar of {canvas:?}");
}

// The header's X ends where the rows' types do.
#[gpui_kit::test]
fn the_remove_button_ends_in_line_with_the_rows(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (_, builder, cx) = open(&env, cx, "SELECT name FROM things");
    columns_of(&builder, 1, cx);
    draw(cx);
    let zoomed = cx.update(|window, cx| window.rem_size() * builder.read(cx).viewport.zoom);
    let button = cx.debug_bounds("qb-remove-0").expect("the X is drawn");
    let row = cx.debug_bounds("qb-column-0-1").expect("name's row is drawn");
    let icon_end = button.right() - zoomed * ((crate::form::TOOL_REM - crate::tokens::ICON_XS.0) / 2.);
    let text_end = row.right() - zoomed * 0.615;
    assert!((icon_end - text_end).abs() < px(0.5), "the X ends at {icon_end:?}, the rows at {text_end:?}");
}

// A join on keys ends as the ER diagram's lines do; one on other columns stays plain.
#[gpui_kit::test]
fn a_join_on_keys_ends_like_the_er_diagrams_lines(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    seed(&env, "CREATE TABLE tags (id INTEGER PRIMARY KEY, label TEXT)");
    seed(&env, "CREATE TABLE notes (id INTEGER PRIMARY KEY, tag INTEGER REFERENCES tags(id), body TEXT)");
    let sql = "SELECT * FROM notes n JOIN tags t ON t.id = n.tag JOIN things ON things.name = n.body";
    let (_, builder, cx) = open(&env, cx, sql);
    columns_of(&builder, 3, cx);
    let marks = cx.update(|_, cx| {
        let builder = builder.read(cx);
        builder.curves(&builder.cards(cx)).iter().map(|line| line.link.marks).collect::<Vec<_>>()
    });
    assert_eq!(marks, [(Mark::One, Mark::Many), (Mark::None, Mark::None)]);
}

// The card under the pointer lights its joins, wherever on it the pointer is.
#[gpui_kit::test]
fn the_card_under_the_pointer_lights_its_joins(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    seed(&env, "CREATE TABLE tags (id INTEGER PRIMARY KEY, thing INTEGER)");
    let (_, builder, cx) = open(&env, cx, "SELECT * FROM things CROSS JOIN tags");
    columns_of(&builder, 2, cx);
    draw(cx);
    for over in ["qb-header-1", "qb-remove-1", "qb-more-1"] {
        let at = cx.debug_bounds(over).unwrap_or_else(|| panic!("{over} is drawn")).center();
        cx.simulate_mouse_move(at, None, Modifiers::default());
        draw(cx);
        assert_eq!(cx.update(|_, cx| builder.read(cx).hovered), Some(1), "over {over}");
    }
    let canvas = cx.debug_bounds("qb-canvas").expect("the canvas is drawn");
    cx.simulate_mouse_move(canvas.bottom_left() + point(px(4.), px(-4.)), None, Modifiers::default());
    draw(cx);
    assert_eq!(cx.update(|_, cx| builder.read(cx).hovered), None, "off the cards");
}

// Laid out cards sit in the middle of the canvas, and a dragged one moves from where it's drawn.
#[gpui_kit::test]
fn cards_are_centred_until_one_is_dragged(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (_, builder, cx) = open(&env, cx, "SELECT name FROM things");
    columns_of(&builder, 1, cx);
    draw(cx);
    let canvas = cx.debug_bounds("qb-canvas").expect("the canvas is drawn");
    let card = cx.debug_bounds("qb-card-0").expect("the card is drawn");
    let (left, right) = (card.left() - canvas.left(), canvas.right() - card.right());
    let (above, below) = (card.top() - canvas.top(), canvas.bottom() - card.bottom());
    assert!((left - right).abs() < px(2.) && (above - below).abs() < px(2.), "{card:?} in {canvas:?}");
    let start = cx.debug_bounds("qb-header-0").expect("its header is drawn").center();
    let end = start + point(px(40.), px(20.));
    cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_move(start + point(px(10.), px(0.)), MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_move(end, MouseButton::Left, Modifiers::default());
    draw(cx);
    let moved = cx.debug_bounds("qb-card-0").expect("the card is drawn");
    cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::default());
    let shift = moved.origin - card.origin;
    assert!((shift.x - px(40.)).abs() < px(1.) && (shift.y - px(20.)).abs() < px(1.), "moved by {shift:?}");
}

#[gpui_kit::test]
fn the_session_keeps_a_builder_tab_with_its_tables_where_they_were(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tab, builder, cx) = open(&env, cx, "SELECT name FROM things");
    let laid_out = cx.update(|_, cx| tab.read(cx).stored(cx)).builder.expect("a builder tab");
    assert!(laid_out.tables.is_empty(), "its own layout is laid out again, not kept");
    cx.update(|_, cx| {
        builder.update(cx, |builder, _| {
            builder.places[0] = Place::new(12.3, 4.);
            builder.auto = false;
        })
    });
    show_sql(&tab, true, cx);
    let stored = cx.update(|_, cx| tab.read(cx).stored(cx));
    let kept = stored.builder.clone().expect("still a builder tab");
    let places = &kept.tables;
    assert_eq!((places[0].table.as_str(), places[0].x, places[0].y, kept.sql_view), ("things", 123, 40, true));
    let connection = env.connection.clone();
    let (again, cx) = cx.add_window_view(|window, cx| QueryTab::new(stored, connection, window, cx));
    let reopened = cx.update(|_, cx| again.read(cx).builder()).expect("reopened as a builder tab");
    let (place, sql) = cx.update(|_, cx| (reopened.read(cx).places[0], again.read(cx).shows_sql()));
    assert_eq!((place, sql), (Place::new(12.3, 4.), true), "where it was, on the SQL");
}

#[gpui_kit::test]
fn the_panel_names_items_and_filters_as_they_are_typed(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tab, builder, cx) = open(&env, cx, "SELECT name FROM things WHERE id > 1");
    let alias = cx.debug_bounds("qb-item-0").expect("the item's row is drawn");
    assert!(alias.size.width > px(0.));
    cx.update(|_, cx| builder.update(cx, |builder, cx| builder.typed(super::panel::Field::Alias(0), "n".into(), cx)));
    cx.update(|_, cx| {
        builder.update(cx, |builder, cx| {
            builder.typed(super::panel::Field::Value(super::panel::Clause::Where, 0), "10".into(), cx)
        })
    });
    cx.update(|_, cx| builder.update(cx, |builder, cx| builder.typed(super::panel::Field::Limit, "5".into(), cx)));
    draw(cx);
    assert_eq!(text(&tab, cx), "SELECT name AS n\nFROM things\nWHERE id > 10\nLIMIT 5");
    cx.update(|_, cx| builder.update(cx, |builder, cx| builder.edit(cx, |design| design.items.push(Item::All(None)))));
    draw(cx);
    assert!(text(&tab, cx).starts_with("SELECT name AS n, *"));
}

// What the canvas writes isn't typing, wherever the SQL view left the caret.
#[gpui_kit::test]
fn typing_in_the_panel_never_opens_the_sql_suggestions(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tab, _, cx) = open(&env, cx, "SELECT name FROM things");
    let id = env.connection.id.clone();
    settle(cx, |cx| cx.update(|_, cx| schema::catalog(cx, &id).is_some()));
    show_sql(&tab, true, cx);
    cx.update(|window, cx| {
        let editor = tab.read(cx).editor();
        editor.update(cx, |state, cx| {
            let on_name = state.text().offset_to_position("SELECT na".len());
            state.set_cursor_position(on_name, window, cx);
        })
    });
    show_sql(&tab, false, cx);
    let alias = cx.debug_bounds("qb-alias-0").expect("the alias field is drawn").center();
    cx.simulate_click(alias, Modifiers::default());
    for key in ["n", "m"] {
        cx.simulate_input(key);
        draw(cx);
    }
    assert!(text(&tab, cx).contains("name AS nm"), "{}", text(&tab, cx));
    let completion = cx.update(|_, cx| tab.read(cx).completion());
    assert_eq!(cx.update(|_, cx| completion.read(cx).labels(cx)), Vec::<String>::new());
}

#[test]
fn the_first_foreign_key_between_two_tables_is_the_join() {
    use barsql_core::ColumnInfo;
    let column = |name: &str, key: &str, table: &str, target: &str| ColumnInfo {
        name: name.into(),
        is_foreign: !table.is_empty(),
        foreign_table: table.into(),
        foreign_column: target.into(),
        foreign_key: key.into(),
        ..Default::default()
    };
    let posts =
        [column("id", "", "", ""), column("author", "fk1", "users", "id"), column("editor", "fk2", "users", "id")];
    let users = [ColumnInfo { name: "id".into(), is_primary: true, ..Default::default() }];
    let named = |schema: &str, table: &str| (schema.to_string(), table.to_string());
    let (here, there) = (named("main", "posts"), named("main", "USERS"));
    let pairs = super::first_key(super::key_pairs(&posts, &here, &there, &users));
    assert_eq!(pairs, [("author".to_string(), "id".to_string())], "editor is another join");
    let implicit = [column("owner", "0", "users", "")];
    let pairs = super::first_key(super::key_pairs(&implicit, &here, &named("main", "users"), &users));
    assert_eq!(pairs, [("owner".into(), "id".into())]);
}

// A key into another schema's users doesn't join the local users table, and does join that schema's.
#[test]
fn a_key_into_another_schema_joins_only_that_schemas_table() {
    use barsql_core::ColumnInfo;
    let posts = [ColumnInfo {
        name: "author".into(),
        is_foreign: true,
        foreign_schema: "auth".into(),
        foreign_table: "users".into(),
        foreign_column: "id".into(),
        foreign_key: "fk1".into(),
        ..Default::default()
    }];
    let users = [ColumnInfo { name: "id".into(), is_primary: true, ..Default::default() }];
    let named = |schema: &str, table: &str| (schema.to_string(), table.to_string());
    let here = named("public", "posts");
    assert!(super::key_pairs(&posts, &here, &named("public", "users"), &users).is_empty());
    let pairs = super::first_key(super::key_pairs(&posts, &here, &named("auth", "users"), &users));
    assert_eq!(pairs, [("author".to_string(), "id".to_string())]);
}

#[gpui_kit::test]
fn a_folded_card_keeps_a_row_it_listed_until_it_folds_again(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tab, builder, cx) = open(&env, cx, "SELECT name FROM things");
    columns_of(&builder, 1, cx);
    assert!(cx.debug_bounds("qb-column-0-1").is_some() && cx.debug_bounds("qb-column-0-0").is_none());
    let name = cx.debug_bounds("qb-column-0-1").expect("drawn");
    cx.simulate_click(name.center(), Modifiers::default());
    draw(cx);
    assert_eq!(text(&tab, cx), "SELECT *\nFROM things");
    assert!(cx.debug_bounds("qb-column-0-1").is_some(), "unticked, it stays where it was");
    let more = cx.debug_bounds("qb-more-0").expect("drawn");
    cx.simulate_click(more.center(), Modifiers::default());
    draw(cx);
    assert!(cx.debug_bounds("qb-column-0-0").is_some(), "unfolded, it lists every column");
    let fewer = cx.debug_bounds("qb-more-0").expect("drawn");
    cx.simulate_click(fewer.center(), Modifiers::default());
    draw(cx);
    assert!(cx.debug_bounds("qb-column-0-1").is_none(), "folded again, only what the query uses");
}

#[gpui_kit::test]
fn the_panel_names_columns_plainly_and_by_table_once_there_are_several(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    seed(&env, "CREATE TABLE \"Tags\" (id INTEGER PRIMARY KEY, thing INTEGER, \"Label\" TEXT)");
    let sql = "SELECT t.\"Label\", COUNT(DISTINCT x.id) FROM things x JOIN \"Tags\" t ON t.thing = x.id";
    let (_, builder, cx) = open(&env, cx, sql);
    let shown = |builder: &Entity<QueryBuilder>, cx: &mut VisualTestContext| {
        cx.update(|_, cx| {
            let builder = builder.read(cx);
            let values = builder.design.items.iter().filter_map(|item| match item {
                Item::Value { value, .. } => Some(builder.shown(value)),
                Item::All(_) => None,
            });
            values.collect::<Vec<_>>()
        })
    };
    assert_eq!(shown(&builder, cx), ["t.Label", "COUNT(DISTINCT x.id)"]);
    let (_, alone, cx) = open(&env, cx, "SELECT \"name\" FROM things");
    assert_eq!(shown(&alone, cx), ["name"], "one table needs no prefix");
}

#[gpui_kit::test]
fn the_panel_rows_line_up_and_its_edge_drags_wider(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (_, _, cx) = open(&env, cx, "SELECT name FROM things");
    let select = cx.debug_bounds("qb-aggregate-0").expect("the aggregate select is drawn");
    let alias = cx.debug_bounds("qb-alias-0").expect("the alias field is drawn");
    assert_eq!(select.size.height, alias.size.height, "a select and a field share a row's height");
    let before = cx.debug_bounds("qb-panel").expect("the panel shows");
    let edge = gpui_kit::point(before.left() + px(1.), before.center().y);
    let to = edge - gpui_kit::point(px(80.), px(0.));
    cx.simulate_mouse_down(edge, MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_move(edge - gpui_kit::point(px(10.), px(0.)), MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_move(to, MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_up(to, MouseButton::Left, Modifiers::default());
    draw(cx);
    let after = cx.debug_bounds("qb-panel").expect("the panel shows");
    assert!((after.size.width - before.size.width - px(80.)).abs() < px(2.), "{before:?} {after:?}");
    cx.executor().advance_clock(super::panel::WIDTH_SAVE * 2);
    cx.run_until_parked();
    let kept = cx.update(|_, cx| crate::state::setting(cx, "barsql-builder-panel-w"));
    assert!(kept.is_some(), "a paused drag keeps the width");
}

#[gpui_kit::test]
fn the_panels_add_and_remove_buttons_sit_under_the_help_button(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let sql = "SELECT name, COUNT(id) FROM things WHERE id > 1 GROUP BY name HAVING COUNT(id) > 1 ORDER BY name";
    let (_, _, cx) = open(&env, cx, sql);
    let help = cx.debug_bounds("qb-help").expect("the help button is drawn").center().x;
    let buttons = ["qb-add-item", "qb-item-remove-0", "qb-add-filter", "qb-where-remove-0", "qb-add-group"];
    for id in buttons.into_iter().chain(["qb-add-having", "qb-having-remove-0", "qb-add-sort", "qb-sort-remove-0"]) {
        let x = cx.debug_bounds(id).unwrap_or_else(|| panic!("{id} is drawn")).center().x;
        assert!((x - help).abs() < px(0.01), "{id} centres at {x:?}, the help button at {help:?}");
    }
}

// Pressed on `from`, moved off it, and let go on `to`.
fn drag(from: &'static str, to: &'static str, cx: &mut VisualTestContext) {
    let start = cx.debug_bounds(from).expect("the grip is drawn").center();
    let end = cx.debug_bounds(to).expect("the target is drawn").center();
    cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_move(start + gpui_kit::point(px(0.), px(6.)), MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_move(end, MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::default());
    draw(cx);
}

#[gpui_kit::test]
fn filters_and_sorts_drag_into_a_new_order(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let sql = "SELECT id, name FROM things WHERE id > 1 AND name <> 'x' ORDER BY id, name DESC";
    let (tab, _, cx) = open(&env, cx, sql);
    drag("qb-where-grip-1", "qb-where-grip-0", cx);
    let moved = text(&tab, cx);
    assert!(moved.find("name <> 'x'").unwrap() < moved.find("id > 1").unwrap(), "{moved}");
    drag("qb-sort-grip-1", "qb-sort-grip-0", cx);
    let sorted = text(&tab, cx);
    assert!(sorted.contains("ORDER BY name DESC, id"), "{sorted}");
}

#[gpui_kit::test]
fn the_panel_hides_for_every_builder(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (_, _, cx) = open(&env, cx, "SELECT name FROM things");
    let canvas = |cx: &mut VisualTestContext| cx.debug_bounds("qb-canvas").expect("drawn").size.width;
    let (before, panel) = (canvas(cx), cx.debug_bounds("qb-panel").expect("the panel shows"));
    let button = cx.debug_bounds("qb-panel-toggle").expect("drawn");
    cx.simulate_click(button.center(), Modifiers::default());
    draw(cx);
    assert!(cx.debug_bounds("qb-panel").is_none());
    assert!(canvas(cx) >= before + panel.size.width - px(1.), "the canvas takes its room");
}

// Hidden under the canvas, the editor gets no keys: not by Tab, a menu's Escape or Ctrl+Space.
#[gpui_kit::test]
fn the_editor_under_the_canvas_never_takes_the_keys(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tab, builder, cx) = open(&env, cx, "SELECT name FROM things");
    let id = env.connection.id.clone();
    settle(cx, |cx| cx.update(|_, cx| schema::catalog(cx, &id).is_some()));
    let stop = |cx: &mut VisualTestContext| cx.update(|_, cx| tab.read(cx).editor().read(cx).focus_handle(cx).tab_stop);
    assert!(!stop(cx), "no stop for Tab");
    show_sql(&tab, true, cx);
    assert!(stop(cx), "shown, it is one");
    cx.update(|window, cx| {
        let editor = tab.read(cx).editor();
        editor.update(cx, |state, cx| {
            let on_name = state.text().offset_to_position("SELECT na".len());
            state.set_cursor_position(on_name, window, cx);
        })
    });
    show_sql(&tab, false, cx);
    assert!(!stop(cx));

    let caret = cx.debug_bounds("explain-menu").expect("the Explain menu is drawn");
    cx.simulate_click(caret.center(), Modifiers::default());
    draw(cx);
    cx.simulate_keystrokes("escape");
    draw(cx);
    let keys =
        cx.update(|window, cx| (builder.read(cx).focus.is_focused(window), tab.read(cx).editor_has_focus(window, cx)));
    assert_eq!(keys, (true, false), "Escape hands the keys back to the canvas");

    cx.simulate_keystrokes("ctrl-space");
    draw(cx);
    let completion = cx.update(|_, cx| tab.read(cx).completion());
    assert_eq!(cx.update(|_, cx| completion.read(cx).labels(cx)), Vec::<String>::new());
}

// A change made from SQL that was edited since is dropped, and the canvas reads the edit when it shows.
#[gpui_kit::test]
fn the_canvas_never_writes_over_an_edit_it_has_not_read(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tab, builder, cx) = open(
        &env,
        cx,
        "SELECT name
FROM things",
    );
    show_sql(&tab, true, cx);
    type_sql(
        &tab,
        "SELECT id
FROM things",
        cx,
    );
    cx.update(|_, cx| builder.update(cx, |builder, cx| builder.edit(cx, |design| design.items.push(Item::All(None)))));
    draw(cx);
    assert_eq!(
        text(&tab, cx),
        "SELECT id
FROM things"
    );
    show_sql(&tab, false, cx);
    assert_eq!(cx.update(|_, cx| builder.read(cx).design.items.len()), 1, "the canvas reads the edit");
}

#[gpui_kit::test]
fn a_filter_being_filled_in_outlasts_columns_loading(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (_, builder, cx) = open(&env, cx, "SELECT name FROM things WHERE id > 1");
    columns_of(&builder, 1, cx);
    let blank = Condition::Raw(String::new());
    cx.update(|_, cx| {
        builder.update(cx, |builder, cx| builder.edit(cx, |design| design.filters.insert(0, blank.clone())))
    });
    // As though more columns had come.
    cx.update(|_, cx| {
        builder.update(cx, |builder, cx| {
            builder.known = 0;
            builder.schema_changed(cx);
        })
    });
    let filters = cx.update(|_, cx| builder.read(cx).design.filters.clone());
    assert_eq!(filters.len(), 2, "{filters:?}");
    assert_eq!(filters[0], blank, "where it was");
}

// A disconnect forgets the schema; asking for columns then would connect again.
#[gpui_kit::test]
fn cards_wait_out_a_disconnect_and_ask_again_after_a_reload(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (_, builder, cx) = open(&env, cx, "SELECT name FROM things");
    columns_of(&builder, 1, cx);
    cx.update(|_, cx| schema::forget(&env.connection.id, cx));
    draw(cx);
    let asked = cx.update(|_, cx| {
        schema::get(cx, &env.connection.id)
            .is_some_and(|e| e.columns_loading("main", "things") || e.columns("main", "things").is_some())
    });
    assert!(!asked, "a disconnect asks nothing");
    assert_eq!(cx.update(|_, cx| builder.read(cx).note(0, cx)), ("queryBuilder.disconnected", false));
    let driver = env.connection.driver.clone();
    cx.update(|_, cx| schema::reload(&env.connection.id, driver, cx));
    columns_of(&builder, 1, cx);
    assert!(cx.debug_bounds("qb-column-0-1").is_some(), "the card lists them again");
}

// A connection whose schema failed says so, without a spinner that redraws every frame.
#[gpui_kit::test]
fn cards_say_when_the_schema_failed_to_load(cx: &mut TestAppContext) {
    let _env = Env::new(cx);
    let missing = barsql_core::ConnectionConfig { id: "missing".into(), ..Default::default() };
    let (builder, cx) = cx.add_window_view(|_, cx| QueryBuilder::new(missing, vec![], cx));
    builder.update(cx, |builder, cx| builder.load("SELECT name FROM things", cx));
    settle(cx, |cx| cx.update(|_, cx| schema::get(cx, "missing").is_some_and(|e| e.error().is_some())));
    draw(cx);
    assert_eq!(cx.update(|_, cx| builder.read(cx).note(0, cx)), ("queryBuilder.schemaFailed", false));
}

// Typing after a row's × can't land in the row that takes its place.
#[gpui_kit::test]
fn a_rows_remove_button_takes_the_keys_from_its_fields(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tab, builder, cx) = open(&env, cx, "SELECT id, name FROM things");
    let alias = cx.debug_bounds("qb-alias-0").expect("the alias field is drawn");
    cx.simulate_click(alias.center(), Modifiers::default());
    draw(cx);
    let remove = cx.debug_bounds("qb-item-remove-0").expect("the row's × is drawn");
    cx.simulate_click(remove.center(), Modifiers::default());
    draw(cx);
    assert_eq!(
        text(&tab, cx),
        "SELECT name
FROM things"
    );
    assert!(cx.update(|window, cx| builder.read(cx).focus.is_focused(window)), "the canvas has the keys");
    cx.simulate_input("x");
    draw(cx);
    assert_eq!(
        text(&tab, cx),
        "SELECT name
FROM things"
    );
}

#[gpui_kit::test]
fn a_transaction_begun_in_a_builder_tab_ends_there(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tab, _, cx) = open(&env, cx, "BEGIN");
    let run = cx.debug_bounds("run").expect("Run is drawn");
    cx.simulate_click(run.center(), Modifiers::default());
    // A lone BEGIN or ROLLBACK isn't a run, so the tab is idle before the server answers.
    settle(cx, |cx| cx.update(|_, cx| tab.read(cx).in_transaction()));
    draw(cx);
    assert!(cx.debug_bounds("commit-txn").is_some(), "Commit and Rollback are in the toolbar");
    let rollback = cx.debug_bounds("rollback-txn").expect("Rollback is drawn");
    cx.simulate_click(rollback.center(), Modifiers::default());
    settle(cx, |cx| cx.update(|_, cx| !tab.read(cx).in_transaction()));
    draw(cx);
    assert!(cx.debug_bounds("rollback-txn").is_none());
}

// Cards far from the view aren't built, unless pressed; their column labels are made once.
#[gpui_kit::test]
fn only_the_cards_near_the_view_are_built(cx: &mut TestAppContext) {
    use crate::er_diagram::zoom;
    let env = Env::new(cx);
    let names: Vec<String> = (0..16).map(|ix| format!("t{ix}")).collect();
    for name in &names {
        seed(&env, &format!("CREATE TABLE {name} (id INTEGER PRIMARY KEY, label TEXT)"));
    }
    let (_, builder, cx) = open(&env, cx, &format!("SELECT * FROM {}", names.join(" CROSS JOIN ")));
    columns_of(&builder, names.len(), cx);
    cx.update(|window, cx| {
        builder.update(cx, |builder, cx| {
            builder.viewport.zoom_to(zoom::MAX, None, window.rem_size());
            builder.viewport.scroll.set_offset(point(px(0.), px(0.)));
            cx.notify();
        })
    });
    draw(cx);
    let card = |ix: usize| -> &'static str { format!("qb-card-{ix}").leak() };
    let (area, rem) = (cx.debug_bounds("qb-canvas").unwrap(), cx.update(|window, _| window.rem_size()));
    let in_view: Vec<bool> = cx.update(|_, cx| {
        let builder = builder.read(cx);
        let heights = builder.heights(cx);
        let corner = |x: f32, y: f32| builder.viewport.in_window((x, y), rem);
        let places = builder.places.iter().zip(heights);
        places
            .map(|(at, h)| gpui_kit::Bounds::from_corners(corner(at.x, at.y), corner(at.x + super::CARD_W, at.y + h)))
            .map(|b| b.intersects(&area))
            .collect()
    });
    let built: Vec<bool> = (0..names.len()).map(|ix| cx.debug_bounds(card(ix)).is_some()).collect();
    for (ix, (&shown, &built)) in in_view.iter().zip(&built).enumerate() {
        assert!(!shown || built, "card {ix} is in view but not built");
    }
    let count = built.iter().filter(|&&b| b).count();
    assert!(count > 0 && count * 2 < names.len(), "{count} of {} cards built", names.len());
    let far = (0..names.len()).rev().find(|&ix| !built[ix]).unwrap();
    let shown = built.iter().position(|&b| b).unwrap();
    let labels_of = |cx: &mut VisualTestContext| {
        cx.update(|_, cx| {
            let builder = builder.read(cx);
            let columns = builder.columns(shown, cx).unwrap();
            builder.labels[&(std::sync::Arc::as_ptr(&columns) as usize)].1.clone()
        })
    };
    let first = labels_of(cx);
    cx.update(|_, cx| {
        builder.update(cx, |builder, cx| {
            builder.pressed = Some(far);
            cx.notify();
        })
    });
    draw(cx);
    assert!(cx.debug_bounds(card(far)).is_some(), "a pressed card stays built");
    assert!(Rc::ptr_eq(&first, &labels_of(cx)), "a card's labels are made once");
    cx.update(|window, cx| {
        builder.update(cx, |builder, cx| {
            builder.pressed = None;
            let place = builder.places[far];
            builder.viewport.centre_on((place.x, place.y), window.rem_size());
            cx.notify();
        })
    });
    draw(cx);
    let shown = cx.debug_bounds(card(far)).expect("a card scrolled to is built");
    assert!(shown.intersects(&area), "the far card comes into view");
}

// An empty builder reads expressions with its connection's rules, not PostgreSQL's.
#[gpui_kit::test]
fn an_empty_builder_takes_its_connections_dialect(cx: &mut TestAppContext) {
    use barsql_core::{DriverType, SqlDialect};
    let env = Env::new(cx);
    let (_, builder, cx) = open(&env, cx, "");
    assert_eq!(cx.update(|_, cx| builder.read(cx).design.dialect), SqlDialect::Sqlite);
    let mysql = barsql_core::ConnectionConfig { driver: DriverType::MySql, ..env.connection.clone() };
    let dialect = cx.update(|_, cx| {
        builder.update(cx, |builder, cx| {
            builder.set_connection(mysql, cx);
            builder.load("", cx);
            builder.design.dialect
        })
    });
    assert_eq!(dialect, SqlDialect::MySql, "a blank read keeps it too");
}

// Two unaliased tables of one name from two schemas keep a place and a fold each.
#[gpui_kit::test]
fn namesakes_from_two_schemas_are_two_cards(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (_, builder, cx) = open(&env, cx, "SELECT * FROM main.things CROSS JOIN temp.things");
    cx.update(|_, cx| {
        builder.update(cx, |builder, cx| {
            assert_eq!(builder.design.tables.len(), 2);
            builder.places = vec![Place::new(1., 1.), Place::new(30., 1.)];
            builder.auto = false;
            builder.toggle_rows(0, cx);
        })
    });
    let places = cx.update(|_, cx| builder.read(cx).places());
    assert_eq!(places.len(), 2, "{places:?}");
    let columns = [barsql_core::ColumnInfo { name: "a".into(), ..Default::default() }];
    let folded =
        cx.update(|_, cx| (0..2).map(|ix| builder.read(cx).rows(ix, &columns).unwrap().shown).collect::<Vec<_>>());
    assert_eq!(folded, [vec![0], vec![]], "unfolding one leaves the other folded");
}

// A table added while another's columns are still loading joins it once they come.
#[gpui_kit::test]
fn a_table_added_while_another_loads_joins_it_once_loaded(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    seed(&env, "CREATE TABLE owners (id INTEGER PRIMARY KEY, name TEXT)");
    seed(&env, "CREATE TABLE pets (id INTEGER PRIMARY KEY, owner_id INTEGER REFERENCES owners(id), name TEXT)");
    let (tab, builder, cx) = open(&env, cx, "SELECT * FROM owners");
    columns_of(&builder, 1, cx);
    let id = env.connection.id.clone();
    drop(cx.update(|_, cx| schema::columns(&id, "main", "pets", cx)));
    settle(cx, |cx| cx.update(|_, cx| schema::get(cx, &id).is_some_and(|e| e.columns("main", "pets").is_some())));
    cx.update(|_, cx| {
        schema::reload_columns(&id, "main", "owners", cx);
        builder.update(cx, |builder, cx| builder.add_table("main", "pets", None, cx));
    });
    columns_of(&builder, 2, cx);
    settle(cx, |cx| text(&tab, cx).contains("JOIN"));
    assert_eq!(text(&tab, cx), "SELECT *\nFROM owners\nINNER JOIN pets ON pets.owner_id = owners.id");
}

#[test]
fn typing_keeps_the_line_breaks_a_field_cannot_show() {
    use super::panel::keep_breaks;
    assert_eq!(keep_breaks("'a\nb'", "'ab'"), "'a\nb'");
    assert_eq!(keep_breaks("'a\nb'", "'ab'x"), "'a\nb'x");
    assert_eq!(keep_breaks("'a\r\nb'", "'aXb'"), "'a\r\nXb'");
    assert_eq!(keep_breaks("x\t= 1", "y= 1"), "y\t= 1");
    assert_eq!(keep_breaks("a\nb\nc", "ac"), "a\n\nc");
    assert_eq!(keep_breaks("\nab", "Xab"), "\nXab");
    assert_eq!(keep_breaks("ab", "abc"), "abc");
    assert_eq!(keep_breaks("a\n", ""), "");
}

// A filter value holding a line break keeps it as it's drawn and typed in.
#[gpui_kit::test]
fn a_value_with_a_line_break_keeps_it(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let (tab, builder, cx) = open(&env, cx, "SELECT name FROM things WHERE name = 'a\nb'");
    columns_of(&builder, 1, cx);
    draw(cx);
    draw(cx);
    assert_eq!(text(&tab, cx), "SELECT name FROM things WHERE name = 'a\nb'", "drawing writes nothing");
    let field = super::panel::Field::Value(super::panel::Clause::Where, 0);
    let state = cx.update(|_, cx| builder.read(cx).field(field)).expect("the value field is drawn");
    assert_eq!(cx.update(|_, cx| state.read(cx).value().to_string()), "'ab'");
    cx.update(|window, cx| state.update(cx, |state, cx| state.focus(window, cx)));
    cx.simulate_keystrokes("end");
    cx.simulate_input("x");
    draw(cx);
    let value = cx.update(|_, cx| match &builder.read(cx).design.filters[0] {
        Condition::Compare { value, .. } => value.clone(),
        other => panic!("{other:?}"),
    });
    assert_eq!(value, "'a\nb'x");
}
