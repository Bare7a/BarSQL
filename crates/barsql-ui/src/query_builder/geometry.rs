use barsql_sql::design::Design;

pub use crate::er_diagram::layout::{BOX_W as CARD_W, HEADER_H, MARGIN, ROW_H, Spot};
use crate::er_diagram::layout::{GAP_Y, route};

// The ER diagram's sizes, with columns of cards closer together.
const GAP_X: f32 = 4.615;

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Place {
    pub x: f32,
    pub y: f32,
}

impl Place {
    pub fn new(x: f32, y: f32) -> Self {
        Self { x, y }
    }
}

// A card shows a row even while its columns load.
pub fn card_height(rows: usize) -> f32 {
    HEADER_H + ROW_H * rows.max(1) as f32
}

pub struct Curve {
    pub from: Spot,
    pub to: Spot,
    pub controls: (Spot, Spot),
}

impl Curve {
    // The middle of the curve, where its join's label sits.
    pub fn middle(&self) -> Spot {
        let (a, b, c, d) = (self.from, self.controls.0, self.controls.1, self.to);
        ((a.0 + 3. * b.0 + 3. * c.0 + d.0) / 8., (a.1 + 3. * b.1 + 3. * c.1 + d.1) / 8.)
    }
}

// Rows meet a line on the column's row, or on the header for one the card doesn't list.
pub fn curve(from: (Place, Option<usize>), to: (Place, Option<usize>)) -> Curve {
    let ((a, a_row), (b, b_row)) = (from, to);
    let (from, to, controls, _) = route(((a.x, a.y), a_row), ((b.x, b.y), b_row));
    Curve { from, to, controls }
}

// Left to right by how many joins a table is from the first of its group; a column stacks only as high as the
// tallest card, as the canvas is wider than tall.
pub fn arrange(design: &Design, heights: &[f32]) -> Vec<Place> {
    let count = design.tables.len();
    let mut near = vec![vec![]; count];
    let mut link = |a: usize, b: usize| {
        if a != b && a < count && b < count {
            near[a].push(b);
            near[b].push(a);
        }
    };
    for (ix, table) in design.tables.iter().enumerate() {
        let Some(join) = &table.join else { continue };
        for pair in &join.on {
            link(pair.left.table, pair.right.table);
        }
        if !join.using.is_empty() && ix > 0 {
            link(ix, ix - 1);
        }
    }
    let mut depth = vec![usize::MAX; count];
    for root in 0..count {
        if depth[root] != usize::MAX {
            continue;
        }
        depth[root] = 0;
        let mut queue = std::collections::VecDeque::from([root]);
        while let Some(at) = queue.pop_front() {
            for &next in &near[at] {
                if depth[next] == usize::MAX {
                    depth[next] = depth[at] + 1;
                    queue.push_back(next);
                }
            }
        }
    }
    let height = |ix: usize| heights.get(ix).copied().unwrap_or(HEADER_H);
    let limit = (0..count).map(height).fold(0f32, f32::max);
    let levels = depth.iter().copied().max().map_or(0, |d| d + 1);
    let mut columns: Vec<Vec<Vec<usize>>> = vec![vec![]; levels];
    for (level, stacks) in columns.iter_mut().enumerate() {
        let mut top = MARGIN;
        for ix in (0..count).filter(|&ix| depth[ix] == level) {
            match stacks.last_mut().filter(|_| top + height(ix) <= MARGIN + limit) {
                Some(stack) => stack.push(ix),
                None => {
                    stacks.push(vec![ix]);
                    top = MARGIN;
                }
            }
            top += height(ix) + GAP_Y;
        }
    }
    // The first tables' neighbours go either side of them, so no line runs behind a card.
    let mut order: Vec<Vec<usize>> = vec![];
    let mut levels = columns.into_iter();
    let (first, near) = (levels.next().unwrap_or_default(), levels.next().unwrap_or_default());
    let (right, left): (Vec<_>, Vec<_>) = near.into_iter().enumerate().partition(|(n, _)| n % 2 == 0);
    order.extend(left.into_iter().rev().map(|(_, column)| column));
    order.extend(first);
    order.extend(right.into_iter().map(|(_, column)| column));
    order.extend(levels.flatten());
    let mut places = vec![Place::default(); count];
    for (column, stack) in order.iter().enumerate() {
        let mut top = MARGIN;
        for &ix in stack {
            places[ix] = Place::new(MARGIN + column as f32 * (CARD_W + GAP_X), top);
            top += height(ix) + GAP_Y;
        }
    }
    places
}

// Right of everything already there, at the top.
pub fn beside(places: &[Place]) -> Place {
    match places.iter().map(|place| place.x).reduce(f32::max) {
        Some(right) => Place::new(right + CARD_W + GAP_X, MARGIN),
        None => Place::new(MARGIN, MARGIN),
    }
}

// How far the cards reach, with a margin past them.
pub fn extent(places: &[Place], heights: &[f32]) -> (f32, f32) {
    places.iter().zip(heights).fold((0f32, 0f32), |(w, h), (place, height)| {
        (w.max(place.x + CARD_W + MARGIN), h.max(place.y + height + MARGIN))
    })
}

#[cfg(test)]
mod tests {
    use barsql_sql::design::{ColumnRef, Design};

    use super::*;

    #[test]
    fn joined_tables_go_a_column_further_and_the_rest_stack() {
        let mut design = Design::default();
        for name in ["users", "orders", "payments", "notes"] {
            design.add_table(vec![], name);
        }
        design.link(ColumnRef::new(1, "user_id"), ColumnRef::new(0, "id"));
        design.link(ColumnRef::new(2, "order_id"), ColumnRef::new(1, "id"));
        let step = CARD_W + GAP_X;
        let places = arrange(&design, &[5., 12., 4., 3.]);
        assert_eq!(places[0], Place::new(MARGIN, MARGIN));
        assert_eq!(places[3], Place::new(MARGIN, MARGIN + 5. + GAP_Y), "an unjoined table starts its own group");
        assert_eq!(places[1].x, MARGIN + step, "a join further");
        assert_eq!(places[2].x, MARGIN + 2. * step);
        let places = arrange(&design, &[12., 6., 4., 3.]);
        assert_eq!(places[3], Place::new(MARGIN + step, MARGIN), "too tall to stack, so it goes beside");
    }

    // A table joined to two tall ones has one on each side.
    #[test]
    fn a_tables_neighbours_go_either_side_of_it() {
        let mut design = Design::default();
        for name in ["posts", "users", "categories"] {
            design.add_table(vec![], name);
        }
        design.link(ColumnRef::new(1, "id"), ColumnRef::new(0, "author_id"));
        design.link(ColumnRef::new(2, "id"), ColumnRef::new(0, "category_id"));
        let places = arrange(&design, &[10., 12., 6.]);
        let step = CARD_W + GAP_X;
        assert_eq!(places.iter().map(|p| p.x).collect::<Vec<_>>(), [MARGIN + step, MARGIN + 2. * step, MARGIN]);
    }

    #[test]
    fn curves_leave_from_the_sides_that_face_each_other() {
        let (left, right) = (Place::new(0., 0.), Place::new(30., 10.));
        let back = curve((right, Some(0)), (left, None));
        assert_eq!(back.from, (30., 10. + HEADER_H + ROW_H / 2.));
        assert_eq!(back.to, (CARD_W, HEADER_H / 2.));
        let stacked = curve((left, Some(1)), (Place::new(2., 20.), Some(0)));
        assert!(stacked.controls.0.0 > stacked.from.0 && stacked.controls.1.0 > stacked.to.0, "loops out on the right");
        let middle = super::curve((left, None), (right, None)).middle();
        assert!(middle.0 > CARD_W && middle.0 < 30.);
    }

    #[test]
    fn new_cards_go_right_of_the_rest() {
        assert_eq!(beside(&[]), Place::new(MARGIN, MARGIN));
        assert_eq!(beside(&[Place::new(4., 9.), Place::new(10., 2.)]), Place::new(10. + CARD_W + GAP_X, MARGIN));
        assert_eq!(extent(&[Place::new(1., 2.)], &[3.]), (1. + CARD_W + MARGIN, 5. + MARGIN));
    }
}
