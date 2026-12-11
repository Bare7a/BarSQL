use std::io;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use barsql_app::update::{self, InstallEvent, Release, Stage, Staged, UpdateFailure};
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::scroll::ScrollbarAxis;
use gpui_kit::component::text::TextView;
use gpui_kit::component::{ActiveTheme, Icon, Sizable, StyledExt, WindowExt, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::form;
use crate::i18n::{bytes, t, t_with};
use crate::modal::{self, Modal};
use crate::scrollbars::HoverScrollbar as _;
use crate::spinner::Spinner;
use crate::toast::{self, ToastAction, ToastKind};
use crate::tokens::{ICON_MD, ICON_SM, RADIUS};
use crate::workspace;

const STARTUP_DELAY: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Transfer {
    pub written: u64,
    pub total: u64,
    pub rate: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub enum UpdateState {
    Checking,
    UpToDate,
    Available(Release),
    Downloading(Release, Option<Transfer>),
    Verifying(Release),
    Installing(Release),
    Ready(Release, Staged),
    Failed { stage: Stage, message: String, release: Option<Release> },
}

impl UpdateState {
    fn release(&self) -> Option<&Release> {
        match self {
            Self::Available(release)
            | Self::Downloading(release, _)
            | Self::Verifying(release)
            | Self::Installing(release)
            | Self::Ready(release, _) => Some(release),
            Self::Failed { release, .. } => release.as_ref(),
            _ => None,
        }
    }

    fn installing(&self) -> bool {
        matches!(self, Self::Downloading(..) | Self::Verifying(_) | Self::Installing(_) | Self::Ready(..))
    }
}

// Lasts for the session only.
#[derive(Default)]
struct Skipped(Option<String>);

impl Global for Skipped {}

fn is_skipped(version: &str, cx: &App) -> bool {
    cx.try_global::<Skipped>().and_then(|skipped| skipped.0.as_deref()) == Some(version)
}

// Keeps the dialog alive past its window, so Close leaves a download running and Check for Updates
// reopens it where it left off.
pub(crate) struct Flow(Entity<UpdateDialog>);

impl Global for Flow {}

pub(crate) fn flow(cx: &App) -> Option<Entity<UpdateDialog>> {
    cx.try_global::<Flow>().map(|flow| flow.0.clone())
}

// The status bar's word on the update, from where the flow stands.
#[derive(Debug, Clone, PartialEq)]
pub enum UpdateChip {
    Available(String),
    Downloading(Option<u8>),
    Ready,
    Failed,
}

// A failed check stays quiet, as the next launch checks again. A failed download or install doesn't.
pub(crate) fn chip_for(state: &UpdateState, skipped: Option<&str>) -> Option<UpdateChip> {
    match state {
        UpdateState::Checking | UpdateState::UpToDate | UpdateState::Failed { stage: Stage::Check, .. } => None,
        UpdateState::Available(release) => {
            (skipped != Some(release.version.as_str())).then(|| UpdateChip::Available(release.version.clone()))
        }
        UpdateState::Downloading(_, Some(Transfer { written, total, .. })) if *total > 0 => {
            Some(UpdateChip::Downloading(Some(percent_done(*written, *total))))
        }
        UpdateState::Downloading(..) | UpdateState::Verifying(_) | UpdateState::Installing(_) => {
            Some(UpdateChip::Downloading(None))
        }
        UpdateState::Ready(..) => Some(UpdateChip::Ready),
        UpdateState::Failed { .. } => Some(UpdateChip::Failed),
    }
}

// Rounded down, so the dialog and the status bar show the same number and neither says 100% early.
pub(crate) fn percent_done(written: u64, total: u64) -> u8 {
    (written.saturating_mul(100) / total).min(100) as u8
}

pub fn chip(cx: &App) -> Option<UpdateChip> {
    let skipped = cx.try_global::<Skipped>().and_then(|skipped| skipped.0.as_deref());
    chip_for(&flow(cx)?.read(cx).state, skipped)
}

// BARSQL_UPDATE_API points the check at a test server.
fn api_base() -> String {
    std::env::var("BARSQL_UPDATE_API").ok().filter(|base| !base.is_empty()).unwrap_or(update::GITHUB_API.into())
}

fn check(base: String, cx: &App) -> Task<Result<Option<Release>, String>> {
    cx.background_spawn(async move {
        let kind = update::install().kind;
        update::check(&base, barsql_app::VERSION, kind, update::platform(), update::arch())
    })
}

// The last argument is the macOS password prompt.
type Apply = Rc<dyn Fn(&Release, &Path, &str) -> io::Result<()>>;

pub struct UpdateDialog {
    base: String,
    state: UpdateState,
    task: Task<()>,
    stop: Arc<AtomicBool>,
    apply: Apply,
    notes_scroll: ScrollHandle,
    // Why the last try to install the offered release didn't take.
    failure: Option<UpdateFailure>,
}

impl Drop for UpdateDialog {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl UpdateDialog {
    fn new(base: String, state: Option<UpdateState>, cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            base,
            state: UpdateState::Checking,
            task: Task::ready(()),
            stop: Arc::default(),
            apply: Rc::new(|release, staged, prompt| {
                update::spawn_helper(update::install(), staged, &release.version, prompt)
            }),
            notes_scroll: ScrollHandle::new(),
            failure: None,
        };
        match state {
            Some(state) => this.state = state,
            None => this.start(cx),
        }
        this.note_failure();
        this
    }

    // Shown once: the record goes as the offer comes up.
    fn note_failure(&mut self) {
        if let UpdateState::Available(release) = &self.state
            && self.failure.is_none()
            && let Some(failure) = update::update_failure().filter(|failure| failure.version == release.version)
        {
            update::dismiss_update_failure();
            self.failure = Some(failure);
        }
    }

    fn start(&mut self, cx: &mut Context<Self>) {
        self.state = UpdateState::Checking;
        cx.notify();
        let task = check(self.base.clone(), cx);
        self.task = cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.state = match result {
                    Ok(Some(release)) if !is_skipped(&release.version, cx) => UpdateState::Available(release),
                    Ok(_) => UpdateState::UpToDate,
                    Err(message) => UpdateState::Failed { stage: Stage::Check, message, release: None },
                };
                cx.notify();
            });
        });
    }

    fn retry(&mut self, cx: &mut Context<Self>) {
        match &self.state {
            UpdateState::Failed { release: Some(_), .. } => self.install(cx),
            _ => self.start(cx),
        }
    }

    fn install(&mut self, cx: &mut Context<Self>) {
        let Some(release) = self.state.release().cloned() else { return };
        self.stop.store(true, Ordering::Relaxed);
        let stop = Arc::new(AtomicBool::new(false));
        self.stop = stop.clone();
        self.state = UpdateState::Downloading(release.clone(), None);
        cx.notify();
        let (events, received) = async_channel::unbounded();
        let job = cx.background_spawn({
            let release = release.clone();
            async move {
                update::download_and_stage(&release, &stop, |event| {
                    let _ = events.try_send(event);
                })
            }
        });
        self.task = cx.spawn(async move |this, cx| {
            while let Ok(event) = received.recv().await {
                let state = match event {
                    InstallEvent::Downloading { written, total, rate } => {
                        UpdateState::Downloading(release.clone(), Some(Transfer { written, total, rate }))
                    }
                    InstallEvent::Verifying => UpdateState::Verifying(release.clone()),
                    InstallEvent::Installing => UpdateState::Installing(release.clone()),
                };
                if this.update(cx, |this, cx| this.set_state(state, cx)).is_err() {
                    return;
                }
            }
            let state = match job.await {
                Ok(staged) => UpdateState::Ready(release, staged),
                Err(error) => {
                    UpdateState::Failed { stage: error.stage, message: error.message, release: Some(release) }
                }
            };
            let _ = this.update(cx, |this, cx| this.set_state(state, cx));
        });
    }

    fn set_state(&mut self, state: UpdateState, cx: &mut Context<Self>) {
        self.state = state;
        self.note_failure();
        cx.notify();
    }

    // Quitting rolls back open transactions, so with one open this asks like Quit, and Cancel leaves the update staged.
    fn restart(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.state, UpdateState::Ready(..)) {
            return;
        }
        let this = cx.entity().downgrade();
        workspace::before_quit(window, cx, move |_, cx| {
            let _ = this.update(cx, |this, cx| this.hand_over(cx));
        });
    }

    // The helper waits for this process to exit, then puts the staged version in place.
    fn hand_over(&mut self, cx: &mut Context<Self>) {
        let UpdateState::Ready(release, staged) = &self.state else { return };
        match (self.apply)(release, &staged.path, &t(cx, "update.adminPrompt")) {
            Ok(()) => workspace::quit_now(cx),
            Err(error) => {
                let _ = std::fs::remove_dir_all(&staged.dir);
                let message = format!("spawn helper: {error}");
                let state = UpdateState::Failed { stage: Stage::Install, message, release: Some(release.clone()) };
                self.set_state(state, cx);
            }
        }
    }

    // Later checks this session treat the release as no update.
    fn skip(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let UpdateState::Available(release) = &self.state {
            cx.set_global(Skipped(Some(release.version.clone())));
        }
        window.close_dialog(cx);
    }

    // Enter presses the main button: Install, Try again or Restart. Elsewhere Close is the only button, so it closes.
    fn enter(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        match &self.state {
            UpdateState::Available(_) => self.install(cx),
            UpdateState::Failed { .. } => self.retry(cx),
            UpdateState::Ready(..) => self.restart(window, cx),
            _ => return true,
        }
        false
    }

    fn footer(&self, cx: &mut Context<Self>) -> Option<Div> {
        let close = Button::new("update-close")
            .large()
            .label(t(cx, "common.close"))
            .on_click(|_, window, cx| window.close_dialog(cx));
        let primary = |id: &'static str, label: &str| Button::new(id).large().primary().label(label.to_string());
        let footer = modal::footer(cx);
        match &self.state {
            UpdateState::Checking | UpdateState::Verifying(_) | UpdateState::Installing(_) => None,
            UpdateState::UpToDate | UpdateState::Downloading(..) => Some(footer.child(close)),
            UpdateState::Failed { .. } => Some(footer.child(close).child(
                primary("update-retry", &t(cx, "update.retry")).on_click(cx.listener(|this, _, _, cx| this.retry(cx))),
            )),
            UpdateState::Ready(..) => Some(
                footer.child(close).child(
                    primary("update-restart", &t(cx, "update.restart"))
                        .debug_selector(|| "update-restart".into())
                        .on_click(cx.listener(|this, _, window, cx| this.restart(window, cx))),
                ),
            ),
            UpdateState::Available(_) => Some(
                footer
                    .justify_between()
                    .child(
                        h_flex()
                            .gap(rems(0.615))
                            .child(
                                Button::new("update-skip")
                                    .large()
                                    .ghost()
                                    .label(t(cx, "update.skip"))
                                    .on_click(cx.listener(|this, _, window, cx| this.skip(window, cx))),
                            )
                            .child(
                                Button::new("update-remind")
                                    .large()
                                    .ghost()
                                    .label(t(cx, "update.remind"))
                                    .on_click(|_, window, cx| window.close_dialog(cx)),
                            ),
                    )
                    .child(
                        // Keeps right on a row of its own when the footer wraps.
                        h_flex().ml_auto().gap(rems(0.615)).child(close).child(
                            primary("update-install", &t(cx, "update.install"))
                                .on_click(cx.listener(|this, _, _, cx| this.install(cx))),
                        ),
                    ),
            ),
        }
    }

    fn title(&self, cx: &App) -> SharedString {
        t(
            cx,
            match &self.state {
                UpdateState::Checking => "update.checking",
                UpdateState::Available(_) => "update.available",
                UpdateState::Downloading(..) => "update.downloading",
                UpdateState::Verifying(_) => "update.verifying",
                UpdateState::Installing(_) => "update.installing",
                UpdateState::Ready(..) => "update.ready",
                UpdateState::UpToDate => "update.upToDate",
                UpdateState::Failed { .. } => "update.failed",
            },
        )
    }

    fn transfer(&self, transfer: Option<Transfer>, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let (label, rate, percent) = match transfer {
            None => (t(cx, "update.starting"), String::new(), None),
            Some(Transfer { written, total, rate }) => {
                let rate = if rate == 0 { String::new() } else { format!("{}/s", bytes(cx, rate as i64)) };
                if total > 0 {
                    let percent = percent_done(written, total);
                    let (written, total) = (bytes(cx, written as i64), bytes(cx, total as i64));
                    let label = t_with(
                        cx,
                        "update.progress",
                        &[("percent", &percent.to_string()), ("written", &written), ("total", &total)],
                    );
                    (label, rate, Some(percent as f32))
                } else {
                    (t_with(cx, "update.downloaded", &[("written", &bytes(cx, written as i64))]), rate, None)
                }
            }
        };
        v_flex()
            .gap(rems(0.462))
            .p(rems(0.769))
            .rounded(RADIUS)
            .border_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .justify_between()
                    .child(div().font_medium().child(label))
                    .child(div().text_color(theme.muted_foreground).child(rate)),
            )
            .child(form::progress_bar("update-progress", percent.map(|percent| percent / 100.)))
            .into_any_element()
    }
}

impl Render for UpdateDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let current = barsql_app::VERSION;
        let (icon, color) = match &self.state {
            UpdateState::Verifying(_) => (Lucide::CircleCheck, theme.primary),
            UpdateState::Ready(..) | UpdateState::UpToDate => (Lucide::CircleCheck, theme.success),
            UpdateState::Failed { .. } => (Lucide::TriangleAlert, theme.danger),
            _ => (Lucide::Download, theme.primary),
        };
        let subtitle = match &self.state {
            UpdateState::UpToDate => Some(format!("v{current}")),
            UpdateState::Failed { .. } => None,
            state => state.release().map(|release| {
                let size = match release.asset.size {
                    0 => String::new(),
                    size => format!(" · {}", bytes(cx, size as i64)),
                };
                format!("{current} → v{}{size}", release.version)
            }),
        };
        let spinner = |text: SharedString| {
            h_flex()
                .gap(rems(0.615))
                .text_color(theme.muted_foreground)
                .child(Spinner::new(ICON_SM))
                .child(text)
                .into_any_element()
        };
        let body = match &self.state {
            UpdateState::Checking => Some(spinner(t(cx, "update.contacting"))),
            UpdateState::Verifying(_) => Some(spinner(t(cx, "update.checksum"))),
            UpdateState::Installing(_) => Some(spinner(t(cx, "update.unpacking"))),
            UpdateState::Downloading(_, transfer) => Some(self.transfer(*transfer, cx)),
            UpdateState::Available(release) | UpdateState::Ready(release, _) if !release.notes.trim().is_empty() => {
                let notes = div()
                    .id("update-notes")
                    .max_h(rems(18.))
                    .overflow_y_scroll()
                    .track_scroll(&self.notes_scroll)
                    .p(rems(0.769))
                    .rounded(RADIUS)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.background)
                    .child(TextView::markdown("update-notes-text", release.notes.clone()));
                Some(
                    div()
                        .relative()
                        .child(notes)
                        .hover_scrollbar(&self.notes_scroll, ScrollbarAxis::Vertical)
                        .into_any_element(),
                )
            }
            UpdateState::Failed { stage, message, .. } => {
                let stage = t(cx, &format!("update.stage.{}", stage.key()));
                let text = t_with(cx, "update.during", &[("stage", &stage), ("message", message)]);
                Some(form::error(text, cx).into_any_element())
            }
            _ => None,
        };
        let failure = match (&self.state, &self.failure) {
            (UpdateState::Available(_), Some(failure)) => Some(
                div().debug_selector(|| "update-last-failure".into()).child(form::error(failure_text(failure, cx), cx)),
            ),
            _ => None,
        };
        v_flex()
            .child(
                modal::body()
                    .when_some(subtitle, |el, subtitle| {
                        el.child(
                            h_flex()
                                .gap(rems(0.615))
                                .child(Icon::new(icon).size(ICON_MD).text_color(color))
                                .child(div().text_color(theme.muted_foreground).child(subtitle)),
                        )
                    })
                    .children(failure)
                    .children(body),
            )
            .children(self.footer(cx))
    }
}

// The helper's last log line follows the reason, as it names the OS error.
pub(crate) fn failure_text(failure: &UpdateFailure, cx: &App) -> SharedString {
    let reason = t(cx, &format!("update.lastFailure.{}", failure.reason().key()));
    let text = t_with(cx, "update.lastFailure.text", &[("version", &failure.version), ("reason", &reason)]);
    match failure.detail.trim() {
        "" => text,
        detail => format!("{text} ({detail})").into(),
    }
}

// Scenarios stand in for the helper.
#[cfg(test)]
impl UpdateDialog {
    pub(crate) fn set_failure(&mut self, failure: UpdateFailure) {
        self.failure = Some(failure);
    }

    pub(crate) fn state(&self) -> &UpdateState {
        &self.state
    }

    pub(crate) fn set_apply(&mut self, apply: impl Fn(&Release, &Path, &str) -> io::Result<()> + 'static) {
        self.apply = Rc::new(apply);
    }
}

pub fn open(window: &mut Window, cx: &mut App) -> Entity<UpdateDialog> {
    open_in(api_base(), None, window, cx)
}

// A running or staged install reopens as it is. Passing a state skips the check, for screenshots and for reopening a
// release already found.
pub fn open_in(base: String, state: Option<UpdateState>, window: &mut Window, cx: &mut App) -> Entity<UpdateDialog> {
    let running = cx
        .try_global::<Flow>()
        .map(|flow| flow.0.clone())
        .filter(|view| state.is_none() && view.read(cx).state.installing());
    let view = running.unwrap_or_else(|| cx.new(|cx| UpdateDialog::new(base, state, cx)));
    cx.set_global(Flow(view.clone()));
    let dialog = view.clone();
    window.open_dialog(cx, move |frame, window, cx| {
        let title = dialog.read(cx).title(cx);
        let entry = dialog.clone();
        Modal::new("update", title)
            .build(frame, dialog.clone(), window, cx)
            .on_ok(move |_, window, cx| entry.update(cx, |dialog, cx| dialog.enter(window, cx)))
    });
    view
}

// The status bar's chip: the dialog where the flow stands, without checking again.
pub fn reopen(window: &mut Window, cx: &mut App) -> Entity<UpdateDialog> {
    match flow(cx).map(|flow| flow.read(cx).state.clone()) {
        Some(state) if state.installing() => open_in(api_base(), None, window, cx),
        Some(state @ (UpdateState::Available(_) | UpdateState::Failed { .. })) => {
            open_in(api_base(), Some(state), window, cx)
        }
        _ => open(window, cx),
    }
}

// Leaves the found release behind the toast, for the status bar. A dialog already open takes it in, so it stays the
// flow and a download started there stays in step. An install under way or staged stays as it is.
fn remember(base: String, release: Release, cx: &mut App) {
    match flow(cx) {
        Some(flow) if flow.read(cx).state.installing() => {}
        Some(flow) => flow.update(cx, |dialog, cx| dialog.set_state(UpdateState::Available(release), cx)),
        None => {
            let view = cx.new(|cx| UpdateDialog::new(base, Some(UpdateState::Available(release)), cx));
            cx.set_global(Flow(view));
        }
    }
}

pub fn check_on_startup(cx: &mut App) {
    check_after(api_base(), STARTUP_DELAY, cx);
}

fn check_after(base: String, delay: Duration, cx: &mut App) {
    cx.spawn(async move |cx| {
        cx.background_executor().timer(delay).await;
        let task = cx.update(|cx| check(base.clone(), cx));
        let Ok(Some(release)) = task.await else { return };
        cx.update(|cx| {
            if is_skipped(&release.version, cx) {
                return;
            }
            let message = t_with(cx, "toast.updateAvailable", &[("version", &release.version)]);
            let action = ToastAction {
                label: t(cx, "toast.update"),
                on_click: Rc::new(|window, cx| {
                    reopen(window, cx);
                }),
            };
            toast::push(message, ToastKind::Info, Some(Duration::ZERO), Some(action), cx);
            remember(base, release, cx);
        });
    })
    .detach();
}

#[cfg(test)]
mod tests;
