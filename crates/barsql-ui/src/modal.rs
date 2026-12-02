use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::dialog::Dialog;
use gpui_kit::component::input::{Editor, EditorState};
use gpui_kit::component::scroll::{ScrollableElement as _, ScrollbarAxis};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme, StyledExt, WindowExt, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::i18n::t;
use crate::scrollbars::{HoverScrollbar as _, ScrollbarsOnHover as _};
use crate::theme;
use crate::tokens::{ICON_MD, RADIUS, RADIUS_LG, TEXT_BASE, TEXT_MD, TEXT_XS};

#[derive(Clone, Copy)]
pub enum Size {
    Sm,
    Md,
    Lg,
    Xl,
    Rem(f32),
}

impl Size {
    fn width(self, window: &Window) -> Pixels {
        let (width, share) = match self {
            Self::Sm => (32., 0.9),
            Self::Md => (36.923, 0.9),
            Self::Lg => (49.231, 0.92),
            Self::Xl => (67.692, 0.94),
            Self::Rem(width) => (width, 0.9),
        };
        (window.rem_size() * width).min(window.viewport_size().width * share)
    }
}

pub struct Modal {
    id: SharedString,
    title: SharedString,
    extra: Option<SharedString>,
    size: Size,
    height: Option<Pixels>,
    closable: bool,
    danger: bool,
}

impl Modal {
    pub fn new(id: impl Into<SharedString>, title: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            extra: None,
            size: Size::Md,
            height: None,
            closable: true,
            danger: false,
        }
    }

    // Muted text after the title.
    pub fn extra(mut self, extra: impl Into<SharedString>) -> Self {
        self.extra = Some(extra.into());
        self
    }

    // Still capped at 90% of the window. The content fills it.
    pub fn height(mut self, height: Pixels) -> Self {
        self.height = Some(height);
        self
    }

    pub fn size(mut self, size: Size) -> Self {
        self.size = size;
        self
    }

    pub fn closable(mut self, closable: bool) -> Self {
        self.closable = closable;
        self
    }

    pub fn danger(mut self, danger: bool) -> Self {
        self.danger = danger;
        self
    }

    pub fn build(self, dialog: Dialog, content: impl IntoElement, window: &mut Window, cx: &mut App) -> Dialog {
        let theme = cx.theme().clone();
        let max_height = (window.viewport_size().height * 0.9).floor();
        let close_group = SharedString::from(format!("{}-close", self.id));
        let focus = content_focus(&self.id, window, cx);
        let header = h_flex()
            .flex_none()
            .justify_between()
            .gap(rems(0.923))
            .px(rems(1.231))
            .py(rems(1.077))
            .border_b_1()
            .border_color(theme.border)
            .when(self.danger, |el| el.text_color(theme.danger))
            .child(
                h_flex()
                    .min_w_0()
                    .child(div().min_w_0().truncate().font_semibold().text_size(TEXT_MD).child(self.title))
                    .when_some(self.extra, |el, extra| {
                        el.child(
                            div()
                                .flex_none()
                                .ml(rems(0.769))
                                .text_size(TEXT_XS)
                                .text_color(theme.muted_foreground)
                                .child(extra),
                        )
                    }),
            )
            .when(self.closable, |el| {
                let label = t(cx, "common.close");
                el.child(
                    div()
                        .id("modal-close")
                        .group(close_group.clone())
                        .debug_selector(|| "modal-close".into())
                        .flex_none()
                        .p(rems(0.231))
                        .rounded(RADIUS)
                        .cursor_pointer()
                        .hover(|style| style.bg(theme.secondary_hover))
                        .child(
                            svg()
                                .path(Lucide::X.path())
                                .size(ICON_MD)
                                .text_color(theme.muted_foreground)
                                .group_hover(close_group, |style| style.text_color(theme.foreground)),
                        )
                        .tooltip(move |window, cx| Tooltip::new(label.clone()).build(window, cx))
                        .on_click(|_, window, cx| window.close_dialog(cx)),
                )
            });
        dialog
            .close_button(false)
            .centered()
            .w(self.size.width(window))
            .p_0()
            .bg(theme.sidebar)
            .rounded(RADIUS_LG)
            .child(
                v_flex()
                    .track_focus(&focus)
                    .relative()
                    .max_h(max_height)
                    .when_some(self.height, |el, height| el.h(height.min(max_height)))
                    .child(header)
                    .child(content),
            )
    }
}

// Takes a new dialog's focus, which GPUI Kit would give its first control (often Cancel) though Enter confirms.
fn content_focus(id: &SharedString, window: &mut Window, cx: &mut App) -> FocusHandle {
    let focus = window
        .use_keyed_state(SharedString::from(format!("{id}-focus")), cx, |_, cx| cx.focus_handle())
        .read(cx)
        .clone();
    let content = focus.clone();
    window.defer(cx, move |window, cx| {
        if content.within_focused(window, cx) && !content.is_focused(window) {
            content.focus(window, cx);
        }
    });
    focus
}

// Quick Search and the command palette, which look alike.
pub const LAUNCHER_REM: f32 = 55.385;
pub const LAUNCHER_ROW_REM: f32 = 2.462;

// GPUI Kit rounds a dialog's offset from where its host would centre it, a spot that moves with the dialog's height.
// Without a height in the host's layout, a dialog placed from the top keeps its device row as its content changes.
pub trait AtTop {
    fn at_top(self, top: Pixels, window: &Window) -> Self;
}

impl AtTop for Dialog {
    fn at_top(self, top: Pixels, window: &Window) -> Self {
        self.margin_top(top).mb(-window.viewport_size().height).self_start()
    }
}

pub fn body() -> Div {
    v_flex().p(rems(1.231)).gap(rems(0.923))
}

// Header and footer stay put. No bounce on macOS, like the app's other scroll areas.
#[track_caller]
pub fn scroll_body(body: Div) -> impl IntoElement {
    body.flex_auto().overflow_y_scrollbar().scroll_bounce(false).scrollbars_on_hover()
}

// Shrinks to the frame so the body can scroll.
pub fn scroll_content() -> Div {
    v_flex().flex_auto().min_h_0()
}

// Its buttons are Large: as tall as Medium (26px) but with 13px labels. Long labels wrap to a second row.
pub fn footer(cx: &App) -> Div {
    h_flex()
        .flex_none()
        .flex_wrap()
        .justify_end()
        .gap(rems(0.615))
        .px(rems(1.231))
        .py(rems(0.923))
        .border_t_1()
        .border_color(cx.theme().border)
}

pub fn description(text: impl Into<SharedString>, cx: &App) -> Div {
    div().text_size(TEXT_BASE).text_color(cx.theme().muted_foreground).child(text.into())
}

// The SQL a dialog shows, for the tests to read.
#[cfg(test)]
pub struct ShownSql(pub String);

#[cfg(test)]
impl Global for ShownSql {}

pub struct SqlView {
    editor: Entity<EditorState>,
    text: String,
}

impl SqlView {
    // A long statement wraps instead of scrolling sideways, and the view grows by its wrapped rows.
    pub fn wrapped(window: &mut Window, cx: &mut App) -> Self {
        let editor =
            cx.new(|cx| EditorState::new(window, cx).language("sql").line_number(true).folding(false).soft_wrap(true));
        Self { editor, text: String::new() }
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    // Setting the editor's text re-shapes it, so only changed SQL goes in.
    pub fn show(&mut self, sql: &str, window: &mut Window, cx: &mut App) {
        if self.text != sql {
            self.text = sql.to_string();
            self.editor.update(cx, |state, cx| state.set_value(sql.to_string(), window, cx));
        }
        #[cfg(test)]
        cx.set_global(ShownSql(self.text.clone()));
    }

    // As tall as its lines, `least` of them at the start, up to `most` of the window's height, then it scrolls.
    pub fn element(&self, least: usize, most: f32, window: &Window, cx: &App) -> impl IntoElement {
        let theme = cx.theme();
        let font = px(theme::editor_font_size(cx));
        let rows = self.editor.read(cx).display_map().wrap_row_count();
        let lines = self.text.lines().count().max(rows).max(least) as f32;
        let height = (font * 1.5 * lines + window.rem_size() * 1.231).min(window.viewport_size().height * most);
        let editor = self.editor.clone();
        div()
            .debug_selector(|| "dialog-sql".into())
            .relative()
            .h(height)
            .overflow_hidden()
            .rounded(RADIUS)
            .border_1()
            .border_color(theme.border)
            .child(
                Editor::new(&self.editor)
                    .readonly(true)
                    .size_full()
                    .bordered(false)
                    .text_size(font)
                    .scrollbars_on_hover(),
            )
            // The editor wraps in its own layout, after this height was set, so a changed count draws again.
            .child(
                canvas(
                    move |_, window, cx| {
                        if editor.read(cx).display_map().wrap_row_count() != rows {
                            window.defer(cx, |window, _| window.refresh());
                        }
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_0(),
            )
    }
}

pub fn detail(
    id: impl Into<ElementId>,
    text: impl Into<SharedString>,
    scroll: &ScrollHandle,
    cx: &App,
) -> impl IntoElement {
    let (theme, id) = (cx.theme(), id.into());
    let detail = div()
        .id(id.clone())
        .max_h(rems(12.308))
        .overflow_y_scroll()
        .track_scroll(scroll)
        .py(rems(0.769))
        .px(rems(0.923))
        .rounded(RADIUS)
        .border_1()
        .border_color(theme.border)
        .bg(theme.background)
        .font_family(theme.mono_font_family.clone())
        .text_size(TEXT_XS)
        .text_color(theme.muted_foreground)
        .child(text.into());
    div().relative().child(detail).hover_scrollbar(scroll, ScrollbarAxis::Vertical).id(id)
}
