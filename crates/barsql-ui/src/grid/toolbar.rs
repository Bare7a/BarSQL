use std::cell::RefCell;
use std::rc::Rc;

use barsql_io::{EXPORT_FORMATS, ExportFormat};
use barsql_sql::display_type;
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::menu::{DropdownMenu, PopupMenu, PopupMenuItem};
use gpui_kit::component::popover::Popover;
use gpui_kit::component::scroll::ScrollbarAxis;
use gpui_kit::component::{ActiveTheme, Disableable, Icon, IconName, Selectable, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::view::{Grid, GridEvent};
use super::{copy_format, set_copy_format};
use crate::form::{self, ToolButton};
use crate::i18n::{t, t_with};
use crate::scrollbars::HoverScrollbar as _;
use crate::tokens::{ICON_SM, ICON_XS, TEXT_SM};

const PAD_REM: f32 = 0.462;
// Above its bottom border. The Databases list's header matches it, so the lines under a table view's toolbar and the
// header meet.
pub const TOOLBAR_REM: f32 = form::TOOL_REM + 2. * PAD_REM;

// What a toolbar's row count lines up with.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CountAlign {
    // A table view's filter above: the icon under its funnel, the count under its text.
    UnderFilter,
    // Nothing above: the icon as far in from the left as the last button is from the right.
    Edge,
}

// Under a filter it moves left to the funnel's rounded corner, which reaches 1/24 of an icon past this frame. Icons
// snap to device pixels, so the move is in whole ones.
#[derive(IntoElement)]
struct CountIcon(CountAlign);

impl RenderOnce for CountIcon {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let shift = match self.0 {
            CountAlign::UnderFilter => {
                let scale = window.scale_factor();
                px((ICON_SM.to_pixels(window.rem_size()) / px(24.) * scale).round() / scale)
            }
            CountAlign::Edge => px(0.),
        };
        Icon::new(Lucide::Rows3)
            .size(ICON_SM)
            .text_color(cx.theme().muted_foreground)
            .ml(-shift)
            .mr(form::ICON_GAP + shift)
    }
}

pub fn format_label(format: ExportFormat, cx: &App) -> SharedString {
    let key = match format {
        ExportFormat::Text => "export.formatText",
        ExportFormat::Csv => "export.formatCsv",
        ExportFormat::Json => "export.formatJson",
        ExportFormat::Markdown => "export.formatMarkdown",
        ExportFormat::Sql => "export.formatSql",
    };
    t(cx, key)
}

// `action` follows the row count, like a table view's Count. `extra` goes first among the buttons, like the results'
// chart toggle. Without `grid_tools`, as under a chart, only Export follows it.
pub fn toolbar(
    grid: &Entity<Grid>,
    meta: SharedString,
    action: Option<AnyElement>,
    extra: Option<AnyElement>,
    grid_tools: bool,
    align: CountAlign,
    cx: &mut App,
) -> impl IntoElement {
    let theme = cx.theme();
    let (muted, accent, border) = (theme.muted_foreground, theme.primary, theme.border);
    let state = grid.read(cx);
    let (selected_rows, selected_cols) = state.selection_counts();
    let count = (selected_rows > 0 && selected_cols > 0 && (selected_rows > 1 || selected_cols > 1)).then(|| {
        let (rows, cols) = (selected_rows.to_string(), selected_cols.to_string());
        format!(" · {}", t_with(cx, "tableView.selectionCells", &[("rows", &rows), ("cols", &cols)]))
    });
    let export = grid.clone();
    let under_filter = align == CountAlign::UnderFilter;
    h_flex()
        .flex_none()
        .px(rems(0.769))
        .py(rems(PAD_REM))
        .gap(rems(0.615))
        .justify_between()
        .border_b_1()
        .border_color(border)
        .text_size(TEXT_SM)
        .text_color(muted)
        .child(
            h_flex()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .when(under_filter, |el| el.pl(form::ICON_INSET))
                .child(CountIcon(align))
                .child(
                    div()
                        .debug_selector(|| "results-meta".into())
                        .when(under_filter, |el| el.ml(form::DIGIT_NUDGE))
                        .child(meta),
                )
                .children(count.map(|count| div().text_color(accent).child(count)))
                .children(action),
        )
        .child(
            h_flex()
                .flex_none()
                .gap(rems(0.462))
                .children(extra)
                .when(grid_tools, |el| el.children(grid_tools_buttons(grid, cx)))
                .child(
                    Button::new("export-results")
                        .debug_selector(|| "export-results".into())
                        .tool(Icon::new(Lucide::Download), ICON_XS, t(cx, "results.export"))
                        .tooltip(t(cx, "tooltip.exportOptions"))
                        .on_click(move |_, _, cx| export.update(cx, |_, cx| cx.emit(GridEvent::Export))),
                ),
        )
}

// Fit columns, the column picker, then Copy with its format.
fn grid_tools_buttons(grid: &Entity<Grid>, cx: &mut App) -> Vec<AnyElement> {
    let fit = grid.clone();
    vec![
        Button::new("fit-columns")
            .tool(Icon::new(Lucide::Columns3), ICON_XS, t(cx, "results.fitColumns"))
            .tooltip(t(cx, "tooltip.fitColumns"))
            .on_click(move |_, _, cx| fit.update(cx, |grid, cx| grid.fit_columns(cx)))
            .into_any_element(),
        column_picker(grid, cx).into_any_element(),
        copy_button(grid, cx),
    ]
}

// "Copy as CSV", with a caret for the format, which exports start from too. One split button, so the format
// reads as Copy's.
fn copy_button(grid: &Entity<Grid>, cx: &mut App) -> AnyElement {
    let format = copy_format(cx);
    let copy = grid.clone();
    let formats = grid.downgrade();
    let label = t_with(cx, "results.copyAs", &[("format", &format_label(format, cx))]);
    h_flex()
        .child(
            Button::new("copy-results")
                .debug_selector(|| "copy-results".into())
                .tool(Icon::new(Lucide::ClipboardCopy), ICON_XS, label)
                .tooltip(t(cx, "tooltip.copyResults"))
                .rounded_tr(px(0.))
                .rounded_br(px(0.))
                .on_click(move |_, window, cx| copy.update(cx, |grid, cx| grid.copy(false, window, cx))),
        )
        .child(
            Button::new("copy-format")
                .debug_selector(|| "copy-format".into())
                .tool_icon(Icon::new(IconName::ChevronDown), ICON_XS)
                .px(rems(0.308))
                .rounded_tl(px(0.))
                .rounded_bl(px(0.))
                .border_l_0()
                .tooltip(t(cx, "tooltip.copyFormat"))
                .dropdown_menu(move |mut menu: PopupMenu, _, cx| {
                    for option in EXPORT_FORMATS {
                        let formats = formats.clone();
                        menu =
                            menu.item(PopupMenuItem::new(format_label(option, cx)).checked(option == format).on_click(
                                move |_, _, cx| {
                                    set_copy_format(option, cx);
                                    formats.update(cx, |_, cx| cx.notify()).ok();
                                },
                            ));
                    }
                    menu
                }),
        )
        .into_any_element()
}

fn column_picker(grid: &Entity<Grid>, cx: &mut App) -> impl IntoElement {
    let state = grid.read(cx);
    let total = state.set().columns.len();
    let visible = total - state.hidden_count();
    let open = state.picker_open;
    let label = format!("{} ({visible}/{total})", t(cx, "common.columns"));
    let this = grid.downgrade();
    let grid = grid.clone();
    Popover::new("column-picker")
        .p_0()
        .trigger(
            Button::new("column-picker-button")
                .debug_selector(|| "column-picker-button".into())
                .tool(Icon::new(Lucide::Columns3), ICON_XS, label)
                .selected(open)
                .tooltip(t(cx, "tooltip.showHideColumns")),
        )
        .open(open)
        .on_open_change(move |open, _, cx| {
            this.update(cx, |grid, cx| {
                grid.picker_open = *open;
                cx.notify();
            })
            .ok();
        })
        .content(move |_, window, cx| {
            let state = grid.read(cx);
            let dialect = state.dialect();
            let columns = &state.set().columns;
            let (hidden, total) = (state.hidden_count(), columns.len());
            // The list is as wide as this row, the longest by characters.
            let widest = (0..total).max_by_key(|&ix| {
                columns[ix].name.chars().count() + display_type(dialect, &columns[ix].type_name).chars().count()
            });
            let scroll = UniformListScrollHandle(Rc::new(RefCell::new(UniformListScrollState {
                base_handle: state.picker_scroll.clone(),
                ..Default::default()
            })));
            // About 13 rows, or half the window when that is shorter.
            let list_height = (window.viewport_size().height * 0.5).min(window.rem_size() * 24.615);
            // Layout snaps each length to device pixels, halves down, so the list is as tall as its rows were.
            let (rem, scale) = (window.rem_size() / px(1.), window.scale_factor());
            let snap = |r: f32| px((rem * r * scale - 0.5).ceil() / scale);
            let list_height = list_height.min(snap(1.846) * total as f32 + snap(0.308) * 2.);
            let (show, hide, list) = (grid.clone(), grid.clone(), grid.clone());
            let border = cx.theme().border;
            let rows = uniform_list("column-picker-list", total, move |range, _, cx| {
                let cx: &App = cx;
                let state = list.read(cx);
                let dialect = state.dialect();
                range
                    .map(|ix| {
                        let meta = &state.set().columns[ix];
                        let type_name = display_type(dialect, &meta.type_name);
                        column_row(&list, ix, meta.name.clone(), type_name, !state.is_hidden(ix), cx)
                    })
                    .collect::<Vec<_>>()
            })
            .with_width_from_item(widest)
            .h(list_height)
            .track_scroll(&scroll)
            .p(rems(0.308));
            v_flex()
                .min_w(rems(15.385))
                .max_w(rems(24.615))
                .text_size(TEXT_SM)
                // Two equal halves with a rule between them.
                .child(
                    h_flex()
                        .p(rems(0.308))
                        .border_b_1()
                        .border_color(border)
                        .child(
                            Button::new("columns-show-all")
                                .debug_selector(|| "columns-show-all".into())
                                .ghost()
                                .flex_1()
                                .disabled(hidden == 0)
                                .tool(Icon::new(Lucide::Eye), ICON_XS, t(cx, "common.showAll"))
                                .on_click(move |_, _, cx| show.update(cx, |grid, cx| grid.show_all_columns(cx))),
                        )
                        .child(div().flex_none().w(px(1.)).h(rems(1.231)).mx(rems(0.308)).bg(border))
                        .child(
                            Button::new("columns-hide-all")
                                .debug_selector(|| "columns-hide-all".into())
                                .ghost()
                                .flex_1()
                                .disabled(hidden == total)
                                .tool(Icon::new(Lucide::EyeOff), ICON_XS, t(cx, "common.hideAll"))
                                .on_click(move |_, _, cx| hide.update(cx, |grid, cx| grid.hide_all_columns(cx))),
                        ),
                )
                .child(div().relative().child(rows).hover_scrollbar(&scroll, ScrollbarAxis::Vertical))
        })
}

// Hidden columns keep an empty box and a dimmed name.
fn column_row(
    grid: &Entity<Grid>,
    ix: usize,
    name: String,
    type_name: String,
    visible: bool,
    cx: &App,
) -> Stateful<Div> {
    let theme = cx.theme();
    let (on, muted) = (visible.then_some(theme.primary), theme.muted_foreground);
    let grid = grid.clone();
    form::pick_row(format!("column-picker-item-{ix}").into(), on, true, name, type_name, cx)
        .w_full()
        .debug_selector(move || format!("column-picker-item-{ix}"))
        .when(!visible, |row| row.text_color(muted))
        .on_click(move |_, _, cx| grid.update(cx, |grid, cx| grid.toggle_column(ix, cx)))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use barsql_db::ColumnMeta;
    use gpui_kit::component::{Root, v_flex};
    use gpui_kit::{
        AppContext as _, Context, Entity, IntoElement, Modifiers, ParentElement as _, Render, Styled as _,
        TestAppContext, VisualTestContext, Window,
    };

    use super::{CountAlign, Grid, toolbar};
    use crate::test_support::Env;

    struct Bar(Entity<Grid>);

    impl Render for Bar {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            v_flex().size_full().child(toolbar(&self.0, "".into(), None, None, true, CountAlign::Edge, cx))
        }
    }

    #[gpui_kit::test]
    fn the_column_picker_builds_only_the_rows_it_shows(cx: &mut TestAppContext) {
        let _env = Env::new(cx);
        let columns: Arc<[ColumnMeta]> = (0..500)
            .map(|ix| ColumnMeta { name: format!("c{ix}"), type_name: "TEXT".into(), ..Default::default() })
            .collect();
        let grid = cx.new(|cx| Grid::new(columns, cx));
        let view = grid.clone();
        let window = cx.add_window(move |window, cx| {
            let bar = cx.new(|_| Bar(view));
            Root::new(bar, window, cx)
        });
        let cx = VisualTestContext::from_window(window.into(), cx).into_mut();
        grid.update(cx, |grid, cx| {
            grid.picker_open = true;
            cx.notify();
        });
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert!(cx.debug_bounds("columns-show-all").is_some(), "the picker is open");
        let built = (0..500).filter(|ix| cx.debug_bounds(format!("column-picker-item-{ix}").leak()).is_some()).count();
        assert!(built > 0 && built < 40, "{built} rows built");
        let first = cx.debug_bounds("column-picker-item-0").expect("the first row shows");
        grid.read_with(cx, |grid, _| {
            grid.picker_scroll.set_offset(gpui_kit::point(gpui_kit::px(0.), gpui_kit::px(-1e6)))
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert!(cx.debug_bounds("column-picker-item-499").is_some(), "the last row scrolls into view");
        grid.read_with(cx, |grid, _| grid.picker_scroll.set_offset(Default::default()));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.simulate_click(first.center(), Modifiers::default());
        assert!(grid.read_with(cx, |grid, _| grid.is_hidden(0)), "a click still toggles its column");
    }
}
