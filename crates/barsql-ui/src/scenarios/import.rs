use std::path::Path;

use gpui_kit::{Entity, TestAppContext};

use super::driver::{Driver, open};
use crate::file_dialogs::Stub;
use crate::import_dialog::{ImportDialog, Opened, Shown, Step};

const IMPORT_INTO_TABLE: usize = 5;

fn dialog(app: &mut Driver) -> Entity<ImportDialog> {
    app.cx.update(|_, cx| cx.try_global::<Opened>().and_then(|opened| opened.0.upgrade())).expect("the import dialog")
}

fn shown(app: &mut Driver) -> Shown {
    let dialog = dialog(app);
    app.cx.update(|_, cx| dialog.read(cx).shown(cx))
}

fn prepared<'a>(cx: &'a mut TestAppContext, seed: &str) -> Driver<'a> {
    let mut app = open(cx);
    app.seed(seed);
    app.connect();
    app.refresh_schema();
    app
}

// Stub makes the file picker return `path`. Waits until the file is read.
fn browse(app: &mut Driver, path: &Path) {
    app.cx.update(|_, cx| cx.set_global(Stub(Some(path.to_path_buf()))));
    app.click("import-browse");
    let dialog = dialog(app);
    app.settle(|cx| cx.update(|_, cx| dialog.read(cx).shown(cx).read));
}

// Next up to the last step, whose button imports.
fn import(app: &mut Driver) -> (i64, i64) {
    for _ in 0..3 {
        if app.shown("import-run") {
            break;
        }
        app.click("import-next");
    }
    app.click("import-run");
    let dialog = dialog(app);
    app.settle(|cx| {
        cx.update(|_, cx| {
            let shown = dialog.read(cx).shown(cx);
            !shown.running && (shown.result.is_some() || shown.error.is_some())
        })
    });
    shown(app).result.expect("an import result")
}

// Second from the end on SQLite, so Collapse all turning on as the schema loads can't shift it.
fn toolbar_import(app: &mut Driver) {
    app.menu_pick_from_end("schema-options", 1);
}

#[gpui_kit::test]
fn the_toolbar_import_opens_on_the_file_step(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    toolbar_import(&mut app);
    assert!(app.dialog_open());
    let state = shown(&mut app);
    assert!(state.step == Step::File && state.format.is_none() && state.has_header && !state.can_run);
    assert!(app.shown("import-drop") && app.shown("import-target-new"));
    assert!(!app.shown("import-delimiter"), "the parse options wait for the Preview step");
}

#[gpui_kit::test]
fn a_sql_file_goes_from_its_file_straight_to_the_import(cx: &mut TestAppContext) {
    let mut app = open(cx);
    app.connect();
    toolbar_import(&mut app);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("seed.sql");
    std::fs::write(
        &path,
        "CREATE TABLE e2e_seeded (id INTEGER);
INSERT INTO e2e_seeded VALUES (1);
",
    )
    .unwrap();
    browse(&mut app, &path);
    assert!(!app.shown("import-target-new"), "a script loads no table of its own");
    assert!(app.shown("import-step-1") && !app.shown("import-step-2"), "File and Import, nothing between");
    app.click("import-next");
    assert_eq!(shown(&mut app).step, Step::Import);
    assert!(app.shown("import-stop"), "Stop at the first error");
    assert_eq!(import(&mut app), (1, 0), "the INSERT's row");
    assert_eq!(app.query("SELECT count(*) FROM e2e_seeded")[0][0], barsql_core::Value::Int(1));
}

#[gpui_kit::test]
fn an_existing_table_target_lists_the_schemas_tables(cx: &mut TestAppContext) {
    let mut app = prepared(cx, "CREATE TABLE e2e_import_target (id INTEGER PRIMARY KEY, name TEXT)");
    toolbar_import(&mut app);
    app.click("import-target-existing");
    let state = shown(&mut app);
    assert!(state.tables.iter().any(|table| table == "e2e_import_target"), "{:?}", state.tables);
    assert!(state.existing.is_some() && !state.truncate, "Delete existing rows first starts unchecked");
}

#[gpui_kit::test]
fn the_tables_context_menu_opens_the_import_on_that_table(cx: &mut TestAppContext) {
    let mut app = prepared(cx, "CREATE TABLE e2e_import_ctx (id INTEGER PRIMARY KEY, name TEXT)");
    app.context_menu("tree:t:main.e2e_import_ctx", IMPORT_INTO_TABLE);
    assert!(app.dialog_open());
    assert_eq!(shown(&mut app).existing.as_deref(), Some("e2e_import_ctx"));
}

#[gpui_kit::test]
fn a_csv_loads_into_an_existing_table_counting_rows_against_the_file(cx: &mut TestAppContext) {
    let mut app = prepared(cx, "CREATE TABLE e2e_import_run (id INTEGER PRIMARY KEY, name TEXT)");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("people.csv");
    let rows: String = (1..=1200).map(|i| format!("{i},person {i}\n")).collect();
    std::fs::write(&path, format!("id,name\n{rows}")).unwrap();
    app.context_menu("tree:t:main.e2e_import_run", IMPORT_INTO_TABLE);
    browse(&mut app, &path);
    let state = shown(&mut app);
    assert_eq!((state.path.as_str(), state.preview_rows), (path.to_str().unwrap(), Some(1200)));
    assert_eq!(import(&mut app), (1200, 0), "Imported 1,200 rows, skipped 0");
    assert!(shown(&mut app).can_run, "Import is enabled again");
    assert_eq!(app.query("SELECT count(*) FROM e2e_import_run")[0][0], barsql_core::Value::Int(1200));
}

#[gpui_kit::test]
fn an_exported_csv_reimports_with_nulls_and_formula_text_intact(cx: &mut TestAppContext) {
    let mut app = prepared(
        cx,
        "CREATE TABLE e2e_roundtrip (id INTEGER, txt TEXT, note TEXT);
         INSERT INTO e2e_roundtrip VALUES (1, NULL, 'plain'), (2, '', '-not a number'), (3, 'x', '=1+2')",
    );
    app.run("SELECT * FROM e2e_roundtrip ORDER BY id;");
    app.click("export-results");
    app.menu_pick("export-format", 1);
    app.click("export-copy");
    app.pause();
    let csv = app.cx.read_from_clipboard().and_then(|item| item.text()).unwrap_or_default();
    assert_eq!(csv, "id,txt,note\n1,,plain\n2,\"\",'-not a number\n3,x,'=1+2");

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("roundtrip.csv");
    std::fs::write(&path, &csv).unwrap();
    app.context_menu("tree:t:main.e2e_roundtrip", IMPORT_INTO_TABLE);
    browse(&mut app, &path);
    assert_eq!(import(&mut app), (3, 0));
    let exact = "SELECT count(*) FROM e2e_roundtrip WHERE (id = 1 AND txt IS NULL AND note = 'plain')
        OR (id = 2 AND txt = '' AND note = '-not a number') OR (id = 3 AND txt = 'x' AND note = '=1+2')";
    assert_eq!(app.query(exact)[0][0], barsql_core::Value::Int(6), "each row came back exactly");
}

#[gpui_kit::test]
fn an_exported_json_reimports_with_nulls_and_quotes_intact(cx: &mut TestAppContext) {
    let mut app = prepared(
        cx,
        "CREATE TABLE e2e_json_rt (id INTEGER, txt TEXT, n REAL);
         INSERT INTO e2e_json_rt VALUES (1, NULL, 1.5), (2, '', NULL), (3, 'say \"hi\"', 0)",
    );
    app.run("SELECT * FROM e2e_json_rt ORDER BY id;");
    app.click("export-results");
    app.menu_pick("export-format", 2);
    app.click("export-copy");
    app.pause();
    let json = app.cx.read_from_clipboard().and_then(|item| item.text()).unwrap_or_default();
    assert!(
        json.starts_with(
            "[
  {"
        ),
        "{json}"
    );

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("roundtrip.json");
    std::fs::write(&path, &json).unwrap();
    app.context_menu("tree:t:main.e2e_json_rt", IMPORT_INTO_TABLE);
    browse(&mut app, &path);
    assert_eq!(shown(&mut app).format, Some(barsql_app::FileFormat::Json));
    assert_eq!(import(&mut app), (3, 0));
    let exact = "SELECT count(*) FROM e2e_json_rt WHERE (id = 1 AND txt IS NULL AND n = 1.5)
        OR (id = 2 AND txt = '' AND n IS NULL) OR (id = 3 AND txt = 'say \"hi\"' AND n = 0)";
    assert_eq!(app.query(exact)[0][0], barsql_core::Value::Int(6), "each row came back exactly");
}

// Enter walks the steps and imports on the last. Once the import is through it closes, so a second press can't
// load the file twice.
#[gpui_kit::test]
fn enter_walks_to_the_import_runs_it_and_closes(cx: &mut TestAppContext) {
    let mut app = prepared(cx, "CREATE TABLE e2e_import_enter (id INTEGER PRIMARY KEY, name TEXT)");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("enter.csv");
    std::fs::write(&path, "id,name\n1,ann\n2,bob\n").unwrap();
    app.context_menu("tree:t:main.e2e_import_enter", IMPORT_INTO_TABLE);
    browse(&mut app, &path);
    for want in [Step::Preview, Step::Columns, Step::Import] {
        app.keys("enter");
        assert_eq!(shown(&mut app).step, want);
    }
    assert!(shown(&mut app).result.is_none(), "nothing has run yet");
    app.keys("enter");
    let dialog = dialog(&mut app);
    app.settle(|cx| cx.update(|_, cx| dialog.read(cx).shown(cx).result.is_some()));
    assert!(app.dialog_open(), "the result shows");
    app.keys("enter");
    assert!(!app.dialog_open());
    assert_eq!(app.query("SELECT count(*) FROM e2e_import_enter")[0][0], barsql_core::Value::Int(2));
}
