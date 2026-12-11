use std::sync::Arc;

use barsql_db::{Cell, ColumnMeta, ResultSet};
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::*;

use super::super::copy::{self, Staged};
use super::super::sort::RowOrder;
use super::picker::Picker;
use super::{Editing, Grid, GridEvent, Press, SortState, TableOverlay, Width};
use crate::table_edits::{paste_cells, text_cells};

// Rows this close to the bottom ask for the next page.
const LOAD_MORE_ROWS: f32 = 4.;

impl Grid {
    // Turns on table-view mode. Also called to refresh the staged edits.
    pub fn set_overlay(&mut self, overlay: TableOverlay, cx: &mut Context<Self>) {
        // The row viewer marks key columns and shows staged values, so either changing publishes the row again.
        let republish = self.overlay.as_ref().is_none_or(|old| {
            old.primary != overlay.primary || old.foreign != overlay.foreign || old.staged != overlay.staged
        });
        self.overlay = Some(overlay);
        self.forget_aggregate();
        if republish {
            cx.emit(GridEvent::FocusedRowChanged);
        }
        cx.notify();
    }

    // The status bar's totals read staged values, which its cache doesn't see change.
    fn forget_aggregate(&mut self) {
        *self.aggregate.borrow_mut() = None;
    }

    pub fn set_table_name(&mut self, table: Option<String>) {
        self.table = table;
    }

    pub fn set_dialect(&mut self, dialect: Option<barsql_core::SqlDialect>) {
        self.dialect = dialect;
    }

    pub fn dialect(&self) -> Option<barsql_core::SqlDialect> {
        self.dialect
    }

    pub(super) fn staged(&self) -> Option<Staged> {
        self.overlay.as_ref().map(|overlay| overlay.staged.clone())
    }

    pub(super) fn editable(&self) -> bool {
        self.overlay.as_ref().is_some_and(|overlay| overlay.editable)
    }

    // Stages the flip as the column holds it: 1/0 where it holds numbers, as SQLite does, true/false otherwise.
    pub(super) fn toggle(&mut self, row: usize, column: usize, cx: &mut Context<Self>) {
        if !self.editable() || self.is_deleted(row) || self.locked(row, column) {
            return;
        }
        let Some(on) = copy::flag(self.shown(row, column), &self.set.columns[column].type_name) else { return };
        let digits = match self.set.cell(row, column) {
            Cell::Number(_) => true,
            Cell::Null => self.dialect == Some(barsql_core::SqlDialect::Sqlite),
            _ => false,
        };
        let value = match (on, digits) {
            (true, true) => "0",
            (false, true) => "1",
            (true, false) => "false",
            (false, false) => "true",
        };
        cx.emit(GridEvent::EditCell { row, column, value: Some(value.into()) });
        cx.notify();
    }

    // Space on a boolean.
    pub(super) fn toggle_focused(&mut self, cx: &mut Context<Self>) {
        match self.focused_data_cell() {
            Some((display, row, column)) if self.checkable(display, self.selection.focus_col as usize) => {
                self.toggle(row, column, cx)
            }
            _ => cx.propagate(),
        }
    }

    pub fn shown(&self, row: usize, column: usize) -> Cell<'_> {
        copy::shown(&self.set, self.overlay.as_ref().map(|overlay| &overlay.staged), row, column, self.dialect)
    }

    pub fn is_deleted(&self, row: usize) -> bool {
        self.overlay.as_ref().is_some_and(|overlay| overlay.deleted.contains(&row))
    }

    pub fn is_added(&self, row: usize) -> bool {
        self.overlay.as_ref().is_some_and(|overlay| overlay.added.contains(&row))
    }

    pub(super) fn fixed(&self) -> bool {
        self.overlay.as_ref().is_some_and(|overlay| overlay.fixed)
    }

    pub(super) fn locked(&self, row: usize, column: usize) -> bool {
        self.overlay
            .as_ref()
            .is_some_and(|overlay| overlay.locked.contains(&(row, column)) || overlay.locked_columns.contains(&column))
    }

    pub(super) fn server_sorted(&self) -> bool {
        self.overlay.as_ref().is_some_and(|overlay| !overlay.local)
    }

    // Focuses a cell and scrolls to it, as a click does.
    pub(crate) fn focus_cell(&mut self, row: usize, column: usize, window: &mut Window, cx: &mut Context<Self>) {
        let col = self.columns.iter().position(|&c| c == column).map_or(0, |p| p as isize);
        self.selection.clear();
        self.selection.focus(row, col);
        if let Some(display) = self.order.display_of(row) {
            self.reveal(display, col);
        }
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    // Opens the editor on a cell, as a double-click does, and leaves the focus there.
    pub(crate) fn edit_cell(&mut self, row: usize, column: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_cell(row, column, window, cx);
        self.start_edit(row, column, window, cx);
    }

    // For a replacing page load. Hidden columns and widths survive only if the column names match.
    pub fn reset(&mut self, columns: Arc<[ColumnMeta]>, cx: &mut Context<Self>) {
        let same = columns.len() == self.set.columns.len()
            && columns.iter().zip(self.set.columns.iter()).all(|(a, b)| a.name == b.name);
        let count = columns.len();
        self.swap_rows(ResultSet::new(columns));
        self.order = RowOrder::identity(0);
        self.selection.clear();
        self.numbered = 0;
        let x = if same { self.scroll.position().x } else { px(0.) };
        self.scroll.scroll_to(x, 0.);
        if !same {
            self.press = None;
            self.hidden.clear();
            self.columns = (0..count).collect();
            self.widths = vec![Width::Ch(0); count];
            self.fractions = vec![0; count];
            self.user_sized.clear();
            self.sampled = None;
            self.selection = Default::default();
        }
        // The old focus is gone, even if no rows come to take its place.
        self.publish(cx);
        cx.notify();
    }

    // `removed` holds the dropped rows' old places, ascending. Widths, hidden columns, the sort and the focus stay.
    pub fn replace_set(&mut self, set: ResultSet, removed: &[usize], cx: &mut Context<Self>) {
        let moved =
            |row: usize| removed.binary_search(&row).is_err().then(|| row - removed.partition_point(|&r| r < row));
        // A large result sorts again in the background, so until then the old order goes on, minus the dropped rows.
        if self.sort.column.is_some() {
            let order = (0..self.order.len()).filter_map(|display| self.order.global_at(display).and_then(moved));
            self.order = RowOrder::sorted(order.collect());
        }
        let (focus, col) = (self.selection.focus_row.and_then(moved), self.selection.focus_col);
        self.swap_rows(set);
        self.sync_order(cx);
        self.selection.clear();
        if let Some(row) = focus.filter(|&row| row < self.set.rows()).or_else(|| self.order.global_at(0)) {
            self.selection.focus(row, col);
        }
        self.publish(cx);
        cx.notify();
    }

    // Changes the overlay in place, for a change to a few of a large result's rows. `patch` says whether a staged
    // value changed, which the row viewer shows.
    pub fn patch_overlay(&mut self, patch: impl FnOnce(&mut TableOverlay) -> bool, cx: &mut Context<Self>) {
        if let Some(overlay) = self.overlay.as_mut() {
            if patch(overlay) {
                cx.emit(GridEvent::FocusedRowChanged);
            }
            self.forget_aggregate();
            cx.notify();
        }
    }

    // Back to a plain result, as when its connection now points elsewhere.
    pub fn clear_overlay(&mut self, cx: &mut Context<Self>) {
        self.overlay = None;
        self.forget_data_state();
        cx.emit(GridEvent::FocusedRowChanged);
        cx.notify();
    }

    // What the pointer, the editor and the totals held about the cells. Scroll, widths and the load latch are the
    // callers' call, and `col_x` is rebuilt by every layout.
    fn forget_data_state(&mut self) {
        self.editing = None;
        // A column edge being dragged stays put.
        self.press = self.press.filter(|press| matches!(press, Press::Resize { .. }));
        self.hover = None;
        self.menu_target = None;
        self.forget_aggregate();
    }

    fn swap_rows(&mut self, set: ResultSet) {
        self.forget_data_state();
        self.set = set;
        self.replaced += 1;
        // No row count matches it, so the order is worked out again for the new values.
        self.ordered_for = (SortState::default(), usize::MAX);
        self.sorting = None;
    }

    // Once loading ends, scrolling near the bottom can ask for more again.
    pub fn set_loading(&mut self, loading: bool) {
        if !loading {
            self.load_armed = true;
        }
    }

    pub fn hidden_names(&self) -> Vec<String> {
        self.hidden.iter().filter_map(|&c| self.set.columns.get(c).map(|meta| meta.name.clone())).collect()
    }

    pub fn set_hidden_names(&mut self, names: &[String], cx: &mut Context<Self>) {
        self.hidden = (0..self.set.columns.len()).filter(|&c| names.contains(&self.set.columns[c].name)).collect();
        self.columns = (0..self.set.columns.len()).filter(|c| !self.hidden.contains(c)).collect();
        self.sync_selection();
        cx.notify();
    }

    // Asks for the next page while the last rows are in view, once until the view leaves them or a fetch ends. The
    // pane decides whether there is one.
    pub(super) fn check_load_more(&mut self, cx: &mut Context<Self>) {
        if !self.server_sorted() || self.order.len() == 0 {
            return;
        }
        let content = self.metrics.row_height * self.order.len() as f32;
        let bottom = self.scroll.position().y + self.scroll.viewport().size.height;
        if bottom < content - self.metrics.row_height * LOAD_MORE_ROWS {
            self.load_armed = true;
        } else if self.load_armed {
            self.load_armed = false;
            let grid = cx.entity();
            cx.defer(move |cx| grid.update(cx, |_, cx| cx.emit(GridEvent::LoadMore)));
        }
    }

    // A query result that takes no edits only carries its table's keys, so the keys go on as from a plain result.
    pub(super) fn table_event(&mut self, event: GridEvent, cx: &mut Context<Self>) {
        if self.overlay.as_ref().is_none_or(|overlay| overlay.local && !overlay.editable) {
            cx.propagate();
            return;
        }
        cx.emit(event);
    }

    // (display row, result row, result column)
    fn focused_data_cell(&self) -> Option<(usize, usize, usize)> {
        let row = self.selection.focus_row?;
        let display = self.order.display_of(row)?;
        let column = *self.columns.get(usize::try_from(self.selection.focus_col).ok()?)?;
        Some((display, row, column))
    }

    pub(super) fn enter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Enter in the editor lands here before its own commit, so commit now rather than start a new edit.
        if self.editing.is_some() {
            self.commit_edit(window, cx);
            return;
        }
        if self.editable() {
            if let Some((display, row, column)) = self.focused_data_cell() {
                if self.locked(row, column) {
                    return self.view_focused(cx);
                }
                // A boolean flips, where anything else opens its editor.
                if self.checkable(display, self.selection.focus_col as usize) {
                    return self.toggle(row, column, cx);
                }
                self.selection.clear();
                self.start_edit(row, column, window, cx);
            }
            return;
        }
        self.view_focused(cx);
    }

    // Shift+Enter. In an editable table view the viewer opens as an editor.
    pub(super) fn view_value(&mut self, cx: &mut Context<Self>) {
        match self.focused_data_cell() {
            Some((_, row, column)) if self.editable() && !self.locked(row, column) => {
                cx.emit(GridEvent::EditInViewer { row, column })
            }
            _ => self.view_focused(cx),
        }
    }

    pub(super) fn delete_focused_row(&mut self, cx: &mut Context<Self>) {
        match self.selection.focus_row {
            Some(row) if self.editable() && self.editing.is_none() => cx.emit(GridEvent::ToggleDelete(row)),
            _ => cx.propagate(),
        }
    }

    pub(super) fn null_focused_cell(&mut self, cx: &mut Context<Self>) {
        if !self.editable() || self.editing.is_some() {
            cx.propagate();
            return;
        }
        if let Some((_, row, column)) = self.focused_data_cell()
            && !self.is_deleted(row)
            && !self.locked(row, column)
        {
            cx.emit(GridEvent::EditCell { row, column, value: None });
        }
    }

    // Pastes at the range's top-left or the focused cell. A copy from any grid pastes back exactly, and other
    // text is split into tab- or comma-separated fields.
    pub(super) fn paste(&mut self, cx: &mut Context<Self>) {
        if !self.editable() {
            cx.propagate();
            return;
        }
        let anchor = match self.selection.range() {
            Some(range) => Some((range.r0, range.c0)),
            None => self.focused_data_cell().map(|(display, ..)| (display, self.selection.focus_col as usize)),
        };
        let Some((row, col)) = anchor else { return };
        let item = cx.read_from_clipboard();
        let grid = match item.as_ref().and_then(copy::copied_cells) {
            Some(cells) => cells,
            None => text_cells(&item.and_then(|item| item.text()).unwrap_or_default()),
        };
        let cells: Vec<_> = paste_cells(&grid, row, col, self.order.len(), &self.columns)
            .into_iter()
            .filter_map(|(display, column, value)| Some((self.order.global_at(display)?, column, value)))
            .filter(|&(row, column, _)| !self.locked(row, column))
            .collect();
        if !cells.is_empty() {
            cx.emit(GridEvent::PasteCells(cells));
        }
    }

    pub(super) fn start_edit(&mut self, row: usize, column: usize, window: &mut Window, cx: &mut Context<Self>) {
        let held = self.shown(row, column).display().map(str::to_string);
        // GPUI Kit's one-line input drops line breaks and tabs and reshapes the whole line per key, so text holding
        // one, or longer than the cell shows, is edited in the viewer.
        if held
            .as_deref()
            .is_some_and(|text| text.contains(['\n', '\r', '\t']) || text.chars().nth(super::MAX_CELL_CHARS).is_some())
        {
            return cx.emit(GridEvent::EditInViewer { row, column });
        }
        let picker = self
            .overlay
            .as_ref()
            .and_then(|overlay| overlay.cell_choices.get(&(row, column)).or_else(|| overlay.choices.get(&column)))
            .map(|choices| Picker::new(choices.clone(), held.as_deref()));
        let input = cx.new(|cx| InputState::new(window, cx).default_value(held.unwrap_or_default()));
        let subscription = cx.subscribe_in(&input, window, |grid, input, event: &InputEvent, window, cx| match event {
            // Its own right-click menu took the focus, and the edit carries on once that closes.
            InputEvent::Blur if input.read(cx).has_selection_focus(window, cx) => {}
            InputEvent::PressEnter { .. } => grid.commit_edit(window, cx),
            InputEvent::Blur => grid.blur_edit(window, cx),
            InputEvent::Change => grid.narrow_choices(cx),
            _ => {}
        });
        // A picker's text narrows its values, so the first key typed replaces it.
        let replace = picker.is_some();
        input.update(cx, |state, cx| {
            let end = state.value().len();
            state.set_selected_range(if replace { 0 } else { end }..end, cx);
            state.focus(window, cx);
        });
        if let Some(display) = self.order.display_of(row) {
            let col = self.columns.iter().position(|&c| c == column).map_or(0, |p| p as isize);
            self.reveal(display, col);
        }
        let opened = (
            input.read(cx).value().to_string(),
            picker.as_ref().is_some_and(Picker::takes_text),
            picker.as_ref().and_then(Picker::highlighted),
        );
        self.editing = Some(Editing { row, column, input, picker, opened, _subscription: subscription });
        cx.notify();
    }

    // Tab and Shift+Tab. Checkboxes take Space instead, so they're passed over.
    pub(super) fn step_edit(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editing) = &self.editing else { return };
        let (row, column) = (editing.row, editing.column);
        let typed = |&c: &usize| {
            !self.locked(row, c) && copy::flag(self.shown(row, c), &self.set.columns[c].type_name).is_none()
        };
        let next = self.columns.iter().position(|&c| c == column).and_then(|at| match forward {
            true => self.columns[at + 1..].iter().find(|c| typed(c)).copied(),
            false => self.columns[..at].iter().rev().find(|c| typed(c)).copied(),
        });
        self.commit_edit(window, cx);
        if let Some(next) = next {
            self.edit_cell(row, next, window, cx);
        }
    }

    // Enter: a picker takes its highlighted value, and a blank editor stages NULL. An untouched editor stages nothing.
    pub(super) fn commit_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editing) = &self.editing else { return };
        // An open list stops taking text once the arrows pick from it.
        let (_, took_text, highlighted) = &editing.opened;
        let kept =
            editing.picker.as_ref().is_none_or(|p| p.takes_text() || (!took_text && p.highlighted() == *highlighted));
        if kept && editing.input.read(cx).value().as_ref() == editing.opened.0 {
            return self.finish_edit(None, window, cx);
        }
        let value = match editing.picker.as_ref().filter(|picker| !picker.takes_text()).and_then(Picker::highlighted) {
            Some(value) => value,
            None => Some(editing.input.read(cx).value().to_string()).filter(|text| !text.is_empty()),
        };
        self.finish_edit(Some(value), window, cx);
    }

    // A click away commits a plain editor's text, but a picker's only when it names one of the values.
    fn blur_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editing) = &self.editing else { return };
        let Some(picker) = editing.picker.as_ref().filter(|picker| !picker.takes_text()) else {
            return self.commit_edit(window, cx);
        };
        let named = picker.named(&editing.input.read(cx).value());
        self.finish_edit(named.map(Some), window, cx);
    }

    pub(super) fn pick_choice(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let value = self.editing.as_ref().and_then(|editing| editing.picker.as_ref()?.value(ix));
        self.finish_edit(value, window, cx);
    }

    pub(super) fn cancel_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.finish_edit(None, window, cx);
    }

    // Stages `value`, if there is one, and gives the grid its focus back unless a click took it elsewhere.
    fn finish_edit(&mut self, value: Option<Option<String>>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editing) = self.editing.take() else { return };
        let elsewhere = window.focused(cx).is_some_and(|focused| {
            focused != editing.input.read(cx).focus_handle(cx) && !self.focus_handle.contains(&focused, window)
        });
        if !elsewhere {
            window.focus(&self.focus_handle, cx);
        }
        if let Some(value) = value {
            cx.emit(GridEvent::EditCell { row: editing.row, column: editing.column, value });
        }
        cx.notify();
    }

    // Relative to the grid, not the window.
    pub(super) fn editor_bounds(&self) -> Option<(Entity<InputState>, Bounds<Pixels>)> {
        let editing = self.editing.as_ref()?;
        let display = self.order.display_of(editing.row)?;
        let col = self.columns.iter().position(|&c| c == editing.column)?;
        let m = &self.metrics;
        let scroll = self.scroll.position();
        let origin =
            point(m.gutter_width + self.col_x[col] - scroll.x, self.row_top(display) - self.scroll.grid().top());
        let size = size(self.col_x[col + 1] - self.col_x[col], m.row_height);
        Some((editing.input.clone(), Bounds::new(origin, size)))
    }
}
