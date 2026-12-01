use std::collections::HashSet;
use std::rc::Rc;
use std::time::{Duration, Instant};

use crate::form;
use crate::tokens::{ICON_SM, ICON_XS, RADIUS, TEXT_SM};
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::{ActiveTheme, Icon, IconName};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

// Over five, the oldest is dropped. A zero duration never expires.
const MAX_TOASTS: usize = 5;
const DEFAULT_DURATION: Duration = Duration::from_millis(3500);
const ERROR_DURATION: Duration = Duration::from_millis(7000);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToastKind {
    Info,
    Success,
    Error,
}

type OnAction = Rc<dyn Fn(&mut Window, &mut App)>;

#[derive(Clone)]
pub struct ToastAction {
    pub label: SharedString,
    pub on_click: OnAction,
}

struct Toast {
    id: u64,
    message: SharedString,
    kind: ToastKind,
    action: Option<ToastAction>,
    // Time left to show, None for one that stays.
    left: Option<Duration>,
    // When its countdown started, None while held.
    since: Option<Instant>,
    _expiry: Task<()>,
}

#[derive(Default)]
pub struct Toasts {
    items: Vec<Toast>,
    next_id: u64,
    hovered: HashSet<u64>,
}

impl Global for Toasts {}

pub fn success(message: impl Into<SharedString>, cx: &mut App) {
    push(message, ToastKind::Success, None, None, cx);
}

pub fn error(message: impl Into<SharedString>, cx: &mut App) {
    push(message, ToastKind::Error, None, None, cx);
}

pub fn info(message: impl Into<SharedString>, cx: &mut App) {
    push(message, ToastKind::Info, None, None, cx);
}

pub fn error_in(context: impl AsRef<str>, message: impl AsRef<str>, cx: &mut App) {
    error(format!("{}: {}", context.as_ref(), message.as_ref()), cx);
}

pub fn push(
    message: impl Into<SharedString>,
    kind: ToastKind,
    duration: Option<Duration>,
    action: Option<ToastAction>,
    cx: &mut App,
) {
    let message: SharedString = message.into();
    let message: SharedString = message.trim().to_string().into();
    if message.is_empty() {
        return;
    }
    let duration = duration.unwrap_or(if kind == ToastKind::Error { ERROR_DURATION } else { DEFAULT_DURATION });
    let left = (!duration.is_zero()).then_some(duration);
    let toasts = cx.default_global::<Toasts>();
    toasts.next_id += 1;
    let id = toasts.next_id;
    toasts.items.push(Toast { id, message, kind, action, left, since: None, _expiry: Task::ready(()) });
    let overflow = toasts.items.len().saturating_sub(MAX_TOASTS);
    toasts.items.drain(..overflow);
    sync(cx);
}

pub fn dismiss(id: u64, cx: &mut App) {
    if cx.has_global::<Toasts>() {
        cx.update_global::<Toasts, _>(|toasts, _| toasts.items.retain(|toast| toast.id != id));
        sync(cx);
    }
}

fn hover(id: u64, hovered: bool, cx: &mut App) {
    let toasts = cx.default_global::<Toasts>();
    match hovered {
        true => toasts.hovered.insert(id),
        false => toasts.hovered.remove(&id),
    };
    sync(cx);
}

// While any toast is under the pointer every countdown holds, so none slides out from under it.
fn sync(cx: &mut App) {
    let now = cx.background_executor().now();
    cx.update_global::<Toasts, _>(|toasts, cx| {
        let items = &mut toasts.items;
        toasts.hovered.retain(|id| items.iter().any(|toast| toast.id == *id));
        let held = !toasts.hovered.is_empty();
        for toast in items.iter_mut() {
            let Some(left) = toast.left else { continue };
            match (held, toast.since) {
                (true, Some(since)) => {
                    toast.left = Some(left.saturating_sub(now - since));
                    (toast.since, toast._expiry) = (None, Task::ready(()));
                }
                (false, None) => {
                    let id = toast.id;
                    toast.since = Some(now);
                    toast._expiry = cx.spawn(async move |cx| {
                        cx.background_executor().timer(left).await;
                        cx.update(|cx| dismiss(id, cx));
                    });
                }
                _ => {}
            }
        }
    });
}

#[cfg(test)]
pub fn action(index: usize, cx: &App) -> Option<ToastAction> {
    cx.try_global::<Toasts>()?.items.get(index)?.action.clone()
}

#[cfg(test)]
pub fn messages(cx: &App) -> Vec<(ToastKind, String)> {
    cx.try_global::<Toasts>()
        .map(|toasts| toasts.items.iter().map(|toast| (toast.kind, toast.message.to_string())).collect())
        .unwrap_or_default()
}

// Newest on top.
pub fn render(window: &Window, cx: &App) -> Option<AnyElement> {
    let toasts = cx.try_global::<Toasts>().filter(|toasts| !toasts.items.is_empty())?;
    let theme = cx.theme();
    let rem = window.rem_size();
    let max_width = (rem * 27.692).min(window.viewport_size().width - px(32.));
    let items = toasts.items.iter().map(|toast| {
        let id = toast.id;
        // The icon tells the kinds apart by shape too, not by the stripe's colour alone.
        let (stripe, icon) = match toast.kind {
            ToastKind::Info => (theme.primary, Icon::new(IconName::Info)),
            ToastKind::Success => (theme.success, Icon::new(IconName::CircleCheck)),
            ToastKind::Error => (theme.danger, Icon::new(Lucide::CircleAlert)),
        };
        h_row()
            .id(("toast", id as usize))
            .debug_selector(move || format!("toast-{id}"))
            .on_hover(move |hovered, _, cx| hover(id, *hovered, cx))
            .gap(rems(0.769))
            .pl(rem * 0.923 + px(2.))
            .pr(rems(0.923))
            .py(rems(0.769))
            .bg(theme.popover)
            .text_color(theme.foreground)
            .border_1()
            .border_color(theme.border)
            .rounded(RADIUS)
            .occlude()
            .child(div().w(px(3.)).h_full().absolute().left_0().top_0().bottom_0().rounded_l(RADIUS).bg(stripe))
            .child(icon.size(ICON_SM).flex_none().text_color(stripe))
            .child(div().flex_1().min_w_0().child(toast.message.clone()))
            .when_some(toast.action.clone(), |el, action| {
                el.child(
                    div()
                        .id(("toast-action", id as usize))
                        .flex_none()
                        .px(rems(0.615))
                        .py(rems(0.231))
                        .rounded(RADIUS)
                        .bg(theme.primary)
                        .text_color(theme.primary_foreground)
                        .text_size(TEXT_SM)
                        .cursor_pointer()
                        .child(action.label.clone())
                        .on_click(move |_, window, cx| {
                            (action.on_click)(window, cx);
                            dismiss(id, cx);
                        }),
                )
            })
            .child(
                div()
                    .id(("toast-dismiss", id as usize))
                    .flex_none()
                    .size(rems(form::TOOL_REM))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(RADIUS)
                    .text_color(theme.muted_foreground)
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.accent).text_color(theme.foreground))
                    .child(Icon::new(IconName::Close).size(ICON_XS))
                    .on_click(move |_, _, cx| dismiss(id, cx)),
            )
    });
    Some(
        div()
            .absolute()
            .bottom(px(32.))
            .left(px(16.))
            .max_w(max_width)
            .flex()
            .flex_col_reverse()
            .gap(rems(0.615))
            .children(items)
            .into_any_element(),
    )
}

fn h_row() -> Div {
    div().relative().flex().flex_row().items_center()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use gpui_kit::{
        App, Context, IntoElement, Modifiers, ParentElement as _, Render, Styled as _, TestAppContext, Window, div,
        point, px,
    };

    use super::{ToastKind, error, hover, messages, push, success};
    use crate::test_support::Env;

    fn shown(cx: &mut App) -> Vec<String> {
        messages(cx).into_iter().map(|(_, message)| message).collect()
    }

    fn wait(cx: &mut TestAppContext, ms: u64) {
        cx.executor().advance_clock(Duration::from_millis(ms));
        cx.run_until_parked();
    }

    #[gpui_kit::test]
    fn a_hovered_toast_holds_every_countdown_until_the_pointer_leaves(cx: &mut TestAppContext) {
        cx.update(|cx| success("first", cx));
        wait(cx, 1000);
        cx.update(|cx| {
            success("second", cx);
            hover(1, true, cx);
        });
        wait(cx, 10_000);
        cx.update(|cx| success("third", cx));
        wait(cx, 10_000);
        assert_eq!(cx.update(shown), ["first", "second", "third"], "nothing expires under the pointer");

        cx.update(|cx| hover(1, false, cx));
        wait(cx, 2400);
        assert_eq!(cx.update(shown), ["first", "second", "third"], "the first had 2.5 s left");
        wait(cx, 200);
        assert_eq!(cx.update(shown), ["second", "third"]);
        wait(cx, 1000);
        assert!(cx.update(shown).is_empty(), "the others had a whole 3.5 s");
    }

    #[gpui_kit::test]
    fn dismissing_the_hovered_toast_lets_the_rest_go(cx: &mut TestAppContext) {
        cx.update(|cx| {
            success("first", cx);
            success("second", cx);
            hover(2, true, cx);
            super::dismiss(2, cx);
        });
        wait(cx, 3500);
        assert!(cx.update(shown).is_empty(), "no pointer is left over a toast");
    }

    struct Stack;

    impl Render for Stack {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div().size_full().children(super::render(window, cx))
        }
    }

    #[gpui_kit::test]
    fn the_pointer_on_a_drawn_toast_holds_it(cx: &mut TestAppContext) {
        let _env = Env::new(cx);
        let (_, cx) = cx.add_window_view(|_, _| Stack);
        cx.update(|_, cx| success("saved", cx));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let toast = cx.debug_bounds("toast-1").expect("the toast is drawn");
        cx.simulate_mouse_move(toast.center(), None, Modifiers::none());
        wait(cx, 10_000);
        assert_eq!(cx.update(|_, cx| shown(cx)), ["saved"], "held under the pointer");
        cx.simulate_mouse_move(point(px(1.), px(1.)), None, Modifiers::none());
        wait(cx, 3500);
        assert!(cx.update(|_, cx| shown(cx)).is_empty(), "gone once the pointer moved off");
    }

    #[gpui_kit::test]
    fn five_at_most_and_errors_linger_longer(cx: &mut TestAppContext) {
        cx.update(|cx| {
            for n in 1..=6 {
                push(format!("  note {n} "), ToastKind::Info, None, None, cx);
            }
            push("   ", ToastKind::Info, None, None, cx);
        });
        let shown: Vec<String> = cx.update(|cx| messages(cx)).into_iter().map(|(_, m)| m).collect();
        assert_eq!(shown, ["note 2", "note 3", "note 4", "note 5", "note 6"], "trimmed, blank skipped, oldest dropped");

        cx.update(|cx| {
            super::dismiss(u64::MAX, cx);
            error("broken", cx);
            success("saved", cx);
            push("sticky", ToastKind::Info, Some(Duration::ZERO), None, cx);
        });
        cx.executor().advance_clock(Duration::from_millis(3500));
        cx.run_until_parked();
        let shown = cx.update(|cx| messages(cx));
        assert_eq!(shown, [(ToastKind::Error, "broken".to_string()), (ToastKind::Info, "sticky".to_string())]);
        cx.executor().advance_clock(Duration::from_millis(3500));
        cx.run_until_parked();
        assert_eq!(cx.update(|cx| messages(cx)), [(ToastKind::Info, "sticky".to_string())]);
    }
}
