use std::collections::HashSet;
use std::ops::Range;
use std::rc::Rc;
use std::time::Duration;

use barsql_core::capabilities::DefaultSchema;
use barsql_core::{
    ColumnInfo, ConnectionConfig, DriverType, ObjectKind, ObjectRef, SchemaMatcher, SqlDialect, TableInfo,
};
use barsql_sql::alter::ConstraintKind;
use barsql_sql::dml::preview_select;
use barsql_sql::lang::quoting::build_qualified_table;
use barsql_sql::routine::edit_script;
use barsql_sql::system_views::{ViewScope, views};
use barsql_sql::{TypeFamily, display_type, type_family};
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::base::ElementExt as _;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::menu::{ContextMenuExt, PopupMenu, PopupMenuItem};
use gpui_kit::component::scroll::ScrollbarAxis;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme, Disableable, Icon, IconName, StyledExt, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::form::{LargeButton as _, ToolButton as _};
use crate::i18n::{I18n, bytes, count, t, t_count, t_with};
use crate::list_nav::{self, BarClearance, LIST_INSET};
use crate::query_builder::TableDrag;
use crate::schema::{self, ConnectionSchema, Schemas};
use crate::schema_actions::{self, Applied, Change};
use crate::schema_objects::{Badge, Group, ObjectRow, constraint_rows, index_rows, routine_rows, trigger_rows};
use crate::scrollbars::HoverScrollbar as _;
use crate::spinner::Spinner;
use crate::state::{self, setting_json};
use crate::toast;
use crate::tokens::{ICON_SM, ICON_XS, RADIUS, RADIUS_SM, TEXT_2XS, TEXT_BASE, TEXT_SM, TEXT_XS, TINT};
use crate::{form, hover_card};

mod per_connection;
use per_connection::{GroupKey, GroupState, Trees};

// How far a table's Browse button sits from the end of its row.
const BROWSE_INSET: Rems = rems(0.308);
const SCHEMA_EXPANDED_KEY: &str = "barsql-schema-expanded";
const TABLES_EXPANDED_KEY: &str = "barsql-schema-tables-expanded";
const SEARCH_DEBOUNCE: Duration = Duration::from_millis(200);
pub(crate) const ROW_HEIGHT_REM: f32 = 2.;
const INDENT_REM: f32 = 1.231;
// A row's own inset, before its chevron.
pub(crate) const ROW_PADDING: Rems = rems(0.462);

// Expansion and the remembered database change on every click, so they're written off the UI thread.
pub(crate) fn save_setting_soon<T: serde::Serialize>(cx: &App, key: &str, value: &T) {
    if let Ok(raw) = serde_json::to_string(value) {
        state::bar(cx).set_setting_soon(key, raw);
    }
}

// Between a row's chevron, icon and name.
pub(crate) const ROW_GAP: Rems = rems(0.308);
// Enum values a column's tooltip lists before cutting off.
const TIP_VALUES: usize = 12;
const CONTEXT: &str = "SchemaTree";

actions!(schema_tree, [CursorUp, CursorDown, CursorFirst, CursorLast, ActivateRow, CollapseRow, ExpandRow]);

pub fn init(cx: &mut App) {
    let context = Some(CONTEXT);
    cx.bind_keys([
        KeyBinding::new("up", CursorUp, context),
        KeyBinding::new("down", CursorDown, context),
        KeyBinding::new("home", CursorFirst, context),
        KeyBinding::new("end", CursorLast, context),
        KeyBinding::new("enter", ActivateRow, context),
        KeyBinding::new("space", ActivateRow, context),
        KeyBinding::new("left", CollapseRow, context),
        KeyBinding::new("right", ExpandRow, context),
    ]);
}

pub enum SchemaTreeEvent {
    // Insert at the active editor's caret.
    Insert(String),
    // `run` runs it as soon as its tab opens, as the system views do.
    OpenQuery { sql: String, title: String, run: bool },
    Browse { schema: String, table: String },
    // The ER diagram of a schema, in its own tab.
    OpenDiagram { schema: String },
    // A builder tab with the table on its canvas.
    OpenBuilder { schema: String, table: String },
    // A table's Structure tab, or a new table's without `table`.
    OpenStructure { schema: String, table: Option<String> },
    // SQL for another connection, like a schema comparison's sync script. Opens without running.
    OpenScript { connection: Box<ConnectionConfig>, sql: String, title: String },
    // Connect button succeeded for this connection id, so land in a tab for it.
    Connected(String),
    // A dialog changed a table, so its open table views need to follow.
    TableChanged { connection_id: String, schema: String, table: String, change: TableChange },
    // Filter schemas…, which the sidebar opens on the saved connection.
    EditSchemaFilter,
}

// The table the active tab shows. Its row is marked.
#[derive(Debug, Clone, PartialEq)]
pub struct ActiveTable {
    pub connection_id: String,
    pub schema: String,
    pub table: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TableChange {
    Renamed(String),
    Dropped,
    // Columns, keys or rows changed.
    Altered,
}

// The type as shown and as the catalog spells it, so `varchar` and `character varying` both find a column.
pub fn column_matches(driver: &DriverType, column: &ColumnInfo, needle: &str) -> bool {
    let shown = display_type(driver.dialect(), &column.data_type);
    format!("{} {} {shown}", column.name, column.data_type).to_lowercase().contains(needle)
}

pub fn table_matches(driver: &DriverType, name: &str, columns: Option<&[ColumnInfo]>, needle: &str) -> bool {
    name.to_lowercase().contains(needle)
        || columns.is_some_and(|cols| cols.iter().any(|c| column_matches(driver, c, needle)))
}

// What failed to load for the error card, so a later load that succeeds takes the card away.
#[derive(PartialEq)]
enum ErrorSource {
    Schema,
    Columns { schema: String, table: String },
}

#[derive(Clone)]
enum RowKind {
    // `kept_open`: a search holds the row open.
    Schema { name: String, expanded: bool, kept_open: bool, count: Option<String> },
    Table { schema: String, table: TableInfo, expanded: bool, kept_open: bool },
    Column { column: ColumnInfo, schema: String, table: String, view: bool },
    Group { key: GroupKey, expanded: bool, kept_open: bool, count: Option<String> },
    Object { row: ObjectRow, schema: String, table: Option<String> },
    Note { text: SharedString, spinner: bool },
}

#[derive(Clone)]
struct TreeRow {
    id: SharedString,
    depth: usize,
    kind: RowKind,
}

// Each level loads on first expand. The whole tree is flattened into one virtualised list.
pub struct SchemaTree {
    connection: Option<ConnectionConfig>,
    // A MySQL or ClickHouse database picked from the Databases list: only its row shows.
    only_schema: Option<String>,
    schema_matcher: SchemaMatcher,
    search: Entity<InputState>,
    needle: String,
    // Open schemas and tables are persisted.
    trees: Trees,
    error: Option<String>,
    error_source: Option<ErrorSource>,
    // A load this panel asked for expands the schemas it brings. These two hold a connection id.
    expand_on_load: Option<String>,
    connecting: Option<String>,
    rows: Vec<TreeRow>,
    scroll: UniformListScrollHandle,
    clearance: BarClearance,
    focus: FocusHandle,
    // Kept by row id so it survives rows opening and closing around it. The ring shows only after a key moves it.
    cursor: Option<SharedString>,
    keyed: bool,
    active_table: Option<ActiveTable>,
    // Where a press on a table row began.
    press: Option<Point<Pixels>>,
    search_task: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<SchemaTreeEvent> for SchemaTree {}

impl SchemaTree {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let placeholder = t(cx, "sidebar.searchSchema");
        let search = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        let subscriptions = vec![
            cx.subscribe_in(&search, window, |this, search, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    let value = search.read(cx).value().trim().to_lowercase();
                    this.search_task = cx.spawn(async move |this, cx| {
                        cx.background_executor().timer(SEARCH_DEBOUNCE).await;
                        let _ = this.update(cx, |this, cx| this.set_needle(value, cx));
                    });
                }
            }),
            cx.observe_global::<Schemas>(|this, cx| this.schema_changed(cx)),
            cx.observe_global_in::<I18n>(window, |this, window, cx| {
                let placeholder = t(cx, "sidebar.searchSchema");
                this.search.update(cx, |search, cx| search.set_placeholder(placeholder, window, cx));
                this.rebuild(cx);
            }),
        ];
        Self {
            connection: None,
            only_schema: None,
            schema_matcher: SchemaMatcher::default(),
            search,
            needle: String::new(),
            trees: Trees::from_saved(setting_json(cx, SCHEMA_EXPANDED_KEY), setting_json(cx, TABLES_EXPANDED_KEY)),
            error: None,
            error_source: None,
            expand_on_load: None,
            connecting: None,
            rows: Vec::new(),
            scroll: UniformListScrollHandle::new(),
            clearance: BarClearance::default(),
            focus: cx.focus_handle(),
            cursor: None,
            keyed: false,
            active_table: None,
            press: None,
            search_task: Task::ready(()),
            _subscriptions: subscriptions,
        }
    }

    pub fn set_connection(&mut self, connection: Option<ConnectionConfig>, cx: &mut Context<Self>) {
        let same = self.connection.as_ref().map(|c| &c.id) == connection.as_ref().map(|c| &c.id);
        let refiltered = self.schema_matcher.set(connection.as_ref().map(|c| &c.schema_filter));
        let only_schema = connection
            .as_ref()
            .filter(|c| c.shows_all_databases())
            .filter(|c| c.driver.capabilities().default_schema == DefaultSchema::Database)
            .map(|c| c.default_browse_schema());
        let repicked = only_schema != self.only_schema;
        self.only_schema = only_schema;
        self.connection = connection;
        if !same {
            self.set_error(None, None);
        }
        // The cache's error may come from a schema the filter now hides; schema_changed puts it back if not.
        let cached = self.connection.as_ref().and_then(|c| schema::get(cx, &c.id)).and_then(|d| d.error());
        if refiltered && self.error.as_deref() == cached {
            self.set_error(None, None);
        }
        // A live connection loads its schema on first view, even if it connected after the tree showed it.
        if let Some(conn) = self.connection.clone().filter(|c| state::bar(cx).is_connected(&c.id)) {
            self.load(&conn, false, cx);
        }
        if !same || refiltered || repicked {
            self.schema_changed(cx);
        }
    }

    // A picked MySQL or ClickHouse database lists only its own, which the Databases list already filtered.
    fn keeps(&self, name: &str) -> bool {
        match &self.only_schema {
            Some(only) => only == name,
            None => self.schema_matcher.keeps(name),
        }
    }

    fn picked(&self, name: &str) -> bool {
        self.only_schema.as_ref().is_none_or(|only| only == name)
    }

    // Hidden by the filter rather than by a pick.
    fn filtered(&self, name: &str) -> bool {
        self.picked(name) && !self.keeps(name)
    }

    // The filter, not a picked database the list lacks, hides every schema.
    fn filtered_out(&self, cx: &App) -> bool {
        // Any row means a schema is kept, which spares a scan of every schema on each frame.
        if !self.rows.is_empty() {
            return false;
        }
        let Some(conn) = self.connection.as_ref().filter(|c| c.schema_filter.enabled) else { return false };
        let Some(schemas) = schema::get(cx, &conn.id).and_then(|d| d.schemas()) else { return false };
        schemas.iter().any(|s| self.picked(&s.name)) && !schemas.iter().any(|s| self.keeps(&s.name))
    }

    fn set_error(&mut self, error: Option<String>, source: Option<ErrorSource>) {
        self.error = error;
        self.error_source = source;
    }

    fn shows(&self, connection_id: &str) -> bool {
        self.connection.as_ref().is_some_and(|c| c.id == connection_id)
    }

    fn connecting(&self) -> bool {
        self.connection.as_ref().is_some_and(|c| self.connecting.as_ref() == Some(&c.id))
    }

    pub fn set_active_table(&mut self, table: Option<ActiveTable>, cx: &mut Context<Self>) {
        if self.active_table != table {
            self.active_table = table;
            cx.notify();
        }
    }

    fn load(&mut self, conn: &ConnectionConfig, force: bool, cx: &mut Context<Self>) {
        let data = schema::get(cx, &conn.id);
        if !force && data.is_some_and(|d| d.schemas().is_some() || d.loading()) {
            return;
        }
        self.expand_on_load = Some(conn.id.clone());
        self.set_error(None, None);
        if force {
            self.trees.forget_all_groups();
            schema::reload(&conn.id, conn.driver.clone(), cx);
        } else {
            schema::ensure_loaded(&conn.id, conn.driver.clone(), cx);
        }
    }

    // A database picked in the Databases list loads without a tab opening, as one would after Connect.
    pub fn load_now(&mut self, cx: &mut Context<Self>) {
        if let Some(conn) = self.connection.clone() {
            self.load(&conn, false, cx);
            self.schema_changed(cx);
        }
    }

    // Toolbar import, into the first schema the tree lists, or the one database shown.
    pub fn import_default(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let schema = self.import_schema(cx);
        self.import(schema.unwrap_or_default(), None, window, cx);
    }

    fn import_schema(&self, cx: &App) -> Option<String> {
        let first = self.connection.as_ref().and_then(|c| {
            let schemas = schema::get(cx, &c.id).and_then(|d| d.schemas())?;
            schemas.iter().find(|s| self.keeps(&s.name)).map(|s| s.name.clone())
        });
        self.only_schema.clone().or(first)
    }

    // A finished import reloads the schema.
    fn import(&mut self, schema: String, table: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(connection) = self.connection.clone() else { return };
        let tables = schema::get(cx, &connection.id)
            .and_then(|entry| entry.tables(&schema))
            .map(|tables| tables.iter().map(|t| t.name.clone()).collect())
            .unwrap_or_default();
        let (id, driver) = (connection.id.clone(), connection.driver.clone());
        let tree = cx.entity().downgrade();
        let hooks = crate::import_dialog::Hooks {
            imported: Rc::new(move |cx| schema::reload(&id, driver.clone(), cx)),
            open: Rc::new(move |schema, table, _, cx| {
                tree.update(cx, |_, cx| cx.emit(SchemaTreeEvent::Browse { schema, table })).ok();
            }),
        };
        crate::import_dialog::open(connection, schema, tables, table, hooks, window, cx);
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        if let Some(conn) = self.connection.clone() {
            self.load(&conn, true, cx);
            self.rebuild(cx);
        }
    }

    // True when loaded, loading or the pool is live, so the tree shows instead of the Connect button.
    fn connected(&self, cx: &App) -> bool {
        let Some(conn) = &self.connection else { return false };
        state::bar(cx).is_connected(&conn.id)
            || schema::get(cx, &conn.id).is_some_and(|d| d.schemas().is_some() || d.loading())
    }

    fn connect(&mut self, cx: &mut Context<Self>) {
        let Some(conn) = self.connection.clone() else { return };
        self.connecting = Some(conn.id.clone());
        self.set_error(None, None);
        let bar = state::bar(cx);
        let id = conn.id.clone();
        let task = state::spawn(cx, async move { bar.connect(&id).await });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.connecting.as_ref() == Some(&conn.id) {
                    this.connecting = None;
                }
                // The tree may show another connection by now, which this one's result doesn't touch.
                let shown = this.shows(&conn.id);
                match result {
                    Some(Ok(())) if shown => {
                        this.load(&conn, false, cx);
                        cx.emit(SchemaTreeEvent::Connected(conn.id.clone()));
                    }
                    Some(Err(error)) if shown => this.set_error(Some(error.message), None),
                    _ => {}
                }
                this.rebuild(cx);
            });
        })
        .detach();
        cx.notify();
    }

    fn set_needle(&mut self, needle: String, cx: &mut Context<Self>) {
        if self.needle != needle {
            self.needle = needle;
            self.schema_changed(cx);
        }
    }

    fn schema_changed(&mut self, cx: &mut Context<Self>) {
        if let Some(conn) = self.connection.clone()
            && let Some(data) = schema::get(cx, &conn.id)
        {
            self.follow_generation(&conn.id, data.generation());
            let ddl_runs = data.ddl_runs();
            match self.shown_error(data) {
                Some(error) => self.set_error(Some(error), Some(ErrorSource::Schema)),
                None if self.error_source == Some(ErrorSource::Schema) => self.set_error(None, None),
                None => {}
            }
            if let Some(ErrorSource::Columns { schema, table }) = &self.error_source
                && data.columns(schema, table).is_some()
            {
                self.set_error(None, None);
            }
            if self.expand_on_load.as_ref() == Some(&conn.id) && data.schemas().is_some() && !data.loading() {
                self.expand_on_load = None;
                let loaded: Vec<&str> = data
                    .schemas()
                    .unwrap_or_default()
                    .iter()
                    .filter(|s| data.tables(&s.name).is_some() && self.keeps(&s.name))
                    .map(|s| s.name.as_str())
                    .collect();
                let tree = self.trees.entry(&conn.id);
                for name in loaded {
                    tree.open_schema(name);
                }
                self.save_schemas(cx);
            }
            self.follow_ddl(&conn, ddl_runs, cx);
            self.hydrate(&conn, cx);
        }
        self.rebuild(cx);
    }

    // DDL a query tab ran loads the open groups again in place. Closed ones load on their next expand.
    fn follow_ddl(&mut self, conn: &ConnectionConfig, ddl_runs: u64, cx: &mut Context<Self>) {
        let tree = self.trees.entry(&conn.id);
        if tree.ddl_runs.replace(ddl_runs).is_none_or(|seen| seen == ddl_runs) {
            return;
        }
        tree.groups.clear();
        let mut reloads: Vec<GroupKey> = Vec::new();
        for key in &tree.open_groups {
            let first = key.loaded_with().swap_remove(0);
            if !reloads.contains(&first) {
                reloads.push(first);
            }
        }
        for key in reloads {
            self.load_group(conn, &key, cx);
        }
    }

    // A failed table load in a schema the filter hides isn't shown.
    fn shown_error(&self, data: &ConnectionSchema) -> Option<String> {
        let error = data.error()?;
        let mut failed = data.failed_schemas().peekable();
        let hidden = data.schemas().is_some() && failed.peek().is_some() && failed.all(|name| self.filtered(name));
        (!hidden).then(|| error.to_string())
    }

    // A disconnect, a save that reconnects or a database change forgets the schema, and its groups go with it.
    fn follow_generation(&mut self, connection_id: &str, generation: u64) {
        let tree = self.trees.entry(connection_id);
        if tree.generation.replace(generation).is_some_and(|seen| seen != generation) {
            tree.forget_groups();
        }
    }

    fn save_schemas(&self, cx: &App) {
        save_setting_soon(cx, SCHEMA_EXPANDED_KEY, &self.trees.saved_schemas());
    }

    fn save_tables(&self, cx: &App) {
        save_setting_soon(cx, TABLES_EXPANDED_KEY, &self.trees.saved_tables());
    }

    // Loads tables of open schemas and columns of open tables. A search loads every schema's tables and routines,
    // plus the columns of tables whose names don't match.
    fn hydrate(&mut self, conn: &ConnectionConfig, cx: &mut Context<Self>) {
        let Some(data) = schema::get(cx, &conn.id) else { return };
        let Some(schemas) = data.schemas() else { return };
        let searching = !self.needle.is_empty();
        let mut tables_to_load = Vec::new();
        let mut columns_to_load = Vec::new();
        let (mut searched, mut search_loading) = (Vec::new(), 0);
        let mut sizes_to_load = Vec::new();
        let mut routines_to_load = Vec::new();
        let tree = self.trees.get(&conn.id);
        for sch in schemas.iter().filter(|s| self.keeps(&s.name)) {
            let open = tree.is_some_and(|t| t.schema_open(&sch.name));
            let unasked =
                |group: Group| tree.is_none_or(|t| !t.groups.contains_key(&GroupKey::schema(&sch.name, group)));
            if searching && Group::SCHEMA.into_iter().any(|group| group.listed(&conn.driver) && unasked(group)) {
                routines_to_load.push(GroupKey::schema(&sch.name, Group::Functions));
            }
            let Some(tables) = data.tables(&sch.name) else {
                // A failed load waits for a toggle, a Refresh or a reconnect.
                if (open || searching) && !data.tables_loading(&sch.name) && !data.tables_failed(&sch.name) {
                    tables_to_load.push(sch.name.clone());
                }
                continue;
            };
            if open && !data.sizes_requested(&sch.name) {
                sizes_to_load.push(sch.name.clone());
            }
            for table in tables.iter().filter(|t| self.schema_matcher.keeps_table(&t.name)) {
                let schema_name = if table.schema.is_empty() { &sch.name } else { &table.schema };
                if data.columns(schema_name, &table.name).is_some() {
                    continue;
                }
                let name_misses = searching && !table.name.to_lowercase().contains(&self.needle);
                if data.columns_loading(schema_name, &table.name) {
                    search_loading += usize::from(name_misses);
                    continue;
                }
                let failed = data.columns_failed(schema_name, &table.name);
                if open && tree.is_some_and(|t| t.table_open(schema_name, &table.name)) {
                    if !failed {
                        columns_to_load.push((schema_name.clone(), table.name.clone()));
                    }
                } else if name_misses && !failed {
                    searched.push((schema_name.clone(), table.name.clone()));
                }
            }
        }
        // A few at a time: each one that settles hydrates again and starts the next.
        columns_to_load.extend(searched.into_iter().take(schema::COLUMN_LOAD_BATCH.saturating_sub(search_loading)));
        for name in tables_to_load {
            schema::load_tables(&conn.id, &name, cx);
        }
        for name in sizes_to_load {
            schema::load_sizes(&conn.id, &name, cx);
        }
        for (schema_name, table) in columns_to_load {
            self.load_columns(&conn.id, &schema_name, &table, cx);
        }
        for group in routines_to_load {
            self.load_group(conn, &group, cx);
        }
    }

    // Column load failures show here. The editors ignore them.
    fn load_columns(&mut self, connection_id: &str, schema_name: &str, table: &str, cx: &mut Context<Self>) {
        let load = schema::columns(connection_id, schema_name, table, cx);
        let id = connection_id.to_string();
        let source = ErrorSource::Columns { schema: schema_name.to_string(), table: table.to_string() };
        cx.spawn(async move |this, cx| {
            if let Err(error) = load.await
                && !error.is_empty()
            {
                let _ = this.update(cx, |this, cx| {
                    if this.shows(&id) {
                        this.set_error(Some(error), Some(source));
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    fn toggle_schema(&mut self, name: &str, cx: &mut Context<Self>) {
        let Some(conn) = self.connection.clone() else { return };
        let tree = self.trees.entry(&conn.id);
        // A closed row is dropped rather than kept as false, so the maps shrink.
        let open = tree.close_schema(name);
        if !open {
            tree.open_schema(name);
        }
        self.save_schemas(cx);
        if !open {
            schema::load_tables(&conn.id, name, cx);
        }
        self.schema_changed(cx);
    }

    fn toggle_table(&mut self, schema_name: &str, table: &str, cx: &mut Context<Self>) {
        let Some(conn) = self.connection.clone() else { return };
        let tree = self.trees.entry(&conn.id);
        let open = tree.close_table(schema_name, table);
        if !open {
            tree.open_table(schema_name, table);
        }
        self.save_tables(cx);
        if !open {
            self.load_columns(&conn.id, schema_name, table, cx);
        }
        self.rebuild(cx);
    }

    // Loads on first expand. A failed load collapses the group again.
    fn toggle_group(&mut self, key: GroupKey, cx: &mut Context<Self>) {
        let Some(conn) = self.connection.clone() else { return };
        let tree = self.trees.entry(&conn.id);
        if tree.open_groups.remove(&key) {
            self.rebuild(cx);
            return;
        }
        tree.open_groups.insert(key.clone());
        if !matches!(tree.groups.get(&key), Some(GroupState::Loading(_) | GroupState::Loaded(_))) {
            self.load_group(&conn, &key, cx);
        }
        self.rebuild(cx);
    }

    fn load_group(&mut self, conn: &ConnectionConfig, key: &GroupKey, cx: &mut Context<Self>) {
        let keys = key.loaded_with();
        let tree = self.trees.entry(&conn.id);
        tree.loads += 1;
        let number = tree.loads;
        for key in &keys {
            tree.groups.insert(key.clone(), GroupState::Loading(number));
        }
        let generation = |cx: &App, id: &str| schema::get(cx, id).map(|d| d.generation());
        let started = generation(cx, &conn.id);
        let bar = state::bar(cx);
        let id = conn.id.clone();
        let (group, schema_name, table) = (key.group, key.schema.clone(), key.table.clone().unwrap_or_default());
        let load = state::spawn(cx, async move {
            let one = |rows| vec![(group, rows)];
            match group {
                Group::Indexes => bar.list_indexes(&id, &schema_name, &table).await.map(|i| one(index_rows(i))),
                Group::Constraints => {
                    bar.list_constraints(&id, &schema_name, &table).await.map(|c| one(constraint_rows(c)))
                }
                Group::Triggers => bar.list_triggers(&id, &schema_name, &table).await.map(|t| one(trigger_rows(t))),
                Group::Functions | Group::Procedures => {
                    bar.list_routines(&id, &schema_name).await.map(|r| Vec::from(routine_rows(r)))
                }
            }
        });
        let (conn, key) = (conn.clone(), key.clone());
        cx.spawn(async move |this, cx| {
            let result = load.await;
            let _ = this.update(cx, |this, cx| {
                // Rows from before a forget would show objects the connection may no longer have.
                if generation(cx, &conn.id) != started {
                    return;
                }
                let tree = this.trees.entry(&conn.id);
                // A later load of the group took this one's place, and an older list mustn't replace its rows.
                if !matches!(tree.groups.get(&key), Some(GroupState::Loading(waited)) if *waited == number) {
                    return;
                }
                match result {
                    Some(Ok(lists)) => {
                        for (group, rows) in lists {
                            tree.groups.insert(GroupKey { group, ..key.clone() }, GroupState::Loaded(rows));
                        }
                    }
                    Some(Err(error)) => {
                        for key in &keys {
                            tree.groups.insert(key.clone(), GroupState::Failed);
                            tree.open_groups.remove(key);
                        }
                        if this.shows(&conn.id) {
                            this.set_error(Some(error.message), None);
                        }
                    }
                    None => {
                        for key in &keys {
                            tree.groups.remove(key);
                        }
                    }
                }
                this.rebuild(cx);
            });
        })
        .detach();
    }

    fn rebuild(&mut self, cx: &mut Context<Self>) {
        self.rows = self.build_rows(cx);
        cx.notify();
    }

    fn build_rows(&self, cx: &App) -> Vec<TreeRow> {
        let mut rows = Vec::new();
        let Some(conn) = &self.connection else { return rows };
        let Some(data) = schema::get(cx, &conn.id) else { return rows };
        let Some(schemas) = data.schemas() else { return rows };
        let needle = self.needle.as_str();
        let tree = self.trees.get(&conn.id);
        for sch in schemas.iter().filter(|s| self.keeps(&s.name)) {
            let key = format!("{}:{}", conn.id, sch.name);
            let listed = data.tables(&sch.name).unwrap_or_default();
            let all: Vec<&TableInfo> = listed.iter().filter(|t| self.schema_matcher.keeps_table(&t.name)).collect();
            // A reload keeps the old list until the new one arrives.
            let loading = data.tables_loading(&sch.name) && data.tables(&sch.name).is_none();
            let visible: Vec<&TableInfo> = all
                .iter()
                .copied()
                .filter(|t| {
                    let schema_name = if t.schema.is_empty() { &sch.name } else { &t.schema };
                    let columns = data.columns(schema_name, &t.name).map(|c| c.as_slice());
                    needle.is_empty() || table_matches(&conn.driver, &t.name, columns, needle)
                })
                .collect();
            let groups: Vec<GroupKey> = Group::SCHEMA
                .into_iter()
                .filter(|group| group.listed(&conn.driver))
                .map(|group| GroupKey::schema(&sch.name, group))
                .filter(|group| needle.is_empty() || self.group_found(conn, group))
                .collect();
            if !needle.is_empty() && visible.is_empty() && groups.is_empty() && !loading {
                continue;
            }
            let kept_open = !needle.is_empty();
            let expanded = kept_open || tree.is_some_and(|t| t.schema_open(&sch.name));
            let count = (!all.is_empty()).then(|| {
                if needle.is_empty() { all.len().to_string() } else { format!("{}/{}", visible.len(), all.len()) }
            });
            rows.push(TreeRow {
                id: format!("s:{}", sch.name).into(),
                depth: 0,
                kind: RowKind::Schema { name: sch.name.clone(), expanded, kept_open, count },
            });
            if !expanded {
                continue;
            }
            if loading {
                rows.push(note(&key, 1, t(cx, "sidebar.loadingTables"), true));
                continue;
            }
            if all.is_empty() && needle.is_empty() {
                let text = if listed.is_empty() { "sidebar.noTablesRefresh" } else { "sidebar.tablesFiltered" };
                rows.push(note(&key, 1, t(cx, text), false));
            }
            for table in visible {
                let schema_name = if table.schema.is_empty() { &sch.name } else { &table.schema };
                self.push_table(&mut rows, conn, schema_name, table, cx);
            }
            for group in groups {
                self.push_group(&mut rows, 1, conn, group, cx);
            }
        }
        rows
    }

    // A search shows a schema's group while it loads, then only if a name in it matches.
    fn group_found(&self, conn: &ConnectionConfig, group: &GroupKey) -> bool {
        match self.trees.get(&conn.id).and_then(|tree| tree.groups.get(group)) {
            Some(GroupState::Loading(_)) => true,
            Some(GroupState::Loaded(list)) => list.iter().any(|row| self.finds(row)),
            Some(GroupState::Failed) | None => false,
        }
    }

    fn finds(&self, row: &ObjectRow) -> bool {
        self.needle.is_empty() || row.lower_name.contains(&self.needle)
    }

    fn push_table(
        &self,
        rows: &mut Vec<TreeRow>,
        conn: &ConnectionConfig,
        schema_name: &str,
        table: &TableInfo,
        cx: &App,
    ) {
        let data = schema::get(cx, &conn.id);
        let columns = data.and_then(|d| d.columns(schema_name, &table.name));
        let loading = data.is_some_and(|d| d.columns_loading(schema_name, &table.name));
        let needle = self.needle.as_str();
        let name_matches = needle.is_empty() || table.name.to_lowercase().contains(needle);
        let matches = |column: &ColumnInfo| column_matches(&conn.driver, column, needle);
        let column_hit = !needle.is_empty() && columns.is_some_and(|c| c.iter().any(matches));
        let kept_open = !needle.is_empty() && !name_matches && (column_hit || loading);
        let expanded = kept_open || self.trees.get(&conn.id).is_some_and(|t| t.table_open(schema_name, &table.name));
        let id = format!("{schema_name}.{}", table.name);
        rows.push(TreeRow {
            id: format!("t:{id}").into(),
            depth: 1,
            kind: RowKind::Table { schema: schema_name.to_string(), table: table.clone(), expanded, kept_open },
        });
        if !expanded {
            return;
        }
        let shown: Vec<&ColumnInfo> = match columns {
            Some(cols) if name_matches => cols.iter().collect(),
            Some(cols) => cols.iter().filter(|c| matches(c)).collect(),
            None => Vec::new(),
        };
        if loading && columns.is_none() {
            rows.push(note(&id, 2, t(cx, "sidebar.loadingColumns"), true));
        } else if shown.is_empty() {
            let key =
                if !needle.is_empty() && !name_matches { "sidebar.searchingColumns" } else { "sidebar.noColumnsFound" };
            rows.push(note(&id, 2, t(cx, key), false));
        } else {
            let view = ObjectKind::for_relation(&table.kind) != ObjectKind::Table;
            for column in shown {
                rows.push(TreeRow {
                    id: format!("c:{id}.{}", column.name).into(),
                    depth: 2,
                    kind: RowKind::Column {
                        column: column.clone(),
                        schema: schema_name.to_string(),
                        table: table.name.clone(),
                        view,
                    },
                });
            }
        }
        // Searching is a column hunt, so hide the object groups.
        if needle.is_empty() {
            for group in Group::TABLE.into_iter().filter(|g| g.listed(&conn.driver)) {
                self.push_group(rows, 2, conn, GroupKey::table(schema_name, &table.name, group), cx);
            }
        }
    }

    // Only a schema's groups show during a search, held open on the rows it found.
    fn push_group(&self, rows: &mut Vec<TreeRow>, depth: usize, conn: &ConnectionConfig, group: GroupKey, cx: &App) {
        let tree = self.trees.get(&conn.id);
        let kept_open = !self.needle.is_empty();
        let expanded = kept_open || tree.is_some_and(|t| t.open_groups.contains(&group));
        let state = tree.and_then(|t| t.groups.get(&group));
        let shown = match state {
            Some(GroupState::Loaded(list)) => {
                Some((list.iter().filter(|row| self.finds(row)).collect::<Vec<_>>(), list))
            }
            _ => None,
        };
        let count = shown.as_ref().map(|(found, all)| match kept_open {
            true => format!("{}/{}", found.len(), all.len()),
            false => all.len().to_string(),
        });
        let key = group.row_key(&conn.id);
        let kind = RowKind::Group { key: group.clone(), expanded, kept_open, count };
        rows.push(TreeRow { id: format!("g:{key}").into(), depth, kind });
        if !expanded {
            return;
        }
        match (state, shown) {
            (Some(GroupState::Loading(_)), _) => {
                rows.push(note(&key, depth + 1, t(cx, "sidebar.loadingObjects"), true))
            }
            (_, Some((found, _))) if found.is_empty() => {
                rows.push(note(&key, depth + 1, t(cx, &format!("sidebar.empty.{}", group.group.key())), false))
            }
            (_, Some((found, _))) => rows.extend(found.into_iter().map(|row| TreeRow {
                id: format!("o:{key}:{}", row.key).into(),
                depth: depth + 1,
                kind: RowKind::Object { row: row.clone(), schema: group.schema.clone(), table: group.table.clone() },
            })),
            _ => {}
        }
    }

    fn copy(text: String, message: SharedString, cx: &mut App) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        toast::success(message, cx);
    }

    fn with_ddl(&self, object: ObjectRef, to: DdlUse, window: &mut Window, cx: &mut Context<Self>) {
        let Some(conn) = self.connection.clone() else { return };
        let bar = state::bar(cx);
        let (id, target) = (conn.id.clone(), object.clone());
        let ddl = state::spawn(cx, async move { bar.object_ddl(&id, &target).await });
        cx.spawn_in(window, async move |this, cx| {
            let result = ddl.await;
            // The tab opens on the object's connection, whichever the tree shows by now.
            let _ = this.update(cx, |_, cx| match result {
                Some(Ok(ddl)) if to == DdlUse::Copy => Self::copy(ddl, t(cx, "toast.copiedDDL"), cx),
                Some(Ok(ddl)) => {
                    let (sql, title) = match to {
                        DdlUse::Edit => (edit_script(&conn.driver, &object, &ddl).unwrap_or(ddl), object.name.clone()),
                        _ => (ddl, t_with(cx, "sidebar.ddlTabTitle", &[("name", &object.name)]).to_string()),
                    };
                    cx.emit(SchemaTreeEvent::OpenScript { connection: Box::new(conn), sql, title });
                }
                Some(Err(error)) => {
                    toast::error_in(t(cx, "errors.ddlFailed"), error.message, cx);
                }
                None => {}
            });
        })
        .detach();
    }

    // A read-only connection gets the plain DDL to read instead.
    fn open_routine(&self, object: ObjectRef, window: &mut Window, cx: &mut Context<Self>) {
        let to = if self.writable() { DdlUse::Edit } else { DdlUse::Open };
        self.with_ddl(object, to, window, cx);
    }

    fn open_change(&mut self, change: Change, window: &mut Window, cx: &mut Context<Self>) {
        let Some(connection) = self.connection.clone() else { return };
        let this = cx.entity().downgrade();
        schema_actions::open_change(connection, change, None, window, cx, move |applied, cx| {
            let _ = this.update(cx, |tree, cx| tree.changed(applied, cx));
        });
    }

    // Works on the change's own connection, which the tree may no longer be showing.
    fn changed(&mut self, applied: &Applied, cx: &mut Context<Self>) {
        let id = applied.connection_id.as_str();
        // A cascade can reach any object, so everything loads again.
        let cascaded = applied.options.cascade;
        if cascaded {
            if let Some(tree) = self.trees.get_mut(id) {
                tree.forget_groups();
            }
            schema::reload(id, applied.driver.clone(), cx);
        }
        let (schema, table, table_change) = match &applied.change {
            Change::RenameTable { schema, table, .. } | Change::DropTable { schema, table, .. } => {
                let renamed = matches!(applied.change, Change::RenameTable { .. }).then(|| applied.new_name.clone());
                if let Some(tree) = self.trees.get_mut(id)
                    && tree.close_table(schema, table)
                {
                    if let Some(name) = &renamed {
                        tree.open_table(schema, name);
                    }
                    self.save_tables(cx);
                }
                self.forget_groups(id, schema, table, false, cx);
                if !cascaded {
                    schema::reload_tables(id, schema, cx);
                }
                (schema, table, renamed.map_or(TableChange::Dropped, TableChange::Renamed))
            }
            Change::Truncate { schema, table } => {
                schema::forget_sizes(id, schema, cx);
                (schema, table, TableChange::Altered)
            }
            Change::RenameColumn { schema, table, .. } | Change::DropColumn { schema, table, .. } => {
                self.forget_groups(id, schema, table, true, cx);
                if !cascaded {
                    schema::reload_columns(id, schema, table, cx);
                }
                (schema, table, TableChange::Altered)
            }
            Change::DropObject { object, .. } if object.table.is_empty() => {
                self.forget_routines(id, &object.schema, cx);
                self.rebuild(cx);
                return;
            }
            // Constraints drive column badges and table view editing. Indexes and triggers affect neither.
            Change::DropObject { object, .. } => {
                self.forget_groups(id, &object.schema, &object.table, true, cx);
                if object.kind != ObjectKind::Constraint {
                    self.rebuild(cx);
                    return;
                }
                if !cascaded {
                    schema::reload_columns(id, &object.schema, &object.table, cx);
                }
                (&object.schema, &object.table, TableChange::Altered)
            }
            // The Databases list makes these, and the sidebar catches up.
            Change::CreateDatabase | Change::RenameDatabase { .. } | Change::DropDatabase { .. } => return,
        };
        cx.emit(SchemaTreeEvent::TableChanged {
            connection_id: id.to_string(),
            schema: schema.clone(),
            table: table.clone(),
            change: table_change,
        });
        self.rebuild(cx);
    }

    // After a Structure tab applied. A new table reloads the schema's list, a changed one its columns and groups.
    pub(crate) fn structure_changed(
        &mut self,
        connection_id: &str,
        schema: &str,
        table: &str,
        created: bool,
        cx: &mut Context<Self>,
    ) {
        if created {
            schema::reload_tables(connection_id, schema, cx);
            self.rebuild(cx);
            return;
        }
        self.forget_groups(connection_id, schema, table, true, cx);
        schema::reload_columns(connection_id, schema, table, cx);
        cx.emit(SchemaTreeEvent::TableChanged {
            connection_id: connection_id.to_string(),
            schema: schema.to_string(),
            table: table.to_string(),
            change: TableChange::Altered,
        });
        self.rebuild(cx);
    }

    // Reloads now if the group is open, `reload` is set and its connection is still shown. Otherwise it loads on
    // the next expand.
    fn forget_group(&mut self, connection_id: &str, key: GroupKey, reload: bool, cx: &mut Context<Self>) {
        let Some(tree) = self.trees.get_mut(connection_id) else { return };
        tree.groups.remove(&key);
        let was_open = tree.open_groups.remove(&key);
        if was_open && reload && self.shows(connection_id) {
            self.toggle_group(key, cx);
        }
    }

    fn forget_groups(&mut self, connection_id: &str, schema: &str, table: &str, reload: bool, cx: &mut Context<Self>) {
        for group in Group::TABLE {
            self.forget_group(connection_id, GroupKey::table(schema, table, group), reload, cx);
        }
    }

    // One read fills both of a schema's groups, so they go together and stay open while it reloads.
    fn forget_routines(&mut self, connection_id: &str, schema: &str, cx: &mut Context<Self>) {
        let Some(tree) = self.trees.get_mut(connection_id) else { return };
        let keys = GroupKey::schema(schema, Group::Functions).loaded_with();
        let mut shown = !self.needle.is_empty();
        for key in &keys {
            tree.groups.remove(key);
            shown |= tree.open_groups.contains(key);
        }
        if shown && let Some(conn) = self.connection.clone().filter(|c| c.id == connection_id) {
            self.load_group(&conn, &keys[0], cx);
        }
    }

    // Object groups close and reload on their next expand.
    fn refresh_schema(&mut self, name: &str, cx: &mut Context<Self>) {
        let Some(conn) = self.connection.clone() else { return };
        if let Some(tree) = self.trees.get_mut(&conn.id) {
            tree.forget_schema_groups(name);
        }
        schema::reload_tables(&conn.id, name, cx);
        self.rebuild(cx);
    }

    fn count_rows(&mut self, schema: String, table: String, cx: &mut Context<Self>) {
        let Some(conn) = self.connection.clone() else { return };
        let bar = state::bar(cx);
        let target = (schema, table.clone());
        let task = state::spawn(cx, async move { bar.count_rows(&conn.id, &target.0, &target.1).await });
        cx.spawn(async move |_, cx| {
            let result = task.await;
            cx.update(|cx| match result {
                Some(Ok(rows)) => {
                    let formatted = count(cx, rows.max(0) as usize);
                    let vars = [("name", table.as_str()), ("formatted", formatted.as_str())];
                    toast::info(t_count(cx, "sidebar.rowCount", rows, &vars), cx);
                }
                Some(Err(error)) => toast::error_in(t(cx, "errors.countFailed"), error.message, cx),
                None => {}
            });
        })
        .detach();
    }

    // Menu items that change anything are disabled on read-only connections.
    fn writable(&self) -> bool {
        self.connection.as_ref().is_some_and(|c| !c.read_only)
    }

    fn change_item(this: &WeakEntity<Self>, label: &str, change: Change, writable: bool, cx: &App) -> PopupMenuItem {
        let this = this.clone();
        PopupMenuItem::new(t(cx, label)).disabled(!writable).on_click(move |_, window, cx| {
            let _ = this.update(cx, |tree, cx| tree.open_change(change.clone(), window, cx));
        })
    }

    fn copy_item(name: String, cx: &App) -> PopupMenuItem {
        PopupMenuItem::new(t(cx, "sidebar.copyName"))
            .on_click(move |_, _, cx| Self::copy(name.clone(), t(cx, "toast.copiedClipboard"), cx))
    }

    fn schema_menu(
        &self,
        name: String,
        cx: &mut Context<Self>,
    ) -> impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static {
        let this = cx.entity().downgrade();
        let writable = self.writable();
        let creatable =
            writable && self.connection.as_ref().is_some_and(|c| c.driver.capabilities().structure.editable);
        move |menu, _, cx| {
            let refresh = {
                let (this, name) = (this.clone(), name.clone());
                move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                    let _ = this.update(cx, |tree, cx| tree.refresh_schema(&name, cx));
                }
            };
            let import = {
                let (this, name) = (this.clone(), name.clone());
                move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                    let _ = this.update(cx, |tree, cx| tree.import(name.clone(), None, window, cx));
                }
            };
            let diagram = {
                let (this, name) = (this.clone(), name.clone());
                move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                    let _ = this.update(cx, |tree, cx| tree.open_er_diagram(name.clone(), cx));
                }
            };
            let compare = {
                let (this, name) = (this.clone(), name.clone());
                move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                    let _ = this.update(cx, |tree, cx| tree.open_schema_diff(name.clone(), window, cx));
                }
            };
            let new_table = {
                let (this, schema) = (this.clone(), name.clone());
                move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                    let event = SchemaTreeEvent::OpenStructure { schema: schema.clone(), table: None };
                    let _ = this.update(cx, |_, cx| cx.emit(event));
                }
            };
            menu.item(PopupMenuItem::new(t(cx, "erDiagram.menu")).on_click(diagram))
                .item(PopupMenuItem::new(t(cx, "schemaDiff.menu")).on_click(compare))
                .separator()
                .item(PopupMenuItem::new(t(cx, "sidebar.refresh")).on_click(refresh))
                .item(PopupMenuItem::new(t(cx, "sidebar.newTable")).disabled(!creatable).on_click(new_table))
                .item(PopupMenuItem::new(t(cx, "sidebar.importIntoSchema")).disabled(!writable).on_click(import))
                .separator()
                .item(Self::copy_item(name.clone(), cx))
        }
    }

    // The diagram opens in a tab of its own, on the workspace's side.
    pub(crate) fn open_er_diagram(&mut self, schema: String, cx: &mut Context<Self>) {
        if self.connection.is_some() {
            cx.emit(SchemaTreeEvent::OpenDiagram { schema });
        }
    }

    // The sync script opens in a tab of the compared connection.
    fn open_schema_diff(&mut self, schema: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(connection) = self.connection.clone() else { return };
        let this = cx.entity().downgrade();
        crate::schema_diff_view::open(connection, schema, window, cx, move |connection, sql, _, cx| {
            let title = t(cx, "schemaDiff.scriptTitle").to_string();
            let connection = Box::new(connection);
            let _ = this.update(cx, |_, cx| cx.emit(SchemaTreeEvent::OpenScript { connection, sql, title }));
        });
    }

    fn table_menu(
        &self,
        schema_name: String,
        table: TableInfo,
        cx: &mut Context<Self>,
    ) -> impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static {
        let this = cx.entity().downgrade();
        let writable = self.writable();
        move |menu, window, cx| {
            // Read as the menu opens, not cloned for every row on every frame.
            let Some(connection) = this.upgrade().and_then(|tree| tree.read(cx).connection.clone()) else {
                return menu;
            };
            let driver = &connection.driver;
            let qualified = build_qualified_table(driver, &schema_name, &table.name);
            let kind = ObjectKind::for_relation(&table.kind);
            // Foreign tables and ClickHouse dictionaries list as tables, but take neither rows nor these changes.
            let foreign = matches!(table.kind.to_lowercase().as_str(), "foreign table" | "dictionary");
            let is_table = kind == ObjectKind::Table && !foreign;
            let table_views = is_table && views(driver, ViewScope::Table).next().is_some();
            let object = ObjectRef {
                schema: schema_name.clone(),
                name: table.name.clone(),
                kind: kind.clone(),
                ..Default::default()
            };
            let emit = |event: SchemaTreeEvent| {
                let this = this.clone();
                let event = std::rc::Rc::new(std::cell::Cell::new(Some(event)));
                move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                    if let Some(event) = event.take() {
                        let _ = this.update(cx, |_, cx| cx.emit(event));
                    }
                }
            };
            let ddl = |to: DdlUse| {
                let (this, object) = (this.clone(), object.clone());
                move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                    let _ = this.update(cx, |this, cx| this.with_ddl(object.clone(), to, window, cx));
                }
            };
            let copy = |text: String| {
                move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                    Self::copy(text.clone(), t(cx, "toast.copiedClipboard"), cx)
                }
            };
            let count = {
                let (this, schema, name) = (this.clone(), schema_name.clone(), table.name.clone());
                move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                    let _ = this.update(cx, |tree, cx| tree.count_rows(schema.clone(), name.clone(), cx));
                }
            };
            let import = {
                let (this, schema, name) = (this.clone(), schema_name.clone(), table.name.clone());
                move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                    let _ = this.update(cx, |this, cx| this.import(schema.clone(), Some(name.clone()), window, cx));
                }
            };
            let backup = {
                let (connection, schema, name) = (connection.clone(), schema_name.clone(), table.name.clone());
                move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                    schema_actions::open_backup(connection.clone(), schema.clone(), name.clone(), window, cx);
                }
            };
            let select = SchemaTreeEvent::OpenQuery {
                sql: preview_select(driver, &schema_name, &table.name, 100),
                title: table.name.clone(),
                run: false,
            };
            let browse = SchemaTreeEvent::Browse { schema: schema_name.clone(), table: table.name.clone() };
            let build = SchemaTreeEvent::OpenBuilder { schema: schema_name.clone(), table: table.name.clone() };
            let (schema, name) = (schema_name.clone(), table.name.clone());
            let rename = Change::RenameTable { schema: schema.clone(), table: name.clone(), kind: kind.clone() };
            let truncate = Change::Truncate { schema: schema.clone(), table: name.clone() };
            let drop = Change::DropTable { schema, table: name, kind };
            let system_views = {
                let (this, driver, schema, name) =
                    (this.clone(), driver.clone(), schema_name.clone(), table.name.clone());
                move |menu, _: &mut Window, cx: &mut Context<PopupMenu>| {
                    Self::view_items(menu, &this, &driver, Some((&schema, &name)), cx)
                }
            };
            let structure =
                SchemaTreeEvent::OpenStructure { schema: schema_name.clone(), table: Some(table.name.clone()) };
            let structure_label = if writable { "sidebar.editStructure" } else { "sidebar.viewStructure" };
            crate::context_menu::fit_to_window(menu, window)
                .item(PopupMenuItem::new(t(cx, "sidebar.browseData")).on_click(emit(browse)))
                .when(is_table, |menu| menu.item(PopupMenuItem::new(t(cx, structure_label)).on_click(emit(structure))))
                .item(PopupMenuItem::new(t(cx, "sidebar.selectInNewTab")).on_click(emit(select)))
                .item(PopupMenuItem::new(t(cx, "queryBuilder.openInBuilder")).on_click(emit(build)))
                .item(PopupMenuItem::new(t(cx, "sidebar.countRows")).on_click(count))
                .when(table_views, |menu| menu.submenu(t(cx, "sidebar.systemViews"), window, cx, system_views))
                .when(is_table, |menu| {
                    menu.separator()
                        .item(PopupMenuItem::new(t(cx, "sidebar.importIntoTable")).disabled(!writable).on_click(import))
                        .item(PopupMenuItem::new(t(cx, "sidebar.backup")).on_click(backup))
                })
                .separator()
                .item(PopupMenuItem::new(t(cx, "sidebar.copyDDL")).on_click(ddl(DdlUse::Copy)))
                .item(PopupMenuItem::new(t(cx, "sidebar.openDDLInTab")).on_click(ddl(DdlUse::Open)))
                .separator()
                .item(
                    PopupMenuItem::new(t(cx, "sidebar.insertName"))
                        .on_click(emit(SchemaTreeEvent::Insert(qualified.clone()))),
                )
                .item(PopupMenuItem::new(t(cx, "sidebar.copyName")).on_click(copy(table.name.clone())))
                .item(PopupMenuItem::new(t(cx, "sidebar.copyQualifiedName")).on_click(copy(qualified)))
                .when(!foreign && rename.supported(driver), |menu| {
                    menu.separator().item(Self::change_item(&this, "sidebar.rename", rename.clone(), writable, cx))
                })
                .when(!foreign, |menu| {
                    menu.separator()
                        .when(is_table, |menu| {
                            menu.item(
                                Self::change_item(&this, "sidebar.truncate", truncate.clone(), writable, cx)
                                    .icon(crate::context_menu::danger_icon(Lucide::Eraser, cx)),
                            )
                        })
                        .item(
                            Self::change_item(&this, "sidebar.drop", drop.clone(), writable, cx)
                                .icon(crate::context_menu::danger_icon(Lucide::Trash, cx)),
                        )
                })
        }
    }

    // One item per system view, run in a new tab. With a table, the views are scoped to it.
    fn view_items(
        mut menu: PopupMenu,
        this: &WeakEntity<Self>,
        driver: &DriverType,
        table: Option<(&str, &str)>,
        cx: &mut Context<PopupMenu>,
    ) -> PopupMenu {
        let scope = if table.is_some() { ViewScope::Table } else { ViewScope::Server };
        let (schema, name) = table.unwrap_or_default();
        for view in views(driver, scope) {
            let label = t(cx, &view.title_key());
            let title = match table {
                Some(_) => t_with(cx, "systemViews.tableTabTitle", &[("view", label.as_ref()), ("name", name)]),
                None => label.clone(),
            };
            let (this, sql, title) = (this.clone(), view.sql(driver, schema, name), title.to_string());
            menu = menu.item(PopupMenuItem::new(label).on_click(move |_, _, cx| {
                let event = SchemaTreeEvent::OpenQuery { sql: sql.clone(), title: title.clone(), run: true };
                let _ = this.update(cx, |_, cx| cx.emit(event));
            }));
        }
        menu
    }

    // A view's columns only offer Insert and Copy. SQLite and ClickHouse won't drop a key column.
    fn column_menu(
        &self,
        schema: String,
        table: String,
        column: String,
        view: bool,
        primary: bool,
        cx: &mut Context<Self>,
    ) -> impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static {
        let this = cx.entity().downgrade();
        let writable = self.writable();
        let driver = self.connection.as_ref().map(|c| c.driver.clone()).unwrap_or_default();
        let droppable = !(primary && matches!(driver, DriverType::Sqlite | DriverType::Turso | DriverType::ClickHouse));
        move |menu, _, cx| {
            let insert = {
                let (this, name) = (this.clone(), column.clone());
                move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                    let _ = this.update(cx, |_, cx| cx.emit(SchemaTreeEvent::Insert(name.clone())));
                }
            };
            let menu = menu
                .item(PopupMenuItem::new(t(cx, "sidebar.insertName")).on_click(insert))
                .item(Self::copy_item(column.clone(), cx));
            if view {
                return menu;
            }
            let (schema, table, column) = (schema.clone(), table.clone(), column.clone());
            let rename = Change::RenameColumn { schema: schema.clone(), table: table.clone(), column: column.clone() };
            let drop = Change::DropColumn { schema, table, column };
            menu.separator().item(Self::change_item(&this, "sidebar.rename", rename, writable, cx)).when(
                droppable,
                |menu| {
                    menu.separator().item(
                        Self::change_item(&this, "sidebar.drop", drop, writable, cx)
                            .icon(crate::context_menu::danger_icon(Lucide::Trash, cx)),
                    )
                },
            )
        }
    }

    // A primary key's index goes with its constraint, so only the constraint offers Drop.
    fn object_menu(
        &self,
        row: &ObjectRow,
        schema: String,
        table: Option<String>,
        cx: &mut Context<Self>,
    ) -> impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static {
        let this = cx.entity().downgrade();
        let writable = self.writable();
        let driver = self.connection.as_ref().map(|c| c.driver.clone()).unwrap_or_default();
        let object = row.object.clone();
        let constraint = match row.badge {
            Some(Badge::Pk) => ConstraintKind::PrimaryKey,
            Some(Badge::Fk) => ConstraintKind::ForeignKey,
            Some(Badge::Unique) => ConstraintKind::Unique,
            Some(Badge::Check) => ConstraintKind::Check,
            _ => ConstraintKind::Other,
        };
        let target = ObjectRef { schema, table: table.unwrap_or_default(), ..object.clone() };
        let drop = Change::DropObject { object: target, constraint };
        let primary_index = object.kind == ObjectKind::Index && row.badge == Some(Badge::Pk);
        let has_ddl = !(primary_index && driver == DriverType::ClickHouse);
        let drop = (!primary_index && drop.supported(&driver)).then_some(drop);
        let routine = is_routine(&object.kind);
        move |menu, _, cx| {
            let ddl = |to: DdlUse| {
                let (this, object) = (this.clone(), object.clone());
                move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                    let _ = this.update(cx, |this, cx| this.with_ddl(object.clone(), to, window, cx));
                }
            };
            menu.when(routine, |menu| {
                let edit = PopupMenuItem::new(t(cx, "sidebar.editInNewTab")).disabled(!writable);
                menu.item(edit.on_click(ddl(DdlUse::Edit)))
            })
            .when(has_ddl, |menu| {
                menu.item(PopupMenuItem::new(t(cx, "sidebar.copyDDL")).on_click(ddl(DdlUse::Copy)))
                    .item(PopupMenuItem::new(t(cx, "sidebar.openDDLInTab")).on_click(ddl(DdlUse::Open)))
                    .separator()
            })
            .item(Self::copy_item(object.name.clone(), cx))
            .when_some(drop.clone(), |menu, drop| {
                menu.separator().item(
                    Self::change_item(&this, "sidebar.drop", drop, writable, cx)
                        .icon(crate::context_menu::danger_icon(Lucide::Trash, cx)),
                )
            })
        }
    }

    fn focusable(row: &TreeRow) -> bool {
        !matches!(row.kind, RowKind::Note { .. })
    }

    // None for a row that doesn't expand.
    fn open_state(kind: &RowKind) -> Option<bool> {
        match kind {
            RowKind::Schema { expanded, .. } | RowKind::Table { expanded, .. } | RowKind::Group { expanded, .. } => {
                Some(*expanded)
            }
            _ => None,
        }
    }

    fn cursor_index(&self) -> Option<usize> {
        let id = self.cursor.as_ref()?;
        self.rows.iter().position(|row| &row.id == id)
    }

    fn put_cursor(&mut self, ix: usize, cx: &mut Context<Self>) {
        self.cursor = Some(self.rows[ix].id.clone());
        self.keyed = true;
        self.scroll.scroll_to_item(ix, ScrollStrategy::Nearest);
        cx.notify();
    }

    // Right opens a closed row, then steps onto its first child.
    fn expand_cursor(&mut self, cx: &mut Context<Self>) {
        let Some(ix) = self.cursor_index() else { return };
        let (kind, depth) = (self.rows[ix].kind.clone(), self.rows[ix].depth);
        match Self::open_state(&kind) {
            Some(false) => self.activate(kind, cx),
            Some(true) if self.rows.get(ix + 1).is_some_and(|next| next.depth > depth && Self::focusable(next)) => {
                self.put_cursor(ix + 1, cx)
            }
            _ => {}
        }
    }

    // Left closes an open row, or steps up to its parent. A row a search keeps open can't close.
    fn collapse_cursor(&mut self, cx: &mut Context<Self>) {
        let Some(ix) = self.cursor_index() else { return };
        let (kind, depth) = (self.rows[ix].kind.clone(), self.rows[ix].depth);
        let kept_open = matches!(
            kind,
            RowKind::Schema { kept_open: true, .. }
                | RowKind::Table { kept_open: true, .. }
                | RowKind::Group { kept_open: true, .. }
        );
        if Self::open_state(&kind) == Some(true) && !kept_open {
            return self.activate(kind, cx);
        }
        if let Some(parent) = self.rows[..ix].iter().rposition(|row| row.depth < depth) {
            self.put_cursor(parent, cx);
        }
    }

    // Closes and forgets every open row of the shown connection.
    fn collapse_all(&mut self, cx: &mut Context<Self>) {
        let Some(conn) = &self.connection else { return };
        if let Some(tree) = self.trees.get_mut(&conn.id) {
            tree.collapse();
        }
        self.save_schemas(cx);
        self.save_tables(cx);
        self.scroll.scroll_to_item(0, ScrollStrategy::Top);
        self.rebuild(cx);
    }

    // Includes tables hidden under a closed schema, but none in a schema the filter hides.
    fn has_open(&self, cx: &App) -> bool {
        let Some(conn) = &self.connection else { return false };
        let Some(tree) = self.trees.get(&conn.id) else { return false };
        let schemas = schema::get(cx, &conn.id).and_then(|d| d.schemas()).unwrap_or_default();
        let hidden: HashSet<&str> =
            schemas.iter().filter(|s| self.filtered(&s.name)).map(|s| s.name.as_str()).collect();
        tree.any_open(|schema| !hidden.contains(schema))
    }

    // With no cursor yet, Down starts at the top and Up at the bottom.
    fn move_cursor(&mut self, step: isize, cx: &mut Context<Self>) {
        let focusable: Vec<usize> = (0..self.rows.len()).filter(|&ix| Self::focusable(&self.rows[ix])).collect();
        let (Some(&first), Some(&last)) = (focusable.first(), focusable.last()) else { return };
        let current = self.cursor.as_ref().and_then(|id| focusable.iter().position(|&ix| &self.rows[ix].id == id));
        let target = match (current, step) {
            (_, isize::MIN) => first,
            (_, isize::MAX) => last,
            (None, step) if step > 0 => first,
            (None, _) => last,
            (Some(at), step) => focusable[(at as isize + step).clamp(0, focusable.len() as isize - 1) as usize],
        };
        self.put_cursor(target, cx);
    }

    fn activate_cursor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self.cursor_index() else { return };
        match self.rows[ix].kind.clone() {
            RowKind::Object { row, .. } if is_routine(&row.object.kind) => self.open_routine(row.object, window, cx),
            kind => self.activate(kind, cx),
        }
    }

    fn activate(&mut self, kind: RowKind, cx: &mut Context<Self>) {
        match kind {
            RowKind::Schema { name, .. } => self.toggle_schema(&name, cx),
            RowKind::Table { schema, table, .. } => self.toggle_table(&schema, &table.name, cx),
            RowKind::Column { column, .. } => cx.emit(SchemaTreeEvent::Insert(column.name)),
            RowKind::Group { key, .. } => self.toggle_group(key, cx),
            RowKind::Object { .. } | RowKind::Note { .. } => {}
        }
    }

    fn render_rows(&mut self, range: Range<usize>, window: &mut Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let rows = self.rows.get(range).map(<[TreeRow]>::to_vec).unwrap_or_default();
        let focused = self.focus.is_focused(window);
        let clearance = self.clearance.get(&self.scroll, rems(LIST_INSET.0 + BROWSE_INSET.0), window);
        rows.into_iter()
            .map(|row| {
                let selected = self.cursor.as_ref() == Some(&row.id);
                self.render_row(row, selected, focused && self.keyed && selected, clearance, cx)
            })
            .collect()
    }

    // A nested row sits inside its parent's indent, so its hover background starts there. `selected` marks the
    // cursor's row, and `clearance` moves a table's Browse button clear of the tree's bar.
    fn render_row(
        &self,
        row: TreeRow,
        selected: bool,
        ring: bool,
        clearance: Pixels,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let muted = theme.muted_foreground;
        let hover = theme.sidebar_accent;
        let icon = |name: Lucide| Icon::new(name).size(ICON_SM).text_color(muted);
        let depth = row.depth;
        let base = self.row_base(&row, selected, cx);
        let element = match row.kind {
            RowKind::Schema { name, expanded, count: tables, .. } => {
                let menu = self.schema_menu(name.clone(), cx);
                clickable(base, hover)
                    .child(chevron(expanded, ICON_SM))
                    .child(icon(Lucide::FolderOpen))
                    .child(div().flex_1().min_w_0().truncate().child(name.clone()))
                    .children(tables.map(|text| count_label(text, muted)))
                    .on_click(cx.listener(move |this, _, _, cx| this.toggle_schema(&name, cx)))
                    .context_menu(menu)
                    .into_any_element()
            }
            RowKind::Table { schema, table, expanded, .. } => {
                self.table_row(base, schema, table, expanded, (ring, clearance), cx)
            }
            RowKind::Column { column, schema, table, view } => self.column_row(base, column, schema, table, view, cx),
            RowKind::Group { key, expanded, count, .. } => clickable(base, hover)
                .text_size(TEXT_SM)
                .text_color(muted)
                .child(chevron(expanded, ICON_XS))
                .child(icon(group_icon(key.group)))
                .child(div().flex_1().min_w_0().truncate().child(t(cx, &format!("sidebar.group.{}", key.group.key()))))
                .children(count.map(|text| count_label(text, muted)))
                .on_click(cx.listener(move |this, _, _, cx| this.toggle_group(key.clone(), cx)))
                .into_any_element(),
            RowKind::Object { row, schema, table } => self.object_row(base, &row, schema, table, cx),
            RowKind::Note { text, spinner } => column_line(base)
                .text_color(muted)
                .when(spinner, |el| el.child(Spinner::new(ICON_XS)))
                .child(div().min_w_0().truncate().child(text))
                .into_any_element(),
        };
        let element = div().w_full().child(element).when(ring, |el| list_nav::ring(el, cx));
        // Each open parent's guide runs down from its chevron, past the rows it holds.
        let guide_left = |level: usize| rems(INDENT_REM * level as f32 + ROW_PADDING.0 + ICON_SM.0 / 2.);
        let guides = (0..depth)
            .map(|level| div().absolute().top_0().bottom_0().left(guide_left(level)).w(px(1.)).bg(theme.border));
        // Under the row's id too, as the row's context menu hides it from test lookups.
        div()
            .id(row.id)
            .relative()
            .w_full()
            .pl(rems(INDENT_REM * depth as f32))
            .children(guides)
            .child(element)
            .test_support()
            .into_any_element()
    }

    // The row's frame, which takes the cursor on a press.
    fn row_base(&self, row: &TreeRow, selected: bool, cx: &mut Context<Self>) -> Stateful<Div> {
        let accent = cx.theme().sidebar_accent;
        let row_id = row.id.clone();
        h_flex()
            .id(row.id.clone())
            .debug_selector(|| format!("tree:{}", scenario_id(&row.id, self.connection.as_ref())))
            .relative()
            .h(rems(ROW_HEIGHT_REM))
            .w_full()
            .px(ROW_PADDING)
            .gap(ROW_GAP)
            .rounded(RADIUS)
            .text_size(TEXT_BASE)
            .overflow_hidden()
            .when(selected, |el| el.bg(accent))
            .when(Self::focusable(row), |el| {
                // A right-click rings its row, as a key move does, so it's clear which one the menu is for.
                let (left, right) = (row_id.clone(), row_id);
                el.on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, window, cx| {
                        this.cursor = Some(left.clone());
                        this.keyed = false;
                        this.focus.focus(window, cx);
                        cx.notify();
                    }),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, _, window, cx| {
                        this.cursor = Some(right.clone());
                        this.keyed = true;
                        this.focus.focus(window, cx);
                        cx.notify();
                    }),
                )
            })
    }

    // `browse_at` is the keyboard ring and the bar clearance for the Browse button.
    fn table_row(
        &self,
        base: Stateful<Div>,
        schema: String,
        table: TableInfo,
        expanded: bool,
        (ring, clearance): (bool, Pixels),
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let muted = theme.muted_foreground;
        let mono = |el: Div| el.font_family(theme.mono_font_family.clone());
        let highlight = search_mark(theme.primary);
        let (relation_icon, relation_badge) = relation_look(&ObjectKind::for_relation(&table.kind));
        let size = self
            .connection
            .as_ref()
            .and_then(|c| schema::get(cx, &c.id)?.size(&schema, &table.name)?.bytes)
            .map(|size| bytes(cx, size));
        let active = self.active_table.as_ref().is_some_and(|active| {
            self.connection.as_ref().is_some_and(|c| c.id == active.connection_id)
                && active.schema == schema
                && active.table == table.name
        });
        let menu = self.table_menu(schema.clone(), table.clone(), cx);
        let name = table.name.clone();
        let (jitter_schema, jitter_name) = (schema.clone(), name.clone());
        let group = SharedString::from(format!("schema-table-{}-{}", schema, table.name));
        let browse = self.browse_action(&schema, &table.name, group.clone(), ring, clearance, cx);
        let drag = self.connection.as_ref().map(|c| TableDrag {
            connection_id: c.id.clone(),
            schema: schema.clone(),
            table: table.name.clone(),
        });
        clickable(base, theme.sidebar_accent)
            .group(group)
            .when_some(drag, |el, drag| el.on_drag(drag, |drag, _, _, cx| cx.new(|_| drag.clone())))
            .child(chevron(expanded, ICON_SM))
            .child(Icon::new(relation_icon).size(ICON_SM).text_color(if relation_badge.is_some() {
                theme.primary
            } else {
                muted
            }))
            .child(div().flex_1().min_w_0().truncate().child(marked(name.clone().into(), &self.needle, highlight)))
            .children(relation_badge.map(|key| form::badge(t(cx, key), theme.primary)))
            .children(size.map(|size| mono(div()).flex_none().text_size(TEXT_2XS).text_color(muted).child(size)))
            .when(active, |el| {
                el.child(
                    div()
                        .debug_selector(|| "open-table".into())
                        .flex_none()
                        .size(rems(0.462))
                        .rounded_full()
                        .bg(theme.primary),
                )
            })
            .child(browse)
            .on_click(cx.listener(move |this, _, _, cx| this.toggle_table(&schema, &name, cx)))
            // A press that slipped into a drag is still a click.
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _, _| this.press = Some(event.position)),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseUpEvent, _, cx| {
                    let near = this.press.take().is_some_and(|at| (event.position - at).magnitude() < 6.);
                    if near && cx.has_active_drag() {
                        this.toggle_table(&jitter_schema, &jitter_name, cx);
                    }
                }),
            )
            .context_menu(menu)
            .into_any_element()
    }

    fn column_row(
        &self,
        base: Stateful<Div>,
        column: ColumnInfo,
        schema: String,
        table: String,
        view: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let muted = theme.muted_foreground;
        let mono = |el: Div| el.font_family(theme.mono_font_family.clone());
        let highlight = search_mark(theme.primary);
        let menu = self.column_menu(schema, table, column.name.clone(), view, column.is_primary, cx);
        let tip = column.clone();
        let dialect = self.connection.as_ref().and_then(|c| c.driver.dialect());
        let icon_color = match (column.is_primary, column.is_foreign) {
            (true, _) => theme.warning,
            (false, true) => theme.primary,
            _ => muted,
        };
        column_line(clickable(base, theme.sidebar_accent))
            .child(Icon::new(column_icon(&column, dialect)).size(ICON_SM).text_color(icon_color))
            .child(mono(div()).flex_1().min_w_0().truncate().text_color(theme.foreground).child(marked(
                column.name.clone().into(),
                &self.needle,
                highlight,
            )))
            .child(mono(div()).flex_none().text_size(TEXT_2XS).text_color(muted).child(marked(
                type_label(&column, dialect).into(),
                type_needle(&column.name, &self.needle),
                highlight,
            )))
            .tooltip(move |window, cx| {
                let column = tip.clone();
                Tooltip::element(move |_, cx| column_tip(&column, cx)).build(window, cx)
            })
            .context_menu(menu)
            .into_any_element()
    }

    fn object_row(
        &self,
        base: Stateful<Div>,
        row: &ObjectRow,
        schema: String,
        table: Option<String>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let muted = theme.muted_foreground;
        let mono = |el: Div| el.font_family(theme.mono_font_family.clone());
        let menu = self.object_menu(row, schema, table, cx);
        let badge_color = match row.badge {
            Some(Badge::Pk) => theme.warning,
            Some(Badge::Fk) => theme.primary,
            Some(Badge::Unique) => theme.success,
            _ => muted,
        };
        // The group's row already shows its icon, and every index would say IDX, so neither repeats here.
        let shown_badge = row.badge.filter(|badge| *badge != Badge::Index);
        // The label starts with the name, which is all a search matches.
        let found = match_ranges(&row.object.name, &self.needle).into_iter().map(|at| (at, search_mark(theme.primary)));
        let label = StyledText::new(row.label.clone()).with_highlights(found);
        let routine = is_routine(&row.object.kind).then(|| row.object.clone());
        column_line(base)
            .hover(|s| s.bg(theme.sidebar_accent))
            .when_some(routine, |el, object| {
                el.on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                    if event.click_count() >= 2 {
                        this.open_routine(object.clone(), window, cx);
                    }
                }))
            })
            .child(mono(div()).flex_shrink_0().max_w(relative(0.7)).truncate().child(label))
            .children(shown_badge.map(|b| form::badge(t(cx, &format!("sidebar.badge.{}", b.key())), badge_color)))
            .child(
                mono(div())
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(TEXT_2XS)
                    .text_color(muted)
                    .child(row.detail.clone()),
            )
            .context_menu(menu)
            .into_any_element()
    }

    // Sits over the row's end on a gradient that fades out the truncated name.
    // Shown on hover or with the keyboard ring.
    fn browse_action(
        &self,
        schema: &str,
        table: &str,
        group: SharedString,
        ring: bool,
        clearance: Pixels,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let (hover, elevated) = (theme.sidebar_accent, theme.secondary);
        let (muted, foreground) = (theme.muted_foreground, theme.foreground);
        let id = SharedString::from(format!("browse-{schema}-{table}"));
        let action_group = SharedString::from(format!("{id}-action"));
        let (browse_schema, browse_table) = (schema.to_string(), table.to_string());
        h_flex()
            .absolute()
            .right(BROWSE_INSET)
            .pr(clearance)
            .top_0()
            .bottom_0()
            .invisible()
            .group_hover(group, |style| style.visible())
            .when(ring, |el| el.visible())
            .child(div().w(rems(1.231)).h(rems(1.385)).bg(linear_gradient(
                90.,
                linear_color_stop(hover.opacity(0.), 0.),
                linear_color_stop(hover, 1.),
            )))
            .child(
                div()
                    .id(id)
                    .group(action_group.clone())
                    .debug_selector(|| format!("browse-{schema}-{table}"))
                    .flex()
                    .items_center()
                    .justify_center()
                    .py(rems(0.231))
                    .px(rems(0.308))
                    .rounded(RADIUS_SM)
                    .bg(hover)
                    .hover(|style| style.bg(elevated))
                    .child(
                        svg()
                            .path(Lucide::Eye.path())
                            .size(ICON_XS)
                            .text_color(muted)
                            .group_hover(action_group, |style| style.text_color(foreground)),
                    )
                    .tooltip({
                        let hint = t(cx, "sidebar.browseData");
                        move |window, cx| Tooltip::new(hint.clone()).build(window, cx)
                    })
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.stop_propagation();
                        cx.emit(SchemaTreeEvent::Browse { schema: browse_schema.clone(), table: browse_table.clone() });
                    }))
                    .test_support(),
            )
    }

    fn filter_bar(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let enabled = self.connected(cx);
        let loading = self.connection.as_ref().is_some_and(|c| schema::get(cx, &c.id).is_some_and(|d| d.loading()));
        let field = div()
            .debug_selector(|| "schema-search".into())
            .child(form::search_input(&self.search, window, cx).cleanable(true).disabled(!enabled));
        form::filter_bar(field)
            .child(
                form::filter_button("refresh-schema", Icon::new(Lucide::RefreshCw))
                    .debug_selector(|| "refresh-schema".into())
                    .tooltip(t(cx, "sidebar.refreshSchema"))
                    .disabled(self.connection.is_none() || loading)
                    .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
            )
            .child(self.options_menu(enabled, cx))
    }

    fn options_menu(&self, enabled: bool, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let this = cx.entity().downgrade();
        let writable = self.writable();
        let driver = self.connection.as_ref().map(|c| c.driver.clone()).unwrap_or_default();
        let server_views = views(&driver, ViewScope::Server).next().is_some();
        let filtered = self.connection.as_ref().is_some_and(|c| c.schema_filter.enabled);
        let button = form::options_button("schema-options", t(cx, "sidebar.schemaOptions")).disabled(!enabled);
        form::sidebar_menu(button, move |menu, window, cx| {
            let (collapse, import, views_for, filter) = (this.clone(), this.clone(), this.clone(), this.clone());
            let (open, hidden) = this.upgrade().map_or((false, false), |tree| {
                let tree = tree.read(cx);
                (tree.has_open(cx), tree.filtered_out(cx))
            });
            let driver = driver.clone();
            menu.item(
                PopupMenuItem::new(t(cx, "sidebar.collapseAll"))
                    .icon(Icon::new(Lucide::ChevronsDownUp))
                    .disabled(!open)
                    .on_click(move |_, _, cx| {
                        let _ = collapse.update(cx, |tree, cx| tree.collapse_all(cx));
                    }),
            )
            .separator()
            .item(
                PopupMenuItem::new(t(cx, "sidebar.importData"))
                    .icon(Icon::new(Lucide::Upload))
                    .disabled(!writable || hidden)
                    .on_click(move |_, window, cx| {
                        let _ = import.update(cx, |tree, cx| tree.import_default(window, cx));
                    }),
            )
            .item(
                PopupMenuItem::new(t(cx, "sidebar.filterSchemas"))
                    .icon(Icon::new(Lucide::Funnel))
                    .checked(filtered)
                    .on_click(move |_, _, cx| {
                        let _ = filter.update(cx, |_, cx| cx.emit(SchemaTreeEvent::EditSchemaFilter));
                    }),
            )
            .when(server_views, |menu| {
                let label = t(cx, "sidebar.serverViews");
                menu.submenu_with_icon(Some(Icon::new(Lucide::Activity)), label, window, cx, move |menu, _, cx| {
                    Self::view_items(menu, &views_for, &driver, None, cx)
                })
            })
        })
    }

    // A failed connect names the connection and offers Connect again, in place of the Not connected page. A schema
    // that failed to load keeps what the tree has under the card.
    fn error_card(&self, conn: &ConnectionConfig, connected: bool, cx: &mut Context<Self>) -> Option<Div> {
        let error = self.error.clone()?;
        let theme = cx.theme();
        let title = match connected {
            true => t(cx, "sidebar.schemaFailed"),
            false => t_with(cx, "sidebar.connectFailed", &[("name", &conn.name)]),
        };
        let copy_text = error.clone();
        let card = form::alert(theme.danger)
            .debug_selector(|| "schema-error".into())
            .flex()
            .flex_col()
            .mx(LIST_INSET)
            .mb(rems(0.308))
            .gap(rems(0.308))
            .child(
                h_flex()
                    .gap(rems(0.462))
                    .text_size(TEXT_XS)
                    .child(Icon::new(Lucide::CircleAlert).size(ICON_XS).text_color(theme.danger))
                    .child(div().flex_1().min_w_0().font_semibold().child(title))
                    .child(
                        Button::new("copy-schema-error")
                            .ghost()
                            .tool_icon(Icon::new(Lucide::Copy), ICON_XS)
                            .tooltip(t(cx, "common.copy"))
                            .on_click(move |_, _, cx| {
                                Self::copy(copy_text.clone(), t(cx, "toast.copiedClipboard"), cx)
                            }),
                    ),
            )
            .child(div().text_size(TEXT_XS).text_color(theme.muted_foreground).child(unbroken_paths(&error)));
        Some(card.when(!connected, |el| {
            el.child(
                h_flex().mt(rems(0.308)).child(
                    Button::new("connect")
                        .large_with_icon(Icon::new(Lucide::Plug), t(cx, "sidebar.connectButton"))
                        .disabled(self.connecting())
                        .on_click(cx.listener(|this, _, _, cx| this.connect(cx))),
                ),
            )
        }))
    }

    fn message(&self, icon: Option<Lucide>, text: SharedString, cx: &App) -> Div {
        form::empty_state(icon.map(Icon::new), text, cx)
    }
}

// A line may break between a drive's colon and the backslash after it, which splits a path at "C:". A word joiner
// there keeps the path whole.
fn unbroken_paths(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let (mut before, mut last) = (None, None);
    for c in text.chars() {
        if c == '\\' && last == Some(':') && before.is_some_and(|d: char| d.is_ascii_alphabetic()) {
            out.push('\u{2060}');
        }
        out.push(c);
        (before, last) = (last, Some(c));
    }
    out
}

fn note(parent: &str, depth: usize, text: SharedString, spinner: bool) -> TreeRow {
    TreeRow { id: format!("n:{parent}").into(), depth, kind: RowKind::Note { text, spinner } }
}

// Tooltip lines: FK target, NOT NULL and default as the hover card words them, auto-generated or computed, and
// enum values.
fn column_details(column: &ColumnInfo, cx: &App) -> Vec<String> {
    let labels = cx.global::<I18n>().sql_labels();
    let flag = |on: bool, key: &str| if on { t(cx, key).to_string() } else { String::new() };
    let mut lines = vec![hover_card::joined([
        hover_card::column_note(column, &labels, cx),
        flag(column.is_identity, "sidebar.columnTip.identity"),
        flag(column.is_computed, "sidebar.columnTip.computed"),
    ])];
    if !column.enum_values.is_empty() {
        let mut values = column.enum_values.iter().take(TIP_VALUES).map(String::as_str).collect::<Vec<_>>().join(", ");
        if column.enum_values.len() > TIP_VALUES {
            values.push_str(", …");
        }
        lines.push(t_with(cx, "sidebar.columnTip.values", &[("values", &values)]).to_string());
    }
    lines.retain(|line| !line.is_empty());
    lines
}

// Full name and type, which the row may truncate, then the details.
fn column_tip(column: &ColumnInfo, cx: &App) -> Div {
    let theme = cx.theme();
    v_flex()
        .py(rems(0.231))
        .gap(rems(0.154))
        .child(
            h_flex()
                .gap(rems(0.462))
                .font_family(theme.mono_font_family.clone())
                .child(div().font_semibold().child(column.name.clone()))
                .child(div().text_color(theme.muted_foreground).child(column.data_type.clone())),
        )
        .children(
            column_details(column, cx)
                .into_iter()
                .map(|line| div().text_size(TEXT_XS).text_color(theme.muted_foreground).child(line)),
        )
}

// Color and tint only, as the suggestion list marks matches. A heavier weight inside a name reads as another font.
// Every chevron takes the larger one's width, so the indent guides run under their centres.
fn chevron(open: bool, size: Rems) -> Div {
    h_flex()
        .flex_none()
        .w(ICON_SM)
        .justify_center()
        .child(Icon::new(if open { IconName::ChevronDown } else { IconName::ChevronRight }).size(size))
}

fn clickable(el: Stateful<Div>, hover: Hsla) -> Stateful<Div> {
    el.cursor_pointer().hover(|s| s.bg(hover))
}

fn column_line(el: Stateful<Div>) -> Stateful<Div> {
    el.text_size(TEXT_SM).gap(rems(0.462))
}

fn count_label(text: String, muted: Hsla) -> Div {
    div().flex_none().text_size(TEXT_2XS).text_color(muted).child(text)
}

// A search marks what it matched in names and types, so the rows it keeps read as they do unsearched.
fn marked(text: SharedString, needle: &str, highlight: HighlightStyle) -> StyledText {
    let ranges = match_ranges(&text, needle);
    StyledText::new(text).with_highlights(ranges.into_iter().map(|range| (range, highlight)))
}

fn search_mark(color: Hsla) -> HighlightStyle {
    HighlightStyle { color: Some(color), background_color: Some(color.opacity(TINT)), ..Default::default() }
}

// Each place a search's needle shows up in `text`, as byte ranges of `text`. The needle comes lowercased, and a
// letter can lowercase to more bytes, so each lowercased byte keeps the span of the letter it came from.
fn match_ranges(text: &str, needle: &str) -> Vec<Range<usize>> {
    if needle.is_empty() {
        return Vec::new();
    }
    let (mut lower, mut spans) = (String::with_capacity(text.len()), Vec::with_capacity(text.len()));
    for (at, letter) in text.char_indices() {
        for lowered in letter.to_lowercase() {
            lower.push(lowered);
            spans.extend(std::iter::repeat_n(at..at + letter.len_utf8(), lowered.len_utf8()));
        }
    }
    lower.match_indices(needle).map(|(at, found)| spans[at].start..spans[at + found.len() - 1].end).collect()
}

// What a column's type is marked with: the needle, unless its name already shows why the column is listed.
fn type_needle<'a>(name: &str, needle: &'a str) -> &'a str {
    if match_ranges(name, needle).is_empty() { needle } else { "" }
}

// Keys look as they do in the ER diagram and the grid's headers: a gold key, a blue link. Other columns show what
// their type holds, or a list when they take their values from a fixed one.
fn column_icon(column: &ColumnInfo, dialect: Option<SqlDialect>) -> Lucide {
    if column.is_primary {
        return Lucide::KeyRound;
    }
    if column.is_foreign {
        return Lucide::Link;
    }
    if !column.enum_values.is_empty() {
        return Lucide::List;
    }
    match type_family(dialect, &column.data_type) {
        TypeFamily::Number => Lucide::Hash,
        TypeFamily::Text => Lucide::CaseSensitive,
        TypeFamily::Boolean => Lucide::ToggleLeft,
        TypeFamily::Date => Lucide::Calendar,
        TypeFamily::Time => Lucide::Clock,
        TypeFamily::DateTime => Lucide::CalendarClock,
        TypeFamily::Json => Lucide::Braces,
        TypeFamily::Uuid => Lucide::FingerprintPattern,
        TypeFamily::Binary => Lucide::Binary,
        TypeFamily::Array => Lucide::Brackets,
        TypeFamily::Enum => Lucide::List,
        TypeFamily::Other => Lucide::Columns3,
    }
}

// A nullable column's type ends in `?`, unless the type says so itself, as ClickHouse's Nullable(…) does.
fn type_label(column: &ColumnInfo, dialect: Option<SqlDialect>) -> String {
    let shown = display_type(dialect, &column.data_type);
    if column.is_nullable && !shown.contains("Nullable(") { format!("{shown}?") } else { shown }
}

// A materialized view stores its rows, so it doesn't pass for a view.
fn relation_look(kind: &ObjectKind) -> (Lucide, Option<&'static str>) {
    match kind {
        ObjectKind::View => (Lucide::View, Some("sidebar.badge.view")),
        ObjectKind::MaterializedView => (Lucide::Layers, Some("sidebar.badge.matview")),
        _ => (Lucide::Table2, None),
    }
}

// Indexes don't take `#`, which marks number columns.
fn group_icon(group: Group) -> Lucide {
    match group {
        Group::Indexes => Lucide::ListTree,
        Group::Constraints => Lucide::KeyRound,
        Group::Triggers => Lucide::Zap,
        Group::Functions => Lucide::SquareFunction,
        Group::Procedures => Lucide::SquareTerminal,
    }
}

fn is_routine(kind: &ObjectKind) -> bool {
    matches!(kind, ObjectKind::Function | ObjectKind::Procedure)
}

// Edit opens a function or procedure as a script that replaces it.
#[derive(Clone, Copy, PartialEq)]
enum DdlUse {
    Copy,
    Open,
    Edit,
}

impl Render for SchemaTree {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(conn) = self.connection.clone() else {
            return v_flex().size_full().child(self.message(
                Some(Lucide::Database),
                t(cx, "sidebar.addConnectionFirst"),
                cx,
            ));
        };
        let data = schema::get(cx, &conn.id);
        let loading = data.is_some_and(|d| d.loading());
        let schemas_empty = data.and_then(|d| d.schemas()).is_some_and(<[_]>::is_empty);
        let all_filtered = self.filtered_out(cx);
        let connected = self.connected(cx);
        let body = if loading {
            form::loading_state(t(cx, "sidebar.loadingSchemasTables"), cx).into_any_element()
        } else if !connected {
            match self.error_card(&conn, false, cx) {
                Some(card) => card.into_any_element(),
                None => self
                    .message(Some(Lucide::Plug), t(cx, "sidebar.notConnected"), cx)
                    .child(
                        Button::new("connect")
                            .primary()
                            .large_with_icon(Icon::new(Lucide::Plug), t(cx, "sidebar.connectButton"))
                            .disabled(self.connecting())
                            .on_click(cx.listener(|this, _, _, cx| this.connect(cx))),
                    )
                    .into_any_element(),
            }
        } else if schemas_empty && self.error.is_none() {
            self.message(None, t(cx, "sidebar.noSchemasRefresh"), cx).into_any_element()
        } else if all_filtered {
            self.message(Some(Lucide::Funnel), t(cx, "sidebar.schemasFiltered"), cx).into_any_element()
        } else if self.rows.is_empty() && !self.needle.is_empty() {
            self.message(None, t(cx, "sidebar.noMatches"), cx).into_any_element()
        } else {
            div()
                .key_context(CONTEXT)
                .track_focus(&self.focus)
                .relative()
                .size_full()
                .on_action(cx.listener(|this, _: &CursorUp, _, cx| this.move_cursor(-1, cx)))
                .on_action(cx.listener(|this, _: &CursorDown, _, cx| this.move_cursor(1, cx)))
                .on_action(cx.listener(|this, _: &CursorFirst, _, cx| this.move_cursor(isize::MIN, cx)))
                .on_action(cx.listener(|this, _: &CursorLast, _, cx| this.move_cursor(isize::MAX, cx)))
                .on_action(cx.listener(|this, _: &ActivateRow, window, cx| this.activate_cursor(window, cx)))
                .on_action(cx.listener(|this, _: &CollapseRow, _, cx| this.collapse_cursor(cx)))
                .on_action(cx.listener(|this, _: &ExpandRow, _, cx| this.expand_cursor(cx)))
                .child(
                    uniform_list("schema-tree", self.rows.len(), cx.processor(Self::render_rows))
                        .debug_selector(|| "schema-tree".into())
                        .track_scroll(&self.scroll)
                        .size_full()
                        .px(LIST_INSET)
                        .pb(LIST_INSET),
                )
                .on_prepaint(self.clearance.watch(self.scroll.clone()))
                .hover_scrollbar(&self.scroll, ScrollbarAxis::Vertical)
                .into_any_element()
        };
        v_flex()
            .size_full()
            .child(self.filter_bar(window, cx))
            .children(connected.then(|| self.error_card(&conn, true, cx)).flatten())
            .child(div().flex_1().min_h_0().child(body))
    }
}

// Strips the connection id that group and object row ids carry.
fn scenario_id(id: &str, connection: Option<&ConnectionConfig>) -> String {
    connection.map_or_else(|| id.to_string(), |c| id.replacen(&format!("{}:", c.id), "", 1))
}

#[cfg(any(test, feature = "snapshot"))]
impl SchemaTree {
    #[cfg(feature = "snapshot")]
    pub(crate) fn loading(&self) -> bool {
        self.rows.iter().any(|row| matches!(row.kind, RowKind::Note { spinner: true, .. }))
    }

    // Each row as (scenario id, label, extra), where extra is the kind, badge or count.
    pub(crate) fn listed(&self) -> Vec<(String, String, String)> {
        self.rows
            .iter()
            .map(|row| {
                let (label, extra) = match &row.kind {
                    RowKind::Schema { name, .. } => (name.clone(), String::new()),
                    RowKind::Table { table, .. } => (table.name.clone(), table.kind.clone()),
                    RowKind::Column { column, .. } => (column.name.clone(), column.data_type.clone()),
                    RowKind::Group { key, count, .. } => {
                        (key.group.key().to_string(), count.clone().unwrap_or_default())
                    }
                    RowKind::Object { row, .. } => {
                        (row.label.clone(), format!("{} {}", row.badge.map_or("", |b| b.key()), row.detail))
                    }
                    RowKind::Note { text, .. } => (text.to_string(), "note".into()),
                };
                (scenario_id(&row.id, self.connection.as_ref()), label, extra)
            })
            .collect()
    }
}

#[cfg(test)]
impl SchemaTree {
    pub(crate) fn says_no_matches(&self) -> bool {
        self.rows.is_empty() && !self.needle.is_empty()
    }

    pub(crate) fn says_all_filtered(&self, cx: &App) -> bool {
        self.filtered_out(cx)
    }

    #[cfg(feature = "e2e")]
    pub(crate) fn reveal(&mut self, id: &str, cx: &mut Context<Self>) {
        let connection = self.connection.as_ref();
        if let Some(ix) = self.rows.iter().position(|row| scenario_id(&row.id, connection) == id) {
            self.scroll.scroll_to_item(ix, ScrollStrategy::Nearest);
            cx.notify();
        }
    }
}

// For the README screenshots.
#[cfg(feature = "snapshot")]
impl SchemaTree {
    pub(crate) fn search_for(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.search.update(cx, |search, cx| search.replace_all(text.to_string(), window, cx));
    }

    pub(crate) fn expand_group(&mut self, schema: &str, table: &str, group: Group, cx: &mut Context<Self>) {
        let Some(conn) = &self.connection else { return };
        let key = GroupKey::table(schema, table, group);
        if !self.trees.get(&conn.id).is_some_and(|t| t.open_groups.contains(&key)) {
            self.toggle_group(key, cx);
        }
    }

    pub(crate) fn open_table_ddl(&mut self, schema: &str, table: &str, window: &mut Window, cx: &mut Context<Self>) {
        let object =
            ObjectRef { schema: schema.into(), name: table.into(), kind: ObjectKind::Table, ..Default::default() };
        self.with_ddl(object, DdlUse::Open, window, cx);
    }

    pub(crate) fn import_into(&mut self, schema: &str, table: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.import(schema.to_string(), Some(table.to_string()), window, cx);
    }

    // The element id of the row with this scenario id, such as `t:public.users`.
    pub(crate) fn row_id(&self, scenario: &str) -> Option<SharedString> {
        let connection = self.connection.as_ref();
        let row = self.rows.iter().find(|row| scenario_id(&row.id, connection) == scenario)?;
        Some(row.id.clone())
    }
}

#[cfg(test)]
mod tests;
