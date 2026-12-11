use barsql_app::{ImportProgress, ImportResult};
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::scroll::ScrollbarAxis;
use gpui_kit::component::{ActiveTheme, Icon, StyledExt, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::{ImportDialog, Target, format_key, shape_key};
use crate::form;
use crate::i18n::{I18n, count, t, t_count, t_with};
use crate::modal;
use crate::plan_tree::format_ms;
use crate::scrollbars::HoverScrollbar as _;
use crate::tokens::{ICON_XL, ICON_XS, RADIUS, TEXT_MD, TEXT_SM, TEXT_XS};

impl ImportDialog {
    pub(super) fn run_step(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let body = modal::body();
        let body = match self.result.clone() {
            // A clean run sits in the middle. A list of what failed starts at the top.
            Some(result) if result.errors.is_empty() && result.ignored_keys.is_empty() => {
                body.justify_center().child(self.result_view(&result, cx))
            }
            Some(result) => body.child(self.result_view(&result, cx)),
            None if self.running.is_some() => body.child(self.summary(cx)).child(self.progress_view(cx)),
            None => {
                let empties = self.is_table() && self.target == Target::Existing;
                body.child(self.summary(cx))
                    .when(empties, |el| {
                        el.child(self.option(
                            "import-truncate",
                            ("import.truncate", "import.truncateHint"),
                            self.truncate,
                            |d, v| d.truncate = v,
                            cx,
                        ))
                    })
                    .child(self.option(
                        "import-stop",
                        ("import.stopOnError", "import.stopOnErrorHint"),
                        self.stop_on_error,
                        |d, v| d.stop_on_error = v,
                        cx,
                    ))
                    .when_some(self.error.clone(), |el, error| el.child(form::error(error, cx)))
                    .when_some(self.partial.as_ref().filter(|_| self.error.is_some()), |el, partial| {
                        el.child(form::hint(self.landed(partial, cx), cx).debug_selector(|| "import-partial".into()))
                    })
            }
        };
        modal::scroll_body(body)
    }

    // What a failed run left behind it.
    pub(super) fn landed(&self, partial: &ImportResult, cx: &App) -> SharedString {
        let n = |value: i64| count(cx, value.max(0) as usize);
        match (self.is_table(), partial.inserted, partial.statements) {
            (true, rows, _) if rows > 0 => t_count(cx, "import.partialRows", rows, &[("rows", &n(rows))]),
            (false, _, statements) if statements > 0 => {
                t_count(cx, "import.partialStatements", statements, &[("statements", &n(statements))])
            }
            _ => t(cx, "import.partialNone"),
        }
    }

    // A run option with its hint under the label.
    fn option(
        &self,
        id: &'static str,
        (key, hint): (&str, &str),
        checked: bool,
        set: fn(&mut Self, bool),
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        v_flex().child(self.checkbox(id, key, checked, set, false, cx)).child(form::hint(t(cx, hint), cx).pl(rems(2.)))
    }

    // What the click will do, a line per part.
    fn summary(&self, cx: &App) -> impl IntoElement {
        let theme = cx.theme();
        let line = |label: SharedString, value: String| {
            h_flex()
                .items_start()
                .gap(rems(0.923))
                .child(div().flex_none().w(rems(6.154)).text_color(theme.muted_foreground).child(label))
                .child(div().flex_1().min_w_0().truncate().child(value))
        };
        let name = self.path.rsplit(['/', '\\']).next().unwrap_or(&self.path);
        let read_as = match self.preview.as_ref().and_then(|preview| preview.json_shape) {
            Some(shape) => t(cx, shape_key(shape)),
            None => self.format.map_or_else(Default::default, |format| t(cx, format_key(format))),
        };
        let mut lines = vec![line(t(cx, "import.summaryFile"), format!("{name} · {read_as}"))];
        if self.is_table() {
            let table = self.qualified(&self.target_table(cx));
            let into = match self.target {
                Target::New => format!("{table} · {}", t(cx, "import.summaryNewTable")),
                Target::Existing => table,
            };
            lines.push(line(t(cx, "import.summaryInto"), into));
            let rows = self.preview.as_ref().map_or(0, |preview| preview.total_rows);
            let rows =
                if rows > 0 { count(cx, rows as usize) } else { t(cx, "import.summaryRowsUncounted").to_string() };
            lines.push(line(t(cx, "import.summaryRows"), rows));
            let total = self.preview.as_ref().map_or(0, |preview| preview.columns.len());
            let (mapped, total) = (count(cx, self.mapped_count(cx)), count(cx, total));
            let mapped = t_with(cx, "import.mapped", &[("mapped", &mapped), ("total", &total)]);
            lines.push(line(t(cx, "import.summaryColumns"), mapped.to_string()));
        } else {
            lines.push(line(t(cx, "import.summaryRunsOn"), self.connection.name.clone()));
        }
        let emptied = self.deleting();
        v_flex()
            .debug_selector(|| "import-summary".into())
            .gap(rems(0.615))
            .p(rems(0.923))
            .rounded(RADIUS)
            .border_1()
            .border_color(theme.border)
            .bg(theme.background)
            .text_size(TEXT_SM)
            .children(lines)
            .when(emptied, |el| {
                el.child(
                    h_flex()
                        .debug_selector(|| "import-emptied".into())
                        .gap(rems(0.462))
                        .text_color(theme.danger)
                        .child(Icon::new(Lucide::TriangleAlert).size(ICON_XS))
                        .child(t(cx, "import.summaryEmptied")),
                )
            })
    }

    fn progress_view(&self, cx: &App) -> impl IntoElement {
        let p = self.progress.clone().unwrap_or(ImportProgress {
            total_bytes: self.preview.as_ref().map_or(0, |p| p.total_bytes as i64),
            total_rows: if self.is_table() { self.preview.as_ref().map_or(0, |p| p.total_rows as i64) } else { 0 },
            ..Default::default()
        });
        let n = |value: i64| count(cx, value.max(0) as usize);
        let (label, value, max) = if !self.is_table() {
            (
                t_with(cx, "import.progressStatements", &[("done", &n(p.processed)), ("total", &n(p.total_bytes))]),
                p.processed,
                p.total_bytes,
            )
        } else if p.total_rows > 0 {
            let done = p.processed.min(p.total_rows);
            (
                t_with(cx, "import.progressRowsOf", &[("done", &n(done)), ("total", &n(p.total_rows))]),
                done,
                p.total_rows,
            )
        } else {
            (t_with(cx, "import.progressRows", &[("rows", &n(p.processed))]), p.bytes_read, p.total_bytes)
        };
        form::progress("import-progress", label, if max > 0 { value as f32 / max as f32 } else { 0. }, cx)
    }

    // A headline with where the rows went and how long it took, then what didn't load.
    fn result_view(&self, result: &ImportResult, cx: &App) -> impl IntoElement {
        let theme = cx.theme();
        let n = |value: i64| count(cx, value.max(0) as usize);
        let headline = if self.is_table() {
            t_count(cx, "import.resultRows", result.inserted, &[("rows", &n(result.inserted))])
        } else {
            t_count(cx, "import.resultStatements", result.statements, &[("statements", &n(result.statements))])
        };
        let mut details: Vec<String> = self.loaded_table.iter().map(|table| self.qualified(table)).collect();
        details.push(format_ms(Some(result.duration_ms as f64), cx.global::<I18n>().lang()));
        if result.skipped > 0 {
            details.push(t_count(cx, "import.skipped", result.skipped, &[("skipped", &n(result.skipped))]).to_string());
        }
        let (icon, color) = match result.cancelled || result.skipped > 0 {
            true => (Lucide::CircleAlert, theme.warning),
            false => (Lucide::CircleCheck, theme.success),
        };
        let errors = (!result.errors.is_empty()).then(|| {
            let list = v_flex()
                .id("import-errors")
                .max_h(px(140.))
                .overflow_y_scroll()
                .track_scroll(&self.errors_scroll)
                .px(rems(0.769))
                .py(rems(0.615))
                .font_family(theme.mono_font_family.clone())
                .text_size(TEXT_XS)
                .text_color(theme.muted_foreground)
                .children(result.errors.iter().map(|error| div().child(format!("• {error}"))));
            div()
                .relative()
                .w_full()
                .rounded(RADIUS)
                .border_1()
                .border_color(theme.border)
                .bg(theme.background)
                .child(list)
                .hover_scrollbar(&self.errors_scroll, ScrollbarAxis::Vertical)
        });
        let ignored = (!result.ignored_keys.is_empty()).then(|| {
            form::hint(t_with(cx, "import.ignoredKeys", &[("keys", &result.ignored_keys.join(", "))]), cx)
                .debug_selector(|| "import-ignored-keys".into())
        });
        v_flex()
            .debug_selector(|| "import-result".into())
            .gap(rems(0.923))
            .child(
                v_flex()
                    .items_center()
                    .text_center()
                    .gap(rems(0.462))
                    .pt(rems(1.231))
                    .pb(rems(0.462))
                    .child(Icon::new(icon).size(ICON_XL).text_color(color))
                    .child(div().text_size(TEXT_MD).font_semibold().child(headline))
                    .child(div().text_size(TEXT_SM).text_color(theme.muted_foreground).child(details.join(" · ")))
                    .when(result.cancelled, |el| {
                        el.child(
                            div()
                                .text_size(TEXT_XS)
                                .text_color(theme.muted_foreground)
                                .child(t(cx, "import.cancelledNote")),
                        )
                    }),
            )
            .children(errors)
            .children(ignored)
    }
}
