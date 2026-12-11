use barsql_io::EXPORT_FORMATS;
use gpui_kit::component::input::{Copy, SelectAll};
use gpui_kit::component::menu::{PopupMenu, PopupMenuItem};
use gpui_kit::*;

use super::super::range::CellCoord;
use super::super::selection::{GUTTER, View};
use super::{ClearSelection, Grid, GridEvent, SetNull, Target, ToggleDeleteRow, ViewCell, ViewCellValue, Zone};
use crate::grid::format_label;
use crate::i18n::{t, t_count, t_with};
use crate::toast;

type Handler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

fn on(grid: &Entity<Grid>, f: impl Fn(&mut Grid, &mut Window, &mut Context<Grid>) + 'static) -> Handler {
    let grid = grid.clone();
    Box::new(move |_, window, cx| grid.update(cx, |grid, cx| f(grid, window, cx)))
}

fn emit(grid: &Entity<Grid>, event: impl Fn() -> GridEvent + 'static) -> Handler {
    on(grid, move |_, _, cx| cx.emit(event()))
}

// For items naming rows by index, which a reload since the menu opened points at other records.
fn emit_rows(grid: &Entity<Grid>, cx: &App, event: impl Fn() -> GridEvent + 'static) -> Handler {
    let generation = grid.read(cx).generation();
    on(grid, move |grid, _, cx| {
        if grid.generation() == generation {
            cx.emit(event())
        }
    })
}

fn item(label: impl Into<SharedString>, handler: Handler) -> PopupMenuItem {
    PopupMenuItem::new(label).on_click(handler)
}

impl Grid {
    // A right-click selects what it lands on unless the selection already holds it, as in a spreadsheet, so the menu
    // acts on what was clicked.
    pub(super) fn right_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus_handle, cx);
        let target = self.hit(event.position);
        self.menu_target = target;
        let view = View { order: &self.order, columns: &self.columns };
        match target {
            Some(Target::Cell { row, col } | Target::Jump { row, col } | Target::Check { row, col })
                if !self.selection.covers(row, col, &view) =>
            {
                // As a left click does: the cell takes the focus and any selection goes.
                self.selection.press_cell(row, col, false, &view);
                self.selection.release(Some(CellCoord { row, col }));
            }
            Some(Target::Gutter { row }) => {
                let Some(global) = view.order.global_at(row).filter(|&g| !self.selection.covers_row(g)) else { return };
                self.selection.click_gutter(global, false, false, &view);
            }
            Some(Target::Header { col, .. }) if !self.selection.covers_column(self.columns[col]) => {
                self.selection.click_header(self.columns[col], false, false, &view);
            }
            _ => return,
        }
        self.publish(cx);
        cx.notify();
    }

    // For Shift+F10: the rows menu on whole rows or the gutter, the column menu on whole columns, else the cell menu.
    pub(super) fn keyboard_menu_target(&self) -> Option<Target> {
        let s = &self.selection;
        if !s.has_columns() && (s.has_rows() || s.focus_col == GUTTER) {
            let row = s.focus_row.and_then(|row| self.order.display_of(row)).unwrap_or(0);
            return Some(Target::Gutter { row });
        }
        if s.has_rows() || !s.has_columns() {
            return None;
        }
        let selected = |col: &usize| self.columns.get(*col).is_some_and(|&column| s.has_column(column));
        let focused = usize::try_from(s.focus_col).ok().filter(selected);
        let col = focused.or_else(|| (0..self.columns.len()).find(selected))?;
        Some(Target::Header { col, zone: Zone::Title })
    }

    // The right-clicked cell, which may sit anywhere in the selection, else the focused one. Result row and column.
    fn menu_cell(&self) -> Option<(usize, usize)> {
        match self.menu_target {
            Some(Target::Cell { row, col } | Target::Jump { row, col } | Target::Check { row, col }) => {
                Some((self.order.global_at(row)?, *self.columns.get(col)?))
            }
            _ => self.focused_cell(),
        }
    }

    pub(super) fn menu(
        grid: &WeakEntity<Self>,
        menu: PopupMenu,
        window: &mut Window,
        cx: &mut Context<PopupMenu>,
    ) -> PopupMenu {
        let Some(grid) = grid.upgrade() else { return menu };
        // Shortcuts show as the grid has them.
        let menu = menu.action_context(grid.read(cx).focus_handle.clone());
        match grid.read(cx).menu_target {
            Some(Target::Header { col, .. }) => Self::column_menu(&grid, col, menu, window, cx),
            Some(Target::Gutter { .. }) => Self::rows_menu(&grid, menu, window, cx),
            _ => Self::cell_menu(&grid, menu, window, cx),
        }
    }

    // Copy, Copy as and Export, on whatever the selection or the focused cell is.
    fn copy_items(grid: &Entity<Self>, menu: PopupMenu, window: &mut Window, cx: &mut Context<PopupMenu>) -> PopupMenu {
        let formats = grid.clone();
        menu.item(
            item(t(cx, "common.copy"), on(grid, |grid, window, cx| grid.copy(true, window, cx))).action(Box::new(Copy)),
        )
        .submenu(t(cx, "grid.copyAs"), window, cx, move |menu, _, cx| {
            EXPORT_FORMATS.into_iter().fold(menu, |menu, format| {
                menu.item(item(
                    format_label(format, cx),
                    on(&formats, move |grid, window, cx| grid.copy_as(format, window, cx)),
                ))
            })
        })
        .item(item(t(cx, "results.contextExportAs"), emit(grid, || GridEvent::Export)))
    }

    fn selection_items(grid: &Entity<Self>, menu: PopupMenu, cx: &App) -> PopupMenu {
        let empty = grid.read(cx).selection.is_empty();
        menu.separator()
            .item(
                item(t(cx, "grid.selectAll"), on(grid, |grid, _, cx| grid.select_all(cx))).action(Box::new(SelectAll)),
            )
            .item(
                item(t(cx, "results.contextClearSelection"), on(grid, |grid, _, cx| grid.clear_selection(cx)))
                    .action(Box::new(ClearSelection))
                    .disabled(empty),
            )
    }

    fn cell_menu(grid: &Entity<Self>, menu: PopupMenu, window: &mut Window, cx: &mut Context<PopupMenu>) -> PopupMenu {
        let menu = Self::copy_items(grid, menu, window, cx).separator();
        let this = grid.read(cx);
        let Some((row, column)) = this.menu_cell() else { return Self::selection_items(grid, menu, cx) };
        let emit =
            |grid: &Entity<Self>, event: fn(usize, usize) -> GridEvent| emit_rows(grid, cx, move || event(row, column));
        let view_cell = |row, column| GridEvent::ViewCell { row, column };
        let Some(overlay) = this.overlay.clone() else {
            let view = item(t(cx, "results.contextViewCell"), emit(grid, view_cell));
            return Self::selection_items(grid, menu.item(view.action(Box::new(ViewCell))), cx);
        };
        let null = this.shown(row, column).is_null();
        let deleted = this.is_deleted(row);
        let locked = deleted || this.locked(row, column);
        let menu = if overlay.editable && !locked {
            menu.item(
                item(t(cx, "tableView.contextEdit"), emit(grid, |row, column| GridEvent::EditInViewer { row, column }))
                    .action(Box::new(ViewCellValue)),
            )
        } else {
            menu.item(item(t(cx, "results.contextViewCell"), emit(grid, view_cell)).action(Box::new(ViewCell)))
        };
        let menu = match overlay.foreign.get(&column) {
            Some(table) => menu.item(
                item(
                    t_with(cx, "tableView.viewForeignKey", &[("table", table)]),
                    emit(grid, |row, column| GridEvent::OpenForeignKey { row, column }),
                )
                .disabled(null),
            ),
            None => menu,
        };
        let menu = match overlay.fixed || overlay.local {
            true => menu,
            false => menu
                .item(item(t(cx, "grid.filterByValue"), emit(grid, |row, column| GridEvent::FilterBy { row, column }))),
        };
        if !overlay.editable {
            return Self::selection_items(grid, menu, cx);
        }
        let staged = overlay.staged.contains_key(&(row, column));
        let generation = this.generation();
        let restore = on(grid, move |grid, _, cx| {
            if grid.generation() == generation {
                let value = grid.set.display(row, column).map(str::to_string);
                cx.emit(GridEvent::EditCell { row, column, value });
            }
        });
        let delete_key = if deleted { "tableView.undeleteRow" } else { "tableView.deleteRow" };
        let menu = menu
            .separator()
            .item(
                item(
                    t(cx, "tableView.contextSetNull"),
                    emit(grid, |row, column| GridEvent::EditCell { row, column, value: None }),
                )
                .action(Box::new(SetNull))
                .disabled(null || locked),
            )
            .item(item(t(cx, "tableView.contextRestore"), restore).disabled(!staged))
            .separator()
            .item(
                item(t(cx, delete_key), emit(grid, |row, _| GridEvent::ToggleDelete(row)))
                    .action(Box::new(ToggleDeleteRow)),
            );
        Self::selection_items(grid, menu, cx)
    }

    // On the row numbers: the selected rows.
    fn rows_menu(grid: &Entity<Self>, menu: PopupMenu, window: &mut Window, cx: &mut Context<PopupMenu>) -> PopupMenu {
        let menu = Self::copy_items(grid, menu, window, cx);
        let this = grid.read(cx);
        let editable = this.overlay.as_ref().is_some_and(|overlay| overlay.editable);
        let rows = this.selection.rows_in_order(&this.view()).unwrap_or_default();
        if !editable || rows.is_empty() {
            return Self::selection_items(grid, menu, cx);
        }
        let unmark = rows.iter().all(|&row| this.is_deleted(row));
        let key = if unmark { "tableView.unmarkRows" } else { "tableView.markRows" };
        let label = t_count(cx, key, rows.len() as i64, &[]);
        let menu = menu.separator().item(
            item(label, emit_rows(grid, cx, move || GridEvent::DeleteRows(rows.clone())))
                .action(Box::new(ToggleDeleteRow)),
        );
        Self::selection_items(grid, menu, cx)
    }

    // On a header: sorting, copying and showing that column.
    fn column_menu(
        grid: &Entity<Self>,
        col: usize,
        menu: PopupMenu,
        window: &mut Window,
        cx: &mut Context<PopupMenu>,
    ) -> PopupMenu {
        let this = grid.read(cx);
        let Some(&column) = this.columns.get(col) else { return menu };
        let name = this.set.columns[column].name.clone();
        let sorted = match this.overlay.as_ref().filter(|overlay| !overlay.local) {
            Some(overlay) => overlay.sort,
            None => this.sort.column.map(|c| (c, this.sort.desc)),
        };
        let any_hidden = this.hidden_count() > 0;
        let sort = |grid: &Entity<Self>, to: Option<(usize, bool)>| {
            on(grid, move |grid, _, cx| match grid.server_sorted() {
                true => cx.emit(GridEvent::SortTo(to)),
                false => grid.sort_to(to, cx),
            })
        };
        let menu = match this.fixed() {
            true => menu,
            false => menu
                .item(
                    item(t(cx, "grid.sortAscending"), sort(grid, Some((column, false))))
                        .checked(sorted == Some((column, false))),
                )
                .item(
                    item(t(cx, "grid.sortDescending"), sort(grid, Some((column, true))))
                        .checked(sorted == Some((column, true))),
                )
                .item(item(t(cx, "grid.clearSort"), sort(grid, None)).disabled(sorted.is_none()))
                .separator(),
        };
        let menu = Self::copy_items(grid, menu, window, cx)
            .item(item(
                t(cx, "grid.copyColumnName"),
                on(grid, move |grid, _, cx| {
                    grid.copies += 1;
                    cx.write_to_clipboard(ClipboardItem::new_string(name.clone()));
                    toast::success(t(cx, "toast.copiedClipboard"), cx);
                }),
            ))
            .separator()
            .item(item(t(cx, "grid.hideColumn"), on(grid, move |grid, _, cx| grid.toggle_column(column, cx))))
            .item(
                item(t(cx, "grid.showAllColumns"), on(grid, |grid, _, cx| grid.show_all_columns(cx)))
                    .disabled(!any_hidden),
            )
            .item(item(t(cx, "results.fitColumns"), on(grid, |grid, _, cx| grid.fit_columns(cx))));
        Self::selection_items(grid, menu, cx)
    }
}
