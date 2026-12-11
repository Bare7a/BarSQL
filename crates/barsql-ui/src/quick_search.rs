use std::ops::Range;
use std::rc::Rc;

use barsql_app::ConnectionFolder;
use barsql_core::capabilities::DefaultSchema;
use barsql_core::{ConnectionConfig, SavedQuery, SharedFolder, TableInfo, scope};
use barsql_io::is_space;
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::input::InputState;
use gpui_kit::component::scroll::ScrollbarAxis;
use gpui_kit::component::{ActiveTheme, Icon, VirtualListScrollHandle, WindowExt, h_flex, v_virtual_list};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use self::launcher::Launcher;
use crate::assets::engine_icon;
use crate::connections_panel::{connection_detail, parse_color};
use crate::fuzzy::{FuzzyResult, Pattern};
use crate::i18n::t;
use crate::modal;
use crate::scrollbars::HoverScrollbar as _;
use crate::tokens::{ICON_SM, TEXT_BASE, TEXT_XS};
use crate::{form, saved_queries, schema, state};

#[derive(Clone, Debug, PartialEq)]
pub struct TabEntry {
    pub id: String,
    pub title: String,
    pub connection_id: String,
    pub icon: Lucide,
    // Schema and table, for table view tabs.
    pub table: Option<(String, String)>,
    pub saved_query_id: String,
}

pub struct SchemaTables {
    pub connection_id: String,
    pub schema: String,
    pub tables: Vec<TableInfo>,
}

#[derive(Default)]
pub struct Candidates {
    pub tabs: Vec<TabEntry>,
    pub connections: Vec<ConnectionConfig>,
    pub folders: Vec<ConnectionFolder>,
    pub tables: Vec<SchemaTables>,
    pub saved: Vec<SavedQuery>,
    pub shared: Vec<SharedFolder>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Target {
    Tab(String),
    Table { connection_id: String, schema: String, table: String },
    Saved(Box<SavedQuery>),
    Connection(Box<ConnectionConfig>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Tab,
    Table,
    Saved,
    Connection,
}

impl Kind {
    fn bias(self) -> f64 {
        match self {
            Self::Tab => 100.,
            Self::Table => 70.,
            Self::Saved => 40.,
            Self::Connection => 10.,
        }
    }

    fn heading(self) -> &'static str {
        match self {
            Self::Tab => "quickSearch.groupTabs",
            Self::Table => "quickSearch.groupTables",
            Self::Saved => "quickSearch.groupSaved",
            Self::Connection => "quickSearch.groupConnections",
        }
    }
}

#[cfg(test)]
#[derive(Clone, Debug)]
pub struct Item {
    pub kind: Kind,
    pub label: String,
    pub detail: Option<String>,
    // Connection colour. None draws the icon muted.
    pub color: Option<String>,
    pub icon: Lucide,
    pub ranges: Vec<Range<usize>>,
    pub target: Target,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Source {
    Tab(usize),
    Connection(usize),
    // Group and table.
    Table(usize, usize),
    Saved(usize),
}

// A match before it becomes an Item, which only the rows drawn and the one opened need.
#[derive(Clone, Debug)]
struct Hit {
    kind: Kind,
    label: String,
    score: f64,
    ranges: Vec<Range<usize>>,
    source: Source,
}

impl Hit {
    fn rank(&self) -> f64 {
        self.score + self.kind.bias()
    }
}

// What a row shows besides its label.
struct Look {
    detail: Option<String>,
    color: Option<String>,
    icon: Lucide,
}

type Info = (Option<String>, Option<String>);

// Linked tabs count, and so do unlinked tabs of the same name opened before linking.
fn is_saved_open(tabs: &[TabEntry], saved: &SavedQuery) -> bool {
    tabs.iter().any(|tab| tab.saved_query_id == saved.id)
        || tabs.iter().any(|tab| {
            tab.saved_query_id.is_empty()
                && tab.title == saved.name
                && (saved.connection_id.is_empty() || tab.connection_id == saved.connection_id)
        })
}

fn relation_icon(kind: &str) -> Lucide {
    if schema::is_view_kind(kind) { Lucide::View } else { Lucide::Table2 }
}

#[cfg(test)]
thread_local! {
    static LOOKUPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static BUILT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

// A connection's label and colour.
fn connection_info(connections: &[ConnectionConfig], id: &str) -> Info {
    #[cfg(test)]
    LOOKUPS.with(|count| count.set(count.get() + 1));
    scope::resolve(connections, id).map(|c| (c.label(), c.color)).unzip()
}

impl Candidates {
    // A shared query names its folder where the library's name their connection.
    fn saved_info(&self, saved: &SavedQuery) -> (Option<&SharedFolder>, Info) {
        let folder = self.shared.iter().find(|folder| folder.id == saved.folder_id);
        let (conn_name, color) = match saved.connection_id.is_empty() {
            true => (None, None),
            false => connection_info(&self.connections, &saved.connection_id),
        };
        let detail = match folder {
            Some(folder) => Some(folder.label(&self.shared)),
            None => conn_name,
        };
        (folder, (detail, color))
    }

    // `group` is a table group's connection info when the caller already has it.
    fn look(&self, source: Source, group: Option<Info>) -> Look {
        #[cfg(test)]
        BUILT.with(|count| count.set(count.get() + 1));
        match source {
            Source::Tab(ix) => {
                let tab = &self.tabs[ix];
                let (detail, color) = connection_info(&self.connections, &tab.connection_id);
                Look { detail, color, icon: tab.icon }
            }
            Source::Connection(ix) => {
                let conn = &self.connections[ix];
                let detail = Some(connection_detail(conn, &self.connections, &self.folders));
                Look { detail, color: Some(conn.color.clone()), icon: Lucide::Database }
            }
            Source::Table(g, ix) => {
                let tables = &self.tables[g];
                let (conn_name, color) =
                    group.unwrap_or_else(|| connection_info(&self.connections, &tables.connection_id));
                let conn_name = conn_name.unwrap_or_default();
                let detail = Some(if conn_name.is_empty() { tables.schema.clone() } else { conn_name });
                Look { detail, color, icon: relation_icon(&tables.tables[ix].kind) }
            }
            Source::Saved(ix) => {
                let (folder, (detail, color)) = self.saved_info(&self.saved[ix]);
                Look { detail, color, icon: if folder.is_some() { Lucide::Users } else { Lucide::Bookmark } }
            }
        }
    }

    fn target(&self, source: Source) -> Target {
        #[cfg(test)]
        BUILT.with(|count| count.set(count.get() + 1));
        match source {
            Source::Tab(ix) => Target::Tab(self.tabs[ix].id.clone()),
            Source::Connection(ix) => Target::Connection(Box::new(self.connections[ix].clone())),
            Source::Table(g, ix) => {
                let tables = &self.tables[g];
                Target::Table {
                    connection_id: tables.connection_id.clone(),
                    schema: tables.schema.clone(),
                    table: tables.tables[ix].name.clone(),
                }
            }
            Source::Saved(ix) => Target::Saved(Box::new(self.saved[ix].clone())),
        }
    }
}

// Every match as the dialog would show it.
#[cfg(test)]
pub fn rank(query: &str, candidates: &Candidates) -> Vec<Item> {
    let mut groups: Vec<Option<Info>> = vec![None; candidates.tables.len()];
    hits(query, candidates)
        .into_iter()
        .map(|hit| {
            let group = match hit.source {
                Source::Table(g, _) => Some(
                    groups[g]
                        .get_or_insert_with(|| {
                            connection_info(&candidates.connections, &candidates.tables[g].connection_id)
                        })
                        .clone(),
                ),
                _ => None,
            };
            let Look { detail, color, icon } = candidates.look(hit.source, group);
            let target = candidates.target(hit.source);
            Item { kind: hit.kind, label: hit.label, detail, color, icon, ranges: hit.ranges, target }
        })
        .collect()
}

fn hit(kind: Kind, label: &str, m: FuzzyResult, source: Source) -> Hit {
    Hit { kind, label: label.to_string(), score: m.score, ranges: m.ranges, source }
}

// An empty query lists only tabs and connections. Tables and saved queries need a query, and ones already open
// as tabs are skipped.
fn hits(query: &str, candidates: &Candidates) -> Vec<Hit> {
    // The matcher folds case per character, as it does the names.
    let pattern = Pattern::new(query.trim_matches(is_space));
    let mut items = Vec::new();

    for (ix, tab) in candidates.tabs.iter().enumerate() {
        let (detail, _) = connection_info(&candidates.connections, &tab.connection_id);
        let Some(m) = pattern.rank(&tab.title, &[detail.as_deref().unwrap_or_default()]) else { continue };
        items.push(hit(Kind::Tab, &tab.title, m, Source::Tab(ix)));
    }

    for (ix, conn) in candidates.connections.iter().enumerate() {
        let Some(m) = pattern.rank(&conn.name, &[&conn.host, &conn.database]) else { continue };
        items.push(hit(Kind::Connection, &conn.name, m, Source::Connection(ix)));
    }

    if !pattern.is_empty() {
        for (g, group) in candidates.tables.iter().enumerate() {
            let open: Vec<&str> = candidates
                .tabs
                .iter()
                .filter(|tab| tab.connection_id == group.connection_id)
                .filter_map(|tab| tab.table.as_ref().filter(|(schema, _)| *schema == group.schema))
                .map(|(_, name)| name.as_str())
                .collect();
            for (ix, table) in group.tables.iter().enumerate() {
                if open.contains(&table.name.as_str()) {
                    continue;
                }
                let Some(m) = pattern.matches(&table.name) else { continue };
                items.push(hit(Kind::Table, &table.name, m, Source::Table(g, ix)));
            }
        }

        for (ix, saved) in candidates.saved.iter().enumerate() {
            if is_saved_open(&candidates.tabs, saved) {
                continue;
            }
            let (_, (detail, _)) = candidates.saved_info(saved);
            let Some(m) = pattern.rank(&saved.name, &[detail.as_deref().unwrap_or_default()]) else { continue };
            items.push(hit(Kind::Saved, &saved.name, m, Source::Saved(ix)));
        }
    }

    items.sort_by(|a, b| b.rank().total_cmp(&a.rank()));
    // Kinds stay together under their heading, the best match's kind first, so Enter opens the best match.
    let mut kinds: Vec<Kind> = Vec::new();
    for item in &items {
        if !kinds.contains(&item.kind) {
            kinds.push(item.kind);
        }
    }
    items.sort_by_key(|item| kinds.iter().position(|kind| *kind == item.kind));
    items
}

// Also the databases opened under a connection. A MySQL or ClickHouse one lists only its own tables, so the same
// table doesn't show under two of them.
fn loaded_tables(connections: &[ConnectionConfig], cx: &App) -> Vec<SchemaTables> {
    let opened = schema::opened_databases(connections, cx);
    connections
        .iter()
        .chain(&opened)
        .filter_map(|conn| schema::get(cx, &conn.id).map(|entry| (conn, entry)))
        .flat_map(|(conn, entry)| {
            let single =
                conn.shows_all_databases() && conn.driver.capabilities().default_schema == DefaultSchema::Database;
            let own = single.then(|| conn.default_browse_schema());
            entry
                .loaded_tables()
                .into_iter()
                .filter(|(schema, _)| own.as_deref().is_none_or(|own| own == *schema))
                .map(|(schema, tables)| SchemaTables {
                    connection_id: conn.id.clone(),
                    schema: schema.to_string(),
                    tables: tables.to_vec(),
                })
                .collect::<Vec<_>>()
        })
        .collect()
}

#[derive(Clone, Copy, PartialEq)]
enum Row {
    Heading(Kind),
    Item(usize),
}

impl Row {
    // The list builds only the rows on screen and places them by height: 29px and 41px at the 13px root.
    fn height(self, window: &Window) -> Pixels {
        let rem = window.rem_size();
        match self {
            Self::Heading(_) => (rem * 2.231).round(),
            Self::Item(_) => (rem * modal::LAUNCHER_ROW_REM).round(),
        }
    }
}

fn rows(items: &[Hit]) -> Vec<Row> {
    let mut rows = Vec::with_capacity(items.len() + 4);
    for (ix, item) in items.iter().enumerate() {
        if ix == 0 || items[ix - 1].kind != item.kind {
            rows.push(Row::Heading(item.kind));
        }
        rows.push(Row::Item(ix));
    }
    rows
}

type OnOpen = Rc<dyn Fn(Target, &mut Window, &mut App)>;

// Tables show up only once their schema has loaded.
pub struct QuickSearchDialog {
    input: Entity<InputState>,
    candidates: Candidates,
    query: String,
    items: Vec<Hit>,
    rows: Vec<Row>,
    active: usize,
    scroll: VirtualListScrollHandle,
    on_open: OnOpen,
    _subscriptions: Vec<Subscription>,
}

impl Launcher for QuickSearchDialog {
    fn input(&self) -> &Entity<InputState> {
        &self.input
    }

    fn active(&self) -> usize {
        self.active
    }

    fn set_active(&mut self, ix: usize) {
        self.active = ix;
    }

    fn len(&self) -> usize {
        self.items.len()
    }

    fn step(&mut self, down: bool, _: &mut Window, cx: &mut Context<Self>) {
        if self.move_cursor(down) {
            self.reveal(!down);
            cx.notify();
        }
    }

    // Closes first, so the dialog hands focus back before the opened tab takes it.
    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(hit) = self.items.get(self.active_ix()) else { return };
        let (target, on_open) = (self.candidates.target(hit.source), self.on_open.clone());
        window.close_dialog(cx);
        on_open(target, window, cx);
    }
}

impl QuickSearchDialog {
    fn new(candidates: Candidates, on_open: OnOpen, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let placeholder = t(cx, "quickSearch.placeholder");
        let (input, on_change) =
            launcher::input(placeholder, window, cx, |this, query, _, cx| this.set_query(query, cx));
        let subscriptions = vec![
            on_change,
            cx.observe_global::<schema::Schemas>(|this, cx| {
                this.candidates.tables = loaded_tables(&this.candidates.connections, cx);
                this.rerank(cx);
            }),
        ];
        let mut this = Self {
            input,
            candidates,
            query: String::new(),
            items: Vec::new(),
            rows: Vec::new(),
            active: 0,
            scroll: VirtualListScrollHandle::new(),
            on_open,
            _subscriptions: subscriptions,
        };
        this.rerank(cx);
        this
    }

    // A new query starts on its best match.
    fn set_query(&mut self, query: String, cx: &mut Context<Self>) {
        self.query = query;
        self.active = 0;
        self.scroll.scroll_to_item(0, ScrollStrategy::Top);
        self.rerank(cx);
    }

    fn rerank(&mut self, cx: &mut Context<Self>) {
        self.items = hits(&self.query, &self.candidates);
        self.rows = rows(&self.items);
        cx.notify();
    }

    // Going up onto a kind's first row shows its heading as well. Going down shows it anyway, above the row.
    fn reveal(&self, with_heading: bool) {
        let Some(row) = self.rows.iter().position(|row| *row == Row::Item(self.active)) else { return };
        let heading = with_heading && row > 0 && matches!(self.rows[row - 1], Row::Heading(_));
        self.scroll.scroll_to_item(if heading { row - 1 } else { row }, ScrollStrategy::Nearest);
    }

    #[cfg(feature = "snapshot")]
    pub(crate) fn highlight(&mut self, label: &str, cx: &mut Context<Self>) {
        if let Some(ix) = self.items.iter().position(|item| item.label == label) {
            self.active = ix;
            self.reveal(false);
            cx.notify();
        }
    }

    fn list_row(&self, row: Row, active: usize, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let height = row.height(window);
        match row {
            Row::Heading(kind) => div()
                .h(height)
                .px(rems(0.923))
                .pt(rems(0.615))
                .child(form::caption(t(cx, kind.heading()), cx))
                .into_any_element(),
            Row::Item(ix) => self.row(ix, &self.items[ix], ix == active, cx).h(height).into_any_element(),
        }
    }

    fn row(&self, ix: usize, hit: &Hit, active: bool, cx: &mut Context<Self>) -> Stateful<Div> {
        let look = self.candidates.look(hit.source, None);
        let muted = cx.theme().muted_foreground;
        let color = look.color.as_deref().and_then(parse_color).unwrap_or(muted);
        let label = launcher::label(&hit.label, &hit.ranges, cx);
        let detail = look.detail.filter(|detail| !detail.is_empty());
        let icon = match hit.source {
            Source::Connection(c) => engine_icon(&self.candidates.connections[c].driver),
            _ => Icon::new(look.icon),
        };
        let row = h_flex()
            .id(("quick-search-item", ix))
            .debug_selector(move || format!("quick-search-row-{ix}"))
            .w_full()
            .gap(rems(0.462))
            .px(rems(0.923));
        launcher::row(row, ix, active, cx)
            .child(icon.size(ICON_SM).text_color(color))
            .child(div().flex_1().min_w_0().truncate().text_size(TEXT_BASE).child(label))
            .when_some(detail, |el, detail| {
                el.child(div().flex_none().text_size(TEXT_XS).text_color(muted).child(detail))
            })
    }
}

impl Render for QuickSearchDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let list = if self.items.is_empty() {
            form::empty_state(None, t(cx, "quickSearch.noResults"), cx).into_any_element()
        } else {
            let sizes: Vec<Size<Pixels>> = self.rows.iter().map(|row| size(px(0.), row.height(window))).collect();
            let height = sizes.iter().map(|size| size.height).sum::<Pixels>();
            let rows = v_virtual_list(cx.entity(), "quick-search-rows", Rc::new(sizes), |this, range, window, cx| {
                let active = this.active_ix();
                range.map(|ix| this.list_row(this.rows[ix], active, window, cx)).collect::<Vec<_>>()
            })
            .track_scroll(&self.scroll);
            // As tall as its rows until the dialog reaches its limit, then it shrinks and scrolls.
            div()
                .debug_selector(|| "quick-search-list".into())
                .relative()
                .h(height)
                .min_h_0()
                .child(rows)
                .hover_scrollbar(&self.scroll, ScrollbarAxis::Vertical)
                .into_any_element()
        };
        launcher::frame(self, "QuickSearch", window, cx)
            .debug_selector(|| "quick-search".into())
            .max_h(window.viewport_size().height * 0.8)
            .child(list)
            .child(legend(cx))
    }
}

// The keys that work here, as GPUI Kit's own pickers don't say.
fn legend(cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    let pair = |keys: Vec<&'static str>, label: SharedString| {
        h_flex().gap(rems(0.308)).children(keys.into_iter().map(|key| form::keycap(key, cx))).child(label)
    };
    h_flex()
        .debug_selector(|| "quick-search-legend".into())
        .gap(rems(1.231))
        .px(rems(0.923))
        .py(rems(0.538))
        .border_t_1()
        .border_color(theme.border)
        .text_size(TEXT_XS)
        .text_color(theme.muted_foreground)
        .child(pair(vec!["↑", "↓"], t(cx, "quickSearch.navigate")))
        .child(pair(vec!["Enter"], t(cx, "quickSearch.open")))
        .child(pair(vec!["Esc"], t(cx, "quickSearch.close")))
}

pub fn open(
    tabs: Vec<TabEntry>,
    connections: Vec<ConnectionConfig>,
    window: &mut Window,
    cx: &mut App,
    on_open: impl Fn(Target, &mut Window, &mut App) + 'static,
) -> Entity<QuickSearchDialog> {
    let candidates = Candidates {
        tables: loaded_tables(&connections, cx),
        saved: saved_queries::list(cx).to_vec(),
        shared: saved_queries::folders(cx).to_vec(),
        folders: state::bar(cx).list_folders(),
        tabs,
        connections,
    };
    let view = cx.new(|cx| QuickSearchDialog::new(candidates, Rc::new(on_open), window, cx));
    launcher::open(&view, window, cx, |modal| modal);
    view
}

// Used by the screenshots.
pub fn type_query(view: &Entity<QuickSearchDialog>, query: &str, window: &mut Window, cx: &mut App) {
    let input = view.read(cx).input.clone();
    input.update(cx, |state, cx| state.set_value(query.to_string(), window, cx));
    view.update(cx, |this, cx| this.set_query(query.to_string(), cx));
}

pub(crate) mod launcher;
#[cfg(test)]
mod tests;
