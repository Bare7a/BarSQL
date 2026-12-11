use barsql_sql::display_type;
use gpui_kit::component::menu::{PopupMenu, PopupMenuItem};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme, Disableable, Icon, IconName, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::{COLUMN_TYPES, ImportDialog, Target, fits};
use crate::form::{self, SelectMenu};
use crate::i18n::{count, t, t_with};
use crate::modal;
use crate::tokens::{DIMMED, ICON_XS, RADIUS, TEXT_SM, TEXT_XS};

// Distinct values a column shows beside its name.
const SAMPLES: usize = 3;

impl ImportDialog {
    pub(super) fn columns_step(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(preview) = self.preview.as_ref() else { return modal::scroll_body(modal::body()) };
        let theme = cx.theme().clone();
        let new_table = self.target == Target::New;
        let running = self.running.is_some();
        let mono = theme.mono_font_family.clone();
        let cell = || div().flex_1().min_w_0().px(rems(0.615)).py(rems(0.308));
        let heading =
            |key: &str, cx: &App| cell().text_size(TEXT_XS).text_color(cx.theme().muted_foreground).child(t(cx, key));
        let header = h_flex()
            .bg(theme.secondary)
            .child(heading("import.sourceColumn", cx))
            .child(heading("import.sample", cx))
            .child(heading("import.targetColumn", cx))
            .when(new_table, |el| el.child(heading("import.columnType", cx)));
        let rows: Vec<AnyElement> = preview
            .columns
            .iter()
            .enumerate()
            .map(|(ix, column)| {
                let skipped = self.mapping.get(ix).is_some_and(|input| input.read(cx).value().trim().is_empty());
                let kind = self.column_types.get(ix).cloned().unwrap_or_else(|| "text".into());
                let this = cx.entity().downgrade();
                let picker = form::select(("import-type", ix), t(cx, &format!("import.type.{kind}")), cx)
                    .disabled(running)
                    .select_menu(window, cx, move |mut menu: PopupMenu, _, cx| {
                        for option in COLUMN_TYPES {
                            let this = this.clone();
                            menu = menu.item(
                                PopupMenuItem::new(t(cx, &format!("import.type.{option}")))
                                    .checked(option == kind)
                                    .on_click(move |_, _, cx| {
                                        this.update(cx, |dialog, cx| {
                                            if let Some(slot) = dialog.column_types.get_mut(ix) {
                                                *slot = option.to_string();
                                            }
                                            cx.notify();
                                        })
                                        .ok();
                                    }),
                            );
                        }
                        menu
                    });
                h_flex()
                    .text_size(TEXT_SM)
                    .border_t_1()
                    .border_color(theme.border)
                    .child(
                        cell()
                            .truncate()
                            .font_family(mono.clone())
                            .when(skipped, |el| el.opacity(DIMMED))
                            .child(column.clone()),
                    )
                    .child(
                        cell()
                            .truncate()
                            .font_family(mono.clone())
                            .text_size(TEXT_XS)
                            .text_color(theme.muted_foreground)
                            .when(skipped, |el| el.opacity(DIMMED))
                            .child(samples(&preview.rows, ix)),
                    )
                    .child(cell().child(self.target_cell(ix, running, window, cx)))
                    .when(new_table, |el| el.child(cell().child(picker)))
                    .into_any_element()
            })
            .collect();
        let mapped = t_with(
            cx,
            "import.mapped",
            &[("mapped", &count(cx, self.mapped_count(cx))), ("total", &count(cx, preview.columns.len()))],
        );
        let table = v_flex()
            .flex_none()
            .border_1()
            .border_color(theme.border)
            .rounded(RADIUS)
            .overflow_hidden()
            .child(
                h_flex()
                    .justify_between()
                    .gap(rems(0.615))
                    .px(rems(0.615))
                    .py(rems(0.385))
                    .bg(theme.secondary)
                    .border_b_1()
                    .border_color(theme.border)
                    .child(form::caption(t(cx, "import.columnsHeading"), cx))
                    .child(div().text_size(TEXT_XS).text_color(theme.muted_foreground).child(mapped)),
            )
            .child(header)
            .children(rows);
        modal::scroll_body(modal::body().child(table))
    }

    // Whether column `ix`'s values look like they load where it maps. None when it's skipped, or before the table's
    // columns are known.
    pub(super) fn fit(&self, ix: usize, cx: &App) -> Option<bool> {
        let columns = self.existing_columns()?;
        let value = self.mapping.get(ix)?.read(cx).value().trim().to_string();
        let inferred = self.preview.as_ref()?.inferred_types.get(ix)?;
        (!value.is_empty())
            .then(|| columns.iter().find(|c| c.name == value).is_some_and(|c| fits(inferred, &c.data_type)))
    }

    // Why column `ix` is flagged: the table has no such column, or its values don't look like the column's type.
    fn misfit(&self, ix: usize, cx: &App) -> SharedString {
        let value = self.mapping.get(ix).map(|input| input.read(cx).value().trim().to_string()).unwrap_or_default();
        let column = self.existing_columns().and_then(|columns| columns.iter().find(|c| c.name == value).cloned());
        let inferred = self.preview.as_ref().and_then(|p| p.inferred_types.get(ix).cloned()).unwrap_or_default();
        match column {
            None => t_with(cx, "import.notAColumn", &[("table", &self.existing), ("column", &value)]),
            Some(column) => {
                let kind = t(cx, &format!("import.type.{inferred}"));
                let shown = display_type(self.connection.driver.dialect(), &column.data_type);
                t_with(cx, "import.mismatch", &[("kind", &kind), ("type", &shown)])
            }
        }
    }

    // An existing table's column picker, with a mark for how the values fit. Typed names before its columns load,
    // and for a new table, whose columns they name.
    fn target_cell(&self, ix: usize, running: bool, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(input) = self.mapping.get(ix).cloned() else { return div().into_any_element() };
        let Some(columns) = self.existing_columns() else {
            return form::input(&input, window, cx).disabled(running).into_any_element();
        };
        let value = input.read(cx).value().trim().to_string();
        let label: SharedString = if value.is_empty() { t(cx, "import.skipColumn") } else { value.clone().into() };
        let dialect = self.connection.driver.dialect();
        let this = cx.entity().downgrade();
        let picker = form::select(("import-target", ix), label, cx)
            .debug_selector(move || format!("import-target-{ix}"))
            .disabled(running)
            .select_menu(window, cx, move |mut menu: PopupMenu, _, cx| {
                let pick = |name: String| {
                    let (input, this) = (input.clone(), this.clone());
                    move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                        input.update(cx, |input, cx| input.set_value(name.clone(), window, cx));
                        this.update(cx, |_, cx| cx.notify()).ok();
                    }
                };
                let skip = PopupMenuItem::new(t(cx, "import.skipColumn")).checked(value.is_empty());
                menu = menu.item(skip.on_click(pick(String::new())));
                for column in columns.iter() {
                    let label = format!("{} · {}", column.name, display_type(dialect, &column.data_type));
                    let item = PopupMenuItem::new(label).checked(column.name == value);
                    menu = menu.item(item.on_click(pick(column.name.clone())));
                }
                menu.scrollable(true)
            });
        let theme = cx.theme();
        let mark = self.fit(ix, cx).map(|fits| {
            let (icon, color) =
                if fits { (IconName::Check, theme.success) } else { (IconName::TriangleAlert, theme.warning) };
            let tip = (!fits).then(|| self.misfit(ix, cx));
            div()
                .id(("import-fit", ix))
                .debug_selector(move || format!("import-fit-{ix}"))
                .flex_none()
                .child(Icon::new(icon).size(ICON_XS).text_color(color))
                .when_some(tip, |el, tip| el.tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx)))
        });
        h_flex().gap(rems(0.462)).child(div().flex_1().min_w_0().child(picker)).children(mark).into_any_element()
    }
}

// The column's first few different values that aren't blank.
fn samples(rows: &[Vec<String>], ix: usize) -> String {
    let mut seen: Vec<&str> = Vec::new();
    for value in rows.iter().filter_map(|row| row.get(ix)).map(|value| value.trim()) {
        if !value.is_empty() && !seen.contains(&value) {
            seen.push(value);
            if seen.len() == SAMPLES {
                break;
            }
        }
    }
    seen.join(", ")
}
