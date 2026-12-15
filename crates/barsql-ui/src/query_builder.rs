mod geometry;
mod panel;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use barsql_core::capabilities::DefaultSchema;
use barsql_core::{ColumnInfo, ConnectionConfig, SqlDialect, TableInfo, scope};
use barsql_sql::Dialect;
use barsql_sql::design::{
    self, Aggregate, ColumnRef, Condition, Design, ImportError, Item, JoinKind, Op, Operand, Table,
};
use barsql_sql::display_type;
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Redo, Undo};
use gpui_kit::component::menu::{ContextMenuExt, DropdownMenu, PopupMenu, PopupMenuItem};
use gpui_kit::component::scroll::ScrollbarAxis;
use gpui_kit::component::{ActiveTheme, Disableable, Icon, IconName, Sizable, StyledExt, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

pub(crate) use self::geometry::Place;
use self::geometry::{CARD_W, HEADER_H, MARGIN, arrange, beside, card_height, curve, extent};
use crate::er_diagram::link::{self, Link, Mark};
use crate::er_diagram::zoom::{self, Rect, Viewport};
use crate::form::{self, ToolButton as _};
use crate::i18n::{t, t_with};
use crate::scrollbars::HoverScrollbar as _;
use crate::spinner::Spinner;
use crate::state::{set_setting_bool, setting_bool};
use crate::tokens::{DIMMED, ICON_XS, RADIUS, TEXT_2XS, TEXT_SM, TEXT_XS};
use crate::{algebra_graph, dialogs, er_diagram, list_nav, schema, theme};

// A table dragged from the schema tree onto the canvas.
#[derive(Clone)]
pub struct TableDrag {
    pub connection_id: String,
    pub schema: String,
    pub table: String,
}

impl Render for TableDrag {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        chip(self.table.clone().into(), Lucide::Table2, cx)
    }
}

// A column dragged onto another table's, to join on them.
#[derive(Clone)]
struct LinkDrag(ColumnRef, SharedString);

impl Render for LinkDrag {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        chip(self.1.clone(), Lucide::Link, cx)
    }
}

// A card, dragged by its header.
#[derive(Clone)]
struct MoveDrag;

impl Render for MoveDrag {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        Empty
    }
}

fn chip(label: SharedString, icon: Lucide, cx: &App) -> impl IntoElement + use<> {
    let icon = Icon::new(icon).size(ICON_XS).text_color(cx.theme().muted_foreground);
    list_nav::drag_chip(h_flex().gap(rems(0.385)).child(icon).child(label), cx)
}

// A click that edits the design.
fn on_edit(
    this: &WeakEntity<QueryBuilder>,
    change: impl Fn(&mut Design) + 'static,
) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
    let this = this.clone();
    move |_, _, cx| {
        let _ = this.update(cx, |this, cx| this.edit(cx, &change));
    }
}

// What a card's place and folding are kept by: the alias, else the name with its schema.
fn card_key(table: &Table) -> String {
    match (&table.alias, table.qualifier.is_empty()) {
        (None, false) => format!("{}.{}", table.qualifier.join("."), table.name).to_lowercase(),
        _ => table.key().to_lowercase(),
    }
}

// A card's row: a column, or a note in place of them; rows share the card's height.
fn card_row() -> Div {
    h_flex().flex_1().min_h_0().px(rems(0.615)).gap(rems(0.462))
}

pub enum BuilderEvent {
    // The new SQL, and the SQL it was made from.
    Changed { base: String, sql: String },
    // Cards moved, which the session keeps.
    Moved,
    // The SQL view, to fix SQL the canvas can't show.
    EditSql,
}

struct Moving {
    ix: usize,
    from: Point<Pixels>,
    place: Place,
}

// A line of the join on `table`, between the cards at `ends`.
struct JoinLine {
    table: usize,
    ends: (usize, usize),
    link: Link,
}

// Whether the panel beside the canvas shows, for every builder.
const PANEL_KEY: &str = "barsql-builder-panel";

const CONTEXT: &str = "QueryBuilder";

// Undo and Redo on the canvas step through the tab's history; its fields keep their own.
pub fn init(cx: &mut App) {
    let context = Some(CONTEXT);
    cx.bind_keys([
        crate::actions::os_binding("secondary-z", Undo, context, cx),
        crate::actions::os_binding("secondary-shift-z", Redo, context, cx),
    ]);
    if !cfg!(target_os = "macos") {
        cx.bind_keys([KeyBinding::new("ctrl-y", Redo, context)]);
    }
}

// The columns a card lists, by index, and whether it offers more or fewer.
struct Rows {
    shown: Vec<usize>,
    toggle: bool,
}

impl Rows {
    fn lines(&self) -> usize {
        self.shown.len() + usize::from(self.toggle)
    }
}

// Each table's columns once loaded, with the rows its card lists, worked out once a frame.
type Cards = Vec<Option<(schema::Columns, Rows)>>;

// Each column's name and shown type.
type Labels = Rc<[(SharedString, SharedString)]>;

fn card_heights(cards: &Cards) -> Vec<f32> {
    cards.iter().map(|card| card_height(card.as_ref().map_or(1, |(_, rows)| rows.lines()))).collect()
}

// The row a column's card lists it on.
fn row_of(column: &ColumnRef, cards: &Cards) -> Option<usize> {
    let (columns, rows) = cards.get(column.table)?.as_ref()?;
    let at = columns.iter().position(|c| c.name.eq_ignore_ascii_case(&column.column))?;
    rows.shown.iter().position(|&shown| shown == at)
}

// A builder tab's query as tables on a canvas.
pub struct QueryBuilder {
    connection: ConnectionConfig,
    focus: FocusHandle,
    design: Design,
    // The SQL last read or written, read again as more columns load.
    source: String,
    problem: Option<ImportError>,
    places: Vec<Place>,
    // Places of tables a reread may bring back.
    remembered: HashMap<String, Place>,
    // Each table's schema and name in the schema cache.
    found: Vec<Option<(String, String)>>,
    // Tables with columns loaded, to read the SQL again when more are.
    known: usize,
    // Tables added here, to join by their foreign keys once their columns load.
    unjoined: Vec<String>,
    viewport: Viewport,
    // The zoom fitted to the view and that view's size, kept fitted till something else zooms.
    fitted: Option<(f32, Size<Pixels>)>,
    // Laid out by Arrange and not moved since, so laid out again as cards grow.
    auto: bool,
    // Centred, as the diagrams are, until a card is dragged or dropped; a kept layout starts where it was.
    centred: bool,
    // Its joins light up, as a focused ER table's keys do.
    hovered: Option<usize>,
    moving: Option<Moving>,
    // The column dragged to another, and the pointer.
    linking: Option<(ColumnRef, Point<Pixels>)>,
    // Cards that list every column, by table.
    expanded: HashSet<String>,
    // Columns a card has listed since the SQL was read, kept so a row doesn't vanish when unticked.
    sticky: HashSet<(String, String)>,
    panel: panel::Panel,
    // Keeps the panel's width once a drag has paused.
    width_save: Task<()>,
    // Columns asked for that haven't come; a failed load waits for a reload.
    asked: HashSet<(String, String)>,
    // The connection's schemas were listed when last looked; a disconnect or reload clears them.
    listed: bool,
    // A frame was asked for to measure a canvas with no room.
    measuring: bool,
    // The card last pressed, built even out of view so its menu or drag stays.
    pressed: Option<usize>,
    // Each card's remove button, to keep a focused card built.
    card_focus: Vec<FocusHandle>,
    // Each column list's names and shown types, by the list's address.
    labels: HashMap<usize, (schema::Columns, Labels)>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<BuilderEvent> for QueryBuilder {}

impl QueryBuilder {
    pub(crate) fn new(connection: ConnectionConfig, places: Vec<(String, Place)>, cx: &mut Context<Self>) -> Self {
        let subscriptions = vec![cx.observe_global::<schema::Schemas>(|this, cx| this.schema_changed(cx))];
        schema::ensure_loaded(&connection.id, connection.driver.clone(), cx);
        let centred = places.is_empty();
        let dialect = connection.driver.dialect().unwrap_or(SqlDialect::Postgres);
        Self {
            connection,
            focus: cx.focus_handle(),
            design: Design { dialect, ..Design::default() },
            source: String::new(),
            problem: None,
            places: vec![],
            remembered: places.into_iter().map(|(key, place)| (key.to_lowercase(), place)).collect(),
            found: vec![],
            known: 0,
            unjoined: vec![],
            viewport: Viewport::new(1., 1.),
            fitted: None,
            auto: false,
            centred,
            hovered: None,
            moving: None,
            linking: None,
            expanded: HashSet::new(),
            sticky: HashSet::new(),
            panel: panel::Panel::default(),
            width_save: Task::ready(()),
            asked: HashSet::new(),
            listed: false,
            measuring: false,
            pressed: None,
            card_focus: vec![],
            labels: HashMap::new(),
            _subscriptions: subscriptions,
        }
    }

    fn dialect(&self) -> SqlDialect {
        self.connection.driver.dialect().unwrap_or(SqlDialect::Postgres)
    }

    pub(crate) fn focus_handle(&self) -> FocusHandle {
        self.focus.clone()
    }

    // The SQL last read or written.
    pub(crate) fn source(&self) -> &str {
        &self.source
    }

    // Nothing once every table and item is gone.
    fn sql(&self) -> String {
        match self.design.tables.is_empty() && self.design.items.is_empty() {
            true => String::new(),
            false => design::render(&self.design, &self.connection.driver),
        }
    }

    // By table name, for the session; none for a layout of its own, which is laid out again.
    pub(crate) fn places(&self) -> Vec<(String, Place)> {
        if self.auto {
            return Vec::new();
        }
        let mut places = self.remembered.clone();
        for (table, place) in self.design.tables.iter().zip(&self.places) {
            places.insert(card_key(table), *place);
        }
        let mut places: Vec<(String, Place)> = places.into_iter().collect();
        places.sort_by(|a, b| a.0.cmp(&b.0));
        places
    }

    pub(crate) fn set_connection(&mut self, connection: ConnectionConfig, cx: &mut Context<Self>) {
        if connection.id != self.connection.id {
            self.found.clear();
            self.asked.clear();
        }
        self.connection = connection;
        self.design.dialect = self.dialect();
        self.labels.clear();
        self.resolve(cx);
        cx.notify();
    }

    // One it can't read keeps the last design, greyed out.
    pub(crate) fn load(&mut self, sql: &str, cx: &mut Context<Self>) {
        self.source = sql.to_string();
        self.asked.clear();
        let named = barsql_sql::lang::qualifiers(sql, Some(&self.connection.driver));
        schema::load_named_schemas(&self.connection.id, &named, cx);
        match self.import(sql, cx) {
            Ok(design) => {
                self.problem = None;
                self.set_design(design, cx);
            }
            Err(problem) => self.problem = Some(problem),
        }
        cx.notify();
    }

    fn import(&self, sql: &str, cx: &App) -> Result<Design, ImportError> {
        let columns = |table: &Table| {
            let (schema, name) = self.find(table, cx)?;
            let columns = schema::get(cx, &self.connection.id)?.columns(&schema, &name)?;
            Some(columns.iter().map(|c| c.name.clone()).collect())
        };
        // Blank SQL reads as the default design, which has PostgreSQL's rules.
        design::import(sql, &self.connection.driver, &columns)
            .map(|design| Design { dialect: self.dialect(), ..design })
    }

    // Tables it already had keep their places, and what the schema cache found for them.
    fn set_design(&mut self, design: Design, cx: &mut Context<Self>) {
        for (table, place) in self.design.tables.iter().zip(&self.places) {
            self.remembered.insert(card_key(table), *place);
        }
        let same = |a: &Table, b: &Table| a.name.eq_ignore_ascii_case(&b.name) && a.qualifier == b.qualifier;
        let found: Vec<Option<(String, String)>> = design
            .tables
            .iter()
            .map(|table| {
                let old = self.design.tables.iter().position(|old| same(old, table))?;
                self.found.get(old).cloned().flatten()
            })
            .collect();
        let keys = |design: &Design| design.tables.iter().map(card_key).collect::<Vec<_>>();
        let unchanged = keys(&self.design) == keys(&design);
        self.design = design;
        self.found = found;
        self.sticky.clear();
        self.resolve(cx);
        let kept: Vec<Option<Place>> =
            self.design.tables.iter().map(|t| self.remembered.get(&card_key(t)).copied()).collect();
        self.auto = kept.iter().all(Option::is_none) || (self.auto && unchanged);
        if self.auto {
            self.places = arrange(&self.design, &self.heights(cx));
            self.centred = true;
            return;
        }
        let mut placed: Vec<Place> = kept.iter().flatten().copied().collect();
        self.places = kept
            .into_iter()
            .map(|place| {
                place.unwrap_or_else(|| {
                    let place = beside(&placed);
                    placed.push(place);
                    place
                })
            })
            .collect();
        if self.centred {
            self.centre();
        }
    }

    // Moves the cards together so they start at the margin, for the canvas to centre them.
    fn centre(&mut self) {
        let left = self.places.iter().map(|place| place.x).fold(f32::INFINITY, f32::min);
        let top = self.places.iter().map(|place| place.y).fold(f32::INFINITY, f32::min);
        if left.is_finite() {
            for place in &mut self.places {
                *place = Place::new(place.x - left + MARGIN, place.y - top + MARGIN);
            }
        }
        self.centred = true;
    }

    // Stops centring, moving the cards to where they're drawn; returns the shift in rems.
    fn pin(&mut self, rem: Pixels) -> Place {
        if !self.centred {
            return Place::default();
        }
        self.centred = false;
        let (scale, margin) = (rem * self.viewport.zoom, self.viewport.margin(rem, self.viewport.zoom));
        let shift = Place::new((margin.x - zoom::PAD) / scale, (margin.y - zoom::PAD) / scale);
        for place in &mut self.places {
            *place = Place::new(place.x + shift.x, place.y + shift.y);
        }
        shift
    }

    fn edit(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut Design)) {
        if self.problem.is_some() {
            return;
        }
        let before = self.design.clone();
        change(&mut self.design);
        if self.design == before {
            return;
        }
        self.places.resize(self.design.tables.len(), Place::default());
        self.found.resize(self.design.tables.len(), None);
        let sql = self.sql();
        let base = std::mem::replace(&mut self.source, sql.clone());
        cx.emit(BuilderEvent::Changed { base, sql });
        cx.notify();
    }

    // The keys leave the panel's fields first, so typing can't land in the next row.
    fn remove(&mut self, window: &mut Window, cx: &mut Context<Self>, change: impl FnOnce(&mut Design)) {
        window.focus(&self.focus, cx);
        self.edit(cx, change);
    }

    // The table as the schema cache lists it: in its own schema, else the default one first.
    fn find(&self, table: &Table, cx: &App) -> Option<(String, String)> {
        let mut loaded: Vec<(&str, &[TableInfo])> = schema::get(cx, &self.connection.id)?.loaded_tables();
        let wanted = table.qualifier.last().filter(|schema| !schema.is_empty());
        let default = self.connection.default_browse_schema();
        loaded.sort_by_key(|(schema, _)| !schema.eq_ignore_ascii_case(&default));
        loaded.into_iter().find_map(|(schema, tables)| {
            if wanted.is_some_and(|wanted| !wanted.eq_ignore_ascii_case(schema)) {
                return None;
            }
            let found = tables.iter().find(|t| t.name.eq_ignore_ascii_case(&table.name))?;
            Some((schema.to_string(), found.name.clone()))
        })
    }

    // Only tables not found yet ask for columns: each ask wakes the cache's observers, this one included.
    // Asking connects, so it waits for the schemas to list again after a disconnect.
    fn resolve(&mut self, cx: &mut Context<Self>) {
        let id = self.connection.id.clone();
        let listed = schema::get(cx, &id).is_some_and(|entry| entry.schemas().is_some());
        if self.listed && !listed {
            self.found.clear();
            self.asked.clear();
        }
        self.listed = listed;
        let mut unknown = vec![];
        self.found.resize(self.design.tables.len(), None);
        for ix in 0..self.design.tables.len() {
            if self.found[ix].is_none() {
                self.found[ix] = self.find(&self.design.tables[ix], cx);
            }
            let Some(key) = self.found[ix].clone() else {
                unknown.extend(self.design.tables[ix].qualifier.last().cloned());
                continue;
            };
            let entry = schema::get(cx, &id);
            if entry.is_some_and(|entry| entry.columns(&key.0, &key.1).is_some()) {
                self.asked.remove(&key);
            } else if listed
                && !entry.is_some_and(|entry| entry.columns_loading(&key.0, &key.1))
                && self.asked.insert(key.clone())
            {
                drop(schema::columns(&id, &key.0, &key.1, cx));
            }
        }
        schema::load_named_schemas(&id, &unknown, cx);
    }

    fn columns_failed(&self, ix: usize, cx: &App) -> bool {
        let Some(key) = self.found.get(ix).cloned().flatten() else { return false };
        let loading = schema::get(cx, &self.connection.id).is_some_and(|entry| entry.columns_loading(&key.0, &key.1));
        self.asked.contains(&key) && !loading
    }

    // Found, with columns still to come.
    fn columns_pending(&self, ix: usize, cx: &App) -> bool {
        self.found.get(ix).is_some_and(Option::is_some)
            && self.columns(ix, cx).is_none()
            && !self.columns_failed(ix, cx)
    }

    fn schema_changed(&mut self, cx: &mut Context<Self>) {
        self.resolve(cx);
        let known = (0..self.design.tables.len()).filter(|&ix| self.columns(ix, cx).is_some()).count();
        if known == self.known {
            return;
        }
        self.known = known;
        // More columns can tell which table an unqualified name belongs to.
        if self.problem.is_none()
            && let Ok(mut design) = self.import(&self.source, cx)
        {
            design.filters = keep_unfinished(&self.design.filters, design.filters);
            design.having = keep_unfinished(&self.design.having, design.having);
            if design != self.design {
                self.set_design(design, cx);
            }
        }
        if self.auto {
            self.places = arrange(&self.design, &self.heights(cx));
            // Fitted to cards that had yet to grow, it fits them again.
            if self.fitted.is_some_and(|(zoom, _)| zoom == self.viewport.zoom) {
                self.fitted = None;
            }
            cx.emit(BuilderEvent::Moved);
        }
        self.join_new_tables(cx);
        cx.notify();
    }

    fn columns(&self, ix: usize, cx: &App) -> Option<schema::Columns> {
        let (schema, name) = self.found.get(ix)?.as_ref()?;
        schema::get(cx, &self.connection.id)?.columns(schema, name).cloned()
    }

    #[cfg(feature = "snapshot")]
    pub(crate) fn fitted(&self) -> bool {
        self.fitted.is_some()
    }

    // The id a card's row for this column registers its name under, `("qb-column-name", id)`.
    #[cfg(feature = "snapshot")]
    pub(crate) fn column_id(&self, table: &str, column: &str, cx: &App) -> Option<usize> {
        let ix = self.design.tables.iter().position(|t| t.name == table)?;
        let row = self.columns(ix, cx)?.iter().position(|c| c.name == column)?;
        Some(ix * 10_000 + row)
    }

    fn cards(&self, cx: &App) -> Cards {
        (0..self.design.tables.len())
            .map(|ix| {
                let columns = self.columns(ix, cx)?;
                let rows = self.rows(ix, &columns)?;
                Some((columns, rows))
            })
            .collect()
    }

    fn heights(&self, cx: &App) -> Vec<f32> {
        card_heights(&self.cards(cx))
    }

    // A layout of its own follows the cards as they grow and go.
    fn rearrange(&mut self, cx: &App) {
        if self.auto {
            self.places = arrange(&self.design, &self.heights(cx));
        }
    }

    // Every column of an expanded card; else its keys and what the query uses.
    fn rows(&self, ix: usize, columns: &[ColumnInfo]) -> Option<Rows> {
        let key = card_key(self.design.tables.get(ix)?);
        let wanted: Vec<usize> = (0..columns.len())
            .filter(|&c| {
                let column = &columns[c];
                column.is_primary
                    || column.is_foreign
                    || self.design.uses(&ColumnRef::new(ix, &column.name))
                    || self.sticky.contains(&(key.clone(), column.name.to_lowercase()))
            })
            .collect();
        let toggle = wanted.len() < columns.len();
        Some(match self.expanded.contains(&key) {
            true => Rows { shown: (0..columns.len()).collect(), toggle },
            false => Rows { shown: wanted, toggle },
        })
    }

    // What a folded card lists stays listed until it's folded again.
    fn remember_rows(&mut self, cards: &Cards) {
        for (ix, card) in cards.iter().enumerate() {
            let Some((columns, rows)) = card else { continue };
            let key = card_key(&self.design.tables[ix]);
            if !self.expanded.contains(&key) {
                self.sticky.extend(rows.shown.iter().map(|&c| (key.clone(), columns[c].name.to_lowercase())));
            }
        }
    }

    fn toggle_rows(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(table) = self.design.tables.get(ix) else { return };
        let key = card_key(table);
        if !self.expanded.remove(&key) {
            self.expanded.insert(key);
        } else {
            self.sticky.retain(|(table, _)| *table != key);
        }
        self.rearrange(cx);
        cx.notify();
    }

    // A table from the tree or the menu, at `at` or beside the rest, joined by its foreign keys once they load.
    pub(crate) fn add_table(&mut self, schema: &str, name: &str, at: Option<Place>, cx: &mut Context<Self>) {
        if self.problem.is_some() {
            return;
        }
        let elsewhere = Dialect::for_driver(&self.connection.driver).qualify_tables
            && !schema.eq_ignore_ascii_case(&self.connection.default_browse_schema());
        let qualifier = if elsewhere { vec![schema.to_string()] } else { vec![] };
        let place = at.unwrap_or_else(|| beside(&self.places));
        let mut key = String::new();
        self.edit(cx, |design| {
            let ix = design.add_table(qualifier, name);
            key = card_key(&design.tables[ix]);
        });
        self.expanded.insert(key.clone());
        if let Some(last) = self.places.last_mut() {
            *last = place;
        }
        self.auto &= at.is_none();
        self.rearrange(cx);
        self.unjoined.push(key);
        self.resolve(cx);
        self.join_new_tables(cx);
        cx.emit(BuilderEvent::Moved);
    }

    // Joins each table added here to the others on the first foreign key between them, either way.
    fn join_new_tables(&mut self, cx: &mut Context<Self>) {
        let mut links = vec![];
        for key in std::mem::take(&mut self.unjoined) {
            let Some(new) = self.design.tables.iter().position(|t| card_key(t) == key) else { continue };
            let Some(columns) = self.columns(new, cx) else {
                self.unjoined.push(key);
                continue;
            };
            if (0..self.design.tables.len()).any(|other| other != new && self.columns_pending(other, cx)) {
                self.unjoined.push(key);
                continue;
            }
            for other in (0..self.design.tables.len()).filter(|&other| other != new) {
                let Some(theirs) = self.columns(other, cx) else { continue };
                let (Some(Some(here)), Some(Some(there))) = (self.found.get(new), self.found.get(other)) else {
                    continue;
                };
                let out = first_key(key_pairs(&columns, here, there, &theirs));
                let pairs: Vec<(ColumnRef, ColumnRef)> = match out.is_empty() {
                    false => out.into_iter().map(|(a, b)| (ColumnRef::new(new, a), ColumnRef::new(other, b))).collect(),
                    true => first_key(key_pairs(&theirs, there, here, &columns))
                        .into_iter()
                        .map(|(a, b)| (ColumnRef::new(other, a), ColumnRef::new(new, b)))
                        .collect(),
                };
                links.extend(pairs);
            }
        }
        if !links.is_empty() {
            self.edit(cx, |design| {
                for (a, b) in links {
                    design.link(a, b);
                }
            });
        }
    }

    fn remove_table(&mut self, ix: usize, cx: &mut Context<Self>) {
        if self.problem.is_some() || ix >= self.design.tables.len() {
            return;
        }
        if ix < self.places.len() {
            let place = self.places.remove(ix);
            self.remembered.insert(card_key(&self.design.tables[ix]), place);
        }
        self.hovered = None;
        self.pressed = None;
        if ix < self.found.len() {
            self.found.remove(ix);
        }
        self.edit(cx, |design| design.remove_table(ix));
        self.rearrange(cx);
    }

    fn arrange(&mut self, cx: &mut Context<Self>) {
        self.auto = true;
        self.places = arrange(&self.design, &self.heights(cx));
        self.centred = true;
        self.viewport.scroll.set_offset(point(px(0.), px(0.)));
        cx.emit(BuilderEvent::Moved);
        cx.notify();
    }

    fn viewport(this: &mut Self) -> &mut Viewport {
        &mut this.viewport
    }

    fn fit(&mut self, rem: Pixels, cx: &mut Context<Self>) {
        if !self.centred {
            self.centre();
            cx.emit(BuilderEvent::Moved);
        }
        let (width, height) = extent(&self.places, &self.heights(cx));
        self.viewport.zoom = zoom::fit(size(rem * width, rem * height), self.viewport.room());
        self.viewport.scroll.set_offset(point(px(0.), px(0.)));
    }

    // A point in the window as one on the canvas, in rems.
    fn on_canvas(&self, at: Point<Pixels>, rem: Pixels) -> Place {
        let origin = self.viewport.in_window((0., 0.), rem);
        let scale = rem * self.viewport.zoom;
        Place::new((at.x - origin.x) / scale, (at.y - origin.y) / scale)
    }

    // From this database, or where databases are schemas, from another on the same server.
    fn dropped_table(&mut self, drag: &TableDrag, window: &Window, cx: &mut Context<Self>) {
        let by_database = self.connection.driver.capabilities().default_schema == DefaultSchema::Database;
        let here = drag.connection_id == self.connection.id
            || (by_database && scope::same_connection(&drag.connection_id, &self.connection.id));
        if !here {
            return;
        }
        let at = self.on_canvas(window.mouse_position(), window.rem_size());
        let shift = self.pin(window.rem_size());
        let (x, y) = (at.x + shift.x - CARD_W / 2., at.y + shift.y - HEADER_H / 2.);
        self.add_table(&drag.schema, &drag.table, Some(Place::new(x.max(0.), y.max(0.))), cx);
    }

    fn drag_card(&mut self, at: Point<Pixels>, rem: Pixels, cx: &mut Context<Self>) {
        if self.moving.is_none() {
            return;
        }
        let shift = self.pin(rem);
        let Some(moving) = &mut self.moving else { return };
        moving.place = Place::new(moving.place.x + shift.x, moving.place.y + shift.y);
        let scale = rem * self.viewport.zoom;
        let (dx, dy) = ((at.x - moving.from.x) / scale, (at.y - moving.from.y) / scale);
        let place = Place::new((moving.place.x + dx).max(0.), (moving.place.y + dy).max(0.));
        if let Some(slot) = self.places.get_mut(moving.ix) {
            *slot = place;
            self.auto = false;
            cx.emit(BuilderEvent::Moved);
            cx.notify();
        }
    }

    fn set_alias(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(table) = self.design.tables.get(ix) else { return };
        let prompt = dialogs::Prompt {
            title: t_with(cx, "queryBuilder.aliasTitle", &[("table", &table.name)]),
            description: None,
            label: t(cx, "queryBuilder.aliasLabel"),
            placeholder: t(cx, "queryBuilder.aliasPlaceholder"),
            initial: table.alias.clone().unwrap_or_default(),
            confirm: t(cx, "queryBuilder.aliasConfirm"),
        };
        let this = cx.entity().downgrade();
        dialogs::prompt(prompt, window, cx, move |alias, _, cx| {
            let _ = this.update(cx, |this, cx| {
                let alias = Some(alias.trim().to_string()).filter(|alias| !alias.is_empty());
                this.edit(cx, |design| {
                    if let Some(table) = design.tables.get_mut(ix) {
                        table.alias = alias;
                    }
                });
            });
        });
    }

    // For the tab's toolbar, after the view switch; the picker goes first so help stays above the panel's buttons.
    pub(crate) fn tools(&self, picker: Option<AnyElement>, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let modifier = if cfg!(target_os = "macos") { "⌘" } else { "Ctrl" };
        let panel = setting_bool(cx, PANEL_KEY, true);
        let panel_icon = if panel { IconName::PanelRightClose } else { IconName::PanelRightOpen };
        // As the ER diagram's toolbar has them.
        let tool = |id: &'static str, icon: Icon| form::filter_button(id, icon).debug_selector(move || id.into());
        h_flex()
            .debug_selector(|| "qb-toolbar".into())
            .flex_1()
            .min_w_0()
            .gap(rems(0.615))
            .child(self.add_table_button(cx))
            .child(div().flex_1())
            .children(picker)
            .child(zoom::buttons("qb", &self.viewport, true, Self::viewport, cx))
            .child(tool("qb-fit", Icon::new(Lucide::Scan)).tooltip(t(cx, "erDiagram.fitTooltip")).on_click(
                cx.listener(|this, _, window, cx| {
                    this.fit(window.rem_size(), cx);
                    cx.notify();
                }),
            ))
            .child(
                tool("qb-arrange", Icon::new(IconName::LayoutDashboard))
                    .tooltip(t(cx, "queryBuilder.arrange"))
                    .on_click(cx.listener(|this, _, _, cx| this.arrange(cx))),
            )
            .child(
                tool("qb-panel-toggle", Icon::new(panel_icon))
                    .tooltip(t(cx, if panel { "queryBuilder.hidePanel" } else { "queryBuilder.showPanel" }))
                    .on_click(cx.listener(move |_, _, _, cx| {
                        set_setting_bool(cx, PANEL_KEY, !panel);
                        cx.notify();
                    })),
            )
            .child(tool("qb-help", Icon::new(Lucide::CircleQuestionMark)).ghost().tooltip(t_with(
                cx,
                "queryBuilder.hint",
                &[("modifier", modifier)],
            )))
    }

    // The connection's tables: the default schema's in the menu, each other loaded schema's in its own.
    fn add_table_button(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let this = cx.entity().downgrade();
        let (id, default) = (self.connection.id.clone(), self.connection.default_browse_schema());
        Button::new("qb-add-table")
            .debug_selector(|| "qb-add-table".into())
            .tool(Icon::new(IconName::Plus), ICON_XS, t(cx, "queryBuilder.addTable"))
            .disabled(self.problem.is_some())
            .dropdown_menu(move |mut menu, window, cx| {
                let loaded: Vec<(String, Vec<String>)> = schema::get(cx, &id)
                    .map(|entry| entry.loaded_tables())
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(schema, tables)| (schema.to_string(), tables.iter().map(|t| t.name.clone()).collect()))
                    .filter(|(_, tables): &(String, Vec<String>)| !tables.is_empty())
                    .collect();
                if loaded.is_empty() {
                    return menu.item(PopupMenuItem::new(t(cx, "queryBuilder.noTables")).disabled(true));
                }
                let (own, others): (Vec<_>, Vec<_>) =
                    loaded.into_iter().partition(|(schema, _)| schema.eq_ignore_ascii_case(&default));
                for (schema, tables) in own {
                    for table in tables {
                        menu = menu.item(table_item(this.clone(), schema.clone(), table));
                    }
                }
                for (schema, tables) in others {
                    let this = this.clone();
                    menu = menu.submenu(schema.clone(), window, cx, move |menu, _, _| {
                        let items = tables.iter().map(|table| table_item(this.clone(), schema.clone(), table.clone()));
                        items.fold(menu, PopupMenu::item).scrollable(true)
                    });
                }
                menu.scrollable(true)
            })
    }

    // SQL the canvas can't show greys it out until the SQL is fixed.
    fn problem_bar(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let problem = self.problem.as_ref()?;
        Some(
            form::warning_bar(problem_text(problem, &self.source, cx), cx)
                .debug_selector(|| "qb-problem".into())
                .child(
                    Button::new("qb-problem-edit")
                        .debug_selector(|| "qb-problem-edit".into())
                        .small()
                        .label(t(cx, "queryBuilder.editSql"))
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(BuilderEvent::EditSql))),
                ),
        )
    }

    // Each join's lines: column to column, ended as the ER diagram ends keys, or header to header for a condition with
    // no pair.
    fn curves(&self, cards: &Cards) -> Vec<JoinLine> {
        let mut out = vec![];
        let mark = |column: &ColumnRef, other: usize| self.mark_of(column, other, cards);
        for (ix, table) in self.design.tables.iter().enumerate() {
            let Some(join) = &table.join else { continue };
            let end = |column: &ColumnRef| Some((*self.places.get(column.table)?, row_of(column, cards)));
            for pair in &join.on {
                let (left, right) = (&pair.left, &pair.right);
                if let (Some(a), Some(b)) = (end(left), end(right)) {
                    let link = curve(a, b, (mark(left, right.table), mark(right, left.table)));
                    out.push(JoinLine { table: ix, ends: (left.table, right.table), link });
                }
            }
            let before = ix.checked_sub(1).and_then(|prev| self.places.get(prev).copied());
            if let (Some(prev), Some(&place)) = (before, self.places.get(ix)) {
                for column in &join.using {
                    let (here, there) = (ColumnRef::new(ix, column), ColumnRef::new(ix - 1, column));
                    let marks = (mark(&here, ix - 1), mark(&there, ix));
                    let link = curve((place, row_of(&here, cards)), (prev, row_of(&there, cards)), marks);
                    out.push(JoinLine { table: ix, ends: (ix, ix - 1), link });
                }
                if join.on.is_empty() && join.using.is_empty() {
                    let link = curve((place, None), (prev, None), (Mark::None, Mark::None));
                    out.push(JoinLine { table: ix, ends: (ix, ix - 1), link });
                }
            }
        }
        out
    }

    // A bar for a primary key, a crow's foot for a foreign key to the other end's table.
    fn mark_of(&self, column: &ColumnRef, other: usize, cards: &Cards) -> Mark {
        let Some((columns, _)) = cards.get(column.table).and_then(Option::as_ref) else { return Mark::None };
        let Some(info) = columns.iter().find(|c| c.name.eq_ignore_ascii_case(&column.column)) else {
            return Mark::None;
        };
        let found = |ix: usize| self.found.get(ix).and_then(Option::as_ref);
        let points = match (found(column.table), found(other)) {
            (Some((own, _)), Some((schema, table))) => info.references(own, schema, table),
            _ => false,
        };
        match (info.is_primary, points) {
            (true, _) => Mark::One,
            (false, true) => Mark::Many,
            (false, false) => Mark::None,
        }
    }

    // What a card without columns says, and whether it's still loading.
    fn note(&self, ix: usize, cx: &App) -> (&'static str, bool) {
        let entry = schema::get(cx, &self.connection.id);
        let unlisted = entry.filter(|entry| entry.schemas().is_none() && !entry.loading());
        if self.columns_failed(ix, cx) {
            ("queryBuilder.columnsFailed", false)
        } else if let Some(entry) = unlisted {
            (if entry.error().is_some() { "queryBuilder.schemaFailed" } else { "queryBuilder.disconnected" }, false)
        } else if self.found.get(ix).is_some_and(Option::is_some) || entry.is_none_or(|entry| entry.loading()) {
            ("queryBuilder.loading", true)
        } else {
            ("queryBuilder.unknownTable", false)
        }
    }

    fn card(&self, ix: usize, cards: &Cards, labels: &Labels, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let table = &self.design.tables[ix];
        let place = self.places.get(ix).copied().unwrap_or_default();
        let (note, loading) = self.note(ix, cx);
        let card = cards.get(ix).and_then(Option::as_ref);
        let rows: Vec<AnyElement> = match card {
            Some((columns, listed)) => {
                let mut rows: Vec<AnyElement> =
                    listed.shown.iter().map(|&c| self.column_row(ix, c, &columns[c], &labels[c], cx)).collect();
                if listed.toggle {
                    rows.push(self.more_row(ix, columns.len() - listed.shown.len(), cx));
                }
                rows
            }
            _ => vec![
                card_row()
                    .debug_selector(move || format!("qb-note-{ix}"))
                    .text_size(TEXT_XS)
                    .text_color(theme.muted_foreground)
                    .when(loading, |el| el.child(Spinner::new(ICON_XS)))
                    .child(t(cx, note))
                    .into_any_element(),
            ],
        };
        let height = card_height(card.map_or(1, |(_, listed)| listed.lines()));
        let target = self.linking.as_ref().is_some_and(|(from, _)| from.table != ix);
        let alias = table.alias.clone().map(|alias| er_diagram::alias_label(alias, cx));
        let header = h_flex()
            .id(("qb-header", ix))
            .debug_selector(move || format!("qb-header-{ix}"))
            .h(rems(HEADER_H))
            .flex_none()
            .px(rems(0.615))
            .gap(rems(0.462))
            .bg(theme.secondary)
            .border_b_1()
            .border_color(theme.border)
            .cursor_grab()
            .child(Icon::new(Lucide::Table2).size(ICON_XS).text_color(theme.muted_foreground))
            .child(div().min_w_0().truncate().font_semibold().child(table.name.clone()))
            .children(alias)
            .child(div().flex_1())
            .child(
                er_diagram::header_button(("qb-remove", ix), Icon::new(Lucide::X))
                    .when_some(self.card_focus.get(ix), |button, focus| button.track_focus(focus))
                    .debug_selector(move || format!("qb-remove-{ix}"))
                    .tooltip(t(cx, "queryBuilder.removeTable"))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        window.focus(&this.focus, cx);
                        this.remove_table(ix, cx);
                    })),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, _, _| {
                    if let Some(&place) = this.places.get(ix) {
                        this.moving = Some(Moving { ix, from: event.position, place });
                    }
                }),
            )
            .on_drag(MoveDrag, |drag, _, _, cx| cx.new(|_| drag.clone()))
            .context_menu(self.table_menu(ix, cx));
        v_flex()
            .id(("qb-card", ix))
            .debug_selector(move || format!("qb-card-{ix}"))
            .absolute()
            .left(rems(place.x))
            .top(rems(place.y))
            .w(rems(CARD_W))
            .h(rems(height))
            .overflow_hidden()
            .rounded(RADIUS)
            .border_1()
            .border_color(if target { theme.primary.opacity(0.5) } else { theme.border })
            .bg(theme::opaque(theme.background))
            .text_size(TEXT_SM)
            .capture_any_mouse_down(cx.listener(move |this, _: &MouseDownEvent, _, _| this.pressed = Some(ix)))
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                if er_diagram::track_hover(&mut this.hovered, ix, *hovered) {
                    cx.notify();
                }
            }))
            .child(header)
            .child(er_diagram::box_body(rows))
            .into_any_element()
    }

    fn table_menu(
        &self,
        ix: usize,
        cx: &Context<Self>,
    ) -> impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static {
        let this = cx.entity().downgrade();
        move |menu, _, cx| {
            let (alias, remove) = (this.clone(), this.clone());
            let all = on_edit(&this, move |design| design.add_item(Item::All(Some(ix))));
            menu.item(PopupMenuItem::new(t(cx, "queryBuilder.setAlias")).on_click(move |_, window, cx| {
                let _ = alias.update(cx, |this, cx| this.set_alias(ix, window, cx));
            }))
            .item(PopupMenuItem::new(t(cx, "queryBuilder.allColumns")).on_click(all))
            .separator()
            .item(PopupMenuItem::new(t(cx, "queryBuilder.removeTable")).on_click(move |_, _, cx| {
                let _ = remove.update(cx, |this, cx| this.remove_table(ix, cx));
            }))
        }
    }

    // "+N columns" on a folded card, "Show fewer" on an unfolded one.
    fn more_row(&self, ix: usize, hidden: usize, cx: &mut Context<Self>) -> AnyElement {
        let (icon, label) = match hidden {
            0 => (IconName::ChevronUp, t(cx, "queryBuilder.fewerColumns")),
            n => (IconName::ChevronDown, crate::i18n::t_count(cx, "queryBuilder.moreColumns", n as i64, &[])),
        };
        let theme = cx.theme();
        let hover = theme.accent;
        card_row()
            .id(("qb-more", ix))
            .debug_selector(move || format!("qb-more-{ix}"))
            .cursor_pointer()
            .hover(move |style| style.bg(hover))
            .text_size(TEXT_XS)
            .text_color(theme.muted_foreground)
            .child(Icon::new(icon).size(ICON_XS))
            .child(label)
            .on_click(cx.listener(move |this, _, _, cx| this.toggle_rows(ix, cx)))
            .into_any_element()
    }

    // A click picks the column, a drag onto another table's column joins them, and the menu has the rest.
    fn column_row(
        &self,
        ix: usize,
        row: usize,
        column: &ColumnInfo,
        (name, data_type): &(SharedString, SharedString),
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let target = ColumnRef::new(ix, &column.name);
        let picked = self.design.picked(&target);
        let aggregate = self.design.aggregate_of(&target);
        let sort = self.design.sort_of(&target);
        let filtered = self.design.filters_on(&target);
        let label: SharedString = self.shown(&Operand::Column(target.clone())).into();
        let theme = cx.theme();
        let key = match (column.is_primary, column.is_foreign) {
            (true, _) => Some(Icon::new(Lucide::KeyRound).size(ICON_XS).text_color(theme.warning)),
            (false, true) => Some(Icon::new(Lucide::Link).size(ICON_XS).text_color(theme.primary)),
            _ => None,
        };
        let mark = form::check_mark(picked.then_some(theme.primary), cx);
        let badge = aggregate.map(|func| form::badge(func.name(), theme.primary).flex_none());
        let arrow = sort.map(|desc| {
            let arrow = if desc { IconName::ArrowDown } else { IconName::ArrowUp };
            Icon::new(arrow).size(ICON_XS).text_color(theme.primary)
        });
        let hover = theme.accent;
        let (toggled, dropped) = (target.clone(), target.clone());
        card_row()
            .id(("qb-column", ix * 10_000 + row))
            .debug_selector(move || format!("qb-column-{ix}-{row}"))
            .cursor_pointer()
            .hover(move |style| style.bg(hover))
            .drag_over::<LinkDrag>(|style, _, _, cx| style.bg(cx.theme().primary.opacity(0.2)))
            .child(mark)
            // Registered here, as the row's context menu takes no test support.
            .child(
                div()
                    .id(("qb-column-name", ix * 10_000 + row))
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(name.clone())
                    .test_support(),
            )
            .children(badge)
            .children(arrow)
            .when(filtered, |el| el.child(Icon::new(Lucide::Funnel).size(ICON_XS).text_color(theme.primary)))
            .children(key)
            .child(
                div()
                    .flex_none()
                    .max_w(rems(5.385))
                    .truncate()
                    .text_size(TEXT_XS)
                    .text_color(theme.muted_foreground)
                    .child(data_type.clone()),
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                let target = toggled.clone();
                this.edit(cx, |design| design.toggle_column(target));
            }))
            .on_drag(LinkDrag(target.clone(), label), |drag, _, _, cx| cx.new(|_| drag.clone()))
            .on_drop(cx.listener(move |this, drag: &LinkDrag, _, cx| {
                this.linking = None;
                let (from, to) = (drag.0.clone(), dropped.clone());
                this.edit(cx, |design| {
                    design.link(from, to);
                });
                cx.notify();
            }))
            .context_menu(self.column_menu(target, cx))
            .into_any_element()
    }

    fn column_menu(
        &self,
        target: ColumnRef,
        cx: &Context<Self>,
    ) -> impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static {
        let this = cx.entity().downgrade();
        let (current, sort) = (self.design.aggregate_of(&target), self.design.sort_of(&target));
        move |menu, window, cx| {
            let (weak, column) = (this.clone(), target.clone());
            let menu = menu.submenu(t(cx, "queryBuilder.aggregate"), window, cx, move |menu, _, cx| {
                let aggregate = |func: Option<Aggregate>| {
                    let column = column.clone();
                    on_edit(&weak, move |design| aggregate_column(design, &column, func))
                };
                let none = PopupMenuItem::new(t(cx, "queryBuilder.noAggregate")).checked(current.is_none());
                Aggregate::ALL.into_iter().fold(menu.item(none.on_click(aggregate(None))), |menu, func| {
                    let item = PopupMenuItem::new(func.name()).checked(current == Some(func));
                    menu.item(item.on_click(aggregate(Some(func))))
                })
            });
            let sorted = |desc: Option<bool>| {
                let target = target.clone();
                on_edit(&this, move |design| design.sort_column(target.clone(), desc))
            };
            let filter = {
                let target = target.clone();
                on_edit(&this, move |design| {
                    let left = Operand::Column(target.clone());
                    design.filters.push(Condition::Compare { left, op: Op::Eq, value: String::new() })
                })
            };
            let sorts = [
                (Some(false), "queryBuilder.sortAsc"),
                (Some(true), "queryBuilder.sortDesc"),
                (None, "queryBuilder.noSort"),
            ];
            sorts
                .into_iter()
                .fold(menu.separator(), |menu, (desc, key)| {
                    menu.item(PopupMenuItem::new(t(cx, key)).checked(sort == desc).on_click(sorted(desc)))
                })
                .separator()
                .item(PopupMenuItem::new(t(cx, "queryBuilder.filterColumn")).on_click(filter))
        }
    }

    // The join's kind on its first line, with a menu to change it or drop the join.
    fn join_label(&self, table: usize, at: (f32, f32), cx: &mut Context<Self>) -> Option<AnyElement> {
        let kind = self.design.tables.get(table)?.join.as_ref()?.kind;
        let this = cx.entity().downgrade();
        let offered = JoinKind::offered(self.dialect());
        let button = Button::new(("qb-join", table))
            .debug_selector(move || format!("qb-join-{table}"))
            .xsmall()
            .bg(theme::opaque(cx.theme().background))
            .child(div().text_size(TEXT_2XS).font_semibold().child(kind.keyword()))
            .dropdown_menu(move |menu, _, cx| {
                let menu = offered.iter().fold(menu, |menu, &choice| {
                    let label = t(cx, &format!("queryBuilder.join.{}", choice.keyword().to_lowercase()));
                    let pick = on_edit(&this, move |design| design.set_join_kind(table, choice));
                    menu.item(PopupMenuItem::new(label).checked(choice == kind).on_click(pick))
                });
                let remove = on_edit(&this, move |design| {
                    if let Some(table) = design.tables.get_mut(table) {
                        table.join = None;
                    }
                });
                menu.separator().item(PopupMenuItem::new(t(cx, "queryBuilder.removeJoin")).on_click(remove))
            });
        // Centred on the curve, whatever the label's width.
        let (w, h) = (6.154, 1.538);
        Some(
            h_flex()
                .absolute()
                .left(rems(at.0 - w / 2.))
                .top(rems(at.1 - h / 2.))
                .w(rems(w))
                .h(rems(h))
                .justify_center()
                .child(button)
                .into_any_element(),
        )
    }

    // Cards near the view, and those that must hear the pointer, keep a drag or menu, or hold focus.
    fn built(&mut self, near: Rect, cards: &Cards, window: &Window, cx: &mut Context<Self>) -> Vec<usize> {
        let count = self.design.tables.len();
        while self.card_focus.len() < count {
            self.card_focus.push(cx.focus_handle());
        }
        let heights = card_heights(cards);
        let kept = [
            self.hovered,
            self.pressed,
            self.moving.as_ref().map(|moving| moving.ix),
            self.linking.as_ref().map(|(from, _)| from.table),
            self.card_focus[..count].iter().position(|focus| focus.is_focused(window)),
        ];
        (0..count)
            .filter(|&ix| {
                let place = self.places.get(ix).copied().unwrap_or_default();
                let height = heights.get(ix).copied().unwrap_or_default();
                let room = Rect { left: place.x, top: place.y, right: place.x + CARD_W, bottom: place.y + height };
                near.meets(&room) || kept.contains(&Some(ix))
            })
            .collect()
    }

    // Kept while the column list is the same one, and dropped once no card lists it.
    fn labels_of(&mut self, ix: usize, cards: &Cards) -> Labels {
        let Some((columns, _)) = cards.get(ix).and_then(Option::as_ref) else { return Rc::from([]) };
        let at = Arc::as_ptr(columns) as usize;
        if let Some((_, labels)) = self.labels.get(&at) {
            return labels.clone();
        }
        self.labels.retain(|_, (kept, _)| cards.iter().flatten().any(|(columns, _)| Arc::ptr_eq(columns, kept)));
        let dialect = self.connection.driver.dialect();
        let labels: Labels =
            columns.iter().map(|c| (c.name.clone().into(), display_type(dialect, &c.data_type).into())).collect();
        self.labels.insert(at, (columns.clone(), labels.clone()));
        labels
    }

    fn canvas_area(&mut self, cards: &Cards, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme().clone();
        let rem = window.rem_size();
        let view = self.viewport.scroll.bounds().size;
        let (width, height) = extent(&self.places, &card_heights(cards));
        let refit = self.fitted.is_none_or(|(zoom, seen)| zoom == self.viewport.zoom && seen != view);
        if refit && !self.places.is_empty() {
            match view.width > px(0.) && view.height > px(0.) {
                true => {
                    let room = self.viewport.room();
                    self.viewport.zoom = zoom::fit(size(rem * width, rem * height), room).clamp(zoom::READABLE, 1.);
                    if self.fitted.is_none() {
                        self.viewport.scroll.set_offset(point(px(0.), px(0.)));
                    }
                    self.fitted = Some((self.viewport.zoom, view));
                    self.measuring = false;
                }
                // Once, for the first layout; a canvas squeezed to nothing waits for room instead.
                false if !self.measuring => {
                    self.measuring = true;
                    window.request_animation_frame();
                }
                false => {}
            }
        }
        // Never smaller than the view once cards are moved, so they stay put as it grows.
        let (scale, room) = (rem * self.viewport.zoom, self.viewport.room());
        let (width, height) = match self.centred {
            true => (width, height),
            false => (width.max(room.width / scale), height.max(room.height / scale)),
        };
        self.viewport.resize(width, height, false);
        if !cx.has_active_drag() {
            self.linking = None;
        }
        let curves = self.curves(cards);
        let mut labelled = HashSet::new();
        let labels: Vec<AnyElement> = curves
            .iter()
            .filter(|line| labelled.insert(line.table))
            .filter_map(|line| self.join_label(line.table, line.link.middle(), cx))
            .collect();
        let pending = self.linking.as_ref().and_then(|(from, at)| {
            let place = *self.places.get(from.table)?;
            let plain = (Mark::None, Mark::None);
            Some((curve((place, row_of(from, cards)), (place, None), plain).from, self.on_canvas(*at, rem)))
        });
        let edge = link::color(&theme, if self.hovered.is_some() { 0.15 } else { 0.6 });
        let accent = theme.primary;
        let at_hovered = |line: &&JoinLine| self.hovered.is_some_and(|card| line.ends.0 == card || line.ends.1 == card);
        let lit: Vec<Link> = curves.iter().filter(at_hovered).map(|line| line.link).collect();
        let lines: Vec<Link> = curves.into_iter().map(|line| line.link).collect();
        let built = self.viewport.visible(rem, er_diagram::CULL_SPARE).unwrap_or(Rect::ALL);
        let boxes: Vec<AnyElement> = self
            .built(built, cards, window, cx)
            .into_iter()
            .map(|ix| {
                let labels = self.labels_of(ix, cards);
                self.card(ix, cards, &labels, cx)
            })
            .collect();
        let content = div()
            .relative()
            .flex_none()
            .w(rems(width))
            .h(rems(height))
            .child(zoom::culled(built))
            .child(
                canvas(
                    |_, _, _| {},
                    move |bounds, _, window, _| paint_curves(&lines, pending, edge, accent, bounds, window),
                )
                .absolute()
                .inset_0(),
            )
            .children(boxes)
            .child(
                canvas(
                    |_, _, _| {},
                    move |bounds, _, window, _| {
                        let shown = Rect::shown(bounds, window);
                        for line in lit.iter().filter(|line| shown.meets(&line.rect())) {
                            link::paint(line, accent, true, bounds, window);
                        }
                    },
                )
                .absolute()
                .inset_0(),
            )
            .children(labels);
        let area = zoom::area("qb-canvas", &self.viewport, Self::viewport, cx)
            .debug_selector(|| "qb-canvas".into())
            .drag_over::<TableDrag>(|style, _, _, cx| style.bg(cx.theme().primary.opacity(0.06)))
            .on_drop(cx.listener(|this, drag: &TableDrag, window, cx| this.dropped_table(drag, window, cx)))
            .on_drag_move(cx.listener(|this, event: &DragMoveEvent<MoveDrag>, window, cx| {
                this.drag_card(event.event.position, window.rem_size(), cx)
            }))
            .on_drag_move(cx.listener(|this, event: &DragMoveEvent<LinkDrag>, _, cx| {
                this.linking = Some((event.drag(cx).0.clone(), event.event.position));
                cx.notify();
            }))
            .child(zoom::stage(zoom::zoomed(self.viewport.zoom, content)));
        let empty = self.design.tables.is_empty() && self.problem.is_none();
        zoom::canvas(&self.viewport, Self::viewport, theme.border, area, cx)
            .flex_1()
            .min_w_0()
            .h_full()
            .when(empty, |el| {
                el.child(
                    div()
                        .debug_selector(|| "qb-empty".into())
                        .absolute()
                        .inset_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(form::empty_state(Some(Icon::new(Lucide::Blocks)), t(cx, "queryBuilder.empty"), cx)),
                )
            })
            .hover_scrollbar(&self.viewport.scroll, ScrollbarAxis::Both)
    }
}

pub(crate) fn problem_text(problem: &ImportError, sql: &str, cx: &App) -> SharedString {
    match problem {
        ImportError::NotQuery => t(cx, "queryBuilder.notQuery"),
        ImportError::Unsupported(what) => t_with(cx, "queryBuilder.unsupported", &[("what", what)]),
        ImportError::Syntax(at) => {
            let near = algebra_graph::near(sql, *at);
            match near.is_empty() {
                true => t(cx, "queryBuilder.syntaxEnd"),
                false => t_with(cx, "queryBuilder.syntax", &[("near", &near)]),
            }
        }
    }
}

fn table_item(this: WeakEntity<QueryBuilder>, schema: String, table: String) -> PopupMenuItem {
    PopupMenuItem::new(table.clone()).icon(Icon::new(Lucide::Table2)).on_click(move |_, _, cx| {
        let _ = this.update(cx, |this, cx| this.add_table(&schema, &table, None, cx));
    })
}

// Picks the column if it isn't, then sets or clears its aggregate.
fn aggregate_column(design: &mut Design, target: &ColumnRef, func: Option<Aggregate>) {
    if !design.picked(target) {
        design.toggle_column(target.clone());
    }
    if let Some(item) = design.items.iter().position(|item| item.value().is_some_and(|value| value.reads(target))) {
        design.set_aggregate(item, func);
    }
}

// The joins' lines, and one from a dragged column to the pointer.
fn paint_curves(
    lines: &[Link],
    pending: Option<((f32, f32), Place)>,
    color: Hsla,
    accent: Hsla,
    bounds: Bounds<Pixels>,
    window: &mut Window,
) {
    let rem = window.rem_size();
    let at = |(x, y): (f32, f32)| point(bounds.left() + rem * x, bounds.top() + rem * y);
    let shown = Rect::shown(bounds, window);
    for line in lines.iter().filter(|line| shown.meets(&line.rect())) {
        link::paint(line, color, false, bounds, window);
    }
    if let Some((from, to)) = pending {
        let mut line = PathBuilder::stroke(px(2.));
        line.move_to(at(from));
        line.line_to(at((to.x, to.y)));
        if let Ok(line) = line.build() {
            window.paint_path(line, accent);
        }
    }
}

// Each foreign key of the columns of `from` (schema, table) that points at `to`: its name, the column and the one it
// references.
fn key_pairs(
    from: &[ColumnInfo],
    (own, _): &(String, String),
    (schema, to): &(String, String),
    theirs: &[ColumnInfo],
) -> Vec<(String, String, String)> {
    let primary = theirs.iter().find(|c| c.is_primary).map(|c| c.name.clone());
    from.iter()
        .filter(|c| c.references(own, schema, to))
        .filter_map(|c| {
            let target = match c.foreign_column.is_empty() {
                true => primary.clone()?,
                false => c.foreign_column.clone(),
            };
            Some((c.foreign_key.clone(), c.name.clone(), target))
        })
        .collect()
}

// Rows still being filled in, which the SQL leaves out, keep their places.
fn keep_unfinished(was: &[Condition], read: Vec<Condition>) -> Vec<Condition> {
    let mut read = read.into_iter();
    let mut out: Vec<Condition> = was
        .iter()
        .filter_map(|condition| if condition.complete() { read.next() } else { Some(condition.clone()) })
        .collect();
    out.extend(read);
    out
}

// Two keys to one table, like created_by and updated_by, are two joins.
fn first_key(pairs: Vec<(String, String, String)>) -> Vec<(String, String)> {
    let Some(first) = pairs.first().map(|(key, ..)| key.clone()) else { return vec![] };
    pairs.into_iter().filter(|(key, ..)| *key == first).map(|(_, column, target)| (column, target)).collect()
}

impl Render for QueryBuilder {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let blocked = self.problem.is_some();
        let cards = self.cards(cx);
        self.remember_rows(&cards);
        let canvas = self.canvas_area(&cards, window, cx);
        let panel = setting_bool(cx, PANEL_KEY, true).then(|| self.panel(window, cx));
        v_flex()
            .debug_selector(|| "query-builder".into())
            .key_context("QueryEditor QueryBuilder")
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &Undo, window, cx| this.pass_history(window, cx)))
            .on_action(cx.listener(|this, _: &Redo, window, cx| this.pass_history(window, cx)))
            .size_full()
            .bg(theme.background)
            .children(self.problem_bar(cx))
            .child(
                h_flex()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .on_drag_move(cx.listener(|this, event: &DragMoveEvent<panel::PanelDrag>, window, cx| {
                        panel::drag_width(event.bounds, event.event.position.x, window.rem_size(), cx);
                        this.width_save = cx.spawn(async move |_, cx| {
                            cx.background_executor().timer(panel::WIDTH_SAVE).await;
                            cx.update(panel::keep_width);
                        });
                        cx.notify();
                    }))
                    .child(canvas)
                    .children(panel)
                    .when(blocked, |el| {
                        el.opacity(DIMMED)
                            .child(div().debug_selector(|| "qb-blocked".into()).absolute().inset_0().occlude())
                    }),
            )
    }
}
