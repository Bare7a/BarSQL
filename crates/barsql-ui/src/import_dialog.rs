use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

use barsql_app::{
    CsvOptions, FileFormat, ImportEvent, ImportPreview, ImportProgress, ImportResult, JsonShape, SqlImportRequest,
    TableFormat, TableImportRequest, detect_format,
};
use barsql_core::ConnectionConfig;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::{ActiveTheme, Disableable, Icon, IconName, Sizable, StyledExt, WindowExt, h_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::file_dialogs::{path_text, pick_import_file};
use crate::form;
use crate::i18n::{count, t, t_count};
use crate::modal::{self, Modal};
use crate::query_tab::new_tab_id;
use crate::schema::Columns;
use crate::tokens::{ICON_2XS, RADIUS, TEXT_SM, TEXT_XS, TINT, TINT_BORDER};
use crate::{schema, state};

mod columns_step;
mod file_step;
mod preview_step;
mod run_step;
#[cfg(test)]
mod tests;

const PREVIEW_DEBOUNCE: Duration = Duration::from_millis(200);
// Fixed, so the dialog keeps its size from step to step. The modal caps it at 90% of the window.
const DIALOG_REM: f32 = 44.;
const COLUMN_TYPES: [&str; 7] = ["text", "int", "float", "bool", "date", "timestamp", "json"];
const TABLE_STEPS: [Step; 4] = [Step::File, Step::Preview, Step::Columns, Step::Import];
const SCRIPT_STEPS: [Step; 2] = [Step::File, Step::Import];

// What a column's type takes, as far as an import's sampled values go.
#[derive(Clone, Copy, PartialEq)]
enum TypeKind {
    Int,
    Decimal,
    Bool,
    Date,
    Timestamp,
    // Text, JSON, UUID and anything unknown. They take any value, or one can't tell.
    Other,
}

impl TypeKind {
    // By the name before any size, inside ClickHouse's Nullable(…) and LowCardinality(…).
    fn of(column_type: &str) -> Self {
        let mut name = column_type.trim().to_ascii_lowercase();
        for wrapper in ["nullable(", "lowcardinality("] {
            if let Some(inner) = name.strip_prefix(wrapper) {
                name = inner.trim_end_matches(')').to_string();
            }
        }
        let base = name.split('(').next().unwrap_or_default().trim();
        let sized_int = |b: &str| {
            b.trim_start_matches('u').strip_prefix("int").is_some_and(|bits| bits.bytes().all(|c| c.is_ascii_digit()))
        };
        match base {
            // MySQL's BOOLEAN.
            "tinyint" if name.starts_with("tinyint(1)") => Self::Bool,
            "bool" | "boolean" | "bit" => Self::Bool,
            "date" | "date32" => Self::Date,
            b if b.starts_with("timestamp") || b.starts_with("datetime") || b == "smalldatetime" => Self::Timestamp,
            "numeric" | "decimal" | "real" | "double" | "double precision" | "money" | "smallmoney" | "number" => {
                Self::Decimal
            }
            b if b.starts_with("float") || b.starts_with("decimal") => Self::Decimal,
            "integer" | "bigint" | "smallint" | "tinyint" | "mediumint" | "serial" | "bigserial" | "smallserial" => {
                Self::Int
            }
            b if sized_int(b) => Self::Int,
            _ => Self::Other,
        }
    }
}

// Whether values that look like `inferred` (one of COLUMN_TYPES) can load into a column of `column_type`. A guess,
// to flag a likely misfit before the import trips over it.
fn fits(inferred: &str, column_type: &str) -> bool {
    matches!(
        (inferred, TypeKind::of(column_type)),
        (_, TypeKind::Other)
            | ("int", TypeKind::Int | TypeKind::Decimal | TypeKind::Bool)
            | ("float", TypeKind::Decimal)
            | ("bool", TypeKind::Bool | TypeKind::Int)
            | ("date", TypeKind::Date | TypeKind::Timestamp)
            | ("timestamp", TypeKind::Timestamp)
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    File,
    Preview,
    Columns,
    Import,
}

impl Step {
    fn key(self) -> &'static str {
        match self {
            Self::File => "import.stepFile",
            Self::Preview => "import.stepPreview",
            Self::Columns => "import.stepColumns",
            Self::Import => "import.stepImport",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    New,
    Existing,
}

// Takes the schema and table the rows went into.
pub type OpenTable = Rc<dyn Fn(String, String, &mut Window, &mut App)>;

// What the tree does when rows land and when the result's Open table is pressed.
#[derive(Clone)]
pub struct Hooks {
    pub imported: Rc<dyn Fn(&mut App)>,
    pub open: OpenTable,
}

// Set by the workspace: rows landed in this connection's schema and table, so tabs showing it reload.
pub struct TableImported(pub RowsLanded);

// Takes the connection id, schema and table.
pub type RowsLanded = Rc<dyn Fn(&str, &str, &str, &mut App)>;

impl Global for TableImported {}

// Drops the extension and turns anything but ASCII letters, digits and _ into _.
pub fn table_name_for(path: &str) -> String {
    let base = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let stem = match base.rfind('.') {
        Some(dot) if dot + 1 < base.len() => &base[..dot],
        _ => base,
    };
    stem.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '_' }).collect()
}

// The workspace asks before quitting while this is above 0.
fn count_running(delta: isize, cx: &mut App) {
    let running = &mut cx.default_global::<crate::workspace::RunningImports>().0;
    *running = running.saturating_add_signed(delta);
}

fn format_key(format: FileFormat) -> &'static str {
    match format {
        FileFormat::Csv => "import.kindCSV",
        FileFormat::Json => "import.kindJSON",
        FileFormat::Sql => "import.kindSQL",
    }
}

fn shape_key(shape: JsonShape) -> &'static str {
    match shape {
        JsonShape::Array => "import.jsonArray",
        JsonShape::Lines => "import.jsonLines",
    }
}

// Stopping an import keeps whatever was already loaded.
pub struct ImportDialog {
    connection: ConnectionConfig,
    schema: String,
    // Shared with the table menu, so a draw doesn't copy it.
    tables: Rc<Vec<String>>,
    step: Step,
    path: String,
    // Detected, or picked in Read as. None until the file is read.
    format: Option<FileFormat>,
    picked_format: bool,
    file_size: Option<u64>,
    preview: Option<ImportPreview>,
    preview_error: Option<SharedString>,
    previewing: bool,
    has_header: bool,
    delimiter: &'static str,
    trim_space: bool,
    null_literal: Entity<InputState>,
    skip_rows: Entity<InputState>,
    target: Target,
    existing: String,
    new_table: Entity<InputState>,
    // The name the last file suggested, replaced by the next file's unless the user changed it.
    suggested: String,
    truncate: bool,
    stop_on_error: bool,
    mapping: Vec<Entity<InputState>>,
    column_types: Vec<String>,
    // An existing target's columns, by table, and their load.
    target_columns: Option<(String, Columns)>,
    columns_task: Option<Task<()>>,
    import_id: Option<String>,
    running: Option<Task<()>>,
    progress: Option<ImportProgress>,
    result: Option<ImportResult>,
    // Beside `error`: what landed before it.
    partial: Option<ImportResult>,
    // The table the last run loaded, for Open table.
    loaded_table: Option<String>,
    error: Option<SharedString>,
    preview_task: Option<Task<()>>,
    hooks: Hooks,
    errors_scroll: ScrollHandle,
    grid_scroll: ScrollHandle,
    _subscriptions: Vec<Subscription>,
}

impl ImportDialog {
    fn new(
        connection: ConnectionConfig,
        schema: String,
        tables: Vec<String>,
        table: Option<String>,
        hooks: Hooks,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let null_literal = cx.new(|cx| InputState::new(window, cx).placeholder(t(cx, "import.nullPlaceholder")));
        let skip_rows = cx.new(|cx| InputState::new(window, cx).default_value("0"));
        let new_table = cx.new(|cx| InputState::new(window, cx));
        let reload = |this: &mut Self,
                      _: &Entity<InputState>,
                      event: &InputEvent,
                      window: &mut Window,
                      cx: &mut Context<Self>| {
            if matches!(event, InputEvent::Change) {
                this.schedule_preview(window, cx);
            }
        };
        // NULL text only matters to the import, so it doesn't read the file again.
        let subscriptions = vec![cx.subscribe_in(&skip_rows, window, reload)];
        let mut this = Self {
            connection,
            schema,
            target: if table.is_some() { Target::Existing } else { Target::New },
            existing: table.or_else(|| tables.first().cloned()).unwrap_or_default(),
            tables: Rc::new(tables),
            step: Step::File,
            path: String::new(),
            format: None,
            picked_format: false,
            file_size: None,
            preview: None,
            preview_error: None,
            previewing: false,
            has_header: true,
            delimiter: "",
            trim_space: false,
            null_literal,
            skip_rows,
            new_table,
            suggested: String::new(),
            truncate: false,
            stop_on_error: false,
            mapping: Vec::new(),
            column_types: Vec::new(),
            target_columns: None,
            columns_task: None,
            import_id: None,
            running: None,
            progress: None,
            result: None,
            partial: None,
            loaded_table: None,
            error: None,
            preview_task: None,
            hooks,
            errors_scroll: ScrollHandle::new(),
            grid_scroll: ScrollHandle::new(),
            _subscriptions: subscriptions,
        };
        this.load_target_columns(window, cx);
        // Dropping the dialog drops its run before that run can count itself out.
        cx.on_release(|this, cx| {
            if this.running.take().is_some() {
                count_running(-1, cx);
            }
        })
        .detach();
        this
    }

    // Follows the schema cache, which may still be loading.
    fn sync_tables(&mut self, cx: &App) {
        let Some(live) = schema::get(cx, &self.connection.id).and_then(|entry| entry.tables(&self.schema)) else {
            return;
        };
        let same = live.len() == self.tables.len() && live.iter().zip(self.tables.iter()).all(|(a, b)| a.name == *b);
        if !same {
            self.tables = Rc::new(live.iter().map(|table| table.name.clone()).collect());
            if self.existing.is_empty() {
                self.existing = self.tables.first().cloned().unwrap_or_default();
            }
        }
    }

    fn options(&self, cx: &App) -> CsvOptions {
        let skip = self.skip_rows.read(cx).value().trim().parse::<usize>().unwrap_or(0);
        CsvOptions {
            delimiter: self.delimiter.to_string(),
            has_header: self.has_header,
            null_literal: self.null_literal.read(cx).value().to_string(),
            skip_rows: skip,
            trim_space: self.trim_space,
        }
    }

    // Rows into a table, rather than a script. Before a file is read, that's what the dialog sets up.
    fn is_table(&self) -> bool {
        self.format != Some(FileFormat::Sql)
    }

    fn steps(&self) -> &'static [Step] {
        if self.is_table() { &TABLE_STEPS } else { &SCRIPT_STEPS }
    }

    // Preview shows the read as it goes, so it opens as soon as there's a file. The rest need what it read.
    fn reachable(&self, step: Step) -> bool {
        match step {
            Step::File => true,
            Step::Preview => !self.path.is_empty(),
            Step::Columns => self.preview.is_some(),
            Step::Import => self.preview.is_some() || (!self.is_table() && !self.path.is_empty()),
        }
    }

    fn next_step(&self) -> Option<Step> {
        let steps = self.steps();
        let ix = steps.iter().position(|step| *step == self.step)?;
        steps.get(ix + 1).copied().filter(|step| self.reachable(*step))
    }

    fn back_step(&self) -> Option<Step> {
        let steps = self.steps();
        let ix = steps.iter().position(|step| *step == self.step)?;
        ix.checked_sub(1).map(|ix| steps[ix])
    }

    fn go(&mut self, step: Step, cx: &mut Context<Self>) {
        let busy = self.running.is_some() || self.result.is_some();
        if !busy && self.steps().contains(&step) && self.reachable(step) {
            if step != self.step {
                self.error = None;
                self.partial = None;
            }
            self.step = step;
            cx.notify();
        }
    }

    fn on_last_step(&self) -> bool {
        self.steps().last() == Some(&self.step)
    }

    // The import empties the table before it loads.
    fn deleting(&self) -> bool {
        self.is_table() && self.target == Target::Existing && self.truncate
    }

    fn next(&mut self, cx: &mut Context<Self>) {
        if let Some(step) = self.next_step() {
            self.go(step, cx);
        }
    }

    fn reset_run(&mut self) {
        self.progress = None;
        self.result = None;
        self.error = None;
        self.partial = None;
    }

    fn pick(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picked = pick_import_file(cx);
        cx.spawn_in(window, async move |this, cx| {
            let Some(path) = picked.await else { return };
            this.update_in(cx, |this, window, cx| {
                // An import may have started while the picker was open.
                if this.running.is_some() {
                    return;
                }
                if let Some(path) = path_text(&path, cx) {
                    this.choose(path, window, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    fn dropped(&mut self, paths: &ExternalPaths, window: &mut Window, cx: &mut Context<Self>) {
        if self.running.is_some() {
            return;
        }
        let Some(path) = paths.paths().first() else { return };
        if let Some(path) = path_text(path, cx) {
            self.choose(path, window, cx);
        }
    }

    pub(crate) fn choose(&mut self, path: String, window: &mut Window, cx: &mut Context<Self>) {
        self.reset_run();
        self.file_size = std::fs::metadata(&path).ok().map(|meta| meta.len());
        self.path = path;
        self.format = None;
        self.picked_format = false;
        self.preview = None;
        self.mapping.clear();
        self.column_types.clear();
        self.step = Step::File;
        self.load_preview(window, cx);
        cx.notify();
    }

    fn set_format(&mut self, format: FileFormat, window: &mut Window, cx: &mut Context<Self>) {
        if self.format == Some(format) {
            return;
        }
        self.picked_format = true;
        self.format = Some(format);
        self.preview = None;
        self.mapping.clear();
        self.column_types.clear();
        self.reset_run();
        if !self.steps().contains(&self.step) {
            self.step = Step::File;
        }
        self.load_preview(window, cx);
        cx.notify();
    }

    #[cfg(feature = "snapshot")]
    pub(crate) fn preview_loaded(&self) -> bool {
        self.preview.is_some()
    }

    #[cfg(feature = "snapshot")]
    pub(crate) fn finished(&self) -> bool {
        self.result.is_some()
    }

    #[cfg(feature = "snapshot")]
    pub(crate) fn show_columns(&mut self, cx: &mut Context<Self>) {
        self.go(Step::Columns, cx);
    }

    fn schedule_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.format != Some(FileFormat::Csv) || self.path.is_empty() {
            return;
        }
        self.preview_task = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(PREVIEW_DEBOUNCE).await;
            this.update_in(cx, |this, window, cx| this.load_preview(window, cx)).ok();
        }));
    }

    // Same readers and options as the import, so the sample matches what it will read. A file not read as a format
    // the user picked is detected first.
    fn load_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.path.is_empty() {
            return;
        }
        self.previewing = true;
        self.preview_error = None;
        let bar = state::bar(cx);
        let (connection, path, options) = (self.connection.id.clone(), self.path.clone(), self.options(cx));
        let picked = if self.picked_format { self.format } else { None };
        let load = state::spawn(cx, async move {
            let format = picked.unwrap_or_else(|| detect_format(Path::new(&path)));
            let preview = match format {
                FileFormat::Csv => bar.preview_import_file(&connection, &path, &options).map(Some),
                FileFormat::Json => bar.preview_json_file(&connection, &path).map(Some),
                FileFormat::Sql => Ok(None),
            };
            (format, preview)
        });
        self.preview_task = Some(cx.spawn_in(window, async move |this, cx| {
            let loaded = load.await;
            this.update_in(cx, |this, window, cx| {
                this.previewing = false;
                if let Some((format, preview)) = loaded {
                    this.format = Some(format);
                    match preview {
                        Ok(Some(preview)) => this.show_preview(preview, window, cx),
                        Ok(None) => this.preview = None,
                        Err(error) => {
                            this.preview = None;
                            this.preview_error = Some(error.message.into());
                        }
                    }
                    if !this.steps().contains(&this.step) {
                        this.step = Step::File;
                    }
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    // A re-read that finds the same columns keeps how the user mapped and typed them.
    fn show_preview(&mut self, preview: ImportPreview, window: &mut Window, cx: &mut Context<Self>) {
        let same_columns = self.preview.as_ref().is_some_and(|old| old.columns == preview.columns)
            && self.mapping.len() == preview.columns.len()
            && self.column_types.len() == preview.inferred_types.len();
        if !same_columns {
            self.mapping = preview
                .columns
                .iter()
                .map(|column| {
                    let column = column.clone();
                    cx.new(|cx| {
                        InputState::new(window, cx).placeholder(t(cx, "import.skipColumn")).default_value(column)
                    })
                })
                .collect();
            self.column_types = preview.inferred_types.clone();
            self.match_target_columns(window, cx);
        }
        let name = table_name_for(&self.path);
        let typed = self.new_table.read(cx).value().to_string();
        if typed.is_empty() || typed == self.suggested {
            self.new_table.update(cx, |state, cx| state.set_value(name.clone(), window, cx));
        }
        self.suggested = name;
        self.preview = Some(preview);
    }

    fn target_table(&self, cx: &App) -> String {
        match self.target {
            Target::New => self.new_table.read(cx).value().trim().to_string(),
            Target::Existing => self.existing.clone(),
        }
    }

    // Schema-qualified when the connection has schemas.
    fn qualified(&self, table: &str) -> String {
        if self.schema.is_empty() { table.to_string() } else { format!("{}.{table}", self.schema) }
    }

    // A delete ticked for one table isn't carried to another.
    fn set_target(&mut self, target: Target, window: &mut Window, cx: &mut Context<Self>) {
        if target != self.target {
            self.truncate = false;
        }
        self.target = target;
        self.load_target_columns(window, cx);
        cx.notify();
    }

    fn set_existing(&mut self, table: String, window: &mut Window, cx: &mut Context<Self>) {
        if table != self.existing {
            self.truncate = false;
        }
        self.existing = table;
        self.load_target_columns(window, cx);
        cx.notify();
    }

    // The existing table's columns, for its pickers.
    fn load_target_columns(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.target != Target::Existing || self.existing.is_empty() || self.existing_columns().is_some() {
            return;
        }
        let table = self.existing.clone();
        let load = schema::columns(&self.connection.id, &self.schema, &table, cx);
        self.columns_task = Some(cx.spawn_in(window, async move |this, cx| {
            let Ok(columns) = load.await else { return };
            this.update_in(cx, |this, window, cx| {
                this.target_columns = Some((table, columns));
                this.match_target_columns(window, cx);
                cx.notify();
            })
            .ok();
        }));
    }

    // The existing table's columns, once they've loaded for the table picked now.
    fn existing_columns(&self) -> Option<Columns> {
        let (table, columns) = self.target_columns.as_ref()?;
        (self.target == Target::Existing && *table == self.existing).then(|| columns.clone())
    }

    // A file column named like one of the table's but for case takes the table's spelling, so ID loads into id.
    fn match_target_columns(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(columns) = self.existing_columns() else { return };
        for input in &self.mapping {
            let value = input.read(cx).value().trim().to_string();
            let found = columns.iter().find(|column| column.name != value && column.name.eq_ignore_ascii_case(&value));
            if let Some(column) = found {
                let name = column.name.clone();
                input.update(cx, |input, cx| input.set_value(name, window, cx));
            }
        }
    }

    fn mapping_values(&self, cx: &App) -> Vec<String> {
        self.mapping.iter().map(|input| input.read(cx).value().to_string()).collect()
    }

    fn mapped_count(&self, cx: &App) -> usize {
        self.mapping_values(cx).iter().filter(|target| !target.trim().is_empty()).count()
    }

    fn can_run(&self, cx: &App) -> bool {
        if self.running.is_some() || self.previewing || self.path.is_empty() {
            return false;
        }
        match self.format {
            None => false,
            Some(FileFormat::Sql) => true,
            Some(_) => self.preview.is_some() && !self.target_table(cx).is_empty() && self.mapped_count(cx) > 0,
        }
    }

    // Shows the run on the last step, wherever it started.
    fn run(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_run(cx) {
            return;
        }
        self.reset_run();
        self.step = Step::Import;
        let id = new_tab_id();
        self.import_id = Some(id.clone());
        let bar = state::bar(cx);
        let connection = self.connection.id.clone();
        let start = if self.is_table() {
            let format = match self.format {
                Some(FileFormat::Json) => {
                    TableFormat::Json { keys: self.preview.as_ref().map(|p| p.keys.clone()).unwrap_or_default() }
                }
                _ => TableFormat::Csv(self.options(cx)),
            };
            let table = self.target_table(cx);
            self.loaded_table = Some(table.clone());
            let request = TableImportRequest {
                path: self.path.clone(),
                schema: self.schema.clone(),
                table,
                create_table: self.target == Target::New,
                truncate: self.target == Target::Existing && self.truncate,
                format,
                mapping: self.mapping_values(cx),
                column_types: self.column_types.clone(),
                batch_size: 0,
                stop_on_error: self.stop_on_error,
            };
            state::spawn(cx, async move { bar.import_table(&connection, &id, request).await })
        } else {
            self.loaded_table = None;
            let request = SqlImportRequest { path: self.path.clone(), stop_on_error: self.stop_on_error };
            state::spawn(cx, async move { bar.import_sql(&connection, &id, request).await })
        };
        count_running(1, cx);
        self.running = Some(cx.spawn_in(window, async move |this, cx| {
            match start.await {
                Some(Ok(handle)) => {
                    while let Ok(event) = handle.events.recv().await {
                        let done = matches!(event, ImportEvent::Done(_));
                        if this.update(cx, |this, cx| this.apply(event, cx)).is_err() || done {
                            break;
                        }
                    }
                }
                Some(Err(error)) => {
                    this.update(cx, |this, _| this.error = Some(error.message.into())).ok();
                }
                None => {}
            }
            this.update(cx, |this, cx| {
                if this.running.take().is_some() {
                    count_running(-1, cx);
                }
                this.import_id = None;
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn apply(&mut self, event: ImportEvent, cx: &mut Context<Self>) {
        match event {
            ImportEvent::Progress(progress) => self.progress = Some(progress),
            ImportEvent::Done(done) if done.bug => self.error = Some(t(cx, "errors.bug")),
            ImportEvent::Done(done) if !done.error.is_empty() => {
                if done.partial.as_ref().is_some_and(|partial| partial.inserted > 0 || partial.statements > 0) {
                    self.rows_landed(cx);
                }
                self.error = Some(done.error.into());
                self.partial = done.partial;
            }
            ImportEvent::Done(done) => {
                if let Some(result) = &done.result
                    && !result.cancelled
                    && (result.inserted > 0 || result.statements > 0)
                {
                    self.rows_landed(cx);
                }
                self.result = done.result;
            }
        }
        cx.notify();
    }

    fn rows_landed(&self, cx: &mut App) {
        (self.hooks.imported)(cx);
        let refresh = cx.try_global::<TableImported>().map(|hook| hook.0.clone());
        if let (Some(refresh), Some(table)) = (refresh, &self.loaded_table) {
            refresh(&self.connection.id, &self.schema, table, cx);
        }
    }

    // Enter does what the blue button does. Once an import has finished it closes, so a second press can't import
    // the file twice.
    fn enter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.result.is_some() {
            window.close_dialog(cx);
        } else if self.on_last_step() {
            self.run(window, cx);
        } else {
            self.next(cx);
        }
    }

    fn dismiss(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match &self.import_id {
            Some(id) if self.running.is_some() => {
                state::bar(cx).cancel_query(id);
            }
            _ => window.close_dialog(cx),
        }
    }

    fn open_table(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(table) = self.loaded_table.clone() else { return };
        (self.hooks.open)(self.schema.clone(), table, window, cx);
        window.close_dialog(cx);
    }

    // Back to the first step for the next file. A table the import just made is that file's target now.
    fn again(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let made = self.target == Target::New && self.result.as_ref().is_some_and(|result| result.inserted > 0);
        if let Some(table) = self.loaded_table.take().filter(|_| made) {
            if !self.tables.contains(&table) {
                Rc::make_mut(&mut self.tables).push(table.clone());
            }
            self.existing = table;
            self.target = Target::Existing;
            self.load_target_columns(window, cx);
        }
        self.path.clear();
        self.format = None;
        self.picked_format = false;
        self.file_size = None;
        self.preview = None;
        self.preview_error = None;
        self.mapping.clear();
        self.column_types.clear();
        self.truncate = false;
        self.reset_run();
        self.step = Step::File;
        cx.notify();
    }

    // `rereads` for the options that change how the file reads.
    fn checkbox(
        &self,
        id: &'static str,
        key: &str,
        checked: bool,
        set: fn(&mut Self, bool),
        rereads: bool,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let running = self.running.is_some();
        form::checkbox(id, checked, t(cx, key), running, cx).debug_selector(move || id.into()).when(!running, |el| {
            el.on_click(cx.listener(move |this, _, window, cx| {
                set(this, !checked);
                if rereads {
                    this.schedule_preview(window, cx);
                }
                cx.notify();
            }))
        })
    }

    // Cancel until something has run.
    fn dismiss_label(&self, cx: &App) -> SharedString {
        let ran = self.result.is_some() || self.error.is_some();
        t(cx, if ran { "common.close" } else { "common.cancel" })
    }

    fn run_label(&self, cx: &App) -> SharedString {
        if self.deleting() {
            return t(cx, "import.runDeleting");
        }
        match self.preview.as_ref().filter(|preview| self.is_table() && preview.total_rows > 0) {
            Some(preview) => {
                let rows = count(cx, preview.total_rows as usize);
                t_count(cx, "import.runRows", preview.total_rows as i64, &[("rows", &rows)])
            }
            None => t(cx, "import.run"),
        }
    }

    // Numbered marks joined by lines. Steps already reached take a click.
    fn stepper(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let steps = self.steps();
        let current = steps.iter().position(|step| *step == self.step).unwrap_or(0);
        let locked = self.running.is_some() || self.result.is_some();
        let mut strip = h_flex()
            .flex_none()
            .gap(rems(0.615))
            .px(rems(1.231))
            .py(rems(0.769))
            .border_b_1()
            .border_color(theme.border);
        for (ix, &step) in steps.iter().enumerate() {
            if ix > 0 {
                strip = strip.child(div().flex_1().min_w(rems(0.923)).h(px(1.)).bg(theme.border));
            }
            let (done, here) = (ix < current, ix == current);
            let open = !locked && !here && self.reachable(step);
            let mark = div()
                .flex_none()
                .size(rems(1.538))
                .rounded_full()
                .flex()
                .items_center()
                .justify_center()
                .border_1()
                .text_size(TEXT_XS)
                .font_semibold()
                .map(|el| match (done, here) {
                    (true, _) => el
                        .border_color(theme.primary.opacity(TINT_BORDER))
                        .text_color(theme.primary)
                        .child(Icon::new(IconName::Check).size(ICON_2XS)),
                    (_, true) => el
                        .border_color(theme.primary)
                        .bg(theme.primary.opacity(TINT))
                        .text_color(theme.primary)
                        .child((ix + 1).to_string()),
                    _ => el.border_color(theme.border).text_color(theme.muted_foreground).child((ix + 1).to_string()),
                });
            let label = div()
                .whitespace_nowrap()
                .text_size(TEXT_SM)
                .text_color(if here { theme.foreground } else { theme.muted_foreground })
                .when(here, |el| el.font_medium())
                .child(t(cx, step.key()));
            strip = strip.child(
                h_flex()
                    .id(("import-step", ix))
                    .debug_selector(move || format!("import-step-{ix}"))
                    .flex_none()
                    .gap(rems(0.462))
                    .rounded(RADIUS)
                    .child(mark)
                    .child(label)
                    .when(open, |el| el.cursor_pointer().on_click(cx.listener(move |this, _, _, cx| this.go(step, cx))))
                    .test_support(),
            );
        }
        strip
    }

    fn footer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let close = |label: SharedString, cx: &mut Context<Self>| {
            Button::new("import-dismiss")
                .large()
                .debug_selector(|| "import-dismiss".into())
                .label(label)
                .on_click(cx.listener(|this, _, window, cx| this.dismiss(window, cx)))
        };
        if self.running.is_some() {
            return modal::footer(cx).child(close(t(cx, "import.stop"), cx));
        }
        if let Some(result) = &self.result {
            let opens = self.loaded_table.is_some() && result.inserted > 0;
            let again = Button::new("import-again")
                .large()
                .debug_selector(|| "import-again".into())
                .label(t(cx, "import.again"))
                .on_click(cx.listener(|this, _, window, cx| this.again(window, cx)));
            return modal::footer(cx)
                .child(h_flex().flex_1().child(again))
                .child(close(t(cx, "common.close"), cx).when(!opens, |button| button.primary()))
                .when(opens, |el| {
                    el.child(
                        Button::new("import-open-table")
                            .large()
                            .primary()
                            .debug_selector(|| "import-open-table".into())
                            .label(t(cx, "import.openTable"))
                            .on_click(cx.listener(|this, _, window, cx| this.open_table(window, cx))),
                    )
                });
        }
        let back = self.back_step().map(|step| {
            Button::new("import-back")
                .large()
                .debug_selector(|| "import-back".into())
                .label(t(cx, "import.back"))
                .on_click(cx.listener(move |this, _, _, cx| this.go(step, cx)))
        });
        let forward = match self.on_last_step() {
            false => Button::new("import-next")
                .large()
                .primary()
                .debug_selector(|| "import-next".into())
                .label(t(cx, "import.next"))
                .disabled(self.next_step().is_none())
                .on_click(cx.listener(|this, _, _, cx| this.next(cx))),
            // Red as the app's other deletes are, when the table is emptied first.
            true => Button::new("import-run")
                .large()
                .map(|button| if self.deleting() { button.danger().outline() } else { button.primary() })
                .debug_selector(|| "import-run".into())
                .label(self.run_label(cx))
                .disabled(!self.can_run(cx))
                .on_click(cx.listener(|this, _, window, cx| this.run(window, cx))),
        };
        modal::footer(cx)
            .child(h_flex().flex_1().children(back))
            .child(close(self.dismiss_label(cx), cx))
            .child(forward)
    }
}

impl Render for ImportDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_tables(cx);
        let body = match self.step {
            Step::File => self.file_step(window, cx).into_any_element(),
            Step::Preview => self.preview_step(window, cx).into_any_element(),
            Step::Columns => self.columns_step(window, cx).into_any_element(),
            Step::Import => self.run_step(cx).into_any_element(),
        };
        modal::scroll_content().child(self.stepper(cx)).child(body).child(self.footer(cx))
    }
}

// Last opened dialog, for scenarios to read.
#[cfg(any(test, feature = "snapshot"))]
pub(crate) struct Opened(pub WeakEntity<ImportDialog>);

#[cfg(any(test, feature = "snapshot"))]
impl Global for Opened {}

#[cfg(test)]
pub(crate) struct Shown {
    pub format: Option<FileFormat>,
    pub step: Step,
    // The file is read: its format is known and no preview is loading.
    pub read: bool,
    pub has_header: bool,
    pub can_run: bool,
    pub existing: Option<String>,
    pub tables: Vec<String>,
    pub truncate: bool,
    pub path: String,
    pub preview_rows: Option<usize>,
    pub running: bool,
    pub result: Option<(i64, i64)>,
    pub error: Option<String>,
}

#[cfg(test)]
impl ImportDialog {
    pub(crate) fn shown(&self, cx: &App) -> Shown {
        Shown {
            format: self.format,
            step: self.step,
            read: self.format.is_some() && !self.previewing,
            has_header: self.has_header,
            can_run: self.can_run(cx),
            existing: (self.target == Target::Existing).then(|| self.existing.clone()),
            tables: self.tables.to_vec(),
            truncate: self.truncate,
            path: self.path.clone(),
            preview_rows: self.preview.as_ref().map(|preview| preview.total_rows as usize),
            running: self.running.is_some(),
            result: self.result.as_ref().map(|result| (result.inserted, result.skipped)),
            error: self.error.as_ref().map(|error| error.to_string()),
        }
    }
}

pub fn open(
    connection: ConnectionConfig,
    schema: String,
    tables: Vec<String>,
    table: Option<String>,
    hooks: Hooks,
    window: &mut Window,
    cx: &mut App,
) {
    let dialog = cx.new(|cx| ImportDialog::new(connection, schema, tables, table, hooks, window, cx));
    #[cfg(any(test, feature = "snapshot"))]
    cx.set_global(Opened(dialog.downgrade()));
    window.open_dialog(cx, move |frame, window, cx| {
        let running = dialog.read(cx).running.is_some();
        let entry = dialog.clone();
        Modal::new("import", t(cx, "import.title"))
            .size(modal::Size::Lg)
            .height(window.rem_size() * DIALOG_REM)
            .closable(!running)
            .build(frame, dialog.clone(), window, cx)
            .keyboard(!running)
            .overlay_closable(!running)
            .on_ok(move |_, window, cx| {
                entry.update(cx, |dialog, cx| dialog.enter(window, cx));
                false
            })
    });
}
