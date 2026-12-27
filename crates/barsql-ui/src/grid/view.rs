use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;

use barsql_core::SqlDialect;
use barsql_db::{ColumnMeta, ResultChunk, ResultSet};
use barsql_io::ExportFormat;
use barsql_sql::display_type;
use barsql_sql::type_name::{TypeFamily, type_family};
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::ActiveTheme;
use gpui_kit::component::input::{Copy, Input, InputState, Paste, Redo, SelectAll, Undo};
use gpui_kit::component::menu::{ContextMenuExt, ShowContextMenu};
use gpui_kit::component::scroll::{Scrollbar, ScrollbarMode};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::copy::{self, CopyTarget, Staged};
use super::layout::{self, SAMPLE_ROWS, auto_width_ch, fraction_len, shown_number};
use super::range::{self, CellCoord};
use super::scroll::{GridScroll, LANE};
use super::selection::{Arrow, GUTTER, Selection, View};
use super::sort::{RowOrder, SortState, sort_order};
use crate::actions::os_binding;
use crate::i18n::t;
use crate::state::{set_setting, setting, setting_bool};
use crate::toast;

const CONTEXT: &str = "Grid";
// On a cell's editor while an enum's values show under it.
const PICKING: &str = "picking";
const FORMAT_KEY: &str = "barsql-export-format";
pub const STRIPES_KEY: &str = "barsql-grid-stripes";
pub const TYPE_COLORS_KEY: &str = "barsql-grid-type-colors";
const MIN_COLUMN_PX: f32 = 40.;
const RESIZE_HANDLE_PX: f32 = 5.;
// GPUI Kit's one-line input scrolls to keep this much free past its caret, and the caret itself.
const CARET_MARGIN: Pixels = px(10.);
const CARET: Pixels = px(1.);
// Longer values are cut before layout. The cell viewer still shows them whole.
const MAX_CELL_CHARS: usize = 1000;
// Larger results sort off the main thread, keeping the previous order until the new one is ready.
const SYNC_SORT_ROWS: usize = 20_000;
// So do columns holding more text than this.
const SYNC_SORT_BYTES: usize = 4 << 20;
// Selections larger than this get no status bar sums.
const MAX_AGGREGATE_CELLS: usize = 500_000;

// What the selected cells hold, column by column, so numbers from different columns are never added up. `cells`
// counts NULLs too.
#[derive(Debug, Clone, PartialEq)]
pub struct Aggregate {
    pub cells: usize,
    pub columns: Vec<ColumnStats>,
}

// One selected column's cells that aren't NULL, and the numbers among them. `decimals` is the most any of them has.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ColumnStats {
    pub name: String,
    pub count: usize,
    pub numbers: usize,
    pub sum: f64,
    pub min: f64,
    pub max: f64,
    pub decimals: usize,
}

impl ColumnStats {
    fn add(&mut self, cell: barsql_db::Cell) {
        match cell {
            barsql_db::Cell::Null => return,
            barsql_db::Cell::Number(text) => {
                if let Ok(value) = text.parse::<f64>()
                    && value.is_finite()
                {
                    let first = self.numbers == 0;
                    self.min = if first { value } else { self.min.min(value) };
                    self.max = if first { value } else { self.max.max(value) };
                    self.numbers += 1;
                    self.sum += value;
                    self.decimals = self.decimals.max(fraction_len(text).saturating_sub(1));
                }
            }
            _ => {}
        }
        self.count += 1;
    }
}

// What an aggregate was worked out for: the selection's shape, its ends and the rows loaded.
type AggregateKey = (super::selection::Shape, usize);

actions!(
    grid,
    [
        MoveUp,
        MoveDown,
        MoveLeft,
        MoveRight,
        SelectUp,
        SelectDown,
        SelectLeft,
        SelectRight,
        PageUp,
        PageDown,
        MoveToTop,
        MoveToBottom,
        ClearSelection,
        ViewCell,
        ViewCellValue,
        ExportResults,
        ToggleDeleteRow,
        SetNull,
        ToggleValue,
        PrevChoice,
        NextChoice,
        NextCell,
        PrevCell,
        ApplyChanges,
        RefreshData,
    ]
);

pub fn init(cx: &mut App) {
    cx.set_global(GridColors(Colors::new(cx)));
    cx.observe_global::<gpui_kit::component::Theme>(|cx| cx.set_global(GridColors(Colors::new(cx)))).detach();
    let context = Some(CONTEXT);
    cx.bind_keys([
        KeyBinding::new("up", MoveUp, context),
        KeyBinding::new("down", MoveDown, context),
        KeyBinding::new("left", MoveLeft, context),
        KeyBinding::new("right", MoveRight, context),
        KeyBinding::new("shift-up", SelectUp, context),
        KeyBinding::new("shift-down", SelectDown, context),
        KeyBinding::new("shift-left", SelectLeft, context),
        KeyBinding::new("shift-right", SelectRight, context),
        KeyBinding::new("pageup", PageUp, context),
        KeyBinding::new("pagedown", PageDown, context),
        KeyBinding::new("home", MoveToTop, context),
        KeyBinding::new("end", MoveToBottom, context),
        KeyBinding::new("escape", ClearSelection, context),
        KeyBinding::new("enter", ViewCell, context),
        KeyBinding::new("shift-enter", ViewCellValue, context),
        os_binding("secondary-c", Copy, context, cx),
        os_binding("secondary-a", SelectAll, context, cx),
        KeyBinding::new("delete", ToggleDeleteRow, context),
        KeyBinding::new("backspace", ToggleDeleteRow, context),
        os_binding("secondary-delete", SetNull, context, cx),
        os_binding("secondary-backspace", SetNull, context, cx),
        os_binding("secondary-v", Paste, context, cx),
        os_binding("secondary-z", Undo, context, cx),
        os_binding("secondary-shift-z", Redo, context, cx),
        os_binding("secondary-y", Redo, context, cx),
        os_binding("secondary-s", ApplyChanges, context, cx),
        os_binding("secondary-r", RefreshData, context, cx),
        KeyBinding::new("f5", RefreshData, context),
        // Not in a cell's editor, where it types a space.
        KeyBinding::new("space", ToggleValue, Some(&format!("{CONTEXT} && !Input"))),
        // The editor would take them, as it does with its own list of suggestions.
        KeyBinding::new("up", PrevChoice, Some(&format!("{PICKING} > Input"))),
        KeyBinding::new("down", NextChoice, Some(&format!("{PICKING} > Input"))),
        // From a cell's editor, with or without its list, to the next cell's.
        KeyBinding::new("tab", NextCell, Some(&format!("{CONTEXT} > Input"))),
        KeyBinding::new("shift-tab", PrevCell, Some(&format!("{CONTEXT} > Input"))),
        KeyBinding::new("tab", NextCell, Some(&format!("{PICKING} > Input"))),
        KeyBinding::new("shift-tab", PrevCell, Some(&format!("{PICKING} > Input"))),
    ]);
}

// One setting shared by every grid.
pub fn copy_format(cx: &App) -> ExportFormat {
    setting(cx, FORMAT_KEY).and_then(|id| ExportFormat::parse(&id)).unwrap_or(ExportFormat::Csv)
}

pub fn set_copy_format(format: ExportFormat, cx: &mut App) {
    set_setting(cx, FORMAT_KEY, format.id());
}

// Rows and columns are result indices in display order.
pub struct ExportSource {
    pub set: ResultSet,
    pub staged: Option<Staged>,
    pub table: Option<String>,
    pub dialect: Option<SqlDialect>,
    pub order: Vec<usize>,
    pub selected_rows: Vec<usize>,
    pub visible: Vec<usize>,
    pub selected_columns: Vec<usize>,
    // The server has rows the grid hasn't loaded yet.
    pub more_rows: bool,
    // The tab's title, which names the file.
    pub name: Option<String>,
}

// For the JSON row panel, with only the visible columns. `number` is the gutter's, from 1.
#[derive(Clone)]
pub struct RowRef {
    pub set: ResultSet,
    pub row: usize,
    pub columns: Vec<usize>,
    pub number: usize,
    pub dialect: Option<SqlDialect>,
    pub primary: HashSet<usize>,
    pub foreign: HashMap<usize, String>,
    pub staged: Option<Staged>,
}

pub enum GridEvent {
    // Result row and column.
    ViewCell { row: usize, column: usize },
    Export,
    // Also sent when the visible columns change.
    FocusedRowChanged,
    HiddenChanged,
    // Table views only. The server sorts, pages load on demand and the owner stages edits.
    SortRequested(usize),
    // From the header menu. `None` goes back to the table's own order.
    SortTo(Option<(usize, bool)>),
    LoadMore,
    EditCell { row: usize, column: usize, value: Option<String> },
    EditInViewer { row: usize, column: usize },
    PasteCells(Vec<(usize, usize, Option<String>)>),
    ToggleDelete(usize),
    // Marks all the rows, or unmarks them when every one is marked already.
    DeleteRows(Vec<usize>),
    // Filters the table to the rows holding this cell's value.
    FilterBy { row: usize, column: usize },
    OpenForeignKey { row: usize, column: usize },
    Undo,
    Redo,
    Apply,
    Refresh,
}

// Rows are result indices and `sort` is the server's (column, desc).
#[derive(Clone, Default)]
pub struct TableOverlay {
    pub staged: Staged,
    pub deleted: HashSet<usize>,
    pub sort: Option<(usize, bool)>,
    // Column -> referenced table.
    pub foreign: HashMap<usize, String>,
    // The primary key's columns.
    pub primary: HashSet<usize>,
    // Column -> the values it takes from a list.
    pub choices: HashMap<usize, Choices>,
    // (row, column) -> values for that cell alone, like a foreign key's referenced columns.
    pub cell_choices: HashMap<(usize, usize), Choices>,
    pub editable: bool,
    // Rows the owner added, shown as new.
    pub added: HashSet<usize>,
    // A list in its own order, like a table's structure: no sorting, filtering by value or type names.
    pub fixed: bool,
    // (row, column) cells the owner keeps as they are, like a generated column's.
    pub locked: HashSet<(usize, usize)>,
    // Whole columns kept as they are, like a query's computed ones.
    pub locked_columns: HashSet<usize>,
    // A query's rows, all loaded: they sort in place, with no pages and no filtering by value.
    pub local: bool,
    // (row, column) cells outlined as invalid.
    pub invalid: HashSet<(usize, usize)>,
    // (row, column) -> icons at the cell's right edge.
    pub marks: HashMap<(usize, usize), Vec<Lucide>>,
}

// A column's values from a fixed list: an enum's, or the ones a CHECK lists. NULL is one more where the column
// takes it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Choices {
    pub values: Arc<[String]>,
    pub nullable: bool,
    // Typed text that names no value is taken too, so the values only suggest.
    pub open: bool,
}

struct Editing {
    row: usize,
    column: usize,
    input: Entity<InputState>,
    // An enum's values to pick from, under the editor.
    picker: Option<picker::Picker>,
    // The text, whether the picker took text, and its highlighted value at the start, so an untouched edit stages
    // nothing.
    opened: (String, bool, Option<Option<String>>),
    _subscription: Subscription,
}

// Auto-fit widths are in `ch` of the grid font so they follow the zoom. Dragged widths stay fixed.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Width {
    Ch(usize),
    Px(Pixels),
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Press {
    Cells,
    Resize { column: usize, start_x: Pixels, start_width: Pixels },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Zone {
    Title,
    Sort,
    Resize,
}

// Rows are display rows and columns are display positions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    Corner,
    Header { col: usize, zone: Zone },
    Gutter { row: usize },
    Cell { row: usize, col: usize },
    // Foreign-key jump button in a table view cell.
    Jump { row: usize, col: usize },
    // A boolean's checkbox in an editable table view.
    Check { row: usize, col: usize },
}

// All in px at the current zoom, in whole device pixels, or lines would come out thicker in some rows than in others.
#[derive(Debug, Clone, Copy, Default)]
struct Metrics {
    scale: f32,
    // The thickness of a border and of a focus ring.
    line: Pixels,
    ring: Pixels,
    font_size: Pixels,
    line_height: Pixels,
    row_height: Pixels,
    header_height: Pixels,
    gutter_width: Pixels,
    cell_pad_x: Pixels,
    cell_pad_y: Pixels,
    gutter_pad_x: Pixels,
    chevron: Pixels,
    gap: Pixels,
    icon: Pixels,
    // A boolean's checkbox.
    check: Pixels,
    radius: Pixels,
    jump_inset: Pixels,
    ch: Pixels,
}

fn line(window: &Window) -> Pixels {
    window.pixel_snap(px(1.))
}

fn header_height(window: &Window) -> Pixels {
    let rem = f32::from(window.rem_size());
    window.pixel_snap(px((rem * (0.462 * 2. + 1.385)).round() + 1.))
}

fn row_height(window: &Window) -> Pixels {
    window.pixel_snap(px(layout::row_height(window.rem_size().into())))
}

impl Metrics {
    fn new(font: &Font, window: &Window) -> Self {
        let rem = f32::from(window.rem_size());
        let r = |value: f32| window.pixel_snap(px((rem * value).round()));
        let font_size = px(rem * 0.923);
        let text_system = window.text_system();
        let ch = text_system.ch_advance(text_system.resolve_font(font), font_size).unwrap_or(px(rem * 0.6));
        Self {
            scale: window.scale_factor(),
            line: line(window),
            ring: window.pixel_snap(px(2.)),
            font_size,
            line_height: r(1.231),
            row_height: row_height(window),
            header_height: header_height(window),
            gutter_width: px(0.),
            cell_pad_x: r(0.769),
            cell_pad_y: r(0.308),
            gutter_pad_x: r(0.615),
            chevron: r(1.385),
            gap: r(0.385),
            icon: r(0.923),
            check: r(1.077),
            radius: r(0.308),
            jump_inset: r(0.231),
            ch,
        }
    }

    // As wide as row number `number` needs, and no wider.
    fn fit_gutter(&mut self, number: usize) {
        let digits = number.max(1).ilog10() + 1;
        let width = self.ch * digits as f32 + self.gutter_pad_x * 2. + self.line;
        self.gutter_width = px((f32::from(width) * self.scale).ceil() / self.scale);
    }

    // To the nearest device pixel.
    fn snap(&self, value: Pixels) -> Pixels {
        px((f32::from(value) * self.scale).round() / self.scale)
    }
}

// Custom-painted. Only the visible cells are laid out.
pub struct Grid {
    set: ResultSet,
    table: Option<String>,
    // The connection's, so SQL INSERTs copy and export in its own syntax.
    dialect: Option<SqlDialect>,
    focus_handle: FocusHandle,
    scroll: GridScroll,
    metrics: Metrics,
    sort: SortState,
    order: RowOrder,
    // Sort and row count that `order` was built for, and the ones a background sort is working on.
    ordered_for: (SortState, usize),
    sorting: Option<((SortState, usize), Task<()>)>,
    hidden: BTreeSet<usize>,
    columns: Vec<usize>,
    widths: Vec<Width>,
    // Each column's longest fraction among the sampled numbers, from the point, which the rest are padded to.
    fractions: Vec<usize>,
    sampled: Option<usize>,
    user_sized: BTreeSet<usize>,
    col_x: Vec<Pixels>,
    selection: Selection,
    press: Option<Press>,
    hover: Option<Target>,
    // What the last right-click landed on, which picks the menu.
    menu_target: Option<Target>,
    // What `publish` last announced.
    published: (Option<usize>, Vec<usize>, Option<usize>, u64),
    // Counts the times the rows were swapped out, since new values under a focus that stayed are news too.
    replaced: u64,
    // Counts copies, so a background copy that a later one overtook leaves the clipboard alone.
    copies: u64,
    pub(super) picker_open: bool,
    // Kept across renders so the column picker's list doesn't jump back to the top.
    pub(super) picker_scroll: ScrollHandle,
    overlay: Option<TableOverlay>,
    editing: Option<Editing>,
    // Read while the status bar draws, before the grid renders, so it's worked out on demand.
    aggregate: std::cell::RefCell<Option<(AggregateKey, Option<Aggregate>)>>,
    load_armed: bool,
    // The highest row number shown yet, which the gutter keeps room for.
    numbered: usize,
}

impl EventEmitter<GridEvent> for Grid {}

impl Focusable for Grid {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Grid {
    pub fn new(columns: Arc<[ColumnMeta]>, cx: &mut Context<Self>) -> Self {
        let count = columns.len();
        Self {
            set: ResultSet::new(columns),
            table: None,
            dialect: None,
            focus_handle: cx.focus_handle(),
            scroll: GridScroll::default(),
            metrics: Metrics::default(),
            sort: SortState::default(),
            order: RowOrder::identity(0),
            ordered_for: (SortState::default(), 0),
            sorting: None,
            hidden: BTreeSet::new(),
            columns: (0..count).collect(),
            widths: vec![Width::Ch(0); count],
            fractions: vec![0; count],
            sampled: None,
            user_sized: BTreeSet::new(),
            col_x: Vec::new(),
            selection: Selection::default(),
            press: None,
            hover: None,
            menu_target: None,
            published: (None, Vec::new(), None, 0),
            replaced: 0,
            copies: 0,
            picker_open: false,
            picker_scroll: ScrollHandle::new(),
            overlay: None,
            editing: None,
            aggregate: Default::default(),
            load_armed: true,
            numbered: 0,
        }
    }

    // From the rem size, so an owner can size the grid to its rows before it first paints.
    pub fn fit_height(&self, window: &Window) -> Pixels {
        let rows = row_height(window) * self.order.len() as f32 - line(window);
        header_height(window) + rows + self.scroll.lanes().height
    }

    pub fn focused_row(&self) -> Option<RowRef> {
        let row = self.selection.focus_row.filter(|&row| row < self.set.rows())?;
        let number = self.order.display_of(row).unwrap_or(row) + 1;
        let (primary, foreign) =
            self.overlay.as_ref().map(|overlay| (overlay.primary.clone(), overlay.foreign.clone())).unwrap_or_default();
        Some(RowRef {
            set: self.set.clone(),
            row,
            columns: self.columns.clone(),
            number,
            dialect: self.dialect,
            primary,
            foreign,
            // The row's own cells only, so the grid's map stays unshared and patches in place.
            staged: self.overlay.as_ref().map(|overlay| {
                let cells = self
                    .columns
                    .iter()
                    .filter_map(|&column| Some(((row, column), overlay.staged.get(&(row, column))?.clone())));
                Arc::new(cells.collect())
            }),
        })
    }

    // A sort renumbers the focused row without moving it, so that counts as a change.
    fn publish(&mut self, cx: &mut Context<Self>) {
        let display = self.selection.focus_row.and_then(|row| self.order.display_of(row));
        let published = (self.selection.focus_row, self.columns.clone(), display, self.replaced);
        if self.published != published {
            self.published = published;
            cx.emit(GridEvent::FocusedRowChanged);
        }
    }

    pub fn set(&self) -> &ResultSet {
        &self.set
    }

    // Bumped each time the rows are swapped out, for callbacks that hold a (row, column).
    pub fn generation(&self) -> u64 {
        self.replaced
    }

    pub fn push(&mut self, chunk: Arc<ResultChunk>, cx: &mut Context<Self>) {
        self.set.push(chunk);
        self.sync_order(cx);
        if self.selection.focus_row.is_none_or(|row| row >= self.set.rows())
            && let Some(first) = self.order.global_at(0)
        {
            self.selection.seed(first);
        }
        self.publish(cx);
        cx.notify();
    }

    fn sync_order(&mut self, cx: &mut Context<Self>) {
        let wanted = (self.sort, self.set.rows());
        // Rows streaming in wait for the running sort, which sorts again for them when it's done.
        if self.ordered_for == wanted || self.sorting.as_ref().is_some_and(|((sort, _), _)| *sort == wanted.0) {
            return;
        }
        let Some(column) = self.sort.column else {
            self.order = RowOrder::identity(wanted.1);
            self.ordered_for = wanted;
            self.sorting = None;
            self.sync_selection();
            return;
        };
        let dir = self.sort.dir();
        if wanted.1 <= SYNC_SORT_ROWS && !text_bytes_over(&self.set, column, SYNC_SORT_BYTES) {
            self.order = RowOrder::sorted(sort_order(&self.set, column, dir));
            self.ordered_for = wanted;
            self.sorting = None;
            self.sync_selection();
            return;
        }
        let set = self.set.clone();
        let task = cx.spawn(async move |this, cx| {
            let order = cx.background_spawn(async move { sort_order(&set, column, dir) }).await;
            this.update(cx, |grid, cx| {
                grid.sorting = None;
                if grid.sort == wanted.0 && wanted.1 <= grid.set.rows() {
                    grid.order = RowOrder::sorted(order);
                    grid.ordered_for = wanted;
                    grid.sync_order(cx);
                    grid.sync_selection();
                    grid.publish(cx);
                }
                cx.notify();
            })
            .ok();
        });
        self.sorting = Some((wanted, task));
    }

    fn sync_selection(&mut self) {
        self.selection.sync(&View { order: &self.order, columns: &self.columns });
        self.aggregate.take();
    }

    pub fn toggle_sort(&mut self, column: usize, cx: &mut Context<Self>) {
        self.sort.toggle(column);
        self.sync_order(cx);
        self.publish(cx);
        cx.notify();
    }

    // `None` puts the rows back in the order they arrived.
    pub fn sort_to(&mut self, sort: Option<(usize, bool)>, cx: &mut Context<Self>) {
        self.sort = sort.map_or_else(SortState::default, |(column, desc)| SortState { column: Some(column), desc });
        self.sync_order(cx);
        self.publish(cx);
        cx.notify();
    }

    pub fn is_hidden(&self, column: usize) -> bool {
        self.hidden.contains(&column)
    }

    pub fn hidden_count(&self) -> usize {
        self.hidden.len()
    }

    pub fn toggle_column(&mut self, column: usize, cx: &mut Context<Self>) {
        if !self.hidden.remove(&column) {
            self.hidden.insert(column);
        }
        self.update_columns(cx);
    }

    pub fn show_all_columns(&mut self, cx: &mut Context<Self>) {
        self.hidden.clear();
        self.update_columns(cx);
    }

    pub fn hide_all_columns(&mut self, cx: &mut Context<Self>) {
        self.hidden = (0..self.set.columns.len()).collect();
        self.update_columns(cx);
    }

    fn update_columns(&mut self, cx: &mut Context<Self>) {
        self.columns = (0..self.set.columns.len()).filter(|c| !self.hidden.contains(c)).collect();
        let last = self.columns.len() as isize - 1;
        if self.selection.focus_col > last {
            self.selection.focus_col = last.max(0);
        }
        self.sync_selection();
        self.publish(cx);
        cx.emit(GridEvent::HiddenChanged);
        cx.notify();
    }

    // Forgets dragged widths. The next layout re-fits every column.
    pub fn fit_columns(&mut self, cx: &mut Context<Self>) {
        self.user_sized.clear();
        self.sampled = None;
        cx.notify();
    }

    // Widths come from the first SAMPLE_ROWS display rows. More rows re-fit only the undragged columns. Numbers
    // count with their fraction padded to the column's longest, as they're drawn.
    fn sync_widths(&mut self) {
        let want = self.set.rows().min(SAMPLE_ROWS);
        if self.sampled.is_some_and(|sampled| sampled >= want) {
            return;
        }
        let keep_dragged = self.sampled.is_some();
        let rows: Vec<usize> = (0..want).filter_map(|d| self.order.global_at(d)).collect();
        for column in 0..self.set.columns.len() {
            let numbers = rows.iter().filter_map(|&row| match self.set.cell(row, column) {
                barsql_db::Cell::Number(text) => Some(fraction_len(&shown_number(text))),
                _ => None,
            });
            let fraction = numbers.max().unwrap_or(0);
            self.fractions[column] = fraction;
            if keep_dragged && self.user_sized.contains(&column) {
                continue;
            }
            let sample: Vec<Option<Cow<str>>> = rows
                .iter()
                .map(|&row| match self.set.cell(row, column) {
                    barsql_db::Cell::Number(text) => {
                        let shown = shown_number(text);
                        let pad = " ".repeat(fraction.saturating_sub(fraction_len(&shown)));
                        Some(Cow::Owned(format!("{shown}{pad}")))
                    }
                    cell => cell.display().map(Cow::Borrowed),
                })
                .collect();
            let sample = sample.iter().map(|text| text.as_deref());
            self.widths[column] = Width::Ch(auto_width_ch(&self.set.columns[column].name, sample));
        }
        self.sampled = Some(want);
    }

    // A fitted width makes room for the header's key icon, or the most marks a cell has. A dragged one is as dragged.
    fn width_px(&self, column: usize) -> Pixels {
        match self.widths[column] {
            Width::Ch(ch) => {
                let marks = self.overlay.as_ref().and_then(|overlay| {
                    overlay.marks.iter().filter(|((_, c), _)| *c == column).map(|(_, icons)| icons.len()).max()
                });
                let icons = marks.unwrap_or(0).max(usize::from(self.key_icon(column).is_some()));
                (self.metrics.ch * ch as f32 + (self.metrics.icon + self.metrics.gap) * icons as f32).round()
            }
            Width::Px(width) => width,
        }
    }

    // A table view's primary and foreign key columns carry an icon in their header.
    fn key_icon(&self, column: usize) -> Option<Lucide> {
        let overlay = self.overlay.as_ref()?;
        match overlay.primary.contains(&column) {
            true => Some(Lucide::KeyRound),
            false => overlay.foreign.contains_key(&column).then_some(Lucide::Link),
        }
    }

    fn sync_layout(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.sync_order(cx);
        self.sync_widths();
        self.metrics = Metrics::new(&grid_font(cx), window);
        self.metrics.fit_gutter(self.numbered);
        let mut x = px(0.);
        self.col_x.clear();
        self.col_x.push(x);
        for &column in &self.columns {
            // The sum too, as rounding adds up over a thousand columns.
            x = self.metrics.snap(x + self.metrics.snap(self.width_px(column)));
            self.col_x.push(x);
        }
    }

    // Sets the cells out in `bounds`. The gutter makes room for the row numbers this layout brings on screen and keeps it
    // when they get shorter, so neither rows streaming in under the first ones nor scrolling back up moves the columns.
    fn lay_out(&mut self, bounds: Bounds<Pixels>) -> Bounds<Pixels> {
        let line = self.metrics.line;
        let width = self.col_x.last().copied().unwrap_or_default() - line;
        loop {
            let origin = bounds.origin + point(self.metrics.gutter_width, self.metrics.header_height);
            // The body stops at the bars' lanes, and so do the header and gutter.
            let body = self.scroll.set_layout(bounds, origin, width, self.rows_height(), line);
            let bottom = self.scroll.y() + f64::from(body.size.height);
            let last = ((bottom / f64::from(self.metrics.row_height)).ceil() as usize).min(self.order.len());
            if last <= self.numbered {
                return body;
            }
            self.numbered = last;
            self.metrics.fit_gutter(last);
        }
    }

    // Short of the last row's line, as what follows the grid has one of its own.
    fn rows_height(&self) -> f64 {
        f64::from(self.metrics.row_height) * self.order.len() as f64 - f64::from(self.metrics.line)
    }

    // The first display row on screen, and how far it starts above the cells. Rows are placed from it rather than from
    // the top of the result, which past a few million rows is too far down for an f32 to place them evenly.
    fn first_shown(&self) -> (usize, Pixels) {
        let (y, height) = (self.scroll.y(), f64::from(self.metrics.row_height));
        let first = (y / height).floor() as usize;
        (first, self.metrics.snap(px((y - height * first as f64) as f32)))
    }

    // In window coordinates.
    fn row_top(&self, row: usize) -> Pixels {
        let (first, above) = self.first_shown();
        place_row(self.scroll.viewport().top(), first, above, self.metrics.row_height, row)
    }

    // Rounded only to draw by, as small scrolls add up in fractions.
    fn scroll_x(&self) -> Pixels {
        self.metrics.snap(self.scroll.position().x)
    }

    // In window coordinates.
    fn col_left(&self, col: usize) -> Pixels {
        self.scroll.viewport().left() + self.col_x[col] - self.scroll_x()
    }

    // The display row drawn at window `y`, which may be past the last.
    fn row_at(&self, y: Pixels) -> usize {
        let (first, above) = self.first_shown();
        let below = ((y - self.scroll.viewport().top() + above) / self.metrics.row_height).floor().max(0.);
        first.saturating_add(below as usize)
    }

    fn view(&self) -> View<'_> {
        View { order: &self.order, columns: &self.columns }
    }

    // (rows, columns)
    pub fn selection_counts(&self) -> (usize, usize) {
        self.selection.counts(&self.view())
    }

    // For the status bar, with more than one cell selected.
    pub fn aggregate(&self) -> Option<Aggregate> {
        let key = (self.selection.shape(), self.set.rows());
        if let Some((cached, value)) = self.aggregate.borrow().as_ref()
            && *cached == key
        {
            return value.clone();
        }
        let value = self.compute_aggregate();
        *self.aggregate.borrow_mut() = Some((key, value.clone()));
        value
    }

    fn compute_aggregate(&self) -> Option<Aggregate> {
        let s = &self.selection;
        let (rows, columns) = s.counts(&self.view());
        if s.is_empty() || !(2..=MAX_AGGREGATE_CELLS).contains(&rows.saturating_mul(columns)) {
            return None;
        }
        let all_rows = || (0..self.order.len()).filter_map(|d| self.order.global_at(d)).collect::<Vec<_>>();
        let (rows, columns): (Vec<usize>, Vec<usize>) = match (s.range(), s.whole_rows()) {
            (Some(range), _) => (
                (range.r0..=range.r1).filter_map(|d| self.order.global_at(d)).collect(),
                (range.c0..=range.c1).filter_map(|c| self.columns.get(c).copied()).collect(),
            ),
            (None, Some(rows)) => (rows.iter().copied().collect(), self.columns.clone()),
            (None, None) => (all_rows(), self.columns.iter().copied().filter(|&c| s.has_column(c)).collect()),
        };
        let cells = rows.len() * columns.len();
        if !(2..=MAX_AGGREGATE_CELLS).contains(&cells) {
            return None;
        }
        let name = |column: usize| self.set.columns.get(column).map(|meta| meta.name.clone()).unwrap_or_default();
        let mut stats: Vec<ColumnStats> =
            columns.iter().map(|&column| ColumnStats { name: name(column), ..Default::default() }).collect();
        for &row in &rows {
            for (stats, &column) in stats.iter_mut().zip(&columns) {
                stats.add(self.shown(row, column));
            }
        }
        Some(Aggregate { cells, columns: stats })
    }

    pub fn clear_selection(&mut self, cx: &mut Context<Self>) {
        self.selection.clear();
        cx.notify();
    }

    // Result row and column. None when the gutter has the focus.
    pub fn focused_cell(&self) -> Option<(usize, usize)> {
        let row = self.selection.focus_row?;
        let column = *self.columns.get(usize::try_from(self.selection.focus_col).ok()?)?;
        Some((row, column))
    }

    pub fn export_source(&self) -> ExportSource {
        let order = (0..self.order.len()).filter_map(|display| self.order.global_at(display)).collect();
        let selected_rows = self.selection.rows_in_order(&self.view()).unwrap_or_default();
        ExportSource {
            set: self.set.clone(),
            staged: self.staged(),
            table: self.table.clone(),
            dialect: self.dialect,
            order,
            selected_rows,
            visible: self.columns.clone(),
            selected_columns: self.columns.iter().copied().filter(|&c| self.selection.has_column(c)).collect(),
            more_rows: false,
            name: None,
        }
    }

    pub fn copy_target(&self) -> CopyTarget {
        copy::resolve(&self.selection, &self.view())
    }

    // With `single_cell`, a lone focused cell copies just its value.
    pub fn copy(&mut self, single_cell: bool, window: &mut Window, cx: &mut Context<Self>) {
        if single_cell && let Some((row, column)) = copy::single_cell(&self.selection, &self.view()) {
            let staged = self.staged();
            let text = copy::cell_text(&self.set, staged.as_ref(), row, column, self.dialect);
            let target = CopyTarget { columns: vec![column], rows: vec![row] };
            self.copies += 1;
            cx.write_to_clipboard(copy::clipboard_item(text, None, &self.set, staged.as_ref(), &target, self.dialect));
            toast::success(t(cx, "toast.copiedCell"), cx);
            return;
        }
        self.copy_target_as(self.copy_target(), copy_format(cx), window, cx);
    }

    // The menu's Copy as, which leaves the copy format setting alone. A lone focused cell is copied by itself
    // rather than the whole result.
    pub fn copy_as(&mut self, format: ExportFormat, window: &mut Window, cx: &mut Context<Self>) {
        let target = match copy::single_cell(&self.selection, &self.view()) {
            Some((row, column)) => CopyTarget { columns: vec![column], rows: vec![row] },
            None => self.copy_target(),
        };
        self.copy_target_as(target, format, window, cx);
    }

    // Every row and visible column, whatever is selected. For the result tab's menu.
    pub fn copy_all(&mut self, format: ExportFormat, window: &mut Window, cx: &mut Context<Self>) {
        let target = copy::resolve(&Selection::default(), &self.view());
        self.copy_target_as(target, format, window, cx);
    }

    fn copy_target_as(
        &mut self,
        target: CopyTarget,
        format: ExportFormat,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let staged = self.staged();
        let (set, table, dialect) = (self.set.clone(), self.table.clone(), self.dialect);
        self.copies += 1;
        let copy = self.copies;
        let item = cx.background_spawn(async move {
            let text = copy::export(&set, staged.as_ref(), format, table.as_deref(), dialect, &target);
            copy::clipboard_item(text, Some(format), &set, staged.as_ref(), &target, dialect)
        });
        cx.spawn_in(window, async move |this, cx| {
            let item = item.await;
            this.update(cx, |grid, cx| {
                if grid.copies != copy {
                    return;
                }
                cx.write_to_clipboard(item);
                toast::success(t(cx, "toast.copiedClipboard"), cx);
            })
            .ok();
        })
        .detach();
    }

    fn visible_rows(&self) -> usize {
        let height = self.scroll.viewport().size.height + self.metrics.line;
        ((height / self.metrics.row_height).floor() as usize).max(1)
    }

    fn reveal(&mut self, row: usize, col: isize) {
        self.scroll.set_rows_height(self.rows_height());
        let (size, line) = (self.scroll.viewport().size, self.metrics.line);
        let (mut x, mut y) = (self.scroll.position().x, self.scroll.y());
        let height = f64::from(self.metrics.row_height);
        let top = height * row as f64;
        let bottom = top + height - f64::from(line);
        if top < y {
            y = top;
        } else if bottom > y + f64::from(size.height) {
            y = bottom - f64::from(size.height);
        }
        if let Ok(col) = usize::try_from(col)
            && let (Some(&left), Some(&right)) = (self.col_x.get(col), self.col_x.get(col + 1))
        {
            if left < x {
                x = left;
            } else if right - line > x + size.width {
                x = (right - line - size.width).min(left);
            }
        }
        self.scroll.scroll_to(x, y);
    }

    fn arrow(&mut self, arrow: Arrow, extend: bool, cx: &mut Context<Self>) {
        if self.editing.is_some() {
            return;
        }
        let view = View { order: &self.order, columns: &self.columns };
        let Some((row, col)) = self.selection.arrow_target(arrow, &view) else { return };
        self.selection.move_focus(row, col, extend, &view);
        self.reveal(row, col);
        self.publish(cx);
        cx.notify();
    }

    fn jump(&mut self, rows: isize, cx: &mut Context<Self>) {
        if self.editing.is_some() {
            return;
        }
        let view = View { order: &self.order, columns: &self.columns };
        let Some(current) = self.selection.focus_row.and_then(|row| view.order.display_of(row)) else { return };
        let last = view.order.len().saturating_sub(1) as isize;
        let row = (current as isize + rows).clamp(0, last) as usize;
        let col = self.selection.focus_col;
        self.selection.move_focus(row, col, false, &view);
        self.reveal(row, col);
        self.publish(cx);
        cx.notify();
    }

    fn escape(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.editing.is_some() {
            self.cancel_edit(window, cx);
            return;
        }
        if self.selection.is_empty() {
            cx.propagate();
            return;
        }
        self.clear_selection(cx);
    }

    fn select_all(&mut self, cx: &mut Context<Self>) {
        let view = View { order: &self.order, columns: &self.columns };
        self.selection.select_all(&view);
        cx.notify();
    }

    // Enter and double-click open the viewer on a lone focused cell.
    fn view_focused(&mut self, cx: &mut Context<Self>) {
        if let Some((row, column)) = copy::single_cell(&self.selection, &self.view()) {
            cx.emit(GridEvent::ViewCell { row, column });
        }
    }

    fn column_at(&self, x: Pixels) -> Option<usize> {
        if x < px(0.) {
            return None;
        }
        let ix = self.col_x.partition_point(|&left| left <= x);
        // `col_x` is from the last layout, which may have had more columns.
        (ix >= 1 && ix < self.col_x.len() && ix <= self.columns.len()).then(|| ix - 1)
    }

    fn hit(&self, position: Point<Pixels>) -> Option<Target> {
        let (bounds, body) = (self.scroll.grid(), self.scroll.viewport());
        // The bars' lanes hold nothing.
        if !bounds.contains(&position) || position.x >= body.right() || position.y >= body.bottom() {
            return None;
        }
        let m = &self.metrics;
        let local = position - bounds.origin;
        let scroll_x = self.scroll_x();
        let in_header = local.y < m.header_height;
        let in_gutter = local.x < m.gutter_width;
        let col = (!in_gutter).then(|| self.column_at(local.x - m.gutter_width + scroll_x)).flatten();
        let row = (!in_header).then(|| self.row_at(position.y)).filter(|&row| row < self.order.len());
        match (in_header, in_gutter) {
            (true, true) => Some(Target::Corner),
            (true, false) => {
                let col = col?;
                let x = local.x - m.gutter_width + scroll_x - self.col_x[col];
                let width = self.col_x[col + 1] - self.col_x[col];
                let chevron_left = width - m.cell_pad_x - m.chevron;
                let chevron_top = (m.header_height - m.chevron) / 2.;
                let zone = if x >= width - px(RESIZE_HANDLE_PX) {
                    Zone::Resize
                } else if !self.fixed()
                    && x >= chevron_left
                    && x < chevron_left + m.chevron
                    && local.y >= chevron_top
                    && local.y < chevron_top + m.chevron
                {
                    Zone::Sort
                } else {
                    Zone::Title
                };
                Some(Target::Header { col, zone })
            }
            (false, true) => row.map(|row| Target::Gutter { row }),
            (false, false) => {
                let (row, col) = (row?, col?);
                let on_jump = self
                    .overlay
                    .as_ref()
                    .is_some_and(|overlay| overlay.foreign.contains_key(&self.columns[col]))
                    && self.order.global_at(row).is_some_and(|global| !self.shown(global, self.columns[col]).is_null())
                    && self.jump_box(row, col).contains(&position);
                let on_check = !on_jump && self.check_box(row, col).contains(&position) && self.checkable(row, col);
                Some(match (on_jump, on_check) {
                    (true, _) => Target::Jump { row, col },
                    (_, true) => Target::Check { row, col },
                    _ => Target::Cell { row, col },
                })
            }
        }
    }

    // A boolean's checkbox, in the middle of its cell, in window coordinates.
    fn check_box(&self, row: usize, col: usize) -> Bounds<Pixels> {
        let m = &self.metrics;
        let left = self.col_left(col) + m.snap((self.col_x[col + 1] - self.col_x[col] - m.check) / 2.);
        let top = self.row_top(row) + m.snap((m.row_height - m.line - m.check) / 2.);
        Bounds::new(point(left, top), size(m.check, m.check))
    }

    // Whether the cell at display row `row` holds a boolean a click can flip.
    fn checkable(&self, row: usize, col: usize) -> bool {
        let (Some(global), Some(&column)) = (self.order.global_at(row), self.columns.get(col)) else { return false };
        self.editable()
            && !self.is_deleted(global)
            && !self.locked(global, column)
            && copy::flag(self.shown(global, column), &self.set.columns[column].type_name).is_some()
    }

    // Foreign-key button at the cell's right edge, in window coordinates.
    fn jump_box(&self, row: usize, col: usize) -> Bounds<Pixels> {
        let m = &self.metrics;
        let left = self.col_left(col + 1) - m.line - m.jump_inset - m.chevron;
        let top = self.row_top(row) + m.snap((m.row_height - m.line - m.chevron) / 2.);
        Bounds::new(point(left, top), size(m.chevron, m.chevron))
    }

    // Clamps to the nearest cell so a drag can leave the body.
    fn nearest_cell(&self, position: Point<Pixels>) -> Option<CellCoord> {
        let rows = self.order.len();
        if rows == 0 || self.columns.is_empty() {
            return None;
        }
        let body = self.scroll.viewport();
        // Not clamp, which panics on a body squeezed under 1px.
        let row = self.row_at(position.y.max(body.top()).min(body.bottom() - px(1.))).min(rows - 1);
        let x = position.x.max(body.left()).min(body.right() - px(1.)) - body.left() + self.scroll_x();
        let col = self.column_at(x).unwrap_or(self.columns.len() - 1);
        Some(CellCoord { row, col })
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        // GPUI's own click-to-focus runs after this and would take focus back from a cell editor.
        window.focus(&self.focus_handle, cx);
        window.prevent_default();
        let Some(target) = self.hit(event.position) else { return };
        let ctrl = event.modifiers.control || event.modifiers.platform;
        let shift = event.modifiers.shift;
        let view = View { order: &self.order, columns: &self.columns };
        let editable = self.overlay.as_ref().is_some_and(|overlay| overlay.editable);
        match target {
            Target::Corner => return,
            Target::Jump { row, col } => {
                if let Some(global) = view.order.global_at(row) {
                    cx.emit(GridEvent::OpenForeignKey { row: global, column: self.columns[col] });
                }
                return;
            }
            // The second click of a double-click on the box doesn't flip it back.
            Target::Check { row, col } => {
                self.selection.press_cell(row, col, false, &view);
                self.selection.release(Some(CellCoord { row, col }));
                if let (1, Some(global)) = (event.click_count, view.order.global_at(row)) {
                    let column = self.columns[col];
                    self.toggle(global, column, cx);
                }
            }
            Target::Cell { row, col } => {
                self.selection.press_cell(row, col, shift, &view);
                self.press = Some(Press::Cells);
                if event.click_count >= 2 && !shift {
                    self.selection.release(Some(CellCoord { row, col }));
                    self.press = None;
                    match self.order.global_at(row) {
                        Some(global) if self.checkable(row, col) => self.toggle(global, self.columns[col], cx),
                        Some(global) if editable && !self.locked(global, self.columns[col]) => {
                            self.selection.clear();
                            self.start_edit(global, self.columns[col], window, cx);
                        }
                        _ => self.view_focused(cx),
                    }
                }
            }
            Target::Gutter { row } => {
                if let Some(global) = view.order.global_at(row) {
                    self.selection.click_gutter(global, ctrl, shift, &view);
                    if event.click_count >= 2 && editable {
                        cx.emit(GridEvent::ToggleDelete(global));
                    }
                }
            }
            Target::Header { col, zone: Zone::Resize } => {
                let column = self.columns[col];
                self.press =
                    Some(Press::Resize { column, start_x: event.position.x, start_width: self.width_px(column) });
            }
            Target::Header { col, zone: Zone::Sort } => {
                let column = self.columns[col];
                if self.server_sorted() {
                    self.selection.clear();
                    cx.emit(GridEvent::SortRequested(column));
                } else {
                    self.toggle_sort(column, cx);
                }
            }
            Target::Header { col, zone: Zone::Title } => {
                self.selection.click_header(self.columns[col], ctrl, shift, &view);
            }
        }
        self.publish(cx);
        cx.notify();
    }

    fn mouse_move(&mut self, event: &MouseMoveEvent, hovered: bool, cx: &mut Context<Self>) {
        match self.press {
            Some(Press::Cells) if self.selection.dragging() => {
                if let Some(at) = self.nearest_cell(event.position) {
                    let view = View { order: &self.order, columns: &self.columns };
                    let before = self.selection.range();
                    self.selection.drag_to(at.row, at.col, &view);
                    if self.selection.range() != before {
                        cx.notify();
                    }
                }
            }
            Some(Press::Resize { column, start_x, start_width }) => {
                let width = (start_width + (event.position.x - start_x)).max(px(MIN_COLUMN_PX)).round();
                if self.widths[column] != Width::Px(width) {
                    self.widths[column] = Width::Px(width);
                    self.user_sized.insert(column);
                    cx.notify();
                }
            }
            _ => {
                let hover = if hovered { self.hit(event.position) } else { None };
                if hover != self.hover {
                    self.hover = hover;
                    cx.notify();
                }
            }
        }
    }

    fn mouse_up(&mut self, event: &MouseUpEvent, cx: &mut Context<Self>) {
        match self.press.take() {
            Some(Press::Cells) => {
                let at = match self.hit(event.position) {
                    Some(Target::Cell { row, col } | Target::Check { row, col }) => Some(CellCoord { row, col }),
                    _ => None,
                };
                self.selection.release(at);
                cx.notify();
            }
            Some(Press::Resize { .. }) => cx.notify(),
            None => {}
        }
    }

    // Each wheel event scrolls one axis only. Shift scrolls sideways.
    fn scroll_wheel(&mut self, event: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        let delta = event.delta.pixel_delta(self.metrics.row_height);
        let max = self.scroll.max();
        let (can_x, can_y) = (max.x > px(1.), max.y > px(1.));
        let (ax, ay) = (delta.x.abs(), delta.y.abs());
        let shift = event.modifiers.shift;
        let vertical = can_y && !shift && ay > ax && (ax == px(0.) || ay > ax * 1.5);
        let (mut x, mut y) = (self.scroll.position().x, self.scroll.y());
        if vertical || !can_x {
            y -= f64::from(delta.y);
        } else {
            let sideways = if shift {
                if delta.y != px(0.) { delta.y } else { delta.x }
            } else if ax > px(0.) {
                delta.x
            } else {
                delta.y
            };
            let before = x;
            x = (x - sideways).clamp(px(0.), max.x);
            if x == before {
                y -= f64::from(delta.y);
            }
        }
        if self.scroll.scroll_to(x, y) {
            cx.notify();
        }
        cx.stop_propagation();
    }
}

// Where display row `row` starts, below `top`, from the first row shown and how far above `top` that starts.
fn place_row(top: Pixels, first: usize, above: Pixels, height: Pixels, row: usize) -> Pixels {
    top - above + height * (row as f64 - first as f64) as f32
}

// Stops counting once past `limit`.
fn text_bytes_over(set: &ResultSet, column: usize, limit: usize) -> bool {
    let mut bytes = 0usize;
    (0..set.rows()).any(|row| {
        bytes += set.cell(row, column).display().map_or(0, str::len);
        bytes > limit
    })
}

fn grid_font(cx: &App) -> Font {
    font(cx.theme().mono_font_family.clone())
}

impl Grid {
    // Editor fills the cell inside its borders. Its ring goes around it, but inside where the grid ends.
    fn editor_overlay(&self, cx: &mut Context<Self>) -> Option<Div> {
        let m = self.metrics;
        self.editor_bounds().map(|(input, bounds)| {
            let inner = Bounds::new(bounds.origin, bounds.size - size(m.line, m.line));
            let grid = self.scroll.grid().size;
            let right = (grid.width - inner.right()).clamp(px(0.), m.ring);
            let bottom = (grid.height - inner.bottom()).clamp(px(0.), m.ring);
            let ringed = inner.extend(Edges { top: m.ring, right, bottom, left: m.ring });
            let picker = self.picker_list(Bounds::new(self.scroll.grid().origin + ringed.origin, ringed.size), cx);
            // The text stays put, in the room it has at rest. The input's own margin goes past that, under a cover.
            let text_right = bounds.size.width - m.cell_pad_x;
            let (room, input_width) = (ringed.inset(m.ring).size, text_right + CARET_MARGIN);
            let theme = cx.theme();
            let background = crate::theme::opaque(theme.background);
            div()
                .absolute()
                .left(ringed.left())
                .top(ringed.top())
                .w(ringed.size.width)
                .h(ringed.size.height)
                .border_2()
                .border_color(theme.ring)
                .overflow_hidden()
                .bg(background)
                // Its own Cut/Copy/Paste menu, not the grid's, which would also take focus and commit the edit.
                .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                .on_action(|_: &ShowContextMenu, _, _| {})
                // The input passes on a Copy with nothing selected, and the grid's would copy the cell's old value.
                .on_action(|_: &Copy, _, _| {})
                // Likewise an Undo or Redo with nothing to replay, which the grid's would apply to other cells.
                .on_action(|_: &Undo, _, _| {})
                .on_action(|_: &Redo, _, _| {})
                .on_action(cx.listener(|this, _: &NextCell, window, cx| this.step_edit(true, window, cx)))
                .on_action(cx.listener(|this, _: &PrevCell, window, cx| this.step_edit(false, window, cx)))
                .when(picker.is_some(), |editor| {
                    editor
                        .key_context(PICKING)
                        .on_action(cx.listener(|this, _: &PrevChoice, _, cx| this.step_choice(-1, cx)))
                        .on_action(cx.listener(|this, _: &NextChoice, _, cx| this.step_choice(1, cx)))
                })
                .child(
                    Input::new(&input)
                        .context_menu(crate::context_menu::input(&input))
                        .appearance(false)
                        .size_full()
                        .w(input_width.max(room.width))
                        .pl(m.cell_pad_x)
                        .pr((room.width - input_width).max(px(0.)))
                        .pt(m.cell_pad_y)
                        .pb((room.height - m.cell_pad_y - m.line_height).max(px(0.)))
                        .line_height(m.line_height)
                        .text_size(m.font_size)
                        .font_family(theme.mono_font_family.clone()),
                )
                .child(div().absolute().top_0().bottom_0().left(text_right + CARET).right_0().bg(background))
                .children(picker)
        })
    }
}

impl Render for Grid {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_layout(window, cx);
        let entity = cx.entity();
        let weak = entity.downgrade();
        let editor = self.editor_overlay(cx);
        let grid = div()
            .id("grid")
            .debug_selector(|| "grid".into())
            .key_context(CONTEXT)
            .track_focus(&self.focus_handle)
            .size_full()
            .overflow_hidden()
            .on_action(cx.listener(|this, _: &MoveUp, _, cx| this.arrow(Arrow::Up, false, cx)))
            .on_action(cx.listener(|this, _: &MoveDown, _, cx| this.arrow(Arrow::Down, false, cx)))
            .on_action(cx.listener(|this, _: &MoveLeft, _, cx| this.arrow(Arrow::Left, false, cx)))
            .on_action(cx.listener(|this, _: &MoveRight, _, cx| this.arrow(Arrow::Right, false, cx)))
            .on_action(cx.listener(|this, _: &SelectUp, _, cx| this.arrow(Arrow::Up, true, cx)))
            .on_action(cx.listener(|this, _: &SelectDown, _, cx| this.arrow(Arrow::Down, true, cx)))
            .on_action(cx.listener(|this, _: &SelectLeft, _, cx| this.arrow(Arrow::Left, true, cx)))
            .on_action(cx.listener(|this, _: &SelectRight, _, cx| this.arrow(Arrow::Right, true, cx)))
            .on_action(cx.listener(|this, _: &PageUp, _, cx| this.jump(-(this.visible_rows() as isize), cx)))
            .on_action(cx.listener(|this, _: &PageDown, _, cx| this.jump(this.visible_rows() as isize, cx)))
            .on_action(cx.listener(|this, _: &MoveToTop, _, cx| this.jump(isize::MIN / 2, cx)))
            .on_action(cx.listener(|this, _: &MoveToBottom, _, cx| this.jump(isize::MAX / 2, cx)))
            .on_action(cx.listener(|this, _: &ClearSelection, window, cx| this.escape(window, cx)))
            .on_action(cx.listener(|this, _: &ViewCell, window, cx| this.enter(window, cx)))
            .on_action(cx.listener(|this, _: &ViewCellValue, _, cx| this.view_value(cx)))
            .on_action(cx.listener(|this, _: &ToggleDeleteRow, _, cx| this.delete_focused_row(cx)))
            .on_action(cx.listener(|this, _: &SetNull, _, cx| this.null_focused_cell(cx)))
            .on_action(cx.listener(|this, _: &ToggleValue, _, cx| this.toggle_focused(cx)))
            .on_action(cx.listener(|this, _: &Paste, _, cx| this.paste(cx)))
            .on_action(cx.listener(|this, _: &Undo, _, cx| this.table_event(GridEvent::Undo, cx)))
            .on_action(cx.listener(|this, _: &Redo, _, cx| this.table_event(GridEvent::Redo, cx)))
            .on_action(cx.listener(|this, _: &ApplyChanges, window, cx| {
                this.commit_edit(window, cx);
                this.table_event(GridEvent::Apply, cx)
            }))
            .on_action(cx.listener(|this, _: &RefreshData, window, cx| {
                this.commit_edit(window, cx);
                this.table_event(GridEvent::Refresh, cx)
            }))
            .on_action(cx.listener(|_, _: &ExportResults, _, cx| cx.emit(GridEvent::Export)))
            .on_action(cx.listener(|this, _: &Copy, window, cx| this.copy(true, window, cx)))
            .on_action(cx.listener(|this, _: &SelectAll, _, cx| this.select_all(cx)))
            .on_scroll(cx.listener(Self::scroll_wheel))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::right_down))
            // Shift+F10 opens the menu on the selection, not on what was last right-clicked.
            .capture_action(
                cx.listener(|this, _: &ShowContextMenu, _, _| this.menu_target = this.keyboard_menu_target()),
            )
            .child(
                canvas(
                    {
                        let entity = entity.clone();
                        move |bounds, window, cx| prepaint(&entity, bounds, window, cx)
                    },
                    move |bounds, frame, window, cx| paint(&entity, bounds, frame, window, cx),
                )
                .size_full(),
            )
            // Each bar has a lane of its own, clear of the cells, so it can show at all times.
            .child(lane_bar(Scrollbar::vertical(&self.scroll.bar(Axis::Vertical))))
            .child(lane_bar(Scrollbar::horizontal(&self.scroll.bar(Axis::Horizontal))))
            .children(editor)
            // Opens after right_down has picked what the click landed on. The editor stops its right-clicks first.
            .context_menu(move |menu, window, cx| Grid::menu(&weak, menu, window, cx));
        div().relative().size_full().child(grid).child(lane_guard(self.scroll.clone()))
    }
}

fn lane_bar(bar: Scrollbar) -> Scrollbar {
    bar.mode(ScrollbarMode::Always).styles(|styles| styles.track(|track| track.width(LANE)))
}

// GPUI Kit's bars take only a primary press. Any other on a lane would reach the grid and open the menu of the focused
// cell, so this runs first and stops it.
fn lane_guard(scroll: GridScroll) -> impl IntoElement {
    canvas(
        |_, _, _| {},
        move |_, _, window, _| {
            let lanes = scroll.lane_bounds();
            window.on_mouse_event(move |event: &MouseDownEvent, phase, _, cx| {
                let in_lane = lanes.iter().any(|lane| lane.contains(&event.position));
                if phase.bubble() && in_lane && event.button != MouseButton::Left {
                    cx.stop_propagation();
                }
            });
        },
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

#[derive(Clone, Copy)]
struct Colors {
    background: Hsla,
    stripe: Hsla,
    head: Hsla,
    hover: Hsla,
    border: Hsla,
    text: Hsla,
    muted: Hsla,
    accent: Hsla,
    focused_row: Hsla,
    focused_cell: Hsla,
    selected: Hsla,
    selected_hover: Hsla,
    head_selected: Hsla,
    handle: Hsla,
    // Type names in the header, and key icons: a gold key, a blue link, as in the tree and the ER diagram.
    faint: Hsla,
    key: Hsla,
    link: Hsla,
    link_text: Hsla,
    staged: Hsla,
    staged_border: Hsla,
    deleted: Hsla,
    added: Hsla,
    // A ticked checkbox's tick, on the accent, and an empty one's border.
    on_accent: Hsla,
    check_border: Hsla,
    danger: Hsla,
    success: Hsla,
    number: Hsla,
    date: Hsla,
    json: Hsla,
}

// Mixes `amount` of `a` into `b`, in sRGB.
fn mix(a: Hsla, b: Hsla, amount: f32) -> Hsla {
    let (a, b) = (a.to_rgb(), b.to_rgb());
    let lerp = |x: f32, y: f32| x * amount + y * (1. - amount);
    Rgba { r: lerp(a.r, b.r), g: lerp(a.g, b.g), b: lerp(a.b, b.b), a: lerp(a.a, b.a) }.into()
}

// Built once per theme, not every frame.
struct GridColors(Colors);

impl Global for GridColors {}

impl Colors {
    fn new(cx: &App) -> Self {
        let theme = cx.theme();
        let accent = theme.primary;
        // Cells sit on the results pane, so tints mix against the base background.
        let background = theme.background;
        let syntax =
            |name: &str| theme.highlight_theme.style(name).and_then(|style| style.color).unwrap_or(theme.foreground);
        Self {
            background: theme.table,
            stripe: mix(theme.foreground, theme.table, 0.035),
            head: theme.table_head,
            hover: theme.table_hover,
            border: theme.border,
            text: theme.foreground,
            muted: theme.muted_foreground,
            accent,
            focused_row: mix(accent, background, 0.06),
            focused_cell: mix(accent, background, 0.14),
            selected: mix(accent, background, 0.22),
            selected_hover: mix(accent, background, 0.28),
            head_selected: mix(accent, theme.table_head, 0.22),
            handle: accent.opacity(0.5),
            faint: theme.muted_foreground.opacity(0.75),
            key: theme.warning,
            link: accent,
            link_text: accent,
            staged: mix(theme.warning, background, 0.22),
            staged_border: theme.warning.opacity(0.55),
            deleted: theme.danger.opacity(0.11),
            added: theme.success.opacity(0.22),
            on_accent: theme.primary_foreground,
            check_border: theme.muted_foreground.opacity(0.7),
            danger: theme.danger,
            success: theme.success,
            number: syntax("number"),
            date: syntax("constant"),
            json: syntax("string.special"),
        }
        .readable()
    }

    // Tinted cell text keeps 4.5:1 on every fill, leaning toward the text colour only as far as it must.
    fn readable(mut self) -> Self {
        let fills = [
            self.background,
            self.stripe,
            self.hover,
            self.focused_row,
            self.focused_cell,
            self.selected,
            self.selected_hover,
            self.staged,
            self.added,
            self.deleted,
        ]
        .map(|fill| Hsla::from(Rgba::from(self.background).blend(fill.into())));
        let text = self.text;
        let readable = |tint: Hsla| {
            (0..=10)
                .map(|step| mix(text, tint, step as f32 / 10.))
                .find(|tint| fills.iter().all(|fill| crate::theme::contrast(*tint, *fill) >= 4.5))
                .unwrap_or(text)
        };
        self.link_text = readable(self.link);
        self.number = readable(self.number);
        self.date = readable(self.date);
        self.json = readable(self.json);
        self
    }

    fn typed(&self, family: TypeFamily) -> Option<Hsla> {
        match family {
            TypeFamily::Number => Some(self.number),
            TypeFamily::Date | TypeFamily::Time | TypeFamily::DateTime => Some(self.date),
            TypeFamily::Json | TypeFamily::Array => Some(self.json),
            _ => None,
        }
    }
}

struct Layer {
    mask: Bounds<Pixels>,
    quads: Vec<PaintQuad>,
    texts: Vec<(ShapedLine, Point<Pixels>)>,
    icons: Vec<(Bounds<Pixels>, SharedString, Hsla)>,
}

impl Layer {
    fn new(mask: Bounds<Pixels>) -> Self {
        Self { mask, quads: Vec::new(), texts: Vec::new(), icons: Vec::new() }
    }
}

pub struct Frame {
    layers: Vec<Layer>,
    hitbox: Hitbox,
    pointer: Vec<Hitbox>,
    resize: Vec<Hitbox>,
    line_height: Pixels,
    resizing: bool,
}

// Runs of whitespace collapse into one space and are dropped at the ends.
fn display_text(text: &str) -> Cow<'_, str> {
    let text = match text.char_indices().nth(MAX_CELL_CHARS) {
        Some((ix, _)) => &text[..ix],
        None => text,
    };
    let collapsible = |c: char| matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0c');
    let clean = !text.contains(['\t', '\n', '\r', '\x0c'])
        && !text.contains("  ")
        && !text.starts_with(' ')
        && !text.ends_with(' ');
    if clean {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    for word in text.split(collapsible).filter(|w| !w.is_empty()) {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    Cow::Owned(out)
}

struct Shaper {
    font: Font,
    size: Pixels,
    wrapper: LineWrapperHandle,
}

impl Shaper {
    fn new(font: Font, size: Pixels, window: &Window) -> Self {
        let wrapper = window.text_system().line_wrapper(font.clone(), size);
        Self { font, size, wrapper }
    }

    fn fits(&mut self, text: &str, width: Pixels) -> bool {
        self.wrapper.truncation_range(text, width, "…", TruncateFrom::End).is_none()
    }

    // Cut with an ellipsis to fit `width`.
    fn shape(&mut self, text: &str, color: Hsla, width: Pixels, window: &Window) -> ShapedLine {
        self.shape_run(text, color, width, None, window)
    }

    fn shape_struck(&mut self, text: &str, color: Hsla, width: Pixels, window: &Window) -> ShapedLine {
        self.shape_run(text, color, width, Some(StrikethroughStyle { thickness: px(1.), color: Some(color) }), window)
    }

    fn shape_run(
        &mut self,
        text: &str,
        color: Hsla,
        width: Pixels,
        strikethrough: Option<StrikethroughStyle>,
        window: &Window,
    ) -> ShapedLine {
        let text: SharedString = match self.wrapper.truncation_range(text, width, "…", TruncateFrom::End) {
            Some(cut) => format!("{}…", &text[..cut.start]).into(),
            None => text.to_string().into(),
        };
        let run = TextRun {
            len: text.len(),
            font: self.font.clone(),
            color,
            background_color: None,
            underline: None,
            strikethrough,
        };
        window.text_system().shape_line(text, self.size, &[run], None)
    }
}

fn prepaint(entity: &Entity<Grid>, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App) -> Frame {
    let body = entity.update(cx, |grid, cx| {
        let body = grid.lay_out(bounds);
        grid.check_load_more(cx);
        body
    });
    let grid = entity.read(cx);
    let sheet = Sheet::new(grid, bounds, body, window, cx);
    let base = grid_font(cx);
    let size = sheet.m.font_size;
    let mut shapers = Shapers {
        plain: Shaper::new(base.clone(), size, window),
        italic: Shaper::new(Font { style: FontStyle::Italic, ..base.clone() }, size, window),
        bold: Shaper::new(Font { weight: FontWeight::SEMIBOLD, ..base }, size, window),
    };

    let mut background = Layer::new(bounds);
    background.quads.push(fill(bounds, sheet.colors.background));
    let (cells, checks) = sheet.cells(&mut shapers, window, cx);
    let (gutter, gutter_mask) = sheet.gutter(&mut shapers.plain, window);
    let (header, header_mask, resize) = sheet.header(&mut shapers, window);
    let (corner, edges) = sheet.corner_and_edges();

    let resizing = matches!(grid.press, Some(Press::Resize { .. }));
    let line_height = sheet.m.line_height;
    let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
    let pointer = [header_mask, gutter_mask.intersect(&sheet.gutter_rows())]
        .into_iter()
        .chain(checks.into_iter().map(|check| body.intersect(&check)))
        .map(|area| window.insert_hitbox(area, HitboxBehavior::Normal))
        .collect();
    let resize = resize.into_iter().map(|area| window.insert_hitbox(area, HitboxBehavior::Normal)).collect();
    let layers = vec![background, cells, gutter, header, corner, edges];
    Frame { layers, hitbox, pointer, resize, line_height, resizing }
}

struct Shapers {
    plain: Shaper,
    italic: Shaper,
    bold: Shaper,
}

// What every layer of a frame reads: the grid, where the body sits and which rows and columns are on screen.
struct Sheet<'a> {
    grid: &'a Grid,
    colors: Colors,
    m: Metrics,
    bounds: Bounds<Pixels>,
    body: Bounds<Pixels>,
    scroll_x: Pixels,
    first_shown: usize,
    above: Pixels,
    shown_rows: Range<usize>,
    visible_cols: Range<usize>,
    columns_right: Pixels,
    rows_bottom: Pixels,
    focused: bool,
    has_selection: bool,
    focus_display: Option<usize>,
    hover_row: Option<usize>,
}

// What the cells of one row share.
struct RowAt {
    row: usize,
    global: usize,
    top: Pixels,
    deleted: bool,
    added: bool,
}

// Per frame, for the cells.
struct CellStyle<'a> {
    null: SharedString,
    tints: Vec<Option<Hsla>>,
    band_rows: &'a BTreeSet<usize>,
    band_cols: &'a BTreeSet<usize>,
    editable: bool,
}

impl<'a> Sheet<'a> {
    fn new(grid: &'a Grid, bounds: Bounds<Pixels>, body: Bounds<Pixels>, window: &Window, cx: &App) -> Self {
        let m = grid.metrics;
        let total_width = grid.col_x.last().copied().unwrap_or_default();
        let rows = grid.order.len();
        let scroll_x = grid.scroll_x();
        let (first_shown, above) = grid.first_shown();
        let first_row = first_shown.min(rows);
        let last_row = (first_shown + ((body.size.height + above) / m.row_height).ceil() as usize).min(rows);
        let first_col = grid.column_at(scroll_x).unwrap_or(grid.columns.len());
        let end_col = grid.col_x.partition_point(|&left| left < scroll_x + body.size.width).min(grid.columns.len());
        let selection = &grid.selection;
        let mut sheet = Self {
            grid,
            colors: cx.global::<GridColors>().0,
            m,
            bounds,
            body,
            scroll_x,
            first_shown,
            above,
            shown_rows: first_row..last_row,
            visible_cols: first_col..end_col.max(first_col),
            columns_right: body.left() + total_width - scroll_x,
            rows_bottom: px(0.),
            focused: grid.focus_handle.is_focused(window),
            has_selection: !selection.is_empty(),
            focus_display: selection.focus_row.and_then(|row| grid.order.display_of(row)),
            hover_row: match grid.hover {
                Some(Target::Cell { row, .. } | Target::Check { row, .. } | Target::Gutter { row }) => Some(row),
                _ => None,
            },
        };
        sheet.rows_bottom = sheet.row_top(rows);
        sheet
    }

    fn row_top(&self, row: usize) -> Pixels {
        place_row(self.body.top(), self.first_shown, self.above, self.m.row_height, row)
    }

    fn col_left(&self, col: usize) -> Pixels {
        self.body.left() + self.grid.col_x[col] - self.scroll_x
    }

    // Also returns the checkboxes a click flips, which take the pointing hand.
    fn cells(&self, shapers: &mut Shapers, window: &Window, cx: &App) -> (Layer, Vec<Bounds<Pixels>>) {
        let (grid, colors, m) = (self.grid, &self.colors, &self.m);
        let overlay = grid.overlay.as_ref();
        let typed = setting_bool(cx, TYPE_COLORS_KEY, false);
        // Foreign keys take the link colour, as they open the rows they point at.
        let tints = self
            .visible_cols
            .clone()
            .map(|col| {
                let column = grid.columns[col];
                match overlay.is_some_and(|overlay| overlay.foreign.contains_key(&column)) {
                    true => Some(colors.link_text),
                    false => typed
                        .then(|| colors.typed(type_family(grid.dialect, &grid.set.columns[column].type_name)))
                        .flatten(),
                }
            })
            .collect();
        let (band_rows, band_cols) = grid.selection.bands();
        let style = CellStyle {
            null: t(cx, "common.null"),
            tints,
            band_rows,
            band_cols,
            editable: overlay.is_some_and(|overlay| overlay.editable),
        };
        let striped = setting_bool(cx, STRIPES_KEY, false);
        let mut checks = Vec::new();
        let mut cells = Layer::new(self.body);
        for row in self.shown_rows.clone() {
            let Some(global) = grid.order.global_at(row) else { continue };
            let top = self.row_top(row);
            let focused_row = self.focus_display == Some(row) && !self.has_selection;
            let row_fill = if focused_row {
                Some(colors.focused_row)
            } else if self.hover_row == Some(row) {
                Some(colors.hover)
            } else {
                None
            };
            let row_band =
                Bounds::from_corners(point(self.body.left(), top), point(self.columns_right, top + m.row_height));
            if striped && row % 2 == 1 {
                cells.quads.push(fill(row_band, colors.stripe));
            }
            if let Some(color) = row_fill {
                cells.quads.push(fill(row_band, color));
            }
            let at = RowAt { row, global, top, deleted: grid.is_deleted(global), added: grid.is_added(global) };
            if at.deleted {
                cells.quads.push(fill(row_band, colors.deleted));
            }
            if at.added {
                cells.quads.push(fill(row_band, colors.added));
            }
            for col in self.visible_cols.clone() {
                self.cell(&at, col, &style, &mut cells, &mut checks, shapers, window);
            }
            cells.quads.push(fill(
                Bounds::from_corners(
                    point(self.body.left(), top + m.row_height - m.line),
                    point(self.columns_right, top + m.row_height),
                ),
                colors.border,
            ));
        }
        for col in self.visible_cols.clone() {
            let right = self.col_left(col + 1);
            cells.quads.push(fill(
                Bounds::from_corners(
                    point(right - m.line, self.body.top()),
                    point(right, self.rows_bottom.min(self.body.bottom())),
                ),
                colors.border,
            ));
        }
        (cells, checks)
    }

    #[allow(clippy::too_many_arguments)]
    fn cell(
        &self,
        at: &RowAt,
        col: usize,
        style: &CellStyle,
        cells: &mut Layer,
        checks: &mut Vec<Bounds<Pixels>>,
        shapers: &mut Shapers,
        window: &Window,
    ) {
        let (grid, colors, m) = (self.grid, &self.colors, &self.m);
        let (row, global, top, deleted) = (at.row, at.global, at.top, at.deleted);
        let overlay = grid.overlay.as_ref();
        let selection = &grid.selection;
        let has_selection = self.has_selection;
        let column = grid.columns[col];
        let left = self.col_left(col);
        let width = grid.col_x[col + 1] - grid.col_x[col];
        let cell = Bounds::new(point(left, top), size(width, m.row_height));
        let edges = range::highlight(
            row,
            col,
            selection.range().as_ref(),
            style.band_rows,
            style.band_cols,
            grid.order.len(),
            grid.columns.len(),
        );
        let focus_here = self.focus_display == Some(row) && selection.focus_col == col as isize;
        let staged = !at.added && overlay.is_some_and(|overlay| overlay.staged.contains_key(&(global, column)));
        if edges.is_some() {
            let color = if self.hover_row == Some(row) { colors.selected_hover } else { colors.selected };
            cells.quads.push(fill(cell, color));
        } else if staged {
            cells.quads.push(fill(cell, colors.staged));
        } else if focus_here && !has_selection {
            cells.quads.push(fill(cell, colors.focused_cell));
        }
        let value = grid.shown(global, column);
        let jump = overlay.is_some_and(|overlay| overlay.foreign.contains_key(&column))
            && !value.is_null()
            && matches!(grid.hover, Some(Target::Cell { row: r, col: c } | Target::Jump { row: r, col: c }) if r == row && c == col);
        let marks = overlay.and_then(|overlay| overlay.marks.get(&(global, column))).map_or(&[][..], Vec::as_slice);
        let marks_width = (m.icon + m.gap) * marks.len() as f32;
        let jump_width = if jump { m.chevron } else { px(0.) };
        let text_width = width - m.cell_pad_x * 2. - jump_width - marks_width;
        // Booleans are checkboxes in every grid. Only an editable table view's take clicks.
        if let Some(on) = copy::flag(value, &grid.set.columns[column].type_name) {
            let check = grid.check_box(row, col);
            if style.editable && !deleted && !grid.locked(global, column) {
                checks.push(check);
            }
            self.checkbox(check, on, cells);
        } else {
            let color = style.tints[col - self.visible_cols.start].unwrap_or(colors.text);
            let text = ValueText { value, column, deleted, left, width: text_width, color };
            let line = self.value_text(&text, &style.null, shapers, window);
            cells.texts.push((line.0, point(line.1, top + m.cell_pad_y)));
        }
        let inner = Bounds::new(cell.origin, size(width - m.line, m.row_height - m.line));
        if staged && edges.is_none() {
            cells.quads.push(quad(
                inner,
                px(0.),
                transparent_black(),
                px(1.),
                colors.staged_border,
                BorderStyle::Solid,
            ));
        }
        if overlay.is_some_and(|overlay| overlay.invalid.contains(&(global, column))) {
            cells.quads.push(quad(inner, px(0.), transparent_black(), px(1.), colors.danger, BorderStyle::Solid));
        }
        let right = left + width - m.cell_pad_x - jump_width;
        for (ix, icon) in marks.iter().enumerate() {
            let x = right - (m.icon + m.gap) * (marks.len() - ix) as f32 + m.gap;
            let y = top + (m.row_height - m.line - m.icon) / 2.;
            cells.icons.push((Bounds::new(point(x, y), size(m.icon, m.icon)), icon.path(), colors.muted));
        }
        if jump {
            self.jump_button(row, col, cells);
        }
        if let Some(edges) = edges {
            let side = |on: bool| if on { px(2.) } else { px(0.) };
            let widths = Edges {
                top: side(edges.top),
                right: side(edges.right),
                bottom: side(edges.bottom),
                left: side(edges.left),
            };
            cells.quads.push(quad(inner, px(0.), transparent_black(), widths, colors.accent, BorderStyle::Solid));
        }
        if focus_here && self.focused {
            cells.quads.push(quad(inner, px(0.), transparent_black(), px(2.), colors.accent, BorderStyle::Solid));
        } else if focus_here && !has_selection && !staged {
            cells.quads.push(quad(inner, px(0.), transparent_black(), px(1.), colors.accent, BorderStyle::Solid));
        }
    }

    fn checkbox(&self, check: Bounds<Pixels>, on: bool, cells: &mut Layer) {
        let colors = &self.colors;
        match on {
            true => {
                let tick = check.inset(check.size.width * 0.15);
                cells.quads.push(quad(check, px(3.), colors.accent, px(0.), colors.accent, BorderStyle::Solid));
                cells.icons.push((tick, Lucide::Check.path(), colors.on_accent));
            }
            false => cells.quads.push(quad(
                check,
                px(3.),
                transparent_black(),
                px(1.),
                colors.check_border,
                BorderStyle::Solid,
            )),
        }
    }

    // The line and where it starts.
    fn value_text(&self, text: &ValueText, null: &str, shapers: &mut Shapers, window: &Window) -> (ShapedLine, Pixels) {
        let (colors, m) = (&self.colors, &self.m);
        let number = match text.value {
            barsql_db::Cell::Number(value) => Some(shown_number(value)),
            _ => None,
        };
        let shape = |shaper: &mut Shaper, value: &str, color: Hsla| match text.deleted {
            true => shaper.shape_struck(value, colors.muted, text.width, window),
            false => shaper.shape(value, color, text.width, window),
        };
        let line = match (&number, text.value.display()) {
            (Some(number), _) => shape(&mut shapers.plain, number, text.color),
            (None, Some(value)) => shape(&mut shapers.plain, &display_text(value), text.color),
            (None, None) => shape(&mut shapers.italic, null, colors.muted),
        };
        // Numbers line up on their decimal point, as in a spreadsheet: a shorter fraction leaves room on the
        // right.
        let x = match &number {
            Some(number) => {
                let pad = m.ch * self.grid.fractions[text.column].saturating_sub(fraction_len(number)) as f32;
                text.left + m.cell_pad_x + (text.width - line.width - pad).max(px(0.))
            }
            None => text.left + m.cell_pad_x,
        };
        (line, x)
    }

    fn jump_button(&self, row: usize, col: usize, cells: &mut Layer) {
        let (colors, m) = (&self.colors, &self.m);
        let button = self.grid.jump_box(row, col);
        let hot = matches!(self.grid.hover, Some(Target::Jump { .. }));
        let (border, background, color) =
            if hot { (colors.accent, colors.hover, colors.accent) } else { (colors.border, colors.head, colors.muted) };
        cells.quads.push(quad(button, m.radius, background, px(1.), border, BorderStyle::Solid));
        let icon = Bounds::new(button.center() - point(m.icon / 2., m.icon / 2.), size(m.icon, m.icon));
        cells.icons.push((icon, Lucide::ExternalLink.path(), color));
    }

    // The gutter's rows end with the last row, short of the body's bottom.
    fn gutter_rows(&self) -> Bounds<Pixels> {
        let m = &self.m;
        Bounds::from_corners(
            point(self.bounds.left(), self.bounds.top() + m.header_height),
            point(self.bounds.left() + m.gutter_width, self.rows_bottom.min(self.body.bottom())),
        )
    }

    // Also returns its mask.
    fn gutter(&self, plain: &mut Shaper, window: &Window) -> (Layer, Bounds<Pixels>) {
        let (grid, colors, m) = (self.grid, &self.colors, &self.m);
        let (bounds, body) = (self.bounds, self.body);
        let selection = &grid.selection;
        let (focus_display, has_selection, hover_row) = (self.focus_display, self.has_selection, self.hover_row);
        let gutter_mask = Bounds::from_corners(
            point(bounds.left(), bounds.top() + m.header_height),
            point(bounds.left() + m.gutter_width, body.bottom()),
        );
        let mut gutter = Layer::new(gutter_mask);
        for row in self.shown_rows.clone() {
            let top = self.row_top(row);
            let cell = Bounds::new(point(bounds.left(), top), size(m.gutter_width, m.row_height));
            let focused_row = focus_display == Some(row) && !has_selection;
            let focus_here = focused_row && selection.focus_col == GUTTER;
            let hovered_cell = grid.hover == Some(Target::Gutter { row });
            let color = if focus_here {
                colors.focused_cell
            } else if focused_row {
                colors.focused_row
            } else if hover_row == Some(row) {
                colors.hover
            } else {
                colors.head
            };
            gutter.quads.push(fill(cell, color));
            if grid.order.global_at(row).is_some_and(|global| grid.is_deleted(global)) {
                gutter.quads.push(fill(cell, colors.deleted));
            }
            if grid.order.global_at(row).is_some_and(|global| grid.is_added(global)) {
                gutter.quads.push(fill(cell, colors.added));
            }
            let global = grid.order.global_at(row);
            let (label, text_color) = match global {
                Some(global) if grid.is_deleted(global) => ("\u{2212}".to_string(), colors.danger),
                Some(global) if grid.is_added(global) => ("+".to_string(), colors.success),
                _ => ((row + 1).to_string(), if hovered_cell { colors.text } else { colors.muted }),
            };
            let line = plain.shape(&label, text_color, m.gutter_width - m.gutter_pad_x * 2., window);
            let x = cell.right() - m.line - m.gutter_pad_x - line.width;
            gutter.texts.push((line, point(x, top + m.cell_pad_y)));
            gutter.quads.push(fill(
                Bounds::from_corners(point(cell.left(), cell.bottom() - m.line), cell.bottom_right()),
                colors.border,
            ));
            let inner = Bounds::new(cell.origin, size(m.gutter_width - m.line, m.row_height - m.line));
            if focus_display == Some(row) && selection.focus_col == GUTTER && self.focused {
                gutter.quads.push(quad(inner, px(0.), transparent_black(), px(2.), colors.accent, BorderStyle::Solid));
            } else if focus_here {
                gutter.quads.push(quad(inner, px(0.), transparent_black(), px(1.), colors.accent, BorderStyle::Solid));
            }
        }
        let rows = self.gutter_rows();
        gutter.quads.push(fill(
            Bounds::from_corners(point(rows.right() - m.line, rows.top()), rows.bottom_right()),
            colors.border,
        ));
        (gutter, gutter_mask)
    }

    // Also returns its mask and the columns' resize handles.
    fn header(&self, shapers: &mut Shapers, window: &Window) -> (Layer, Bounds<Pixels>, Vec<Bounds<Pixels>>) {
        let (colors, m) = (&self.colors, &self.m);
        let (bounds, body) = (self.bounds, self.body);
        let header_mask = Bounds::from_corners(
            point(bounds.left() + m.gutter_width, bounds.top()),
            point(body.right(), bounds.top() + m.header_height),
        );
        let mut header = Layer::new(header_mask);
        let mut resize = Vec::new();
        for col in self.visible_cols.clone() {
            let handle = self.header_cell(col, &mut header, shapers, window);
            resize.push(handle.intersect(&header_mask));
        }
        header.quads.push(fill(
            Bounds::from_corners(
                point(header_mask.left(), header_mask.bottom() - m.line),
                point(self.columns_right.min(body.right()), header_mask.bottom()),
            ),
            colors.border,
        ));
        (header, header_mask, resize)
    }

    // Returns the column's resize handle.
    fn header_cell(&self, col: usize, header: &mut Layer, shapers: &mut Shapers, window: &Window) -> Bounds<Pixels> {
        let (grid, colors, m) = (self.grid, &self.colors, &self.m);
        let (bounds, overlay, selection) = (self.bounds, grid.overlay.as_ref(), &grid.selection);
        let Shapers { plain, bold, .. } = shapers;
        let column = grid.columns[col];
        let left = self.col_left(col);
        let width = grid.col_x[col + 1] - grid.col_x[col];
        let cell = Bounds::new(point(left, bounds.top()), size(width, m.header_height));
        let selected = selection.has_column(column);
        let hover = match grid.hover {
            Some(Target::Header { col: hovered, zone }) if hovered == col => Some(zone),
            _ => None,
        };
        let color = if selected {
            colors.head_selected
        } else if hover.is_some() {
            colors.hover
        } else {
            colors.head
        };
        header.quads.push(fill(cell, color));
        let chevron = Bounds::new(
            point(cell.right() - m.cell_pad_x - m.chevron, cell.top() + (m.header_height - m.chevron) / 2.),
            size(m.chevron, m.chevron),
        );
        let key = grid.key_icon(column);
        let mut title_left = left + m.cell_pad_x;
        if let Some(icon) = key {
            let top = cell.top() + (m.header_height - m.line - m.icon) / 2.;
            let color = if icon == Lucide::KeyRound { colors.key } else { colors.link };
            header.icons.push((Bounds::new(point(title_left, top), size(m.icon, m.icon)), icon.path(), color));
            title_left += m.icon + m.gap;
        }
        let title_width = chevron.left() - m.gap - title_left;
        let title_color = if selected { colors.accent } else { colors.text };
        let meta = &grid.set.columns[column];
        let line = bold.shape(&display_text(&meta.name), title_color, title_width, window);
        let title_top = cell.top() + (m.header_height - m.line - m.line_height) / 2.;
        // The type follows faintly, when the name leaves room for all of it. A cut `var…` says nothing.
        let room = title_width - line.width - m.gap;
        let type_name = display_type(grid.dialect, &meta.type_name);
        if !grid.fixed() && !type_name.is_empty() && room > px(0.) && plain.fits(&type_name, room) {
            let type_name = plain.shape(&type_name, colors.faint, room, window);
            header.texts.push((type_name, point(title_left + line.width + m.gap, title_top)));
        }
        header.texts.push((line, point(title_left, title_top)));
        let (sort_column, desc) = match overlay.filter(|overlay| !overlay.local) {
            Some(overlay) => (overlay.sort.map(|(c, _)| c), overlay.sort.is_some_and(|(_, desc)| desc)),
            None => (grid.sort.column, grid.sort.desc),
        };
        let sorted = sort_column == Some(column);
        if hover == Some(Zone::Sort) {
            header.quads.push(quad(chevron, m.radius, colors.hover, px(0.), transparent_black(), BorderStyle::Solid));
        }
        // An unsorted column shows its sort button only under the pointer, so a wide result isn't a row of chevrons.
        // The space stays reserved, so names don't shift as the pointer moves.
        if !grid.fixed() && (sorted || hover.is_some()) {
            let icon = match (sorted, desc) {
                (true, false) => Lucide::ChevronUp,
                (true, true) => Lucide::ChevronDown,
                (false, _) => Lucide::ChevronsUpDown,
            };
            let icon_color = if sorted {
                colors.accent
            } else if hover == Some(Zone::Sort) {
                colors.text
            } else {
                colors.muted
            };
            let icon_bounds = Bounds::new(chevron.center() - point(m.icon / 2., m.icon / 2.), size(m.icon, m.icon));
            header.icons.push((icon_bounds, icon.path(), icon_color));
        }
        if selected {
            header.quads.push(fill(
                Bounds::from_corners(
                    point(cell.left(), cell.bottom() - m.line - m.ring),
                    point(cell.right(), cell.bottom() - m.line),
                ),
                colors.accent,
            ));
        }
        header.quads.push(fill(
            Bounds::from_corners(point(cell.right() - m.line, cell.top()), cell.bottom_right()),
            colors.border,
        ));
        let handle = Bounds::from_corners(point(cell.right() - px(RESIZE_HANDLE_PX), cell.top()), cell.bottom_right());
        let resizing = matches!(grid.press, Some(Press::Resize { column: c, .. }) if c == column);
        if hover == Some(Zone::Resize) || resizing {
            header.quads.push(fill(handle, colors.handle));
        }
        handle
    }

    fn corner_and_edges(&self) -> (Layer, Layer) {
        let (colors, m) = (&self.colors, &self.m);
        let (bounds, body) = (self.bounds, self.body);
        let corner_bounds = Bounds::new(bounds.origin, size(m.gutter_width, m.header_height));
        let mut corner = Layer::new(corner_bounds);
        corner.quads.push(fill(corner_bounds, colors.head));
        corner.quads.push(quad(
            corner_bounds,
            px(0.),
            transparent_black(),
            Edges { top: px(0.), right: px(1.), bottom: px(1.), left: px(0.) },
            colors.border,
            BorderStyle::Solid,
        ));

        // Along each bar's lane.
        let (lanes, end) = (self.grid.scroll.lanes(), body.bottom_right() + point(m.line, m.line));
        let mut edges = Layer::new(bounds);
        if lanes.width > px(0.) {
            edges.quads.push(fill(Bounds::from_corners(point(body.right(), bounds.top()), end), colors.border));
        }
        if lanes.height > px(0.) {
            edges.quads.push(fill(Bounds::from_corners(point(bounds.left(), body.bottom()), end), colors.border));
        }
        (corner, edges)
    }
}

struct ValueText<'a> {
    value: barsql_db::Cell<'a>,
    column: usize,
    deleted: bool,
    left: Pixels,
    width: Pixels,
    color: Hsla,
}

fn paint(entity: &Entity<Grid>, _: Bounds<Pixels>, frame: Frame, window: &mut Window, cx: &mut App) {
    let Frame { layers, hitbox, pointer, resize, line_height, resizing } = frame;
    for layer in layers {
        window.with_content_mask(Some(ContentMask { bounds: layer.mask }), |window| {
            for quad in layer.quads {
                window.paint_quad(quad);
            }
            for (line, origin) in layer.texts {
                line.paint(origin, line_height, TextAlign::Left, None, window, cx).ok();
            }
            for (bounds, path, color) in layer.icons {
                window.paint_svg(bounds, path, None, TransformationMatrix::unit(), color, cx).ok();
            }
        });
    }
    for area in &pointer {
        window.set_cursor_style(CursorStyle::PointingHand, area);
    }
    for area in &resize {
        window.set_cursor_style(CursorStyle::ResizeLeftRight, area);
    }
    if resizing {
        window.set_window_cursor_style(CursorStyle::ResizeLeftRight);
    }
    window.on_mouse_event({
        let entity = entity.clone();
        move |event: &MouseMoveEvent, phase, window, cx| {
            if phase == DispatchPhase::Bubble {
                let hovered = hitbox.is_hovered(window);
                entity.update(cx, |grid, cx| grid.mouse_move(event, hovered, cx));
            }
        }
    });
    window.on_mouse_event({
        let entity = entity.clone();
        move |event: &MouseUpEvent, phase, _, cx| {
            if phase == DispatchPhase::Bubble && event.button == MouseButton::Left {
                entity.update(cx, |grid, cx| grid.mouse_up(event, cx));
            }
        }
    });
}

mod menu;
mod picker;
mod table;

#[cfg(any(test, feature = "snapshot"))]
impl Grid {
    pub(crate) fn rows_shown(&self) -> usize {
        self.order.len()
    }

    pub(crate) fn cell_point(&self, row: usize, col: usize) -> Point<Pixels> {
        let middle = (self.col_left(col) + self.col_left(col + 1)) / 2.;
        point(middle, self.row_top(row) + self.metrics.row_height / 2.)
    }

    pub(crate) fn gutter_point(&self, row: usize) -> Point<Pixels> {
        point(
            self.scroll.grid().left() + self.metrics.gutter_width / 2.,
            self.row_top(row) + self.metrics.row_height / 2.,
        )
    }

    // On the column's name, clear of its sort button and resize edge.
    pub(crate) fn header_point(&self, col: usize) -> Point<Pixels> {
        let m = &self.metrics;
        point(self.col_left(col) + m.cell_pad_x + px(2.), self.scroll.grid().top() + m.header_height / 2.)
    }
}

// For README screenshots. row and col are display positions, and the scroll stops at the edges.
#[cfg(feature = "snapshot")]
impl Grid {
    pub(crate) fn scroll_to_cell(&mut self, row: usize, col: usize, cx: &mut Context<Self>) {
        let x = self.col_x.get(col).copied().unwrap_or_default();
        self.scroll.scroll_to(x, f64::from(self.metrics.row_height) * row as f64);
        cx.notify();
    }
}

#[cfg(test)]
impl Grid {
    pub(crate) fn text_at(&self, row: usize, col: usize) -> Option<String> {
        let global = self.order.global_at(row)?;
        self.shown(global, *self.columns.get(col)?).display().map(str::to_string)
    }

    pub(crate) fn visible_names(&self) -> Vec<String> {
        self.columns.iter().map(|&c| self.set.columns[c].name.clone()).collect()
    }

    pub(crate) fn sorted_by(&self) -> Option<(String, bool)> {
        self.sort.column.map(|c| (self.set.columns[c].name.clone(), self.sort.desc))
    }

    pub(crate) fn is_editing(&self) -> bool {
        self.editing.is_some()
    }

    pub(crate) fn takes_edits(&self) -> bool {
        self.editable()
    }

    pub(crate) fn key_icons(&self) -> Vec<Option<Lucide>> {
        (0..self.set.columns.len()).map(|column| self.key_icon(column)).collect()
    }

    pub(crate) fn is_invalid(&self, row: usize, column: usize) -> bool {
        self.overlay.as_ref().is_some_and(|overlay| overlay.invalid.contains(&(row, column)))
    }

    pub(crate) fn marks(&self, row: usize, column: usize) -> Vec<Lucide> {
        self.overlay.as_ref().and_then(|overlay| overlay.marks.get(&(row, column)).cloned()).unwrap_or_default()
    }

    // What the open list of an enum's values holds, NULL as None, and the one Enter takes.
    pub(crate) fn picker(&self) -> Option<(Vec<Option<String>>, usize)> {
        self.editing.as_ref()?.picker.as_ref().map(picker::Picker::listed)
    }

    pub(crate) fn chevron_point(&self, col: usize) -> Point<Pixels> {
        let m = &self.metrics;
        let middle = self.col_left(col + 1) - m.cell_pad_x - m.chevron / 2.;
        point(middle, self.scroll.grid().top() + m.header_height / 2.)
    }

    pub(crate) fn check_point(&self, row: usize, col: usize) -> Point<Pixels> {
        self.check_box(row, col).center()
    }

    pub(crate) fn jump_point(&self, row: usize, col: usize) -> Point<Pixels> {
        self.jump_box(row, col).center()
    }

    // Only a non-NULL foreign-key cell has a jump button.
    pub(crate) fn jumps_at(&self, row: usize, col: usize) -> bool {
        matches!(self.hit(self.jump_point(row, col)), Some(Target::Jump { .. }))
    }

    pub(crate) fn focused_display(&self) -> Option<(usize, usize)> {
        let row = self.order.display_of(self.selection.focus_row?)?;
        Some((row, usize::try_from(self.selection.focus_col).ok()?))
    }
}

#[cfg(test)]
mod tests;
