use std::time::{Duration, Instant};

use std::cell::Cell;
use std::collections::{HashSet, VecDeque};
use std::rc::Rc;

use barsql_app::{
    AppEvent, BuilderRef, DiagramRef, EditorSession, EditorTab, StructureRef, TableViewRef, Unsaved, is_sqlite_file,
    sqlite_file_payload,
};
use barsql_core::capabilities::DefaultSchema;
use barsql_core::config::path_parts;
use barsql_core::{ConnectionConfig, DriverType, SavedQuery, scope};
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::menu::{AppMenuBar, ContextMenuExt, PopupMenu, PopupMenuItem};
use gpui_kit::component::resizable::{ResizableState, h_resizable, resizable_panel};
use gpui_kit::component::scroll::Scrollbar;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme, Icon, IconName, Root, Sizable, StyledExt, TitleBar, WindowExt, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::actions::*;
use crate::assets::{LOGO, engine_icon, vector_img};
use crate::connections_panel::{DisconnectGuard, connection_detail, parse_color};
use crate::dialogs::{self, Confirm};
use crate::er_diagram::{self, ErDiagram};
use crate::form::LargeButton as _;
use crate::grid::{Grid, GridEvent, RowRef};
use crate::i18n::{I18n, t, t_count, t_with};
use crate::import_dialog::TableImported;
use crate::json_panel::{JsonPanel, JsonPanelEvent, RowSource};
use crate::query_tab::{QueryTab, QueryTabEvent, TxnState, new_tab_id};
use crate::quick_search::{self, QuickSearchDialog, TabEntry, Target};
use crate::relative_time::format_relative_time;
use crate::schema_actions::{self, Applied, Change, Guard};
use crate::schema_tree::{ActiveTable, TableChange};
use crate::scrollbars;
use crate::sidebar::{Sidebar, SidebarEvent};
use crate::state::{self, set_setting, set_setting_bool, set_setting_json, setting_bool};
use crate::status_bar::{self, AiAccess, StatusAction, StatusActions, StatusBarState, StatusConnection, server};
use crate::structure_tab::{StructureTab, StructureTabEvent};
use crate::table_tab::{TableTab, TableTabEvent};
use crate::theme::ThemeChoice;
use crate::toast;
use crate::tokens::{
    DOT_SM, ICON_MD, ICON_XL, ICON_XS, RADIUS, RADIUS_LG, TEXT_LG, TEXT_MD, TEXT_SM, TEXT_XS, TOP_BAR,
};
use crate::window_state::{self, WindowMode, WindowState};
use crate::{
    LaunchOptions, about_dialog, command_palette, connection_dialog, context_menu, file_dialogs, form, grid,
    saved_queries, schema, screenshots, shortcuts, shortcuts_dialog, theme, theme_files, theme_picker, tips_dialog,
    title_bar, update_dialog,
};

#[cfg(test)]
pub(crate) use closing::QuitRequests;
pub use closing::quit;
pub(crate) use closing::{RunningImports, before_quit, quit_now};

const SIDEBAR_OPEN_KEY: &str = "barsql-sidebar-open";
const JSON_OPEN_KEY: &str = "barsql-json-open";
const SIDEBAR_WIDTH_KEY: &str = "barsql-sidebar-w";
const JSON_WIDTH_KEY: &str = "barsql-json-w";
// Default and least widths; the most leaves the editor CENTER_MIN.
const SIDEBAR_WIDTHS: (f32, f32) = (280., 200.);
const JSON_WIDTHS: (f32, f32) = (320., 220.);
// Below this the JSON viewer steps aside until the window widens again.
const CENTER_MIN: f32 = 400.;
const CLOSED_TABS_LIMIT: usize = 10;
const RECENT_CONNECTIONS: usize = 5;
const SESSION_SAVE_DEBOUNCE: Duration = Duration::from_secs(1);
const SESSION_SAVE_MAX_WAIT: Duration = Duration::from_secs(10);

#[derive(Clone, PartialEq)]
enum TabView {
    Query(Entity<QueryTab>),
    Table(Entity<TableTab>),
    Diagram(Entity<ErDiagram>),
    Structure(Entity<StructureTab>),
}

impl TabView {
    fn query(&self) -> Option<&Entity<QueryTab>> {
        match self {
            Self::Query(tab) => Some(tab),
            Self::Table(_) | Self::Diagram(_) | Self::Structure(_) => None,
        }
    }

    fn table(&self) -> Option<&Entity<TableTab>> {
        match self {
            Self::Table(tab) => Some(tab),
            Self::Query(_) | Self::Diagram(_) | Self::Structure(_) => None,
        }
    }

    fn diagram(&self) -> Option<&Entity<ErDiagram>> {
        match self {
            Self::Diagram(tab) => Some(tab),
            Self::Query(_) | Self::Table(_) | Self::Structure(_) => None,
        }
    }

    fn structure(&self) -> Option<&Entity<StructureTab>> {
        match self {
            Self::Structure(tab) => Some(tab),
            Self::Query(_) | Self::Table(_) | Self::Diagram(_) => None,
        }
    }

    // A query tab with SQL to edit, not a builder.
    fn editor(&self, cx: &App) -> Option<&Entity<QueryTab>> {
        self.query().filter(|tab| !tab.read(cx).is_builder())
    }

    // The connection's unsaved SQL tab.
    fn plain_query(&self, connection_id: &str, cx: &App) -> Option<&Entity<QueryTab>> {
        self.editor(cx).filter(|tab| {
            let tab = tab.read(cx);
            tab.connection.id == connection_id && tab.saved_query_id().is_empty()
        })
    }

    fn id<'a>(&self, cx: &'a App) -> &'a str {
        match self {
            Self::Query(tab) => &tab.read(cx).id,
            Self::Table(tab) => &tab.read(cx).id,
            Self::Diagram(tab) => &tab.read(cx).id,
            Self::Structure(tab) => &tab.read(cx).id,
        }
    }

    fn entity_id(&self) -> EntityId {
        match self {
            Self::Query(tab) => tab.entity_id(),
            Self::Table(tab) => tab.entity_id(),
            Self::Diagram(tab) => tab.entity_id(),
            Self::Structure(tab) => tab.entity_id(),
        }
    }

    fn title(&self, cx: &App) -> SharedString {
        match self {
            Self::Query(tab) => tab.read(cx).title.clone(),
            Self::Table(tab) => tab.read(cx).title.clone(),
            Self::Diagram(tab) => tab.read(cx).title(cx),
            Self::Structure(tab) => tab.read(cx).title(cx),
        }
    }

    fn connection<'a>(&self, cx: &'a App) -> &'a ConnectionConfig {
        match self {
            Self::Query(tab) => &tab.read(cx).connection,
            Self::Table(tab) => &tab.read(cx).connection,
            Self::Diagram(tab) => &tab.read(cx).connection,
            Self::Structure(tab) => &tab.read(cx).connection,
        }
    }

    fn set_connection(&self, connection: ConnectionConfig, cx: &mut App) {
        match self {
            Self::Query(tab) => tab.update(cx, |tab, cx| tab.set_connection(connection, cx)),
            Self::Table(tab) => tab.update(cx, |tab, cx| tab.set_connection(connection, cx)),
            Self::Diagram(tab) => tab.update(cx, |tab, cx| tab.set_connection(connection, cx)),
            Self::Structure(tab) => tab.update(cx, |tab, cx| tab.set_connection(connection, cx)),
        }
    }

    fn stored(&self, cx: &App) -> EditorTab {
        match self {
            Self::Query(tab) => tab.read(cx).stored(cx),
            Self::Table(tab) => tab.read(cx).stored(cx),
            Self::Diagram(tab) => tab.read(cx).stored(cx),
            Self::Structure(tab) => tab.read(cx).stored(cx),
        }
    }

    // A new table's Structure tab has nothing to come back to, so the session and Reopen leave it out.
    fn persisted(&self, cx: &App) -> bool {
        match self {
            Self::Structure(tab) => tab.read(cx).persisted(),
            Self::Query(_) | Self::Table(_) | Self::Diagram(_) => true,
        }
    }

    fn is_dirty(&self, cx: &App) -> bool {
        self.query().is_some_and(|tab| tab.read(cx).is_dirty(cx))
    }

    // Structure changes and unsaved result or table edits live only in the tab, so closing it loses them.
    fn holds_draft(&self, cx: &App) -> bool {
        match self {
            Self::Structure(tab) => tab.read(cx).has_changes(),
            Self::Query(tab) => tab.read(cx).has_result_edits(cx),
            Self::Table(tab) => tab.read(cx).has_pending(),
            Self::Diagram(_) => false,
        }
    }

    fn focus(&self, window: &mut Window, cx: &mut App) {
        match self {
            Self::Query(tab) => tab.update(cx, |tab, cx| tab.focus_editor(window, cx)),
            Self::Table(tab) => tab.update(cx, |tab, cx| tab.focus(window, cx)),
            Self::Diagram(tab) => tab.update(cx, |tab, cx| tab.focus(window, cx)),
            Self::Structure(tab) => tab.update(cx, |tab, cx| tab.focus(window, cx)),
        }
    }

    fn focused_row(&self, cx: &App) -> Option<RowRef> {
        match self {
            Self::Query(tab) => tab.read(cx).focused_row(cx),
            Self::Table(tab) => tab.read(cx).focused_row(cx),
            Self::Diagram(_) | Self::Structure(_) => None,
        }
    }

    fn shown_grid(&self, cx: &App) -> Option<Entity<Grid>> {
        match self {
            Self::Query(tab) => tab.read(cx).shown_grid(cx),
            Self::Table(tab) => Some(tab.read(cx).grid()),
            Self::Diagram(_) | Self::Structure(_) => None,
        }
    }

    fn icon(&self, cx: &App) -> Lucide {
        match self {
            Self::Query(tab) if tab.read(cx).is_builder() => Lucide::Blocks,
            Self::Query(tab) if tab.read(cx).saved_query_id().is_empty() => Lucide::File,
            Self::Query(tab) if saved_queries::folder_of(tab.read(cx).saved_query_id()).is_some() => Lucide::Users,
            Self::Query(_) => Lucide::Bookmark,
            Self::Table(tab) => {
                let tab = tab.read(cx);
                if schema::is_view(&tab.connection.id, &tab.schema, &tab.table, cx) {
                    Lucide::View
                } else {
                    Lucide::Table2
                }
            }
            Self::Diagram(_) => Lucide::Workflow,
            Self::Structure(_) => Lucide::Columns3,
        }
    }

    fn quick_entry(&self, cx: &App) -> TabEntry {
        let (table, saved_query_id) = match self {
            Self::Query(tab) => (None, tab.read(cx).saved_query_id().to_string()),
            Self::Table(tab) => {
                let tab = tab.read(cx);
                (Some((tab.schema.clone(), tab.table.clone())), String::new())
            }
            // A Structure tab isn't its table's data, which quick search still offers.
            Self::Diagram(_) | Self::Structure(_) => (None, String::new()),
        };
        TabEntry {
            id: self.id(cx).to_string(),
            title: self.title(cx).to_string(),
            connection_id: self.connection(cx).id.clone(),
            icon: self.icon(cx),
            table,
            saved_query_id,
        }
    }

    fn view(&self) -> AnyView {
        match self {
            Self::Query(tab) => tab.clone().into(),
            Self::Table(tab) => tab.clone().into(),
            Self::Diagram(tab) => tab.clone().into(),
            Self::Structure(tab) => tab.clone().into(),
        }
    }
}

struct SidePanels {
    sidebar_open: bool,
    sidebar_width: Pixels,
    json_open: bool,
    json_width: Pixels,
    // The window width the panels last laid out at, and the side panels' widths then.
    laid_out_at: Pixels,
    drawn: (Pixels, Pixels),
}

struct OpenTab {
    view: TabView,
    pinned: bool,
    _subscriptions: Vec<Subscription>,
}

pub struct Workspace {
    sidebar: Entity<Sidebar>,
    menu_bar: Option<Entity<AppMenuBar>>,
    context_menu: Entity<context_menu::Overlay>,
    panels: Entity<ResizableState>,
    json_panel: Entity<JsonPanel>,
    side: SidePanels,
    window_state: Option<WindowState>,
    window_save: Task<()>,
    focus: FocusHandle,
    // Whether the active tab's grid, not its editor, had the focus last. The status bar keeps speaking for it while
    // the focus is elsewhere, like in the bar's own popup.
    grid_context: Cell<Option<(EntityId, bool)>>,
    tabs: Vec<OpenTab>,
    active: usize,
    tab_scroll: ScrollHandle,
    hovered_close: Option<usize>,
    closed: Vec<EditorTab>,
    // The tab and SQL a history entry last opened, so the next entry can take its place.
    history_shown: Option<(String, String)>,
    // Tabs whose connection is gone. Saving puts them back at their old index.
    kept: Vec<(usize, EditorTab)>,
    saved: Option<EditorSession>,
    save_task: Task<()>,
    save_due: Option<Instant>,
    // Restored diagram and structure tabs load when first activated.
    restoring: bool,
    unloaded: HashSet<EntityId>,
    // Focused while the quit confirmation shows.
    quit_dialog: Option<WeakFocusHandle>,
    // Tabs holding changes that closing them would lose.
    drafts: HashSet<EntityId>,
    // Redraws the status bar's update chip as a download moves, with its dialog closed.
    update_watch: Option<Subscription>,
    _subscriptions: Vec<Subscription>,
    _app_events: Task<()>,
}

pub fn open(options: LaunchOptions, cx: &mut App) {
    // Screenshot runs start at 80% of the screen, hidden, and leave the saved window state alone.
    let track = !options.unattended();
    let saved = if track { window_state::load(cx) } else { Some(WindowState::default()) };
    let bounds = window_state::initial_bounds(saved.as_ref(), cx);
    let window_options = WindowOptions {
        titlebar: Some(TitlebarOptions { title: Some("BarSQL".into()), ..TitleBar::title_bar_options() }),
        window_bounds: Some(bounds),
        window_min_size: Some(size(px(window_state::MIN_WIDTH as f32), px(window_state::MIN_HEIGHT as f32))),
        display_id: cx.primary_display().map(|display| display.id()),
        app_id: Some("BarSQL".into()),
        // Unattended runs render offscreen, so their window never shows and nothing on screen reaches it.
        show: track,
        focus: track,
        ..TitleBar::window_options()
    };
    cx.spawn(async move |cx| {
        let panel = options.snapshot_panel.clone();
        let window = cx
            .open_window(window_options, move |window, cx| {
                window.set_rem_size(px(theme::zoom(cx)));
                window.set_background_appearance(theme::window_background(cx));
                let view = cx.new(|cx| Workspace::new(window, cx));
                if track {
                    view.update(cx, |workspace, cx| workspace.track_window(saved, window, cx));
                }
                cx.new(|cx| Root::new(view, window, cx))
            })
            .await;
        let after = window.as_ref().ok().and_then(|window| {
            let after = window.update(cx, |root, window, cx| {
                let view = root.view().clone().downcast::<Workspace>().ok()?;
                snapshot::after_open(panel.as_deref(), &view, window, cx)
            });
            after.ok().flatten()
        });
        // On Windows GPUI maximises the window inside open_window, before it listens for resizes, so its layout would
        // stay at the restore size.
        if cfg!(target_os = "windows")
            && let Ok(window) = window
        {
            let _ = window.update(cx, |_, window, cx| window.bounds_changed(cx));
        }
        if track && let Ok(window) = window {
            let _ = window.update(cx, |root, window, cx| {
                if let Some((file_path, name)) = state::bar(cx).take_pending_file()
                    && let Ok(view) = root.view().clone().downcast::<Workspace>()
                {
                    window.defer(cx, move |window, cx| {
                        view.update(cx, |workspace, cx| workspace.open_sqlite(file_path, name, window, cx))
                    });
                }
            });
        }
        if options.check_updates
            && let Ok(window) = window
        {
            let _ = window.update(cx, |_, _, cx| update_dialog::check_on_startup(cx));
        }
        if let Ok(window) = window {
            // Windows applies a hidden window's initial bounds only once it shows, so unattended runs size it here.
            if !track {
                let target = options
                    .snapshot_size
                    .map_or(bounds.get_bounds().size, |(width, height)| size(px(width), px(height)));
                let _ = window.update(cx, |_, window, _| window.resize(target));
            }
            if let Some(path) = options.snapshot {
                crate::snapshot::schedule(window.into(), path, options.snapshot_run, after, cx);
            }
            if let Some(path) = options.screenshots {
                screenshots::run(window, path, cx);
            }
            if let Some(path) = options.demo_video {
                screenshots::record(window, path, cx);
            }
        }
    })
    .detach();
}

// What an empty schema setting means for the connection's engine.
fn default_schema(connection: &ConnectionConfig) -> String {
    if !connection.schema.is_empty() {
        return connection.schema.clone();
    }
    match connection.driver.capabilities().default_schema {
        DefaultSchema::Named(name) => name.into(),
        DefaultSchema::Database => connection.database.clone(),
    }
}

impl Workspace {
    pub(crate) fn in_window(window: &Window, cx: &App) -> Option<Entity<Workspace>> {
        window.root::<Root>().flatten()?.read(cx).view().clone().downcast::<Workspace>().ok()
    }

    pub(crate) fn context_menu(&self) -> Entity<context_menu::Overlay> {
        self.context_menu.clone()
    }

    pub(crate) fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let this = cx.weak_entity();
        window.on_window_should_close(cx, move |window, cx| {
            this.update(cx, |this, cx| this.close_window(window, cx)).unwrap_or(true)
        });
        let this = cx.weak_entity();
        cx.set_global(DisconnectGuard(Rc::new(move |id: &str, cx: &App| {
            this.upgrade()?.read(cx).confirm_disconnect(id, cx)
        })));
        let this = cx.weak_entity();
        cx.set_global(TableImported(Rc::new(move |id: &str, schema: &str, table: &str, cx: &mut App| {
            this.update(cx, |this, cx| this.rows_imported(id, schema, table, cx)).ok();
        })));
        let sidebar = cx.new(|cx| Sidebar::new(window, cx));
        let subscriptions = vec![
            cx.subscribe_in(&sidebar, window, |this, _, event: &SidebarEvent, window, cx| match event {
                SidebarEvent::Selected(connection) => this.focus_or_open_tab(connection.clone(), window, cx),
                SidebarEvent::Insert(text) => this.insert_into_editor(text, window, cx),
                SidebarEvent::OpenQuery { connection, sql, title, run } => {
                    this.open_query_tab_with(connection.clone(), sql.clone(), title.clone().into(), None, window, cx);
                    if *run && let Some(tab) = this.active_query().cloned() {
                        tab.update(cx, |tab, cx| tab.run_all(window, cx));
                    }
                }
                SidebarEvent::OpenSql { connection, sql } => this.open_sql(connection.clone(), sql.clone(), window, cx),
                SidebarEvent::OpenSaved(query) => this.open_saved(query.clone(), window, cx),
                SidebarEvent::Browse { connection, schema, table } => {
                    this.open_table(connection.clone(), schema.clone(), table.clone(), None, window, cx)
                }
                SidebarEvent::OpenDiagram { connection, schema } => {
                    this.open_diagram(connection.clone(), schema.clone(), window, cx)
                }
                SidebarEvent::OpenBuilder { connection, schema, table } => {
                    this.open_numbered(connection.clone(), String::new(), Some(BuilderRef::default()), window, cx);
                    if let Some(tab) = this.active_query().cloned() {
                        tab.update(cx, |tab, cx| tab.add_builder_table(schema, table, cx));
                    }
                }
                SidebarEvent::OpenStructure { connection, schema, table } => {
                    this.open_structure(connection.clone(), schema.clone(), table.clone(), window, cx)
                }
                SidebarEvent::ConnectionsChanged(connections) => this.connections_changed(connections, window, cx),
                SidebarEvent::SavedRenamed { from, saved } => {
                    for tab in this.query_tabs() {
                        if tab.read(cx).saved_query_id() == from {
                            tab.update(cx, |tab, cx| tab.relink(saved, cx));
                        }
                    }
                }
                SidebarEvent::TableChanged { connection_id, schema, table, change } => {
                    this.table_changed(connection_id, schema, table, change, window, cx)
                }
                SidebarEvent::DatabaseChange { base, change } => {
                    this.change_database(base.clone(), change.clone(), window, cx)
                }
            }),
            // Quitting doesn't wait for the debounces.
            cx.on_app_quit(|this, cx| {
                this.save_before_exit(cx);
                async {}
            }),
        ];
        let subscriptions = subscriptions
            .into_iter()
            .chain([
                cx.observe_global::<toast::Toasts>(|_, cx| cx.notify()),
                cx.observe_global::<update_dialog::Flow>(|this, cx| {
                    this.update_watch = update_dialog::flow(cx).map(|flow| cx.observe(&flow, |_, _, cx| cx.notify()));
                    cx.notify();
                }),
                cx.observe_window_appearance(window, |_, window, cx| theme::follow_system(window, cx)),
                cx.observe_window_activation(window, |_, window, cx| {
                    if window.is_window_active() {
                        theme_files::refresh(window, cx);
                        saved_queries::rescan(cx);
                    }
                }),
                cx.observe_global_in::<saved_queries::SavedQueries>(window, |this, window, cx| {
                    this.follow_shared_files(window, cx)
                }),
            ])
            .collect::<Vec<_>>();
        let events = state::bar(cx).events();
        let app_events = cx.spawn_in(window, async move |this, cx| {
            while let Ok(event) = events.recv().await {
                if this.update_in(cx, |this, window, cx| this.app_event(event, window, cx)).is_err() {
                    break;
                }
            }
        });
        let json_panel = cx.new(|cx| JsonPanel::new(window, cx));
        // The row viewer's foreign keys open their rows as the grid's own jump does.
        let subscriptions = subscriptions
            .into_iter()
            .chain([cx.subscribe_in(&json_panel, window, |this, _, event: &JsonPanelEvent, window, cx| match event {
                JsonPanelEvent::OpenForeignKey { row, column } => {
                    if let Some(grid) = this.active_tab().and_then(|tab| tab.shown_grid(cx)) {
                        let (row, column) = (*row, *column);
                        grid.update(cx, |_, cx| cx.emit(GridEvent::OpenForeignKey { row, column }));
                    }
                }
                JsonPanelEvent::OpenTable { schema, table, filter } => {
                    if let Some(tab) = this.active_tab().and_then(TabView::table) {
                        let connection = tab.read(cx).connection.clone();
                        this.open_table(connection, schema.clone(), table.clone(), Some(filter.clone()), window, cx);
                    }
                }
            })])
            .collect();
        let mut this = Self {
            sidebar,
            menu_bar: (!cfg!(target_os = "macos") || screenshots::windows_title_bar(cx)).then(|| {
                let menu_bar = AppMenuBar::new(cx);
                crate::actions::register_menu_bar(&menu_bar, cx);
                menu_bar
            }),
            context_menu: cx.new(|_| context_menu::Overlay::new()),
            panels: cx.new(|_| ResizableState::default()),
            json_panel,
            side: SidePanels {
                sidebar_open: setting_bool(cx, SIDEBAR_OPEN_KEY, true),
                sidebar_width: panel_width(cx, SIDEBAR_WIDTH_KEY, SIDEBAR_WIDTHS),
                json_open: setting_bool(cx, JSON_OPEN_KEY, false),
                json_width: panel_width(cx, JSON_WIDTH_KEY, JSON_WIDTHS),
                laid_out_at: px(0.),
                drawn: (px(0.), px(0.)),
            },
            window_state: None,
            window_save: Task::ready(()),
            focus,
            grid_context: Cell::new(None),
            tabs: Vec::new(),
            active: 0,
            tab_scroll: ScrollHandle::new(),
            hovered_close: None,
            closed: Vec::new(),
            history_shown: None,
            kept: Vec::new(),
            saved: None,
            save_task: Task::ready(()),
            save_due: None,
            restoring: false,
            unloaded: HashSet::new(),
            quit_dialog: None,
            drafts: HashSet::new(),
            update_watch: None,
            _subscriptions: subscriptions,
            _app_events: app_events,
        };
        this.restore_session(window, cx);
        window.defer(cx, Self::report_set_aside);
        this
    }

    // Store files that didn't parse at open are told once.
    fn report_set_aside(window: &mut Window, cx: &mut App) {
        let bar = state::bar(cx);
        let asides = bar.set_aside_files();
        if asides.is_empty() {
            return;
        }
        let message = asides
            .iter()
            .map(|aside| {
                let (file, error) = (aside.file.display().to_string(), aside.error.as_str());
                match &aside.copy {
                    Some(copy) => {
                        let copy = copy.display().to_string();
                        let args = [("file", file.as_str()), ("copy", copy.as_str()), ("error", error)];
                        t_with(cx, "errors.storeSetAsideMoved", &args)
                    }
                    None => t_with(cx, "errors.storeSetAsideKept", &[("file", file.as_str()), ("error", error)]),
                }
                .to_string()
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        for aside in &asides {
            bar.dismiss_set_aside(&aside.file);
        }
        dialogs::alert(t(cx, "errors.storeSetAsideTitle"), message.into(), window, cx);
    }

    // Writes queued off the UI thread land before the app exits.
    fn save_before_exit(&mut self, cx: &mut Context<Self>) {
        self.save_session(cx);
        self.save_window_state(cx);
        let bar = state::bar(cx);
        let _ = bar.flush_settings();
        let _ = bar.flush_editor_session();
    }

    fn restore_session(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let session = state::bar(cx).editor_session();
        self.saved = Some(session.clone());
        self.restoring = true;
        for (ix, tab) in session.tabs.into_iter().enumerate() {
            match self.sidebar.read(cx).connection(&tab.connection_id) {
                Some(connection) => self.add_tab(tab, connection, window, cx),
                None => self.kept.push((ix, tab)),
            }
        }
        self.restoring = false;
        let active = self.index_of(&session.active_tab, cx).unwrap_or(0);
        self.activate(active, window, cx);
    }

    fn session(&self, cx: &App) -> EditorSession {
        let mut tabs: Vec<EditorTab> = self
            .tabs
            .iter()
            .filter(|tab| tab.view.persisted(cx))
            .map(|tab| EditorTab { pinned: tab.pinned, ..tab.view.stored(cx) })
            .collect();
        for (ix, tab) in &self.kept {
            tabs.insert((*ix).min(tabs.len()), tab.clone());
        }
        let active_tab = self.active_tab().map(|tab| tab.id(cx).to_string()).unwrap_or_default();
        EditorSession { tabs, active_tab }
    }

    // The write runs off the UI thread; a failure arrives as NotSaved, which clears `saved`.
    fn save_session(&mut self, cx: &mut Context<Self>) {
        self.save_task = Task::ready(());
        self.save_due = None;
        let session = self.session(cx);
        if self.saved.as_ref() == Some(&session) {
            return;
        }
        state::bar(cx).save_editor_session_soon(session.clone());
        self.saved = Some(session);
    }

    // Steady typing still saves once the first unsaved change is SESSION_SAVE_MAX_WAIT old.
    fn schedule_save(&mut self, cx: &mut Context<Self>) {
        let now = cx.background_executor().now();
        let due = *self.save_due.get_or_insert(now + SESSION_SAVE_MAX_WAIT);
        let wait = SESSION_SAVE_DEBOUNCE.min(due.saturating_duration_since(now));
        self.save_task = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            let _ = this.update(cx, |this, cx| this.save_session(cx));
        });
    }

    // Mode changes save at once. Moves and resizes save after a pause.
    fn track_window(&mut self, saved: Option<WindowState>, window: &mut Window, cx: &mut Context<Self>) {
        self.window_state = Some(saved.unwrap_or_default());
        let subscription = cx.observe_window_bounds(window, |this, window, cx| {
            let Some(last) = this.window_state.clone() else {
                return;
            };
            let next = window_state::capture(&last, window, cx);
            if next == last {
                return;
            }
            // A first record of a normal window waits like a resize.
            let unset = last.mode == WindowMode::Unset;
            let mode_changed = next.mode != last.mode && !unset;
            let immediate = mode_changed || (unset && next.mode != WindowMode::Normal);
            this.window_state = Some(next);
            if immediate {
                this.save_window_state(cx);
            } else {
                this.window_save = cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(window_state::DEBOUNCE).await;
                    let _ = this.update(cx, |this, cx| this.save_window_state(cx));
                });
            }
        });
        self._subscriptions.push(subscription);
    }

    // Nothing is written before a mode is known.
    fn save_window_state(&mut self, cx: &mut Context<Self>) {
        self.window_save = Task::ready(());
        if let Some(state) = self.window_state.as_ref().filter(|state| state.mode != WindowMode::Unset) {
            set_setting_json(cx, window_state::KEY, state);
        }
    }

    fn panels_resized(&mut self, sizes: &[Pixels], cx: &mut Context<Self>) {
        let store = |key: &str, width: Pixels| set_setting(cx, key, &(width.as_f32().round() as i64).to_string());
        // Only the panel the drag moved, so the other keeps a width the window cut short.
        let moved = |width: Pixels, drawn: Pixels| (width - drawn).abs() > px(0.5);
        if self.side.sidebar_open
            && let Some(&width) = sizes.first()
            && moved(width, self.side.drawn.0)
        {
            self.side.sidebar_width = width;
            store(SIDEBAR_WIDTH_KEY, width);
        }
        // The JSON panel is in the group only while it's open and has room.
        if sizes.len() == usize::from(self.side.sidebar_open) + 2
            && let Some(&width) = sizes.last()
            && moved(width, self.side.drawn.1)
        {
            self.side.json_width = width;
            store(JSON_WIDTH_KEY, width);
        }
    }

    // The panel group keeps its sizes by position, so when the sidebar comes or goes the panels after it would take
    // each other's. Cleared, each one lays out at its own width again.
    fn reset_panels(&mut self, cx: &mut Context<Self>) {
        self.panels.update(cx, |panels, _| panels.clear());
    }

    fn app_event(&mut self, event: AppEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            // Closing and quitting ask first, so only a forced rollback lands here.
            AppEvent::TransactionsEnded { tab_ids } => {
                let mut ended = Vec::new();
                for tab in self.query_tabs() {
                    if tab_ids.contains(&tab.read(cx).id) {
                        ended.push(tab.read(cx).title.to_string());
                        tab.update(cx, |tab, cx| tab.set_transaction_ended(cx));
                    }
                }
                if !ended.is_empty() {
                    let tabs = ended.join(", ");
                    toast::info(t_count(cx, "tabs.rolledBack", ended.len() as i64, &[("tabs", &tabs)]), cx);
                }
            }
            AppEvent::OpenSqlite { file_path, name } => self.open_sqlite(file_path, name, window, cx),
            AppEvent::Activate => {
                cx.activate(true);
                window.activate_window();
            }
            AppEvent::NotSaved { what, error } => {
                let key = match what {
                    Unsaved::Settings => "errors.settingsNotSaved",
                    Unsaved::Session => "errors.sessionNotSaved",
                    Unsaved::History => "errors.historyNotSaved",
                };
                if matches!(what, Unsaved::Session) {
                    self.saved = None;
                }
                toast::error(t_with(cx, key, &[("error", &error)]), cx);
            }
        }
    }

    fn open_sqlite(&mut self, file_path: String, name: String, window: &mut Window, cx: &mut Context<Self>) {
        self.sidebar.update(cx, |sidebar, cx| sidebar.open_sqlite(file_path, name, window, cx));
    }

    fn dropped(&mut self, paths: &ExternalPaths, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = paths.paths().iter().find(|path| is_sqlite_file(&path.to_string_lossy())) else { return };
        let Some(path) = file_dialogs::path_text(path, cx) else { return };
        let (file_path, name) = sqlite_file_payload(&path);
        self.open_sqlite(file_path, name, window, cx);
    }

    fn drop_overlay(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        div()
            .id("file-drop-overlay")
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .opacity(0.)
            .drag_over::<ExternalPaths>(|style, _, _, cx| style.opacity(1.).bg(cx.theme().overlay))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| this.dropped(paths, window, cx)))
            .child(
                v_flex()
                    .items_center()
                    .gap(rems(1.))
                    .px(rems(3.5))
                    .py(rems(2.5))
                    .border_2()
                    .border_dashed()
                    .border_color(theme.primary)
                    .rounded(RADIUS_LG)
                    .bg(theme.popover)
                    .text_size(TEXT_MD)
                    .font_medium()
                    .child(Icon::new(Lucide::Database).size(ICON_XL).text_color(theme.primary))
                    .child(t(cx, "connection.dropSqlite")),
            )
    }

    fn active_tab(&self) -> Option<&TabView> {
        self.tabs.get(self.active).map(|tab| &tab.view)
    }

    fn active_query(&self) -> Option<&Entity<QueryTab>> {
        self.active_tab().and_then(TabView::query)
    }

    // The active tab while it shows SQL: a query tab, or a builder tab's SQL view.
    fn active_sql_tab(&self, cx: &App) -> Option<Entity<QueryTab>> {
        self.active_query().filter(|tab| tab.read(cx).shows_sql()).cloned()
    }

    // Observes the tabs that can hold a draft. Only the one that changed is asked again.
    fn tab_changed<T: 'static>(&mut self, view: Entity<T>, cx: &mut Context<Self>) {
        let id = view.entity_id();
        let held = self.tabs.iter().find(|tab| tab.view.entity_id() == id).is_some_and(|tab| tab.view.holds_draft(cx));
        self.note_draft(id, held);
        cx.notify();
    }

    // The Dock's Quit asks from outside GPUI, where the tabs can't be read.
    fn note_draft(&mut self, tab: EntityId, held: bool) {
        if held {
            self.drafts.insert(tab);
        } else {
            self.drafts.remove(&tab);
        }
        #[cfg(target_os = "macos")]
        crate::system_quit::set_drafts(!self.drafts.is_empty());
    }

    fn query_tabs(&self) -> Vec<Entity<QueryTab>> {
        self.tabs.iter().filter_map(|tab| tab.view.query().cloned()).collect()
    }

    fn add_tab(&mut self, tab: EditorTab, connection: ConnectionConfig, window: &mut Window, cx: &mut Context<Self>) {
        let pinned = tab.pinned;
        if let Some(diagram) = tab.diagram {
            let (workspace, tab_id, schema) = (cx.weak_entity(), tab.id.clone(), diagram.schema.clone());
            let on_open: er_diagram::OnOpen = Rc::new(move |table, window, cx| {
                let _ = workspace.update(cx, |this, cx| this.open_from_diagram(&tab_id, &schema, table, window, cx));
            });
            let restoring = self.restoring;
            let view = cx.new(|cx| {
                let mut view = ErDiagram::new(tab.id, connection, diagram.schema, on_open, window, cx);
                if !restoring {
                    view.load(cx);
                }
                view
            });
            if restoring {
                self.unloaded.insert(view.entity_id());
            }
            let subscriptions = vec![cx.observe(&view, |_, _, cx| cx.notify())];
            self.tabs.push(OpenTab { view: TabView::Diagram(view), pinned, _subscriptions: subscriptions });
            return;
        }
        if tab.structure.is_some() {
            let restoring = self.restoring;
            let view = cx.new(|cx| {
                let mut view = StructureTab::new(tab, connection, window, cx);
                if !restoring {
                    view.load(window, cx);
                }
                view
            });
            if restoring {
                self.unloaded.insert(view.entity_id());
            }
            let subscriptions = vec![
                cx.observe(&view, Self::tab_changed),
                cx.subscribe_in(&view, window, |this, view, event: &StructureTabEvent, window, cx| match event {
                    StructureTabEvent::Edited => this.schedule_save(cx),
                    StructureTabEvent::Applied { created } => {
                        let shown = view.read(cx);
                        let table = created.clone().unwrap_or_else(|| shown.table.clone());
                        let (id, schema) = (shown.connection.id.clone(), shown.schema.clone());
                        // The tab reloads first, so the tree's Altered doesn't find its old draft stale.
                        view.update(cx, |view, cx| view.after_apply(created.clone(), window, cx));
                        let tree = this.sidebar.read(cx).schema_tree();
                        tree.update(cx, |tree, cx| tree.structure_changed(&id, &schema, &table, created.is_some(), cx));
                        this.schedule_save(cx);
                    }
                }),
            ];
            self.tabs.push(OpenTab { view: TabView::Structure(view), pinned, _subscriptions: subscriptions });
            return;
        }
        let restoring = self.restoring;
        if tab.table_view.is_some() {
            let view = cx.new(|cx| match restoring {
                true => TableTab::new_deferred(tab, connection, window, cx),
                false => TableTab::new(tab, connection, window, cx),
            });
            if restoring {
                self.unloaded.insert(view.entity_id());
            }
            let subscriptions = vec![
                cx.observe(&view, Self::tab_changed),
                cx.subscribe_in(&view, window, |this, view, event: &TableTabEvent, window, cx| match event {
                    TableTabEvent::Edited => this.schedule_save(cx),
                    TableTabEvent::FocusedRowChanged => {
                        if this.active_tab() == Some(&TabView::Table(view.clone())) {
                            this.sync_json_panel(window, cx);
                        }
                    }
                    TableTabEvent::OpenTable { schema, table, filter } => {
                        let connection = view.read(cx).connection.clone();
                        this.open_table(connection, schema.clone(), table.clone(), Some(filter.clone()), window, cx);
                    }
                    TableTabEvent::OpenStructure => {
                        let shown = view.read(cx);
                        let (connection, schema, table) =
                            (shown.connection.clone(), shown.schema.clone(), shown.table.clone());
                        this.open_structure(connection, schema, Some(table), window, cx);
                    }
                }),
            ];
            self.tabs.push(OpenTab { view: TabView::Table(view), pinned, _subscriptions: subscriptions });
            return;
        }
        let view = cx.new(|cx| match restoring {
            true => QueryTab::new_deferred(tab, connection, window, cx),
            false => QueryTab::new(tab, connection, window, cx),
        });
        if restoring {
            self.unloaded.insert(view.entity_id());
        }
        let subscriptions = vec![
            cx.observe(&view, Self::tab_changed),
            cx.subscribe_in(&view, window, |this, view, event: &QueryTabEvent, window, cx| match event {
                QueryTabEvent::Edited => this.schedule_save(cx),
                QueryTabEvent::RunFinished => this.sidebar.update(cx, |sidebar, cx| sidebar.refresh_history(cx)),
                QueryTabEvent::FocusedRowChanged => {
                    if this.active_query() == Some(view) {
                        this.sync_json_panel(window, cx);
                    }
                }
                QueryTabEvent::OpenTable { schema, table, filter } => {
                    let connection = view.read(cx).connection.clone();
                    this.open_table(connection, schema.clone(), table.clone(), filter.clone(), window, cx);
                }
                QueryTabEvent::Moved => {
                    if this.active_query() == Some(view) {
                        let id = view.read(cx).connection.id.clone();
                        this.sidebar.update(cx, |sidebar, cx| sidebar.set_selected(&id, cx));
                    }
                }
                QueryTabEvent::OpenBuilder => this.open_in_builder(window, cx),
                QueryTabEvent::OpenSql(sql) => {
                    let connection = view.read(cx).connection.clone();
                    this.open_numbered(connection, sql.clone(), None, window, cx);
                }
            }),
        ];
        self.tabs.push(OpenTab { view: TabView::Query(view), pinned, _subscriptions: subscriptions });
    }

    // A table picked in a diagram opens beside it, on the diagram's connection as it is by then.
    fn open_from_diagram(
        &mut self,
        diagram_id: &str,
        schema: &str,
        table: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ix) = self.index_of(diagram_id, cx) else { return };
        let Some(connection) = self.sidebar.read(cx).connection(&self.tabs[ix].view.connection(cx).id) else { return };
        self.open_table(connection, schema.to_string(), table, None, window, cx);
    }

    // One tab per connection and schema. Opening it again goes back to it.
    pub(crate) fn open_diagram(
        &mut self,
        connection: ConnectionConfig,
        schema: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let existing = self.tabs.iter().position(|tab| {
            tab.view.diagram().is_some_and(|view| {
                let view = view.read(cx);
                view.connection.id == connection.id && view.schema == schema
            })
        });
        if let Some(ix) = existing {
            self.activate(ix, window, cx);
            return;
        }
        let tab = EditorTab {
            title: t_with(cx, "erDiagram.title", &[("schema", &schema)]).to_string(),
            diagram: Some(DiagramRef { schema }),
            ..Default::default()
        };
        self.open_new(tab, connection, window, cx);
    }

    // A new tab on the connection, shown at once.
    fn open_new(&mut self, tab: EditorTab, connection: ConnectionConfig, window: &mut Window, cx: &mut Context<Self>) {
        let tab = EditorTab {
            id: new_tab_id(),
            connection_id: connection.id.clone(),
            color: connection.color.clone(),
            ..tab
        };
        self.add_tab(tab, connection, window, cx);
        self.activate(self.tabs.len() - 1, window, cx);
    }

    // The table the active tab shows, for Edit table structure.
    fn structure_target(&self, cx: &App) -> Option<(ConnectionConfig, String, String)> {
        if !self.has_structure_target(cx) {
            return None;
        }
        let (connection, schema, table) = match self.active_tab()? {
            TabView::Table(view) => {
                let tab = view.read(cx);
                (&tab.connection, &tab.schema, &tab.table)
            }
            TabView::Structure(view) => {
                let tab = view.read(cx);
                (&tab.connection, &tab.schema, &tab.table)
            }
            TabView::Query(_) | TabView::Diagram(_) => return None,
        };
        Some((connection.clone(), schema.clone(), table.clone()))
    }

    fn has_structure_target(&self, cx: &App) -> bool {
        match self.active_tab() {
            Some(TabView::Table(view)) => {
                let tab = view.read(cx);
                !schema::is_view(&tab.connection.id, &tab.schema, &tab.table, cx)
            }
            Some(TabView::Structure(view)) => view.read(cx).persisted(),
            Some(TabView::Query(_) | TabView::Diagram(_)) | None => false,
        }
    }

    // The active tab's connection, when it takes new tables.
    fn creatable_connection(&self, cx: &App) -> Option<ConnectionConfig> {
        let tab = self.active_tab().filter(|_| self.can_create_table(cx))?;
        Some(tab.connection(cx).clone())
    }

    fn can_create_table(&self, cx: &App) -> bool {
        self.active_tab().is_some_and(|tab| {
            let connection = tab.connection(cx);
            connection.driver.capabilities().structure.editable && !connection.read_only
        })
    }

    fn new_table(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(connection) = self.creatable_connection(cx) {
            let schema = default_schema(&connection);
            self.open_structure(connection, schema, None, window, cx);
        }
    }

    fn snapshot_structure(&mut self, table: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(connection) = self.active_tab().map(|tab| tab.connection(cx).clone()) else { return };
        let (schema, first) = {
            let loaded = schema::get(cx, &connection.id).map(|cached| cached.loaded_tables()).unwrap_or_default();
            let schema = match loaded.iter().any(|(name, _)| *name == "main") {
                true => "main".to_string(),
                false => default_schema(&connection),
            };
            let tables = loaded.iter().find(|(name, _)| *name == schema).map(|(_, tables)| *tables).unwrap_or_default();
            let first = tables.iter().find(|t| !schema::is_view_kind(&t.kind)).map(|t| t.name.clone());
            (schema, first)
        };
        if let Some(table) = table.or(first) {
            self.open_structure(connection, schema, Some(table), window, cx);
        }
    }

    // One tab per table, as for diagrams. A new table (no `table`) always gets a tab of its own.
    pub(crate) fn open_structure(
        &mut self,
        connection: ConnectionConfig,
        schema: String,
        table: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let existing = table.as_ref().and_then(|table| {
            self.tabs.iter().position(|tab| {
                tab.view.structure().is_some_and(|view| {
                    let view = view.read(cx);
                    view.connection.id == connection.id && view.schema == schema && view.table == *table
                })
            })
        });
        if let Some(ix) = existing {
            self.activate(ix, window, cx);
            return;
        }
        let table = table.unwrap_or_default();
        let tab =
            EditorTab { title: table.clone(), structure: Some(StructureRef { schema, table }), ..Default::default() };
        self.open_new(tab, connection, window, cx);
    }

    fn open_table(
        &mut self,
        connection: ConnectionConfig,
        schema: String,
        table: String,
        filter: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let existing = self.tabs.iter().position(|tab| {
            tab.view.table().is_some_and(|view| {
                let view = view.read(cx);
                view.connection.id == connection.id && view.schema == schema && view.table == table
            })
        });
        if let Some(ix) = existing {
            if let (Some(filter), Some(view)) = (filter, self.tabs[ix].view.table().cloned()) {
                view.update(cx, |view, cx| view.show_filter(filter, window, cx));
            }
            self.activate(ix, window, cx);
            return;
        }
        let tab = EditorTab {
            title: table.clone(),
            table_view: Some(TableViewRef { schema, table, filter: filter.unwrap_or_default(), ..Default::default() }),
            ..Default::default()
        };
        self.open_new(tab, connection, window, cx);
    }

    // New, Rename and Drop from the Databases list. A rename or drop closes that database's pool first, so it waits
    // for any tab that would lose work by it.
    fn change_database(&mut self, base: ConnectionConfig, change: Change, window: &mut Window, cx: &mut Context<Self>) {
        let this = cx.weak_entity();
        let guard = change.closes(&base).map(|pool| -> Guard {
            let this = this.clone();
            Rc::new(move |cx: &App| {
                let busy = this.upgrade()?.read(cx).busy_tab(&pool, cx)?;
                Some(t_with(cx, "sidebar.databaseInUse", &[("tab", busy.as_ref())]))
            })
        });
        schema_actions::open_change(base, change, guard, window, cx, move |applied, cx| {
            let _ = this.update(cx, |this, cx| this.database_changed(applied, cx));
        });
    }

    fn busy_tab(&self, id: &str, cx: &App) -> Option<SharedString> {
        let busy = |view: &TabView| view.holds_draft(cx) || view.query().is_some_and(|tab| !tab.read(cx).movable(cx));
        self.tabs
            .iter()
            .find(|open| open.view.connection(cx).id == id && busy(&open.view))
            .map(|open| open.view.title(cx))
    }

    // Tabs take their connection's new settings. A deleted connection's tabs close as Close does, asking about unsaved
    // work, so the session drops them.
    fn connections_changed(&mut self, connections: &[ConnectionConfig], window: &mut Window, cx: &mut Context<Self>) {
        let mut deleted = Vec::new();
        for open in &self.tabs {
            let before = open.view.connection(cx);
            if !connections.iter().any(|c| c.id == scope::base_id(&before.id)) {
                deleted.push(open.view.id(cx).to_string());
            } else if let Some(connection) = remapped(before, connections) {
                open.view.set_connection(connection, cx);
            }
        }
        if !deleted.is_empty() {
            self.close_tabs(deleted, window, cx);
        }
    }

    // Tabs on a renamed database follow it. A dropped one's tabs stay, for the toolbar to move.
    fn database_changed(&mut self, applied: &Applied, cx: &mut Context<Self>) {
        if let Change::RenameDatabase { database } = &applied.change
            && let Some(base) = self.sidebar.read(cx).connection(&applied.connection_id)
        {
            let (from, to) = (base.in_database(database).id, base.in_database(&applied.new_name));
            for open in &self.tabs {
                if open.view.connection(cx).id == from {
                    open.view.set_connection(to.clone(), cx);
                }
            }
            self.schedule_save(cx);
        }
        self.sidebar.update(cx, |sidebar, cx| sidebar.database_changed(applied, cx));
    }

    fn table_changed(
        &mut self,
        connection_id: &str,
        schema: &str,
        table: &str,
        change: &TableChange,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let showing: Vec<(usize, Entity<TableTab>)> = self
            .tabs
            .iter()
            .enumerate()
            .filter_map(|(ix, tab)| {
                let view = tab.view.table()?;
                let shown = view.read(cx);
                (shown.connection.id == connection_id && shown.schema == schema && shown.table == table)
                    .then(|| (ix, view.clone()))
            })
            .collect();
        for (ix, view) in showing.into_iter().rev() {
            match change {
                TableChange::Dropped => self.close_tab(ix, window, cx),
                TableChange::Renamed(name) => {
                    view.update(cx, |view, cx| view.table_changed(Some(name.clone()), window, cx))
                }
                TableChange::Altered => view.update(cx, |view, cx| view.table_changed(None, window, cx)),
            }
        }
        let structures: Vec<(usize, Entity<StructureTab>)> = self
            .tabs
            .iter()
            .enumerate()
            .filter_map(|(ix, tab)| {
                let view = tab.view.structure()?;
                let shown = view.read(cx);
                (shown.connection.id == connection_id && shown.schema == schema && shown.table == table)
                    .then(|| (ix, view.clone()))
            })
            .collect();
        // A dropped table closes its Structure tab, unless the tab holds changes to say it lost.
        for (ix, view) in structures.into_iter().rev() {
            if matches!(change, TableChange::Dropped) && !view.read(cx).has_changes() {
                self.close_tab(ix, window, cx);
            } else {
                view.update(cx, |view, cx| view.table_changed(change, window, cx));
            }
        }
        // A rename keeps its tab, so the mark moves to the new name.
        self.sync_active_table(cx);
        cx.notify();
    }

    // Tabs on a table an import loaded reload its rows, keeping staged edits as Refresh does.
    fn rows_imported(&mut self, connection_id: &str, schema: &str, table: &str, cx: &mut Context<Self>) {
        for tab in &self.tabs {
            if let Some(view) = tab.view.table() {
                let shown = view.read(cx);
                if shown.connection.id == connection_id && shown.schema == schema && shown.table == table {
                    view.update(cx, |view, cx| view.rows_changed(cx));
                }
            }
        }
    }

    // SQL tabs and builder tabs count apart.
    fn next_query_number(&self, connection_id: &str, builder: bool, cx: &App) -> usize {
        self.query_tabs()
            .iter()
            .filter(|tab| {
                let tab = tab.read(cx);
                scope::same_connection(&tab.connection.id, connection_id)
                    && tab.saved_query_id().is_empty()
                    && tab.is_builder() == builder
            })
            .count()
            + 1
    }

    fn open_query_tab(&mut self, connection: ConnectionConfig, window: &mut Window, cx: &mut Context<Self>) {
        self.open_numbered(connection, String::new(), None, window, cx);
    }

    // "Query N" or, with `builder`, "Builder N" on the connection.
    fn open_numbered(
        &mut self,
        connection: ConnectionConfig,
        sql: String,
        builder: Option<BuilderRef>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let num = self.next_query_number(&connection.id, builder.is_some(), cx).to_string();
        let key = if builder.is_some() { "app.builderTabWithConn" } else { "app.queryTabWithConn" };
        let title = t_with(cx, key, &[("num", &num), ("conn", &connection.name)]);
        self.open_query_tab_with(connection, sql, title, builder, window, cx);
    }

    // A builder tab swaps its view; else a new builder takes the active SQL tab's statement, or starts empty.
    fn open_in_builder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(tab) = self.active_query().filter(|tab| tab.read(cx).is_builder()).cloned() {
            return tab.update(cx, |tab, cx| tab.toggle_builder_view(window, cx));
        }
        let (connection, sql) = match self.active_tab() {
            Some(tab) => match tab.editor(cx).map(|query| query.read(cx)) {
                Some(query) => (query.connection.clone(), query.builder_source(cx)),
                None => (tab.connection(cx).clone(), Ok(String::new())),
            },
            None => match self.sidebar.read(cx).selected() {
                Some(connection) => (connection, Ok(String::new())),
                None => return,
            },
        };
        match sql {
            Ok(sql) => self.open_numbered(connection, sql, Some(BuilderRef::default()), window, cx),
            Err(reason) => toast::error(reason, cx),
        }
    }

    // History entries reuse the connection's plain query tab while it's empty or still shows the last entry
    // unedited, so stepping through history doesn't pile up tabs or replace anything typed.
    fn open_sql(&mut self, connection: ConnectionConfig, sql: String, window: &mut Window, cx: &mut Context<Self>) {
        let prefix = t(cx, "app.queryTabPrefix");
        let last = self.history_shown.clone();
        let existing = self.tabs.iter().position(|tab| {
            tab.view.plain_query(&connection.id, cx).is_some_and(|tab| {
                let tab = tab.read(cx);
                let current = tab.sql(cx);
                tab.title.starts_with(prefix.as_ref())
                    && (current.trim().is_empty() || last.as_ref() == Some(&(tab.id.clone(), current.to_string())))
            })
        });
        if let Some(ix) = existing
            && let Some(view) = self.tabs[ix].view.query().cloned()
        {
            view.update(cx, |tab, cx| tab.set_sql(sql.clone(), window, cx));
            self.history_shown = Some((view.read(cx).id.clone(), sql));
            self.activate(ix, window, cx);
            return;
        }
        let num = self.next_query_number(&connection.id, false, cx).to_string();
        let title = t_with(cx, "app.queryTab", &[("num", &num)]);
        self.open_query_tab_with(connection, sql.clone(), title, None, window, cx);
        self.history_shown = self.active_query().map(|tab| (tab.read(cx).id.clone(), sql));
    }

    // Prefers the linked tab, then an unlinked one of the same name opened before the query was linked.
    fn open_saved(&mut self, saved: SavedQuery, window: &mut Window, cx: &mut Context<Self>) {
        let fallback = self.active_tab().map(|tab| tab.connection(cx).id.clone());
        let sidebar = self.sidebar.read(cx);
        let preferred = [sidebar.selected().map(|c| c.id), fallback].into_iter().flatten().collect();
        let order = saved_queries::open_order(&saved, saved_queries::folders(cx), preferred);
        let connection = order.iter().find_map(|id| sidebar.connection(id));
        let Some(connection) = connection else { return };
        let query = |ix: usize| self.tabs[ix].view.editor(cx).map(|tab| tab.read(cx));
        let found = (0..self.tabs.len())
            .find(|&ix| query(ix).is_some_and(|tab| tab.saved_query_id() == saved.id))
            .or_else(|| {
                (0..self.tabs.len()).find(|&ix| {
                    query(ix).is_some_and(|tab| {
                        tab.saved_query_id().is_empty()
                            && *tab.title == *saved.name
                            && (saved.connection_id.is_empty() || tab.connection.id == saved.connection_id)
                    })
                })
            });
        match found.filter(|&ix| self.tabs[ix].view.connection(cx).id == connection.id) {
            Some(ix) => {
                if let Some(view) = self.tabs[ix].view.query().cloned() {
                    view.update(cx, |tab, cx| tab.load_saved(&saved, window, cx));
                }
                self.activate(ix, window, cx);
            }
            None => {
                let tab = EditorTab {
                    title: saved.name.clone(),
                    sql: saved.sql.clone(),
                    saved_query_id: saved.id.clone(),
                    saved_sql_baseline: saved.sql,
                    ..Default::default()
                };
                self.open_new(tab, connection, window, cx);
            }
        }
    }

    // Shared queries' files may have changed on disk. A forgotten folder's files aren't gone.
    fn follow_shared_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for tab in self.query_tabs() {
            let id = tab.read(cx).saved_query_id().to_string();
            if saved_queries::folder_of(&id).is_some_and(|folder| saved_queries::folder(cx, folder).is_some()) {
                let saved = saved_queries::get(cx, &id).cloned();
                tab.update(cx, |tab, cx| tab.follow_file(saved.as_ref(), window, cx));
            }
        }
    }

    fn open_query_tab_with(
        &mut self,
        connection: ConnectionConfig,
        sql: String,
        title: SharedString,
        builder: Option<BuilderRef>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tab = EditorTab { title: title.to_string(), sql, builder, ..Default::default() };
        self.open_new(tab, connection, window, cx);
    }

    // Into the SQL in view, or with none, into the connection's plain query tab.
    fn insert_into_editor(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        let active = |this: &Self, cx: &App| this.active_sql_tab(cx);
        if active(self, cx).is_none()
            && let Some(connection) = self.sidebar.read(cx).selected()
        {
            self.show_plain_query(connection, window, cx);
        }
        if let Some(tab) = active(self, cx) {
            tab.update(cx, |tab, cx| tab.insert(text, window, cx));
        }
    }

    fn focus_or_open_tab(&mut self, connection: ConnectionConfig, window: &mut Window, cx: &mut Context<Self>) {
        if self.active_tab().is_some_and(|tab| tab.connection(cx).id == connection.id) {
            return;
        }
        self.show_plain_query(connection, window, cx);
    }

    fn show_plain_query(&mut self, connection: ConnectionConfig, window: &mut Window, cx: &mut Context<Self>) {
        match self.tabs.iter().position(|tab| tab.view.plain_query(&connection.id, cx).is_some()) {
            Some(ix) => self.activate(ix, window, cx),
            None => self.open_query_tab(connection, window, cx),
        }
    }

    pub(crate) fn open_quick_search(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<QuickSearchDialog>> {
        if window.has_active_dialog(cx) {
            return None;
        }
        let tabs = self.tabs.iter().map(|tab| tab.view.quick_entry(cx)).collect();
        let connections = self.sidebar.read(cx).connections().to_vec();
        let this = cx.entity().downgrade();
        Some(quick_search::open(tabs, connections, window, cx, move |target, window, cx| {
            let _ = this.update(cx, |this, cx| this.open_quick_target(target, window, cx));
        }))
    }

    // Lists what the focused view can run. Something in the workspace must hold focus: the palette hands it back
    // and runs the command there.
    pub(crate) fn open_command_palette(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<command_palette::CommandPalette>> {
        if window.has_active_dialog(cx) {
            return None;
        }
        let focus = window.focused(cx).unwrap_or_else(|| {
            window.focus(&self.focus, cx);
            self.focus.clone()
        });
        let commands = command_palette::commands(&focus, window, cx);
        Some(command_palette::open(commands, window, cx))
    }

    // Unlike the switcher, a connection always gets a new query tab here.
    fn open_quick_target(&mut self, target: Target, window: &mut Window, cx: &mut Context<Self>) {
        match target {
            Target::Tab(id) => {
                if let Some(ix) = self.index_of(&id, cx) {
                    self.activate(ix, window, cx);
                }
            }
            Target::Table { connection_id, schema, table } => {
                if let Some(connection) = self.sidebar.read(cx).connection(&connection_id) {
                    self.open_table(connection, schema, table, None, window, cx);
                }
            }
            Target::Saved(saved) => self.open_saved(*saved, window, cx),
            Target::Connection(connection) => self.open_query_tab(*connection, window, cx),
        }
    }

    fn activate(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(view) = self.tabs.get(ix).map(|tab| tab.view.clone()) else { return };
        if self.unloaded.remove(&view.entity_id()) {
            match &view {
                TabView::Diagram(diagram) => diagram.update(cx, |diagram, cx| diagram.load(cx)),
                TabView::Structure(structure) => structure.update(cx, |structure, cx| structure.load(window, cx)),
                TabView::Table(table) => table.update(cx, |table, cx| table.first_shown(cx)),
                TabView::Query(query) => query.update(cx, |query, cx| query.first_shown(window, cx)),
            }
        }
        self.active = ix;
        self.tab_scroll.scroll_to_item(ix);
        let connection_id = view.connection(cx).id.clone();
        self.sidebar.update(cx, |sidebar, cx| sidebar.set_selected(&connection_id, cx));
        self.sync_active_table(cx);
        view.focus(window, cx);
        self.sync_json_panel(window, cx);
        self.save_session(cx);
        cx.notify();
    }

    // The tree marks the table the active tab shows, and none for any other tab.
    fn sync_active_table(&self, cx: &mut Context<Self>) {
        let table = self.active_tab().and_then(TabView::table).map(|tab| {
            let tab = tab.read(cx);
            ActiveTable {
                connection_id: tab.connection.id.clone(),
                schema: tab.schema.clone(),
                table: tab.table.clone(),
            }
        });
        self.sidebar.update(cx, |sidebar, cx| sidebar.set_active_table(table, cx));
    }

    fn sync_json_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // A closed panel holds no row, so it asks nothing about one.
        if !self.side.json_open {
            self.json_panel.update(cx, |panel, cx| panel.show(None, None, window, cx));
            return;
        }
        let row = self.active_tab().and_then(|tab| tab.focused_row(cx));
        let source = self.active_tab().and_then(TabView::table).map(|tab| {
            let tab = tab.read(cx);
            RowSource {
                connection_id: tab.connection.id.clone(),
                driver: tab.connection.driver.clone(),
                schema: tab.schema.clone(),
                table: tab.table.clone(),
            }
        });
        self.json_panel.update(cx, |panel, cx| panel.show(row, source, window, cx));
    }

    fn toggle_json_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.side.json_open = !self.side.json_open;
        set_setting_bool(cx, JSON_OPEN_KEY, self.side.json_open);
        set_menus(cx);
        self.sync_json_panel(window, cx);
        cx.notify();
    }

    fn index_of(&self, id: &str, cx: &App) -> Option<usize> {
        self.tabs.iter().position(|tab| tab.view.id(cx) == id)
    }

    // Pinned tabs come first. Pinning makes a tab their last, unpinning the first after them.
    fn set_pinned(&mut self, id: &str, pinned: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(from) = self.index_of(id, cx) else { return };
        let active = self.active_tab().map(|tab| tab.id(cx).to_string());
        let mut open = self.tabs.remove(from);
        open.pinned = pinned;
        let to = self.tabs.iter().take_while(|tab| tab.pinned).count();
        self.tabs.insert(to, open);
        let ix = active.and_then(|id| self.index_of(&id, cx)).unwrap_or(to);
        self.activate(ix, window, cx);
    }

    // A copy on the same connection, a builder's keeping its cards' places.
    fn duplicate_tab(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(view) = self.index_of(id, cx).and_then(|ix| self.tabs[ix].view.query().cloned()) else { return };
        let (connection, stored) = {
            let tab = view.read(cx);
            (tab.connection.clone(), tab.stored(cx))
        };
        self.open_numbered(connection, stored.sql, stored.builder, window, cx);
    }

    fn cycle_tab(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let count = self.tabs.len();
        if count > 1 {
            let next = if forward { (self.active + 1) % count } else { (self.active + count - 1) % count };
            self.activate(next, window, cx);
        }
    }

    fn set_language(&mut self, lang: &str, window: &mut Window, cx: &mut Context<Self>) {
        cx.set_global(I18n::new(lang));
        set_setting(cx, "barsql-language", lang);
        set_menus(cx);
        window.refresh();
    }

    pub(crate) fn status(&self, window: &Window, cx: &App) -> StatusBarState {
        let named = |connection: &ConnectionConfig| {
            let connected = state::bar(cx).is_connected(&connection.id);
            let status = schema::get(cx, &connection.id).and_then(|cached| cached.status()).filter(|_| connected);
            StatusConnection {
                name: connection.label().into(),
                engine: connection_dialog::engine_name(&connection.driver, cx),
                connected,
                product: status.and_then(|s| server::server_label(&connection.driver, &s.version)).map(Into::into),
                details: {
                    let latency = schema::get(cx, &connection.id).and_then(|c| c.latency_ms()).filter(|_| connected);
                    server::details(connection, status)
                        .into_iter()
                        .chain(latency.map(server::Detail::Latency))
                        .collect()
                },
            }
        };
        let Some(tab) = self.active_tab() else {
            let connection = self.sidebar.read(cx).selected().as_ref().map(named);
            return StatusBarState {
                connection,
                sidebar_open: self.side.sidebar_open,
                json_open: self.side.json_open,
                update: update_dialog::chip(cx),
                ..Default::default()
            };
        };
        let connection = tab.connection(cx);
        let live = match tab {
            TabView::Query(tab) => tab.read(cx).live_status(cx),
            TabView::Table(tab) => tab.read(cx).is_loading().then(|| t(cx, "tableView.loading")),
            TabView::Diagram(_) | TabView::Structure(_) => None,
        };
        let query = tab.query().map(|tab| tab.read(cx));
        let transaction = query.and_then(|tab| match tab.txn_state() {
            TxnState::Idle => None,
            TxnState::Active => Some(false),
            TxnState::Error => Some(true),
        });
        let grid = self.active_grid(cx);
        let in_grid = grid.as_ref().is_some_and(|grid| grid.read(cx).focus_handle(cx).contains_focused(window, cx));
        let in_editor = query.is_some_and(|tab| tab.editor_has_focus(window, cx));
        let last = self.grid_context.get().filter(|(id, _)| *id == tab.entity_id()).map(|(_, grid)| grid);
        let grid_context = in_grid || (!in_editor && last.unwrap_or(query.is_none()));
        self.grid_context.set(Some((tab.entity_id(), grid_context)));
        let grid = grid.filter(|_| grid_context);
        StatusBarState {
            connection: Some(named(connection)),
            color: parse_color(&connection.color),
            read_only: connection.read_only,
            protected: connection.confirm_changes,
            extensions: connection.active_extensions().map(|file| path_parts(&file.path).1.to_string()).collect(),
            ai: connection.mcp.then_some(match connection.mcp_changes && !connection.read_only {
                true => AiAccess::Write,
                false => AiAccess::Read,
            }),
            transaction,
            caret: query.filter(|tab| grid.is_none() && tab.shows_sql()).map(|tab| tab.caret(cx)),
            aggregate: grid.and_then(|grid| grid.read(cx).aggregate()),
            live,
            sidebar_open: self.side.sidebar_open,
            json_open: self.side.json_open,
            update: update_dialog::chip(cx),
            actions: StatusActions::default(),
        }
    }

    // A click on the caret's place goes to a line, on the connection opens the switcher, on its chips opens its
    // settings, and on Stop ends the run.
    fn status_actions(&self, cx: &Context<Self>) -> StatusActions {
        let this = cx.weak_entity();
        let on = |f: fn(&mut Self, &mut Window, &mut Context<Self>)| -> StatusAction {
            let this = this.clone();
            Rc::new(move |window, cx| {
                let _ = this.update(cx, |this, cx| f(this, window, cx));
            })
        };
        let query = self.active_tab().and_then(TabView::query);
        StatusActions {
            go_to_line: query.filter(|tab| tab.read(cx).shows_sql()).map(|_| on(Self::go_to_line)),
            switch_connection: Some(on(Self::open_switcher)),
            edit_connection: self.active_tab().map(|_| on(Self::edit_tab_connection)),
            stop: query.filter(|tab| tab.read(cx).is_running()).map(|_| on(Self::stop_run)),
            // As the View menu's items, so the check marks and the saved layout follow.
            toggle_sidebar: Some(Rc::new(|window: &mut Window, cx: &mut App| {
                window.dispatch_action(Box::new(ToggleSidebar), cx)
            })),
            toggle_json: Some(Rc::new(|window: &mut Window, cx: &mut App| {
                window.dispatch_action(Box::new(ToggleJsonPanel), cx)
            })),
            open_update: Some(Rc::new(|window: &mut Window, cx: &mut App| {
                update_dialog::reopen(window, cx);
            })),
        }
    }

    fn go_to_line(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(tab) = self.active_sql_tab(cx) {
            tab.update(cx, |tab, cx| tab.go_to_line(window, cx));
        }
    }

    fn open_switcher(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.side.sidebar_open {
            self.side.sidebar_open = true;
            set_setting_bool(cx, SIDEBAR_OPEN_KEY, true);
            self.reset_panels(cx);
        }
        self.sidebar.update(cx, |sidebar, cx| sidebar.open_switcher(window, cx));
        cx.notify();
    }

    fn edit_tab_connection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(connection) = self.active_tab().map(|tab| tab.connection(cx).clone()) else { return };
        self.sidebar.update(cx, |sidebar, cx| sidebar.edit_connection(Some(connection), window, cx));
    }

    fn stop_run(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(tab) = self.active_tab().and_then(TabView::query).cloned() {
            tab.update(cx, |tab, cx| tab.cancel(cx));
        }
    }

    #[cfg(test)]
    pub(crate) fn table_tab_named(&self, table: &str, cx: &App) -> Option<Entity<TableTab>> {
        self.tabs.iter().filter_map(|tab| tab.view.table()).find(|view| view.read(cx).table == table).cloned()
    }

    #[cfg(test)]
    pub(crate) fn active_structure(&self) -> Option<Entity<StructureTab>> {
        self.active_tab()?.structure().cloned()
    }

    pub(crate) fn active_grid(&self, cx: &App) -> Option<Entity<grid::Grid>> {
        match self.active_tab()? {
            TabView::Query(tab) => tab.read(cx).results().read(cx).active_grid(),
            TabView::Table(tab) => Some(tab.read(cx).grid()),
            TabView::Diagram(_) | TabView::Structure(_) => None,
        }
    }
}

#[cfg(test)]
impl Workspace {
    pub(crate) fn tab_count(&self) -> usize {
        self.tabs.len()
    }

    pub(crate) fn active_index(&self) -> usize {
        self.active
    }

    pub(crate) fn titles(&self, cx: &App) -> Vec<String> {
        self.tabs.iter().map(|tab| tab.view.title(cx).to_string()).collect()
    }
}

#[cfg(any(test, feature = "snapshot"))]
impl Workspace {
    pub(crate) fn active_title(&self, cx: &App) -> String {
        self.active_tab().map(|tab| tab.title(cx).to_string()).unwrap_or_default()
    }

    pub(crate) fn active_sql(&self, cx: &App) -> Option<String> {
        self.active_query().map(|tab| tab.read(cx).sql(cx).to_string())
    }

    pub(crate) fn query_tab(&self) -> Option<Entity<QueryTab>> {
        self.active_query().cloned()
    }

    pub(crate) fn table_tab(&self) -> Option<Entity<TableTab>> {
        self.active_tab().and_then(TabView::table).cloned()
    }

    pub(crate) fn sidebar(&self) -> Entity<Sidebar> {
        self.sidebar.clone()
    }

    pub(crate) fn json_panel(&self) -> Option<Entity<JsonPanel>> {
        self.side.json_open.then(|| self.json_panel.clone())
    }
}

// For the README screenshots.
#[cfg(feature = "snapshot")]
impl Workspace {
    pub(crate) fn activate_title(&mut self, title: &str, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let found = self.tabs.iter().position(|tab| *tab.view.title(cx) == *title);
        if let Some(ix) = found {
            self.activate(ix, window, cx);
        }
        found.is_some()
    }

    pub(crate) fn open_query(
        &mut self,
        connection: ConnectionConfig,
        title: &str,
        sql: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_query_tab_with(connection, sql.to_string(), title.to_string().into(), None, window, cx);
    }

    pub(crate) fn close_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_tab(self.active, window, cx);
    }

    pub(crate) fn structure_tab(&self) -> Option<Entity<StructureTab>> {
        self.active_tab().and_then(TabView::structure).cloned()
    }

    pub(crate) fn diagram_tab(&self) -> Option<Entity<ErDiagram>> {
        self.active_tab().and_then(TabView::diagram).cloned()
    }

    pub(crate) fn set_json_open(&mut self, open: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.side.json_open != open {
            self.toggle_json_panel(window, cx);
        }
    }

    pub(crate) fn set_panel_widths(
        &mut self,
        sidebar: Pixels,
        json: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (sidebar_open, json_open) = (self.side.sidebar_open, self.side.json_open);
        self.panels.update(cx, |panels, cx| {
            if sidebar_open {
                panels.resize_panel(0, sidebar, window, cx);
            }
            if json_open {
                let last = panels.sizes().len().saturating_sub(1);
                panels.resize_panel(last, json, window, cx);
            }
        });
    }
}

fn panel_width(cx: &App, key: &str, (default, min): (f32, f32)) -> Pixels {
    window_state::stored_width(cx, key, default, min)
}

// A tab takes its connection's new settings. Where the connection lists every database, a tab stays on the
// database it was on, even once another one becomes the connection's own.
fn remapped(before: &ConnectionConfig, connections: &[ConnectionConfig]) -> Option<ConnectionConfig> {
    match connections.iter().find(|c| c.id == before.id) {
        Some(saved) if saved.shows_all_databases() => Some(saved.in_database(&before.default_database())),
        Some(saved) => Some(saved.clone()),
        None => scope::resolve(connections, &before.id),
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let title = SharedString::from("BarSQL");
        let width = window.viewport_size().width;
        // A panel keeps a width the window cut short, so a wider window lays them out again.
        let cut = (self.side.sidebar_open && self.side.drawn.0 < self.side.sidebar_width)
            || (self.side.drawn.1 > px(0.) && self.side.drawn.1 < self.side.json_width);
        if width > self.side.laid_out_at && cut {
            self.reset_panels(cx);
        }
        self.side.laid_out_at = width;
        // Room for the side panels, sidebar first.
        let room = width - px(CENTER_MIN);
        let sidebar =
            if self.side.sidebar_open { self.side.sidebar_width.min(room.max(px(SIDEBAR_WIDTHS.1))) } else { px(0.) };
        let json_shown = self.side.json_open && room - sidebar >= px(JSON_WIDTHS.1);
        let json = if json_shown { self.side.json_width.min(room - sidebar) } else { px(0.) };
        self.side.drawn = (sidebar, json);
        let main = match self.active_tab() {
            Some(tab) => v_flex()
                .size_full()
                .child(self.tab_bar(cx))
                .child(div().flex_1().min_h_0().child(tab.view()))
                .into_any_element(),
            None => self.empty_state(cx).into_any_element(),
        };
        v_flex()
            .size_full()
            .track_focus(&self.focus)
            .bg(theme.background)
            .text_color(theme.foreground)
            .on_action(cx.listener(|this, _: &ToggleSidebar, _, cx| {
                this.side.sidebar_open = !this.side.sidebar_open;
                set_setting_bool(cx, SIDEBAR_OPEN_KEY, this.side.sidebar_open);
                set_menus(cx);
                this.reset_panels(cx);
                cx.notify();
            }))
            .on_action(cx.listener(|_, _: &MinimizeWindow, window, _| window.minimize_window()))
            .on_action(cx.listener(|_, _: &ZoomWindow, window, _| window.zoom_window()))
            .on_action(cx.listener(|this, _: &ToggleJsonPanel, window, cx| this.toggle_json_panel(window, cx)))
            .on_action(cx.listener(|_, _: &ToggleGridStripes, window, cx| {
                set_setting_bool(cx, grid::STRIPES_KEY, !setting_bool(cx, grid::STRIPES_KEY, false));
                set_menus(cx);
                window.refresh();
            }))
            .on_action(cx.listener(|_, _: &ToggleEnterAcceptsSuggestions, window, cx| {
                let on = crate::completion::enter_accepts_suggestions(cx);
                set_setting_bool(cx, crate::completion::ENTER_KEY, !on);
                set_menus(cx);
                window.refresh();
            }))
            .on_action(cx.listener(|_, _: &ToggleGridTypeColors, window, cx| {
                set_setting_bool(cx, grid::TYPE_COLORS_KEY, !setting_bool(cx, grid::TYPE_COLORS_KEY, false));
                set_menus(cx);
                window.refresh();
            }))
            .on_action(cx.listener(|this, _: &NewTab, window, cx| this.new_tab(window, cx)))
            .on_action(cx.listener(|this, _: &OpenQueryBuilder, window, cx| this.open_in_builder(window, cx)))
            .when(self.has_structure_target(cx), |el| {
                el.on_action(cx.listener(|this, _: &EditTableStructure, window, cx| {
                    if let Some((connection, schema, table)) = this.structure_target(cx) {
                        this.open_structure(connection, schema, Some(table), window, cx);
                    }
                }))
            })
            .when(self.can_create_table(cx), |el| {
                el.on_action(cx.listener(|this, _: &NewTable, window, cx| this.new_table(window, cx)))
            })
            .on_action(cx.listener(|_, _: &About, window, cx| {
                if !window.has_active_dialog(cx) {
                    about_dialog::open(window, cx);
                }
            }))
            .on_action(cx.listener(|_, _: &KeyboardShortcuts, window, cx| {
                if !window.has_active_dialog(cx) {
                    shortcuts_dialog::open(window, cx);
                }
            }))
            .on_action(cx.listener(|_, _: &KeyboardTips, window, cx| {
                if !window.has_active_dialog(cx) {
                    tips_dialog::open(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &QuickSearch, window, cx| {
                this.open_quick_search(window, cx);
            }))
            .on_action(cx.listener(|this, _: &CommandPalette, window, cx| {
                this.open_command_palette(window, cx);
            }))
            .on_action(cx.listener(|this, _: &CloseTab, window, cx| this.request_close(this.active, window, cx)))
            .on_action(cx.listener(|this, _: &ReopenClosedTab, window, cx| this.reopen_closed_tab(window, cx)))
            .on_action(cx.listener(|this, _: &NextTab, window, cx| this.cycle_tab(true, window, cx)))
            .on_action(cx.listener(|this, _: &PrevTab, window, cx| this.cycle_tab(false, window, cx)))
            .on_action(cx.listener(|_, _: &ThemeDark, window, cx| theme::set_choice(ThemeChoice::Dark, window, cx)))
            .on_action(cx.listener(|_, _: &ThemeLight, window, cx| theme::set_choice(ThemeChoice::Light, window, cx)))
            .on_action(cx.listener(|_, _: &ThemeSystem, window, cx| theme::set_choice(ThemeChoice::System, window, cx)))
            .on_action(cx.listener(|_, action: &SetTheme, window, cx| theme::pick(&action.name, window, cx)))
            .on_action(cx.listener(|_, _: &SelectTheme, window, cx| {
                if !window.has_active_dialog(cx) {
                    theme_picker::open(window, cx);
                }
            }))
            .on_action(cx.listener(|_, _: &CustomizeTheme, window, cx| {
                if let Err(error) = theme_files::customize(window, cx) {
                    toast::error(t_with(cx, "theme.customizeFailed", &[("error", &error.to_string())]), cx);
                }
            }))
            .on_action(cx.listener(|_, _: &OpenThemesFolder, _, cx| {
                if let Err(error) = theme_files::open_folder(cx) {
                    toast::error_in(theme_files::folder(cx).display().to_string(), error.to_string(), cx);
                }
            }))
            .on_action(cx.listener(|this, _: &LanguageEn, window, cx| this.set_language("en", window, cx)))
            .on_action(cx.listener(|this, _: &LanguageDe, window, cx| this.set_language("de", window, cx)))
            .on_action(cx.listener(|this, _: &LanguageBg, window, cx| this.set_language("bg", window, cx)))
            .on_action(cx.listener(|this, _: &LanguageEs, window, cx| this.set_language("es", window, cx)))
            .on_action(cx.listener(|_, _: &ZoomIn, window, cx| theme::set_zoom(theme::zoom(cx) + 1., window, cx)))
            .on_action(cx.listener(|_, _: &ZoomOut, window, cx| theme::set_zoom(theme::zoom(cx) - 1., window, cx)))
            .on_action(cx.listener(|_, _: &ResetZoom, window, cx| theme::set_zoom(theme::DEFAULT_ZOOM, window, cx)))
            .on_action(cx.listener(|_, _: &IncreaseEditorFontSize, window, cx| {
                theme::set_editor_font_size(theme::editor_font_size(cx) + 1., window, cx)
            }))
            .on_action(cx.listener(|_, _: &DecreaseEditorFontSize, window, cx| {
                theme::set_editor_font_size(theme::editor_font_size(cx) - 1., window, cx)
            }))
            .on_action(cx.listener(|_, _: &ResetEditorFontSize, window, cx| {
                theme::set_editor_font_size(theme::DEFAULT_EDITOR_FONT, window, cx)
            }))
            .on_action(cx.listener(|_, _: &ToggleFullscreen, window, _| window.toggle_fullscreen()))
            .child(title_bar::render(
                self.menu_bar.as_ref(),
                title,
                cx.listener(|this, _: &ClickEvent, window, cx| {
                    if this.close_window(window, cx) {
                        window.remove_window();
                    }
                }),
                window,
                cx,
            ))
            .child(
                div().flex_1().min_h_0().child(
                    h_resizable("workspace")
                        .with_state(&self.panels)
                        .on_resize({
                            let this = cx.entity().downgrade();
                            move |state, _, cx| {
                                let sizes = state.read(cx).sizes().clone();
                                let _ = this.update(cx, |this, cx| this.panels_resized(&sizes, cx));
                            }
                        })
                        .when(self.side.sidebar_open, |panels| {
                            panels.child(
                                resizable_panel()
                                    .size(self.side.sidebar_width)
                                    .size_range(px(SIDEBAR_WIDTHS.1)..(room - json).max(px(SIDEBAR_WIDTHS.1)))
                                    .fixed()
                                    .child(self.sidebar.clone()),
                            )
                        })
                        .child(resizable_panel().child(main))
                        .when(json_shown, |panels| {
                            panels.child(
                                resizable_panel()
                                    .size(self.side.json_width)
                                    .size_range(px(JSON_WIDTHS.1)..(room - sidebar).max(px(JSON_WIDTHS.1)))
                                    .fixed()
                                    .child(self.json_panel.clone()),
                            )
                        }),
                ),
            )
            .child(status_bar::render(
                StatusBarState { actions: self.status_actions(cx), ..self.status(window, cx) },
                window,
                cx,
            ))
            .children(toast::render(window, cx))
            .child(self.drop_overlay(cx))
            .child(self.context_menu.clone())
            .children(screenshots::overlay(window, cx))
    }
}

mod closing;
mod snapshot;
mod tab_bar;
mod welcome;

#[cfg(test)]
mod tests;
