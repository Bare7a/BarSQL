use std::ops::Range;

use gpui_kit::component::dialog::Dialog;
use gpui_kit::component::input::{Enter, InputEvent, InputState, MoveDown, MoveUp};
use gpui_kit::component::{ActiveTheme, WindowExt, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::form;
use crate::modal::{self, AtTop as _};
use crate::tokens::RADIUS_LG;

// The shell Ctrl+P and the command palette share: a search field over a list with a cursor.
pub(crate) trait Launcher: Render + Sized {
    fn input(&self) -> &Entity<InputState>;
    fn active(&self) -> usize;
    fn set_active(&mut self, ix: usize);
    fn len(&self) -> usize;
    fn step(&mut self, down: bool, window: &mut Window, cx: &mut Context<Self>);
    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>);

    // Results can shrink while typing, so clamp the active row on read.
    fn active_ix(&self) -> usize {
        self.active().min(self.len().saturating_sub(1))
    }

    // False with nothing listed.
    fn move_cursor(&mut self, down: bool) -> bool {
        if self.len() == 0 {
            return false;
        }
        let current = self.active_ix();
        self.set_active(if down { (current + 1).min(self.len() - 1) } else { current.saturating_sub(1) });
        true
    }
}

pub(crate) fn input<V: Launcher>(
    placeholder: SharedString,
    window: &mut Window,
    cx: &mut Context<V>,
    on_change: impl Fn(&mut V, String, &mut Window, &mut Context<V>) + 'static,
) -> (Entity<InputState>, Subscription) {
    let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
    let subscription = cx.subscribe_in(&input, window, move |this, input, event: &InputEvent, window, cx| {
        if matches!(event, InputEvent::Change) {
            let query = input.read(cx).value().to_string();
            on_change(this, query, window, cx);
        }
    });
    (input, subscription)
}

// Converts character ranges to byte ranges.
fn byte_ranges(text: &str, ranges: &[Range<usize>]) -> Vec<Range<usize>> {
    let offsets: Vec<usize> = text.char_indices().map(|(at, _)| at).chain([text.len()]).collect();
    ranges.iter().filter_map(|range| Some(*offsets.get(range.start)?..*offsets.get(range.end)?)).collect()
}

// `ranges` count characters.
pub(crate) fn label(text: &str, ranges: &[Range<usize>], cx: &App) -> StyledText {
    let theme = cx.theme();
    let highlight =
        HighlightStyle { color: Some(theme.foreground.blend(theme.primary.opacity(0.7))), ..Default::default() };
    StyledText::new(text.to_string())
        .with_highlights(byte_ranges(text, ranges).into_iter().map(|range| (range, highlight)))
}

pub(crate) fn row<V: Launcher>(el: Stateful<Div>, ix: usize, active: bool, cx: &mut Context<V>) -> Stateful<Div> {
    let accent = cx.theme().accent;
    el.cursor_pointer()
        .when(active, |el| el.bg(accent))
        .hover(|style| style.bg(accent))
        .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
            if *hovered && this.active() != ix {
                this.set_active(ix);
                cx.notify();
            }
        }))
        .on_click(cx.listener(move |this, _, window, cx| {
            this.set_active(ix);
            this.confirm(window, cx);
        }))
}

// The arrows, Enter and the search field; the caller adds the list.
pub(crate) fn frame<V: Launcher>(this: &V, key_context: &'static str, window: &mut Window, cx: &mut Context<V>) -> Div {
    let border = cx.theme().border;
    v_flex()
        .key_context(key_context)
        .capture_action(cx.listener(|this, _: &MoveUp, window, cx| {
            cx.stop_propagation();
            this.step(false, window, cx);
        }))
        .capture_action(cx.listener(|this, _: &MoveDown, window, cx| {
            cx.stop_propagation();
            this.step(true, window, cx);
        }))
        .on_action(cx.listener(|this, _: &Enter, window, cx| this.confirm(window, cx)))
        .child(
            div()
                .p(rems(0.769))
                .border_b_1()
                .border_color(border)
                .child(Styled::h(form::input(this.input(), window, cx), rems(2.462))),
        )
}

pub(crate) fn open<V: Launcher>(
    view: &Entity<V>,
    window: &mut Window,
    cx: &mut App,
    with: impl Fn(Dialog) -> Dialog + 'static,
) {
    let dialog = view.clone();
    window.open_dialog(cx, move |modal, window, cx| {
        let rem = window.rem_size();
        with(
            modal
                .w(rem * modal::LAUNCHER_REM)
                .at_top(rem * 5.5, window)
                .p_0()
                .bg(cx.theme().sidebar)
                .rounded(RADIUS_LG)
                .close_button(false)
                .on_ok(|_, _, _| false)
                .child(dialog.clone()),
        )
    });
    let input = view.read(cx).input().clone();
    window.defer(cx, move |window, cx| input.update(cx, |state, cx| state.focus(window, cx)));
}
