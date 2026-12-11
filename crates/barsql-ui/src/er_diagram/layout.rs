// Where the diagram puts its tables, and the keys between them. Sizes are rems of the 13px root.
use std::collections::{HashMap, HashSet};

use barsql_core::ColumnInfo;

use super::link::{self, Link, Mark};
use super::zoom::Rect;
use crate::fuzzy::substring_rank;

pub const BOX_W: f32 = 16.923;
pub const HEADER_H: f32 = 2.154;
pub const ROW_H: f32 = 1.692;
// Above a box's first row and below its last.
pub const BODY_PAD: f32 = 0.385;
// Gaps that lines cross, and gaps with none across; the graph's lie the other way.
pub const LINK_GAP: f32 = 2.846;
pub const BOX_GAP: f32 = 2.308;
pub const MARGIN: f32 = 1.538;
// The layout aims for a diagram this much wider than tall, like the dialog it opens in.
const ASPECT: f32 = 1.6;
// Rounds of reordering, each one across the columns and back.
const SWEEPS: usize = 4;

pub struct ErTable {
    pub name: String,
    // Keys first: primary, then foreign, then the rest in their own order.
    pub columns: Vec<ColumnInfo>,
    // A view, drawn with its own icon and a dashed border.
    pub view: bool,
}

impl ErTable {
    pub fn new(name: String, mut columns: Vec<ColumnInfo>) -> Self {
        columns.sort_by_key(|c| match (c.is_primary, c.is_foreign) {
            (true, _) => 0,
            (false, true) => 1,
            _ => 2,
        });
        Self { name, columns, view: false }
    }

    // The columns its box lists: all of them, or only the keys.
    pub fn shown(&self, keys_only: bool) -> &[ColumnInfo] {
        match keys_only {
            true => &self.columns[..self.columns.iter().take_while(|c| c.is_primary || c.is_foreign).count()],
            false => &self.columns,
        }
    }

    pub fn height(&self, keys_only: bool) -> f32 {
        box_height(self.shown(keys_only).len())
    }

    fn row(&self, column: &str, keys_only: bool) -> Option<usize> {
        let lower = column.to_lowercase();
        self.shown(keys_only).iter().position(|c| c.name.to_lowercase() == lower)
    }
}

// A foreign key from its column's row to the referenced column's row. None is the box's header, for a row it
// doesn't show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edge {
    pub from: (usize, Option<usize>),
    pub to: (usize, Option<usize>),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Placed {
    pub x: f32,
    pub y: f32,
    pub h: f32,
}

impl Placed {
    pub fn center(&self) -> (f32, f32) {
        (self.x + BOX_W / 2., self.y + self.h / 2.)
    }

    pub fn rect(&self) -> Rect {
        Rect { left: self.x, top: self.y, right: self.x + BOX_W, bottom: self.y + self.h }
    }
}

pub struct Layout {
    pub boxes: Vec<Placed>,
    pub edges: Vec<Edge>,
    pub width: f32,
    pub height: f32,
}

// A point in rems from the diagram's corner.
pub type Spot = (f32, f32);

pub fn box_height(rows: usize) -> f32 {
    match rows {
        0 => HEADER_H,
        rows => HEADER_H + ROW_H * rows as f32 + 2. * BODY_PAD,
    }
}

// A line between rows of two boxes at the given corners, leaving the sides that face each other level at both ends.
// Boxes in one column loop out on the right.
pub fn route(from: (Spot, Option<usize>), to: (Spot, Option<usize>), marks: (Mark, Mark)) -> Link {
    let row_y = |(_, y): Spot, row: Option<usize>| match row {
        Some(row) => y + HEADER_H + BODY_PAD + ROW_H * (row as f32 + 0.5),
        None => y + HEADER_H / 2.,
    };
    let ((a, a_row), (b, b_row)) = (from, to);
    let (y1, y2) = (row_y(a, a_row), row_y(b, b_row));
    let (x1, x2, out) = if b.0 + BOX_W <= a.0 {
        (a.0, b.0 + BOX_W, (-1., 1.))
    } else if b.0 >= a.0 + BOX_W {
        (a.0 + BOX_W, b.0, (1., -1.))
    } else {
        (a.0 + BOX_W, b.0 + BOX_W, (1., 1.))
    };
    let looped = out.0 == out.1;
    Link::new(((x1, y1), (out.0, 0.)), ((x2, y2), (out.1, 0.)), marks, |apart| match looped {
        true => (apart / 2.).max(2.308),
        false => link::reach(apart).max(0.769),
    })
}

impl Layout {
    // From the referencing column's row, with a crow's foot, to the referenced one's, with a bar.
    pub fn path(&self, edge: &Edge) -> Link {
        let (from, to) = (self.boxes[edge.from.0], self.boxes[edge.to.0]);
        route(((from.x, from.y), edge.from.1), ((to.x, to.y), edge.to.1), (Mark::Many, Mark::One))
    }

    // The edges at a table, either way, and the tables at their other ends.
    pub fn related(&self, table: usize) -> (Vec<usize>, Vec<usize>) {
        let edges: Vec<usize> = (0..self.edges.len())
            .filter(|&ix| self.edges[ix].from.0 == table || self.edges[ix].to.0 == table)
            .collect();
        let mut tables: Vec<usize> = edges
            .iter()
            .map(|&ix| &self.edges[ix])
            .map(|edge| if edge.from.0 == table { edge.to.0 } else { edge.from.0 })
            .filter(|&other| other != table)
            .collect();
        tables.sort_unstable();
        tables.dedup();
        (edges, tables)
    }
}

// The diagram shows one schema, so a key into another one has no box to go to.
fn local_key(column: &ColumnInfo) -> bool {
    column.is_foreign && column.foreign_schema.is_empty()
}

// SQLite leaves the referenced column empty when the key references the primary key.
fn edges(tables: &[ErTable], keys_only: bool) -> Vec<Edge> {
    let by_name: HashMap<String, usize> =
        tables.iter().enumerate().map(|(ix, t)| (t.name.to_lowercase(), ix)).collect();
    let mut out = Vec::new();
    for (from, table) in tables.iter().enumerate() {
        for column in table.columns.iter().filter(|c| local_key(c) && !c.foreign_table.is_empty()) {
            let Some(&to) = by_name.get(&column.foreign_table.to_lowercase()) else { continue };
            let target = &tables[to];
            let to_row = match column.foreign_column.is_empty() {
                true => target.shown(keys_only).iter().position(|c| c.is_primary),
                false => target.row(&column.foreign_column, keys_only),
            };
            out.push(Edge { from: (from, table.row(&column.name, keys_only)), to: (to, to_row) });
        }
    }
    out
}

// Edges are per column; a key over several columns shares its name and counts once.
pub fn key_count(tables: &[ErTable]) -> usize {
    let names: HashSet<String> = tables.iter().map(|t| t.name.to_lowercase()).collect();
    let mut keys = HashSet::new();
    for (from, table) in tables.iter().enumerate() {
        for column in table.columns.iter().filter(|c| local_key(c) && names.contains(&c.foreign_table.to_lowercase())) {
            keys.insert((from, &column.foreign_key));
        }
    }
    keys.len()
}

// Referenced tables stand left of the ones that reference them, a column past their deepest reference; a table only
// referenced stands next to its nearest referrer. Each column is ordered by where its neighbours sit, which uncrosses
// most keys, and split evenly when it would be too tall for the diagram to keep its shape. Tables without keys
// either way come last, in a grid. The order never depends on how tall the boxes are, so showing only the keys
// doesn't reshuffle them.
pub fn arrange(tables: &[ErTable], keys_only: bool) -> Layout {
    arrange_with(tables, keys_only, SWEEPS)
}

fn arrange_with(tables: &[ErTable], keys_only: bool, sweeps: usize) -> Layout {
    let edges = edges(tables, keys_only);
    let n = tables.len();
    // Name order to start with, so the result doesn't depend on the order tables were loaded in.
    let mut by_name: Vec<usize> = (0..n).collect();
    by_name.sort_by_cached_key(|&ix| (tables[ix].name.to_lowercase(), ix));
    let mut rank = vec![0; n];
    for (place, &ix) in by_name.iter().enumerate() {
        rank[ix] = place;
    }
    let (mut refs, mut back): (Vec<Vec<usize>>, Vec<Vec<usize>>) = (vec![Vec::new(); n], vec![Vec::new(); n]);
    for edge in edges.iter().filter(|e| e.from.0 != e.to.0) {
        if !refs[edge.from.0].contains(&edge.to.0) {
            refs[edge.from.0].push(edge.to.0);
            back[edge.to.0].push(edge.from.0);
        }
    }
    for list in refs.iter_mut().chain(back.iter_mut()) {
        list.sort_by_key(|&ix| rank[ix]);
    }
    let linked: Vec<bool> = (0..n).map(|ix| !refs[ix].is_empty() || !back[ix].is_empty()).collect();
    let mut depth: Vec<Option<usize>> = vec![None; n];
    for ix in (0..n).filter(|&ix| linked[ix]) {
        visit(ix, &refs, &mut depth, &mut Vec::new());
    }
    let depth: Vec<usize> = (0..n)
        .map(|ix| match refs[ix].is_empty() {
            true => back[ix].iter().filter_map(|&r| depth[r]).min().map_or(0, |nearest| nearest.saturating_sub(1)),
            false => depth[ix].unwrap_or(0),
        })
        .collect();

    let count = by_name.iter().filter(|&&ix| linked[ix]).map(|&ix| depth[ix] + 1).max().unwrap_or(0);
    let mut layers: Vec<Vec<usize>> = vec![Vec::new(); count];
    for &ix in by_name.iter().filter(|&&ix| linked[ix]) {
        layers[depth[ix]].push(ix);
    }
    order_layers(&mut layers, &depth, &refs, &back, sweeps);
    let loose: Vec<usize> = by_name.into_iter().filter(|&ix| !linked[ix]).collect();

    let heights: Vec<f32> = tables.iter().map(|t| t.height(keys_only)).collect();
    let (stack, _) = pick_stack(&layers, &loose, &heights);
    let mut boxes = vec![Placed { x: 0., y: 0., h: 0. }; n];
    let mut x = MARGIN;
    let mut place = |column: &[usize], centred: bool, x: &mut f32| {
        let tall = stack_height(column.iter().map(|&ix| heights[ix]));
        let mut y = MARGIN + if centred { (stack - tall) / 2. } else { 0. };
        for &ix in column {
            boxes[ix] = Placed { x: *x, y, h: heights[ix] };
            y += heights[ix] + BOX_GAP;
        }
        *x += BOX_W + LINK_GAP;
    };
    for layer in &layers {
        for column in chunks(layer, &heights, stack, true) {
            place(&column, true, &mut x);
        }
    }
    for column in chunks(&loose, &heights, stack, false) {
        place(&column, false, &mut x);
    }
    let width = if n == 0 { 2. * MARGIN } else { x - LINK_GAP + MARGIN };
    let height = boxes.iter().map(|b| b.y + b.h).fold(stack + MARGIN, f32::max) + MARGIN;
    Layout { boxes, edges, width, height }
}

// The longest path to a referenced table. A cycle stops at the table it came back to.
fn visit(ix: usize, refs: &[Vec<usize>], depth: &mut [Option<usize>], path: &mut Vec<usize>) -> usize {
    if let Some(d) = depth[ix] {
        return d;
    }
    if path.contains(&ix) {
        return 0;
    }
    path.push(ix);
    let d = refs[ix].iter().map(|&to| visit(to, refs, depth, path) + 1).max().unwrap_or(0);
    path.pop();
    depth[ix] = Some(d);
    d
}

// Barycenter sweeps: each table moves toward the mean place of its neighbours in the columns already ordered, first
// left to right by what it references, then back by what references it. Places are shares of a column's length, so
// columns of different lengths compare. Ties keep their order.
fn order_layers(layers: &mut [Vec<usize>], depth: &[usize], refs: &[Vec<usize>], back: &[Vec<usize>], sweeps: usize) {
    let n = depth.len();
    let mut place = vec![0f32; n];
    let settle = |layer: &[usize], place: &mut [f32]| {
        for (i, &ix) in layer.iter().enumerate() {
            place[ix] = (i as f32 + 0.5) / layer.len() as f32;
        }
    };
    for layer in layers.iter() {
        settle(layer, &mut place);
    }
    let reorder = |layer: &mut Vec<usize>, place: &mut [f32], neighbours: &dyn Fn(usize) -> Vec<usize>| {
        let key = |ix: usize| {
            let near = neighbours(ix);
            match near.is_empty() {
                true => place[ix],
                false => near.iter().map(|&other| place[other]).sum::<f32>() / near.len() as f32,
            }
        };
        let keys: HashMap<usize, f32> = layer.iter().map(|&ix| (ix, key(ix))).collect();
        layer.sort_by(|a, b| keys[a].total_cmp(&keys[b]));
        settle(layer, place);
    };
    for _ in 0..sweeps {
        for (l, layer) in layers.iter_mut().enumerate().skip(1) {
            let left = |ix: usize| refs[ix].iter().copied().filter(|&other| depth[other] < l).collect();
            reorder(layer, &mut place, &left);
        }
        for (l, layer) in layers.iter_mut().enumerate().rev().skip(1) {
            let right = |ix: usize| back[ix].iter().copied().filter(|&other| depth[other] > l).collect();
            reorder(layer, &mut place, &right);
        }
    }
}

fn stack_height(heights: impl Iterator<Item = f32>) -> f32 {
    let (sum, count) = heights.fold((0., 0), |(sum, count), h| (sum + h, count + 1));
    sum + BOX_GAP * (count.max(1) - 1) as f32
}

// A column split into as few stacks as fit `stack`. Linked columns split evenly, so their parts stand side by side
// at about the same height. Loose tables fill each stack in turn.
fn chunks(column: &[usize], heights: &[f32], stack: f32, even: bool) -> Vec<Vec<usize>> {
    let mut greedy: Vec<Vec<usize>> = Vec::new();
    let mut used = f32::INFINITY;
    for &ix in column {
        let add = heights[ix] + BOX_GAP;
        if used + heights[ix] > stack {
            greedy.push(Vec::new());
            used = 0.;
        }
        greedy.last_mut().unwrap().push(ix);
        used += add;
    }
    if !even || greedy.len() < 2 {
        return greedy;
    }
    let parts = greedy.len();
    let target = stack_height(column.iter().map(|&ix| heights[ix])) / parts as f32;
    let mut even_parts: Vec<Vec<usize>> = vec![Vec::new()];
    let mut used = 0.;
    for &ix in column {
        let part = even_parts.last().unwrap();
        if !part.is_empty() && used + heights[ix] / 2. > target && even_parts.len() < parts {
            even_parts.push(Vec::new());
            used = 0.;
        }
        even_parts.last_mut().unwrap().push(ix);
        used += heights[ix] + BOX_GAP;
    }
    let fits = even_parts.iter().all(|part| stack_height(part.iter().map(|&ix| heights[ix])) <= stack + 0.01);
    if fits { even_parts } else { greedy }
}

// The stack height that brings the whole diagram closest to its aspect. Never below the tallest box or the tallest
// linked column when that one fits on its own.
// Also gives how many heights it tried.
fn pick_stack(layers: &[Vec<usize>], loose: &[usize], heights: &[f32]) -> (f32, usize) {
    let tallest = heights.iter().copied().fold(0f32, f32::max);
    let total = stack_height(heights.iter().copied()).max(tallest);
    let shape = |stack: f32| {
        let columns: usize = layers.iter().map(|layer| stack_count(layer, heights, stack)).sum::<usize>()
            + stack_count(loose, heights, stack);
        let width = columns as f32 * (BOX_W + LINK_GAP) - LINK_GAP + 2. * MARGIN;
        let height = stack + 2. * MARGIN;
        (width / height) / ASPECT
    };
    let mut best = (f32::INFINITY, total);
    let (step, mut tried) = (ROW_H * 2., 0);
    let mut stack = tallest;
    while stack < total + step {
        let ratio = shape(stack);
        let score = ratio.ln().abs();
        tried += 1;
        if score < best.0 - 1e-4 {
            best = (score, stack);
        }
        // Taller stacks only make it narrower and taller, so further from the aspect.
        if ratio <= 1. {
            break;
        }
        stack += step;
    }
    (best.1, tried)
}

// How many stacks `chunks` splits a column into, unevenly.
fn stack_count(column: &[usize], heights: &[f32], stack: f32) -> usize {
    let (mut count, mut used) = (0, f32::INFINITY);
    for &ix in column {
        if used + heights[ix] > stack {
            count += 1;
            used = 0.;
        }
        used += heights[ix] + BOX_GAP;
    }
    count
}

// Tables whose name holds the query, ignoring case: the exact name first, then names that start with it, then the
// rest, each group by name.
pub fn find(tables: &[ErTable], query: &str) -> Vec<usize> {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return Vec::new();
    }
    let mut hits: Vec<(u8, String, usize)> = tables
        .iter()
        .enumerate()
        .filter_map(|(ix, table)| Some((substring_rank(&table.name, &query)?, table.name.to_lowercase(), ix)))
        .collect();
    hits.sort();
    hits.into_iter().map(|(_, _, ix)| ix).collect()
}

#[cfg(test)]
mod tests {
    use barsql_core::ColumnInfo;

    use super::{
        ASPECT, BODY_PAD, BOX_W, ErTable, HEADER_H, LINK_GAP, Layout, MARGIN, ROW_H, SWEEPS, arrange, arrange_with,
        chunks, find, key_count, pick_stack, stack_height,
    };

    fn column(name: &str, primary: bool, references: Option<&str>) -> ColumnInfo {
        ColumnInfo {
            name: name.into(),
            data_type: "integer".into(),
            is_primary: primary,
            is_foreign: references.is_some(),
            foreign_table: references.unwrap_or_default().into(),
            ..Default::default()
        }
    }

    fn table(name: &str, columns: Vec<ColumnInfo>) -> ErTable {
        ErTable::new(name.into(), columns)
    }

    fn x(layout: &Layout, ix: usize) -> f32 {
        layout.boxes[ix].x
    }

    fn overlaps(layout: &Layout) -> bool {
        let boxes = &layout.boxes;
        (0..boxes.len()).any(|a| {
            (a + 1..boxes.len()).any(|b| {
                let (p, q) = (boxes[a], boxes[b]);
                p.x < q.x + BOX_W && q.x < p.x + BOX_W && p.y < q.y + q.h && q.y < p.y + p.h
            })
        })
    }

    // Crossings between keys whose ends sit in neighbouring columns.
    fn crossings(layout: &Layout) -> usize {
        let ends: Vec<((f32, f32), (f32, f32))> = layout
            .edges
            .iter()
            .map(|e| (layout.boxes[e.from.0].center(), layout.boxes[e.to.0].center()))
            .filter(|((x1, _), (x2, _))| x1 != x2)
            .map(|(a, b)| if a.0 < b.0 { (a, b) } else { (b, a) })
            .collect();
        let mut count = 0;
        for (i, (a1, a2)) in ends.iter().enumerate() {
            for (b1, b2) in &ends[i + 1..] {
                if a1.0 == b1.0 && a2.0 == b2.0 && (a1.1 - b1.1) * (a2.1 - b2.1) < 0. {
                    count += 1;
                }
            }
        }
        count
    }

    #[test]
    fn keys_are_counted_once_however_many_columns_they_span() {
        let pointing = |name: &str, table: &str, key: &str| ColumnInfo {
            foreign_key: key.into(),
            ..column(name, false, Some(table))
        };
        let tables = vec![
            ErTable::new("users".into(), vec![column("id", true, None)]),
            ErTable::new("orders".into(), vec![column("id", true, None), column("rev", true, None)]),
            ErTable::new(
                "lines".into(),
                vec![
                    pointing("order_id", "orders", "fk_order"),
                    pointing("order_rev", "orders", "fk_order"),
                    pointing("created_by", "users", "fk_created"),
                    pointing("user_email", "users", "fk_email"),
                    pointing("gone_id", "elsewhere", "fk_gone"),
                ],
            ),
        ];
        assert_eq!(key_count(&tables), 3, "one key over two columns, two to users, none to a table not shown");
    }

    #[test]
    fn a_key_into_another_schema_is_not_drawn_to_the_local_namesake() {
        let key = |name: &str, schema: &str| ColumnInfo {
            foreign_schema: schema.into(),
            foreign_key: format!("fk_{name}"),
            ..column(name, false, Some("users"))
        };
        let tables = vec![
            table("users", vec![column("id", true, None)]),
            table("posts", vec![column("id", true, None), key("author_id", ""), key("login_id", "auth")]),
        ];
        assert_eq!(key_count(&tables), 1);
        let layout = arrange(&tables, false);
        assert_eq!(layout.edges.len(), 1);
        assert_eq!(layout.edges[0].from, (1, Some(1)));
    }

    #[test]
    fn keys_come_first_and_keys_only_keeps_just_them() {
        let orders = table(
            "orders",
            vec![column("note", false, None), column("user_id", false, Some("users")), column("id", true, None)],
        );
        let names: Vec<&str> = orders.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["id", "user_id", "note"]);
        assert_eq!(orders.shown(true).len(), 2);
        assert_eq!(orders.height(true), HEADER_H + 2. * ROW_H + 2. * BODY_PAD);
        assert_eq!(orders.height(false), HEADER_H + 3. * ROW_H + 2. * BODY_PAD);
        assert_eq!(table("empty", vec![]).height(false), HEADER_H, "no rows, no padding");
    }

    #[test]
    fn referenced_tables_stand_left_and_loose_ones_last() {
        let tables = [
            table("orders", vec![column("id", true, None), column("user_id", false, Some("users"))]),
            table("users", vec![column("id", true, None)]),
            table("items", vec![column("order_id", false, Some("orders"))]),
            table("notes", vec![column("body", false, None)]),
        ];
        let layout = arrange(&tables, false);
        assert!(x(&layout, 1) < x(&layout, 0) && x(&layout, 0) < x(&layout, 2), "users, then orders, then items");
        assert!(x(&layout, 3) > x(&layout, 2), "a table with no keys comes last");
        assert_eq!(layout.edges.len(), 2);
        assert_eq!(layout.edges[0].to, (1, Some(0)), "SQLite's empty column means the primary key");
        assert_eq!(layout.related(0), (vec![0, 1], vec![1, 2]));
    }

    #[test]
    fn keys_attach_to_shown_rows_or_the_header() {
        let mut key = column("currency", false, Some("currencies"));
        key.foreign_column = "code".into();
        let currencies = table("currencies", vec![column("id", true, None), column("code", false, None)]);
        let tables = [currencies, table("prices", vec![key])];
        assert_eq!(arrange(&tables, false).edges[0].to, (0, Some(1)));
        assert_eq!(arrange(&tables, true).edges[0].to, (0, None), "keys only hides `code`");
    }

    #[test]
    fn a_cycle_still_lays_out() {
        let tables =
            [table("a", vec![column("b_id", false, Some("b"))]), table("b", vec![column("a_id", false, Some("a"))])];
        let layout = arrange(&tables, false);
        assert_ne!(x(&layout, 0), x(&layout, 1));
    }

    #[test]
    fn a_table_only_referenced_stands_next_to_its_referrer() {
        let tables = [
            table("a", vec![column("id", true, None)]),
            table("b", vec![column("a_id", false, Some("a"))]),
            table("c", vec![column("b_id", false, Some("b"))]),
            table("d", vec![column("c_id", false, Some("c")), column("tag_id", false, Some("tags"))]),
            table("tags", vec![column("id", true, None)]),
        ];
        let layout = arrange(&tables, false);
        assert_eq!(x(&layout, 4), x(&layout, 2), "tags sits one column left of d, beside c");
    }

    #[test]
    fn ordering_uncrosses_keys() {
        // By name alone, b_1 → a_2 and b_2 → a_1 cross.
        let tables = [
            table("a_1", vec![column("id", true, None)]),
            table("a_2", vec![column("id", true, None)]),
            table("b_1", vec![column("a_id", false, Some("a_2"))]),
            table("b_2", vec![column("a_id", false, Some("a_1"))]),
        ];
        assert_eq!(crossings(&arrange(&tables, false)), 0);
    }

    // A made-up shop: every table references one or two before it.
    fn shop(count: usize) -> Vec<ErTable> {
        (0..count)
            .map(|i| {
                let mut columns = vec![column("id", true, None)];
                if i > 0 {
                    columns.push(column("p_id", false, Some(&format!("t{:03}", (i * 7 + 3) % i))));
                }
                if i > 3 && i % 3 == 0 {
                    columns.push(column("q_id", false, Some(&format!("t{:03}", (i * 13 + 5) % i))));
                }
                columns.extend((0..i % 9).map(|c| column(&format!("c{c}"), false, None)));
                table(&format!("t{i:03}"), columns)
            })
            .collect()
    }

    #[test]
    fn sweeps_uncross_a_tangle() {
        // By name, each b references the a at the other end: every pair of keys crosses.
        let mut tables: Vec<ErTable> =
            (0..8).map(|i| table(&format!("a{i}"), vec![column("id", true, None)])).collect();
        tables
            .extend((0..8).map(|i| table(&format!("b{i}"), vec![column("a_id", false, Some(&format!("a{}", 7 - i)))])));
        assert!(crossings(&arrange_with(&tables, false, 0)) > 0);
        assert_eq!(crossings(&arrange_with(&tables, false, SWEEPS)), 0);
    }

    #[test]
    fn a_layout_doesnt_overlap_or_depend_on_load_order() {
        let tables = shop(40);
        let layout = arrange(&tables, false);
        assert!(!overlaps(&layout) && !overlaps(&arrange(&tables, true)));
        let mut reversed = shop(40);
        reversed.reverse();
        let again = arrange(&reversed, false);
        for (ix, table) in tables.iter().enumerate() {
            assert_eq!(layout.boxes[ix], again.boxes[39 - ix], "{} moved", table.name);
        }
    }

    #[test]
    fn a_big_schema_keeps_the_dialogs_shape_and_loose_tables_fill_a_grid() {
        let mut tables = shop(80);
        tables.extend((0..60).map(|i| table(&format!("z{i:02}"), vec![column("x", false, None)])));
        let layout = arrange(&tables, false);
        assert!(!overlaps(&layout));
        let aspect = layout.width / layout.height;
        assert!((1.0..2.6).contains(&aspect), "{} x {} is {aspect}", layout.width, layout.height);
    }

    #[test]
    fn search_ranks_exact_then_prefix_then_the_rest() {
        let tables = [
            table("order_items", vec![]),
            table("orders", vec![]),
            table("reorders", vec![]),
            table("Orders_Archive", vec![]),
            table("users", vec![]),
        ];
        assert_eq!(find(&tables, " ORDERS "), [1, 3, 2]);
        assert_eq!(find(&tables, "order"), [0, 1, 3, 2]);
        assert!(find(&tables, "  ").is_empty());
    }

    // The stack height as every height was once tried, building each split.
    fn every_stack(layers: &[Vec<usize>], loose: &[usize], heights: &[f32]) -> (f32, usize) {
        let tallest = heights.iter().copied().fold(0f32, f32::max);
        let total = stack_height(heights.iter().copied()).max(tallest);
        let shape = |stack: f32| {
            let columns: usize = layers.iter().map(|layer| chunks(layer, heights, stack, false).len()).sum::<usize>()
                + chunks(loose, heights, stack, false).len();
            let width = columns as f32 * (BOX_W + LINK_GAP) - LINK_GAP + 2. * MARGIN;
            ((width / (stack + 2. * MARGIN)) / ASPECT).ln().abs()
        };
        let (mut best, mut stack, mut tried) = ((f32::INFINITY, total), tallest, 0);
        while stack < total + ROW_H * 2. {
            let score = shape(stack);
            tried += 1;
            if score < best.0 - 1e-4 {
                best = (score, stack);
            }
            stack += ROW_H * 2.;
        }
        (best.1, tried)
    }

    #[test]
    fn the_stack_height_stays_as_trying_every_height_picked_it_with_far_fewer_tries() {
        let mut seed = 7u32;
        let mut next = |below: u32| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (seed >> 8) % below
        };
        for round in 0..60 {
            let n = 1 + next(120) as usize;
            let heights: Vec<f32> = (0..n).map(|_| HEADER_H + ROW_H * next(40) as f32 + 2. * BODY_PAD).collect();
            let (mut layers, mut loose) = (vec![Vec::new(); 1 + next(4) as usize], Vec::new());
            for ix in 0..n {
                match next(layers.len() as u32 + 1) as usize {
                    0 => loose.push(ix),
                    l => layers[l - 1].push(ix),
                }
            }
            assert_eq!(pick_stack(&layers, &loose, &heights).0, every_stack(&layers, &loose, &heights).0, "{round}");
        }
        // 200 tables of 100 columns.
        let heights = vec![HEADER_H + ROW_H * 100. + 2. * BODY_PAD; 200];
        let loose: Vec<usize> = (0..200).collect();
        let (picked, tried) = pick_stack(&[], &loose, &heights);
        let (every, all) = every_stack(&[], &loose, &heights);
        assert_eq!(picked, every);
        assert!(tried * 20 < all, "{tried} of {all} heights tried");
    }
}
