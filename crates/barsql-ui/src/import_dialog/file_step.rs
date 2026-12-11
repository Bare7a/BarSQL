use barsql_app::FileFormat;
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::Button;
use gpui_kit::component::menu::{PopupMenu, PopupMenuItem};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme, Disableable, Icon, StyledExt, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::{ImportDialog, Target, format_key, shape_key};
use crate::form::{self, LargeButton as _, SelectMenu, ToolButton as _};
use crate::i18n::{bytes, count, t, t_count, t_with};
use crate::modal;
use crate::tokens::{ICON_MD, ICON_XL, RADIUS, TEXT_BASE, TEXT_XS, TINT};

const FORMATS: [FileFormat; 3] = [FileFormat::Csv, FileFormat::Json, FileFormat::Sql];

impl ImportDialog {
    pub(super) fn file_step(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let source = match self.path.is_empty() {
            true => self.drop_zone(cx).into_any_element(),
            false => self.file_card(window, cx).into_any_element(),
        };
        let error = self.preview_error.clone().filter(|_| !self.previewing);
        let script = (!self.is_table())
            .then(|| form::hint(t_with(cx, "import.scriptRuns", &[("connection", &self.connection.name)]), cx).mt_0());
        modal::scroll_body(
            modal::body()
                .child(source)
                .when_some(error, |el, error| el.child(form::error(error, cx)))
                .children(script)
                .when(self.is_table(), |el| el.child(self.target_fields(window, cx))),
        )
    }

    fn drop_zone(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        v_flex()
            .id("import-drop")
            .debug_selector(|| "import-drop".into())
            .items_center()
            .gap(rems(0.462))
            .py(rems(2.154))
            .px(rems(1.231))
            .rounded(RADIUS)
            .border_1()
            .border_dashed()
            .border_color(theme.border)
            .bg(theme.background)
            .drag_over::<ExternalPaths>(|style, _, _, cx| {
                style.border_color(cx.theme().primary).bg(cx.theme().primary.opacity(TINT))
            })
            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| this.dropped(paths, window, cx)))
            .child(Icon::new(Lucide::Upload).size(ICON_XL).text_color(theme.muted_foreground))
            .child(div().mt(rems(0.308)).text_size(TEXT_BASE).font_medium().child(t(cx, "import.dropTitle")))
            .child(div().text_size(TEXT_XS).text_color(theme.muted_foreground).child(t(cx, "import.dropHint")))
            .child(
                div().mt(rems(0.769)).child(
                    form::field_button("import-browse")
                        .debug_selector(|| "import-browse".into())
                        .large_with_icon(Icon::new(Lucide::FolderOpen), t(cx, "common.browse"))
                        .on_click(cx.listener(|this, _, window, cx| this.pick(window, cx))),
                ),
            )
    }

    // The file's name, then its size and what reading it found. Its folder is in the name's tooltip.
    fn file_card(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let running = self.running.is_some();
        let name = self.path.rsplit(['/', '\\']).next().unwrap_or(&self.path).to_string();
        let full: SharedString = self.path.clone().into();
        let icon = match self.format {
            Some(FileFormat::Json) => Lucide::Braces,
            Some(FileFormat::Sql) => Lucide::FileCode,
            _ => Lucide::Sheet,
        };
        let mut facts: Vec<String> = self.file_size.iter().map(|size| bytes(cx, *size as i64)).collect();
        match &self.preview {
            _ if self.previewing => facts.push(t(cx, "import.reading").to_string()),
            Some(preview) => {
                facts.extend(preview.json_shape.map(|shape| t(cx, shape_key(shape)).to_string()));
                if preview.total_rows > 0 {
                    let rows = count(cx, preview.total_rows as usize);
                    facts.push(
                        t_count(cx, "import.fileRows", preview.total_rows as i64, &[("rows", &rows)]).to_string(),
                    );
                }
            }
            None => {}
        }
        h_flex()
            .id("import-file")
            .debug_selector(|| "import-file".into())
            .gap(rems(0.769))
            .p(rems(0.769))
            .rounded(RADIUS)
            .border_1()
            .border_color(theme.border)
            .bg(theme.background)
            .drag_over::<ExternalPaths>(|style, _, _, cx| {
                style.border_color(cx.theme().primary).bg(cx.theme().primary.opacity(TINT))
            })
            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| this.dropped(paths, window, cx)))
            .child(
                div()
                    .flex_none()
                    .size(rems(2.462))
                    .rounded(RADIUS)
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(theme.primary.opacity(TINT))
                    .child(Icon::new(icon).size(ICON_MD).text_color(theme.primary)),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(rems(0.154))
                    .child(
                        div()
                            .id("import-file-name")
                            .truncate()
                            .text_size(TEXT_BASE)
                            .font_medium()
                            .child(name)
                            .tooltip(move |window, cx| Tooltip::new(full.clone()).build(window, cx)),
                    )
                    .child(
                        div().truncate().text_size(TEXT_XS).text_color(theme.muted_foreground).child(facts.join(" · ")),
                    ),
            )
            .children(self.format.is_some().then(|| self.format_select(window, cx)))
            .child(
                Button::new("import-browse")
                    .debug_selector(|| "import-browse".into())
                    .tool_label(t(cx, "import.change"))
                    .disabled(running)
                    .on_click(cx.listener(|this, _, window, cx| this.pick(window, cx))),
            )
    }

    // Read as: the format the file is read in, detected until the user picks one.
    fn format_select(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let current = self.format;
        let label = current.map_or_else(SharedString::default, |format| t(cx, format_key(format)));
        let this = cx.entity().downgrade();
        form::select_small("import-format", label, cx)
            .debug_selector(|| "import-format".into())
            .tooltip(t(cx, "import.readAs"))
            .disabled(self.running.is_some())
            .select_menu(window, cx, move |mut menu: PopupMenu, _, cx| {
                for format in FORMATS {
                    let this = this.clone();
                    let item = PopupMenuItem::new(t(cx, format_key(format))).checked(Some(format) == current);
                    menu = menu.item(item.on_click(move |_, window, cx| {
                        this.update(cx, |dialog, cx| dialog.set_format(format, window, cx)).ok();
                    }));
                }
                menu
            })
    }

    fn target_fields(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let running = self.running.is_some();
        let no_tables = self.tables.is_empty();
        let targets = form::toggle_group()
            .child(
                form::toggle("import-target-new", t(cx, "import.targetNew"), self.target == Target::New)
                    .debug_selector(|| "import-target-new".into())
                    .disabled(running)
                    .on_click(cx.listener(|this, _, window, cx| this.set_target(Target::New, window, cx))),
            )
            .child(
                form::toggle("import-target-existing", t(cx, "import.targetExisting"), self.target == Target::Existing)
                    .debug_selector(|| "import-target-existing".into())
                    .disabled(running || no_tables)
                    .when(no_tables, |button| button.tooltip(t(cx, "import.noTables")))
                    .on_click(cx.listener(|this, _, window, cx| this.set_target(Target::Existing, window, cx))),
            );
        let fields: AnyElement = match self.target {
            Target::New => form::group(
                t(cx, "import.newTableName"),
                form::input(&self.new_table, window, cx).disabled(running),
                cx,
            )
            .child(form::hint(t(cx, "import.newTableHint"), cx))
            .into_any_element(),
            Target::Existing => {
                let this = cx.entity().downgrade();
                let (tables, current) = (self.tables.clone(), self.existing.clone());
                let table = form::select("import-existing-table", current.clone(), cx)
                    .debug_selector(|| "import-existing-table".into())
                    .disabled(running)
                    .select_menu(window, cx, move |mut menu: PopupMenu, _, _| {
                        for table in tables.iter().cloned() {
                            let this = this.clone();
                            let checked = table == current;
                            menu = menu.item(PopupMenuItem::new(table.clone()).checked(checked).on_click(
                                move |_, window, cx| {
                                    this.update(cx, |dialog, cx| dialog.set_existing(table.clone(), window, cx)).ok();
                                },
                            ));
                        }
                        menu.scrollable(true)
                    });
                form::group(t(cx, "import.existingTable"), table, cx).into_any_element()
            }
        };
        form::section(cx).child(form::group(t(cx, "import.into"), targets, cx)).child(fields)
    }
}
