use barsql_app::{FileFormat, ImportPreview};
use barsql_io::json_import::SAMPLE_ROWS;
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::menu::{PopupMenu, PopupMenuItem};
use gpui_kit::component::scroll::ScrollbarAxis;
use gpui_kit::component::{ActiveTheme, Disableable, Icon, StyledExt, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::{ImportDialog, shape_key};
use crate::form::{self, SelectMenu};
use crate::i18n::{count, t, t_count, t_with};
use crate::modal;
use crate::scrollbars::HoverScrollbar as _;
use crate::tokens::{ICON_XS, RADIUS, TEXT_SM, TEXT_XS};

const DELIMITERS: [(&str, &str); 5] = [
    ("", "import.delimiterAuto"),
    (",", "import.delimiterComma"),
    (";", "import.delimiterSemicolon"),
    ("\t", "import.delimiterTab"),
    ("|", "import.delimiterPipe"),
];
// Enough to check how the file reads.
const GRID_ROWS: usize = 50;
const GRID_COLUMN_REM: f32 = 9.231;

impl ImportDialog {
    // The options stay put and the rows scroll under them.
    pub(super) fn preview_step(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let options: AnyElement = match self.format {
            Some(FileFormat::Json) => self.json_facts(cx).into_any_element(),
            _ => self.csv_options(window, cx).into_any_element(),
        };
        let theme = cx.theme().clone();
        let not_utf8 = self.preview.as_ref().is_some_and(|preview| preview.not_utf8);
        let rows: AnyElement = if self.previewing {
            form::loading_state(t(cx, "import.reading"), cx).into_any_element()
        } else if let Some(error) = &self.preview_error {
            form::error(error.clone(), cx).into_any_element()
        } else if let Some(preview) = &self.preview {
            self.grid(preview, cx).into_any_element()
        } else {
            div().into_any_element()
        };
        modal::body()
            .flex_1()
            .min_h_0()
            .child(options)
            .when(not_utf8, |el| {
                el.child(
                    form::alert(theme.warning)
                        .debug_selector(|| "import-not-utf8".into())
                        .flex_none()
                        .text_color(theme.warning)
                        .child(t(cx, "import.notUtf8")),
                )
            })
            .child(rows)
    }

    fn csv_options(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let running = self.running.is_some();
        let this = cx.entity().downgrade();
        let current = self.delimiter;
        let label = DELIMITERS.iter().find(|(value, _)| *value == current).map_or("", |(_, key)| key);
        let delimiter = form::select("import-delimiter", t(cx, label), cx)
            .debug_selector(|| "import-delimiter".into())
            .disabled(running)
            .select_menu(window, cx, move |mut menu: PopupMenu, _, cx| {
                for (value, key) in DELIMITERS {
                    let this = this.clone();
                    menu = menu.item(PopupMenuItem::new(t(cx, key)).checked(value == current).on_click(
                        move |_, window, cx| {
                            this.update(cx, |dialog, cx| {
                                dialog.delimiter = value;
                                dialog.schedule_preview(window, cx);
                                cx.notify();
                            })
                            .ok();
                        },
                    ));
                }
                menu
            });
        let fluid = |children: Vec<AnyElement>| {
            h_flex()
                .flex_wrap()
                .items_start()
                .gap(rems(0.769))
                .children(children.into_iter().map(|child| div().flex_1().min_w_0().child(child)))
        };
        // What was sniffed, beside the automatic pick.
        let sniffed = self.preview.as_ref().filter(|_| current.is_empty()).map(|preview| {
            let shown = if preview.delimiter == "\t" { "\\t".to_string() } else { preview.delimiter.clone() };
            form::hint(t_with(cx, "import.detectedDelimiter", &[("delimiter", &shown)]), cx)
        });
        v_flex()
            .flex_none()
            .gap(rems(0.923))
            .child(fluid(vec![
                form::group(t(cx, "import.delimiter"), delimiter, cx).children(sniffed).into_any_element(),
                form::group(t(cx, "import.skipRows"), form::input(&self.skip_rows, window, cx).disabled(running), cx)
                    .into_any_element(),
                form::group(
                    t(cx, "import.nullLiteral"),
                    form::input(&self.null_literal, window, cx).disabled(running),
                    cx,
                )
                .into_any_element(),
            ]))
            .child(
                h_flex()
                    .flex_wrap()
                    .gap(rems(1.538))
                    .child(self.checkbox(
                        "import-header",
                        "import.hasHeader",
                        self.has_header,
                        |d, v| d.has_header = v,
                        true,
                        cx,
                    ))
                    .child(self.checkbox(
                        "import-trim",
                        "import.trimSpace",
                        self.trim_space,
                        |d, v| d.trim_space = v,
                        true,
                        cx,
                    )),
            )
    }

    // What reading found: the shape, the rows and the keys. JSON has no options to set.
    fn json_facts(&self, cx: &App) -> impl IntoElement {
        let theme = cx.theme();
        let mut facts = Vec::new();
        if let Some(preview) = &self.preview {
            facts.extend(preview.json_shape.map(|shape| t(cx, shape_key(shape)).to_string()));
            if preview.total_rows > 0 {
                let rows = count(cx, preview.total_rows as usize);
                facts.push(t_count(cx, "import.fileRows", preview.total_rows as i64, &[("rows", &rows)]).to_string());
            }
            let keys = count(cx, preview.columns.len());
            facts.push(t_count(cx, "import.keys", preview.columns.len() as i64, &[("keys", &keys)]).to_string());
        }
        let sampled = self.preview.as_ref().is_some_and(|preview| preview.sampled);
        v_flex()
            .flex_none()
            .gap(rems(0.308))
            .child(
                h_flex()
                    .gap(rems(0.462))
                    .text_size(TEXT_SM)
                    .text_color(theme.muted_foreground)
                    .child(Icon::new(Lucide::Braces).size(ICON_XS))
                    .child(facts.join(" · ")),
            )
            .when(sampled, |el| {
                el.child(form::hint(t_with(cx, "import.sampled", &[("rows", &count(cx, SAMPLE_ROWS))]), cx).mt_0())
            })
    }

    // The first rows as the import will read them, in fixed-width columns that scroll both ways.
    fn grid(&self, preview: &ImportPreview, cx: &App) -> impl IntoElement {
        let theme = cx.theme();
        let width = rems(GRID_COLUMN_REM * preview.columns.len() as f32);
        let cell = || div().flex_none().w(rems(GRID_COLUMN_REM)).px(rems(0.615)).py(rems(0.308)).truncate();
        let header = h_flex().w(width).bg(theme.secondary).border_b_1().border_color(theme.border).children(
            preview.columns.iter().map(|column| {
                cell().text_size(TEXT_XS).font_semibold().text_color(theme.muted_foreground).child(column.clone())
            }),
        );
        let rows = preview.rows.iter().take(GRID_ROWS).enumerate().map(|(ix, row)| {
            h_flex()
                .w(width)
                .when(ix > 0, |el| el.border_t_1().border_color(theme.border))
                .font_family(theme.mono_font_family.clone())
                .text_size(TEXT_XS)
                .children(row.iter().map(|value| cell().child(value.clone())))
        });
        let table = div()
            .id("import-grid")
            .debug_selector(|| "import-grid".into())
            .size_full()
            .overflow_scroll()
            .track_scroll(&self.grid_scroll)
            .child(v_flex().w(width).child(header).children(rows));
        div()
            .relative()
            .flex_1()
            .min_h_0()
            .rounded(RADIUS)
            .border_1()
            .border_color(theme.border)
            .overflow_hidden()
            .child(table)
            .hover_scrollbar(&self.grid_scroll, ScrollbarAxis::Both)
    }
}
