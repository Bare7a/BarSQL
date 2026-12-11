use std::collections::BTreeSet;

use super::range::{CellCoord, CellRange};
use super::sort::RowOrder;

// `rows` and `columns` hold result indices, so a selection survives sorting and hiding columns.
// Cell ranges and `focus_col` are display positions.

// `focus_col` value for the row-number gutter.
pub const GUTTER: isize = -1;

pub struct View<'a> {
    pub order: &'a RowOrder,
    // Result column index of each visible column, in display order.
    pub columns: &'a [usize],
}

impl View<'_> {
    fn rows(&self) -> usize {
        self.order.len()
    }

    fn position_of(&self, column: usize) -> Option<usize> {
        self.columns.iter().position(|&c| c == column)
    }
}

static NONE: BTreeSet<usize> = BTreeSet::new();

pub type Shape = (Option<CellRange>, usize, Option<usize>, Option<usize>, usize, Option<usize>, Option<usize>);

#[derive(Debug, Clone, Default)]
enum Picked {
    #[default]
    Nothing,
    // A range over `order`'s display rows, covering result `columns`. Shift extends from `anchor`.
    Cells {
        range: CellRange,
        anchor: Option<CellCoord>,
        order: RowOrder,
        columns: Vec<usize>,
    },
    // Whole result rows or columns.
    Rows(Band),
    Columns(Band),
}

// `range` is set while the picked rows or columns sit together, else `shown` holds their display positions.
#[derive(Debug, Clone)]
struct Band {
    picked: BTreeSet<usize>,
    range: Option<CellRange>,
    shown: BTreeSet<usize>,
}

impl Band {
    fn new(picked: BTreeSet<usize>, range: Option<CellRange>, position: impl Fn(usize) -> Option<usize>) -> Self {
        let shown = match range {
            Some(_) => BTreeSet::new(),
            None => picked.iter().filter_map(|&p| position(p)).collect(),
        };
        Self { picked, range, shown }
    }

    // A band whose ends no longer sit together keeps its rows or columns and loses the range.
    fn sync(&mut self, position: impl Fn(usize) -> Option<usize>, whole: impl Fn(usize, usize) -> CellRange) {
        if self.range.is_some() {
            let positions: Vec<usize> = self.picked.iter().filter_map(|&p| position(p)).collect();
            self.range = span(&positions).map(|(lo, hi)| whole(lo, hi));
        }
        *self = Band::new(std::mem::take(&mut self.picked), self.range, position);
    }
}

#[derive(Debug, Clone, Default)]
pub struct Selection {
    picked: Picked,
    pub focus_row: Option<usize>,
    pub focus_col: isize,
    row_anchor: Option<usize>,
    column_anchor: Option<usize>,
    drag: Option<CellCoord>,
    shift_applied: bool,
}

impl Selection {
    pub fn is_empty(&self) -> bool {
        matches!(self.picked, Picked::Nothing)
    }

    pub fn clear(&mut self) {
        self.picked = Picked::Nothing;
        self.row_anchor = None;
        self.column_anchor = None;
    }

    // The selection's cell range: a dragged range, or a band of rows or columns that sit together.
    pub fn range(&self) -> Option<CellRange> {
        match &self.picked {
            Picked::Cells { range, .. } => Some(*range),
            Picked::Rows(band) | Picked::Columns(band) => band.range,
            Picked::Nothing => None,
        }
    }

    // Result rows (whole or crossed by a range).
    pub fn has_rows(&self) -> bool {
        matches!(self.picked, Picked::Cells { .. } | Picked::Rows(_))
    }

    pub fn has_columns(&self) -> bool {
        matches!(self.picked, Picked::Cells { .. } | Picked::Columns(_))
    }

    pub fn whole_rows(&self) -> Option<&BTreeSet<usize>> {
        match &self.picked {
            Picked::Rows(band) => Some(&band.picked),
            _ => None,
        }
    }

    pub fn whole_columns(&self) -> Option<&BTreeSet<usize>> {
        match &self.picked {
            Picked::Columns(band) => Some(&band.picked),
            _ => None,
        }
    }

    // A result column the selection covers some of.
    pub fn has_column(&self, column: usize) -> bool {
        match &self.picked {
            Picked::Cells { columns, .. } => columns.contains(&column),
            Picked::Columns(band) => band.picked.contains(&column),
            _ => false,
        }
    }

    // The result rows the selection covers some of, in display order. None when it doesn't narrow the rows.
    pub fn rows_in_order(&self, view: &View) -> Option<Vec<usize>> {
        let mut rows: Vec<usize> = match &self.picked {
            Picked::Cells { range, order, .. } => (range.r0..=range.r1).filter_map(|d| order.global_at(d)).collect(),
            Picked::Rows(band) => band.picked.iter().copied().collect(),
            _ => return None,
        };
        rows.sort_by_key(|&row| view.order.display_of(row));
        Some(rows)
    }

    fn picked_rows(&self) -> BTreeSet<usize> {
        match &self.picked {
            Picked::Cells { range, order, .. } => (range.r0..=range.r1).filter_map(|d| order.global_at(d)).collect(),
            Picked::Rows(band) => band.picked.clone(),
            _ => BTreeSet::new(),
        }
    }

    fn picked_columns(&self) -> BTreeSet<usize> {
        match &self.picked {
            Picked::Cells { columns, .. } => columns.iter().copied().collect(),
            Picked::Columns(band) => band.picked.clone(),
            _ => BTreeSet::new(),
        }
    }

    fn anchor(&self) -> Option<CellCoord> {
        match &self.picked {
            Picked::Cells { anchor, .. } => *anchor,
            _ => None,
        }
    }

    // What the status bar's totals were worked out for: the range, then the count and ends of whole rows, then
    // of whole columns.
    pub fn shape(&self) -> Shape {
        let ends = |set: &BTreeSet<usize>| (set.len(), set.first().copied(), set.last().copied());
        let (rows, columns) = match &self.picked {
            Picked::Cells { range, order, columns, .. } => (
                (0, order.global_at(range.r0), order.global_at(range.r1)),
                (columns.len(), columns.first().copied(), columns.last().copied()),
            ),
            Picked::Rows(band) => (ends(&band.picked), (0, None, None)),
            Picked::Columns(band) => ((0, None, None), ends(&band.picked)),
            Picked::Nothing => ((0, None, None), (0, None, None)),
        };
        (self.range(), rows.0, rows.1, rows.2, columns.0, columns.1, columns.2)
    }

    pub fn focus(&mut self, row: usize, col: isize) {
        self.focus_row = Some(row);
        self.focus_col = col;
    }

    pub fn seed(&mut self, row: usize) {
        self.focus(row, 0);
        self.row_anchor = Some(row);
    }

    pub fn dragging(&self) -> bool {
        self.drag.is_some()
    }

    // A right-click keeps a selection that holds the cell, as in a spreadsheet. `row` and `col` are display
    // positions.
    pub fn covers(&self, row: usize, col: usize, view: &View) -> bool {
        if let Some(range) = self.range() {
            return range.contains(row, col);
        }
        view.order.global_at(row).is_some_and(|global| self.covers_row(global))
            || view.columns.get(col).is_some_and(|&column| self.covers_column(column))
    }

    // Whole selected rows, not a cell range that crosses them.
    pub fn covers_row(&self, global: usize) -> bool {
        self.whole_rows().is_some_and(|rows| rows.contains(&global))
    }

    pub fn covers_column(&self, column: usize) -> bool {
        self.whole_columns().is_some_and(|columns| columns.contains(&column))
    }

    // Keeps the range's ends, not its rows, so a range over every row costs no more than one cell.
    fn apply_range(&mut self, corner: CellCoord, current: CellCoord, anchor: Option<CellCoord>, view: &View) {
        let range = CellRange::between(corner, current);
        let columns = (range.c0..=range.c1).filter_map(|c| view.columns.get(c).copied()).collect();
        self.picked = Picked::Cells { range, anchor, order: view.order.clone(), columns };
    }

    fn apply_rows(&mut self, rows: BTreeSet<usize>, range: Option<CellRange>, view: &View) {
        self.picked = match rows.is_empty() {
            true => Picked::Nothing,
            false => Picked::Rows(Band::new(rows, range, |g| view.order.display_of(g))),
        };
    }

    fn apply_columns(&mut self, columns: BTreeSet<usize>, range: Option<CellRange>, view: &View) {
        self.picked = match columns.is_empty() {
            true => Picked::Nothing,
            false => Picked::Columns(Band::new(columns, range, |c| view.position_of(c))),
        };
    }

    // Redraws the range from the result rows and columns after the order, the visible columns or the row count
    // changed. A cell range that's no longer a rectangle is dropped.
    pub fn sync(&mut self, view: &View) {
        match &mut self.picked {
            Picked::Nothing => {}
            Picked::Rows(band) => {
                band.sync(|g| view.order.display_of(g), |lo, hi| CellRange::full_rows(lo, hi, view.columns.len()))
            }
            Picked::Columns(band) => {
                band.sync(|c| view.position_of(c), |lo, hi| CellRange::full_cols(lo, hi, view.rows()))
            }
            Picked::Cells { range, anchor, order, columns } => {
                let rows = match order.agrees_with(view.order) && range.r1 < view.rows() {
                    true => Some((range.r0, range.r1)),
                    false => span(
                        &(range.r0..=range.r1)
                            .filter_map(|d| order.global_at(d))
                            .filter_map(|g| view.order.display_of(g))
                            .collect::<Vec<_>>(),
                    ),
                };
                let cols = span(&columns.iter().filter_map(|&c| view.position_of(c)).collect::<Vec<_>>());
                let (Some((r0, r1)), Some((c0, c1))) = (rows, cols) else {
                    self.clear();
                    return;
                };
                let next = CellRange { r0, r1, c0, c1 };
                if next != *range {
                    *range = next;
                    *anchor = None;
                }
                *order = view.order.clone();
            }
        }
    }

    pub fn select_all(&mut self, view: &View) {
        if view.rows() == 0 || view.columns.is_empty() {
            return;
        }
        let anchor = CellCoord { row: 0, col: 0 };
        self.apply_range(anchor, CellCoord { row: view.rows() - 1, col: view.columns.len() - 1 }, Some(anchor), view);
    }

    // Excel-style. An earlier shift anchor wins, then the focused cell, then the target itself.
    fn shift_anchor(&self, fallback: CellCoord, view: &View) -> CellCoord {
        if let Some(anchor) = self.anchor() {
            return anchor;
        }
        let focused = self.focus_row.and_then(|row| view.order.display_of(row));
        match (focused, self.focus_col) {
            (Some(row), col) if col >= 0 => CellCoord { row, col: col as usize },
            _ => fallback,
        }
    }

    // Shift extends from the anchor. Otherwise a drag starts here.
    pub fn press_cell(&mut self, row: usize, col: usize, shift: bool, view: &View) {
        let target = CellCoord { row, col };
        let global = view.order.global_at(row);
        if shift {
            let anchor = self.shift_anchor(target, view);
            if let Some(global) = global {
                self.focus(global, col as isize);
            }
            self.apply_range(anchor, target, Some(anchor), view);
            self.shift_applied = true;
            return;
        }
        if let Some(global) = global {
            self.focus(global, col as isize);
        }
        self.drag = Some(target);
        self.apply_range(target, target, Some(target), view);
    }

    pub fn drag_to(&mut self, row: usize, col: usize, view: &View) {
        if let Some(start) = self.drag {
            self.apply_range(start, CellCoord { row, col }, self.anchor(), view);
        }
    }

    // A press and release on the same cell is a click, which drops the selection.
    pub fn release(&mut self, at: Option<CellCoord>) {
        let Some(start) = self.drag.take() else {
            self.shift_applied = false;
            return;
        };
        if self.shift_applied {
            self.shift_applied = false;
            return;
        }
        if at == Some(start) {
            self.clear();
        }
    }

    pub fn click_header(&mut self, column: usize, ctrl: bool, shift: bool, view: &View) {
        let Some(position) = view.position_of(column) else { return };
        if self.focus_row.is_some() {
            self.focus_col = position as isize;
        }
        let picked = self.picked_columns();
        let single = if picked.len() == 1 { picked.first().copied() } else { None };
        let anchor = single.or(self.column_anchor).unwrap_or(column);
        if shift {
            let mut next = if ctrl { picked } else { BTreeSet::new() };
            match (view.position_of(anchor), Some(position)) {
                (Some(a), Some(b)) => next.extend(view.columns[a.min(b)..=a.max(b)].iter().copied()),
                _ => {
                    next.insert(column);
                }
            }
            let positions: Vec<usize> = next.iter().filter_map(|&c| view.position_of(c)).collect();
            let range = span(&positions).map(|(lo, hi)| CellRange::full_cols(lo, hi, view.rows()));
            self.apply_columns(next, range, view);
            self.column_anchor = Some(column);
            return;
        }
        if ctrl {
            let mut next = picked;
            if !next.remove(&column) {
                next.insert(column);
            }
            self.apply_columns(next, None, view);
            self.column_anchor = Some(column);
            return;
        }
        let range = CellRange::full_cols(position, position, view.rows());
        self.apply_columns(BTreeSet::from([column]), Some(range), view);
        self.column_anchor = Some(column);
    }

    pub fn click_gutter(&mut self, global: usize, ctrl: bool, shift: bool, view: &View) {
        let display = view.order.display_of(global);
        let focused = self.focus_row.filter(|&row| view.order.display_of(row).is_some());
        let anchor = self.row_anchor.or(focused).unwrap_or(global);
        if shift {
            let mut next = if ctrl { self.picked_rows() } else { BTreeSet::new() };
            match (view.order.display_of(anchor), display) {
                (Some(a), Some(b)) => next.extend((a.min(b)..=a.max(b)).filter_map(|d| view.order.global_at(d))),
                _ => {
                    next.insert(global);
                }
            }
            let positions: Vec<usize> = next.iter().filter_map(|&g| view.order.display_of(g)).collect();
            let range = span(&positions).map(|(lo, hi)| CellRange::full_rows(lo, hi, view.columns.len()));
            self.apply_rows(next, range, view);
            self.row_anchor = Some(global);
            self.focus(global, GUTTER);
            return;
        }
        if ctrl {
            let mut next = self.picked_rows();
            if !next.remove(&global) {
                next.insert(global);
            }
            self.apply_rows(next, None, view);
            self.row_anchor = Some(global);
            self.focus(global, GUTTER);
            return;
        }
        if let Some(display) = display {
            let range = CellRange::full_rows(display, display, view.columns.len());
            self.apply_rows(BTreeSet::from([global]), Some(range), view);
        }
        self.row_anchor = Some(global);
        self.focus(global, GUTTER);
    }

    // Shift extends the range from the anchor. A plain move drops the selection.
    pub fn move_focus(&mut self, row: usize, col: isize, shift: bool, view: &View) {
        let Some(global) = view.order.global_at(row) else { return };
        let col = if col < 0 { GUTTER } else { col.min(view.columns.len() as isize - 1).max(0) };
        if shift && col >= 0 {
            let target = CellCoord { row, col: col as usize };
            let anchor = self.shift_anchor(target, view);
            self.apply_range(anchor, target, Some(anchor), view);
        } else if !shift && !self.is_empty() {
            self.clear();
        }
        self.focus(global, col);
    }

    // None when the focus is already at the edge.
    pub fn arrow_target(&self, key: Arrow, view: &View) -> Option<(usize, isize)> {
        let row = self.focus_row.and_then(|r| view.order.display_of(r))?;
        let col = self.focus_col;
        let cols = view.columns.len() as isize;
        match key {
            Arrow::Right if col < cols - 1 => Some((row, col + 1)),
            Arrow::Left if col > 0 => Some((row, col - 1)),
            Arrow::Left if col == 0 => Some((row, GUTTER)),
            Arrow::Down if row + 1 < view.rows() => Some((row + 1, col)),
            Arrow::Up if row > 0 => Some((row - 1, col)),
            _ => None,
        }
    }

    // (rows, columns) for the toolbar's selection count.
    pub fn counts(&self, view: &View) -> (usize, usize) {
        if let Some(range) = self.range() {
            return range.dimensions();
        }
        match &self.picked {
            Picked::Rows(band) => (band.picked.len(), view.columns.len()),
            Picked::Columns(band) => {
                (view.rows(), band.picked.iter().filter(|&&c| view.position_of(c).is_some()).count())
            }
            _ => (0, 0),
        }
    }

    // Display rows and column positions to draw as bands, worked out when the selection or the view changed. Empty
    // when there's a cell range.
    pub fn bands(&self) -> (&BTreeSet<usize>, &BTreeSet<usize>) {
        match &self.picked {
            Picked::Rows(band) if band.range.is_none() => (&band.shown, &NONE),
            Picked::Columns(band) if band.range.is_none() => (&NONE, &band.shown),
            _ => (&NONE, &NONE),
        }
    }

    #[cfg(test)]
    pub fn rows(&self) -> BTreeSet<usize> {
        self.picked_rows()
    }

    #[cfg(test)]
    pub fn columns(&self) -> BTreeSet<usize> {
        self.picked_columns()
    }
}

// The ends of distinct positions that sit together, else None.
fn span(positions: &[usize]) -> Option<(usize, usize)> {
    let (lo, hi) = (*positions.iter().min()?, *positions.iter().max()?);
    (hi - lo + 1 == positions.len()).then_some((lo, hi))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arrow {
    Up,
    Down,
    Left,
    Right,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view<'a>(order: &'a RowOrder, columns: &'a [usize]) -> View<'a> {
        View { order, columns }
    }

    #[test]
    fn a_click_focuses_and_a_drag_selects_a_range() {
        let order = RowOrder::identity(10);
        let columns = [0, 1, 2, 3];
        let v = view(&order, &columns);
        let mut s = Selection::default();
        s.press_cell(2, 1, false, &v);
        s.release(Some(CellCoord { row: 2, col: 1 }));
        assert!(s.is_empty());
        assert_eq!((s.focus_row, s.focus_col), (Some(2), 1));

        s.press_cell(2, 1, false, &v);
        s.drag_to(4, 3, &v);
        s.release(Some(CellCoord { row: 4, col: 3 }));
        assert_eq!(s.range(), Some(CellRange { r0: 2, r1: 4, c0: 1, c1: 3 }));
        assert_eq!(s.rows(), BTreeSet::from([2, 3, 4]));
        assert_eq!(s.columns(), BTreeSet::from([1, 2, 3]));
        assert_eq!(s.counts(&v), (3, 3));
    }

    #[test]
    fn shift_click_extends_from_the_focused_cell() {
        let order = RowOrder::identity(10);
        let columns = [0, 1, 2];
        let v = view(&order, &columns);
        let mut s = Selection::default();
        s.press_cell(1, 0, false, &v);
        s.release(Some(CellCoord { row: 1, col: 0 }));
        s.press_cell(3, 2, true, &v);
        s.release(Some(CellCoord { row: 3, col: 2 }));
        assert_eq!(s.range(), Some(CellRange { r0: 1, r1: 3, c0: 0, c1: 2 }), "the release keeps a shift selection");
        s.press_cell(5, 1, true, &v);
        assert_eq!(s.range(), Some(CellRange { r0: 1, r1: 5, c0: 0, c1: 1 }), "the anchor stays put");
    }

    #[test]
    fn ranges_over_a_sorted_view_select_the_displayed_rows() {
        let order = RowOrder::sorted(vec![3, 1, 4, 0, 2]);
        let columns = [0];
        let v = view(&order, &columns);
        let mut s = Selection::default();
        s.press_cell(1, 0, false, &v);
        s.drag_to(3, 0, &v);
        assert_eq!(s.rows(), BTreeSet::from([1, 4, 0]));
    }

    #[test]
    fn header_clicks_select_ctrl_toggles_and_shift_extends_columns() {
        let order = RowOrder::identity(5);
        let columns = [0, 1, 2, 3];
        let v = view(&order, &columns);
        let mut s = Selection::default();
        s.click_header(1, false, false, &v);
        assert_eq!((s.columns(), s.range()), (BTreeSet::from([1]), Some(CellRange::full_cols(1, 1, 5))));
        s.click_header(3, false, true, &v);
        assert_eq!(s.columns(), BTreeSet::from([1, 2, 3]));
        s.click_header(2, true, false, &v);
        assert_eq!((s.columns(), s.range()), (BTreeSet::from([1, 3]), None));
        assert_eq!(s.counts(&v), (5, 2));
        assert_eq!(*s.bands().1, BTreeSet::from([1, 3]));
    }

    #[test]
    fn gutter_clicks_select_rows_and_focus_the_gutter() {
        let order = RowOrder::identity(6);
        let columns = [0, 1];
        let v = view(&order, &columns);
        let mut s = Selection::default();
        s.click_gutter(1, false, false, &v);
        assert_eq!((s.rows(), s.focus_col), (BTreeSet::from([1]), GUTTER));
        s.click_gutter(4, false, true, &v);
        assert_eq!(s.rows(), BTreeSet::from([1, 2, 3, 4]));
        assert_eq!(s.range(), Some(CellRange::full_rows(1, 4, 2)));
        s.click_gutter(2, true, false, &v);
        assert_eq!(s.rows(), BTreeSet::from([1, 3, 4]));
        assert_eq!(*s.bands().0, BTreeSet::from([1, 3, 4]));
    }

    #[test]
    fn ctrl_shift_clicks_with_a_gap_select_bands_not_a_range() {
        let order = RowOrder::identity(8);
        let columns = [0, 1, 2, 3, 4];
        let v = view(&order, &columns);
        let mut s = Selection::default();
        s.click_gutter(1, false, false, &v);
        s.click_gutter(5, true, false, &v);
        s.click_gutter(6, true, true, &v);
        assert_eq!((s.rows(), s.range()), (BTreeSet::from([1, 5, 6]), None));
        assert_eq!(s.counts(&v), (3, 5));
        s.click_gutter(2, true, true, &v);
        assert_eq!(s.range(), Some(CellRange::full_rows(1, 6, 5)), "the gap filled");

        s.click_header(0, false, false, &v);
        s.click_header(3, true, false, &v);
        s.click_header(4, true, true, &v);
        assert_eq!((s.columns(), s.range()), (BTreeSet::from([0, 3, 4]), None));
        assert_eq!(s.counts(&v), (8, 3));
    }

    #[test]
    fn arrows_move_focus_extend_with_shift_and_stop_at_edges() {
        let order = RowOrder::identity(3);
        let columns = [0, 1];
        let v = view(&order, &columns);
        let mut s = Selection::default();
        s.focus(0, 0);
        assert_eq!(s.arrow_target(Arrow::Up, &v), None);
        assert_eq!(s.arrow_target(Arrow::Left, &v), Some((0, GUTTER)));
        let (row, col) = s.arrow_target(Arrow::Down, &v).unwrap();
        s.move_focus(row, col, true, &v);
        let (row, col) = s.arrow_target(Arrow::Right, &v).unwrap();
        s.move_focus(row, col, true, &v);
        assert_eq!(s.range(), Some(CellRange { r0: 0, r1: 1, c0: 0, c1: 1 }));
        assert_eq!(s.arrow_target(Arrow::Right, &v), None);
        let (row, col) = s.arrow_target(Arrow::Up, &v).unwrap();
        s.move_focus(row, col, false, &v);
        assert!(s.is_empty());
        assert_eq!((s.focus_row, s.focus_col), (Some(0), 1));
    }

    #[test]
    fn the_range_follows_the_selected_rows_and_columns() {
        let columns = [0, 1, 2, 3];
        let mut s = Selection::default();
        let identity = RowOrder::identity(5);
        s.press_cell(1, 1, false, &view(&identity, &columns));
        s.drag_to(2, 2, &view(&identity, &columns));
        let reversed = RowOrder::sorted(vec![4, 3, 2, 1, 0]);
        s.sync(&view(&reversed, &columns));
        assert_eq!(s.range(), Some(CellRange { r0: 2, r1: 3, c0: 1, c1: 2 }), "a sort moves the range with its rows");
        let shuffled = RowOrder::sorted(vec![1, 0, 2, 3, 4]);
        s.sync(&view(&shuffled, &columns));
        assert!(s.is_empty(), "rows split apart drop a cell range");

        s.click_gutter(1, false, false, &view(&identity, &columns));
        s.click_gutter(2, false, true, &view(&identity, &columns));
        s.sync(&view(&shuffled, &columns));
        assert_eq!((s.range(), s.bands().0.clone()), (None, BTreeSet::from([0, 2])));
        assert_eq!(s.counts(&view(&shuffled, &columns)), (2, 4));

        s.click_header(2, false, false, &view(&identity, &columns));
        s.sync(&view(&RowOrder::identity(8), &[0, 2, 3]));
        assert_eq!(s.range(), Some(CellRange::full_cols(1, 1, 8)), "a hidden column and new rows");
        s.click_header(3, true, false, &view(&identity, &columns));
        assert_eq!(s.counts(&view(&identity, &[0, 3])), (5, 1), "hidden columns aren't counted");
    }

    // 2^40 rows would never fit in a set: a range keeps only its ends, and bands are worked out once.
    #[test]
    fn ranges_hold_their_ends_and_bands_are_kept() {
        let order = RowOrder::identity(1 << 40);
        let columns = [0, 1, 2];
        let v = view(&order, &columns);
        let mut s = Selection::default();
        s.select_all(&v);
        s.move_focus((1 << 40) - 2, 2, true, &v);
        assert_eq!(s.counts(&v), ((1 << 40) - 1, 3));
        s.sync(&view(&RowOrder::identity((1 << 40) + 5), &columns));
        assert_eq!(s.range(), Some(CellRange { r0: 0, r1: (1 << 40) - 2, c0: 0, c1: 2 }));

        s.clear();
        s.click_gutter(1, true, false, &v);
        s.click_gutter(3, true, false, &v);
        let first: *const BTreeSet<usize> = s.bands().0;
        assert_eq!((first, s.bands().0.clone()), (s.bands().0 as *const _, BTreeSet::from([1, 3])));
    }

    #[test]
    fn select_all_covers_the_view() {
        let order = RowOrder::identity(4);
        let columns = [2, 0];
        let v = view(&order, &columns);
        let mut s = Selection::default();
        s.select_all(&v);
        assert_eq!(s.range(), Some(CellRange { r0: 0, r1: 3, c0: 0, c1: 1 }));
        assert_eq!(s.columns(), BTreeSet::from([0, 2]));
        let mut empty = Selection::default();
        empty.select_all(&view(&RowOrder::identity(0), &columns));
        assert!(empty.is_empty());
    }
}
