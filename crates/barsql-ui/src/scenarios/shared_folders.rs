use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use barsql_core::SharedFolder;
use barsql_core::shared::query_id;
use gpui_kit::{Entity, TestAppContext, px};

use super::driver::{Driver, open, selector};
use crate::file_dialogs::Stub;
use crate::saved_panel::SavedPanel;
use crate::{saved_queries, state, theme};

fn panel(app: &mut Driver) -> Entity<SavedPanel> {
    let sidebar = app.sidebar();
    app.cx.update(|_, cx| sidebar.read(cx).panels().1)
}

fn groups(app: &mut Driver) -> Vec<(String, usize, bool)> {
    let panel = panel(app);
    app.cx.update(|_, cx| panel.read(cx).groups(cx))
}

fn listed(app: &mut Driver) -> Vec<(String, bool)> {
    let panel = panel(app);
    app.cx.update(|_, cx| panel.read(cx).listed(cx))
}

fn names(app: &mut Driver) -> Vec<String> {
    listed(app).into_iter().map(|(name, _)| name).collect()
}

fn linked_id(app: &mut Driver) -> String {
    let tab = app.tab();
    app.cx.update(|_, cx| tab.read(cx).saved_query_id().to_string())
}

fn repo(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for (file, sql) in files {
        write(dir.path(), file, sql);
    }
    dir
}

fn write(root: &Path, file: &str, sql: &str) {
    let path = root.join(file);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, sql).unwrap();
}

fn read(root: &Path, file: &str) -> String {
    fs::read_to_string(root.join(file)).unwrap()
}

fn link(app: &mut Driver, dir: &Path) -> SharedFolder {
    let folder = app.env.bar.add_shared_folder(dir, &app.connection.id).unwrap();
    rescan(app);
    folder
}

// As when the window comes back after a `git pull`.
fn rescan(app: &mut Driver) {
    app.cx.update(|_, cx| {
        saved_queries::refresh(cx);
        saved_queries::rescan(cx);
    });
    app.pause();
}

fn save_as(app: &mut Driver, sql: &str, name: &str) {
    app.set_sql(sql);
    app.click("save-query");
    assert!(app.dialog_open(), "the name prompt");
    app.keys("mod-a");
    app.type_text(name);
    app.keys("enter");
    assert!(!app.dialog_open());
    app.pause();
}

#[gpui_kit::test]
fn the_saved_list_shows_groups_only_while_a_folder_is_linked(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    save_as(&mut app, "SELECT 1 AS mine;", "Mine");
    app.click("sidebar.saved");
    assert!(groups(&mut app).is_empty(), "the plain list");
    let dir = repo(&[("Top.sql", "SELECT 2"), ("reports/Churn.sql", "SELECT 3"), ("notes.txt", "x")]);
    let picked = dir.path().to_path_buf();
    app.cx.update(|_, cx| cx.set_global(Stub(Some(picked))));
    app.menu_pick("saved-options", 5);
    app.pause();
    let folder = app.cx.update(|_, cx| saved_queries::folders(cx)[0].clone());
    let label = folder.label(&[]);
    assert_eq!(groups(&mut app), [("Personal".to_string(), 1, false), (label.clone(), 2, false)]);
    assert_eq!(names(&mut app), ["Mine", "reports/Churn", "Top"]);

    let header = selector(format!("saved-group-{}", folder.id));
    app.click(header);
    assert_eq!(groups(&mut app)[1], (label.clone(), 2, true), "a click collapses it");
    app.keys("right");
    assert_eq!(groups(&mut app)[1], (label.clone(), 2, false), "Right opens it");
    app.keys("left");
    assert_eq!(groups(&mut app)[1], (label, 2, true), "Left closes it");

    app.menu_pick("saved-options", 5);
    assert!(groups(&mut app).is_empty(), "unlinking the last folder brings the plain list back");
    assert_eq!(names(&mut app), ["Mine"]);
    assert!(dir.path().join("Top.sql").exists(), "the files stay");
}

// Rows are placed by height, so the text must fill each one at every scale and zoom.
#[gpui_kit::test]
fn query_rows_keep_their_height_in_groups(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    save_as(&mut app, "SELECT 1 AS mine;", "Mine");
    app.click("sidebar.saved");
    let looks = [1., 1.25, 1.5, 2.].into_iter().flat_map(|scale| [13., 15., 22.].map(|zoom| (scale, zoom)));
    let heights = |app: &mut Driver| {
        let heights = looks.clone().map(|(scale, zoom)| {
            app.cx.simulate_scale_factor_change(scale);
            app.cx.update(|window, cx| theme::set_zoom(zoom, window, cx));
            let (row, text) = (app.bounds("saved-row-0").unwrap(), app.bounds("saved-text-0").unwrap());
            let (top, bottom) = (text.top() - row.top(), row.bottom() - text.bottom());
            // Edges snap to device pixels, so the two gaps can differ by one.
            let device = px(1. / scale + 0.01);
            assert!(
                bottom >= px(0.) && (top - bottom).abs() <= device,
                "at {scale}x and {zoom}px, {text:?} in {row:?}"
            );
            row.size.height
        });
        heights.collect::<Vec<_>>()
    };
    let plain = heights(&mut app);
    let dir = repo(&[("a.sql", "SELECT 2")]);
    link(&mut app, dir.path());
    assert_eq!(groups(&mut app).len(), 2);
    assert_eq!(heights(&mut app), plain);
}

#[gpui_kit::test]
fn a_query_saved_to_a_shared_folder_is_a_file_there(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    let dir = repo(&[]);
    let folder = link(&mut app, dir.path());
    app.set_sql("SELECT 42 AS answer;");
    app.click("save-query");
    app.keys("mod-a");
    app.type_text("Answers/The answer");
    app.menu_pick("prompt-choice", 1);
    assert!(app.dialog_open(), "picking doesn't save");
    app.keys("enter");
    assert!(!app.dialog_open(), "Enter saves after a choice");
    assert_eq!(read(dir.path(), "Answers/The answer.sql"), "SELECT 42 AS answer;");
    assert_eq!(app.titles(), ["Answers/The answer"]);
    assert_eq!(linked_id(&mut app), query_id(&folder.id, "Answers/The answer.sql"));

    app.click("new-tab");
    save_as(&mut app, "SELECT 7", "Seven");
    assert_eq!(read(dir.path(), "Seven.sql"), "SELECT 7", "the dialog remembers the folder");
}

#[gpui_kit::test]
fn a_shared_tab_follows_its_file_on_disk(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    let dir = repo(&[("a.sql", "SELECT 1")]);
    link(&mut app, dir.path());
    app.click("sidebar.saved");
    app.click("saved-row-0");
    assert_eq!(app.sql(), "SELECT 1");

    write(dir.path(), "a.sql", "SELECT 22");
    rescan(&mut app);
    assert_eq!(app.sql(), "SELECT 22", "a tab without edits reloads");
    assert!(!app.shown("disk-changed"));

    app.set_sql("SELECT 3");
    write(dir.path(), "a.sql", "SELECT 444");
    rescan(&mut app);
    assert!(app.shown("disk-changed"), "a tab with edits asks");
    assert_eq!(app.sql(), "SELECT 3");
    app.click("disk-keep");
    assert!(!app.shown("disk-changed"));
    app.click("save-query");
    assert_eq!(read(dir.path(), "a.sql"), "SELECT 3", "saving writes the kept edits over the file");

    app.set_sql("SELECT 5");
    write(dir.path(), "a.sql", "SELECT 6666");
    rescan(&mut app);
    app.click("disk-reload");
    assert_eq!(app.sql(), "SELECT 6666");
    let tab = app.tab();
    assert!(!app.cx.update(|_, cx| tab.read(cx).is_dirty(cx)), "reloading leaves nothing to save");
}

#[gpui_kit::test]
fn the_disk_bar_goes_once_the_file_and_the_edits_agree(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    let dir = repo(&[("a.sql", "SELECT 1")]);
    link(&mut app, dir.path());
    app.click("sidebar.saved");
    app.click("saved-row-0");
    app.set_sql("SELECT 2");
    write(dir.path(), "a.sql", "SELECT 33");
    rescan(&mut app);
    assert!(app.shown("disk-changed"));
    write(dir.path(), "a.sql", "SELECT 1");
    rescan(&mut app);
    assert!(!app.shown("disk-changed"), "the file is back to what the tab saved");
    assert_eq!(app.sql(), "SELECT 2", "the edits stay");

    app.set_sql("SELECT 444");
    write(dir.path(), "a.sql", "SELECT 444");
    rescan(&mut app);
    assert!(!app.shown("disk-changed"), "the edits already match the file");
    let tab = app.tab();
    assert!(!app.cx.update(|_, cx| tab.read(cx).is_dirty(cx)));
}

#[gpui_kit::test]
fn a_tab_whose_file_is_gone_says_so_until_saved(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    let dir = repo(&[("a.sql", "SELECT 1")]);
    let folder = link(&mut app, dir.path());
    app.click("sidebar.saved");
    app.click("saved-row-0");
    fs::remove_file(dir.path().join("a.sql")).unwrap();
    rescan(&mut app);
    assert!(app.shown("disk-changed") && !app.shown("disk-reload"), "deleted or moved");
    app.click("save-query");
    assert_eq!(read(dir.path(), "a.sql"), "SELECT 1", "saving writes it again");
    assert!(!app.shown("disk-changed"));

    // Renamed in the panel, its old id is gone for a moment.
    app.hover("saved-row-0");
    app.click("saved-rename-0");
    app.keys("mod-a");
    app.type_text("b");
    app.keys("enter");
    app.pause();
    assert_eq!(linked_id(&mut app), query_id(&folder.id, "b.sql"));
    assert!(!app.shown("disk-changed"));
}

// Windows line endings in the editor still match the file BarSQL wrote with plain ones.
#[gpui_kit::test]
fn a_saved_tab_doesnt_reload_its_own_save(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    let dir = repo(&[("a.sql", "SELECT 1")]);
    link(&mut app, dir.path());
    app.click("sidebar.saved");
    app.click("saved-row-0");
    app.set_sql("SELECT 2\r\nFROM t");
    let typed = app.sql();
    app.click("save-query");
    rescan(&mut app);
    assert_eq!(read(dir.path(), "a.sql"), "SELECT 2\nFROM t");
    assert_eq!(app.sql(), typed, "no reload");
    assert!(!app.shown("disk-changed"));
    let tab = app.tab();
    assert!(!app.cx.update(|_, cx| tab.read(cx).is_dirty(cx)));
}

#[gpui_kit::test]
fn deleting_or_forgetting_leaves_no_pins_behind(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    let dir = repo(&[("a.sql", "SELECT 1"), ("b.sql", "SELECT 2")]);
    let folder = link(&mut app, dir.path());
    app.click("sidebar.saved");
    for row in ["0", "1"] {
        app.hover(selector(format!("saved-row-{row}")));
        app.click(selector(format!("saved-pin-{row}")));
    }
    app.hover("saved-row-0");
    app.click("saved-delete-0");
    app.confirm_dialog();
    let pinned = |app: &mut Driver| app.cx.update(|_, cx| saved_queries::pinned(cx).to_vec());
    assert_eq!(pinned(&mut app), [query_id(&folder.id, "b.sql")], "the deleted query's pin goes");
    app.click(selector(format!("saved-group-{}", folder.id)));
    app.menu_pick("saved-options", 5);
    assert!(pinned(&mut app).is_empty(), "so do a forgotten folder's");
    let collapsed: BTreeSet<String> = app.cx.update(|_, cx| state::setting_json(cx, "barsql-saved-collapsed"));
    assert!(!collapsed.contains(&folder.id), "and its group's state");
}

#[gpui_kit::test]
fn a_query_moved_to_a_folder_takes_its_tab_along(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    save_as(&mut app, "SELECT 1 AS moved;", "Movable");
    let dir = repo(&[]);
    let folder = link(&mut app, dir.path());
    app.click("sidebar.saved");
    app.context_submenu("saved-row-0", 4, 0);
    assert_eq!(read(dir.path(), "Movable.sql"), "SELECT 1 AS moved;");
    assert_eq!(groups(&mut app), [(folder.label(&[]), 1, false)], "the library is empty, so its group hides");
    assert_eq!(linked_id(&mut app), query_id(&folder.id, "Movable.sql"));
    assert!(app.env.bar.list_saved_queries("").iter().all(|query| query.folder_id == folder.id));
}

#[gpui_kit::test]
fn renaming_a_shared_query_renames_its_file_and_keeps_its_pin(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    let dir = repo(&[("old.sql", "SELECT 1")]);
    let folder = link(&mut app, dir.path());
    app.click("sidebar.saved");
    app.hover("saved-row-0");
    app.click("saved-pin-0");
    app.click("saved-row-0");
    app.click("rename-query");
    app.keys("mod-a");
    app.type_text("reports/new");
    app.keys("enter");
    app.pause();
    assert!(!dir.path().join("old.sql").exists());
    assert_eq!(read(dir.path(), "reports/new.sql"), "SELECT 1");
    let active = app.active();
    assert_eq!(app.titles()[active], "reports/new");
    assert_eq!(linked_id(&mut app), query_id(&folder.id, "reports/new.sql"));
    assert_eq!(listed(&mut app), [("reports/new".to_string(), true)]);
}

#[gpui_kit::test]
fn save_as_copies_a_linked_query_and_follows_the_copy(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    save_as(&mut app, "SELECT 1 AS original;", "Original");
    app.set_sql("SELECT 2 AS copy;");
    app.menu_pick("save-menu", 1);
    assert!(app.dialog_open());
    app.keys("mod-a");
    app.type_text("Copy");
    app.keys("enter");
    app.pause();
    assert_eq!(app.titles(), ["Copy"]);
    let mut saved: Vec<(String, String)> =
        app.env.bar.list_saved_queries("").into_iter().map(|query| (query.name, query.sql)).collect();
    saved.sort();
    assert_eq!(
        saved,
        [("Copy".to_string(), "SELECT 2 AS copy;".to_string()), ("Original".into(), "SELECT 1 AS original;".into())]
    );
}
