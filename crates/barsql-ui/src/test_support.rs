use std::time::Duration;

use barsql_app::BarApp;
use barsql_core::{ConnectionConfig, DriverType};
use gpui_kit::component::Root;
use gpui_kit::{
    AppContext as _, Context, Entity, Hsla, Pixels, Point, Quad, Render, ScaledPixels, TestAppContext,
    VisualTestContext, Window, point,
};

use crate::{actions, grid, list_nav, plan_view, saved_queries, schema, schema_tree, shortcuts, state, theme};

// "mod" means the platform's command key, as in the default shortcuts.
pub fn chord(keys: &str) -> String {
    keys.replace("mod-", if cfg!(target_os = "macos") { "cmd-" } else { "ctrl-" })
}

// A window with `build`'s view inside Root, like the app's, so dialogs can open.
pub fn in_root<V: Render>(
    cx: &mut TestAppContext,
    build: impl FnOnce(&mut Window, &mut Context<V>) -> V,
) -> (Entity<V>, &mut VisualTestContext) {
    let mut view = None;
    let handle = cx.add_window(|window, cx| {
        let entity = cx.new(|cx| build(window, cx));
        view = Some(entity.clone());
        Root::new(entity, window, cx)
    });
    (view.unwrap(), VisualTestContext::from_window(handle.into(), cx).into_mut())
}

pub struct Env {
    pub runtime: tokio::runtime::Runtime,
    dir: tempfile::TempDir,
    pub bar: BarApp,
    pub connection: ConnectionConfig,
}

impl Env {
    pub fn new(cx: &mut TestAppContext) -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_stack_size(barsql_app::WORKER_STACK)
            .enable_all()
            .build()
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let bar = BarApp::open(&data, runtime.handle().clone()).unwrap();
        let config = ConnectionConfig {
            name: "Local".into(),
            driver: DriverType::Sqlite,
            file_path: dir.path().join("ui.db").display().to_string(),
            color: "#22c55e".into(),
            ..Default::default()
        };
        let connection = runtime.block_on(bar.save_connection(config)).unwrap();
        let seed = "CREATE TABLE things AS WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 3000) \
                    SELECT i AS id, 'thing ' || i AS name FROM n";
        runtime.block_on(bar.execute_query(&connection.id, seed)).unwrap();
        let app = bar.clone();
        // App work runs on tokio threads, which wake the test executor from outside.
        cx.executor().allow_parking();
        cx.update(|cx| {
            gpui_kit::init(cx);
            gpui_kit::base::set_reduce_motion_preference(gpui_kit::base::ReduceMotionPreference::Reduce, cx);
            crate::syntax::init();
            crate::assets::load_fonts(cx);
            state::init(app, cx);
            schema::init(cx);
            saved_queries::init(cx);
            crate::theme_files::init(cx);
            theme::init(cx);
            actions::init(cx);
            grid::init(cx);
            crate::structure_tab::init(cx);
            plan_view::init(cx);
            schema_tree::init(cx);
            list_nav::init(cx);
            crate::editor_commands::init(cx);
            crate::query_builder::init(cx);
            crate::completion::init(cx);
            shortcuts::init(cx);
        });
        Self { runtime, dir, bar, connection }
    }

    pub fn block_writes(&self, file: &str) {
        let path = self.dir.path().join("data").join(file);
        let _ = std::fs::remove_file(&path);
        std::fs::create_dir(&path).unwrap();
    }

    pub fn unblock_writes(&self, file: &str) {
        std::fs::remove_dir(self.dir.path().join("data").join(file)).unwrap();
    }
}

// Work runs on tokio, outside the test executor, so wait for it in real time.
pub fn settle(cx: &mut VisualTestContext, mut done: impl FnMut(&mut VisualTestContext) -> bool) {
    for _ in 0..1000 {
        cx.run_until_parked();
        if done(cx) {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("timed out waiting for the UI to settle");
}

// Display scales, for what rounds to device pixels.
pub const SCALES: [f32; 7] = [1., 1.25, 1.5, 1.75, 2., 2.25, 3.];

// The thickness GPUI gives a border `width` px wide, in device pixels.
pub fn stroke(width: f32, scale: f32) -> usize {
    (width * scale - 0.5).ceil() as usize
}

// How thick each stroke of `color` is that a line across or down the window crosses, in device pixels.
pub fn strokes(color: Hsla, from: Point<Pixels>, to: Point<Pixels>, cx: &mut VisualTestContext) -> Vec<usize> {
    let (quads, scale) = cx.update(|window, cx| {
        window.draw(cx).clear(cx);
        (window.painted_quads(), window.scale_factor())
    });
    let [from, to] = [from, to].map(|at| at.map(|at| (f32::from(at) * scale).floor()));
    let along = |from: f32, to: f32, n: usize| if to > from { from + n as f32 } else { from };
    let mut strokes = vec![0];
    for n in 0..(to.x - from.x).max(to.y - from.y) as usize {
        let center = point(along(from.x, to.x, n), along(from.y, to.y, n)).map(|at| ScaledPixels(at + 0.5));
        let covers = |quad: &&Quad| quad.bounds.contains(&center) && quad.content_mask.bounds.contains(&center);
        let shown = quads.iter().rev().find(covers).and_then(|quad| quad.background.as_solid());
        match shown == Some(color) {
            true => *strokes.last_mut().unwrap() += 1,
            false => strokes.push(0),
        }
    }
    strokes.retain(|&thickness| thickness > 0);
    strokes
}

// As a person types: each key's tasks finish and a frame draws before the next key.
pub fn type_slowly(cx: &mut VisualTestContext, text: &str) {
    for ch in text.chars() {
        cx.simulate_input(&ch.to_string());
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
    }
}

// The device row the open dialog's top lands on. Equal rows can differ in the last float digit.
pub fn dialog_row(scale: f32, cx: &mut VisualTestContext) -> f32 {
    cx.update(|window, cx| window.draw(cx).clear(cx));
    (f32::from(cx.debug_bounds("dialog-0").expect("the dialog is drawn").top()) * scale).round()
}

// GPUI Kit rounds a dialog's place to whole points, and the row rounds it again to a device pixel.
pub fn assert_dialog_holds_its_row(rems: f32, rows: [f32; 2], scale: f32, cx: &mut VisualTestContext) {
    let top = cx.update(|window, _| f32::from(window.rem_size()) * rems * scale);
    assert_eq!(rows[0], rows[1], "at {scale}x");
    assert!((rows[0] - top).abs() <= 0.5 * scale + 0.5, "at {scale}x the top is on row {}, not near {top}", rows[0]);
}
