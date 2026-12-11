use gpui_kit::TestAppContext;
use gpui_kit::component::ActiveTheme as _;

use super::driver::{Driver, open};
use crate::actions::{About, ThemeDark, ThemeLight, ThemeSystem, ToggleJsonPanel, ToggleSidebar};
use crate::state::set_setting;
use crate::theme::{ThemeChoice, choice};

#[gpui_kit::test]
fn the_shell_opens_with_the_sidebar_on_its_schema_panel(cx: &mut TestAppContext) {
    let mut app = open(cx);
    assert!(app.shown("sidebar"));
    assert!(app.shown("sidebar.schema"));
    assert!(!app.shown("json-panel"));
}

// View menu items just dispatch these actions.
#[gpui_kit::test]
fn the_view_menu_hides_and_shows_the_sidebar(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.dispatch(ToggleSidebar);
    assert!(!app.shown("sidebar"));
    app.dispatch(ToggleSidebar);
    assert!(app.shown("sidebar"));
}

#[gpui_kit::test]
fn the_view_menu_opens_and_closes_the_json_viewer(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.dispatch(ToggleJsonPanel);
    assert!(app.shown("json-panel"));
    app.dispatch(ToggleJsonPanel);
    assert!(!app.shown("json-panel"));
}

// The test platform reports a light system appearance.
#[gpui_kit::test]
fn the_theme_follows_the_system_until_a_mode_is_picked(cx: &mut TestAppContext) {
    let mut app = open(cx);
    let theme = |app: &mut super::driver::Driver| app.cx.update(|_, cx| (choice(cx), cx.theme().mode.is_dark()));
    assert_eq!(theme(&mut app), (ThemeChoice::System, false));
    app.dispatch(ThemeDark);
    assert_eq!(theme(&mut app), (ThemeChoice::Dark, true));
    app.dispatch(ThemeSystem);
    assert_eq!(theme(&mut app), (ThemeChoice::System, false));
    app.dispatch(ThemeLight);
    assert_eq!(theme(&mut app), (ThemeChoice::Light, false));
    app.cx.update(|window, cx| {
        set_setting(cx, "barsql-theme", "sepia");
        crate::theme::reapply(window, cx);
    });
    assert_eq!(theme(&mut app), (ThemeChoice::System, false), "a value that isn't a mode");
}

// The palette runs the picked command where it was opened from.
#[gpui_kit::test]
fn the_command_palette_runs_the_picked_command(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    app.set_sql("SELECT 7 AS n;");
    app.keys("mod-shift-p");
    assert!(app.dialog_open());
    app.type_text("run all");
    app.keys("enter");
    app.wait_idle();
    assert!(!app.dialog_open());
    assert_eq!(app.cell(0, 0).as_deref(), Some("7"));
}

// Editor commands show from the editor, and the transaction ones follow the tab's state.
#[gpui_kit::test]
fn the_command_palette_lists_what_the_focus_can_run(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    let labels = |app: &mut Driver| {
        let palette = app.workspace.update_in(app.cx, |ws, window, cx| ws.open_command_palette(window, cx));
        let palette = palette.expect("the palette opens");
        app.cx.run_until_parked();
        let labels = app.cx.update(|_, cx| palette.read(cx).labels());
        app.keys("escape");
        labels
    };
    let has = |labels: &[String], label: &str| labels.iter().any(|l| l == label);
    let idle = labels(&mut app);
    assert!(has(&idle, "Run all") && has(&idle, "Toggle sidebar") && has(&idle, "Begin transaction"), "{idle:?}");
    assert!(!has(&idle, "Commit transaction"));
    app.click("begin-txn");
    // A lone BEGIN leaves the tab idle before the server answers it.
    let tab = app.tab();
    app.settle(|cx| cx.update(|_, cx| tab.read(cx).in_transaction()));
    let open = labels(&mut app);
    assert!(has(&open, "Commit transaction") && has(&open, "Roll back transaction"), "{open:?}");
    assert!(!has(&open, "Begin transaction"));
}

// About copies the version and platform for a bug report, and its release notes are this version's.
#[gpui_kit::test]
fn about_copies_the_version_and_links_its_release_notes(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.dispatch(About);
    assert!(app.dialog_open());
    app.click("about-copy-version");
    let copied = app.cx.read_from_clipboard().and_then(|item| item.text());
    let version = barsql_app::VERSION;
    assert_eq!(copied, Some(format!("BarSQL {version} ({})", crate::about_dialog::platform())));
    app.click("about-release-notes");
    let notes = format!("https://github.com/Bare7a/BarSQL/releases/tag/v{version}");
    assert_eq!(app.cx.opened_url(), Some(notes));
}

#[gpui_kit::test]
fn a_setting_that_cannot_be_saved_says_so_once(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.env.block_writes("settings.json");
    app.dispatch(ThemeLight);
    assert_eq!(app.cx.update(|_, cx| choice(cx)), ThemeChoice::Light, "it applies anyway");
    let shown = app.error_toasts();
    assert!(shown.len() == 1 && shown[0].starts_with("Settings could not be saved"), "{shown:?}");
    app.dispatch(ThemeDark);
    assert_eq!(app.error_toasts().len(), 1, "once while saving keeps failing");
    app.env.unblock_writes("settings.json");
    app.dispatch(ThemeLight);
    app.env.block_writes("settings.json");
    app.dispatch(ThemeDark);
    assert_eq!(app.error_toasts().len(), 2, "again once a save got through in between");
}
