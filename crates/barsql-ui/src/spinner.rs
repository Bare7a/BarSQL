use std::cell::Cell;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::{ActiveTheme, Icon};
use gpui_kit::*;

thread_local! {
    // The display frame an animation last redrew on, and whether its next one is awaited.
    static FRAME: Cell<Option<Instant>> = const { Cell::new(None) };
    static WAITING: Cell<bool> = const { Cell::new(false) };
}

// A redraw lays out the whole window, so displays past 100 Hz get one every second to fourth frame.
const STEP: Duration = Duration::from_millis(9);

static EPOCH: LazyLock<Instant> = LazyLock::new(Instant::now);

// How far through a `period` of seconds the clock is. In f64, as an f32 of seconds steps visibly after a few days.
fn phase(period: f64) -> f32 {
    (EPOCH.elapsed().as_secs_f64() / period).fract() as f32
}

fn animate(window: &Window, cx: &App) {
    if !WAITING.replace(true) {
        wait(FRAME.take().unwrap_or_else(|| cx.background_executor().now()), window);
    }
}

fn wait(since: Instant, window: &Window) {
    window.on_next_frame(move |window, cx| {
        let now = cx.background_executor().now();
        if now.saturating_duration_since(since) < STEP {
            return wait(since, window);
        }
        FRAME.set(Some(now));
        WAITING.set(false);
        window.refresh();
    });
}

// One turn a second. Reduced motion is on app-wide and freezes GPUI Kit's spinner, so this one keeps its own clock.
#[derive(IntoElement)]
pub struct Spinner {
    size: Rems,
}

impl Spinner {
    pub fn new(size: Rems) -> Self {
        Self { size }
    }
}

impl RenderOnce for Spinner {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        animate(window, cx);
        Icon::new(Lucide::LoaderCircle).size(self.size).transform(Transformation::rotate(percentage(phase(1.))))
    }
}

// An indeterminate progress line along the top of a relative parent. On its own clock, like the spinner.
#[derive(IntoElement)]
pub struct ProgressLine;

impl RenderOnce for ProgressLine {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        animate(window, cx);
        let along = phase(1.2);
        let accent = cx.theme().primary;
        div()
            .debug_selector(|| "run-progress".into())
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .h(px(2.))
            .overflow_hidden()
            .bg(accent.opacity(0.15))
            .child(div().absolute().top_0().bottom_0().left(relative(1.3 * along - 0.3)).w(relative(0.3)).bg(accent))
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;
    use std::time::Duration;

    use gpui_kit::{Context, IntoElement, Render, TestAppContext, VisualTestContext, Window, rems};

    use super::Spinner;
    use crate::test_support::Env;

    struct Loading(Rc<Cell<usize>>);

    impl Render for Loading {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            self.0.set(self.0.get() + 1);
            Spinner::new(rems(1.))
        }
    }

    // At 200 Hz every second display frame redraws.
    #[gpui_kit::test]
    fn a_spinner_skips_display_frames_under_its_step_apart(cx: &mut TestAppContext) {
        let _env = Env::new(cx);
        let draws = Rc::new(Cell::new(0));
        let (_, cx) = cx.add_window_view(|_, _| Loading(draws.clone()));
        let frame = |cx: &mut VisualTestContext| {
            cx.executor().advance_clock(Duration::from_millis(5));
            cx.update(|window, cx| window.simulate_next_frame(cx));
            draws.get()
        };
        let drawn = draws.get();
        assert_eq!(frame(cx), drawn);
        assert_eq!(frame(cx), drawn + 1);
        assert_eq!(frame(cx), drawn + 1);
        assert_eq!(frame(cx), drawn + 2);
    }
}
