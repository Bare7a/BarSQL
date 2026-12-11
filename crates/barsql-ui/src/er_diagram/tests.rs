// GPUI tests of the diagram view, built from tables in memory.
use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;

use barsql_core::{ColumnInfo, ConnectionConfig};
use gpui_kit::component::Root;
use gpui_kit::component::scroll::Scrollbar;
use gpui_kit::{
    App, AppContext as _, Bounds, Context, Entity, InteractiveElement as _, IntoElement, Modifiers, MouseButton,
    ParentElement as _, PinchEvent, Pixels, Point, Render, ScrollDelta, ScrollEvent, Styled as _, TestAppContext,
    TouchPhase, VisualTestContext, Window, div, point, px, size,
};

use super::layout::{BODY_PAD, BOX_W};
use super::{ErDiagram, MAX_TABLES, zoom};
use crate::file_dialogs::Stub;
use crate::test_support::Env;

type Tables = Vec<(String, Vec<ColumnInfo>)>;

fn column(name: &str, primary: bool, references: Option<&str>) -> ColumnInfo {
    ColumnInfo {
        name: name.into(),
        data_type: "integer".into(),
        is_primary: primary,
        is_foreign: references.is_some(),
        foreign_table: references.unwrap_or_default().into(),
        ..Default::default()
    }
}

// users ← posts ← comments, and tags on its own.
fn small() -> Tables {
    vec![
        ("users".into(), vec![column("id", true, None), column("name", false, None)]),
        ("posts".into(), vec![column("id", true, None), column("user_id", false, Some("users"))]),
        ("comments".into(), vec![column("post_id", false, Some("posts")), column("body", false, None)]),
        ("tags".into(), vec![column("label", false, None)]),
    ]
}

// Too big to read when it all fits.
fn big() -> Tables {
    (0..120)
        .map(|i| {
            let mut columns = vec![column("id", true, None)];
            if i > 0 {
                columns.push(column("parent_id", false, Some(&format!("t{:03}", (i * 7 + 3) % i))));
            }
            columns.extend((0..8).map(|c| column(&format!("c{c}"), false, None)));
            (format!("t{i:03}"), columns)
        })
        .collect()
}

struct Opened(Rc<RefCell<Vec<String>>>);

fn diagram(cx: &mut TestAppContext, tables: Tables) -> (Entity<ErDiagram>, Opened, &mut VisualTestContext) {
    let (view, opened, cx) = loading(cx);
    view.update(cx, |view, cx| view.set_tables(tables.len(), tables, cx));
    // The first frame measures the viewport, and the next one fits to it.
    for _ in 0..3 {
        draw(cx);
    }
    (view, opened, cx)
}

// A diagram whose tables haven't arrived.
fn loading(cx: &mut TestAppContext) -> (Entity<ErDiagram>, Opened, &mut VisualTestContext) {
    Env::new(cx);
    let opened = Rc::new(RefCell::new(Vec::new()));
    let slot = Rc::new(RefCell::new(None));
    let (out, record) = (slot.clone(), opened.clone());
    let window = cx.add_window(move |window, cx| {
        let on_open: super::OnOpen = Rc::new(move |name, _, _| record.borrow_mut().push(name));
        let connection = ConnectionConfig { id: "c".into(), ..Default::default() };
        let view = cx.new(|cx| ErDiagram::new("er".into(), connection, "main".into(), on_open, window, cx));
        *out.borrow_mut() = Some(view.clone());
        Root::new(view, window, cx)
    });
    let cx = VisualTestContext::from_window(window.into(), cx).into_mut();
    cx.simulate_resize(size(px(1200.), px(800.)));
    let view = slot.borrow_mut().take().unwrap();
    (view, Opened(opened), cx)
}

fn draw(cx: &mut VisualTestContext) {
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear(cx));
}

fn bounds(cx: &mut VisualTestContext, selector: &'static str) -> Bounds<Pixels> {
    draw(cx);
    cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is not drawn"))
}

fn click(cx: &mut VisualTestContext, selector: &'static str) {
    let at = bounds(cx, selector).center();
    cx.simulate_click(at, Modifiers::none());
    draw(cx);
}

fn zoom_of(view: &Entity<ErDiagram>, cx: &mut VisualTestContext) -> f32 {
    view.read_with(cx, |view, _| view.viewport.zoom)
}

fn offset(view: &Entity<ErDiagram>, cx: &mut VisualTestContext) -> Point<Pixels> {
    view.read_with(cx, |view, _| view.viewport.scroll.offset())
}

fn wheel(cx: &mut VisualTestContext, at: Point<Pixels>, dy: f32, modifiers: Modifiers) {
    cx.simulate_event(ScrollEvent {
        position: at,
        delta: ScrollDelta::Pixels(point(px(0.), px(dy))),
        modifiers,
        ..Default::default()
    });
    draw(cx);
}

// Where, in the content at 100%, the point `at` of the window is.
fn under(view: &Entity<ErDiagram>, at: Point<Pixels>, cx: &mut VisualTestContext) -> Point<Pixels> {
    let rem = cx.update(|window, _| window.rem_size());
    view.read_with(cx, |view, _| {
        let viewport = &view.viewport;
        let origin = viewport.scroll.bounds().origin + viewport.margin(rem, viewport.zoom) + viewport.scroll.offset();
        let local = at - origin;
        point(local.x / viewport.zoom, local.y / viewport.zoom)
    })
}

#[gpui_kit::test]
fn a_small_schema_opens_at_full_size(cx: &mut TestAppContext) {
    let (view, _, cx) = diagram(cx, small());
    assert_eq!(zoom_of(&view, cx), 1.);
}

// How to get around sits behind a "?" instead of along the toolbar.
#[gpui_kit::test]
fn the_toolbar_keeps_its_hint_behind_a_help_button(cx: &mut TestAppContext) {
    let (_, _, cx) = diagram(cx, small());
    bounds(cx, "er-help");
    assert!(cx.debug_bounds("er-note").is_none(), "nothing to say while every table shows");
}

// As wide as the tab gets in the smallest window.
#[gpui_kit::test]
fn a_narrow_toolbar_keeps_its_buttons_and_room_to_search(cx: &mut TestAppContext) {
    let (view, _, cx) = diagram(cx, small());
    view.update(cx, |view, cx| view.set_tables(MAX_TABLES + 140, small(), cx));
    cx.simulate_resize(size(px(500.), px(600.)));
    let bar = bounds(cx, "er-toolbar");
    for button in ["er-keys-only", "er-zoom-out", "er-zoom-reset", "er-zoom-in", "er-fit", "er-help"] {
        assert!(bounds(cx, button).right() <= bar.right(), "{button} sticks out of {bar:?}");
    }
    let (search, note) = (bounds(cx, "er-search"), bounds(cx, "er-note"));
    assert!(search.size.width >= px(65.) && note.size.width > px(0.), "{search:?} beside {note:?}");
}

// It opens fitted, unless that would be too small to read. Fit then shows it all.
#[gpui_kit::test]
fn a_big_schema_opens_readable_and_fit_shows_it_all(cx: &mut TestAppContext) {
    let (view, _, cx) = diagram(cx, big());
    assert_eq!(zoom_of(&view, cx), zoom::READABLE);
    click(cx, "er-fit");
    let rem = cx.update(|window, _| window.rem_size());
    let (zoom, content, viewport) = view.read_with(cx, |view, _| {
        (view.viewport.zoom, view.viewport.content(rem, view.viewport.zoom), view.viewport.scroll.bounds().size)
    });
    assert!(zoom < zoom::READABLE, "Fit goes further");
    assert!(content.width <= viewport.width + px(1.) && content.height <= viewport.height + px(1.));
}

#[gpui_kit::test]
fn the_buttons_step_through_the_zooms(cx: &mut TestAppContext) {
    let (view, _, cx) = diagram(cx, small());
    click(cx, "er-zoom-in");
    assert_eq!(zoom_of(&view, cx), 1.1);
    click(cx, "er-zoom-out");
    click(cx, "er-zoom-out");
    assert_eq!(zoom_of(&view, cx), 0.9);
    click(cx, "er-zoom-reset");
    assert_eq!(zoom_of(&view, cx), 1.);
}

#[gpui_kit::test]
fn command_wheel_zooms_around_the_pointer_and_a_plain_wheel_scrolls(cx: &mut TestAppContext) {
    let (view, _, cx) = diagram(cx, big());
    let at = bounds(cx, "er-diagram").center();
    let before = under(&view, at, cx);
    wheel(cx, at, 120., Modifiers::command());
    assert!(zoom_of(&view, cx) > zoom::READABLE, "zoomed in");
    let after = under(&view, at, cx);
    assert!((before.x - after.x).abs() < px(2.) && (before.y - after.y).abs() < px(2.), "{before:?} → {after:?}");
    let (zoom, scrolled) = (zoom_of(&view, cx), offset(&view, cx));
    wheel(cx, at, -80., Modifiers::none());
    assert_eq!(zoom_of(&view, cx), zoom, "a plain wheel doesn't zoom");
    assert!(offset(&view, cx).y < scrolled.y, "it scrolls");
}

// Zoomed in until it's taller than the view, it still scrolls up to its first tables.
#[gpui_kit::test]
fn a_zoomed_in_diagram_scrolls_up_to_its_top(cx: &mut TestAppContext) {
    let (view, _, cx) = diagram(cx, small());
    cx.simulate_resize(size(px(1200.), px(160.)));
    cx.update(|window, cx| {
        view.update(cx, |view, cx| {
            view.viewport.zoom_to(zoom::MAX, None, window.rem_size());
            view.viewport.scroll.set_offset(point(px(0.), px(0.)));
            cx.notify();
        })
    });
    let (area, rem) = (bounds(cx, "er-diagram"), cx.update(|window, _| window.rem_size()));
    let content = view.read_with(cx, |view, _| view.viewport.content(rem, view.viewport.zoom));
    assert!(content.height > area.size.height * 1.5, "{content:?} overflows {area:?}");
    // Boxes far below the view aren't built; tags, the highest, is.
    draw(cx);
    let tables: Vec<_> = ["er-table-0", "er-table-1", "er-table-2", "er-table-3"]
        .iter()
        .filter_map(|table| cx.debug_bounds(table))
        .collect();
    let top = tables.iter().map(|table| table.top()).fold(area.bottom(), |a, b| a.min(b));
    assert!(top >= area.top(), "the first tables start at {top:?}, above the view's top {:?}", area.top());
    let expected = view.read_with(cx, |view, _| {
        let at = view.layout.boxes[3];
        view.viewport.in_window((at.x, at.y), rem)
    });
    let drawn = bounds(cx, "er-table-3").origin;
    assert!((drawn - expected).x.abs() < px(1.) && (drawn - expected).y.abs() < px(1.), "{drawn:?}, not {expected:?}");
}

// A row's height alone rounds to whole pixels, an error that would build up down a long table.
#[gpui_kit::test]
fn a_long_tables_last_row_ends_at_its_box_at_any_zoom(cx: &mut TestAppContext) {
    let columns = (0..40).map(|c| column(&format!("c{c}"), c == 0, None)).collect();
    let (view, _, cx) = diagram(cx, vec![("wide".into(), columns)]);
    for zoom in [0.67, 0.9, 1.1, 1.25] {
        cx.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.viewport.zoom_to(zoom, None, window.rem_size());
                cx.notify();
            })
        });
        let (table, last) = (bounds(cx, "er-table-0"), bounds(cx, "er-row-0-39"));
        let pad = cx.update(|window, _| window.rem_size()) * (zoom * BODY_PAD);
        let gap = table.bottom() - px(1.) - pad - last.bottom();
        assert!(gap.abs() <= px(1.), "at {zoom} the last row ends {gap:?} off its padding above the box's bottom");
    }
}

// The bars lie over the view's right and bottom edges while the pointer is on it.
#[gpui_kit::test]
fn scrolled_to_its_end_the_last_tables_stay_clear_of_the_bars(cx: &mut TestAppContext) {
    let (view, _, cx) = diagram(cx, big());
    view.update(cx, |view, cx| {
        view.viewport.scroll.set_offset(point(px(-100_000.), px(-100_000.)));
        cx.notify();
    });
    let (rightmost, lowest) = view.read_with(cx, |view, _| {
        let boxes = &view.layout.boxes;
        let last = |key: &dyn Fn(usize) -> f32| (0..boxes.len()).max_by(|a, b| key(*a).total_cmp(&key(*b))).unwrap();
        (last(&|ix| boxes[ix].x), last(&|ix| boxes[ix].y + boxes[ix].h))
    });
    let table = |ix: usize| -> &'static str { format!("er-table-{ix}").leak() };
    let area = bounds(cx, "er-diagram");
    let (right, bottom) = (bounds(cx, table(rightmost)).right(), bounds(cx, table(lowest)).bottom());
    let bar = Scrollbar::width();
    assert!(area.right() - right >= bar, "{right:?} is under the bar from {:?}", area.right() - bar);
    assert!(area.bottom() - bottom >= bar, "{bottom:?} is under the bar from {:?}", area.bottom() - bar);
}

#[gpui_kit::test]
fn a_pinch_zooms(cx: &mut TestAppContext) {
    let (view, _, cx) = diagram(cx, small());
    let at = bounds(cx, "er-diagram").center();
    cx.simulate_event(PinchEvent { position: at, delta: -0.2, phase: TouchPhase::Moved, ..Default::default() });
    draw(cx);
    assert!((zoom_of(&view, cx) - 0.8).abs() < 1e-4);
}

#[gpui_kit::test]
fn a_drag_pans_without_picking_the_table_it_started_on(cx: &mut TestAppContext) {
    let (view, _, cx) = diagram(cx, big());
    let start = bounds(cx, "er-table-0").center();
    let before = offset(&view, cx);
    cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
    for step in 1..=5 {
        let at = start - point(px(20. * step as f32), px(10. * step as f32));
        cx.simulate_mouse_move(at, MouseButton::Left, Modifiers::none());
    }
    cx.simulate_mouse_up(start - point(px(100.), px(50.)), MouseButton::Left, Modifiers::none());
    draw(cx);
    let after = offset(&view, cx);
    assert_eq!((after.x - before.x, after.y - before.y), (px(-100.), px(-50.)), "the diagram follows the pointer");
    assert_eq!(view.read_with(cx, |view, _| view.selected), None);
}

struct Pair(Entity<ErDiagram>, Entity<ErDiagram>);

impl Render for Pair {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let half = |view: &Entity<ErDiagram>| div().flex_1().min_w_0().h_full().child(view.clone());
        div().flex().size_full().child(half(&self.0)).child(half(&self.1))
    }
}

// Every canvas hears every pan, so one that panned before mustn't follow another's.
#[gpui_kit::test]
fn a_pan_moves_only_its_own_canvas(cx: &mut TestAppContext) {
    Env::new(cx);
    let slot = Rc::new(RefCell::new(None));
    let out = slot.clone();
    let window = cx.add_window(move |window, cx| {
        let open = |id: &str, window: &mut Window, cx: &mut App| {
            let on_open: super::OnOpen = Rc::new(|_, _, _| {});
            let connection = ConnectionConfig { id: "c".into(), ..Default::default() };
            cx.new(|cx| ErDiagram::new(id.into(), connection, "main".into(), on_open, window, cx))
        };
        let (left, right) = (open("left", window, cx), open("right", window, cx));
        *out.borrow_mut() = Some((left.clone(), right.clone()));
        let pair = cx.new(|_| Pair(left, right));
        Root::new(pair, window, cx)
    });
    let cx = VisualTestContext::from_window(window.into(), cx).into_mut();
    cx.simulate_resize(size(px(1600.), px(800.)));
    let (left, right) = slot.borrow_mut().take().unwrap();
    for view in [&left, &right] {
        view.update(cx, |view, cx| view.set_tables(big().len(), big(), cx));
    }
    for _ in 0..3 {
        draw(cx);
    }
    let pan = |view: &Entity<ErDiagram>, cx: &mut VisualTestContext| {
        let start = view.read_with(cx, |view, _| view.viewport.scroll.bounds().center());
        cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
        for step in 1..=5 {
            let at = start - point(px(20. * step as f32), px(10. * step as f32));
            cx.simulate_mouse_move(at, MouseButton::Left, Modifiers::none());
        }
        cx.simulate_mouse_up(start - point(px(100.), px(50.)), MouseButton::Left, Modifiers::none());
        draw(cx);
    };
    let first = offset(&right, cx);
    pan(&right, cx);
    let (still, before) = (offset(&right, cx), offset(&left, cx));
    assert_ne!(still, first, "the right canvas panned");
    pan(&left, cx);
    assert_ne!(offset(&left, cx), before, "the left canvas follows the pointer");
    assert_eq!(offset(&right, cx), still, "the right one stays put");
}

// A menu or dialog drawn over the bottom right corner.
struct Covered(Entity<ErDiagram>);

impl Render for Covered {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let cover = div().absolute().right_0().bottom_0().w(px(400.)).h(px(300.)).occlude();
        div().relative().size_full().child(self.0.clone()).child(cover)
    }
}

#[gpui_kit::test]
fn command_wheel_over_a_menu_on_the_canvas_doesnt_zoom_it(cx: &mut TestAppContext) {
    Env::new(cx);
    let slot = Rc::new(RefCell::new(None));
    let out = slot.clone();
    let window = cx.add_window(move |window, cx| {
        let on_open: super::OnOpen = Rc::new(|_, _, _| {});
        let connection = ConnectionConfig { id: "c".into(), ..Default::default() };
        let view = cx.new(|cx| ErDiagram::new("er".into(), connection, "main".into(), on_open, window, cx));
        *out.borrow_mut() = Some(view.clone());
        let covered = cx.new(|_| Covered(view));
        Root::new(covered, window, cx)
    });
    let cx = VisualTestContext::from_window(window.into(), cx).into_mut();
    cx.simulate_resize(size(px(1200.), px(800.)));
    let view = slot.borrow_mut().take().unwrap();
    view.update(cx, |view, cx| view.set_tables(small().len(), small(), cx));
    for _ in 0..3 {
        draw(cx);
    }
    let area = bounds(cx, "er-diagram");
    let ctrl = Modifiers { control: true, ..Modifiers::none() };
    wheel(cx, area.bottom_right() - point(px(100.), px(100.)), 120., ctrl);
    assert_eq!(zoom_of(&view, cx), 1., "the cover takes the wheel");
    wheel(cx, area.center() - point(px(200.), px(0.)), 120., ctrl);
    assert!(zoom_of(&view, cx) > 1., "beside it the canvas zooms");
}

#[gpui_kit::test]
fn hovering_previews_a_tables_keys_and_a_click_keeps_them(cx: &mut TestAppContext) {
    let (view, opened, cx) = diagram(cx, small());
    let posts = bounds(cx, "er-table-1").center();
    cx.simulate_mouse_move(posts, None, Modifiers::none());
    draw(cx);
    assert_eq!(view.read_with(cx, |view, _| (view.hovered, view.selected)), (Some(1), None));
    click(cx, "er-table-1");
    assert_eq!(view.read_with(cx, |view, _| view.selected), Some(1));
    let empty = bounds(cx, "er-diagram").bottom_right() - point(px(30.), px(30.));
    cx.simulate_click(empty, Modifiers::none());
    draw(cx);
    assert_eq!(view.read_with(cx, |view, _| view.selected), None, "a click on empty space lets go");
    assert!(opened.0.borrow().is_empty(), "single clicks open nothing");
}

#[gpui_kit::test]
fn a_double_click_or_the_open_button_opens_a_table(cx: &mut TestAppContext) {
    let (_, opened, cx) = diagram(cx, small());
    let users = bounds(cx, "er-table-0").center();
    for click_count in [1, 2] {
        cx.simulate_event(gpui_kit::MouseDownEvent {
            button: MouseButton::Left,
            position: users,
            modifiers: Modifiers::none(),
            click_count,
            first_mouse: false,
        });
        cx.simulate_event(gpui_kit::MouseUpEvent {
            button: MouseButton::Left,
            position: users,
            modifiers: Modifiers::none(),
            click_count,
        });
    }
    draw(cx);
    assert_eq!(*opened.0.borrow(), ["users"]);
    click(cx, "er-table-1");
    click(cx, "er-open-1");
    assert_eq!(*opened.0.borrow(), ["users", "posts"]);
}

#[gpui_kit::test]
fn keys_only_shortens_the_boxes(cx: &mut TestAppContext) {
    let (_, _, cx) = diagram(cx, small());
    let full = bounds(cx, "er-table-0").size.height;
    click(cx, "er-keys-only");
    let keys = bounds(cx, "er-table-0").size.height;
    assert!(keys < full, "users drops its name row: {full:?} → {keys:?}");
}

#[gpui_kit::test]
fn search_picks_the_best_match_and_enter_steps_through_the_rest(cx: &mut TestAppContext) {
    let (view, _, cx) = diagram(cx, big());
    click(cx, "er-search");
    cx.simulate_input("t01");
    draw(cx);
    let picked = |cx: &mut VisualTestContext| view.read_with(cx, |view, _| (view.selected, view.search.matches.len()));
    assert_eq!(picked(cx), (Some(10), 10), "t010 to t019, by name");
    assert!(cx.debug_bounds("er-matches").is_some());
    cx.simulate_keystrokes("enter");
    draw(cx);
    assert_eq!(picked(cx).0, Some(11));
    cx.simulate_keystrokes("shift-enter shift-enter");
    draw(cx);
    assert_eq!(picked(cx).0, Some(19), "back past the first wraps to the last");
}

// Only boxes near the view are built, every box in it is, and one scrolled to comes in.
#[gpui_kit::test]
fn only_the_boxes_near_the_view_are_built(cx: &mut TestAppContext) {
    let (view, _, cx) = diagram(cx, big());
    cx.update(|window, cx| {
        view.update(cx, |view, cx| {
            view.viewport.zoom_to(zoom::MAX, None, window.rem_size());
            view.viewport.scroll.set_offset(point(px(0.), px(0.)));
            cx.notify();
        })
    });
    let (area, rem) = (bounds(cx, "er-diagram"), cx.update(|window, _| window.rem_size()));
    let table = |ix: usize| -> &'static str { format!("er-table-{ix}").leak() };
    let in_view: Vec<bool> = view.read_with(cx, |view, _| {
        let corner = |x: f32, y: f32| view.viewport.in_window((x, y), rem);
        let boxes = &view.layout.boxes;
        boxes
            .iter()
            .map(|at| Bounds::from_corners(corner(at.x, at.y), corner(at.x + BOX_W, at.y + at.h)))
            .map(|b| b.intersects(&area))
            .collect()
    });
    let built: Vec<bool> = (0..in_view.len()).map(|ix| cx.debug_bounds(table(ix)).is_some()).collect();
    for (ix, (&shown, &built)) in in_view.iter().zip(&built).enumerate() {
        assert!(!shown || built, "box {ix} is in view but not built");
    }
    let count = built.iter().filter(|&&b| b).count();
    assert!(count > 0 && count * 4 < in_view.len(), "{count} of {} boxes built", in_view.len());
    let far = (0..in_view.len()).rev().find(|&ix| !built[ix]).unwrap();
    cx.update(|window, cx| {
        view.update(cx, |view, cx| {
            view.centre_on(far, window);
            cx.notify();
        })
    });
    assert!(bounds(cx, table(far)).intersects(&area), "the far box comes into view");
}

#[gpui_kit::test]
fn an_svg_is_built_only_once_a_path_is_picked(cx: &mut TestAppContext) {
    let _env = Env::new(cx);
    let built = Rc::new(Cell::new(0));
    let save = |to: Option<PathBuf>, cx: &mut TestAppContext| {
        let built = built.clone();
        cx.update(|cx| {
            cx.set_global(Stub(to));
            let build = move |_: &App| {
                built.set(built.get() + 1);
                Some("<svg/>".to_string())
            };
            super::save_svg("main", build, cx);
        });
        cx.run_until_parked();
    };
    save(None, cx);
    assert_eq!(built.get(), 0, "cancelled, so nothing is built");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("main.svg");
    save(Some(path.clone()), cx);
    assert_eq!((built.get(), std::fs::read_to_string(&path).unwrap().as_str()), (1, "<svg/>"));
}

#[gpui_kit::test]
fn a_search_typed_while_loading_runs_when_the_tables_arrive(cx: &mut TestAppContext) {
    let (view, _, cx) = loading(cx);
    click(cx, "er-search");
    cx.simulate_input("t01");
    draw(cx);
    assert!(cx.debug_bounds("er-matches").is_none(), "no \"No matches\" while loading");
    view.update(cx, |view, cx| view.set_tables(big().len(), big(), cx));
    draw(cx);
    let picked = view.read_with(cx, |view, _| (view.selected, view.search.matches.len()));
    assert_eq!(picked, (Some(10), 10));
    cx.simulate_keystrokes("enter");
    draw(cx);
    assert_eq!(view.read_with(cx, |view, _| view.selected), Some(11), "Enter steps on");
}
