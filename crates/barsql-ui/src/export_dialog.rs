use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use barsql_io::{DEFAULT_TABLE, EXPORT_FORMATS, ExportFormat, WriteOutcome, write_chunks};
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::InputState;
use gpui_kit::component::menu::{PopupMenu, PopupMenuItem};
use gpui_kit::component::{ActiveTheme, Disableable, Sizable, WindowExt, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::file_dialogs::{pick_save_path, reveal_path, safe_stem};
use crate::form::{self, SelectMenu};
use crate::grid::copy::{self, CopyTarget};
use crate::grid::format_label;
use crate::grid::{ExportSource, copy_format, set_copy_format};
use crate::i18n::{count, t, t_count, t_with};
use crate::modal::{self, Modal};
use crate::spinner::Spinner;
use crate::toast::{self, ToastAction, ToastKind};
use crate::tokens::{ICON_XS, TEXT_SM};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowScope {
    All,
    Selected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ColumnScope {
    All,
    Visible,
    Selected,
}

pub struct ExportDialog {
    source: ExportSource,
    rows: RowScope,
    columns: ColumnScope,
    // The table SQL INSERTs go into.
    table: Entity<InputState>,
    busy: bool,
    copying: bool,
    progress: Option<usize>,
    stop: Arc<AtomicBool>,
    task: Option<Task<()>>,
}

impl ExportDialog {
    fn new(source: ExportSource, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let rows = if source.selected_rows.is_empty() { RowScope::All } else { RowScope::Selected };
        let columns = if !source.selected_columns.is_empty() {
            ColumnScope::Selected
        } else if source.visible.len() < source.set.columns.len() {
            ColumnScope::Visible
        } else {
            ColumnScope::All
        };
        let named = source.table.clone().unwrap_or_default();
        let table = cx.new(|cx| InputState::new(window, cx).placeholder(DEFAULT_TABLE).default_value(named));
        Self {
            source,
            rows,
            columns,
            table,
            busy: false,
            copying: false,
            progress: None,
            stop: Arc::default(),
            task: None,
        }
    }

    fn target(&self) -> CopyTarget {
        let source = &self.source;
        let rows = match self.rows {
            RowScope::Selected if !source.selected_rows.is_empty() => source.selected_rows.clone(),
            _ => source.order.clone(),
        };
        let columns = match self.columns {
            ColumnScope::Selected if !source.selected_columns.is_empty() => source.selected_columns.clone(),
            ColumnScope::All => (0..source.set.columns.len()).collect(),
            _ => source.visible.clone(),
        };
        CopyTarget { columns, rows }
    }

    // The target's rows and columns, counted without copying them.
    fn target_size(&self) -> (usize, usize) {
        let source = &self.source;
        let rows = match self.rows {
            RowScope::Selected if !source.selected_rows.is_empty() => source.selected_rows.len(),
            _ => source.order.len(),
        };
        let columns = match self.columns {
            ColumnScope::Selected if !source.selected_columns.is_empty() => source.selected_columns.len(),
            ColumnScope::All => source.set.columns.len(),
            _ => source.visible.len(),
        };
        (rows, columns)
    }

    // Only the loaded part of the table goes out.
    fn loaded_only(&self) -> bool {
        self.source.more_rows && (self.rows == RowScope::All || self.source.selected_rows.is_empty())
    }

    fn all_rows_label(&self, cx: &App) -> SharedString {
        let key = if self.source.more_rows { "export.rowsLoaded" } else { "export.rowsAll" };
        t_with(cx, key, &[("count", &self.source.order.len().to_string())])
    }

    fn table_name(&self, cx: &App) -> Option<String> {
        let name = self.table.read(cx).value().trim().to_string();
        (!name.is_empty()).then_some(name)
    }

    fn file_name(&self, format: ExportFormat) -> String {
        let stem = safe_stem(self.source.name.as_deref().unwrap_or_default());
        format!("{}.{}", if stem.is_empty() { "export" } else { &stem }, format.ext())
    }

    fn copy(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        (self.busy, self.copying) = (true, true);
        cx.notify();
        let (set, staged, table) = (self.source.set.clone(), self.source.staged.clone(), self.table_name(cx));
        let (target, format, dialect) = (self.target(), copy_format(cx), self.source.dialect);
        let text = cx.background_spawn(async move {
            copy::export(&set, staged.as_ref(), format, table.as_deref(), dialect, &target)
        });
        // Detached, so the copy still lands if the dialog is closed first.
        cx.spawn_in(window, async move |this, cx| {
            let text = text.await;
            cx.update(|_, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
                toast::success(t(cx, "toast.exportCopied"), cx);
            })
            .ok();
            this.update_in(cx, |dialog, window, cx| {
                (dialog.busy, dialog.copying) = (false, false);
                window.close_dialog(cx);
            })
            .ok();
        })
        .detach();
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let format = copy_format(cx);
        self.busy = true;
        cx.notify();
        let picked = pick_save_path(&self.file_name(format), cx);
        self.task = Some(cx.spawn_in(window, async move |this, cx| {
            let Some(path) = picked.await else {
                this.update(cx, |dialog, cx| {
                    dialog.busy = false;
                    cx.notify();
                })
                .ok();
                return;
            };
            this.update_in(cx, |dialog, window, cx| dialog.save_to(path, format, window, cx)).ok();
        }));
    }

    fn save_to(&mut self, path: PathBuf, format: ExportFormat, window: &mut Window, cx: &mut Context<Self>) {
        let write = self.write(path.clone(), format, cx);
        self.task = Some(cx.spawn_in(window, async move |this, cx| {
            let outcome = write.await;
            this.update_in(cx, |dialog, window, cx| dialog.finish(outcome, path, window, cx)).ok();
        }));
    }

    // Progress updates after each chunk is written.
    fn write(
        &mut self,
        path: PathBuf,
        format: ExportFormat,
        cx: &mut Context<Self>,
    ) -> Task<std::io::Result<WriteOutcome>> {
        self.stop.store(false, Ordering::Relaxed);
        self.progress = Some(0);
        cx.notify();
        let (set, staged, table) = (self.source.set.clone(), self.source.staged.clone(), self.table_name(cx));
        let (target, stop, dialect) = (self.target(), self.stop.clone(), self.source.dialect);
        let (sender, receiver) = async_channel::unbounded();
        let write = cx.background_spawn(async move {
            write_chunks(&path, copy::chunks(set, staged, format, table, dialect, target), &stop, |rows| {
                sender.try_send(rows).ok();
            })
        });
        cx.spawn(async move |this, cx| {
            while let Ok(rows) = receiver.recv().await {
                this.update(cx, |dialog, cx| {
                    dialog.progress = Some(rows);
                    cx.notify();
                })
                .ok();
            }
            write.await
        })
    }

    fn finish(
        &mut self,
        outcome: std::io::Result<WriteOutcome>,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.busy = false;
        self.progress = None;
        cx.notify();
        let file_name =
            path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned());
        match outcome {
            Ok(WriteOutcome { cancelled: false, .. }) => {
                let message = t_with(cx, "toast.savedFile", &[("fileName", &file_name)]);
                let reveal = ToastAction {
                    label: t(cx, "export.showInFolder"),
                    on_click: Rc::new(move |_, cx| reveal_path(&path, cx)),
                };
                toast::push(message, ToastKind::Success, None, Some(reveal), cx);
                window.close_dialog(cx);
            }
            // The target keeps what it held before.
            Ok(WriteOutcome { rows, cancelled: true }) => {
                let message = t_count(cx, "toast.exportStopped", rows as i64, &[("fileName", &file_name)]);
                toast::error(message, cx);
            }
            Err(error) => {
                let message = format!("{}: {error}", t(cx, "errors.exportFailed"));
                toast::error(message, cx);
            }
        }
    }

    fn dismiss(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.progress.is_some() {
            self.stop.store(true, Ordering::Relaxed);
            return;
        }
        window.close_dialog(cx);
    }

    fn writing(&self) -> bool {
        self.progress.is_some()
    }

    fn footer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let writing = self.writing();
        modal::footer(cx)
            .child(
                Button::new("export-dismiss")
                    .large()
                    .debug_selector(|| "export-dismiss".into())
                    .label(t(cx, if writing { "export.stop" } else { "common.cancel" }))
                    .disabled(self.busy && !writing)
                    .on_click(cx.listener(|dialog, _, window, cx| dialog.dismiss(window, cx))),
            )
            .child(
                Button::new("export-copy")
                    .large()
                    .debug_selector(|| "export-copy".into())
                    .label(t(cx, "export.copyToClipboard"))
                    .disabled(self.busy)
                    .on_click(cx.listener(|dialog, _, window, cx| dialog.copy(window, cx))),
            )
            .child(
                Button::new("export-save")
                    .large()
                    .debug_selector(|| "export-save".into())
                    .primary()
                    .label(t(cx, "export.saveToFile"))
                    .disabled(self.busy)
                    .on_click(cx.listener(|dialog, _, window, cx| dialog.save(window, cx))),
            )
    }
}

impl ExportDialog {
    fn set_rows(&mut self, rows: RowScope, cx: &mut Context<Self>) {
        if !self.writing() {
            self.rows = rows;
            cx.notify();
        }
    }

    fn set_columns(&mut self, columns: ColumnScope, cx: &mut Context<Self>) {
        if !self.writing() {
            self.columns = columns;
            cx.notify();
        }
    }
}

impl Render for ExportDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let format = copy_format(cx);
        let writing = self.writing();
        let (target_rows, target_columns) = self.target_size();
        let selected_rows = self.source.selected_rows.len();
        let (all_columns, visible, selected_columns) =
            (self.source.set.columns.len(), self.source.visible.len(), self.source.selected_columns.len());
        let this = cx.entity().downgrade();
        let format_menu = form::select("export-format", format_label(format, cx), cx)
            .debug_selector(|| "export-format".into())
            .disabled(writing)
            .select_menu(window, cx, move |mut menu: PopupMenu, _, cx| {
                for option in EXPORT_FORMATS {
                    let this = this.clone();
                    menu = menu.item(PopupMenuItem::new(format_label(option, cx)).checked(option == format).on_click(
                        move |_, _, cx| {
                            set_copy_format(option, cx);
                            this.update(cx, |_, cx| cx.notify()).ok();
                        },
                    ));
                }
                menu
            });
        let format_group =
            form::group(t(cx, "export.format"), format_menu, cx).child(form::hint(t(cx, format_hint(format)), cx));
        let format_row = match format {
            ExportFormat::Sql => {
                let table = form::input(&self.table, window, cx).disabled(writing);
                form::row(format_group, form::group(t(cx, "export.table"), table, cx)).into_any_element()
            }
            _ => format_group.into_any_element(),
        };
        let rows = form::toggle_group()
            .child(
                form::toggle("export-rows-all", self.all_rows_label(cx), self.rows == RowScope::All)
                    .disabled(writing)
                    .on_click(cx.listener(|dialog, _, _, cx| dialog.set_rows(RowScope::All, cx))),
            )
            .child(
                form::toggle(
                    "export-rows-selected",
                    t_with(cx, "export.rowsSelected", &[("count", &selected_rows.to_string())]),
                    self.rows == RowScope::Selected,
                )
                .debug_selector(|| "export-rows-selected".into())
                .disabled(writing || selected_rows == 0)
                .when(selected_rows == 0, |button| button.tooltip(t(cx, "tooltip.exportSelectRows")))
                .on_click(cx.listener(|dialog, _, _, cx| dialog.set_rows(RowScope::Selected, cx))),
            );
        let mut column_scopes =
            vec![(ColumnScope::All, t_with(cx, "export.colsAll", &[("count", &all_columns.to_string())]))];
        if visible < all_columns {
            column_scopes
                .push((ColumnScope::Visible, t_with(cx, "export.colsVisible", &[("count", &visible.to_string())])));
        }
        column_scopes.push((
            ColumnScope::Selected,
            t_with(cx, "export.colsSelected", &[("count", &selected_columns.to_string())]),
        ));
        let columns =
            form::toggle_group().children(column_scopes.into_iter().enumerate().map(|(ix, (scope, label))| {
                let empty = scope == ColumnScope::Selected && selected_columns == 0;
                form::toggle(("export-columns", ix), label, self.columns == scope)
                    .disabled(writing || empty)
                    .when(empty, |button| button.tooltip(t(cx, "tooltip.exportSelectCols")))
                    .on_click(cx.listener(move |dialog, _, _, cx| dialog.set_columns(scope, cx)))
            }));
        let status = match self.progress {
            None => h_flex()
                .mt(rems(0.308))
                .gap(rems(0.462))
                .text_size(TEXT_SM)
                .text_color(cx.theme().muted_foreground)
                .when(self.copying, |el| el.child(Spinner::new(ICON_XS)))
                .child(summary(target_rows, target_columns, self.loaded_only(), format, cx))
                .into_any_element(),
            Some(done) => {
                let total = target_rows;
                let label = t_with(cx, "export.progress", &[("done", &count(cx, done)), ("total", &count(cx, total))]);
                form::progress("export-progress", label, if total == 0 { 1. } else { done as f32 / total as f32 }, cx)
                    .into_any_element()
            }
        };
        v_flex()
            .child(
                modal::body()
                    .child(format_row)
                    .child(form::group(t(cx, "export.rows"), rows, cx))
                    .child(form::group(t(cx, "export.columns"), columns, cx))
                    .child(status),
            )
            .child(self.footer(cx))
    }
}

fn format_hint(format: ExportFormat) -> &'static str {
    match format {
        ExportFormat::Text => "export.hintText",
        ExportFormat::Csv => "export.hintCsv",
        ExportFormat::Json => "export.hintJson",
        ExportFormat::Markdown => "export.hintMarkdown",
        ExportFormat::Sql => "export.hintSql",
    }
}

// "Exporting 14 rows × 3 columns as CSV". Each count picks its own plural.
fn summary(rows: usize, cols: usize, loaded_only: bool, format: ExportFormat, cx: &App) -> SharedString {
    let rows = t_count(cx, if loaded_only { "export.loadedRowCount" } else { "export.rowCount" }, rows as i64, &[]);
    let cols = t_count(cx, "export.columnCount", cols as i64, &[]);
    t_with(cx, "export.summary", &[("rows", &rows), ("cols", &cols), ("format", &format_label(format, cx))])
}

// Last opened dialog, for scenarios to read.
#[cfg(test)]
pub(crate) struct Opened(pub WeakEntity<ExportDialog>);

#[cfg(test)]
impl Global for Opened {}

#[cfg(test)]
impl ExportDialog {
    pub(crate) fn summary(&self, cx: &App) -> String {
        let (rows, columns) = self.target_size();
        summary(rows, columns, self.loaded_only(), copy_format(cx), cx).to_string()
    }

    // Whether Selected can be picked, and whether it is.
    pub(crate) fn selected_rows(&self) -> (bool, bool) {
        (!self.source.selected_rows.is_empty(), self.rows == RowScope::Selected)
    }

    // Offered column scopes and the chosen one.
    pub(crate) fn column_scopes(&self) -> (Vec<&'static str>, &'static str) {
        let name = |scope: ColumnScope| match scope {
            ColumnScope::All => "all",
            ColumnScope::Visible => "visible",
            ColumnScope::Selected => "selected",
        };
        let mut scopes = vec!["all"];
        if self.source.visible.len() < self.source.set.columns.len() {
            scopes.push("visible");
        }
        scopes.push("selected");
        (scopes, name(self.columns))
    }

    pub(crate) fn rows_label(&self, cx: &App) -> String {
        self.all_rows_label(cx).to_string()
    }

    pub(crate) fn insert_table(&self, cx: &App) -> String {
        self.table.read(cx).value().to_string()
    }

    pub(crate) fn suggested_file(&self, cx: &App) -> String {
        self.file_name(copy_format(cx))
    }
}

pub fn open(source: ExportSource, window: &mut Window, cx: &mut App) {
    let dialog = cx.new(|cx| ExportDialog::new(source, window, cx));
    #[cfg(test)]
    cx.set_global(Opened(dialog.downgrade()));
    // Enter saves to a file, the main button.
    window.open_dialog(cx, move |frame, window, cx| {
        let writing = dialog.read(cx).writing();
        let entry = dialog.clone();
        Modal::new("export", t(cx, "export.title"))
            .size(modal::Size::Md)
            .closable(!writing)
            .build(frame, dialog.clone(), window, cx)
            .keyboard(!writing)
            .overlay_closable(!writing)
            .on_ok(move |_, window, cx| {
                entry.update(cx, |dialog, cx| dialog.save(window, cx));
                false
            })
    });
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use barsql_db::{ChunkBuilder, ColumnMeta, ResultSet};
    use barsql_io::ExportFormat;
    use gpui_kit::component::{Root, WindowExt as _};
    use gpui_kit::{AppContext as _, Context, IntoElement, Render, TestAppContext, VisualTestContext, Window, div};

    use super::{ColumnScope, ExportDialog, Opened, RowScope, open};
    use crate::file_dialogs::Revealed;
    use crate::grid::copy::CopyTarget;
    use crate::grid::{ExportSource, set_copy_format};
    use crate::test_support::Env;
    use crate::toast;

    struct Blank;

    impl Render for Blank {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
        }
    }

    fn source() -> ExportSource {
        let columns: Arc<[ColumnMeta]> = ["id", "name", "note"]
            .map(|name| ColumnMeta { name: name.into(), type_name: "TEXT".into(), ..Default::default() })
            .to_vec()
            .into();
        let mut builder = ChunkBuilder::new(3, 3);
        for (id, name) in [("1", "ann"), ("2", "bob"), ("3", "cy")] {
            builder.push_number(|s| s.push_str(id));
            builder.push_text(|s| s.push_str(name));
            builder.push_null();
            builder.end_row();
        }
        let mut set = ResultSet::new(columns);
        set.push(Arc::new(builder.finish()));
        ExportSource {
            set,
            staged: None,
            table: None,
            dialect: None,
            order: vec![2, 0, 1],
            selected_rows: vec![1],
            visible: vec![1, 0],
            selected_columns: vec![],
            more_rows: false,
            name: None,
        }
    }

    fn window(cx: &mut TestAppContext) -> &mut VisualTestContext {
        let window = cx.add_window(|window, cx| Root::new(cx.new(|_| Blank), window, cx));
        VisualTestContext::from_window(window.into(), cx).into_mut()
    }

    fn dialog(source: ExportSource, cx: &mut VisualTestContext) -> gpui_kit::Entity<ExportDialog> {
        cx.update(|window, cx| cx.new(|cx| ExportDialog::new(source, window, cx)))
    }

    fn clipboard(cx: &mut VisualTestContext) -> Option<String> {
        cx.read_from_clipboard().and_then(|item| item.text())
    }

    #[gpui_kit::test]
    fn exports_default_to_the_selection_and_copy_or_write_it(cx: &mut TestAppContext) {
        let _env = Env::new(cx);
        let cx = window(cx);
        let dialog = dialog(source(), cx);
        let (rows, columns, target) = dialog.read_with(cx, |d, _| (d.rows, d.columns, d.target()));
        assert_eq!((rows, columns), (RowScope::Selected, ColumnScope::Visible));
        assert_eq!(target, CopyTarget { columns: vec![1, 0], rows: vec![1] });

        dialog.update_in(cx, |dialog, window, cx| dialog.copy(window, cx));
        cx.run_until_parked();
        assert_eq!(clipboard(cx).as_deref(), Some("name,id\nbob,2"));

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("export.json");
        dialog.update_in(cx, |dialog, window, cx| {
            dialog.rows = RowScope::All;
            dialog.columns = ColumnScope::All;
            dialog.save_to(path.clone(), ExportFormat::Json, window, cx);
        });
        cx.run_until_parked();
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(written.starts_with("[\n  {\n    \"id\": 3,"), "{written}");
        assert_eq!(written.matches("\"note\": null").count(), 3);
        assert_eq!(dialog.read_with(cx, |d, _| (d.busy, d.progress)), (false, None));
        let last = cx.update(|_, cx| toast::messages(cx).len()) - 1;
        let reveal = cx.update(|_, cx| toast::action(last, cx)).expect("the saved toast offers its folder");
        cx.update(|window, cx| (reveal.on_click)(window, cx));
        assert_eq!(cx.update(|_, cx| cx.default_global::<Revealed>().0.clone()), [path]);
    }

    #[gpui_kit::test]
    fn a_copy_still_lands_when_the_dialog_closes_first(cx: &mut TestAppContext) {
        let _env = Env::new(cx);
        let cx = window(cx);
        cx.update(|window, cx| open(source(), window, cx));
        let dialog = cx.update(|_, cx| cx.global::<Opened>().0.upgrade()).expect("the dialog");
        dialog.update_in(cx, |dialog, window, cx| dialog.copy(window, cx));
        assert!(dialog.read_with(cx, |d, _| d.copying), "the button spins while the text is made");
        cx.update(|window, cx| window.close_dialog(cx));
        drop(dialog);
        cx.run_until_parked();
        assert!(cx.update(|_, cx| cx.global::<Opened>().0.upgrade()).is_none(), "the dialog is gone");
        assert_eq!(clipboard(cx).as_deref(), Some("name,id\nbob,2"));
    }

    #[gpui_kit::test]
    fn the_form_holds_still_while_a_file_is_written(cx: &mut TestAppContext) {
        let _env = Env::new(cx);
        let cx = window(cx);
        let dialog = dialog(source(), cx);
        dialog.update(cx, |dialog, cx| {
            dialog.progress = Some(0);
            dialog.set_rows(RowScope::All, cx);
            dialog.set_columns(ColumnScope::All, cx);
        });
        assert_eq!(dialog.read_with(cx, |d, _| (d.rows, d.columns)), (RowScope::Selected, ColumnScope::Visible));
    }

    #[gpui_kit::test]
    fn a_partly_loaded_table_says_its_rows_are_only_the_loaded_ones(cx: &mut TestAppContext) {
        let _env = Env::new(cx);
        let cx = window(cx);
        let dialog = dialog(ExportSource { more_rows: true, ..source() }, cx);
        let read = |cx: &mut VisualTestContext| dialog.read_with(cx, |d, cx| (d.rows_label(cx), d.summary(cx)));
        let (label, summary) = read(cx);
        assert_eq!(label, "Loaded (3)");
        assert!(summary.contains("1 row ×"), "the selection is loaded by definition: {summary}");
        dialog.update(cx, |dialog, cx| dialog.set_rows(RowScope::All, cx));
        let (_, summary) = read(cx);
        assert!(summary.contains("3 loaded rows"), "{summary}");
    }

    #[gpui_kit::test]
    fn sql_inserts_go_into_the_table_named_in_the_dialog(cx: &mut TestAppContext) {
        let _env = Env::new(cx);
        let cx = window(cx);
        cx.update(|_, cx| set_copy_format(ExportFormat::Sql, cx));
        let dialog = dialog(ExportSource { table: Some("people".into()), ..source() }, cx);
        assert_eq!(dialog.read_with(cx, |d, cx| d.insert_table(cx)), "people");
        let copied = |name: &str, cx: &mut VisualTestContext| {
            dialog.update_in(cx, |dialog, window, cx| {
                dialog.table.update(cx, |input, cx| input.set_value(name.to_string(), window, cx));
                dialog.copy(window, cx);
            });
            cx.run_until_parked();
            clipboard(cx).unwrap_or_default()
        };
        assert_eq!(copied("people", cx), r#"INSERT INTO "people" ("name", "id") VALUES ('bob', 2);"#);
        assert!(copied(" staff ", cx).starts_with(r#"INSERT INTO "staff" "#));
        assert!(copied("", cx).starts_with(r#"INSERT INTO "results" "#), "an empty name falls back");
    }

    #[gpui_kit::test]
    fn the_file_is_named_after_the_tab(cx: &mut TestAppContext) {
        let _env = Env::new(cx);
        let cx = window(cx);
        let named = |name: Option<&str>, format, cx: &mut VisualTestContext| {
            let dialog = dialog(ExportSource { name: name.map(str::to_string), ..source() }, cx);
            dialog.read_with(cx, |d, _| d.file_name(format))
        };
        assert_eq!(named(Some("users"), ExportFormat::Csv, cx), "users.csv");
        assert_eq!(named(Some("Posts: a/b?"), ExportFormat::Json, cx), "Posts_ a_b_.json");
        assert_eq!(named(Some("notes. "), ExportFormat::Markdown, cx), "notes.md");
        assert_eq!(named(None, ExportFormat::Sql, cx), "export.sql");
    }

    #[gpui_kit::test]
    fn the_counts_match_the_target_in_every_scope(cx: &mut TestAppContext) {
        let _env = Env::new(cx);
        let cx = window(cx);
        let dialog = dialog(ExportSource { selected_columns: vec![2], ..source() }, cx);
        for rows in [RowScope::All, RowScope::Selected] {
            for columns in [ColumnScope::All, ColumnScope::Visible, ColumnScope::Selected] {
                let (size, target) = dialog.update(cx, |dialog, _| {
                    (dialog.rows, dialog.columns) = (rows, columns);
                    (dialog.target_size(), dialog.target())
                });
                assert_eq!(size, (target.rows.len(), target.columns.len()), "{rows:?} {columns:?}");
            }
        }
    }

    #[gpui_kit::test]
    fn a_stopped_export_says_the_file_was_left_alone(cx: &mut TestAppContext) {
        let _env = Env::new(cx);
        let cx = window(cx);
        let dialog = dialog(source(), cx);
        dialog.update_in(cx, |dialog, window, cx| {
            let outcome = Ok(barsql_io::WriteOutcome { rows: 2, cancelled: true });
            dialog.finish(outcome, "out.csv".into(), window, cx);
        });
        let toasts = cx.update(|_, cx| toast::messages(cx));
        let said = "Export stopped after 2 rows - nothing was saved to out.csv";
        assert!(toasts.iter().any(|(_, text)| text == said), "{toasts:?}");
    }
}
