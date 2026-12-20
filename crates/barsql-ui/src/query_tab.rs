use std::ops::Range;
use std::rc::Rc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use barsql_app::{BarApp, BuilderRef, EditorTab, RunEvent, TablePlace};
use barsql_core::{ConnectionConfig, DatabaseInfo, SavedQuery, SchemaFilter, scope};
use barsql_sql::catalog_changes::{CatalogChange, catalog_changes};
use barsql_sql::design;
use barsql_sql::lang::{self, TxnControl, detect_transaction_control};
use barsql_sql::params::{find_params, param_names, substitute};
use barsql_sql::{is_read_only, split_statements, unbounded_writes};
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::base::resize_handle;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{
    Editor, EditorMode, EditorState, GoToDefinition, InputEvent, RangeDecoration, RangeDecorationCollection,
    RangeDecorationStyle, Redo, Replace, Search, SelectAll, Undo,
};
use gpui_kit::component::menu::{DropdownMenu, PopupMenu, PopupMenuItem};
use gpui_kit::component::native_menu::NativeMenu;
use gpui_kit::component::{
    ActiveTheme, Disableable, Icon, IconName, InteractiveElementExt as _, RopeExt, Sizable, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use lsp_types::{Diagnostic, DiagnosticSeverity, ShowDocumentParams};

use crate::actions::{
    BeginTransaction, CommitTransaction, ExplainAnalyze, ExplainQuery, FormatQuery, OpenQueryBuilder, RenameSavedQuery,
    RollbackTransaction, RunAll, RunSelection, SaveQuery, SaveQueryAs, ShowAlgebra, TriggerSuggest,
};
use crate::algebra_graph::{self, AlgebraEvent, AlgebraGraph};
use crate::completion::{self, Completion};
use crate::context_menu::{self, Entry};
use crate::database_pane;
use crate::dialogs::{self, Confirm, Prompt};
use crate::editor_commands::{self, CopyLine, CutLine, PasteLine, SelectAllOccurrences, ToggleComment};
use crate::form::{self, ToolButton};
use crate::grid::{Grid, RowRef, copy};
use crate::hover_card::HoverCard;
use crate::i18n::{I18n, t, t_count, t_with};
use crate::occurrences::{self, OccurrenceMarks};
use crate::query_builder::{self, BuilderEvent, Place, QueryBuilder};
use crate::results::{Fix, ResultsEvent, ResultsPanel};
use crate::saved_queries;
use crate::schema::{self, Schemas};
use crate::scrollbars::ScrollbarsOnHover as _;
use crate::spinner::ProgressLine;
use crate::sql_language::{self, SqlDefinitions, SqlLanguage, linked_table, lsp_range};
use crate::status_bar::Caret;
use crate::tokens::{DOT_SM, ICON_XS, RADIUS, STRIP, STRIP_PAD, TEXT_XS, TINT, TINT_BORDER};
use crate::{params_dialog, shortcuts, state, theme, toast};

mod glyphs;
mod link;

use glyphs::{run_lines_of, sync_glyph_strip};
use link::{Disk, Link};

const EDITOR_CONTEXT: &str = "QueryEditor CodeEditor";
const COMPLETING_CONTEXT: &str = "QueryEditor CodeEditor completing";
const DIAGNOSTICS_DEBOUNCE: Duration = Duration::from_millis(300);
const STATUS_TICK: Duration = Duration::from_millis(100);
// How long a run from the caret marks its statement.
const FLASH: Duration = Duration::from_millis(500);
// Results share in percent (default, min, max); the editor keeps editor_floor.
const RESULTS_SHARE: (f32, f32, f32) = (40., 15., 100.);

// Shared by every query tab and kept for the session only.
struct ResultsShare(f32);

impl Global for ResultsShare {}

// Where the results go back to after a double click on the splitter maximized them.
struct ResultsRestore(f32);

impl Global for ResultsRestore {}

fn results_share(cx: &App) -> f32 {
    cx.try_global::<ResultsShare>().map_or(RESULTS_SHARE.0, |share| share.0)
}

// About three lines at the editor's text size.
fn editor_floor(cx: &App) -> Pixels {
    px(theme::editor_font_size(cx) * 5.)
}

// The results take all the room they may, or go back to where they were.
fn toggle_results_maximized(cx: &mut App) {
    let (share, max) = (results_share(cx), RESULTS_SHARE.2);
    let next = if share >= max {
        cx.try_global::<ResultsRestore>().map_or(RESULTS_SHARE.0, |restore| restore.0)
    } else {
        cx.set_global(ResultsRestore(share));
        max
    };
    cx.set_global(ResultsShare(next.clamp(RESULTS_SHARE.1, RESULTS_SHARE.2)));
}

#[cfg(feature = "snapshot")]
pub(crate) fn set_results_share(share: f32, cx: &mut App) {
    cx.set_global(ResultsShare(share.clamp(RESULTS_SHARE.1, RESULTS_SHARE.2)));
}

#[derive(Clone)]
struct SplitDrag;

impl Render for SplitDrag {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        Empty
    }
}

// A builder tab's canvas, the SQL it last wrote or read, and whether the editor shows in its place.
struct Builder {
    view: Entity<QueryBuilder>,
    sql_view: bool,
    _subscriptions: [Subscription; 2],
}

const CANVAS_FLOOR: f32 = 14.;

// A statement's code, less leading comments and `;`, as the builder reads it.
fn code_of(text: &str) -> String {
    let code = barsql_sql::strip_leading_comments(text).trim_end();
    code.strip_suffix(';').unwrap_or(code).trim_end().to_string()
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TxnState {
    #[default]
    Idle,
    Active,
    // A statement failed inside the transaction. Only commit or rollback ends it.
    Error,
}

struct Running {
    started: Instant,
    _work: Task<()>,
    _tick: Task<()>,
}

// Lets jump_to_error find the run's statements in the buffer.
struct RunOrigin {
    base: usize,
    text: String,
}

pub enum QueryTabEvent {
    // SQL, title or saved-query link changed, so the session needs saving.
    Edited,
    // A run ended, so history has a new entry.
    RunFinished,
    // For the JSON row panel.
    FocusedRowChanged,
    // Go to Definition on a table, or on a column of it, or a foreign key's jump to the row it references.
    OpenTable { schema: String, table: String, filter: Option<String> },
    // Now runs on another database of its connection.
    Moved,
    // The selection or the statement at the caret, in a new builder tab.
    OpenBuilder,
    // A builder tab's SQL, in a new SQL tab.
    OpenSql(String),
}

pub struct QueryTab {
    pub id: String,
    pub title: SharedString,
    pub connection: ConnectionConfig,
    // Round-tripped through the session unchanged.
    color: String,
    link: Link,
    editor: Entity<EditorState>,
    completion: Entity<Completion<EditorMode>>,
    hover: Entity<HoverCard>,
    language: Rc<SqlLanguage>,
    _occurrences: Entity<OccurrenceMarks>,
    flash: RangeDecorationCollection,
    // What the graph in the results has picked, and where that left the caret.
    marks: RangeDecorationCollection,
    marked: Option<usize>,
    graph: Option<(WeakEntity<AlgebraGraph>, [Subscription; 2])>,
    builder: Option<Builder>,
    // Restored hidden: no schema load or builder until first shown.
    deferred: bool,
    pending_builder: Option<BuilderRef>,
    flash_task: Task<()>,
    results: Entity<ResultsPanel>,
    running: Option<Running>,
    txn: TxnState,
    // What runs changed in the catalog, held while an open transaction could still roll it back.
    ddl_pending: Vec<CatalogChange>,
    run_origin: Option<RunOrigin>,
    // Server error the user jumped to. Squiggled until the next edit or run.
    query_error: Option<(Range<usize>, String)>,
    diagnostics: Task<()>,
    diagnostics_work: Task<()>,
    // Set while hidden, so a tab analyses its text once it shows.
    diagnostics_stale: bool,
    // The unknown name left unflagged while the caret touched it.
    withheld: Option<Range<usize>>,
    #[cfg(test)]
    analyses: usize,
    format_work: Task<()>,
    // Lines with a run glyph, ascending, kept with the text.
    run_lines: Rc<[usize]>,
    _subscriptions: Vec<Subscription>,
}

// The misspelt name at `start`, or just inside the quote that opens it there, as Postgres points at a quoted one.
fn misspelt_range(sql: &str, start: usize, name: &str) -> Option<Range<usize>> {
    let quoted = sql.get(start..).is_some_and(|rest| rest.starts_with(['"', '`', '[']));
    let start = start + usize::from(quoted);
    let range = start..start + name.len();
    sql.get(range.clone()).is_some_and(|found| found.eq_ignore_ascii_case(name)).then_some(range)
}

// Rewrites an old default title, "Query 1 - Forum", as "Query 1 · Forum". Only a word and a number before the
// connection's name count, so a title the user chose stays.
fn dotted_title(title: &str, connection: &str) -> Option<String> {
    let head = title.strip_suffix(connection)?.strip_suffix(" - ")?;
    let (word, number) = head.split_once(' ')?;
    let default = !word.is_empty() && !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit());
    default.then(|| format!("{head} · {connection}"))
}

pub fn new_tab_id() -> String {
    let millis = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis());
    let random = uuid::Uuid::new_v4().simple().to_string();
    format!("tab-{millis}-{}", &random[..5])
}

impl QueryTab {
    pub fn new(tab: EditorTab, connection: ConnectionConfig, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut this = Self::new_deferred(tab, connection, window, cx);
        this.first_shown(window, cx);
        this
    }

    pub(crate) fn new_deferred(
        tab: EditorTab,
        connection: ConnectionConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (sql, builder) = (tab.sql, tab.builder);
        let language = Rc::new(SqlLanguage::new(connection.id.clone(), connection.driver.clone()));
        let highlight = crate::syntax::sql_language(&connection.driver);
        let editor = cx.new(|cx| {
            let mut state =
                EditorState::new(window, cx).language(highlight).line_number(true).folding(true).default_value(sql);
            // An empty collection still reserves the strip.
            state.create_gutter_decorations_collection(Vec::new(), cx);
            state
        });
        sync_glyph_strip(&editor, window, cx);
        let hover = cx.new(|cx| HoverCard::new(editor.clone(), language.clone(), cx));
        let this = cx.weak_entity();
        editor.update(cx, |state, _| {
            let lsp = state.lsp_mut();
            lsp.hover_provider = Some(HoverCard::provider(&hover));
            lsp.definition_provider = Some(Rc::new(SqlDefinitions(language.clone())));
            // A table link opens the table. Anything else is a place in this text.
            lsp.show_document = Some(Rc::new(move |params: &ShowDocumentParams, _: &mut Window, cx: &mut App| {
                let Some((schema, table)) = linked_table(&params.uri) else { return false };
                this.update(cx, |_, cx| cx.emit(QueryTabEvent::OpenTable { schema, table, filter: None })).is_ok()
            }));
        });
        let completion = cx.new(|cx| Completion::new(editor.clone(), Some(language.clone()), window, cx));
        let occurrences = cx.new(|cx| OccurrenceMarks::new(&editor, cx));
        let flash = editor.update(cx, |state, cx| state.create_range_decorations_collection(Vec::new(), cx));
        let marks = editor.update(cx, |state, cx| state.create_range_decorations_collection(Vec::new(), cx));
        let dialect = connection.driver.dialect();
        let (panel_connection, tab_id) = (connection.clone(), tab.id.clone());
        let results = cx.new(|cx| {
            let mut results = ResultsPanel::default();
            results.set_dialect(dialect);
            results.set_connection(panel_connection, cx);
            results.set_tab(tab_id);
            results
        });
        let subscriptions = vec![
            cx.subscribe_in(&editor, window, |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::Change) {
                    sync_glyph_strip(&this.editor, window, cx);
                    this.text_changed(cx);
                    this.query_error = None;
                    if this.marked.is_some() {
                        this.let_go(cx);
                    }
                    this.schedule_diagnostics(window, cx);
                    this.reload_builder(cx);
                    cx.emit(QueryTabEvent::Edited);
                }
            }),
            cx.observe(&editor, |this, editor, cx| {
                let caret = editor.read(cx).cursor();
                if this.marked.is_some_and(|marked| marked != caret) {
                    this.let_go(cx);
                }
                this.caret_moved(caret, cx);
            }),
            cx.subscribe_in(&results, window, |this, _, event: &ResultsEvent, window, cx| match event {
                ResultsEvent::JumpToError { statement, position, message } => {
                    this.jump_to_error(statement, *position, message, window, cx)
                }
                ResultsEvent::Located { statement, position, message } => {
                    this.mark_error(statement, *position, message, cx)
                }
                ResultsEvent::Fix(fix) => this.apply_fix(fix, window, cx),
                ResultsEvent::FocusedRowChanged => cx.emit(QueryTabEvent::FocusedRowChanged),
                ResultsEvent::EditsApplied { failed } => {
                    this.track_statement(*failed);
                    this.sync_transaction(*failed, cx);
                    cx.notify();
                }
                ResultsEvent::OpenTable { schema, table, filter } => {
                    let (schema, table, filter) = (schema.clone(), table.clone(), Some(filter.clone()));
                    cx.emit(QueryTabEvent::OpenTable { schema, table, filter });
                }
                ResultsEvent::Stop => this.cancel(cx),
            }),
            cx.observe_global::<Schemas>(|this, cx| this.diagnostics_outdated(cx)),
            cx.observe_global::<I18n>(|this, cx| this.diagnostics_outdated(cx)),
            cx.observe(&results, |_, _, cx| cx.notify()),
        ];
        let title = dotted_title(&tab.title, &connection.name).unwrap_or(tab.title);
        results.update(cx, |results, _| results.set_title(title.clone().into()));
        let mut this = Self {
            id: tab.id,
            title: title.into(),
            connection,
            color: tab.color,
            link: Link::new(tab.saved_query_id, tab.saved_sql_baseline),
            editor,
            completion,
            hover,
            language,
            _occurrences: occurrences,
            flash,
            marks,
            marked: None,
            graph: None,
            builder: None,
            deferred: true,
            pending_builder: builder,
            flash_task: Task::ready(()),
            results,
            running: None,
            txn: TxnState::Idle,
            ddl_pending: Vec::new(),
            run_origin: None,
            query_error: None,
            diagnostics: Task::ready(()),
            diagnostics_work: Task::ready(()),
            diagnostics_stale: true,
            withheld: None,
            #[cfg(test)]
            analyses: 0,
            format_work: Task::ready(()),
            run_lines: Rc::from([]),
            _subscriptions: subscriptions,
        };
        this.text_changed(cx);
        this
    }

    pub(crate) fn first_shown(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !std::mem::take(&mut self.deferred) {
            return;
        }
        schema::ensure_loaded(&self.connection.id, self.connection.driver.clone(), cx);
        if let Some(builder) = self.pending_builder.take() {
            let places = builder.tables.into_iter().map(|t| (t.table, Place::new(t.x as f32 / 10., t.y as f32 / 10.)));
            self.open_builder(places.collect(), builder.sql_view, window, cx);
        }
    }

    pub fn focused_row(&self, cx: &App) -> Option<RowRef> {
        self.results.read(cx).focused_row(cx)
    }

    pub fn shown_grid(&self, cx: &App) -> Option<Entity<Grid>> {
        self.results.read(cx).shown_grid().cloned()
    }

    pub fn results_focus(&self, cx: &App) -> Option<FocusHandle> {
        self.results.read(cx).grid_focus(cx)
    }

    pub fn editor_has_focus(&self, window: &Window, cx: &App) -> bool {
        self.editor.read(cx).focus_handle(cx).contains_focused(window, cx)
    }

    // A builder tab's canvas while it shows.
    pub fn focus_editor(&self, window: &mut Window, cx: &mut App) {
        match self.canvas() {
            Some(view) => window.focus(&view.read(cx).focus_handle(), cx),
            None => self.editor.update(cx, |state, cx| state.focus(window, cx)),
        }
    }

    // Where the tab's keys go.
    fn keys(&self, cx: &App) -> FocusHandle {
        match self.canvas() {
            Some(view) => view.read(cx).focus_handle(),
            None => self.editor.read(cx).focus_handle(cx),
        }
    }

    pub fn is_builder(&self) -> bool {
        self.builder.is_some() || self.pending_builder.is_some()
    }

    // The SQL in view: a SQL tab's, or a builder tab's in place of its canvas.
    pub fn shows_sql(&self) -> bool {
        self.canvas().is_none()
    }

    fn canvas(&self) -> Option<&Entity<QueryBuilder>> {
        self.builder.as_ref().filter(|builder| !builder.sql_view).map(|builder| &builder.view)
    }

    pub fn insert(&self, text: &str, window: &mut Window, cx: &mut App) {
        let text = text.to_string();
        self.editor.update(cx, |state, cx| {
            state.replace(text, window, cx);
            state.focus(window, cx);
        });
    }

    pub fn sql(&self, cx: &App) -> SharedString {
        self.editor.read(cx).value()
    }

    pub fn stored(&self, cx: &App) -> EditorTab {
        EditorTab {
            id: self.id.clone(),
            connection_id: self.connection.id.clone(),
            title: self.title.to_string(),
            sql: self.sql(cx).to_string(),
            color: self.color.clone(),
            saved_query_id: self.link.id.clone(),
            saved_sql_baseline: self.link.baseline.clone(),
            table_view: None,
            diagram: None,
            structure: None,
            builder: self
                .builder
                .as_ref()
                .map(|builder| {
                    let tenths = |at: f32| (at * 10.).round() as i32;
                    let places = builder.view.read(cx).places().into_iter();
                    let tables =
                        places.map(|(table, at)| TablePlace { table, x: tenths(at.x), y: tenths(at.y) }).collect();
                    BuilderRef { tables, sql_view: builder.sql_view }
                })
                .or_else(|| self.pending_builder.clone()),
            // The workspace knows.
            pinned: false,
        }
    }

    // For the status bar.
    pub fn caret(&self, cx: &App) -> Caret {
        let state = self.editor.read(cx);
        let (position, range, text) = (state.cursor_position(), state.selected_range(), state.text());
        let chars = |offset: usize| text.byte_to_char_idx(offset.min(text.len()));
        let selected = if range.is_empty() { 0 } else { chars(range.end) - chars(range.start) };
        let selections = state.selections().len();
        Caret { line: position.line as usize + 1, column: position.character as usize + 1, selected, selections }
    }

    pub fn txn_state(&self) -> TxnState {
        self.txn
    }

    pub fn saved_query_id(&self) -> &str {
        &self.link.id
    }

    pub fn color(&self) -> &str {
        &self.color
    }

    // Kept by the link as the text changes, so the tab bar reads it every frame for free.
    pub fn is_dirty(&self, _: &App) -> bool {
        self.link.is_dirty()
    }

    fn text_changed(&mut self, cx: &mut Context<Self>) {
        self.run_lines = run_lines_of(&self.sql(cx), &self.connection.driver);
        self.link.text_changed(self.editor.read(cx).text());
    }

    fn set_disk(&mut self, disk: Option<Disk>, cx: &mut Context<Self>) {
        if self.link.set_disk(disk) {
            cx.notify();
        }
    }

    // Takes edits like name, colour or read-only. A changed driver is ignored, though the results drop their edits.
    // Another id is another database of the same connection, so suggestions follow it.
    pub fn set_connection(&mut self, connection: ConnectionConfig, cx: &mut Context<Self>) {
        self.results.update(cx, |results, cx| results.set_connection(connection.clone(), cx));
        if let Some(builder) = &self.builder
            && connection.driver == self.connection.driver
        {
            builder.view.update(cx, |view, cx| view.set_connection(connection.clone(), cx));
        }
        if connection.driver == self.connection.driver {
            if connection.id != self.connection.id {
                self.language.set_connection_id(connection.id.clone());
                if !self.deferred {
                    schema::ensure_loaded(&connection.id, connection.driver.clone(), cx);
                }
            }
            self.connection = connection;
        }
        cx.notify();
    }

    // An open transaction or staged edits keep the tab where it is.
    pub(crate) fn movable(&self, cx: &App) -> bool {
        self.txn == TxnState::Idle && !self.has_result_edits(cx) && self.running.is_none()
    }

    pub(crate) fn move_to_database(&mut self, name: &str, cx: &mut Context<Self>) {
        let connections = state::bar(cx).list_connections();
        let Some(base) = connections.iter().find(|c| c.id == scope::base_id(&self.connection.id)) else { return };
        let target = base.in_database(name);
        if target.id == self.connection.id || !self.movable(cx) {
            return;
        }
        self.set_connection(target, cx);
        self.results.update(cx, |results, cx| results.clear(cx));
        cx.emit(QueryTabEvent::Moved);
        cx.emit(QueryTabEvent::Edited);
    }

    fn database_picker(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.connection.shows_all_databases() {
            return None;
        }
        let current = self.connection.scoped_database().unwrap_or_else(|| self.connection.default_database());
        let base = scope::base_id(&self.connection.id).to_string();
        if database_pane::listed(cx, &base).is_none() {
            database_pane::ensure_listed(&base, cx);
        }
        let movable = self.movable(cx);
        let filter = self.connection.database_filter().cloned();
        let tab = cx.entity().downgrade();
        let picker = Button::new("tab-database")
            .debug_selector(|| "tab-database".into())
            .ghost()
            .tool(Icon::new(Lucide::Database), ICON_XS, current.clone())
            .tooltip(t(cx, if movable { "editor.moveToDatabase" } else { "editor.databaseBusy" }))
            .disabled(!movable)
            .dropdown_menu(move |menu, window, cx| {
                let mut menu = context_menu::fit_to_window(menu, window);
                // Read as the menu builds, so a frame copies nothing.
                let listed: Option<Vec<DatabaseInfo>> = database_pane::listed(cx, &base).map(<[_]>::to_vec);
                let Some(listed) = listed.as_ref().filter(|listed| !listed.is_empty()) else {
                    let key = if listed.is_some() { "connection.noDatabases" } else { "connection.loadingDatabases" };
                    return menu.item(PopupMenuItem::new(t(cx, key)).disabled(true));
                };
                // Compiled as the menu opens, with the Databases list's rule.
                let matcher = filter.as_ref().map(SchemaFilter::matcher).unwrap_or_default();
                for db in listed.iter().filter(|db| (!db.system && matcher.keeps(&db.name)) || db.name == current) {
                    let (tab, name) = (tab.clone(), db.name.clone());
                    menu = menu.item(
                        PopupMenuItem::new(db.name.clone())
                            .checked(db.name == current)
                            .disabled(!db.can_connect)
                            .on_click(move |_, _, cx| {
                                let _ = tab.update(cx, |tab, cx| tab.move_to_database(&name, cx));
                            }),
                    );
                }
                menu
            });
        Some(picker.into_any_element())
    }

    pub fn has_result_edits(&self, cx: &App) -> bool {
        self.results.read(cx).has_pending_edits()
    }

    pub fn set_title(&mut self, title: SharedString, cx: &mut Context<Self>) {
        self.results.update(cx, |results, _| results.set_title(title.clone()));
        self.title = title;
        cx.emit(QueryTabEvent::Edited);
        cx.notify();
    }

    // Undoable, for history entries and reopened saved queries.
    pub fn set_sql(&mut self, sql: String, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.update(cx, |state, cx| state.replace_all(sql, window, cx));
    }

    pub fn load_saved(&mut self, saved: &SavedQuery, window: &mut Window, cx: &mut Context<Self>) {
        self.set_sql(saved.sql.clone(), window, cx);
        self.link(saved, saved.sql.clone(), cx);
    }

    // A clean tab reloads; one with edits asks, unless they already match. None is a deleted or moved file.
    pub fn follow_file(&mut self, saved: Option<&SavedQuery>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(saved) = saved else { return self.set_disk(Some(Disk::Gone), cx) };
        let lf = |text: &str| text.replace("\r\n", "\n");
        if lf(&self.link.baseline) == saved.sql {
            return self.set_disk(None, cx);
        }
        let text = self.sql(cx).to_string();
        if text == self.link.baseline {
            self.load_saved(saved, window, cx);
        } else if lf(&text) == saved.sql {
            self.adopt(text, cx);
        } else {
            self.set_disk(Some(Disk::Changed(saved.sql.clone())), cx);
        }
    }

    // The file now holds `sql`.
    fn adopt(&mut self, sql: String, cx: &mut Context<Self>) {
        self.link.adopt(sql, self.editor.read(cx).text());
        cx.emit(QueryTabEvent::Edited);
        cx.notify();
    }

    // After a rename or move, which can change the id.
    pub fn relink(&mut self, saved: &SavedQuery, cx: &mut Context<Self>) {
        self.link.relink(saved.id.clone(), self.editor.read(cx).text());
        self.set_title(saved.name.clone().into(), cx);
    }

    fn link(&mut self, saved: &SavedQuery, baseline: String, cx: &mut Context<Self>) {
        self.link.link(saved.id.clone(), baseline, self.editor.read(cx).text());
        self.set_title(saved.name.clone().into(), cx);
    }

    // A linked tab updates its saved query. Any other tab asks for a name and gets linked.
    pub fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.link.is_linked() {
            return self.save_as(window, cx);
        }
        let (sql, this) = (self.sql(cx).to_string(), cx.entity().downgrade());
        let query = self.saved_query(sql.clone(), cx);
        let save = move |bar: &BarApp| bar.save_saved_query(query).map_err(|error| error.message);
        saved_queries::write(window, cx, save, move |saved, window, cx| {
            let _ = this.update(cx, |tab, cx| tab.persisted(saved, sql, window, cx));
        });
    }

    pub fn save_as(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let sql = self.sql(cx).to_string();
        let (this, baseline) = (cx.entity().downgrade(), sql.clone());
        saved_queries::save_as_new(self.connection.id.clone(), sql, window, cx, move |saved, _, cx| {
            let _ = this.update(cx, |tab, cx| tab.link(&saved, baseline.clone(), cx));
        });
    }

    // Waits for the write, for Save before closing; Save itself writes off the UI thread.
    pub fn persist(&mut self, sql: String, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let query = self.saved_query(sql.clone(), cx);
        let saved = state::bar(cx).save_saved_query(query).map_err(|error| error.message);
        self.persisted(saved, sql, window, cx)
    }

    fn saved_query(&self, sql: String, cx: &App) -> SavedQuery {
        let created_at = saved_queries::get(cx, &self.link.id).map(|q| q.created_at.clone()).unwrap_or_default();
        SavedQuery {
            id: self.link.id.clone(),
            name: self.title.to_string(),
            connection_id: self.connection.id.clone(),
            sql,
            created_at,
            updated_at: String::new(),
            folder_id: saved_queries::folder_of(&self.link.id).unwrap_or_default().to_string(),
        }
    }

    fn persisted(
        &mut self,
        saved: Result<SavedQuery, String>,
        sql: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        match saved {
            Ok(saved) => {
                saved_queries::repin(&self.link.id, &saved.id, cx);
                self.link.id = saved.id;
                saved_queries::refresh(cx);
                self.adopt(sql, cx);
                true
            }
            Err(message) => {
                saved_queries::failed(message, "errors.saveQueryFailed", window, cx);
                false
            }
        }
    }

    // A linked tab renames its saved query. Any other tab just takes a new title.
    pub fn rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.link.is_linked() {
            return self.rename_saved(window, cx);
        }
        let prompt = self.rename_prompt("tabs.renameTitle", cx);
        let this = cx.entity().downgrade();
        dialogs::prompt(prompt, window, cx, move |name, _, cx| {
            let _ = this.update(cx, |tab, cx| tab.set_title(name.into(), cx));
        });
    }

    fn rename_saved(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.link.is_linked() {
            return;
        }
        let prompt = self.rename_prompt("dialog.renameQueryTitle", cx);
        let this = cx.entity().downgrade();
        dialogs::prompt(prompt, window, cx, move |name, window, cx| {
            let _ = this.update(cx, |tab, cx| tab.apply_rename(name, window, cx));
        });
    }

    fn rename_prompt(&self, title: &str, cx: &App) -> Prompt {
        Prompt {
            title: t(cx, title),
            description: None,
            label: t(cx, "dialog.renameQueryLabel"),
            placeholder: SharedString::default(),
            initial: self.title.to_string(),
            confirm: t(cx, "common.rename"),
        }
    }

    fn apply_rename(&mut self, name: String, window: &mut Window, cx: &mut Context<Self>) {
        if *name == *self.title {
            return;
        }
        let Some(previous) = saved_queries::get(cx, &self.link.id).cloned() else { return };
        let (from, this) = (self.link.id.clone(), cx.entity().downgrade());
        let save = move |bar: &BarApp| bar.save_saved_query(SavedQuery { name, ..previous }).map_err(|e| e.message);
        saved_queries::write(window, cx, save, move |saved, window, cx| match saved {
            Ok(saved) => {
                saved_queries::repin(&from, &saved.id, cx);
                saved_queries::refresh(cx);
                let _ = this.update(cx, |tab, cx| tab.relink(&saved, cx));
            }
            Err(message) => saved_queries::failed(message, "errors.renameQueryFailed", window, cx),
        });
    }

    fn suggest(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.shows_sql() {
            self.completion.update(cx, |completion, cx| completion.request(true, window, cx));
        }
    }

    // Formats the whole text, undoably, unless it is already formatted or changes first.
    fn format(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (sql, driver) = (self.sql(cx), self.connection.driver.clone());
        let work = cx.background_spawn(async move {
            let formatted = barsql_io::format_query(&sql, &driver);
            (formatted != *sql).then_some((sql, formatted))
        });
        self.format_work = cx.spawn_in(window, async move |this, cx| {
            let Some((sql, formatted)) = work.await else { return };
            let _ = this.update_in(cx, |this, window, cx| {
                this.editor.update(cx, |state, cx| {
                    if *state.text() == sql.as_ref() {
                        state.replace_all(formatted, window, cx);
                    }
                })
            });
        });
    }

    pub fn set_transaction_ended(&mut self, cx: &mut Context<Self>) {
        self.txn = TxnState::Idle;
        cx.notify();
    }

    fn schedule_diagnostics(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.diagnostics_stale = false;
        self.withheld = None;
        self.diagnostics_work = Task::ready(());
        self.diagnostics = cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(DIAGNOSTICS_DEBOUNCE).await;
            let _ = this.update(cx, |this, cx| this.refresh_diagnostics(cx));
        });
    }

    // A hidden tab waits until it shows.
    fn diagnostics_outdated(&mut self, cx: &mut Context<Self>) {
        self.diagnostics_stale = true;
        cx.notify();
    }

    fn caret_moved(&mut self, caret: usize, cx: &mut Context<Self>) {
        if self.withheld.as_ref().is_some_and(|name| caret < name.start || caret > name.end) {
            self.withheld = None;
            self.diagnostics_outdated(cx);
        }
    }

    // A schema the text names loads its tables, and no table is flagged until they're in. The text is analysed off
    // the UI thread; an edit meanwhile drops the result, as it schedules another.
    fn refresh_diagnostics(&mut self, cx: &mut Context<Self>) {
        #[cfg(test)]
        {
            self.analyses += 1;
        }
        let sql = self.sql(cx);
        let named = lang::qualifiers(&sql, Some(&self.connection.driver));
        let loading = !schema::load_named_schemas(&self.connection.id, &named, cx).is_empty();
        let catalog = schema::catalog(cx, &self.connection.id).filter(|_| !loading);
        let labels = cx.global::<I18n>().sql_labels();
        let cursor = self.editor.read(cx).cursor();
        let work = cx.background_spawn(async move {
            catalog.map_or_else(Default::default, |catalog| sql_language::diagnostics(&sql, &catalog, &labels, cursor))
        });
        self.diagnostics_work = cx.spawn(async move |this, cx| {
            let (warnings, withheld) = work.await;
            let _ = this.update(cx, |this, cx| {
                this.show_diagnostics(warnings, cx);
                this.withheld = withheld;
                let caret = this.editor.read(cx).cursor();
                this.caret_moved(caret, cx);
            });
        });
    }

    fn show_diagnostics(&mut self, warnings: Vec<lang::SqlDiagnostic>, cx: &mut Context<Self>) {
        let query_error = self.query_error.clone();
        self.editor.update(cx, |state, cx| {
            let rope = state.text().clone();
            let Some(set) = state.diagnostics_mut() else { return };
            set.clear();
            for d in warnings {
                set.push(Diagnostic {
                    range: lsp_range(&rope, d.start..d.end),
                    severity: Some(DiagnosticSeverity::WARNING),
                    message: d.message,
                    ..Default::default()
                });
            }
            if let Some((range, message)) = query_error {
                set.push(Diagnostic {
                    range: lsp_range(&rope, range),
                    severity: Some(DiagnosticSeverity::ERROR),
                    message,
                    ..Default::default()
                });
            }
            cx.notify();
        });
    }

    // Where `position`, in characters into `statement`, falls in the buffer. The statement is found by the last run's
    // split ranges, or by its text if the buffer changed since.
    fn error_offset(&self, statement: &str, position: u32, cx: &App) -> Option<usize> {
        let buffer = self.sql(cx);
        let at_run = self.run_origin.as_ref().and_then(|origin| {
            let found =
                split_statements(&self.connection.driver, &origin.text).into_iter().find(|s| s.text == statement);
            found.map(|s| origin.base + s.range.start)
        });
        let start = at_run
            .filter(|&start| buffer.get(start..start + statement.len()) == Some(statement))
            .or_else(|| buffer.find(statement));
        start.and_then(|start| char_offset(statement, position).map(|ix| start + ix))
    }

    // Underlines where a run failed, and leaves the caret where it is.
    fn mark_error(&mut self, statement: &str, position: u32, message: &str, cx: &mut Context<Self>) {
        let Some(offset) = self.error_offset(statement, position, cx) else { return };
        self.query_error = Some((word_range(&self.sql(cx), offset), message.to_string()));
        self.refresh_diagnostics(cx);
    }

    fn jump_to_error(
        &mut self,
        statement: &str,
        position: u32,
        message: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.canvas().is_some() {
            self.show_builder_sql(true, window, cx);
        }
        let Some(offset) = self.error_offset(statement, position, cx) else {
            self.focus_editor(window, cx);
            return;
        };
        self.query_error = Some((word_range(&self.sql(cx), offset), message.to_string()));
        self.editor.update(cx, |state, cx| {
            let position = state.text().offset_to_position(offset);
            state.set_cursor_position(position, window, cx);
        });
        self.refresh_diagnostics(cx);
    }

    // Puts the name the error card offered in place of the misspelt one, as one edit to undo.
    pub(crate) fn apply_fix(&mut self, fix: &Fix, window: &mut Window, cx: &mut Context<Self>) {
        let Some(start) = self.error_offset(&fix.statement, fix.position, cx) else { return };
        let Some(range) = misspelt_range(&self.sql(cx), start, &fix.name) else { return };
        self.query_error = None;
        let meant = fix.meant.clone();
        self.editor.update(cx, |state, cx| editor_commands::replace_range(state, range, meant, window, cx));
        self.focus_editor(window, cx);
        self.refresh_diagnostics(cx);
    }

    // The selection, or with nothing selected the statement holding the caret, as DataGrip's Execute does.
    fn run_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.canvas().is_some() {
            return self.run_all(window, cx);
        }
        if let Some((text, base, statement)) = self.selection_or_statement(cx) {
            if statement && self.running.is_none() {
                self.flash(base..base + text.len(), cx);
            }
            self.run_sql(text, base, window, cx);
        }
    }

    // A selection that isn't blank, else the statement at the caret; where it starts, and whether it is the statement.
    fn selection_or_statement(&self, cx: &App) -> Option<(String, usize, bool)> {
        let state = self.editor.read(cx);
        let selected = state.selected_text().to_string();
        if !selected.trim().is_empty() {
            return Some((selected, state.selected_range().start, false));
        }
        self.statement_at_caret(cx).map(|(text, base)| (text, base, true))
    }

    // The statement whose region holds the caret, and where its text starts.
    fn statement_at_caret(&self, cx: &App) -> Option<(String, usize)> {
        let state = self.editor.read(cx);
        let (sql, cursor) = (state.value(), state.cursor());
        let statements = lang::parse_statements(&sql, Some(&self.connection.driver));
        let statement =
            statements.iter().find(|s| cursor >= s.start && cursor <= s.end && !s.text.trim().is_empty())?;
        Some((statement.text.to_string(), statement.text.as_ptr() as usize - sql.as_ptr() as usize))
    }

    // Shows briefly which statement a run picked.
    fn flash(&mut self, range: Range<usize>, cx: &mut Context<Self>) {
        let color = cx.theme().primary.opacity(0.16);
        let mark = RangeDecoration::new(range).with_style(RangeDecorationStyle::Fill).with_color(color);
        self.flash.set(vec![mark], cx);
        let flash = self.flash.clone();
        self.flash_task = cx.spawn(async move |_, cx| {
            cx.background_executor().timer(FLASH).await;
            cx.update(|cx| flash.clear(cx));
        });
    }

    pub(crate) fn run_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let sql = self.sql(cx).to_string();
        if !sql.trim().is_empty() {
            self.run_sql(sql, 0, window, cx);
        }
    }

    // When several statements start on the line, runs the one holding the caret.
    fn run_line(&mut self, line: usize, window: &mut Window, cx: &mut Context<Self>) {
        let state = self.editor.read(cx);
        let (sql, cursor) = (state.value().to_string(), state.cursor());
        let cursor_line = sql[..cursor.min(sql.len())].matches('\n').count() + 1;
        let statements = lang::parse_statements(&sql, Some(&self.connection.driver));
        let on_line: Vec<_> = statements.iter().filter(|s| s.run_line == line).collect();
        let at_cursor =
            on_line.iter().find(|s| cursor_line == line && cursor >= s.start && cursor < s.end).or(on_line.first());
        if let Some(statement) = at_cursor {
            let base = statement.text.as_ptr() as usize - sql.as_ptr() as usize;
            let text = statement.text.to_string();
            if self.running.is_none() {
                self.flash(base..base + text.len(), cx);
            }
            self.run_sql(text, base, window, cx);
        }
    }

    fn run_sql(&mut self, sql: String, base: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.running.is_some() {
            return;
        }
        self.after_discard(window, cx, move |tab, window, cx| {
            tab.with_params(sql.clone(), window, cx, move |tab, sql, window, cx| {
                tab.after_check(sql, window, cx, move |tab, sql, window, cx| tab.execute(sql, base, window, cx))
            })
        });
    }

    // A run replaces the results, so changed rows not yet saved ask first.
    fn after_discard(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        then: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) {
        let pending = self.results.read(cx).pending_edits();
        if pending == 0 {
            return then(self, window, cx);
        }
        let confirm = Confirm {
            title: t(cx, "results.discardTitle"),
            description: t_count(cx, "results.discardDescription", pending as i64, &[]),
            detail: None,
            confirm: t(cx, "results.discardConfirm"),
            danger: true,
        };
        let tab = cx.entity().downgrade();
        dialogs::confirm(confirm, window, cx, move |window, cx| {
            let _ = tab.update(cx, |tab, cx| {
                tab.results.update(cx, |results, cx| results.clear(cx));
                then(tab, window, cx);
            });
        });
    }

    // Hands `then` the SQL, after asking for the values of its `:name` placeholders if it has any.
    fn with_params(
        &mut self,
        sql: String,
        window: &mut Window,
        cx: &mut Context<Self>,
        then: impl Fn(&mut Self, String, &mut Window, &mut Context<Self>) + 'static,
    ) {
        let params = find_params(Some(&self.connection.driver), &sql);
        if params.is_empty() {
            return then(self, sql, window, cx);
        }
        let tab = cx.entity().downgrade();
        params_dialog::open(param_names(&params), window, cx, move |values, window, cx| {
            let filled = substitute(&sql, &params, |name| values.get(name).cloned().unwrap_or_else(|| "NULL".into()));
            let _ = tab.update(cx, |tab, cx| then(tab, filled, window, cx));
        });
    }

    // Hands `then` the SQL, after a confirmation when it would change every row of a table, or change anything on
    // a connection that asks first. A read-only connection refuses changes anyway.
    fn after_check(
        &mut self,
        sql: String,
        window: &mut Window,
        cx: &mut Context<Self>,
        then: impl Fn(&mut Self, String, &mut Window, &mut Context<Self>) + 'static,
    ) {
        let Some(confirm) = self.change_check(&sql, cx) else { return then(self, sql, window, cx) };
        let tab = cx.entity().downgrade();
        dialogs::confirm(confirm, window, cx, move |window, cx| {
            let _ = tab.update(cx, |tab, cx| then(tab, sql.clone(), window, cx));
        });
    }

    fn change_check(&self, sql: &str, cx: &App) -> Option<Confirm> {
        let connection = &self.connection;
        if connection.read_only {
            return None;
        }
        let every_row = match unbounded_writes(&connection.driver, sql).as_slice() {
            [] => None,
            ["DELETE"] => Some(t(cx, "safety.everyRowDelete")),
            [_] => Some(t(cx, "safety.everyRowUpdate")),
            many => Some(t_with(cx, "safety.everyRowMany", &[("count", &many.len().to_string())])),
        };
        let (title, description) = match every_row {
            Some(description) => (t(cx, "safety.everyRowTitle"), description),
            None if connection.confirm_changes && !is_read_only(&connection.driver, sql) => {
                let label = connection.label();
                let name = [("name", label.as_str())];
                (t_with(cx, "safety.changesTitle", &name), t_with(cx, "safety.changesDescription", &name))
            }
            None => return None,
        };
        let detail: String = sql.trim().chars().take(4_000).collect();
        Some(Confirm { title, description, detail: Some(detail.into()), confirm: t(cx, "editor.run"), danger: true })
    }

    fn execute(&mut self, sql: String, base: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.running.is_some() {
            return;
        }
        if self.query_error.take().is_some() {
            self.refresh_diagnostics(cx);
        }
        self.run_origin = Some(RunOrigin { base, text: sql.clone() });
        // A lone BEGIN, COMMIT or ROLLBACK drives the tab's transaction instead of running raw.
        if let Some(control) = detect_transaction_control(&sql, Some(&self.connection.driver)) {
            self.transaction(control, true, window, cx);
            return;
        }
        self.results.update(cx, |results, cx| results.clear(cx));
        // Off the UI thread, as a big script takes a while to read and only the run's end needs it.
        let scan = {
            let (driver, sql) = (self.connection.driver.clone(), sql.clone());
            cx.background_spawn(async move { catalog_changes(&driver, &sql) })
        };
        let bar = state::bar(cx);
        let (connection_id, tab_id) = (self.connection.id.clone(), self.id.clone());
        let start = state::spawn(cx, async move { bar.execute_query_stream(&connection_id, &tab_id, &sql).await });
        let results = self.results.downgrade();
        let work = cx.spawn_in(window, async move |this, cx| {
            let mut failed = false;
            match start.await {
                Some(Ok(handle)) => {
                    while let Ok(event) = handle.events.recv().await {
                        let done = matches!(event, RunEvent::Done { .. });
                        let Ok(outcome) = results.update_in(cx, |results, window, cx| results.apply(event, window, cx))
                        else {
                            return;
                        };
                        if let Some(outcome) = outcome {
                            failed |= outcome;
                            let _ = this.update(cx, |this, _| this.track_statement(outcome));
                        }
                        if done {
                            break;
                        }
                    }
                }
                Some(Err(error)) => {
                    let _ = results.update(cx, |results, cx| results.show_error(error, cx));
                }
                None => {}
            }
            let changes = scan.await;
            let _ = this.update(cx, |this, cx| {
                for change in changes {
                    if !this.ddl_pending.contains(&change) {
                        this.ddl_pending.push(change);
                    }
                }
                this.finish_run(failed, cx)
            });
        });
        self.start_running(work, cx);
    }

    fn start_running(&mut self, work: Task<()>, cx: &mut Context<Self>) {
        let tick = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(STATUS_TICK).await;
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        });
        let started = Instant::now();
        self.results.update(cx, |results, cx| results.set_running(Some(started), cx));
        self.running = Some(Running { started, _work: work, _tick: tick });
        cx.notify();
    }

    fn finish_run(&mut self, failed: bool, cx: &mut Context<Self>) {
        self.running = None;
        self.results.update(cx, |results, cx| results.set_running(None, cx));
        self.sync_transaction(failed, cx);
        self.refresh_catalog(cx);
        cx.emit(QueryTabEvent::RunFinished);
        // A tab opened while the server was down gets its schema once a run gets through.
        schema::ensure_loaded(&self.connection.id, self.connection.driver.clone(), cx);
        cx.notify();
    }

    // A failed or unrun statement only costs a needless load. DDL that a rollback can undo waits for the commit.
    fn refresh_catalog(&mut self, cx: &mut Context<Self>) {
        let held = self.txn != TxnState::Idle && self.connection.driver.capabilities().transactional_ddl;
        if !held && !self.ddl_pending.is_empty() {
            schema::refresh_after_ddl(&self.connection.id, &std::mem::take(&mut self.ddl_pending), cx);
        }
    }

    fn track_statement(&mut self, failed: bool) {
        if self.txn != TxnState::Idle {
            self.txn = if failed { TxnState::Error } else { TxnState::Active };
        }
    }

    // A run stops at its first failure, so when it opened the transaction, `failed` means a statement in it failed.
    fn sync_transaction(&mut self, failed: bool, cx: &mut Context<Self>) {
        let open = state::bar(cx).transaction_status(&self.id);
        self.txn = match (open, self.txn) {
            (false, _) => TxnState::Idle,
            (true, TxnState::Idle) if failed => TxnState::Error,
            (true, TxnState::Idle) => TxnState::Active,
            (true, state) => state,
        };
    }

    pub(crate) fn cancel(&mut self, cx: &mut Context<Self>) {
        state::bar(cx).cancel_query(&self.id);
    }

    pub fn go_to_line(&self, window: &mut Window, cx: &mut App) {
        editor_commands::go_to_line(&self.editor, window, cx);
    }

    // `confirm` shows the result message a typed BEGIN, COMMIT or ROLLBACK gets. Toolbar buttons pass false.
    pub(crate) fn transaction(
        &mut self,
        control: TxnControl,
        confirm: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let bar = state::bar(cx);
        let (connection_id, tab_id) = (self.connection.id.clone(), self.id.clone());
        let work = state::spawn(cx, async move {
            match control {
                TxnControl::Begin => bar.begin_transaction(&connection_id, &tab_id).await,
                TxnControl::Commit => bar.commit_transaction(&tab_id).await,
                TxnControl::Rollback => bar.rollback_transaction(&tab_id).await,
            }
        });
        cx.spawn_in(window, async move |this, cx| {
            let Some(result) = work.await else { return };
            let _ = this.update_in(cx, |this, window, cx| {
                this.sync_transaction(false, cx);
                if control == TxnControl::Rollback && result.is_ok() {
                    this.ddl_pending.clear();
                }
                this.refresh_catalog(cx);
                let message = match control {
                    TxnControl::Begin => "results.txnBegin",
                    TxnControl::Commit => "results.txnCommit",
                    TxnControl::Rollback => "results.txnRollback",
                };
                match result {
                    Ok(()) if confirm => {
                        this.results.update(cx, |results, cx| results.show_message(t(cx, message), cx))
                    }
                    Ok(()) => {}
                    // With edits staged in the results, a toolbar button's failure shows in a dialog, not in their place.
                    Err(error) if !confirm && this.has_result_edits(cx) => {
                        dialogs::alert(t(cx, "errors.generic"), error.message.into(), window, cx)
                    }
                    Err(error) => this.results.update(cx, |results, cx| results.show_error(error, cx)),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn can_analyze(&self) -> bool {
        self.connection.driver.capabilities().explain_analyze
    }

    // Uses the selection, else the statement at the caret, else the whole text.
    fn explain_text(&self, cx: &App) -> String {
        self.explain_source(cx).0
    }

    // The text explain takes, and where in the editor it begins.
    fn explain_source(&self, cx: &App) -> (String, usize) {
        let whole = || (self.editor.read(cx).value().to_string(), 0);
        let (text, base) = match self.canvas() {
            Some(_) => whole(),
            None => self.selection_or_statement(cx).map_or_else(whole, |(text, base, _)| (text, base)),
        };
        let lead = text.len() - text.trim_start().len();
        (text.trim().to_string(), base + lead)
    }

    // Where `sql` is now, nearest its old offset.
    fn statement_at(&self, offset: usize, sql: &str, cx: &App) -> Option<usize> {
        self.sql(cx).match_indices(sql).map(|(at, _)| at).min_by_key(|at| at.abs_diff(offset))
    }

    // Marks a graph pick where its statement now is.
    fn reveal(&mut self, sql: &str, offset: usize, event: &AlgebraEvent, window: &mut Window, cx: &mut Context<Self>) {
        let AlgebraEvent::Reveal { range, color } = event;
        let Some(range) = range else { return self.unmark(cx) };
        let Some(start) = self.statement_at(offset, sql, cx) else {
            toast::error(t(cx, "algebra.stale"), cx);
            return self.let_go(cx);
        };
        let mark = RangeDecoration::new(start + range.start..start + range.end)
            .with_style(RangeDecorationStyle::Fill)
            .with_color(color.opacity(0.3));
        self.marks.set(vec![mark], cx);
        let caret = self.editor.update(cx, |state, cx| {
            let position = state.text().offset_to_position(start + range.start);
            state.set_cursor_position(position, window, cx);
            state.cursor()
        });
        self.marked = Some(caret);
        // Keys stay the editor's, so its shortcuts work after a click in the graph.
        self.focus_editor(window, cx);
    }

    fn unmark(&mut self, cx: &mut Context<Self>) {
        if self.marked.take().is_some() {
            self.marks.clear(cx);
        }
    }

    // Drops the mark and the graph's pick.
    fn let_go(&mut self, cx: &mut Context<Self>) {
        self.unmark(cx);
        if let Some((graph, _)) = &self.graph {
            let _ = graph.update(cx, |graph, cx| graph.let_go(cx));
        }
    }

    #[cfg(test)]
    pub(crate) fn marked(&self) -> bool {
        self.marked.is_some()
    }

    // Shares the running state because an analyze takes as long as the query and cancels the same way.
    pub(crate) fn explain(&mut self, analyze: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.running.is_some() || (analyze && !self.can_analyze()) {
            return;
        }
        let sql = self.explain_text(cx);
        if sql.is_empty() {
            return;
        }
        // An analyze runs the statement.
        self.after_discard(window, cx, move |tab, window, cx| {
            tab.with_params(sql.clone(), window, cx, move |tab, sql, window, cx| match analyze {
                true => tab.after_check(sql, window, cx, |tab, sql, window, cx| tab.explain_sql(sql, true, window, cx)),
                false => tab.explain_sql(sql, false, window, cx),
            })
        });
    }

    // Replaces the results like a plan, asking about unsaved edits first.
    fn show_algebra(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (sql, offset) = self.explain_source(cx);
        if self.running.is_some() || sql.is_empty() {
            return;
        }
        let root = match algebra_graph::parse(&sql, &self.connection) {
            Ok(root) => root,
            Err(error) => return algebra_graph::report(error, &sql, cx),
        };
        self.after_discard(window, cx, move |tab, window, cx| {
            tab.unmark(cx);
            let (connection, root, sql) = (tab.connection.clone(), root.clone(), sql.clone());
            let graph = cx.new(|cx| AlgebraGraph::new(connection, root, window, cx));
            let picks = cx.subscribe_in(&graph, window, move |tab, _, event: &AlgebraEvent, window, cx| {
                tab.reveal(&sql, offset, event, window, cx)
            });
            // Whatever takes the graph's place takes its mark too.
            let gone = cx.observe_release(&graph, |tab, _, cx| tab.unmark(cx));
            tab.graph = Some((graph.downgrade(), [picks, gone]));
            tab.results.update(cx, |results, cx| results.show_algebra(graph, cx));
        });
    }

    // For a new builder tab: the selection, else the statement at the caret, or why the builder can't show it.
    pub(crate) fn builder_source(&self, cx: &App) -> Result<String, SharedString> {
        let text = self.selection_or_statement(cx).map(|(text, ..)| text).unwrap_or_default();
        let sql = code_of(&text);
        match design::import(&sql, &self.connection.driver, &|_| None) {
            Ok(_) => Ok(sql),
            Err(problem) => Err(query_builder::problem_text(&problem, &sql, cx)),
        }
    }

    fn open_builder(
        &mut self,
        places: Vec<(String, Place)>,
        sql_view: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (connection, text) = (self.connection.clone(), self.sql(cx).to_string());
        let view = cx.new(|cx| QueryBuilder::new(connection, places, cx));
        view.update(cx, |view, cx| view.load(&text, cx));
        let subscriptions = [
            cx.subscribe_in(&view, window, |this, _, event: &BuilderEvent, window, cx| match event {
                BuilderEvent::Changed { base, sql } => this.write_builder(base, sql, window, cx),
                BuilderEvent::Moved => cx.emit(QueryTabEvent::Edited),
                BuilderEvent::EditSql => this.show_builder_sql(true, window, cx),
            }),
            // Its tools are in this tab's toolbar.
            cx.observe(&view, |_, _, cx| cx.notify()),
        ];
        self.builder = Some(Builder { view, sql_view, _subscriptions: subscriptions });
        self.editor.read(cx).focus_handle(cx).tab_stop(sql_view);
    }

    pub(crate) fn add_builder_table(&mut self, schema: &str, table: &str, cx: &mut Context<Self>) {
        if let Some(builder) = &self.builder {
            builder.view.update(cx, |view, cx| view.add_table(schema, table, None, cx));
        }
    }

    pub(crate) fn toggle_builder_view(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let show = self.canvas().is_some();
        self.show_builder_sql(show, window, cx);
    }

    // The canvas, redrawn from any edits to its SQL, or the SQL in its place.
    pub(crate) fn show_builder_sql(&mut self, show: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(builder) = self.builder.as_mut().filter(|builder| builder.sql_view != show) else { return };
        builder.sql_view = show;
        // Hidden on the canvas, the editor is no stop for Tab.
        self.editor.read(cx).focus_handle(cx).tab_stop(show);
        self.reload_builder(cx);
        self.focus_editor(window, cx);
        cx.emit(QueryTabEvent::Edited);
        cx.notify();
    }

    // The canvas's Undo and Redo, for the editor, whose edits they are.
    fn editor_action(&self, action: Box<dyn Action>, window: &mut Window, cx: &mut Context<Self>) {
        let focus = self.editor.read(cx).focus_handle(cx);
        window.defer(cx, move |window, cx| focus.dispatch_action(action.as_ref(), window, cx));
    }

    // One edit to undo, over only the text it was made from.
    fn write_builder(&mut self, base: &str, sql: &str, window: &mut Window, cx: &mut Context<Self>) {
        if *self.sql(cx) != *base {
            return;
        }
        let (end, sql) = (self.editor.read(cx).text().len(), sql.to_string());
        self.editor.update(cx, |state, cx| editor_commands::replace_range(state, 0..end, sql, window, cx));
    }

    // At once while the canvas shows, as Undo and Redo change the text under it; edits to the SQL view wait for it.
    fn reload_builder(&mut self, cx: &mut Context<Self>) {
        let Some(view) = self.canvas().cloned() else { return };
        let sql = self.sql(cx);
        if view.read(cx).source() != &*sql {
            view.update(cx, |view, cx| view.load(&sql, cx));
        }
    }

    #[cfg(any(test, feature = "snapshot"))]
    pub(crate) fn builder(&self) -> Option<Entity<QueryBuilder>> {
        self.builder.as_ref().map(|builder| builder.view.clone())
    }

    fn explain_sql(&mut self, sql: String, analyze: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.running.is_some() {
            return;
        }
        let bar = state::bar(cx);
        let (connection_id, tab_id) = (self.connection.id.clone(), self.id.clone());
        let plan = state::spawn(cx, async move { bar.explain_query(&connection_id, &tab_id, &sql, analyze).await });
        let work = cx.spawn_in(window, async move |this, cx| {
            let result = plan.await;
            let _ = this.update(cx, |this, cx| {
                this.results.update(cx, |results, cx| {
                    match result {
                        Some(Ok(plan)) => results.show_plan(plan, cx),
                        Some(Err(error)) => results.show_error(error, cx),
                        None => {}
                    }
                    results.set_running(None, cx);
                });
                this.running = None;
                cx.notify();
            });
        });
        self.start_running(work, cx);
    }

    // A run going on, for the status bar. Once it's done the results say how it went.
    pub fn live_status(&self, cx: &App) -> Option<SharedString> {
        let running = self.running.as_ref()?;
        let seconds = format!("{:.1}", running.started.elapsed().as_secs_f64());
        Some(match self.results.read(cx).streamed_rows(cx) {
            Some(rows) if rows > 0 => t_count(cx, "app.statusStreaming", rows as i64, &[("seconds", &seconds)]),
            _ => t_with(cx, "app.statusRunning", &[("seconds", &seconds)]),
        })
    }

    fn disk_bar(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let changed = matches!(self.link.disk.as_ref()?, Disk::Changed(_));
        let message = t(cx, if changed { "editor.changedOnDisk" } else { "editor.goneFromDisk" });
        let bar = form::warning_bar(message, cx).debug_selector(|| "disk-changed".into()).when(changed, |bar| {
            bar.child(
                Button::new("disk-reload")
                    .debug_selector(|| "disk-reload".into())
                    .small()
                    .label(t(cx, "editor.reloadFromDisk"))
                    .on_click(cx.listener(|this, _, window, cx| this.reload_from_disk(window, cx))),
            )
            .child(
                Button::new("disk-keep")
                    .debug_selector(|| "disk-keep".into())
                    .small()
                    .ghost()
                    .label(t(cx, "editor.keepMine"))
                    .on_click(cx.listener(|this, _, _, cx| this.keep_mine(cx))),
            )
        });
        Some(bar)
    }

    fn reload_from_disk(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(sql) = self.link.take_changed() else { return };
        self.set_sql(sql.clone(), window, cx);
        self.adopt(sql, cx);
    }

    // The next save overwrites the file's new version.
    fn keep_mine(&mut self, cx: &mut Context<Self>) {
        if let Some(sql) = self.link.take_changed() {
            self.adopt(sql, cx);
        }
    }

    // Run and Run all lead, then Explain and Builder, then saving. Stop stands in for both runs while one is going.
    // The transaction sits at the far end.
    fn toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let (sidebar, border) = (cx.theme().sidebar, cx.theme().border);
        let bar = h_flex()
            .debug_selector(|| "query-toolbar".into())
            .flex_none()
            .h(STRIP)
            .px(STRIP_PAD)
            .gap(rems(0.462))
            .bg(sidebar)
            .border_b_1()
            .border_color(border);
        let divider = || div().flex_none().w(px(1.)).h(rems(1.231)).mx(rems(0.154)).bg(border);
        // A builder tab: Run and Explain, the switch between its canvas and its SQL, then that view's tools.
        if self.builder.is_some() {
            // The database and a transaction typed into the SQL view, before the canvas's own tools.
            let picker = self.database_picker(cx);
            let txn = (self.txn != TxnState::Idle).then(|| self.transaction_controls(cx).into_any_element());
            let mut lead = (picker.is_some() || txn.is_some())
                .then(|| h_flex().gap(rems(0.462)).children(picker).children(txn).into_any_element());
            let tools = match self.canvas().cloned() {
                Some(view) => view.update(cx, |view, cx| view.tools(lead.take(), cx).into_any_element()),
                None => self.sql_tools(cx).into_any_element(),
            };
            return bar
                .child(self.run_buttons(cx))
                .child(self.explain_button(cx))
                .child(divider())
                .child(self.view_switch(cx))
                .child(divider())
                .child(tools)
                .children(lead);
        }
        let linked = self.link.is_linked();
        let (save, save_hint) = match linked {
            true => ("editor.update", "tooltip.updateSavedQuery"),
            false => ("editor.save", "tooltip.saveQuery"),
        };
        let left = self
            .run_buttons(cx)
            .child(self.explain_button(cx))
            .child(self.builder_button(cx))
            .child(divider())
            .child(self.save_button(save, save_hint, cx))
            .when(linked, |el| {
                el.child(
                    Button::new("rename-query")
                        .debug_selector(|| "rename-query".into())
                        .ghost()
                        .tool_icon(Icon::new(Lucide::SquarePen), ICON_XS)
                        .tooltip(hint("tooltip.renameSavedQuery", "renameSavedQuery", cx))
                        .on_click(cx.listener(|this, _, window, cx| this.rename_saved(window, cx))),
                )
            });
        bar.justify_between()
            .child(left)
            .child(h_flex().gap(rems(0.462)).children(self.database_picker(cx)).child(self.transaction_controls(cx)))
    }

    fn run_buttons(&self, cx: &mut Context<Self>) -> Div {
        let buttons = h_flex().gap(rems(0.462));
        if self.running.is_some() {
            return buttons.child(
                Button::new("stop")
                    .debug_selector(|| "stop".into())
                    .danger()
                    .tool(Icon::new(Lucide::Square), ICON_XS, t(cx, "editor.stop"))
                    .tooltip(t(cx, "tooltip.stopQuery"))
                    .on_click(cx.listener(|this, _, _, cx| this.cancel(cx))),
            );
        }
        let run = match () {
            _ if self.canvas().is_some() => "queryBuilder.runTooltip",
            _ if !self.editor.read(cx).selected_range().is_empty() => "tooltip.runSelection",
            _ => "tooltip.runStatementAtCaret",
        };
        buttons
            .child(
                Button::new("run")
                    .debug_selector(|| "run".into())
                    .primary()
                    .tool(Icon::new(Lucide::Play), ICON_XS, t(cx, "editor.run"))
                    .tooltip(hint(run, "runSelection", cx))
                    .on_click(cx.listener(|this, _, window, cx| this.run_selection(window, cx))),
            )
            .when(self.builder.is_none(), |buttons| {
                buttons.child(
                    Button::new("run-all")
                        .debug_selector(|| "run-all".into())
                        .tool(Icon::new(Lucide::SkipForward), ICON_XS, t(cx, "editor.contextRunAll"))
                        .tooltip(hint("tooltip.runAll", "runAll", cx))
                        .on_click(cx.listener(|this, _, window, cx| this.run_all(window, cx))),
                )
            })
    }

    fn builder_button(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        Button::new("open-builder")
            .debug_selector(|| "open-builder".into())
            .tool(Icon::new(Lucide::Blocks), ICON_XS, t(cx, "queryBuilder.open"))
            .tooltip(hint("queryBuilder.openTooltip", "openQueryBuilder", cx))
            .on_click(cx.listener(|_, _, _, cx| cx.emit(QueryTabEvent::OpenBuilder)))
    }

    // A builder tab's canvas or its SQL.
    fn view_switch(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let sql = self.shows_sql();
        let tip = hint("queryBuilder.switchTooltip", "openQueryBuilder", cx);
        form::toggle_group()
            .flex_none()
            .child(
                form::toggle_small("view-builder", t(cx, "queryBuilder.open"), !sql)
                    .debug_selector(|| "view-builder".into())
                    .tooltip(tip.clone())
                    .on_click(cx.listener(|this, _, window, cx| this.show_builder_sql(false, window, cx))),
            )
            .child(
                form::toggle_small("view-sql", t(cx, "queryBuilder.sqlView"), sql)
                    .debug_selector(|| "view-sql".into())
                    .tooltip(tip)
                    .on_click(cx.listener(|this, _, window, cx| this.show_builder_sql(true, window, cx))),
            )
    }

    fn sql_tools(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        h_flex()
            .flex_1()
            .min_w_0()
            .gap(rems(0.462))
            .child(
                Button::new("copy-sql")
                    .debug_selector(|| "copy-sql".into())
                    .tool(Icon::new(Lucide::Copy), ICON_XS, t(cx, "common.copy"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(this.sql(cx).to_string()));
                        toast::success(t(cx, "toast.copiedClipboard"), cx);
                    })),
            )
            .child(
                Button::new("open-sql")
                    .debug_selector(|| "open-sql".into())
                    .tool(Icon::new(Lucide::SquarePen), ICON_XS, t(cx, "queryBuilder.openInEditor"))
                    .on_click(cx.listener(|this, _, _, cx| cx.emit(QueryTabEvent::OpenSql(this.sql(cx).to_string())))),
            )
    }

    // A linked tab's caret offers Save as.
    fn save_button(&self, label: &str, tooltip: &str, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let save = Button::new("save-query")
            .debug_selector(|| "save-query".into())
            .tool(Icon::new(Lucide::Bookmark), ICON_XS, t(cx, label))
            .tooltip(hint(tooltip, "saveQuery", cx))
            .on_click(cx.listener(|this, _, window, cx| this.save(window, cx)));
        if !self.link.is_linked() {
            return save.into_any_element();
        }
        let items = |menu: PopupMenu, cx: &App| {
            menu.menu(t(cx, "editor.update"), Box::new(SaveQuery)).menu(t(cx, "editor.saveAs"), Box::new(SaveQueryAs))
        };
        self.split_button(save, "save-menu", t(cx, "editor.saveOptions"), false, items, cx)
    }

    // The caret's items act where the tab's keys go.
    fn split_button(
        &self,
        main: Button,
        caret: &'static str,
        tooltip: SharedString,
        disabled: bool,
        items: impl Fn(PopupMenu, &App) -> PopupMenu + 'static,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tab = cx.entity().downgrade();
        h_flex()
            .child(main.rounded_tr(px(0.)).rounded_br(px(0.)))
            .child(
                Button::new(caret)
                    .debug_selector(move || caret.into())
                    .tool_icon(Icon::new(IconName::ChevronDown), ICON_XS)
                    .px(rems(0.308))
                    .rounded_tl(px(0.))
                    .rounded_bl(px(0.))
                    .border_l_0()
                    .tooltip(tooltip)
                    .disabled(disabled)
                    .dropdown_menu(move |menu, _, cx| {
                        let focus = tab.upgrade().map(|tab| tab.read(cx).keys(cx));
                        items(menu.when_some(focus, |menu, focus| menu.action_context(focus)), cx)
                    }),
            )
            .into_any_element()
    }

    // Explain, with Explain analyze and the algebra graph in its menu.
    fn explain_button(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let (running, analyze) = (self.running.is_some(), self.can_analyze());
        let explain = Button::new("explain")
            .debug_selector(|| "explain".into())
            .tool(Icon::new(Lucide::Route), ICON_XS, t(cx, "editor.explain"))
            .tooltip(hint("tooltip.explain", "explainQuery", cx))
            .disabled(running)
            .on_click(cx.listener(|this, _, window, cx| this.explain(false, window, cx)));
        let items = move |menu: PopupMenu, cx: &App| {
            menu.menu(t(cx, "editor.explain"), Box::new(ExplainQuery))
                .when(analyze, |menu| menu.menu(t(cx, "editor.explainAnalyze"), Box::new(ExplainAnalyze)))
                .separator()
                .menu(t(cx, "algebra.title"), Box::new(ShowAlgebra))
        };
        self.split_button(explain, "explain-menu", t(cx, "editor.explainOptions"), running, items, cx)
    }

    fn can_begin(&self) -> bool {
        self.builder.is_none()
            && self.txn == TxnState::Idle
            && !self.connection.read_only
            && self.connection.driver.capabilities().interactive_transactions
    }

    // Begin while none is open, else the open transaction's state with Commit and Rollback.
    fn transaction_controls(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let (danger, warning) = (cx.theme().danger, cx.theme().warning);
        let el = h_flex().gap(rems(0.462));
        match self.txn {
            TxnState::Idle if !self.can_begin() => el,
            TxnState::Idle => el.child(
                Button::new("begin-txn")
                    .debug_selector(|| "begin-txn".into())
                    .ghost()
                    .tool(Icon::new(Lucide::GitBranch), ICON_XS, t(cx, "editor.beginTxn"))
                    .tooltip(t(cx, "editor.beginTxnHint"))
                    .on_click(
                        cx.listener(|this, _, window, cx| this.transaction(TxnControl::Begin, false, window, cx)),
                    ),
            ),
            state => {
                let (key, color) = match state {
                    TxnState::Error => ("editor.txnError", danger),
                    _ => ("editor.txnActive", warning),
                };
                el.child(
                    h_flex()
                        .gap(rems(0.385))
                        .h(rems(form::TOOL_REM))
                        .px(rems(0.615))
                        .rounded(RADIUS)
                        .text_size(TEXT_XS)
                        .text_color(color)
                        .bg(color.opacity(TINT))
                        .border_1()
                        .border_color(color.opacity(TINT_BORDER))
                        .child(div().size(DOT_SM).rounded_full().bg(color))
                        .child(t(cx, key)),
                )
                .child(
                    Button::new("commit-txn")
                        .debug_selector(|| "commit-txn".into())
                        .tool(Icon::new(IconName::Check), ICON_XS, t(cx, "editor.commitTxn"))
                        .on_click(
                            cx.listener(|this, _, window, cx| this.transaction(TxnControl::Commit, false, window, cx)),
                        ),
                )
                .child(
                    Button::new("rollback-txn")
                        .debug_selector(|| "rollback-txn".into())
                        .tool(Icon::new(Lucide::Undo2), ICON_XS, t(cx, "editor.rollbackTxn"))
                        .on_click(
                            cx.listener(|this, _, window, cx| {
                                this.transaction(TxnControl::Rollback, false, window, cx)
                            }),
                        ),
                )
            }
        }
    }
}

impl EventEmitter<QueryTabEvent> for QueryTab {}

// A toolbar tooltip with the action's current shortcut.
fn hint(key: &str, shortcut: &str, cx: &App) -> SharedString {
    t_with(cx, key, &[("shortcut", &shortcuts::shown(shortcut, cx))])
}

// Running first, then editing, as VS Code's and DataGrip's editor menus are.
fn editor_menu(
    editor: Entity<EditorState>,
    analyze: bool,
) -> impl Fn(NativeMenu, &mut Window, &mut App) -> NativeMenu + 'static {
    move |native, window, cx| {
        let state = editor.read(cx);
        let editable = state.is_editable();
        let pastable = editable && cx.read_from_clipboard().is_some();
        let run = match state.selected_range().is_empty() {
            true => "editor.contextRunStatement",
            false => "editor.contextRunSelection",
        };
        let mut entries = vec![
            Entry::item(t(cx, run), RunSelection, false),
            Entry::item(t(cx, "editor.contextRunAll"), RunAll, false),
            Entry::item(t(cx, "editor.explain"), ExplainQuery, false),
        ];
        if analyze {
            entries.push(Entry::item(t(cx, "editor.explainAnalyze"), ExplainAnalyze, false));
        }
        entries.push(Entry::item(t(cx, "algebra.title"), ShowAlgebra, false));
        entries.push(Entry::item(t(cx, "queryBuilder.openInBuilder"), OpenQueryBuilder, false));
        entries.extend([
            Entry::Separator,
            Entry::item(t(cx, "editor.contextGoToDefinition"), GoToDefinition, false),
            Entry::item(t(cx, "editor.contextChangeAll"), SelectAllOccurrences, false),
            Entry::item(t(cx, "editor.contextToggleComment"), ToggleComment, !editable),
            Entry::item(t(cx, "editor.contextFormat"), FormatQuery, !editable),
            Entry::Separator,
            // As the keys do, these take the whole line when nothing is selected.
            Entry::item(t(cx, "editor.contextCut"), CutLine, !editable),
            Entry::item(t(cx, "editor.contextCopy"), CopyLine, false),
            Entry::item(t(cx, "editor.contextPaste"), PasteLine, !pastable),
            Entry::Separator,
            Entry::item(t(cx, "editor.contextFind"), Search, false),
            Entry::item(t(cx, "editor.contextFindReplace"), Replace, !editable),
            Entry::item(t(cx, "editor.contextSelectAll"), SelectAll, false),
        ]);
        let focus = state.focus_handle(cx);
        context_menu::open(native, entries, focus, window, cx)
    }
}

impl Render for QueryTab {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let font_size = px(theme::editor_font_size(cx));
        let canvas = self.canvas().cloned();
        let (in_builder, on_canvas) = (self.builder.is_some(), canvas.is_some());
        let floor = editor_floor(cx);
        // Before the editor lays out this frame, so a new text size moves its text once.
        if !on_canvas {
            sync_glyph_strip(&self.editor, window, cx);
        }
        if self.diagnostics_stale {
            self.schedule_diagnostics(window, cx);
        }
        v_flex()
            .size_full()
            .on_action(cx.listener(|this, _: &RunSelection, window, cx| this.run_selection(window, cx)))
            .on_action(cx.listener(|this, _: &RunAll, window, cx| this.run_all(window, cx)))
            .on_action(cx.listener(|this, _: &ExplainQuery, window, cx| this.explain(false, window, cx)))
            .on_action(cx.listener(|this, _: &ExplainAnalyze, window, cx| this.explain(true, window, cx)))
            .on_action(cx.listener(|this, _: &FormatQuery, window, cx| this.format(window, cx)))
            .on_action(cx.listener(|this, _: &TriggerSuggest, window, cx| this.suggest(window, cx)))
            .on_action(cx.listener(|this, _: &ShowAlgebra, window, cx| this.show_algebra(window, cx)))
            // A builder tab's SQL isn't saved.
            .when(!in_builder, |el| {
                el.on_action(cx.listener(|this, _: &SaveQuery, window, cx| this.save(window, cx)))
                    .on_action(cx.listener(|this, _: &SaveQueryAs, window, cx| this.save_as(window, cx)))
                    .on_action(cx.listener(|this, _: &RenameSavedQuery, window, cx| this.rename_saved(window, cx)))
            })
            // Only while they apply, so the command palette offers just these.
            .when(self.can_begin(), |el| {
                el.on_action(cx.listener(|this, _: &BeginTransaction, window, cx| {
                    this.transaction(TxnControl::Begin, false, window, cx)
                }))
            })
            .when(self.txn != TxnState::Idle, |el| {
                el.on_action(cx.listener(|this, _: &CommitTransaction, window, cx| {
                    this.transaction(TxnControl::Commit, false, window, cx)
                }))
                .on_action(cx.listener(|this, _: &RollbackTransaction, window, cx| {
                    this.transaction(TxnControl::Rollback, false, window, cx)
                }))
            })
            .on_drag_move(cx.listener(|this, event: &DragMoveEvent<SplitDrag>, window, cx| {
                let (bounds, y) = (event.bounds, event.event.position.y);
                if bounds.size.height > px(0.) {
                    let share = ((bounds.bottom() - y) / bounds.size.height * 100.).max(RESULTS_SHARE.1);
                    // At the editor's floor counts as maximized, so a double click restores.
                    let rem = window.rem_size();
                    let floor = match this.canvas().is_some() {
                        true => bounds.top() + STRIP.to_pixels(rem) + rem * CANVAS_FLOOR,
                        false => this.editor.read(cx).input_bounds().top() + editor_floor(cx),
                    };
                    let maximized = y <= floor && share > RESULTS_SHARE.1;
                    cx.set_global(ResultsShare(if maximized { RESULTS_SHARE.2 } else { share }));
                    cx.notify();
                }
            }))
            .child(self.toolbar(cx))
            .children(self.disk_bar(cx))
            .child(
                v_flex()
                    .debug_selector(|| "editor-region".into())
                    .flex_1()
                    .min_h(if on_canvas { window.rem_size() * CANVAS_FLOOR } else { floor })
                    .children(canvas.map(|view| {
                        div()
                            .debug_selector(|| "builder-pane".into())
                            .flex_1()
                            .min_h_0()
                            .on_action(
                                cx.listener(|this, _: &Undo, window, cx| {
                                    this.editor_action(Box::new(Undo), window, cx)
                                }),
                            )
                            .on_action(
                                cx.listener(|this, _: &Redo, window, cx| {
                                    this.editor_action(Box::new(Redo), window, cx)
                                }),
                            )
                            .child(view)
                    }))
                    .child(
                        completion::handlers(
                            editor_commands::handlers(div(), &self.editor, Some("-- ")),
                            &self.completion,
                        )
                        .key_context(if self.completion.read(cx).is_open(cx) {
                            COMPLETING_CONTEXT
                        } else {
                            EDITOR_CONTEXT
                        })
                        .debug_selector(|| "query-editor".into())
                        .relative()
                        .map(|el| match on_canvas {
                            true => el.flex_none().h(px(0.)).overflow_hidden(),
                            false => el.flex_1().min_h(floor),
                        })
                        .child(
                            Editor::new(&self.editor)
                                .size_full()
                                .bordered(false)
                                .text_size(font_size)
                                .context_menu(editor_menu(self.editor.clone(), self.can_analyze()))
                                .on_paste({
                                    let editor = self.editor.clone();
                                    move |item, window, cx| {
                                        let Some(text) = copy::aligned_text(item) else { return false };
                                        editor.update(cx, |editor, cx| editor.replace(text, window, cx));
                                        true
                                    }
                                })
                                .scrollbars_on_hover(),
                        )
                        .children((!on_canvas).then(|| self.run_glyphs(cx)))
                        .child(self.completion.clone())
                        .child(self.hover.clone()),
                    ),
            )
            .child(
                div()
                    .id("results-pane")
                    .debug_selector(|| "results-pane".into())
                    .relative()
                    // Shrinks past its share to leave the editor its floor.
                    .flex_shrink_1()
                    .min_h_0()
                    .h(relative(results_share(cx) / 100.))
                    .child(self.results.clone())
                    .child(
                        resize_handle::<SplitDrag, SplitDrag>("results-splitter", Axis::Vertical)
                            .on_drag(SplitDrag, |drag, _, _, cx| {
                                cx.stop_propagation();
                                cx.new(|_| drag.clone())
                            })
                            .on_double_click(cx.listener(|_, _, _, cx| {
                                toggle_results_maximized(cx);
                                cx.notify();
                            })),
                    )
                    .when(!self.idle(cx), |el| el.child(ProgressLine))
                    .test_support(),
            )
    }
}

// `position` is 1-based and counts characters. One past the end maps to the end, for "at end of input" errors.
fn char_offset(text: &str, position: u32) -> Option<usize> {
    let ix = (position as usize).checked_sub(1)?;
    text.char_indices().map(|(i, _)| i).chain(std::iter::once(text.len())).nth(ix)
}

// Word at or just before the offset, else the single character there.
fn word_range(text: &str, offset: usize) -> Range<usize> {
    let word = occurrences::word_at(text, offset);
    if !word.is_empty() {
        return word;
    }
    offset..offset + text[offset..].chars().next().map_or(0, char::len_utf8)
}

impl QueryTab {
    pub(crate) fn results(&self) -> Entity<ResultsPanel> {
        self.results.clone()
    }

    pub(crate) fn completion(&self) -> Entity<Completion<EditorMode>> {
        self.completion.clone()
    }

    pub(crate) fn hover(&self) -> Entity<HoverCard> {
        self.hover.clone()
    }
}

impl QueryTab {
    pub(crate) fn is_running(&self) -> bool {
        self.running.is_some()
    }

    // The run is over and its rows show.
    pub(crate) fn idle(&self, cx: &App) -> bool {
        self.running.is_none() && !self.results.read(cx).awaits_keys()
    }
}

#[cfg(any(test, feature = "snapshot"))]
impl QueryTab {
    pub(crate) fn in_transaction(&self) -> bool {
        self.txn != TxnState::Idle
    }

    pub(crate) fn editor(&self) -> Entity<EditorState> {
        self.editor.clone()
    }

    // The editor's set_value sends no Change, so the text's caches are brought up here.
    #[cfg(test)]
    pub(crate) fn set_value(&mut self, sql: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.update(cx, |state, cx| state.set_value(sql.to_string(), window, cx));
        self.text_changed(cx);
    }
}

#[cfg(test)]
impl QueryTab {
    pub(crate) fn occurrence_marks(&self, cx: &App) -> Vec<Range<usize>> {
        self._occurrences.read(cx).ranges(cx)
    }

    #[cfg(feature = "e2e")]
    pub(crate) fn error_squiggle(&self, cx: &App) -> Option<String> {
        let (range, _) = self.query_error.as_ref()?;
        Some(self.editor.read(cx).value()[range.clone()].to_string())
    }
}

#[cfg(test)]
mod tests;
