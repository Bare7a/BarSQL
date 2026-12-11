use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::Poll;

use barsql_app::{BarApp, EditorTab, RunEvent, TableEdits, TableViewRef};
use barsql_core::schema::primary_keys;
use barsql_core::{ColumnInfo, ConnectionConfig, QueryError, RowDelete, RowUpdate, TableDataRequest};
use futures_util::future::BoxFuture;
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::base::input::Enter;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{EditorMode, EditorState, InputEvent};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme, Disableable, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::cell_viewer;
use crate::completion::{self, Completion};
use crate::dialogs;
use crate::filter_syntax;
use crate::form::{self, ToolButton};
use crate::grid::{self, Choices, Grid, GridEvent, RowRef, TableOverlay};
use crate::i18n::{I18n, count, t, t_count, t_with};
use crate::results::ShownError;
use crate::schema;
use crate::spinner::ProgressLine;
use crate::sql_language::FilterCompletion;
use crate::state;
use crate::table_edits::{Keys, Outcome, OwnedCell, Staging, changes_row, foreign_key_filter, key_row};
use crate::toast;
use crate::tokens::{ICON_SM, STRIP, TEXT_SM};

// Next page loads on scroll.
const PAGE_SIZE: usize = 100;

// The rows the applied filter lets through, once asked for. A replacing load forgets it.
enum Total {
    Unknown,
    // Held so the count keeps going. Dropping it, as a new filter does, drops the answer and stops the server's count.
    Counting { _task: Task<()>, _job: CountJob },
    Known(i64),
}

struct CountJob {
    bar: BarApp,
    key: String,
    stopped: Arc<AtomicBool>,
}

impl Drop for CountJob {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.bar.cancel_query(&self.key);
    }
}

impl CountJob {
    // A drop before the job registers on the runtime finds nothing to cancel, so the count checks `stopped` itself.
    fn count(&self, id: String, schema: String, table: String, filter: String) -> BoxFuture<'static, CountResult> {
        let (bar, key, stopped) = (self.bar.clone(), self.key.clone(), self.stopped.clone());
        Box::pin(async move {
            if stopped.load(Ordering::SeqCst) {
                return Err(QueryError::cancelled());
            }
            let mut count = bar.count_matching_as(&key, &id, &schema, &table, &filter);
            if let Poll::Ready(counted) = std::future::poll_fn(|cx| Poll::Ready(count.as_mut().poll(cx))).await {
                return counted;
            }
            if stopped.load(Ordering::SeqCst) {
                bar.cancel_query(&key);
            }
            count.await
        })
    }
}

type CountResult = Result<i64, QueryError>;

pub enum TableTabEvent {
    // Filter, sort or hidden columns changed, so the session needs saving.
    Edited,
    FocusedRowChanged,
    // Foreign-key jump to the referenced table, filtered to the row.
    OpenTable { schema: String, table: String, filter: String },
    OpenStructure,
}

pub struct TableTab {
    pub id: String,
    pub title: SharedString,
    pub connection: ConnectionConfig,
    pub schema: String,
    pub table: String,
    filter: Entity<EditorState>,
    completion: Entity<Completion<EditorMode>>,
    applied_filter: String,
    order_by: Option<String>,
    order_desc: bool,
    hidden: Vec<String>,
    grid: Entity<Grid>,
    primary_keys: Vec<String>,
    keys: Keys,
    staging: Staging,
    // The connection's as the staged rows loaded, which an apply must still match.
    fingerprint: String,
    has_more: bool,
    page_rows: usize,
    total: Total,
    replace: bool,
    loaded: bool,
    shown: bool,
    loading: Option<Task<()>>,
    applying: bool,
    // Restored hidden: nothing is fetched until first shown.
    deferred: bool,
    error: Option<ShownError>,
    // Column name -> the schema, table and column its key points at.
    foreign: HashMap<String, (String, String, String)>,
    // By column name, as `foreign` is.
    choices: HashMap<String, Choices>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<TableTabEvent> for TableTab {}

impl TableTab {
    pub fn new(tab: EditorTab, connection: ConnectionConfig, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut this = Self::new_deferred(tab, connection, window, cx);
        this.first_shown(cx);
        this
    }

    pub(crate) fn new_deferred(
        tab: EditorTab,
        connection: ConnectionConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let view = tab.table_view.unwrap_or_default();
        // A one-line SQL editor, since only code editors color their text.
        let filter = cx.new(|cx| {
            let mut state = EditorState::new(window, cx)
                .language("sql")
                .line_number(false)
                .folding(false)
                .soft_wrap(false)
                .searchable(false)
                .scroll_beyond_last_line(Some(0))
                .placeholder(t(cx, "tableView.filterPlaceholder"))
                .default_value(view.filter.clone());
            state.set_highlighter_factory(filter_syntax::factory(connection.driver.clone()), cx);
            state.set_scrollbar_renderer(Some(Rc::new(|_, _, _| div().into_any_element())));
            state
        });
        let completion = cx.new(|cx| Completion::new(filter.clone(), None, window, cx).sized(TEXT_SM, rems(1.385)));
        let dialect = connection.driver.dialect();
        let grid = cx.new(|cx| {
            let mut grid = Grid::new(Arc::from(Vec::new()), cx);
            grid.set_dialect(dialect);
            grid
        });
        let subscriptions = vec![
            cx.subscribe_in(&filter, window, |this, filter, event: &InputEvent, window, cx| match event {
                // A paste joins its lines itself. This catches the rest, like a duplicated line.
                InputEvent::Change if filter.read(cx).value().contains(['\n', '\r']) => {
                    let joined = form::one_line(&filter.read(cx).value());
                    filter.update(cx, |state, cx| state.set_value(joined, window, cx));
                }
                // Emptying the filter shows every row again, like the schema search does.
                InputEvent::Change if filter.read(cx).value().is_empty() && !this.applied_filter.is_empty() => {
                    this.apply_filter(cx)
                }
                _ => {}
            }),
            cx.subscribe_in(&grid, window, Self::grid_event),
            cx.observe(&grid, |_, _, cx| cx.notify()),
            cx.observe_global_in::<I18n>(window, |this, window, cx| {
                let placeholder = t(cx, "tableView.filterPlaceholder");
                this.filter.update(cx, |filter, cx| filter.set_placeholder(placeholder, window, cx));
            }),
        ];
        Self {
            id: tab.id,
            title: tab.title.into(),
            connection,
            schema: view.schema,
            table: view.table,
            filter,
            completion,
            applied_filter: view.filter,
            order_by: Some(view.order_by).filter(|column| !column.is_empty()),
            order_desc: view.order_dir.eq_ignore_ascii_case("desc"),
            hidden: view.hidden_columns,
            grid,
            primary_keys: Vec::new(),
            keys: Keys::new(&Default::default(), &[]),
            staging: Staging::default(),
            fingerprint: String::new(),
            has_more: false,
            page_rows: 0,
            total: Total::Unknown,
            replace: true,
            loaded: false,
            shown: false,
            loading: None,
            applying: false,
            deferred: true,
            error: None,
            foreign: HashMap::new(),
            choices: HashMap::new(),
            _subscriptions: subscriptions,
        }
    }

    pub(crate) fn first_shown(&mut self, cx: &mut Context<Self>) {
        if std::mem::take(&mut self.deferred) {
            // Like a query tab, so the sidebar tree fills when the app starts on a table view.
            schema::ensure_loaded(&self.connection.id, self.connection.driver.clone(), cx);
            self.fetch(0, true, cx);
        }
    }

    pub(crate) fn completion(&self) -> Entity<Completion<EditorMode>> {
        self.completion.clone()
    }

    #[cfg(test)]
    pub fn is_loaded(&self) -> bool {
        self.loaded && self.loading.is_none()
    }

    pub(crate) fn grid(&self) -> Entity<Grid> {
        self.grid.clone()
    }

    #[cfg(any(test, feature = "snapshot"))]
    pub(crate) fn idle(&self) -> bool {
        self.loaded && self.loading.is_none() && !self.applying
    }

    pub(crate) fn has_pending(&self) -> bool {
        self.staging.has_pending()
    }

    // (edits, deletes) as the footer pills count them.
    #[cfg(any(test, feature = "snapshot"))]
    pub(crate) fn pending(&self) -> (usize, usize) {
        (self.staging.edit_count(), self.staging.delete_count())
    }

    #[cfg(any(test, feature = "snapshot"))]
    pub(crate) fn applied_filter(&self) -> &str {
        &self.applied_filter
    }

    #[cfg(test)]
    pub(crate) fn filter_text(&self, cx: &App) -> String {
        self.filter.read(cx).value().to_string()
    }

    // README screenshots. Leaves the tab as Reset plus a cleared filter would.
    #[cfg(feature = "snapshot")]
    pub(crate) fn start_over(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.filter.update(cx, |filter, cx| filter.set_value("", window, cx));
        self.applied_filter.clear();
        self.reset(cx);
    }

    pub fn stored(&self, cx: &App) -> EditorTab {
        let hidden = if self.loaded { self.grid.read(cx).hidden_names() } else { self.hidden.clone() };
        EditorTab {
            id: self.id.clone(),
            connection_id: self.connection.id.clone(),
            title: self.title.to_string(),
            color: self.connection.color.clone(),
            table_view: Some(TableViewRef {
                schema: self.schema.clone(),
                table: self.table.clone(),
                filter: self.applied_filter.clone(),
                order_by: self.order_by.clone().unwrap_or_default(),
                order_dir: if self.order_by.is_some() { self.dir().into() } else { String::new() },
                hidden_columns: hidden,
            }),
            ..Default::default()
        }
    }

    fn dir(&self) -> &'static str {
        if self.order_desc { "DESC" } else { "ASC" }
    }

    pub fn focus(&self, window: &mut Window, cx: &mut App) {
        let focus = self.grid.read(cx).focus_handle(cx);
        window.focus(&focus, cx);
    }

    pub fn focused_row(&self, cx: &App) -> Option<RowRef> {
        self.grid.read(cx).focused_row()
    }

    // A page on its way, for the status bar.
    pub fn is_loading(&self) -> bool {
        self.loading.is_some()
    }

    // "37 rows" once the whole table is loaded, "100 rows loaded" while more pages wait, and "100 of 3,000 rows" once
    // counted, for the grid's toolbar.
    fn rows_label(&self, cx: &App) -> SharedString {
        let loaded = self.grid.read(cx).set().rows();
        let rows = count(cx, loaded);
        match (&self.total, self.has_more) {
            (Total::Known(total), true) => {
                let vars = [("loaded", rows.as_str()), ("total", &count(cx, (*total).max(0) as usize))];
                t_count(cx, "tableView.rowsOf", *total, &vars)
            }
            (_, true) => t_count(cx, "tableView.rowCount", loaded as i64, &[("rows", &rows)]),
            (_, false) => t_count(cx, "tableView.rowsAll", loaded as i64, &[("rows", &rows)]),
        }
    }

    // Counts what the filter lets through, on a session of its own as the tree's Count rows does.
    pub(crate) fn count_total(&mut self, cx: &mut Context<Self>) {
        if matches!(self.total, Total::Counting { .. }) {
            return;
        }
        let bar = state::bar(cx);
        let (id, schema, table) = (self.connection.id.clone(), self.schema.clone(), self.table.clone());
        let filter = self.applied_filter.trim().to_string();
        let job = CountJob { bar, key: format!("{}:count", self.id), stopped: Arc::default() };
        let counted = state::spawn(cx, job.count(id, schema, table, filter));
        let task = cx.spawn(async move |this, cx| {
            let counted = counted.await;
            let _ = this.update(cx, |this, cx| {
                this.total = match counted {
                    Some(Ok(total)) => Total::Known(total),
                    Some(Err(error)) if !error.cancelled => {
                        toast::error_in(t(cx, "errors.countFailed"), error.message, cx);
                        Total::Unknown
                    }
                    _ => Total::Unknown,
                };
                cx.notify();
            });
        });
        self.total = Total::Counting { _task: task, _job: job };
        cx.notify();
    }

    // Called when the schema tree renames the table or changes its columns or rows. Staged edits no longer
    // fit, so start over.
    pub fn table_changed(&mut self, renamed: Option<String>, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(table) = renamed {
            if self.title.as_ref() == self.table {
                self.title = table.clone().into();
            }
            self.table = table;
            cx.emit(TableTabEvent::Edited);
        }
        self.reset(cx);
    }

    // Takes edits like name, colour or asking before changes. A changed driver is ignored, as in a query tab. A
    // change to how it connects, read-only included, drops staged edits and reloads, since the rows may be elsewhere.
    pub fn set_connection(&mut self, connection: ConnectionConfig, cx: &mut Context<Self>) {
        if connection.driver != self.connection.driver {
            return;
        }
        let moved = connection.fingerprint() != self.connection.fingerprint();
        self.connection = connection;
        if moved {
            self.staging.clear();
            self.fetch(0, true, cx);
        }
        self.sync_overlay(cx);
    }

    // A foreign-key jump into an open tab refilters it.
    pub fn show_filter(&mut self, filter: String, window: &mut Window, cx: &mut Context<Self>) {
        self.filter.update(cx, |state, cx| state.set_value(filter.clone(), window, cx));
        self.applied_filter = filter;
        self.fetch(0, true, cx);
        cx.emit(TableTabEvent::Edited);
    }

    fn editable(&self) -> bool {
        !self.connection.read_only && !self.primary_keys.is_empty()
    }

    // Nothing stages while an apply is out, since its success clears what was staged.
    fn stageable(&self) -> bool {
        self.editable() && !self.applying
    }

    fn rekey(&mut self, cx: &App) {
        self.keys = Keys::new(self.grid.read(cx).set(), &self.primary_keys);
    }

    // The catalog's word on each column, which comes with every page: its primary key, where its foreign key leads,
    // and the values it takes from a list.
    fn take_catalog(&mut self, catalog: &[ColumnInfo]) {
        self.primary_keys = primary_keys(catalog);
        self.foreign = catalog
            .iter()
            .filter(|c| c.is_foreign && !c.foreign_table.is_empty())
            .map(|c| {
                let schema = c.foreign_schema_in(&self.schema).to_string();
                (c.name.clone(), (schema, c.foreign_table.clone(), c.foreign_column.clone()))
            })
            .collect();
        self.choices = catalog
            .iter()
            .filter(|c| !c.enum_values.is_empty())
            .map(|c| {
                (c.name.clone(), Choices { values: c.enum_values.clone().into(), nullable: c.is_nullable, open: false })
            })
            .collect();
    }

    fn request(&self, offset: usize) -> TableDataRequest {
        TableDataRequest {
            schema: self.schema.clone(),
            table: self.table.clone(),
            offset: offset as i64,
            limit: PAGE_SIZE as i64,
            order_by: self.order_by.clone().unwrap_or_default(),
            order_dir: if self.order_by.is_some() { self.dir().into() } else { String::new() },
            filter: self.applied_filter.trim().to_string(),
        }
    }

    // A replacing load empties the grid only once the new rows start to arrive.
    fn fetch(&mut self, offset: usize, replace: bool, cx: &mut Context<Self>) {
        // Its first load reads the filter and sort as they are by then.
        if self.deferred {
            return;
        }
        self.error = None;
        self.replace = replace;
        // A new filter, a refresh or applied edits may change how many rows there are.
        if replace {
            self.total = Total::Unknown;
        }
        self.page_rows = 0;
        self.grid.update(cx, |grid, _| grid.set_loading(true));
        let bar = state::bar(cx);
        if !self.staging.has_pending() {
            self.fingerprint = bar.connection_fingerprint(&self.connection.id).unwrap_or_default();
        }
        let (connection, tab, request) = (self.connection.id.clone(), self.id.clone(), self.request(offset));
        let start = state::spawn(cx, async move { bar.query_table_stream(&connection, &tab, request).await });
        self.loading = Some(cx.spawn(async move |this, cx| {
            match start.await {
                Some(Ok(handle)) => {
                    while let Ok(event) = handle.events.recv().await {
                        let done = matches!(event, RunEvent::Done { .. });
                        if this.update(cx, |this, cx| this.apply_event(event, cx)).is_err() || done {
                            break;
                        }
                    }
                }
                Some(Err(error)) => {
                    this.update(cx, |this, cx| this.error = Some(ShownError::new(error, cx))).ok();
                }
                None => {}
            }
            this.update(cx, |this, cx| this.finish_fetch(cx)).ok();
        }));
        cx.notify();
    }

    fn apply_event(&mut self, event: RunEvent, cx: &mut Context<Self>) {
        match event {
            RunEvent::Meta { columns, catalog, .. } => {
                let completion = FilterCompletion {
                    columns: columns.iter().map(|c| (c.name.clone(), c.type_name.clone())).collect(),
                    driver: self.connection.driver.clone(),
                };
                self.completion.update(cx, |this, _| this.set_provider(Rc::new(completion)));
                if self.replace {
                    self.grid.update(cx, |grid, cx| grid.reset(columns, cx));
                    if !self.loaded {
                        let hidden = std::mem::take(&mut self.hidden);
                        self.grid.update(cx, |grid, cx| grid.set_hidden_names(&hidden, cx));
                    }
                }
                self.loaded = true;
                self.take_catalog(&catalog);
                self.rekey(cx);
                self.sync_overlay(cx);
            }
            // Keys follow the rows the grid shows, so an edit made while a page loads stages under its own row.
            RunEvent::Rows { chunk, .. } => {
                self.page_rows += chunk.rows();
                self.shown |= chunk.rows() > 0;
                self.grid.update(cx, |grid, cx| grid.push(chunk, cx));
                self.rekey(cx);
                self.sync_overlay(cx);
            }
            RunEvent::Result(result) => {
                if let Some(error) = result.error {
                    self.error = Some(ShownError::new(error, cx));
                }
            }
            // Pages are the app's own SQL, which says nothing worth showing.
            RunEvent::Messages { .. } => {}
            RunEvent::Done { error: Some(error), .. } => self.error = Some(ShownError::new(error, cx)),
            RunEvent::Done { .. } => {}
        }
        cx.notify();
    }

    fn finish_fetch(&mut self, cx: &mut Context<Self>) {
        self.loading = None;
        self.shown |= self.loaded;
        self.applying = false;
        self.has_more = self.page_rows >= PAGE_SIZE;
        self.rekey(cx);
        self.grid.update(cx, |grid, cx| {
            grid.set_table_name(Some(self.table.clone()));
            grid.set_loading(false);
            cx.notify();
        });
        self.sync_overlay(cx);
        // A tab opened while the server was down gets its schema once a fetch gets through.
        if self.error.is_none() {
            schema::ensure_loaded(&self.connection.id, self.connection.driver.clone(), cx);
        }
    }

    // Maps the PK-keyed staging onto result rows for the grid.
    fn sync_overlay(&mut self, cx: &mut Context<Self>) {
        let grid = self.grid.read(cx);
        let set = grid.set();
        let column_ix = |name: &str| set.columns.iter().position(|c| c.name == name);
        let mut staged = HashMap::new();
        for (key, edits) in &self.staging.pending.edits {
            let Some(row) = self.keys.row_of(key) else { continue };
            for (column, value) in edits {
                if let Some(ix) = column_ix(column) {
                    staged.insert((row, ix), value.clone());
                }
            }
        }
        let deleted = self.staging.pending.deletes.iter().filter_map(|key| self.keys.row_of(key)).collect();
        let sorted = self.order_by.clone().or_else(|| self.primary_keys.first().cloned());
        let sort = sorted.and_then(|name| column_ix(&name)).or((!set.columns.is_empty()).then_some(0));
        let foreign = self
            .foreign
            .iter()
            .filter_map(|(column, (_, table, _))| Some((column_ix(column)?, table.clone())))
            .collect();
        let primary = self.primary_keys.iter().filter_map(|name| column_ix(name)).collect();
        let choices =
            self.choices.iter().filter_map(|(column, choices)| Some((column_ix(column)?, choices.clone()))).collect();
        let overlay = TableOverlay {
            staged: Arc::new(staged),
            deleted,
            sort: sort.map(|column| (column, self.order_desc)),
            foreign,
            primary,
            choices,
            editable: self.stageable(),
            ..Default::default()
        };
        self.grid.update(cx, |grid, cx| grid.set_overlay(overlay, cx));
        cx.notify();
    }

    // Staged edits are keyed by primary key, so they outlast a new filter or sort as they do a refresh.
    fn apply_filter(&mut self, cx: &mut Context<Self>) {
        self.applied_filter = self.filter.read(cx).value().to_string();
        self.fetch(0, true, cx);
        cx.emit(TableTabEvent::Edited);
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        if self.loading.is_none() && !self.applying {
            self.fetch(0, true, cx);
        }
    }

    // Rows changed outside the tab, as by an import. Unlike Refresh it restarts a load under way, which may predate them.
    pub fn rows_changed(&mut self, cx: &mut Context<Self>) {
        if !self.applying {
            self.fetch(0, true, cx);
        }
    }

    fn reset(&mut self, cx: &mut Context<Self>) {
        self.staging.clear();
        self.fetch(0, true, cx);
    }

    fn load_more(&mut self, cx: &mut Context<Self>) {
        if self.loading.is_some() || !self.has_more {
            return;
        }
        let offset = self.grid.read(cx).set().rows();
        self.fetch(offset, false, cx);
    }

    // From the header menu. `None` goes back to the primary key's order.
    fn sort_to(&mut self, sort: Option<(usize, bool)>, cx: &mut Context<Self>) {
        let order_by = match sort {
            Some((column, _)) => match self.grid.read(cx).set().columns.get(column) {
                Some(meta) => Some(meta.name.clone()),
                None => return,
            },
            None => None,
        };
        self.order_by = order_by;
        self.order_desc = sort.is_some_and(|(_, desc)| desc);
        self.fetch(0, true, cx);
        cx.emit(TableTabEvent::Edited);
    }

    // Narrows the current filter to rows holding the cell's loaded value.
    fn filter_by(&mut self, row: usize, column: usize, window: &mut Window, cx: &mut Context<Self>) {
        let set = self.grid.read(cx).set();
        let Some(name) = set.columns.get(column).map(|c| c.name.clone()) else { return };
        let condition = foreign_key_filter(&name, set.cell(row, column), &self.connection.driver);
        let current = self.applied_filter.trim();
        let filter = if current.is_empty() {
            condition
        } else if has_or(current) {
            format!("({current}) AND {condition}")
        } else {
            format!("{current} AND {condition}")
        };
        self.show_filter(filter, window, cx);
    }

    // Same column flips direction. A new column starts ascending.
    pub(crate) fn sort_by(&mut self, column: usize, _: &mut Window, cx: &mut Context<Self>) {
        let Some(name) = self.grid.read(cx).set().columns.get(column).map(|c| c.name.clone()) else { return };
        let current = self.order_by.clone().or_else(|| self.primary_keys.first().cloned());
        self.order_desc = current.as_deref() == Some(name.as_str()) && !self.order_desc;
        self.order_by = Some(name);
        self.fetch(0, true, cx);
        cx.emit(TableTabEvent::Edited);
    }

    fn staged(&mut self, outcome: Outcome, cx: &mut Context<Self>) {
        if outcome == Outcome::Ambiguous {
            toast::error(t(cx, "tableView.ambiguousRow"), cx);
        }
        self.sync_overlay(cx);
    }

    fn grid_event(&mut self, grid: &Entity<Grid>, event: &GridEvent, window: &mut Window, cx: &mut Context<Self>) {
        let editable = self.stageable();
        match event {
            GridEvent::EditCell { row, column, value } if editable => {
                let outcome = self.staging.edit_cell(grid.read(cx).set(), &self.keys, *row, *column, value.clone());
                self.staged(outcome, cx);
            }
            GridEvent::PasteCells(cells) if editable => {
                let outcome = self.staging.paste(grid.read(cx).set(), &self.keys, cells);
                self.staged(outcome, cx);
            }
            GridEvent::ToggleDelete(row) if editable => {
                let outcome = self.staging.toggle_delete(&self.keys, *row);
                self.staged(outcome, cx);
            }
            GridEvent::DeleteRows(rows) if editable => {
                let outcome = self.staging.toggle_deletes(&self.keys, rows);
                self.staged(outcome, cx);
            }
            GridEvent::SortTo(sort) => self.sort_to(*sort, cx),
            GridEvent::FilterBy { row, column } => self.filter_by(*row, *column, window, cx),
            GridEvent::Undo if editable => {
                if self.staging.undo() {
                    self.sync_overlay(cx);
                }
            }
            GridEvent::Redo if editable => {
                if self.staging.redo() {
                    self.sync_overlay(cx);
                }
            }
            GridEvent::Apply => self.apply(window, cx),
            GridEvent::Refresh => self.refresh(cx),
            GridEvent::LoadMore => self.load_more(cx),
            GridEvent::SortRequested(column) => self.sort_by(*column, window, cx),
            GridEvent::OpenForeignKey { row, column } => self.open_foreign_key(*row, *column, window, cx),
            GridEvent::ViewCell { row, column } => {
                let state = grid.read(cx);
                let meta = &state.set().columns[*column];
                let (name, type_name) = (meta.name.clone(), meta.type_name.clone());
                let value = state.shown(*row, *column).display().map(str::to_string);
                cell_viewer::open(name, type_name, value, window, cx);
            }
            GridEvent::EditInViewer { row, column } if editable => {
                let state = grid.read(cx);
                let meta = &state.set().columns[*column];
                let (name, type_name) = (meta.name.clone(), meta.type_name.clone());
                let value = state.shown(*row, *column).display().map(str::to_string);
                let on_save = viewer_save(grid, *row, *column, cx);
                cell_viewer::open_editor(name, type_name, value, on_save, window, cx);
            }
            GridEvent::Export => {
                let mut source = grid.read(cx).export_source();
                source.more_rows = self.has_more;
                source.name = Some(self.title.to_string());
                crate::export_dialog::open(source, window, cx);
            }
            GridEvent::FocusedRowChanged => cx.emit(TableTabEvent::FocusedRowChanged),
            GridEvent::HiddenChanged => cx.emit(TableTabEvent::Edited),
            _ => {}
        }
    }

    fn open_foreign_key(&mut self, row: usize, column: usize, window: &mut Window, cx: &mut Context<Self>) {
        let state = self.grid.read(cx);
        let Some(name) = state.set().columns.get(column).map(|c| c.name.clone()) else { return };
        let Some((schema, table, target)) = self.foreign.get(&name).cloned() else { return };
        let value = OwnedCell::new(state.shown(row, column));
        let filter = referenced_row(&self.connection, &schema, &table, &target, value, cx);
        cx.spawn_in(window, async move |this, cx| {
            let filter = filter.await;
            this.update(cx, |_, cx| match filter {
                Some(filter) => cx.emit(TableTabEvent::OpenTable { schema, table, filter }),
                None => toast::error(t(cx, "tableView.foreignKeyUnresolved"), cx),
            })
            .ok();
        })
        .detach();
    }

    // A connection that asks before changes gets a confirmation first.
    fn apply(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.editable() || !self.staging.has_pending() || self.applying || self.loading.is_some() {
            return;
        }
        if !self.connection.confirm_changes {
            return self.apply_now(window, cx);
        }
        let rows = self.staging.edit_count() + self.staging.delete_count();
        let confirm = dialogs::Confirm::save_rows(&self.connection, rows, cx);
        let tab = cx.entity().downgrade();
        dialogs::confirm(confirm, window, cx, move |window, cx| {
            let _ = tab.update(cx, |tab, cx| tab.apply_now(window, cx));
        });
    }

    // Deletes and edits of rows not deleted, in one transaction: a failure lands none of them and leaves them staged.
    fn apply_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.editable() || !self.staging.has_pending() || self.applying || self.loading.is_some() {
            return;
        }
        self.applying = true;
        let pending = self.staging.pending.clone();
        let (schema, table) = (self.schema.clone(), self.table.clone());
        let updates: Vec<RowUpdate> = pending
            .edits
            .iter()
            .filter(|(key, _)| !pending.deletes.contains(*key))
            .map(|(key, changes)| RowUpdate {
                schema: schema.clone(),
                table: table.clone(),
                primary_key: key_row(key),
                changes: changes_row(changes),
            })
            .collect();
        let primary_keys = pending.deletes.iter().map(|key| key_row(key)).collect();
        let delete = RowDelete { schema, table, primary_keys };
        let edits = TableEdits { delete, updates, fingerprint: self.fingerprint.clone() };
        let bar = state::bar(cx);
        let connection = self.connection.id.clone();
        let work = state::spawn(cx, async move { bar.apply_table_edits(&connection, &edits).await });
        cx.spawn_in(window, async move |this, cx| {
            let result = work.await;
            this.update_in(cx, |this, window, cx| {
                this.applying = false;
                match result {
                    Some(Ok(applied)) => {
                        this.staging.clear();
                        if applied.not_found > 0 {
                            toast::info(t_count(cx, "tableView.deletesNotFound", applied.not_found, &[]), cx);
                        }
                        let filter = this.applied_filter.clone();
                        this.filter.update(cx, |state, cx| state.set_value(filter, window, cx));
                        this.fetch(0, true, cx);
                        this.applying = true;
                    }
                    Some(Err(error)) => dialogs::alert(t(cx, "errors.generic"), error.message.into(), window, cx),
                    None => {}
                }
                this.sync_overlay(cx);
            })
            .ok();
        })
        .detach();
        self.sync_overlay(cx);
    }

    fn delete_focused(&mut self, cx: &mut Context<Self>) {
        if !self.stageable() {
            return;
        }
        if let Some(row) = self.grid.read(cx).focused_row().map(|row| row.row) {
            let outcome = self.staging.toggle_delete(&self.keys, row);
            self.staged(outcome, cx);
        }
    }

    fn filter_bar(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        h_flex()
            .h(STRIP)
            .flex_none()
            .px(rems(0.769))
            .gap(rems(0.615))
            .border_b_1()
            .border_color(theme.border)
            .child(
                completion::handlers(div().id("table-filter"), &self.completion)
                    .when(self.completion.read(cx).is_open(cx), |el| el.key_context(completion::OPEN_CONTEXT))
                    .flex_1()
                    .min_w_0()
                    .debug_selector(|| "table-filter".into())
                    // Any Enter applies the filter here. Left to the editor, the key would also type a newline.
                    .capture_action(cx.listener(|this, _: &Enter, _, cx| {
                        cx.stop_propagation();
                        this.apply_filter(cx);
                    }))
                    .child(
                        form::filter_editor(&self.filter, Icon::new(Lucide::Funnel), window, cx)
                            .when(!self.filter.read(cx).value().is_empty(), |frame| {
                                frame.child(self.clear_filter_button(cx))
                            }),
                    )
                    .child(self.completion.clone()),
            )
            .child(
                form::filter_button("table-apply-filter", Icon::new(IconName::Search))
                    .debug_selector(|| "table-apply-filter".into())
                    .tooltip(t(cx, "tableView.applyFilter"))
                    .disabled(self.loading.is_some())
                    .on_click(cx.listener(|this, _, _, cx| this.apply_filter(cx))),
            )
    }

    // As GPUI Kit's input draws its clear button.
    fn clear_filter_button(&self, cx: &mut Context<Self>) -> Button {
        Button::new("table-filter-clear")
            .debug_selector(|| "table-filter-clear".into())
            .icon(Icon::new(IconName::Close))
            .accessibility_label(t(cx, "tableView.clearFilter"))
            .text()
            .xsmall()
            .tab_stop(false)
            .on_click(cx.listener(|this, _, window, cx| {
                this.filter.update(cx, |state, cx| {
                    state.clean(window, cx);
                    state.focus_handle(cx).focus(window, cx);
                })
            }))
    }

    fn footer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let busy = self.loading.is_some() || self.applying;
        let pending = self.staging.has_pending();
        let (edits, deletes) = (self.staging.edit_count(), self.staging.delete_count());
        let pill = |text: SharedString, color: Hsla| form::badge(text, color);
        let read_only = self.connection.read_only;
        h_flex()
            .flex_none()
            .justify_between()
            // Its buttons line up with the filter bar's field and button at the top.
            .px(rems(0.769))
            .py(rems(0.615))
            .gap(rems(0.923))
            .border_t_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .gap(rems(0.462))
                    .child(
                        Button::new("table-reset")
                            .debug_selector(|| "table-reset".into())
                            .tool_label(t(cx, "structure.revert"))
                            .disabled(!pending || busy)
                            .on_click(cx.listener(|this, _, _, cx| this.reset(cx))),
                    )
                    .child(
                        Button::new("table-apply")
                            .debug_selector(|| "table-apply".into())
                            .primary()
                            .tool_label(t(cx, "tableView.apply"))
                            .disabled(!pending || read_only || busy)
                            .on_click(cx.listener(|this, _, window, cx| this.apply(window, cx))),
                    )
                    .when(edits > 0, |el| {
                        el.child(pill(
                            t_with(cx, "tableView.pendingUpdates", &[("count", &edits.to_string())]),
                            theme.warning,
                        ))
                    })
                    .when(deletes > 0, |el| {
                        el.child(pill(
                            t_with(cx, "tableView.pendingDeletes", &[("count", &deletes.to_string())]),
                            theme.danger,
                        ))
                    }),
            )
            .child(
                h_flex()
                    .gap(rems(0.462))
                    .when(!schema::is_view(&self.connection.id, &self.schema, &self.table, cx), |el| {
                        el.child(
                            Button::new("table-structure")
                                .debug_selector(|| "table-structure".into())
                                .tool_icon(Icon::new(Lucide::Columns3), ICON_SM)
                                .tooltip(t(cx, "tableView.structure"))
                                .on_click(cx.listener(|_, _, _, cx| cx.emit(TableTabEvent::OpenStructure))),
                        )
                    })
                    .child(
                        Button::new("table-refresh")
                            .debug_selector(|| "table-refresh".into())
                            .tool_icon(Icon::new(Lucide::RefreshCw), ICON_SM)
                            .tooltip(t(cx, "tableView.refresh"))
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
                    )
                    .when(!read_only, |el| {
                        el.child(
                            Button::new("table-add-row")
                                .debug_selector(|| "table-add-row".into())
                                .tool_icon(Icon::new(IconName::Plus), ICON_SM)
                                .tooltip(t(cx, "tableView.addRow"))
                                .disabled(busy || !self.loaded)
                                .on_click(cx.listener(|this, _, window, cx| this.add_row(window, cx))),
                        )
                        .child(
                            Button::new("table-delete-row")
                                .debug_selector(|| "table-delete-row".into())
                                .tool_icon(Icon::new(IconName::Minus), ICON_SM)
                                .tooltip(t(cx, "tableView.deleteRow"))
                                .disabled(busy || self.primary_keys.is_empty())
                                .on_click(cx.listener(|this, _, _, cx| this.delete_focused(cx))),
                        )
                    }),
            )
    }

    fn add_row(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let this = cx.entity().downgrade();
        crate::insert_row::open(
            self.connection.clone(),
            self.schema.clone(),
            self.table.clone(),
            window,
            cx,
            move |_, cx| {
                this.update(cx, |this, cx| this.fetch(0, true, cx)).ok();
            },
        );
    }

    fn body(&self, cx: &mut Context<Self>) -> AnyElement {
        if let Some(error) = &self.error {
            return error.card(None, None, cx).into_any_element();
        }
        // The first page shows once its rows are in, as a query's results do.
        if !self.shown && self.loading.is_some() {
            return div().size_full().relative().child(ProgressLine).into_any_element();
        }
        if !self.shown {
            return div()
                .size_full()
                .flex()
                .child(form::empty_state(None, t(cx, "results.noResults"), cx).m_auto())
                .into_any_element();
        }
        let mut meta = self.rows_label(cx).to_string();
        if matches!(self.total, Total::Counting { .. }) {
            meta = format!("{meta} · {}", t(cx, "tableView.counting"));
        }
        if self.loading.is_some() || self.applying {
            meta = format!("{meta} · {}", t(cx, "tableView.loading"));
        }
        // Count reads as the rest of the line it completes, "100 rows loaded · Count all", a link like the About box's.
        let count_link = (self.has_more && matches!(self.total, Total::Unknown)).then(|| {
            let tip = t(cx, "tableView.countRowsTooltip");
            h_flex()
                .ml(rems(0.308))
                .gap(rems(0.308))
                .child("·")
                .child(
                    div()
                        .id("count-rows")
                        .debug_selector(|| "count-rows".into())
                        .text_color(cx.theme().primary)
                        .cursor_pointer()
                        .hover(|style| style.underline())
                        .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                        .on_click(cx.listener(|this, _, _, cx| this.count_total(cx)))
                        .child(t(cx, "tableView.countRows")),
                )
                .into_any_element()
        });
        v_flex()
            .size_full()
            .child(grid::toolbar(&self.grid, meta.into(), count_link, None, true, grid::CountAlign::UnderFilter, cx))
            .child(div().flex_1().min_h_0().child(self.grid.clone()))
            .into_any_element()
    }
}

impl Render for TableTab {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Panel colour behind the filter, the grid toolbar and the footer.
        v_flex()
            .size_full()
            .bg(cx.theme().sidebar)
            .child(self.filter_bar(window, cx))
            .child(div().flex_1().min_h_0().child(self.body(cx)))
            .child(self.footer(cx))
    }
}

// An OR anywhere, even in a string, since extra parentheses cost nothing. MySQL reads || as OR.
fn has_or(filter: &str) -> bool {
    filter.contains("||")
        || filter.split(|c: char| !c.is_alphanumeric() && c != '_').any(|word| word.eq_ignore_ascii_case("or"))
}

// Saves by row index, so it does nothing once a reload has swapped the rows out.
fn viewer_save(grid: &Entity<Grid>, row: usize, column: usize, cx: &App) -> cell_viewer::OnSave {
    let generation = grid.read(cx).generation();
    let grid = grid.downgrade();
    Rc::new(move |value, _, cx| {
        grid.update(cx, |grid, cx| {
            if grid.generation() == generation {
                cx.emit(GridEvent::EditCell { row, column, value });
            }
        })
        .ok();
    })
}

// The filter that finds the row `value` points at in `table`, by its `column`. SQLite leaves the column empty for a
// reference to the primary key, so that is looked up on the target. None when it has none.
pub(crate) fn referenced_row(
    connection: &ConnectionConfig,
    schema: &str,
    table: &str,
    column: &str,
    value: OwnedCell,
    cx: &mut App,
) -> impl Future<Output = Option<String>> + use<> {
    let driver = connection.driver.clone();
    let load = column.is_empty().then(|| schema::columns(&connection.id, schema, table, cx));
    let column = column.to_string();
    async move {
        let column = match load {
            Some(load) => load.await.ok()?.iter().find(|c| c.is_primary)?.name.clone(),
            None => column,
        };
        Some(foreign_key_filter(&column, value.cell(), &driver))
    }
}

#[cfg(test)]
mod tests;
