use std::cell::{Cell, RefCell};
use std::path::Path;
use std::rc::Rc;

use barsql_app::{FileFormat, ImportDone, ImportEvent, ImportResult};
use barsql_core::Value;
use gpui_kit::component::Root;
use gpui_kit::{AppContext as _, Entity, ExternalPaths, FileDropEvent, TestAppContext, VisualTestContext};

use super::{Hooks, ImportDialog, Step, Target, fits, table_name_for};
use crate::i18n::I18n;
use crate::test_support::{Env, settle};

struct Fixture {
    dialog: Entity<ImportDialog>,
    imported: Rc<Cell<usize>>,
    opened: Rc<RefCell<Vec<(String, String)>>>,
}

fn open<'a>(env: &Env, cx: &'a mut TestAppContext) -> (Fixture, &'a mut VisualTestContext) {
    let connection = env.connection.clone();
    let (imported, opened) = (Rc::new(Cell::new(0)), Rc::new(RefCell::new(Vec::new())));
    let slot = Rc::new(RefCell::new(None));
    let (out, count, tables) = (slot.clone(), imported.clone(), opened.clone());
    let window = cx.add_window(move |window, cx| {
        let hooks = Hooks {
            imported: Rc::new(move |_| count.set(count.get() + 1)),
            open: Rc::new(move |schema, table, _, _| tables.borrow_mut().push((schema, table))),
        };
        let view =
            cx.new(|cx| ImportDialog::new(connection, "main".into(), vec!["things".into()], None, hooks, window, cx));
        *out.borrow_mut() = Some(view.clone());
        Root::new(view, window, cx)
    });
    let cx = VisualTestContext::from_window(window.into(), cx).into_mut();
    let dialog = slot.borrow_mut().take().unwrap();
    (Fixture { dialog, imported, opened }, cx)
}

fn file(dir: &tempfile::TempDir, name: &str, content: impl AsRef<[u8]>) -> std::path::PathBuf {
    let path = dir.path().join(name);
    std::fs::write(&path, content).unwrap();
    path
}

// Picks the file and waits until it's read.
fn choose(f: &Fixture, cx: &mut VisualTestContext, path: &Path) {
    let path = path.display().to_string();
    f.dialog.update_in(cx, |dialog, window, cx| dialog.choose(path, window, cx));
    settle(cx, |cx| f.dialog.read_with(cx, |d, _| !d.previewing && d.format.is_some()));
}

fn run(f: &Fixture, cx: &mut VisualTestContext) -> ImportResult {
    f.dialog.update_in(cx, |dialog, window, cx| dialog.run(window, cx));
    settle(cx, |cx| f.dialog.read_with(cx, |d, _| d.running.is_none() && (d.result.is_some() || d.error.is_some())));
    f.dialog
        .read_with(cx, |d, _| d.result.clone())
        .unwrap_or_else(|| panic!("{:?}", f.dialog.read_with(cx, |d, _| d.error.clone())))
}

fn query(env: &Env, sql: &str) -> Vec<Vec<Value>> {
    env.runtime.block_on(env.bar.execute_query(&env.connection.id, sql)).unwrap().rows
}

fn step(f: &Fixture, cx: &mut VisualTestContext) -> Step {
    f.dialog.read_with(cx, |d, _| d.step)
}

fn draw(cx: &mut VisualTestContext) {
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear(cx));
}

fn enter(f: &Fixture, cx: &mut VisualTestContext) {
    f.dialog.update_in(cx, |dialog, window, cx| dialog.enter(window, cx));
}

#[gpui_kit::test]
fn an_import_that_hit_a_bug_says_so_in_the_ui_language(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    cx.update(|cx| cx.set_global(I18n::new("de")));
    let (f, cx) = open(&env, cx);
    let done = ImportDone { error: "BarSQL hit a bug.".into(), bug: true, ..Default::default() };
    f.dialog.update(cx, |dialog, cx| dialog.apply(ImportEvent::Done(done), cx));
    let said = "In BarSQL ist ein interner Fehler aufgetreten. Details stehen in crash.log im Datenordner.";
    assert_eq!(f.dialog.read_with(cx, |dialog, _| dialog.error.clone()).as_deref(), Some(said));
}

#[gpui_kit::test]
fn a_csv_previews_then_loads_into_a_new_table(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let dir = tempfile::tempdir().unwrap();
    let path = file(&dir, "people list.csv", "name,age,active\nann,31,true\nbob,,false\n");
    let (f, cx) = open(&env, cx);
    choose(&f, cx, &path);
    let (format, columns, types, table) = f.dialog.read_with(cx, |d, cx| {
        let preview = d.preview.clone().unwrap();
        (d.format, preview.columns, d.column_types.clone(), d.new_table.read(cx).value().to_string())
    });
    assert_eq!(format, Some(FileFormat::Csv));
    assert_eq!(columns, ["name", "age", "active"]);
    assert_eq!(types, ["text", "int", "bool"]);
    assert_eq!(table, "people_list");
    let result = run(&f, cx);
    assert_eq!((result.inserted, result.skipped, result.cancelled), (2, 0, false));
    assert_eq!(f.imported.get(), 1);
    assert_eq!(
        query(&env, "SELECT name, age FROM people_list ORDER BY name"),
        [vec![Value::Text("ann".into()), Value::Int(31)], vec![Value::Text("bob".into()), Value::Null]]
    );
}

#[gpui_kit::test]
fn a_json_file_loads_its_nested_values_into_a_json_column(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let dir = tempfile::tempdir().unwrap();
    let path = file(&dir, "crew.json", r#"[{"id": 1, "who": {"name": "ann"}}, {"id": 2, "who": null}]"#);
    let (f, cx) = open(&env, cx);
    choose(&f, cx, &path);
    let (format, types) = f.dialog.read_with(cx, |d, _| (d.format, d.column_types.clone()));
    assert_eq!((format, types), (Some(FileFormat::Json), vec!["int".to_string(), "json".to_string()]));
    assert_eq!(run(&f, cx).inserted, 2);
    assert_eq!(
        query(&env, "SELECT who FROM crew ORDER BY id"),
        [vec![Value::Text("{\"name\": \"ann\"}".into())], vec![Value::Null]]
    );
}

// Excel saves CSV in Windows-1252, where é is one byte that isn't UTF-8.
#[gpui_kit::test]
fn a_csv_that_isnt_utf8_says_so_in_the_preview(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let dir = tempfile::tempdir().unwrap();
    let path = file(&dir, "cafes.csv", b"name\ncaf\xe9\n");
    let (f, cx) = open(&env, cx);
    choose(&f, cx, &path);
    assert!(f.dialog.read_with(cx, |d, _| d.preview.as_ref().is_some_and(|p| p.not_utf8)));
    f.dialog.update(cx, |dialog, cx| dialog.go(Step::Preview, cx));
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear(cx));
    assert!(cx.debug_bounds("import-not-utf8").is_some(), "the preview warns");
}

#[gpui_kit::test]
fn a_sql_script_skips_the_table_steps_and_runs_its_statements(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let dir = tempfile::tempdir().unwrap();
    let script =
        "CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT);\nINSERT INTO notes (body) VALUES ('a'), ('b');\n";
    let path = file(&dir, "seed.sql", script);
    let (f, cx) = open(&env, cx);
    choose(&f, cx, &path);
    let steps = f.dialog.read_with(cx, |d, _| d.steps().to_vec());
    assert_eq!(steps, [Step::File, Step::Import]);
    let result = run(&f, cx);
    assert_eq!((result.statements, result.skipped), (2, 0));
    assert_eq!(f.imported.get(), 1);
    assert_eq!(query(&env, "SELECT count(*) FROM notes")[0][0], Value::Int(2));
}

#[gpui_kit::test]
fn next_and_back_walk_the_steps_the_file_has_reached(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let dir = tempfile::tempdir().unwrap();
    let path = file(&dir, "people.csv", "id,name\n1,ann\n");
    let (f, cx) = open(&env, cx);
    assert_eq!(step(&f, cx), Step::File);
    assert_eq!(f.dialog.read_with(cx, |d, _| d.next_step()), None, "nothing to preview yet");
    choose(&f, cx, &path);
    for want in [Step::Preview, Step::Columns, Step::Import] {
        f.dialog.update(cx, |dialog, cx| dialog.next(cx));
        assert_eq!(step(&f, cx), want);
    }
    assert_eq!(f.dialog.read_with(cx, |d, _| d.next_step()), None);
    let back = f.dialog.read_with(cx, |d, _| d.back_step());
    assert_eq!(back, Some(Step::Columns));
    f.dialog.update(cx, |dialog, cx| dialog.go(Step::File, cx));
    assert_eq!(step(&f, cx), Step::File);
}

// Next leads up to the last step, and only there does the footer import, so the summary is always seen first.
#[gpui_kit::test]
fn only_the_last_step_imports(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let dir = tempfile::tempdir().unwrap();
    let path = file(&dir, "people.csv", "id,name\n1,ann\n2,bob\n");
    let (f, cx) = open(&env, cx);
    choose(&f, cx, &path);
    for _ in 0..3 {
        draw(cx);
        let at = step(&f, cx);
        assert!(cx.debug_bounds("import-next").is_some(), "Next on {at:?}");
        assert!(cx.debug_bounds("import-run").is_none(), "no Import on {at:?}");
        f.dialog.update(cx, |dialog, cx| dialog.next(cx));
    }
    assert_eq!(step(&f, cx), Step::Import);
    draw(cx);
    assert!(cx.debug_bounds("import-run").is_some() && cx.debug_bounds("import-next").is_none());
    assert_eq!(run(&f, cx).inserted, 2);
}

// The delete is picked beside the button it runs before, which then names it, and the summary warns.
#[gpui_kit::test]
fn deleting_existing_rows_is_picked_beside_the_import_and_named_on_its_button(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    for sql in ["CREATE TABLE crew (id INTEGER, name TEXT)", "INSERT INTO crew VALUES (1, 'old')"] {
        env.runtime.block_on(env.bar.execute_query(&env.connection.id, sql)).unwrap();
    }
    let dir = tempfile::tempdir().unwrap();
    let path = file(&dir, "crew.csv", "id,name\n2,new\n");
    let (f, cx) = open(&env, cx);
    f.dialog.update_in(cx, |dialog, window, cx| {
        dialog.set_target(Target::Existing, window, cx);
        dialog.set_existing("crew".into(), window, cx);
    });
    choose(&f, cx, &path);
    draw(cx);
    assert!(cx.debug_bounds("import-truncate").is_none(), "not among the File step's fields");
    f.dialog.update(cx, |dialog, cx| dialog.go(Step::Import, cx));
    draw(cx);
    assert_eq!(f.dialog.read_with(cx, |d, cx| d.run_label(cx)).as_ref(), "Import 1 row");
    assert!(cx.debug_bounds("import-emptied").is_none());
    let tick = cx.debug_bounds("import-truncate").expect("Delete existing rows first").center();
    cx.simulate_click(tick, gpui_kit::Modifiers::none());
    draw(cx);
    assert_eq!(f.dialog.read_with(cx, |d, cx| d.run_label(cx)).as_ref(), "Delete rows and import");
    assert!(cx.debug_bounds("import-emptied").is_some(), "the summary warns");
    assert_eq!(run(&f, cx).inserted, 1);
    assert_eq!(query(&env, "SELECT name FROM crew"), [vec![Value::Text("new".into())]]);
}

#[gpui_kit::test]
fn read_as_reads_the_file_again_that_way(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let dir = tempfile::tempdir().unwrap();
    let path = file(&dir, "rows.txt", "{\"a\":1}\n{\"a\":2}\n");
    let (f, cx) = open(&env, cx);
    choose(&f, cx, &path);
    assert_eq!(f.dialog.read_with(cx, |d, _| d.format), Some(FileFormat::Json));
    f.dialog.update_in(cx, |dialog, window, cx| dialog.set_format(FileFormat::Csv, window, cx));
    settle(cx, |cx| {
        f.dialog.read_with(cx, |d, _| !d.previewing && d.preview.as_ref().is_some_and(|p| p.json_shape.is_none()))
    });
    assert_eq!(f.dialog.read_with(cx, |d, _| d.format), Some(FileFormat::Csv));
    f.dialog.update_in(cx, |dialog, window, cx| dialog.set_format(FileFormat::Sql, window, cx));
    settle(cx, |cx| f.dialog.read_with(cx, |d, _| !d.previewing));
    assert_eq!(f.dialog.read_with(cx, |d, _| (d.preview.is_none(), d.steps().len())), (true, 2));
}

#[gpui_kit::test]
fn a_file_dropped_on_the_dialog_is_chosen(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let dir = tempfile::tempdir().unwrap();
    let path = file(&dir, "dropped.csv", "id\n1\n");
    let (f, cx) = open(&env, cx);
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear(cx));
    let position = cx.debug_bounds("import-drop").expect("the drop zone").center();
    let paths = ExternalPaths([path.clone()].into_iter().collect());
    cx.simulate_event(FileDropEvent::Entered { position, paths });
    cx.simulate_event(FileDropEvent::Pending { position });
    cx.simulate_event(FileDropEvent::Submit { position });
    settle(cx, |cx| f.dialog.read_with(cx, |d, _| d.format.is_some() && !d.previewing));
    assert_eq!(f.dialog.read_with(cx, |d, _| d.path.clone()), path.display().to_string());
}

#[gpui_kit::test]
fn open_table_opens_the_table_the_rows_went_into(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let dir = tempfile::tempdir().unwrap();
    let path = file(&dir, "people.csv", "id,name\n1,ann\n");
    let (f, cx) = open(&env, cx);
    choose(&f, cx, &path);
    assert_eq!(f.dialog.read_with(cx, |d, cx| d.dismiss_label(cx)).as_ref(), "Cancel");
    run(&f, cx);
    assert_eq!(f.dialog.read_with(cx, |d, cx| d.dismiss_label(cx)).as_ref(), "Close");
    f.dialog.update_in(cx, |dialog, window, cx| dialog.open_table(window, cx));
    assert_eq!(*f.opened.borrow(), [("main".to_string(), "people".to_string())]);
}

// The table the first file made exists now, so the next file goes into it unless the user says otherwise.
#[gpui_kit::test]
fn another_file_goes_into_the_table_just_made(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let dir = tempfile::tempdir().unwrap();
    let path = file(&dir, "people.csv", "id,name\n1,ann\n");
    let (f, cx) = open(&env, cx);
    choose(&f, cx, &path);
    run(&f, cx);
    f.dialog.update_in(cx, |dialog, window, cx| dialog.again(window, cx));
    let state =
        f.dialog.read_with(cx, |d, _| (d.step, d.path.clone(), d.target, d.existing.clone(), d.result.is_none()));
    assert_eq!(state, (Step::File, String::new(), Target::Existing, "people".to_string(), true));
    let second = file(&dir, "more.csv", "id,name\n2,bob\n");
    choose(&f, cx, &second);
    assert_eq!(run(&f, cx).inserted, 1);
    assert_eq!(query(&env, "SELECT count(*) FROM people")[0][0], Value::Int(2));
}

// Enter does what the blue button does: on a step at a time, then the import once it can run.
#[gpui_kit::test]
fn enter_follows_the_blue_button(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let dir = tempfile::tempdir().unwrap();
    let path = file(&dir, "people.csv", "id,name\n1,ann\n");
    let (f, cx) = open(&env, cx);
    choose(&f, cx, &path);
    for want in [Step::Preview, Step::Columns, Step::Import] {
        enter(&f, cx);
        assert_eq!(step(&f, cx), want, "a ready import still goes a step at a time");
    }
    f.dialog
        .update_in(cx, |dialog, window, cx| dialog.new_table.update(cx, |input, cx| input.set_value("", window, cx)));
    enter(&f, cx);
    cx.run_until_parked();
    assert!(f.dialog.read_with(cx, |d, _| d.running.is_none() && d.result.is_none()), "no table name, no import");
    f.dialog.update_in(cx, |dialog, window, cx| {
        dialog.new_table.update(cx, |input, cx| input.set_value("crew", window, cx))
    });
    enter(&f, cx);
    settle(cx, |cx| f.dialog.read_with(cx, |d, _| d.result.is_some()));
    assert_eq!(query(&env, "SELECT name FROM crew")[0][0], Value::Text("ann".into()));
}

// Ticking an option that doesn't change how the file reads keeps the columns as the user mapped them.
#[gpui_kit::test]
fn ticking_a_run_option_keeps_the_mapping(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let dir = tempfile::tempdir().unwrap();
    let path = file(&dir, "people.csv", "id,name\n1,ann\n");
    let (f, cx) = open(&env, cx);
    choose(&f, cx, &path);
    f.dialog
        .update_in(cx, |dialog, window, cx| dialog.mapping[1].update(cx, |input, cx| input.set_value("", window, cx)));
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear(cx));
    f.dialog.update(cx, |dialog, cx| dialog.go(Step::Import, cx));
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear(cx));
    let stop = cx.debug_bounds("import-stop").expect("Stop at the first error").center();
    cx.simulate_click(stop, gpui_kit::Modifiers::none());
    // Past the re-read's debounce, had the click asked for one.
    cx.executor().advance_clock(super::PREVIEW_DEBOUNCE * 2);
    settle(cx, |cx| f.dialog.read_with(cx, |d, _| !d.previewing));
    let mapped = f.dialog.read_with(cx, |d, cx| (d.stop_on_error, d.mapping_values(cx)));
    assert_eq!(mapped, (true, vec!["id".to_string(), String::new()]));
}

// What a column's sampled values look like against the type of the column they load into.
#[test]
fn values_fit_columns_that_can_hold_them() {
    let fit = [
        ("int", "INTEGER"),
        ("int", "numeric(10,2)"),
        ("int", "Nullable(Int32)"),
        ("float", "double precision"),
        ("bool", "boolean"),
        ("bool", "tinyint(1)"),
        ("date", "timestamp without time zone"),
        ("timestamp", "datetime2"),
        ("text", "character varying(50)"),
        ("int", "text"),
        ("text", "uuid"),
        ("json", "jsonb"),
        ("json", "text"),
    ];
    for (inferred, column) in fit {
        assert!(fits(inferred, column), "{inferred} into {column}");
    }
    let misfit = [
        ("text", "integer"),
        ("float", "bigint"),
        ("text", "date"),
        ("timestamp", "date"),
        ("text", "bool"),
        ("json", "integer"),
    ];
    for (inferred, column) in misfit {
        assert!(!fits(inferred, column), "{inferred} into {column}");
    }
}

// A file's ID loads into the table's id. A column the table lacks is flagged until it's skipped.
#[gpui_kit::test]
fn an_existing_tables_columns_match_the_files_whatever_their_case(cx: &mut TestAppContext) {
    let env = Env::new(cx);
    let create = "CREATE TABLE crew (id INTEGER PRIMARY KEY, name TEXT)";
    env.runtime.block_on(env.bar.execute_query(&env.connection.id, create)).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = file(&dir, "more.csv", "ID,Name,Extra\n9001,nine thousand one,x\n");
    let (f, cx) = open(&env, cx);
    f.dialog.update_in(cx, |dialog, window, cx| {
        dialog.set_target(Target::Existing, window, cx);
        dialog.set_existing("crew".into(), window, cx);
    });
    choose(&f, cx, &path);
    let mapped = |cx: &mut VisualTestContext| f.dialog.read_with(cx, |d, cx| d.mapping_values(cx));
    settle(cx, |cx| mapped(cx).first().is_some_and(|first| first == "id"));
    assert_eq!(mapped(cx), ["id", "name", "Extra"]);
    let fits = f.dialog.read_with(cx, |d, cx| (0..3).map(|ix| d.fit(ix, cx)).collect::<Vec<_>>());
    assert_eq!(fits, [Some(true), Some(true), Some(false)], "Extra is no column of crew");
    f.dialog
        .update_in(cx, |dialog, window, cx| dialog.mapping[2].update(cx, |input, cx| input.set_value("", window, cx)));
    assert_eq!(run(&f, cx).inserted, 1);
    assert_eq!(query(&env, "SELECT name FROM crew WHERE id = 9001"), [vec![Value::Text("nine thousand one".into())]]);
}

#[test]
fn file_names_become_table_names() {
    assert_eq!(table_name_for("/data/Sales 2024.csv"), "Sales_2024");
    assert_eq!(table_name_for("C:\\exports\\orders.v2.tsv"), "orders_v2");
    assert_eq!(table_name_for("/logs/events.jsonl"), "events");
    assert_eq!(table_name_for("/tmp/.hidden"), "");
    assert_eq!(table_name_for("plain"), "plain");
    assert_eq!(table_name_for("file."), "file_");
}
