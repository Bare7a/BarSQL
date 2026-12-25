use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::assets::IconName as Lucide;
use gpui_kit::base::ElementExt as _;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Editor, EditorState, Input, InputState};
use gpui_kit::component::menu::{DropdownMenu, PopupMenu};
use gpui_kit::component::progress::Progress;
use gpui_kit::component::{ActiveTheme, Icon, IconName, Side, Sizable, StyledExt, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::list_nav::LIST_INSET;
use crate::schema_tree::ROW_PADDING;
use crate::spinner::Spinner;
use crate::tokens::{
    DIMMED, ICON_2XS, ICON_MD, ICON_SM, ICON_XL, ICON_XS, RADIUS, RADIUS_SM, TEXT_2XS, TEXT_BASE, TEXT_SM, TEXT_XS,
    TINT, TINT_BORDER,
};

// A toolbar's buttons, toggles and selects.
pub const TOOL_REM: f32 = 1.692;
// A dialog footer's buttons: GPUI Kit's large ones, and icon_button.
pub const FOOTER_REM: f32 = 2.;
// A field, and a sidebar filter bar around one.
pub const FIELD_REM: f32 = 2.308;
pub const FILTER_BAR_REM: f32 = FIELD_REM + 2. * LIST_INSET.0;

// 30px tall with body-size text.
pub fn input(state: &Entity<InputState>, window: &Window, cx: &App) -> Input {
    field(state, rems(1.), rems(0.769), window, cx)
}

pub fn filter_input(state: &Entity<InputState>, window: &Window, cx: &App) -> Input {
    field(state, rems(0.923), rems(0.615), window, cx)
}

// As tall as a tool button or select_small. Input's own `h` sizes only multi-line editors.
pub fn tool_input(state: &Entity<InputState>, window: &Window, cx: &App) -> Input {
    Styled::h(field(state, TEXT_XS, rems(0.615), window, cx), rems(TOOL_REM))
}

// Focus thickens the border to 2px, so the padding drops 1px to keep the text still.
fn field(state: &Entity<InputState>, text: Rems, padding: Rems, window: &Window, cx: &App) -> Input {
    let theme = cx.theme();
    let focused = state.read(cx).focus_handle(cx).is_focused(window);
    let input = Input::new(state)
        .focus_bordered(false)
        .bg(theme.background)
        .text_size(text)
        .py_0()
        .context_menu(crate::context_menu::input(state))
        // Inter's case forms lift a password's dots from the lowercase middle to the field's.
        .when(state.read(cx).presentation().is_masked(), |input| {
            input.font_features(FontFeatures(Arc::new(vec![("case".into(), 1)])))
        });
    let input = match focused {
        true => input.border_2().border_color(theme.ring).px(padding.to_pixels(window.rem_size()) - px(1.)),
        false => input.px(padding),
    };
    Styled::h(input, rems(FIELD_REM))
}

// filter_input's frame around a one-line SQL editor, with `icon` inside as search_input has its own. Callers add
// buttons after the text.
pub fn filter_editor(state: &Entity<EditorState>, icon: impl Into<Icon>, window: &Window, cx: &App) -> Div {
    let theme = cx.theme();
    let focused = state.read(cx).focus_handle(cx).is_focused(window);
    let rem = window.rem_size();
    // Focus thickens the border to 2px, so the insets drop 1px to keep the icon and text still.
    let thicker = if focused { px(1.) } else { px(0.) };
    let paste_into = state.clone();
    // XSmall drops the editor's 8px top inset, so the frame centers the line. Its text still starts 10px in (padding
    // and gutter), so the margin leaves the 6px an input puts after its icon.
    let editor = Editor::new(state)
        .xsmall()
        .appearance(false)
        .h(rems(1.385))
        .flex_1()
        .min_w_0()
        .p_0()
        .ml(ICON_GAP - px(10.))
        .text_size(rems(0.923))
        .context_menu(crate::context_menu::editor(state))
        .on_paste(move |item, window, cx| {
            let Some(text) = item.text().filter(|text| text.contains(['\n', '\r'])) else { return false };
            paste_into.update(cx, |state, cx| state.replace(one_line(&text), window, cx));
            true
        });
    let frame = h_flex()
        .h(rems(FIELD_REM))
        .pl(ICON_INSET.to_pixels(rem) - px(1.) - thicker)
        .pr(rems(0.677).to_pixels(rem) - thicker)
        .rounded(theme.radius)
        .bg(theme.background)
        .child(icon.into().size(ICON_SM).text_color(theme.muted_foreground))
        .child(editor);
    match focused {
        true => frame.border_2().border_color(theme.ring),
        false => frame.border_1().border_color(theme.input),
    }
}

pub fn one_line(text: &str) -> String {
    text.split(['\n', '\r']).map(str::trim).filter(|line| !line.is_empty()).collect::<Vec<_>>().join(" ")
}

// A sidebar list's filter row. Its field starts where the list's rows do.
pub fn filter_bar(field: impl IntoElement) -> Div {
    h_flex().flex_none().gap(rems(0.615)).p(LIST_INSET).child(div().flex_1().min_w_0().child(field))
}

// How far in from a field's edge its icon sits. Under a sidebar filter bar, that's on the rows' chevrons.
pub const ICON_INSET: Rems = ROW_PADDING;
// The space an input leaves after its icon.
pub const ICON_GAP: Pixels = px(6.);
// Fira Code's capitals sit about 1px further into their cells than Inter's digits, which start a grid's row count.
pub const DIGIT_NUDGE: Rems = rems(0.076);

// filter_input with the search icon inside. Focus thickens the border, so the inset drops 1px to keep the icon still.
pub fn search_input(state: &Entity<InputState>, window: &Window, cx: &App) -> Input {
    let border = if state.read(cx).focus_handle(cx).is_focused(window) { px(2.) } else { px(1.) };
    filter_input(state, window, cx)
        .pl(ICON_INSET.to_pixels(window.rem_size()) - border)
        .prefix(Icon::new(IconName::Search).size(ICON_SM).text_color(cx.theme().muted_foreground))
}

pub fn filter_button(id: impl Into<ElementId>, icon: impl Into<Icon>) -> Button {
    Button::new(id).small().size(rems(FIELD_REM)).p_0().child(icon.into().size(ICON_XS))
}

pub fn options_button(id: &'static str, tooltip: impl Into<SharedString>) -> Button {
    filter_button(id, Icon::new(Lucide::SlidersHorizontal)).debug_selector(move || id.into()).tooltip(tooltip)
}

// Opens into the sidebar, with checks right of the items' icons.
pub fn sidebar_menu(
    button: Button,
    build: impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static,
) -> impl IntoElement {
    button.dropdown_menu_with_anchor(Anchor::TopRight, move |menu, window, cx| {
        build(menu.check_side(Side::Right), window, cx)
    })
}

// A footer button with only an icon, as tall as the large ones beside it. GPUI Kit names it after its tooltip.
pub fn icon_button(id: impl Into<ElementId>, icon: impl Into<Icon>, label: impl Into<SharedString>) -> Button {
    Button::new(id).large().size(rems(FOOTER_REM)).p_0().tooltip(label.into()).child(icon.into().size(ICON_SM))
}

// A text button beside a field, as tall as it.
pub fn field_button(id: impl Into<ElementId>) -> Button {
    Button::new(id).large().h(rems(FIELD_REM))
}

// 22px tall with an 11px label. GPUI Kit's small button is 19.5px and shrinks its icon to 11.4px, so the icon
// and label go in as children, sized here.
pub trait ToolButton {
    fn tool(self, icon: impl Into<Icon>, icon_size: Rems, label: impl Into<SharedString>) -> Self;
    fn tool_icon(self, icon: impl Into<Icon>, icon_size: Rems) -> Self;
    fn tool_label(self, label: impl Into<SharedString>) -> Self;
}

impl ToolButton for Button {
    fn tool(self, icon: impl Into<Icon>, icon_size: Rems, label: impl Into<SharedString>) -> Self {
        let label = label.into();
        named(tool_frame(self), &label).child(tool_row(icon, icon_size, label))
    }

    fn tool_icon(self, icon: impl Into<Icon>, icon_size: Rems) -> Self {
        tool_frame(self).child(icon.into().size(icon_size))
    }

    fn tool_label(self, label: impl Into<SharedString>) -> Self {
        let label = label.into();
        named(tool_frame(self), &label).child(div().text_size(TEXT_XS).child(label))
    }
}

// A label that goes in as a child isn't read out, so it's also the button's name.
fn named(button: Button, label: &SharedString) -> Button {
    button.accessibility_label(label.clone())
}

// GPUI Kit draws a large button's icon at 19.5px beside its 13px label, so the icon goes in as a child at 14px.
pub trait LargeButton {
    fn large_with_icon(self, icon: impl Into<Icon>, label: impl Into<SharedString>) -> Self;
    fn large_with_spinner(self, label: impl Into<SharedString>) -> Self;
}

impl LargeButton for Button {
    fn large_with_icon(self, icon: impl Into<Icon>, label: impl Into<SharedString>) -> Self {
        large_led_by(self, icon.into().size(ICON_SM), label.into())
    }

    fn large_with_spinner(self, label: impl Into<SharedString>) -> Self {
        large_led_by(self, Spinner::new(ICON_SM), label.into())
    }
}

fn large_led_by(button: Button, lead: impl IntoElement, label: SharedString) -> Button {
    named(button.large(), &label).child(lead).child(div().min_w_0().truncate().child(label))
}

fn tool_row(icon: impl Into<Icon>, icon_size: Rems, label: impl Into<SharedString>) -> Div {
    h_flex().gap(rems(0.308)).text_size(TEXT_XS).child(icon.into().size(icon_size)).child(label.into())
}

fn tool_frame(button: Button) -> Button {
    button.small().h(rems(TOOL_REM)).px(rems(0.615))
}

pub fn label(text: impl Into<SharedString>, cx: &App) -> Div {
    div().mb(rems(0.308)).text_size(TEXT_XS).text_color(cx.theme().muted_foreground).child(text.into())
}

pub fn hint(text: impl Into<SharedString>, cx: &App) -> Div {
    div().mt(rems(0.462)).text_size(TEXT_XS).text_color(cx.theme().muted_foreground).child(text.into())
}

pub fn group(label_text: impl Into<SharedString>, control: impl IntoElement, cx: &App) -> Div {
    v_flex().min_w_0().child(label(label_text, cx)).child(control)
}

pub fn row(left: impl IntoElement, right: impl IntoElement) -> Div {
    h_flex()
        .items_start()
        .gap(rems(0.769))
        .child(div().flex_1().min_w_0().child(left))
        .child(div().flex_1().min_w_0().child(right))
}

pub fn toggle_group() -> Div {
    h_flex().gap(rems(0.308))
}

// Among a dialog's fields, as tall as an input. A toolbar takes `toggle_small`, as tall as a tool button.
pub fn toggle(id: impl Into<ElementId>, label: impl Into<SharedString>, active: bool) -> Button {
    segment(Button::new(id).h(rems(FIELD_REM)), label, TEXT_BASE, active)
}

pub fn toggle_small(id: impl Into<ElementId>, label: impl Into<SharedString>, active: bool) -> Button {
    segment(Button::new(id).small().h(rems(TOOL_REM)), label, TEXT_SM, active)
}

// Beside a filter field, as tall as it and with its text size.
pub fn filter_toggle(id: impl Into<ElementId>, label: impl Into<SharedString>, active: bool) -> Button {
    segment(Button::new(id).h(rems(FIELD_REM)), label, TEXT_SM, active)
}

// The picked one is outlined in the accent, since a filled one reads as a button to press.
fn segment(button: Button, label: impl Into<SharedString>, size: Rems, active: bool) -> Button {
    let label = label.into();
    named(button.flex_1(), &label)
        .child(div().min_w_0().truncate().text_size(size).child(label))
        .when(active, |button| button.primary().outline())
}

pub fn progress(id: impl Into<ElementId>, label: impl Into<SharedString>, fraction: f32, cx: &App) -> Div {
    v_flex()
        .gap(rems(0.462))
        .child(div().mt(rems(0.308)).text_size(TEXT_SM).text_color(cx.theme().muted_foreground).child(label.into()))
        .child(progress_bar(id, Some(fraction)))
}

// GPUI Kit's bar, which screen readers announce. None while the total isn't known.
pub fn progress_bar(id: impl Into<ElementId>, fraction: Option<f32>) -> Progress {
    let bar = Progress::new(id).small();
    match fraction {
        Some(fraction) => bar.value(fraction.clamp(0., 1.) * 100.),
        None => bar.loading(true),
    }
}

pub fn section(cx: &App) -> Div {
    v_flex().gap(rems(0.923)).pt(rems(0.923)).border_t_1().border_color(cx.theme().border)
}

pub fn select(id: impl Into<ElementId>, label: impl Into<SharedString>, cx: &App) -> Button {
    labeled_select(id, None, label.into(), None, cx)
}

pub fn select_with_icon(id: impl Into<ElementId>, icon: Icon, label: impl Into<SharedString>, cx: &App) -> Button {
    labeled_select(id, Some(icon), label.into(), None, cx)
}

// A select with nothing chosen yet, dimmed like an input's placeholder.
pub fn select_placeholder(id: impl Into<ElementId>, placeholder: impl Into<SharedString>, cx: &App) -> Button {
    labeled_select(id, None, placeholder.into(), Some(cx.theme().muted_foreground), cx)
}

// Without a color the label takes the button's, which dims when it's disabled.
fn labeled_select(
    id: impl Into<ElementId>,
    icon: Option<Icon>,
    label: SharedString,
    color: Option<Hsla>,
    cx: &App,
) -> Button {
    let theme = cx.theme();
    Button::new(id).outline().w_full().h(rems(FIELD_REM)).pl(rems(0.769)).pr(rems(0.615)).bg(theme.background).child(
        h_flex()
            .w_full()
            .gap(rems(0.462))
            .text_size(TEXT_BASE)
            .when_some(color, |el, color| el.text_color(color))
            .children(icon.map(|icon| icon.size(ICON_SM)))
            .child(div().flex_1().min_w_0().truncate().child(label))
            .child(Icon::new(IconName::ChevronDown).size(ICON_MD).text_color(theme.muted_foreground)),
    )
}

// A select's menu is as wide as the select, or wider for a longer item. GPUI Kit builds the menu while rendering
// the frame it opens in, before this frame's layout, so the width is the one measured a frame earlier and kept
// in state keyed by the select.
pub trait SelectMenu {
    fn select_menu(
        self,
        window: &mut Window,
        cx: &mut App,
        items: impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static,
    ) -> Div;
}

impl SelectMenu for Button {
    fn select_menu(
        mut self,
        window: &mut Window,
        cx: &mut App,
        items: impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static,
    ) -> Div {
        let id = self.interactivity().element_id.clone().unwrap_or_else(|| "select".into());
        let key = ElementId::NamedChild(Arc::new(id), "menu-width".into());
        let width = window.use_keyed_state(key, cx, |_, _| Rc::new(Cell::new(Pixels::ZERO))).read(cx).clone();
        let measured = width.clone();
        // GPUI Kit's own minimum, which a smaller min_w would replace.
        let floor = window.rem_size() * 8.;
        div()
            .relative()
            .child(self.dropdown_menu(move |menu, window, cx| items(menu, window, cx).min_w(width.get().max(floor))))
            .on_prepaint(move |bounds, _, _| measured.set(bounds.size.width))
    }
}

pub fn select_small(id: impl Into<ElementId>, label: impl Into<SharedString>, cx: &App) -> Button {
    let theme = cx.theme();
    Button::new(id)
        .outline()
        .h(rems(TOOL_REM))
        .min_w(rems(5.385))
        .pl(rems(0.615))
        .pr(rems(0.462))
        .bg(theme.background)
        .child(
            h_flex()
                .gap(rems(0.462))
                .text_size(TEXT_XS)
                .text_color(theme.foreground)
                .child(label.into())
                .child(Icon::new(IconName::ChevronDown).size(ICON_XS).text_color(theme.muted_foreground)),
        )
}

// 18px box. The caller flips the value on click.
pub fn checkbox(
    id: impl Into<SharedString>,
    checked: bool,
    label: impl Into<SharedString>,
    disabled: bool,
    cx: &App,
) -> Stateful<Div> {
    let theme = cx.theme();
    let id: SharedString = id.into();
    let group = SharedString::from(format!("{id}-box"));
    let border = theme.muted_foreground.opacity(TINT_BORDER);
    let hover = theme.muted_foreground;
    h_flex()
        .id(ElementId::Name(id))
        .group(group.clone())
        .gap(rems(0.615))
        .when(disabled, |el| el.opacity(DIMMED))
        .when(!disabled, |el| el.cursor_pointer())
        .child(
            div()
                .flex_none()
                .size(rems(1.385))
                .flex()
                .items_center()
                .justify_center()
                .rounded(RADIUS_SM)
                .border_1()
                .map(|el| match checked {
                    true => el
                        .bg(theme.primary)
                        .border_color(theme.primary)
                        .child(Icon::new(IconName::Check).size(ICON_XS).text_color(theme.primary_foreground)),
                    false => el
                        .bg(theme.secondary)
                        .border_color(border)
                        .when(!disabled, |el| el.group_hover(group, |style| style.border_color(hover))),
                }),
        )
        .child(div().flex_1().min_w_0().text_size(TEXT_BASE).font_medium().child(label.into()))
}

// A check box: filled with the colour and ticked when on.
pub fn check_mark(on: Option<Hsla>, cx: &App) -> Div {
    let theme = cx.theme();
    div().flex_none().size(rems(1.077)).flex().items_center().justify_center().rounded(RADIUS_SM).border_1().map(|el| {
        match on {
            Some(color) => el
                .bg(color)
                .border_color(color)
                .child(Icon::new(IconName::Check).size(ICON_2XS).text_color(theme.primary_foreground)),
            None => el.border_color(theme.muted_foreground.opacity(TINT_BORDER)),
        }
    })
}

// A warning strip across a view, its buttons after the message.
pub fn warning_bar(message: impl Into<SharedString>, cx: &App) -> Div {
    let theme = cx.theme();
    h_flex()
        .flex_none()
        .gap(rems(0.462))
        .px(rems(0.769))
        .py(rems(0.308))
        .bg(theme.warning.opacity(TINT))
        .border_b_1()
        .border_color(theme.warning.opacity(TINT_BORDER))
        .text_size(TEXT_SM)
        .child(Icon::new(IconName::TriangleAlert).size(ICON_XS).text_color(theme.warning))
        .child(div().flex_1().min_w_0().truncate().child(message.into()))
}

// A 24px row of a column list, which toggles as a whole: a check box filled with the colour when on, the name, and
// the type faintly after it. The name takes the row's text colour. A row that isn't `enabled` dims.
pub fn pick_row(
    id: SharedString,
    on: Option<Hsla>,
    enabled: bool,
    name: impl Into<SharedString>,
    type_name: impl Into<SharedString>,
    cx: &App,
) -> Stateful<Div> {
    let theme = cx.theme();
    let (hover, muted) = (theme.accent, theme.muted_foreground);
    let group = SharedString::from(format!("{id}-row"));
    let type_name: SharedString = type_name.into();
    let mark = check_mark(on, cx)
        .when(on.is_none() && enabled, |el| el.group_hover(group.clone(), |style| style.border_color(muted)));
    h_flex()
        .id(ElementId::Name(id))
        .group(group)
        .h(rems(1.846))
        .px(rems(0.462))
        .gap(rems(0.615))
        .rounded(RADIUS_SM)
        .map(|el| match enabled {
            true => el.cursor_pointer().hover(|style| style.bg(hover)),
            false => el.opacity(DIMMED),
        })
        .child(mark)
        .child(div().flex_1().min_w_0().truncate().child(name.into()))
        .when(!type_name.is_empty(), |el| {
            el.child(
                div().flex_none().max_w(rems(9.231)).truncate().text_size(TEXT_XS).text_color(muted).child(type_name),
            )
        })
}

pub fn alert(color: Hsla) -> Div {
    div()
        .py(rems(0.615))
        .px(rems(0.769))
        .rounded(RADIUS)
        .border_1()
        .border_color(color.opacity(TINT_BORDER))
        .bg(color.opacity(TINT))
        .text_size(TEXT_SM)
}

pub fn error(text: impl Into<SharedString>, cx: &App) -> Div {
    let danger = cx.theme().danger;
    alert(danger).text_color(danger).child(text.into())
}

pub fn badge(text: impl Into<SharedString>, color: Hsla) -> Div {
    badge_frame(color).child(text.into())
}

pub fn icon_badge(icon: impl Into<Icon>, text: impl Into<SharedString>, color: Hsla) -> Div {
    badge_frame(color).flex().items_center().gap(rems(0.154)).child(icon.into().size(ICON_2XS)).child(text.into())
}

fn badge_frame(color: Hsla) -> Div {
    div()
        .flex_none()
        .px(rems(0.385))
        .rounded(RADIUS_SM)
        .text_size(TEXT_2XS)
        .font_semibold()
        .text_color(color)
        .bg(color.opacity(TINT))
}

pub fn caption(text: impl Into<SharedString>, cx: &App) -> Div {
    let text: SharedString = text.into();
    div().text_size(TEXT_XS).font_semibold().text_color(cx.theme().muted_foreground).child(text.to_uppercase())
}

// A shortcut inside a button, tinted with the button's text so it reads on a primary one too.
pub fn key_chip(keys: impl Into<SharedString>, color: Hsla) -> Div {
    div()
        .flex_none()
        .px(rems(0.231))
        .rounded(RADIUS_SM)
        .bg(color.opacity(0.16))
        .text_size(TEXT_2XS)
        .text_color(color.opacity(0.85))
        .child(keys.into())
}

// A shortcut on a key cap, as the tips and the empty states show them.
pub fn keycap(keys: impl Into<SharedString>, cx: &App) -> Div {
    let theme = cx.theme();
    div()
        .flex_none()
        .px(rems(0.615))
        .py(rems(0.154))
        .rounded(RADIUS_SM)
        .border_1()
        .border_color(theme.border)
        .bg(theme.background)
        .font_family(theme.mono_font_family.clone())
        .text_size(TEXT_XS)
        .text_center()
        .child(keys.into())
}

// "Ctrl+Shift+P" is three keys, and "Ctrl++" two, the second the plus key. macOS glyphs like "⌘⇧P" stay as one.
fn key_parts(shortcut: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut rest = shortcut;
    while !rest.is_empty() {
        // A + that starts what's left is the key itself, not a separator.
        match rest.find('+').filter(|&ix| ix > 0) {
            Some(ix) => {
                parts.push(&rest[..ix]);
                rest = &rest[ix + 1..];
            }
            None => {
                parts.push(rest);
                break;
            }
        }
    }
    parts
}

// Shortcuts under each other, for an empty pane where they are the next step, as an editor's empty page lists them:
// what each does on the left, its keys on the right. A shortcut without keys is left out.
pub fn shortcut_hints(hints: impl IntoIterator<Item = (String, SharedString)>, cx: &App) -> Div {
    let hints: Vec<(String, SharedString)> = hints.into_iter().filter(|(keys, _)| !keys.is_empty()).collect();
    let muted = cx.theme().muted_foreground;
    // Both columns share a row height and gap, so each label stays level with its keys.
    let row = || h_flex().h(rems(1.846));
    let column = || v_flex().gap(rems(0.462));
    h_flex()
        .items_start()
        .gap(rems(1.231))
        .text_size(TEXT_SM)
        .text_color(muted)
        .child(column().items_end().children(hints.iter().map(|(_, label)| row().child(label.clone()))))
        .child(column().items_start().children(hints.iter().map(|(shortcut, _)| keys(shortcut, cx).h(rems(1.846)))))
}

// A shortcut as key caps, "+" between them.
pub fn keys(shortcut: &str, cx: &App) -> Div {
    let theme = cx.theme();
    h_flex().gap(rems(0.308)).children(key_parts(shortcut).into_iter().enumerate().flat_map(|(ix, key)| {
        let plus = (ix > 0).then(|| {
            div()
                .font_family(theme.mono_font_family.clone())
                .text_size(TEXT_XS)
                .text_color(theme.muted_foreground)
                .child("+")
                .into_any_element()
        });
        plus.into_iter().chain([keycap(key.to_string(), cx).into_any_element()])
    }))
}

pub fn empty_state(icon: Option<Icon>, text: impl Into<SharedString>, cx: &App) -> Div {
    v_flex()
        .p(rems(1.))
        .gap(rems(0.462))
        .items_center()
        .text_center()
        .text_size(TEXT_BASE)
        .text_color(cx.theme().muted_foreground)
        .when_some(icon, |el, icon| el.child(icon.size(ICON_XL)))
        .child(text.into())
}

// empty_state's frame with a spinner before the text.
pub fn loading_state(text: impl Into<SharedString>, cx: &App) -> Div {
    h_flex()
        .justify_center()
        .p(rems(1.))
        .gap(rems(0.462))
        .text_size(TEXT_BASE)
        .text_color(cx.theme().muted_foreground)
        .child(Spinner::new(ICON_SM))
        .child(text.into())
}

#[cfg(test)]
mod tests {
    use gpui_kit::component::menu::PopupMenuItem;
    use gpui_kit::{
        Context, InteractiveElement as _, IntoElement, Modifiers, ParentElement as _, Render, Styled as _,
        TestAppContext, Window, div, px,
    };

    use super::{SelectMenu, key_parts};
    use crate::test_support::Env;

    #[test]
    fn a_shortcut_splits_into_its_keys() {
        assert_eq!(key_parts("Ctrl+Shift+P"), ["Ctrl", "Shift", "P"]);
        assert_eq!(key_parts("Ctrl+Enter"), ["Ctrl", "Enter"]);
        assert_eq!(key_parts("Ctrl++"), ["Ctrl", "+"], "the plus key itself");
        assert_eq!(key_parts("F12"), ["F12"]);
        assert_eq!(key_parts("⌘⇧P"), ["⌘⇧P"], "macOS glyphs stay one cap");
    }

    struct WideSelect;

    impl Render for WideSelect {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div().w(px(400.)).child(super::select("wide", "Pick", cx).debug_selector(|| "wide".into()).select_menu(
                window,
                cx,
                |menu, _, _| {
                    menu.item(PopupMenuItem::element(|_, _| div().debug_selector(|| "item".into()).w_full().h(px(8.))))
                },
            ))
        }
    }

    #[gpui_kit::test]
    fn a_select_menu_is_as_wide_as_the_select(cx: &mut TestAppContext) {
        let _env = Env::new(cx);
        let (_, cx) = cx.add_window_view(|_, _| WideSelect);
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let select = cx.debug_bounds("wide").expect("the select is drawn");
        cx.simulate_click(select.center(), Modifiers::none());
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let item = cx.debug_bounds("item").expect("the menu is open");
        // The item sits inside the menu's padding, so it's a little narrower than the menu.
        assert!(item.size.width > select.size.width * 0.9, "item {item:?} in a menu under the select {select:?}");
    }
}
