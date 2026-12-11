mod svg;

use std::collections::HashSet;
use std::ops::Range;
use std::rc::Rc;
use std::time::Duration;

use barsql_core::{ConnectionConfig, SqlDialect, TableInfo};
use barsql_sql::algebra::Operator;
use barsql_sql::{AlgebraError, AlgebraNode, Column, Item, TableRef, algebra, columns, display_type};
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::base::{Align, Placement, Positioner};
use gpui_kit::component::button::ButtonVariants;
use gpui_kit::component::scroll::ScrollbarAxis;
use gpui_kit::component::{ActiveTheme, Icon, StyledExt, Theme, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::assets::icon_svg;
use crate::er_diagram::layout::{BODY_PAD, BOX_GAP as GAP_X, HEADER_H, LINK_GAP as GAP_Y, MARGIN};
use crate::er_diagram::link::{self, Link, Mark};
use crate::er_diagram::search::Search;
use crate::er_diagram::zoom::{self, Viewport};
use crate::er_diagram::{CULL_SPARE, FADED, TextWidths, alias_label, save_svg};
use crate::form;
use crate::fuzzy::substring_rank;
use crate::i18n::{I18n, compact, t, t_count, t_with};
use crate::schema;
use crate::scrollbars::HoverScrollbar as _;
use crate::tokens::{ICON_XS, RADIUS, STRIP, TEXT_2XS, TEXT_SM, TEXT_XS, TINT};
use crate::{theme, toast};

// Sizes are rems of the 13px root, like the ER diagram's.
const NODE_W: f32 = 18.462;
// What a body has room for across: the node less its padding.
const INNER_W: f32 = NODE_W - 1.231;
const PILL_H: f32 = 1.462;
const PILL_GAP: f32 = 0.308;
const MAX_PILL_ROWS: usize = 4;
const LINE_H: f32 = 1.385;
const LINE_GAP: f32 = 0.231;
// Room for the AND that leads a condition.
const AND_W: f32 = 2.;
// About how many characters of code fit across a body.
const CHARS_PER_LINE: usize = 32;
// What the preview lists, with the rest counted.
const PREVIEW_COLUMNS: usize = 12;
const PREVIEW_W: f32 = 20.;
const PREVIEW_PAD: f32 = 0.769;
const PREVIEW_ROW_H: f32 = 1.692;
// As long as a tooltip waits.
const PREVIEW_DELAY: Duration = Duration::from_millis(500);

// A pick, for the query tab to mark.
pub enum AlgebraEvent {
    // The operator's range in the drawn statement; None clears the mark.
    Reveal { range: Option<Range<usize>>, color: Hsla },
}

// What a node shows under its header.
enum Body {
    None,
    // The items of a projection, grouping or sort, a row of pills at a time.
    Pills(Vec<Vec<String>>),
    // An expression as code, wrapping to a second line at most.
    Lines(Vec<String>),
    // The conditions of a selection, one a row, each one on a single line.
    Conditions(Vec<String>),
}

struct Flat {
    // Without its children, which the layout's root keeps.
    node: AlgebraNode,
    body: Body,
    // Its parent, and which child of it this is.
    up: Option<(usize, usize)>,
}

fn shallow(node: &AlgebraNode) -> AlgebraNode {
    let AlgebraNode { op, symbol, detail, items, span, table, rows, alias, .. } = node;
    let (op, detail, items, span, table) = (op.clone(), detail.clone(), items.clone(), span.clone(), table.clone());
    AlgebraNode { op, symbol, detail, children: vec![], items, span, table, rows: *rows, alias: alias.clone() }
}

fn body_of(node: &AlgebraNode) -> Body {
    let lines = |text: &str| if text.is_empty() { Body::None } else { Body::Lines(vec![text.to_string()]) };
    match &node.op {
        Operator::Table => Body::None,
        Operator::Project | Operator::Group | Operator::Sort if !node.items.is_empty() => {
            Body::Pills(pill_rows(&node.items))
        }
        Operator::Rename if !node.items.is_empty() => {
            let columns = node.items.iter().map(|item| item.label.as_str()).collect::<Vec<_>>().join(", ");
            Body::Pills(vec![vec![format!("{}({columns})", node.detail)]])
        }
        Operator::Rename | Operator::Limit if !node.detail.is_empty() => Body::Pills(vec![vec![node.detail.clone()]]),
        Operator::Select if node.items.len() > 1 => {
            Body::Conditions(node.items.iter().map(|item| item.expr.clone()).collect())
        }
        Operator::Join { condition, .. } => lines(condition),
        _ => lines(&node.detail),
    }
}

fn line_count(text: &str) -> usize {
    text.chars().count().div_ceil(CHARS_PER_LINE).clamp(1, 2)
}

// Where each operator goes: leaves side by side along the bottom, every parent above and between its children.
struct Layout {
    root: Rc<AlgebraNode>,
    // In the order of a walk from the root. The first is the root.
    flat: Vec<Flat>,
    // Left, top and height.
    boxes: Vec<(f32, f32, f32)>,
    // Parent and child.
    edges: Vec<(usize, usize)>,
    width: f32,
    height: f32,
}

impl Layout {
    fn subtree(&self, ix: usize) -> &AlgebraNode {
        let mut path = vec![];
        let mut at = ix;
        while let Some((parent, child)) = self.flat[at].up {
            path.push(child);
            at = parent;
        }
        path.iter().rev().fold(&self.root, |node, &child| &node.children[child])
    }
}

// A guess at a pill's width, for filling rows before anything is drawn.
fn pill_width(label: &str) -> f32 {
    (label.chars().count() as f32 * 0.58 + 1.4).min(INNER_W)
}

fn row_width(row: &[String]) -> f32 {
    row.iter().map(|label| pill_width(label)).sum::<f32>() + PILL_GAP * row.len().saturating_sub(1) as f32
}

// The items in rows that fit the node. Past the last row, a "+N" stands for the rest.
fn pill_rows(items: &[Item]) -> Vec<Vec<String>> {
    let mut rows: Vec<Vec<String>> = vec![];
    for item in items {
        let fits = rows.last().is_some_and(|row| row_width(row) + PILL_GAP + pill_width(&item.label) <= INNER_W);
        match (fits, rows.len() == MAX_PILL_ROWS) {
            (true, _) => rows.last_mut().expect("a row fits it").push(item.label.clone()),
            (false, true) => break,
            (false, false) => rows.push(vec![item.label.clone()]),
        }
    }
    let shown = |rows: &[Vec<String>]| rows.iter().map(Vec::len).sum::<usize>();
    if shown(&rows) < items.len() {
        // Room for the count in the last row, wide enough for the biggest there could be.
        let room = pill_width(&format!("+{}", items.len()));
        while let Some(row) = rows.last_mut() {
            if row.is_empty() || row_width(row) + PILL_GAP + room <= INNER_W {
                break;
            }
            row.pop();
        }
        let more = format!("+{}", items.len() - shown(&rows));
        if let Some(row) = rows.last_mut() {
            row.push(more);
        }
    }
    rows
}

// The "+N" pill that ends a cut list.
fn is_count(label: &str) -> bool {
    label.strip_prefix('+').is_some_and(|n| n.chars().all(|c| c.is_ascii_digit()))
}

fn height_of(body: &Body) -> f32 {
    let rows = |count: usize, each: f32, gap: f32| {
        HEADER_H + count as f32 * each + count.saturating_sub(1) as f32 * gap + 2. * BODY_PAD
    };
    match body {
        Body::None => HEADER_H,
        Body::Pills(pills) => rows(pills.len(), PILL_H, PILL_GAP),
        Body::Conditions(list) => rows(list.len(), LINE_H, LINE_GAP),
        Body::Lines(lines) => {
            let count: usize = lines.iter().map(|text| line_count(text)).sum();
            rows(count, LINE_H, LINE_GAP)
        }
    }
}

fn arrange(root: AlgebraNode) -> Layout {
    fn place(
        node: &AlgebraNode,
        up: Option<(usize, usize)>,
        next: &mut f32,
        out: &mut Layout,
        depths: &mut Vec<usize>,
    ) -> usize {
        let ix = out.flat.len();
        let body = body_of(node);
        let height = height_of(&body);
        let depth = up.map_or(0, |(parent, _)| depths[parent] + 1);
        out.flat.push(Flat { node: shallow(node), body, up });
        out.boxes.push((0., 0., height));
        depths.push(depth);
        let children: Vec<usize> =
            node.children.iter().enumerate().map(|(n, child)| place(child, Some((ix, n)), next, out, depths)).collect();
        let x = match (children.first(), children.last()) {
            (Some(&first), Some(&last)) => (out.boxes[first].0 + out.boxes[last].0) / 2.,
            _ => {
                *next += NODE_W + GAP_X;
                *next - NODE_W - GAP_X
            }
        };
        out.boxes[ix].0 = x;
        out.edges.extend(children.into_iter().map(|child| (ix, child)));
        ix
    }
    let root = Rc::new(root);
    let mut out = Layout { root: root.clone(), flat: vec![], boxes: vec![], edges: vec![], width: 0., height: 0. };
    let mut depths = vec![];
    place(&root, None, &mut 0., &mut out, &mut depths);
    // A row of the graph is as tall as its tallest box.
    let mut tall = vec![0f32; depths.iter().max().map_or(0, |d| d + 1)];
    for (ix, &depth) in depths.iter().enumerate() {
        tall[depth] = tall[depth].max(out.boxes[ix].2);
    }
    let mut tops = vec![];
    let mut y = MARGIN;
    for height in &tall {
        tops.push(y);
        y += height + GAP_Y;
    }
    for (ix, &depth) in depths.iter().enumerate() {
        out.boxes[ix].0 += MARGIN;
        out.boxes[ix].1 = tops[depth];
    }
    out.width = out.boxes.iter().fold(0f32, |w, (x, ..)| w.max(*x)) + NODE_W + MARGIN;
    out.height = out.boxes.iter().fold(0f32, |h, (_, y, height)| h.max(y + height)) + MARGIN;
    out
}

// The body under the header, centred.
fn body_element(body: &Body, ix: usize, theme: &Theme) -> Option<AnyElement> {
    let code = |text: String, lines: usize| {
        div().min_w_0().font_family(theme.mono_font_family.clone()).text_size(TEXT_XS).line_clamp(lines).child(text)
    };
    let column =
        |gap: f32| v_flex().flex_1().min_h_0().justify_center().gap(rems(gap)).px(rems(0.615)).py(rems(BODY_PAD));
    let element = match body {
        Body::None => return None,
        Body::Pills(rows) => column(PILL_GAP).children(rows.iter().enumerate().map(|(r, row)| {
            h_flex().flex_none().gap(rems(PILL_GAP)).children(row.iter().enumerate().map(|(c, label)| {
                let more = is_count(label);
                div()
                    .debug_selector(move || format!("ra-pill-{ix}-{r}-{c}"))
                    .flex_none()
                    .h(rems(PILL_H))
                    .px(rems(0.538))
                    .flex()
                    .items_center()
                    .max_w(rems(INNER_W))
                    .rounded(rems(PILL_H / 2.))
                    .border_1()
                    .border_color(theme.border)
                    .bg(if more { theme.background } else { theme.secondary })
                    .text_size(TEXT_XS)
                    .when(more, |el| el.text_color(theme.muted_foreground))
                    .truncate()
                    .child(label.clone())
            }))
        })),
        // Never shrunk, or line_clamp cuts descenders like `_`.
        Body::Lines(lines) => column(LINE_GAP).children(lines.iter().enumerate().map(|(n, text)| {
            code(text.clone(), line_count(text)).flex_none().debug_selector(move || format!("ra-code-{ix}-{n}"))
        })),
        Body::Conditions(list) => column(LINE_GAP).children(list.iter().enumerate().map(|(row, text)| {
            h_flex()
                .flex_none()
                .gap(rems(0.385))
                .child(
                    div()
                        .flex_none()
                        .w(rems(AND_W))
                        .font_family(theme.mono_font_family.clone())
                        .text_size(TEXT_2XS)
                        .text_color(theme.muted_foreground)
                        .child(if row > 0 { "AND" } else { "" }),
                )
                .child(code(text.clone(), 1).flex_1().debug_selector(move || format!("ra-code-{ix}-{row}")))
        })),
    };
    Some(element.into_any_element())
}

impl Layout {
    // From an operator's top up to the bottom of the one that reads it, with an arrowhead there.
    fn edge_path(&self, parent: usize, child: usize) -> Link {
        let (from, to) = (self.boxes[child], self.boxes[parent]);
        let (x1, y1, x2, y2) = (from.0 + NODE_W / 2., from.1, to.0 + NODE_W / 2., to.1 + to.2);
        let ends = (((x1, y1), (0., -1.)), ((x2, y2), (0., 1.)));
        Link::new(ends.0, ends.1, (Mark::None, Mark::Arrow), link::reach)
    }
}

// Each edge's ends, line and the room it takes.
type Links = Rc<Vec<((usize, usize), Link, zoom::Rect)>>;

fn links(layout: &Layout) -> Links {
    let link = |&(parent, child): &(usize, usize)| {
        let link = layout.edge_path(parent, child);
        ((parent, child), link, link.rect())
    };
    Rc::new(layout.edges.iter().map(link).collect())
}

// `lit` draws just the lines at that operator, lit. Lines out of sight aren't built.
fn paint_edges(links: &Links, lit: Option<usize>, color: Hsla, bounds: Bounds<Pixels>, window: &mut Window) {
    let shown = zoom::Rect::shown(bounds, window);
    for &((parent, child), ref link, room) in links.iter() {
        if lit.is_none_or(|ix| ix == parent || ix == child) && shown.meets(&room) {
            link::paint(link, color, lit.is_some(), bounds, window);
        }
    }
}

// A table as written, less the alias after it.
fn leaf_name(node: &AlgebraNode) -> &str {
    let name = node.alias.as_deref().and_then(|alias| node.detail.strip_suffix(alias));
    name.map_or(node.detail.as_str(), str::trim_end)
}

// What a node's header says: an operator's name in the locale, or the table.
fn title(node: &AlgebraNode, cx: &App) -> String {
    match node.symbol.is_empty() {
        true => leaf_name(node).to_string(),
        false => t(cx, &format!("algebra.ops.{}", op(node.symbol))).to_string(),
    }
}

// Nodes whose title, condition or items hold `query`: whole matches first, then leading, then anywhere.
fn find(flat: &[Flat], titles: &[String], query: &str) -> Vec<usize> {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return Vec::new();
    }
    let mut hits: Vec<(u8, usize)> = flat
        .iter()
        .zip(titles)
        .enumerate()
        .filter_map(|(ix, (flat, title))| {
            let node = &flat.node;
            let items = node.items.iter().flat_map(|item| [item.label.as_str(), item.expr.as_str()]);
            let rank = [title.as_str(), node.detail.as_str()]
                .into_iter()
                .chain(items)
                .filter_map(|text| substring_rank(text, &query))
                .min()?;
            Some((rank, ix))
        })
        .collect();
    hits.sort();
    hits.into_iter().map(|(_, ix)| ix).collect()
}

// The search box's placeholder, with the operator and table counts.
fn search_hint(layout: &Layout, cx: &App) -> SharedString {
    let operators = layout.flat.iter().filter(|flat| !flat.node.symbol.is_empty()).count();
    let tables = layout.flat.iter().filter(|flat| flat.node.table.is_some()).count();
    let operators = t_count(cx, "algebra.operators", operators as i64, &[]);
    let tables = t_count(cx, "erDiagram.tables", tables as i64, &[]);
    format!("{} ({operators} · {tables})", t(cx, "algebra.search")).into()
}

// The name an operator goes by in the locale.
fn op(symbol: &str) -> &'static str {
    match symbol {
        "σ" => "select",
        "π" => "project",
        "⋈" => "join",
        "×" => "cross",
        "γ" => "group",
        "τ" => "sort",
        "limit" => "limit",
        "δ" => "distinct",
        "∪" => "union",
        "∩" => "intersect",
        "−" => "except",
        "ρ" => "rename",
        _ => "table",
    }
}

// A symbol takes its colour from the theme, and nothing else is coloured until it's picked. `base` is the theme's
// warning, primary, success and muted colours.
fn tone(symbol: &str, base: [Hsla; 4]) -> Hsla {
    match op(symbol) {
        "select" => base[0],
        "project" => base[1],
        "join" | "cross" => base[2],
        _ => base[3],
    }
}

fn palette(cx: &App) -> [Hsla; 4] {
    let theme = cx.theme();
    [theme.warning, theme.primary, theme.success, theme.muted_foreground]
}

// The schema a table is qualified with, unless T-SQL's db..t leaves it out.
fn qualifier(table: &TableRef) -> Option<&str> {
    let parts = &table.parts;
    parts.len().checked_sub(2).map(|ix| parts[ix].as_str()).filter(|schema| !schema.is_empty())
}

// The schema and name, as loaded, of the table `table` stands for.
fn find_table(cx: &App, connection: &ConnectionConfig, table: &TableRef) -> Option<(String, String)> {
    let (name, schema) = (table.parts.last()?, qualifier(table));
    let loaded = schema::get(cx, &connection.id)?.loaded_tables();
    pick_table(loaded, schema, name, &connection.default_browse_schema())
}

// In its own schema, else the default one first, as the query builder finds it.
fn pick_table(
    mut loaded: Vec<(&str, &[TableInfo])>,
    schema: Option<&str>,
    name: &str,
    default: &str,
) -> Option<(String, String)> {
    loaded.sort_by_key(|(listed, _)| !listed.eq_ignore_ascii_case(default));
    loaded.into_iter().find_map(|(listed, tables)| {
        if schema.is_some_and(|wanted| !wanted.eq_ignore_ascii_case(listed)) {
            return None;
        }
        let found = tables.iter().find(|t| t.name.eq_ignore_ascii_case(name))?;
        Some((listed.to_string(), found.name.clone()))
    })
}

fn table_columns(cx: &App, connection: &ConnectionConfig, table: &TableRef) -> Option<Vec<(String, String)>> {
    let (schema, table) = find_table(cx, connection, table)?;
    let columns = schema::get(cx, &connection.id)?.columns(&schema, &table)?;
    Some(columns.iter().map(|c| (c.name.clone(), c.data_type.clone())).collect())
}

// The columns that come out of an operator, with their types.
#[derive(IntoElement)]
struct Preview {
    symbol: &'static str,
    title: SharedString,
    alias: Option<String>,
    detail: String,
    tone: Hsla,
    dialect: Option<SqlDialect>,
    columns: Vec<Column>,
    qualified: bool,
    more: Option<SharedString>,
    empty: SharedString,
}

impl Preview {
    fn new(node: &AlgebraNode, connection: &ConnectionConfig, tone: Hsla, title: SharedString, cx: &App) -> Self {
        let lookup = |table: &TableRef| table_columns(cx, connection, table);
        let columns = columns(node, &lookup);
        let tables: HashSet<String> =
            columns.iter().filter(|c| !c.table.is_empty()).map(|c| c.table.to_lowercase()).collect();
        let hidden = columns.len().saturating_sub(PREVIEW_COLUMNS);
        // What a projection, grouping or sort lists is already in the node.
        let says_more = !node.symbol.is_empty() && !matches!(node.symbol, "π" | "γ" | "τ");
        Self {
            symbol: node.symbol,
            title,
            alias: node.alias.clone(),
            detail: if says_more { node.detail.clone() } else { String::new() },
            tone,
            dialect: connection.driver.dialect(),
            qualified: tables.len() > 1,
            columns,
            more: (hidden > 0).then(|| t_count(cx, "algebra.moreColumns", hidden as i64, &[])),
            empty: t(cx, "algebra.noColumns"),
        }
    }
}

impl RenderOnce for Preview {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let rows = self.columns.iter().take(PREVIEW_COLUMNS).enumerate().map(|(ix, column)| {
            let table = (self.qualified && !column.table.is_empty()).then(|| format!("{}.", column.table));
            h_flex()
                .debug_selector(move || format!("ra-preview-row-{ix}"))
                .h(rems(PREVIEW_ROW_H))
                .px(rems(0.615))
                .gap(rems(0.462))
                .when(ix > 0, |el| el.border_t_1().border_color(theme.border.opacity(0.5)))
                .child(
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .children(table.map(|table| {
                            div()
                                .flex_none()
                                .max_w(rems(6.154))
                                .truncate()
                                .text_color(theme.muted_foreground)
                                .child(table)
                        }))
                        .child(div().min_w_0().truncate().child(column.name.clone())),
                )
                .child(
                    div()
                        .flex_none()
                        .max_w(rems(7.692))
                        .truncate()
                        .text_size(TEXT_XS)
                        .text_color(theme.muted_foreground)
                        .child(display_type(self.dialect, &column.data_type)),
                )
        });
        let list = match self.columns.is_empty() {
            true => div().text_size(TEXT_XS).text_color(theme.muted_foreground).child(self.empty).into_any_element(),
            false => v_flex()
                .overflow_hidden()
                .rounded(RADIUS)
                .border_1()
                .border_color(theme.border)
                .children(rows)
                .into_any_element(),
        };
        v_flex()
            .debug_selector(|| "ra-preview".into())
            .w(rems(PREVIEW_W + 2. * PREVIEW_PAD))
            .gap(rems(0.615))
            .p(rems(PREVIEW_PAD))
            .bg(theme.popover)
            .border_1()
            .border_color(theme.border)
            .rounded(RADIUS)
            .shadow_md()
            .text_size(TEXT_SM)
            .child(
                h_flex()
                    .gap(rems(0.462))
                    .child(match self.symbol.is_empty() {
                        true => div().child(Icon::new(Lucide::Table2).size(ICON_XS).text_color(theme.muted_foreground)),
                        false => div().font_semibold().text_color(self.tone).child(self.symbol),
                    })
                    .child(div().min_w_0().truncate().font_semibold().child(self.title))
                    .children(self.alias.map(|alias| alias_label(alias, cx))),
            )
            .when(!self.detail.is_empty(), |el| {
                el.child(
                    div()
                        .w_full()
                        .line_clamp(3)
                        .font_family(theme.mono_font_family.clone())
                        .text_size(TEXT_XS)
                        .text_color(theme.muted_foreground)
                        .child(self.detail),
                )
            })
            .child(list)
            .children(self.more.map(|more| div().text_size(TEXT_XS).text_color(theme.muted_foreground).child(more)))
    }
}

// A statement as relational algebra, in its query tab's results.
pub struct AlgebraGraph {
    connection: ConnectionConfig,
    focus: FocusHandle,
    layout: Rc<Layout>,
    links: Links,
    selected: Option<usize>,
    viewport: Viewport,
    search: Search,
    // Each table node's loaded schema and name.
    tables: Vec<Option<(String, String)>>,
    // Table nodes with size estimates, to redraw as more arrive.
    sized: usize,
    // The operator the pointer is on, while its preview waits to show.
    hover: Option<(usize, Task<()>)>,
    preview: Option<usize>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<AlgebraEvent> for AlgebraGraph {}

impl AlgebraGraph {
    pub(crate) fn new(
        connection: ConnectionConfig,
        root: AlgebraNode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let layout = arrange(root);
        let hint = search_hint(&layout, cx);
        let (search, searching) = Search::new(
            hint,
            |this: &mut Self| &mut this.search,
            |this: &Self, query: &str, cx: &App| Some(this.rank(query, cx)),
            Self::show,
            window,
            cx,
        );
        let subscriptions = vec![
            searching,
            cx.observe_global_in::<I18n>(window, |this, window, cx| {
                this.search.set_placeholder(search_hint(&this.layout, cx), window, cx);
                // Operators are found by their names in the language.
                let matches = this.rank(this.search.query(), cx);
                this.search.rematch(matches);
                cx.notify();
            }),
            cx.observe_global::<schema::Schemas>(|this, cx| {
                let sized = this.resolve(cx);
                if sized != this.sized || this.preview.is_some() {
                    this.sized = sized;
                    cx.notify();
                }
            }),
        ];
        schema::ensure_loaded(&connection.id, connection.driver.clone(), cx);
        let tables = vec![None; layout.flat.len()];
        let mut graph = Self {
            connection,
            focus: cx.focus_handle(),
            viewport: Viewport::new(layout.width, layout.height),
            links: links(&layout),
            layout: Rc::new(layout),
            selected: None,
            search,
            tables,
            sized: 0,
            hover: None,
            preview: None,
            _subscriptions: subscriptions,
        };
        graph.sized = graph.resolve(cx);
        graph
    }

    // Finds table nodes and loads their columns and estimates; returns how many are sized.
    fn resolve(&mut self, cx: &mut Context<Self>) -> usize {
        let (id, layout) = (self.connection.id.clone(), self.layout.clone());
        let mut sized = 0;
        let mut unknown = vec![];
        for (ix, flat) in layout.flat.iter().enumerate() {
            let Some(table) = &flat.node.table else { continue };
            let listed = |schema: &str| schema::get(cx, &id).is_some_and(|entry| entry.tables(schema).is_some());
            if self.tables[ix].as_ref().is_some_and(|(schema, _)| !listed(schema)) {
                self.tables[ix] = None;
            }
            if self.tables[ix].is_none() {
                self.tables[ix] = find_table(cx, &self.connection, table);
                match &self.tables[ix] {
                    // The schema cache keeps the load going.
                    Some((schema, name)) => drop(schema::columns(&id, schema, name, cx)),
                    None => unknown.extend(qualifier(table).map(str::to_string)),
                }
            }
            if let Some((schema, _)) = &self.tables[ix] {
                schema::load_sizes(&id, schema, cx);
                sized += usize::from(schema::get(cx, &id).is_some_and(|entry| entry.sizes_loaded(schema)));
            }
        }
        schema::load_named_schemas(&id, &unknown, cx);
        sized
    }

    // A table's estimated rows or a VALUES count, abbreviated.
    fn rows_estimate(&self, ix: usize, cx: &App) -> Option<String> {
        if let Some(rows) = self.layout.flat.get(ix)?.node.rows {
            return Some(compact(cx, rows as i64));
        }
        let (schema, name) = self.tables.get(ix)?.as_ref()?;
        let rows = schema::get(cx, &self.connection.id)?.size(schema, name)?.rows?;
        Some(compact(cx, rows))
    }

    fn titles(&self, cx: &App) -> Vec<String> {
        self.layout.flat.iter().map(|flat| title(&flat.node, cx)).collect()
    }

    fn rank(&self, query: &str, cx: &App) -> Vec<usize> {
        find(&self.layout.flat, &self.titles(cx), query)
    }

    fn show(&mut self, ix: usize, window: &Window, _: &mut Context<Self>) {
        if let Some(&(x, y, height)) = self.layout.boxes.get(ix) {
            self.viewport.centre_on((x + NODE_W / 2., y + height / 2.), window.rem_size());
        }
    }

    fn viewport(this: &mut Self) -> &mut Viewport {
        &mut this.viewport
    }

    // The operator, lit in its own colour here and in the query. Picking it again lets go.
    fn select(&mut self, ix: Option<usize>, cx: &mut Context<Self>) {
        self.selected = if self.selected == ix { None } else { ix };
        let base = palette(cx);
        let picked = self.selected.map(|ix| &self.layout.flat[ix].node);
        let range = picked.and_then(|node| node.span.clone());
        cx.emit(AlgebraEvent::Reveal { range, color: picked.map_or(base[3], |node| tone(node.symbol, base)) });
        cx.notify();
    }

    // Another database finds the tables again.
    pub(crate) fn set_connection(&mut self, connection: ConnectionConfig, cx: &mut Context<Self>) {
        if connection.id != self.connection.id {
            self.tables.fill(None);
        }
        self.connection = connection;
        self.sized = self.resolve(cx);
        cx.notify();
    }

    // The query dropped this graph's mark, as its caret moved on.
    pub(crate) fn let_go(&mut self, cx: &mut Context<Self>) {
        if self.selected.take().is_some() {
            cx.notify();
        }
    }

    #[cfg(test)]
    pub(crate) fn selected(&self) -> Option<usize> {
        self.selected
    }

    #[cfg(feature = "snapshot")]
    pub(crate) fn fitted(&self) -> bool {
        self.viewport.fitted()
    }

    // The first join, which its box registers as `("ra-node", ix)`.
    #[cfg(feature = "snapshot")]
    pub(crate) fn join_index(&self) -> Option<usize> {
        self.layout.flat.iter().position(|flat| flat.node.symbol == "⋈")
    }

    // The preview waits for the pointer to rest on an operator, and leaves with it.
    fn hover(&mut self, ix: usize, hovered: bool, cx: &mut Context<Self>) {
        if hovered {
            let wait = cx.spawn(async move |this, cx| {
                cx.background_executor().timer(PREVIEW_DELAY).await;
                let _ = this.update(cx, |this, cx| {
                    if this.hover.as_ref().is_some_and(|(at, _)| *at == ix) {
                        this.preview = Some(ix);
                        cx.notify();
                    }
                });
            });
            self.hover = Some((ix, wait));
            if self.preview.take().is_some() {
                cx.notify();
            }
            return;
        }
        if self.hover.as_ref().is_some_and(|(at, _)| *at == ix) {
            self.hover = None;
        }
        if self.preview == Some(ix) {
            self.preview = None;
            cx.notify();
        }
    }

    // Where node `ix` is in the window, as zoomed and scrolled.
    fn node_bounds(&self, ix: usize, rem: Pixels) -> Option<Bounds<Pixels>> {
        let &(x, y, height) = self.layout.boxes.get(ix)?;
        let scale = rem * self.viewport.zoom;
        Some(Bounds::new(self.viewport.in_window((x, y), rem), size(scale * NODE_W, scale * height)))
    }

    // Beside its operator and outside the zoom, so it never covers the node it lists.
    fn preview_card(&self, window: &Window, cx: &App) -> Option<impl IntoElement + use<>> {
        let ix = self.preview?;
        let bounds = self.node_bounds(ix, window.rem_size())?;
        // A tab left with the pointer on a node never hears it leave.
        if !bounds.contains(&window.mouse_position()) {
            return None;
        }
        let node = &self.layout.flat[ix].node;
        let tone = tone(node.symbol, palette(cx));
        let preview = Preview::new(self.layout.subtree(ix), &self.connection, tone, title(node, cx).into(), cx);
        let gap = window.rem_size() * 0.615;
        let place = Positioner::side(bounds).placement(Placement::Right).align(Align::Start).offset(gap);
        Some(deferred(place.margin(gap).child(preview)).with_priority(1))
    }

    // The ER diagram's toolbar, less its keys-only toggle and its note on a cut diagram.
    fn toolbar(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let modifier = if cfg!(target_os = "macos") { "⌘" } else { "Ctrl" };
        let search = self.search.field("algebra.noMatches", "ra-matches", window, cx);
        h_flex()
            .flex_none()
            .h(STRIP)
            .gap(rems(0.615))
            .px(rems(0.769))
            .bg(theme.sidebar)
            .border_b_1()
            .border_color(theme.border)
            .child(div().flex_grow_1().flex_basis(rems(15.385)).min_w_0().child(search))
            .child(zoom::buttons("ra", &self.viewport, true, Self::viewport, cx))
            .child(
                form::filter_button("ra-fit", Icon::new(Lucide::Scan)).tooltip(t(cx, "erDiagram.fitTooltip")).on_click(
                    cx.listener(|this, _, window, cx| {
                        this.viewport.fit(window.rem_size());
                        cx.notify();
                    }),
                ),
            )
            .child(
                form::filter_button("ra-export", Icon::new(Lucide::Download))
                    .tooltip(t(cx, "erDiagram.exportSvg"))
                    .on_click(cx.listener(|this, _, _, cx| this.export(cx))),
            )
            .child(form::filter_button("ra-help", Icon::new(Lucide::CircleQuestionMark)).ghost().tooltip(t_with(
                cx,
                "algebra.hint",
                &[("modifier", modifier)],
            )))
    }

    // As drawn, in the theme's colours.
    fn svg(&self, cx: &App) -> String {
        let theme = cx.theme();
        let base = palette(cx);
        let titles = self.titles(cx);
        let tones = self.layout.flat.iter().map(|flat| tone(flat.node.symbol, base)).collect();
        let table_icon = icon_svg(Lucide::Table2);
        let family = font(theme.font_family.clone());
        let semibold = Font { weight: FontWeight::SEMIBOLD, ..family.clone() };
        let widths = TextWidths::new(&[family, semibold, font(theme.mono_font_family.clone())], cx);
        let measure = |text: &str, size: f32, heavy: bool| widths.of(usize::from(heavy), text, size);
        let measure_code = |text: &str, size: f32| widths.of(2, text, size);
        let look = svg::Look {
            background: theme::opaque(theme.background),
            header: theme.secondary,
            border: theme.border,
            text: theme.foreground,
            muted: theme.muted_foreground,
            edge: link::color(theme, 0.6),
            tones,
            table_icon: &table_icon,
            mono: &theme.mono_font_family,
            measure: &measure,
            measure_code: &measure_code,
        };
        let rows: Vec<Option<String>> = (0..self.layout.flat.len()).map(|ix| self.rows_estimate(ix, cx)).collect();
        svg::render(&self.layout, &titles, &rows, &look)
    }

    fn export(&self, cx: &mut Context<Self>) {
        let this = cx.entity().downgrade();
        save_svg(&t(cx, "algebra.title"), move |cx| Some(this.upgrade()?.read(cx).svg(cx)), cx);
    }

    // Like an ER table: a header with the operator, and under it what it works on: pills where it lists things, else
    // the condition or expression as code.
    fn node(&self, ix: usize, tone: Hsla, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let flat = &self.layout.flat[ix];
        let node = &flat.node;
        let (x, y, height) = self.layout.boxes[ix];
        let table = node.symbol.is_empty();
        let picked = self.selected == Some(ix);
        let title = title(node, cx);
        let rows = if table { self.rows_estimate(ix, cx) } else { None };
        // Hits are tinted, the one in view more; the rest fade.
        let hit = self.search.matches.contains(&ix);
        let border = match () {
            _ if picked => tone,
            _ if self.search.current() == Some(ix) => theme.primary,
            _ if hit => theme.primary.opacity(0.5),
            _ => theme.border,
        };
        let faded = !self.search.matches.is_empty() && !hit && !picked;
        // The kind of join sits in the header, and the body keeps the condition.
        let tag = node.op.join_tag();
        let has_body = !matches!(flat.body, Body::None);
        let header = h_flex()
            .debug_selector(move || format!("ra-header-{ix}"))
            // A table has no body, so its header takes all of the node inside the border.
            .map(|el| if has_body { el.h(rems(HEADER_H)).flex_none() } else { el.flex_1().min_h_0() })
            .px(rems(0.615))
            .gap(rems(0.462))
            .bg(if picked { tone.opacity(TINT) } else { theme.secondary })
            .when(has_body, |el| el.border_b_1().border_color(theme.border))
            .child(match table {
                true => div().child(Icon::new(Lucide::Table2).size(ICON_XS).text_color(theme.muted_foreground)),
                false => div().flex_none().min_w(ICON_XS).font_semibold().text_color(tone).child(node.symbol),
            })
            .child(
                div()
                    .debug_selector(move || format!("ra-title-{ix}"))
                    .min_w_0()
                    .truncate()
                    .font_semibold()
                    .child(title),
            )
            .children(
                node.alias.clone().map(|alias| alias_label(alias, cx).debug_selector(move || format!("ra-alias-{ix}"))),
            )
            .child(div().flex_1())
            .children(
                rows.map(|rows| div().flex_none().text_size(TEXT_XS).text_color(theme.muted_foreground).child(rows)),
            )
            .children(tag.map(|tag| {
                div()
                    .flex_none()
                    .px(rems(0.462))
                    .rounded(rems(PILL_H / 2.))
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.background)
                    .text_size(TEXT_2XS)
                    .text_color(theme.muted_foreground)
                    .child(tag)
            }));
        let body = body_element(&flat.body, ix, theme);
        v_flex()
            .id(("ra-node", ix))
            .debug_selector(move || format!("ra-node-{ix}"))
            .absolute()
            .left(rems(x))
            .top(rems(y))
            .w(rems(NODE_W))
            .h(rems(height))
            .overflow_hidden()
            .rounded(RADIUS)
            .border_1()
            .border_color(border)
            .bg(theme::opaque(theme.background))
            .when(faded, |el| el.opacity(FADED))
            .text_size(TEXT_SM)
            .cursor_pointer()
            .child(header)
            .children(body)
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| this.hover(ix, *hovered, cx)))
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                if !this.viewport.panned {
                    this.select(Some(ix), cx);
                }
            }))
            .test_support()
            .into_any_element()
    }
}

impl Render for AlgebraGraph {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        self.viewport.fit_once(window);
        let layout = self.layout.clone();
        let base = palette(cx);
        // A picked operator's lines light up in its colour, over the rest faded.
        let picked = self.selected.map(|ix| (ix, tone(layout.flat[ix].node.symbol, base)));
        let edge = link::color(&theme, if picked.is_some() { 0.15 } else { 0.6 });
        // Only nodes near the view are built, and the rested-on and picked ones so they hear the pointer leave.
        let built = self.viewport.visible(window.rem_size(), CULL_SPARE).unwrap_or(zoom::Rect::ALL);
        let kept = |ix: usize| self.selected == Some(ix) || self.hover.as_ref().is_some_and(|(at, _)| *at == ix);
        let nodes: Vec<AnyElement> = (0..layout.flat.len())
            .filter(|&ix| {
                let (x, y, height) = layout.boxes[ix];
                built.meets(&zoom::Rect { left: x, top: y, right: x + NODE_W, bottom: y + height }) || kept(ix)
            })
            .map(|ix| {
                let tone = tone(layout.flat[ix].node.symbol, base);
                self.node(ix, tone, &theme, cx)
            })
            .collect();
        let (all, lit) = (self.links.clone(), self.links.clone());
        let content = div()
            .relative()
            .flex_none()
            .w(rems(layout.width))
            .h(rems(layout.height))
            .child(zoom::culled(built))
            .child(
                canvas(|_, _, _| {}, move |bounds, _, window, _| paint_edges(&all, None, edge, bounds, window))
                    .absolute()
                    .inset_0(),
            )
            .children(nodes)
            .children(picked.map(|(ix, tone)| {
                canvas(|_, _, _| {}, move |bounds, _, window, _| paint_edges(&lit, Some(ix), tone, bounds, window))
                    .absolute()
                    .inset_0()
            }));
        let area = zoom::area("ra-graph", &self.viewport, Self::viewport, cx)
            .on_click(cx.listener(|this, _, _, cx| {
                if !this.viewport.panned && this.selected.is_some() {
                    this.select(None, cx);
                }
            }))
            .child(zoom::stage(zoom::zoomed(self.viewport.zoom, content)));
        let canvas = zoom::canvas(&self.viewport, Self::viewport, theme.border, area, cx);
        v_flex().size_full().track_focus(&self.focus).bg(theme.background).child(self.toolbar(window, cx)).child(
            canvas
                .flex_1()
                .min_h_0()
                .children(self.preview_card(window, cx))
                .hover_scrollbar(&self.viewport.scroll, ScrollbarAxis::Both),
        )
    }
}

// The query as a tree for this connection's dialect.
pub(crate) fn parse(sql: &str, connection: &ConnectionConfig) -> Result<AlgebraNode, AlgebraError> {
    algebra(sql, connection.driver.dialect().unwrap_or(SqlDialect::Postgres))
}

pub(crate) fn report(error: AlgebraError, sql: &str, cx: &mut App) {
    let message = match error {
        AlgebraError::NotQuery => t(cx, "algebra.notQuery"),
        AlgebraError::Syntax(at) => {
            let near = near(sql, at);
            match near.is_empty() {
                true => t(cx, "algebra.syntaxEnd"),
                false => t_with(cx, "algebra.syntax", &[("near", &near)]),
            }
        }
    };
    toast::error(message, cx);
}

// What a syntax error points at: up to 24 characters of its line, empty at the end.
pub(crate) fn near(sql: &str, at: usize) -> String {
    let line = sql.get(at..).and_then(|rest| rest.lines().next()).unwrap_or_default();
    line.trim_end().chars().take(24).collect()
}

#[cfg(test)]
mod tests {
    use barsql_core::{SqlDialect, TableInfo};
    use barsql_sql::{Item, Source, algebra};

    use gpui_kit::{Modifiers, TestAppContext, VisualTestContext, point, px, size};

    use super::{AlgebraGraph, Body, PREVIEW_DELAY, arrange, find, op, pick_table, pill_rows};
    use crate::schema;
    use crate::test_support::{Env, in_root, settle};

    fn item(label: &str) -> Item {
        Item { label: label.into(), expr: label.into(), source: Source::Expr }
    }

    fn open<'a>(sql: &'static str, cx: &'a mut TestAppContext) -> (Env, &'a mut VisualTestContext) {
        let env = Env::new(cx);
        let (root, connection) = (algebra(sql, SqlDialect::Sqlite).unwrap(), env.connection.clone());
        let (_, cx) = in_root(cx, |window, cx| AlgebraGraph::new(connection, root, window, cx));
        cx.simulate_resize(size(px(1200.), px(800.)));
        (env, cx)
    }

    fn draw(cx: &mut VisualTestContext) {
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
    }

    #[test]
    fn parents_sit_between_their_children() {
        let join = algebra("SELECT * FROM a JOIN b ON a.id = b.id", SqlDialect::Sqlite).unwrap();
        let layout = arrange(join);
        let find = |name: &str| layout.flat.iter().position(|f| f.node.detail == name).unwrap();
        let join_ix = layout.flat.iter().position(|f| f.node.symbol == "⋈").unwrap();
        let (a, b) = (layout.boxes[find("a")], layout.boxes[find("b")]);
        assert_eq!(layout.boxes[join_ix].0, (a.0 + b.0) / 2.);
        assert!(layout.boxes[join_ix].1 < a.1);
    }

    // A node's border is drawn inside its height, which mustn't push what it holds off centre.
    #[gpui_kit::test]
    fn pills_and_titles_sit_in_the_middle_of_their_rows(cx: &mut TestAppContext) {
        let sql = "SELECT t.id, t.name FROM things t JOIN things u ON u.id = t.id WHERE t.id > 1 AND u.name = 'x'";
        let (_env, cx) = open(sql, cx);
        let mut bounds = |selector: &'static str| {
            draw(cx);
            cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is not drawn"))
        };
        let (node, header, pill) = (bounds("ra-node-0"), bounds("ra-header-0"), bounds("ra-pill-0-0-0"));
        let (above, below) = (pill.top() - header.bottom(), node.bottom() - px(1.) - pill.bottom());
        assert!((above - below).abs() < px(0.5), "{above:?} above the pill, {below:?} below it");
        let (leaf, title) = (bounds("ra-node-3"), bounds("ra-title-3"));
        assert!((leaf.center().y - title.center().y).abs() < px(0.5), "{title:?} in {leaf:?}");
        let alias = bounds("ra-alias-3");
        assert!(alias.left() > title.right() && (alias.center().y - title.center().y).abs() < px(0.5), "{alias:?}");
        let (join_line, condition) = (bounds("ra-code-2-0"), bounds("ra-code-1-0"));
        assert_eq!(join_line.size.height, condition.size.height, "a join's line keeps its full height");
    }

    #[test]
    fn search_finds_tables_conditions_and_names_best_first() {
        let sql = "SELECT u.name FROM users u JOIN user_roles r ON r.user_id = u.id WHERE u.active";
        let layout = arrange(algebra(sql, SqlDialect::Postgres).unwrap());
        let titles: Vec<String> = layout
            .flat
            .iter()
            .map(|f| if f.node.symbol.is_empty() { f.node.detail.clone() } else { op(f.node.symbol).to_string() })
            .collect();
        let found = |query: &str| {
            find(&layout.flat, &titles, query).into_iter().map(|ix| titles[ix].as_str()).collect::<Vec<_>>()
        };
        assert_eq!(found("USERS U"), ["users u"]);
        assert_eq!(found("user"), ["users u", "user_roles r", "join"]);
        assert_eq!(found("active"), ["select"]);
        assert!(found("  ").is_empty());
    }

    #[test]
    fn a_bare_name_stands_for_the_default_schemas_table_first() {
        let info =
            |schema: &str, name: &str| TableInfo { schema: schema.into(), name: name.into(), kind: "table".into() };
        let (audit, public) = ([info("audit", "Users")], [info("public", "users")]);
        let loaded = || vec![("audit", &audit[..]), ("public", &public[..])];
        let found = pick_table(loaded(), None, "USERS", "public");
        assert_eq!(found, Some(("public".into(), "users".into())), "not the first loaded schema's");
        assert_eq!(pick_table(loaded(), Some("Audit"), "users", "public"), Some(("audit".into(), "Users".into())));
        assert_eq!(pick_table(loaded(), None, "users", "main"), Some(("audit".into(), "Users".into())));
    }

    #[test]
    fn a_join_header_takes_kinds_of_more_than_one_word() {
        let join = |sql: &str, dialect| {
            let layout = arrange(algebra(sql, dialect).unwrap());
            let flat = layout.flat.into_iter().find(|f| f.node.symbol == "⋈").unwrap();
            let body = match flat.body {
                Body::Lines(lines) => lines.concat(),
                _ => String::new(),
            };
            (flat.node.op.join_tag(), body)
        };
        let apply = join("SELECT * FROM a CROSS APPLY f(a.x)", SqlDialect::TSql);
        assert_eq!(apply, (Some("CROSS APPLY"), String::new()));
        let left = join("SELECT * FROM a LEFT JOIN b ON a.id = b.id", SqlDialect::Postgres);
        assert_eq!(left, (Some("LEFT"), "a.id = b.id".into()));
        assert_eq!(join("SELECT * FROM a JOIN b ON a = b", SqlDialect::Postgres), (None, "a = b".into()));
        let leftover = join("SELECT * FROM a JOIN b USING (leftover)", SqlDialect::Postgres);
        assert_eq!(leftover, (None, "USING (leftover)".into()));
    }

    #[test]
    fn pills_wrap_into_rows_and_count_what_does_not_fit() {
        assert_eq!(pill_rows(&[item("a"), item("b"), item("c")]), vec![vec!["a", "b", "c"]]);
        let many: Vec<Item> = (0..60).map(|n| item(&format!("column_{n}"))).collect();
        let rows = pill_rows(&many);
        assert_eq!(rows.len(), 4, "capped");
        let shown = rows.iter().map(Vec::len).sum::<usize>() - 1;
        assert_eq!(rows.last().and_then(|row| row.last()), Some(&format!("+{}", 60 - shown)));
        // A last row of one wide pill gives it up, so the count fits.
        let wide: Vec<Item> = (0..6).map(|n| item(&format!("{n}{}", "x".repeat(40)))).collect();
        let rows = pill_rows(&wide);
        assert!(rows.iter().all(|row| super::row_width(row) <= super::INNER_W), "{rows:?}");
        assert_eq!(rows.last(), Some(&vec!["+3".to_string()]));
    }

    #[test]
    fn a_preview_reads_its_operator_with_what_is_under_it() {
        let layout =
            arrange(algebra("SELECT a FROM (SELECT a FROM t) s JOIN u ON u.a = s.a", SqlDialect::Postgres).unwrap());
        for (ix, flat) in layout.flat.iter().enumerate() {
            let subtree = layout.subtree(ix);
            assert_eq!((subtree.symbol, &subtree.detail), (flat.node.symbol, &flat.node.detail));
            assert!(flat.node.children.is_empty());
        }
        assert_eq!(layout.subtree(0), &*layout.root);
    }

    // A wide graph zoomed in builds the nodes near the view, not the rest.
    #[gpui_kit::test]
    fn only_the_nodes_near_the_view_are_built(cx: &mut TestAppContext) {
        let tables: Vec<String> = (0..24).map(|i| format!("SELECT * FROM t{i}")).collect();
        let sql: &'static str = tables.join(" UNION ALL ").leak();
        let env = Env::new(cx);
        let (root, connection) = (algebra(sql, SqlDialect::Sqlite).unwrap(), env.connection);
        let (graph, cx) = in_root(cx, |window, cx| AlgebraGraph::new(connection, root, window, cx));
        cx.simulate_resize(size(px(1200.), px(800.)));
        draw(cx);
        cx.update(|window, cx| {
            graph.update(cx, |graph, cx| {
                graph.viewport.zoom_to(super::zoom::MAX, None, window.rem_size());
                graph.show(0, window, cx);
                cx.notify();
            })
        });
        draw(cx);
        assert!(cx.debug_bounds("ra-node-0").is_some(), "the root, in view, is built");
        let count = (0..200).filter(|ix| cx.debug_bounds(format!("ra-node-{ix}").leak()).is_some()).count();
        let total = arrange(algebra(sql, SqlDialect::Sqlite).unwrap()).flat.len();
        assert!(count > 0 && count * 3 < total, "{count} of {total} nodes built");
    }

    #[gpui_kit::test]
    fn a_rested_on_operator_lists_its_columns_beside_it(cx: &mut TestAppContext) {
        let (env, cx) = open("SELECT * FROM things WHERE id > 1", cx);
        let id = env.connection.id;
        settle(cx, |cx| cx.update(|_, cx| schema::get(cx, &id).and_then(|s| s.columns("main", "things")).is_some()));
        draw(cx);
        let node = cx.debug_bounds("ra-node-0").expect("the projection is drawn");
        cx.simulate_mouse_move(node.center(), None, Modifiers::default());
        draw(cx);
        assert!(cx.debug_bounds("ra-preview").is_none(), "it waits for the pointer to rest");
        cx.executor().advance_clock(PREVIEW_DELAY);
        draw(cx);
        draw(cx);
        let card = cx.debug_bounds("ra-preview").expect("the preview shows");
        assert!(card.left() > node.right(), "{card:?} beside {node:?}");
        assert!((card.top() - node.top()).abs() < px(1.), "{card:?} level with {node:?}");
        let rows = ["ra-preview-row-0", "ra-preview-row-1", "ra-preview-row-2"];
        let drawn = rows.into_iter().filter(|row| cx.debug_bounds(row).is_some()).count();
        assert_eq!(drawn, 2, "id and name, nothing made up");
        cx.simulate_mouse_move(point(px(4.), px(796.)), None, Modifiers::default());
        draw(cx);
        assert!(cx.debug_bounds("ra-preview").is_none(), "it leaves with the pointer");
        // Zoomed in until the graph scrolls, it still finds its node.
        cx.simulate_resize(size(px(1200.), px(300.)));
        draw(cx);
        let zoom_in = cx.debug_bounds("ra-zoom-in").expect("the zoom buttons are drawn");
        for _ in 0..5 {
            cx.simulate_click(zoom_in.center(), Modifiers::default());
            draw(cx);
        }
        let top = cx.debug_bounds("ra-node-0").expect("the projection is drawn");
        assert!(top.top() < zoom_in.bottom(), "{top:?} scrolled up under the toolbar");
        let node = cx.debug_bounds("ra-node-1").expect("the selection is drawn");
        cx.simulate_mouse_move(node.center(), None, Modifiers::default());
        cx.executor().advance_clock(PREVIEW_DELAY);
        draw(cx);
        draw(cx);
        let card = cx.debug_bounds("ra-preview").expect("the preview shows when zoomed");
        assert!(card.left() > node.right(), "{card:?} beside {node:?}");
        assert!((card.top() - node.top().max(px(8.))).abs() < px(1.), "{card:?} level with {node:?}");
    }
}
