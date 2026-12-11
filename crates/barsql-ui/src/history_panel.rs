use std::rc::Rc;
use std::time::Duration;

use barsql_app::HISTORY_LIMIT;
use barsql_core::{ConnectionConfig, HistoryEntry};
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::base::ElementExt as _;
use gpui_kit::component::button::ButtonVariants;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::menu::{ContextMenuExt, PopupMenu, PopupMenuItem};
use gpui_kit::component::scroll::ScrollbarAxis;
use gpui_kit::component::{ActiveTheme, Icon, IconName, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use jiff::civil::Date;
use jiff::{Timestamp, ZonedDateTime};

use crate::dialogs::{self, Confirm};
use crate::form;
use crate::hover_card::joined;
use crate::i18n::{I18n, t, t_with};
use crate::list_nav::{self, LIST_INSET, ListNav, NavDelete, NavDown, NavFirst, NavLast, NavOpen, NavUp, ROW_INSET};
use crate::plan_tree::format_ms;
use crate::relative_time::{TimeBucket, format_relative_time, one_line_preview, time_bucket};
use crate::saved_queries;
use crate::scrollbars::HoverScrollbar as _;
use crate::state;
use crate::toast;
use crate::tokens::{DOT_SM, RADIUS, TEXT_2XS, TEXT_XS};

const FILTER_DEBOUNCE: Duration = Duration::from_millis(150);

pub enum HistoryEvent {
    Open { connection_id: String, sql: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Connection,
    All,
}

// A day caption, or `entries[entry]` shown at position `ix`.
#[derive(Clone, Copy)]
enum Row {
    Day(TimeBucket),
    Entry { entry: usize, ix: usize },
}

// What a row's height depends on, so an unchanged row keeps its measurement.
#[derive(PartialEq)]
enum RowKey {
    Day(TimeBucket),
    Entry(String),
}

// Splices only the rows that changed, so the list measures just those again.
fn splice_rows(scroll: &ListState, old: &[RowKey], new: &[RowKey]) {
    let p = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    let (old_rest, new_rest) = (&old[p..], &new[p..]);
    if old_rest.is_empty() && new_rest.is_empty() {
        return;
    }
    match old_rest.first().and_then(|first| new_rest.iter().position(|key| key == first)) {
        Some(k) => {
            let run = old_rest.iter().zip(&new_rest[k..]).take_while(|(a, b)| a == b).count();
            scroll.splice(p + run..old.len(), new.len() - (p + k + run));
            scroll.splice(p..p, k);
        }
        None => scroll.splice(p..old.len(), new.len() - p),
    }
    // A splice alone leaves new rows off screen unmeasured.
    scroll.remeasure_items(0..0);
}

// Shown as the Recent tab. Newest runs first, grouped by day.
pub struct HistoryPanel {
    connection_id: Option<String>,
    connections: Vec<ConnectionConfig>,
    scope: Scope,
    failed_only: bool,
    entries: Vec<Rc<HistoryEntry>>,
    // Filtered runs under their day captions, as of `day`.
    rows: Vec<Row>,
    keys: Vec<RowKey>,
    day: Date,
    #[cfg(test)]
    rendered: std::cell::Cell<usize>,
    filter: Entity<InputState>,
    needle: String,
    filter_task: Task<()>,
    nav: ListNav<ListState>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<HistoryEvent> for HistoryPanel {}

impl HistoryPanel {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let placeholder = t(cx, "sidebar.filterHistory");
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        let subscriptions = vec![
            cx.subscribe(&filter, |this, filter, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    let value = filter.read(cx).value().trim().to_lowercase();
                    this.filter_task = cx.spawn(async move |this, cx| {
                        cx.background_executor().timer(FILTER_DEBOUNCE).await;
                        let _ = this.update(cx, |this, cx| {
                            this.needle = value;
                            this.rebuild();
                            cx.notify();
                        });
                    });
                }
            }),
            cx.observe_global_in::<I18n>(window, |this, window, cx| {
                let placeholder = t(cx, "sidebar.filterHistory");
                this.filter.update(cx, |filter, cx| filter.set_placeholder(placeholder, window, cx));
            }),
        ];
        Self {
            connection_id: None,
            connections: Vec::new(),
            scope: Scope::Connection,
            failed_only: false,
            entries: Vec::new(),
            rows: Vec::new(),
            keys: Vec::new(),
            day: ZonedDateTime::now().date(),
            #[cfg(test)]
            rendered: Default::default(),
            filter,
            needle: String::new(),
            filter_task: Task::ready(()),
            // Measures every row so the scrollbar is sized right from the start.
            nav: ListNav::with_scroll(ListState::new(0, ListAlignment::Top, px(200.)).measure_all(), cx),
            _subscriptions: subscriptions,
        }
    }

    pub fn set_connection(&mut self, id: Option<String>, connections: Vec<ConnectionConfig>, cx: &mut Context<Self>) {
        self.connections = connections;
        if self.connection_id != id {
            self.connection_id = id;
            self.reload(cx);
        }
    }

    // Lists pending runs at once, then again once they're written, so one whose write failed goes.
    pub fn reload(&mut self, cx: &mut Context<Self>) {
        self.read_entries(cx);
        let bar = state::bar(cx);
        let written =
            state::spawn(cx, async move { tokio::task::spawn_blocking(move || bar.flush_history().is_ok()).await });
        cx.spawn(async move |this, cx| {
            written.await;
            this.update(cx, |panel, cx| panel.read_entries(cx)).ok();
        })
        .detach();
    }

    // An empty id lists every connection's runs.
    fn read_entries(&mut self, cx: &mut Context<Self>) {
        let id = match (self.scope, &self.connection_id) {
            (Scope::Connection, Some(id)) => id.clone(),
            _ => String::new(),
        };
        self.entries = state::bar(cx).query_history(&id, HISTORY_LIMIT).into_iter().map(Rc::new).collect();
        self.rebuild();
        cx.notify();
    }

    fn set_scope(&mut self, scope: Scope, cx: &mut Context<Self>) {
        self.scope = scope;
        self.reload(cx);
    }

    fn set_failed_only(&mut self, failed_only: bool, cx: &mut Context<Self>) {
        self.failed_only = failed_only;
        self.rebuild();
        cx.notify();
    }

    // Rebuilds the rows, keeping the scroll position.
    fn rebuild(&mut self) {
        self.rebuild_as_of(ZonedDateTime::now());
    }

    fn rebuild_as_of(&mut self, now: ZonedDateTime) {
        self.day = now.date();
        let (needle, failed_only) = (&self.needle, self.failed_only);
        let shown = self.entries.iter().enumerate().filter(|(_, e)| {
            (!failed_only || !e.success)
                && (needle.is_empty()
                    || e.sql.to_lowercase().contains(needle)
                    || e.error.to_lowercase().contains(needle))
        });
        let (mut rows, mut keys, mut last) = (Vec::new(), Vec::new(), None);
        for (ix, (entry, e)) in shown.enumerate() {
            let bucket = time_bucket(&e.executed_at, &now);
            if last != Some(bucket) {
                last = Some(bucket);
                rows.push(Row::Day(bucket));
                keys.push(RowKey::Day(bucket));
            }
            rows.push(Row::Entry { entry, ix });
            keys.push(RowKey::Entry(e.id.clone()));
        }
        self.rows = rows;
        let top = self.nav.scroll.logical_scroll_top();
        splice_rows(&self.nav.scroll, &self.keys, &keys);
        self.keys = keys;
        self.nav.scroll.scroll_to(top);
    }

    fn visible(&self) -> impl Iterator<Item = &HistoryEntry> {
        self.rows.iter().filter_map(|row| match *row {
            Row::Entry { entry, .. } => Some(&*self.entries[entry]),
            Row::Day(_) => None,
        })
    }

    // At once, with an Undo on the toast.
    fn delete(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(entry) = self.entries.iter().find(|entry| entry.id == id).map(|entry| (**entry).clone()) else {
            return;
        };
        let result = state::bar(cx).delete_query_history_entry(id);
        self.reload(cx);
        if let Err(error) = result {
            return toast::error_in(t(cx, "errors.deleteHistoryFailed"), error.message, cx);
        }
        let this = cx.entity().downgrade();
        let undo = toast::ToastAction {
            label: t(cx, "common.undo"),
            on_click: Rc::new(move |_, cx| {
                if let Err(error) = state::bar(cx).restore_query_history_entry(entry.clone()) {
                    toast::error(error.message, cx);
                }
                let _ = this.update(cx, |this, cx| this.reload(cx));
            }),
        };
        toast::push(t(cx, "toast.historyDeleted"), toast::ToastKind::Success, None, Some(undo), cx);
    }

    fn clear_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let all = self.scope == Scope::All;
        let id = if all { String::new() } else { self.connection_id.clone().unwrap_or_default() };
        if !all && id.is_empty() {
            dialogs::alert(t(cx, "errors.noConnection"), t(cx, "dialog.noDatabaseDescription"), window, cx);
            return;
        }
        let name = self.connections.iter().find(|c| c.id == id).map(|c| c.name.clone());
        let description = match name.filter(|_| !all) {
            Some(name) => t_with(cx, "dialog.clearHistoryDescription", &[("name", &name)]),
            None => t(cx, "dialog.clearHistoryDescriptionGeneric"),
        };
        let confirm = Confirm {
            title: t(cx, "dialog.clearHistoryTitle"),
            description,
            detail: None,
            confirm: t(cx, "dialog.clearHistoryConfirm"),
            danger: true,
        };
        let this = cx.entity().downgrade();
        dialogs::confirm(confirm, window, cx, move |window, cx| {
            if let Err(error) = state::bar(cx).clear_query_history(&id) {
                saved_queries::failed(error.message, "errors.generic", window, cx);
            }
            let _ = this.update(cx, |this, cx| this.reload(cx));
        });
    }

    fn save_as_query(connection_id: String, sql: String, window: &mut Window, cx: &mut App) {
        saved_queries::save_as_new(connection_id, sql, window, cx, |_, _, cx| {
            toast::success(t(cx, "toast.savedQuery"), cx);
        });
    }

    fn options_menu(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity().downgrade();
        let (scope, failed_only) = (self.scope, self.failed_only);
        let empty = self.entries.is_empty();
        form::sidebar_menu(
            form::options_button("history-options", t(cx, "tooltip.queryOptions")),
            move |menu, _, cx| {
                let pick = |target: Scope| {
                    let this = this.clone();
                    move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                        let _ = this.update(cx, |this, cx| this.set_scope(target, cx));
                    }
                };
                let (failed, clear) = (this.clone(), this.clone());
                menu.item(
                    PopupMenuItem::new(t(cx, "sidebar.scopeConnection"))
                        .icon(Icon::new(Lucide::Database))
                        .checked(scope == Scope::Connection)
                        .on_click(pick(Scope::Connection)),
                )
                .item(
                    PopupMenuItem::new(t(cx, "sidebar.scopeAll"))
                        .icon(Icon::new(IconName::Globe))
                        .checked(scope == Scope::All)
                        .on_click(pick(Scope::All)),
                )
                .separator()
                .item(
                    PopupMenuItem::new(t(cx, "sidebar.failedOnly"))
                        .icon(Icon::new(Lucide::CircleAlert))
                        .checked(failed_only)
                        .on_click(move |_, _, cx| {
                            let _ = failed.update(cx, |this, cx| this.set_failed_only(!failed_only, cx));
                        }),
                )
                .separator()
                .item(
                    crate::context_menu::danger_item(t(cx, "sidebar.clearHistory"), Lucide::Trash, cx)
                        .disabled(empty)
                        .on_click(move |_, window, cx| {
                            let _ = clear.update(cx, |this, cx| this.clear_all(window, cx));
                        }),
                )
            },
        )
    }

    fn row_menu(
        &self,
        entry: &Rc<HistoryEntry>,
        cx: &mut Context<Self>,
    ) -> impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static {
        let this = cx.entity().downgrade();
        let entry = entry.clone();
        move |menu, _, cx| {
            let (open, delete) = (this.clone(), this.clone());
            let (opened, saved, copied, deleted) = (entry.clone(), entry.clone(), entry.clone(), entry.clone());
            menu.item(PopupMenuItem::new(t(cx, "sidebar.openQuery")).on_click(move |_, _, cx| {
                let event = HistoryEvent::Open { connection_id: opened.connection_id.clone(), sql: opened.sql.clone() };
                let _ = open.update(cx, |_, cx| cx.emit(event));
            }))
            .item(PopupMenuItem::new(t(cx, "sidebar.saveAsQuery")).on_click(move |_, window, cx| {
                Self::save_as_query(saved.connection_id.clone(), saved.sql.clone(), window, cx)
            }))
            .item(PopupMenuItem::new(t(cx, "sidebar.copySql")).on_click(move |_, _, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(copied.sql.clone()));
                toast::success(t(cx, "toast.copiedClipboard"), cx);
            }))
            .separator()
            .item(crate::context_menu::danger_item(t(cx, "common.delete"), Lucide::Trash, cx).on_click(
                move |_, _, cx| {
                    let _ = delete.update(cx, |this, cx| this.delete(&deleted.id, cx));
                },
            ))
        }
    }

    // Entry ids with their row in the list. Day captions count as rows.
    fn nav_rows(&self) -> Vec<(String, usize)> {
        let rows = self.rows.iter().enumerate();
        rows.filter_map(|(row, kind)| match *kind {
            Row::Entry { entry, .. } => Some((self.entries[entry].id.clone(), row)),
            Row::Day(_) => None,
        })
        .collect()
    }

    #[cfg(test)]
    pub fn focus_list(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.nav.focus_list(window, cx);
    }

    #[cfg(test)]
    pub(crate) fn listed(&self) -> Vec<String> {
        self.visible().map(|entry| entry.sql.clone()).collect()
    }

    #[cfg(test)]
    pub fn show_entries(&mut self, entries: Vec<HistoryEntry>, cx: &mut Context<Self>) {
        self.scope = Scope::All;
        self.entries = entries.into_iter().map(Rc::new).collect();
        self.rebuild();
        cx.notify();
    }

    fn step(&mut self, step: isize, cx: &mut Context<Self>) {
        let rows = self.nav_rows();
        self.nav.step(&rows, step);
        cx.notify();
    }

    fn nav_entry(&self) -> Option<HistoryEntry> {
        let id = self.nav.cursor()?;
        self.visible().find(|entry| entry.id == id).cloned()
    }

    // Pads its own sides, since a `list` pads only its ends.
    fn render_row(
        &self,
        row: usize,
        now_ms: i64,
        clearance: Pixels,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        #[cfg(test)]
        self.rendered.set(self.rendered.get() + 1);
        let element = match self.rows.get(row) {
            Some(Row::Day(bucket)) => form::caption(t(cx, bucket.label_key()), cx)
                .px(rems(0.462))
                .pt(rems(0.462))
                .pb(rems(0.231))
                .into_any_element(),
            Some(&Row::Entry { entry, ix }) => {
                self.render_entry(ix, &self.entries[entry], now_ms, clearance, window, cx)
            }
            None => return div().into_any_element(),
        };
        let last = row + 1 == self.rows.len();
        div().px(LIST_INSET).when(last, |el| el.pb(LIST_INSET)).child(element).into_any_element()
    }

    fn render_entry(
        &self,
        ix: usize,
        entry: &Rc<HistoryEntry>,
        now_ms: i64,
        clearance: Pixels,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let ring = self.nav.ringed(&entry.id, window);
        let theme = cx.theme().clone();
        let lang = cx.global::<I18n>().lang();
        let connection =
            saved_queries::where_it_runs(&self.connections, &entry.connection_id, self.scope == Scope::All);
        let meta = meta(entry, connection.as_deref(), lang, now_ms);
        let error = (!entry.success && !entry.error.is_empty()).then(|| one_line_preview(&entry.error, 100));
        let (opened, saved, deleted) = (entry.clone(), entry.clone(), entry.clone());
        let menu = self.row_menu(entry, cx);
        h_flex()
            .id(SharedString::from(format!("history-{ix}-{}", entry.id)))
            .debug_selector(move || format!("history-row-{ix}"))
            .group("history-row")
            .relative()
            .w_full()
            .px(ROW_INSET)
            .py(rems(0.231))
            .rounded(RADIUS)
            .gap(rems(0.462))
            .items_start()
            .cursor_pointer()
            .hover(|s| s.bg(theme.sidebar_accent))
            .child(div().flex_none().mt(rems(0.462)).size(DOT_SM).rounded_full().bg(if entry.success {
                theme.success
            } else {
                theme.danger
            }))
            .child(
                v_flex()
                    .debug_selector(move || format!("history-text-{ix}"))
                    .flex_1()
                    .min_w_0()
                    // Without the ellipsis, the clamp leaves the rest on the last line, clipped mid-glyph.
                    .child(
                        div()
                            .line_clamp(2)
                            .text_ellipsis()
                            .text_size(TEXT_XS)
                            .line_height(relative(1.45))
                            .font_family(theme.mono_font_family.clone())
                            .child(one_line_preview(&entry.sql, 120)),
                    )
                    .child(div().truncate().text_size(TEXT_2XS).text_color(theme.muted_foreground).child(meta))
                    .children(error.map(|e| div().truncate().text_size(TEXT_2XS).text_color(theme.danger).child(e))),
            )
            .child(
                list_nav::hover_actions("history-row", ROW_INSET, cx)
                    .pr(clearance)
                    .child(
                        list_nav::row_button(SharedString::from(format!("history-save-{ix}")), Lucide::BookmarkPlus)
                            .tooltip(t(cx, "sidebar.saveAsQuery"))
                            .on_click(move |_, window, cx| {
                                cx.stop_propagation();
                                Self::save_as_query(saved.connection_id.clone(), saved.sql.clone(), window, cx);
                            }),
                    )
                    .child(
                        list_nav::row_button(SharedString::from(format!("history-delete-{ix}")), Lucide::Trash)
                            .danger()
                            .outline()
                            .debug_selector(move || format!("history-delete-{ix}"))
                            .tooltip(t(cx, "tooltip.deleteHistory"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.delete(&deleted.id, cx);
                            })),
                    ),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener({
                    let id = entry.id.clone();
                    move |this, _, window, cx| this.nav.pick(&id, window, cx)
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener({
                    let id = entry.id.clone();
                    move |this, _, window, cx| {
                        this.nav.point_at(&id, window, cx);
                        cx.notify();
                    }
                }),
            )
            .when(ring, |el| list_nav::ring(el, cx))
            .on_click(cx.listener(move |_, _, _, cx| {
                cx.emit(HistoryEvent::Open { connection_id: opened.connection_id.clone(), sql: opened.sql.clone() })
            }))
            .context_menu(menu)
            .into_any_element()
    }
}

// When it ran, how long it took and, in the All scope, on which connection.
fn meta(entry: &HistoryEntry, connection: Option<&str>, lang: &str, now_ms: i64) -> String {
    let when = format_relative_time(&entry.executed_at, lang, now_ms);
    joined([when, format_ms(Some(entry.duration_ms as f64), lang), connection.unwrap_or_default().to_string()])
}

impl Render for HistoryPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let field = div()
            .debug_selector(|| "history-filter".into())
            .child(form::search_input(&self.filter, window, cx).cleanable(true));
        let filter_bar = form::filter_bar(field).child(self.options_menu(cx));
        // The captions go by today's date, so rows laid out before midnight are laid out again.
        if ZonedDateTime::now().date() != self.day {
            self.rebuild();
        }
        let body = if self.entries.is_empty() {
            form::empty_state(Some(Icon::new(Lucide::Clock)), t(cx, "sidebar.noQueryHistory"), cx).into_any_element()
        } else if self.rows.is_empty() {
            form::empty_state(None, t(cx, "sidebar.noMatches"), cx).into_any_element()
        } else {
            let now_ms = Timestamp::now().as_millisecond();
            // Read now: the list can't be read while it builds its rows.
            let clearance = self.nav.clearance(ROW_INSET, LIST_INSET, window);
            let rows = list(
                self.nav.scroll.clone(),
                cx.processor(move |this, row, window, cx| this.render_row(row, now_ms, clearance, window, cx)),
            )
            .size_full();
            div()
                .debug_selector(|| "history-list".into())
                .key_context(list_nav::CONTEXT)
                .track_focus(&self.nav.focus)
                .relative()
                .size_full()
                .on_action(cx.listener(|this, _: &NavUp, _, cx| this.step(-1, cx)))
                .on_action(cx.listener(|this, _: &NavDown, _, cx| this.step(1, cx)))
                .on_action(cx.listener(|this, _: &NavFirst, _, cx| this.step(isize::MIN, cx)))
                .on_action(cx.listener(|this, _: &NavLast, _, cx| this.step(isize::MAX, cx)))
                .on_action(cx.listener(|this, _: &NavOpen, _, cx| {
                    if let Some(entry) = this.nav_entry() {
                        cx.emit(HistoryEvent::Open { connection_id: entry.connection_id, sql: entry.sql });
                    }
                }))
                .on_action(cx.listener(|this, _: &NavDelete, _, cx| {
                    if let Some(entry) = this.nav_entry() {
                        this.delete(&entry.id, cx);
                    }
                }))
                .child(rows)
                .on_prepaint(self.nav.clearance.watch(self.nav.scroll.clone()))
                .hover_scrollbar(&self.nav.scroll, ScrollbarAxis::Vertical)
                .into_any_element()
        };
        v_flex().size_full().child(filter_bar).child(div().flex_1().min_h_0().child(body))
    }
}

#[cfg(test)]
mod tests {
    use barsql_core::HistoryEntry;
    use gpui_kit::{App, TestAppContext};
    use jiff::{SignedDuration, Timestamp, ZonedDateTime};

    use super::{HistoryPanel, Row, meta};
    use crate::relative_time::TimeBucket;
    use crate::test_support::{Env, in_root};

    #[gpui_kit::test]
    fn recent_lists_every_run_the_store_keeps(cx: &mut TestAppContext) {
        let env = Env::new(cx);
        let id = env.connection.id.clone();
        let now = Timestamp::now();
        for n in 0..300 {
            let entry = HistoryEntry {
                id: format!("h{n}"),
                connection_id: id.clone(),
                sql: format!("SELECT {n}"),
                executed_at: (now - SignedDuration::from_mins(n)).to_string(),
                success: true,
                ..Default::default()
            };
            env.bar.restore_query_history_entry(entry).unwrap();
        }
        let (panel, cx) = in_root(cx, HistoryPanel::new);
        let connections = env.bar.list_connections();
        panel.update(cx, |panel, cx| panel.set_connection(Some(id), connections, cx));
        let listed = panel.read_with(cx, |panel, _| panel.listed());
        assert!(listed.contains(&"SELECT 299".to_string()), "the oldest of the {} listed", listed.len());
    }

    #[test]
    fn run_times_read_in_seconds_from_one_second_on() {
        let ran = "2026-10-25T10:00:00Z";
        let now_ms = ran.parse::<Timestamp>().unwrap().as_millisecond() + 5 * 60_000;
        let entry = |duration_ms| HistoryEntry { executed_at: ran.into(), duration_ms, ..Default::default() };
        assert_eq!(meta(&entry(42), None, "en", now_ms), "5 minutes ago · 42 ms");
        assert_eq!(meta(&entry(2350), None, "en", now_ms), "5 minutes ago · 2.35 s");
        assert_eq!(meta(&entry(120_000), Some("Forum"), "en", now_ms), "5 minutes ago · 120 s · Forum");
        assert_eq!(meta(&entry(2350), None, "de", now_ms), "vor 5 Minuten · 2,35 s");
    }

    #[gpui_kit::test]
    fn failed_only_lists_just_the_runs_that_failed(cx: &mut TestAppContext) {
        let env = Env::new(cx);
        let (panel, cx) = in_root(cx, HistoryPanel::new);
        let now = Timestamp::now().to_string();
        let entry = |id: &str, sql: &str, success: bool| HistoryEntry {
            id: id.into(),
            connection_id: env.connection.id.clone(),
            sql: sql.into(),
            executed_at: now.clone(),
            success,
            ..Default::default()
        };
        let entries = vec![entry("h1", "SELECT 1", true), entry("h2", "SELEC 2", false)];
        panel.update(cx, |panel, cx| {
            panel.show_entries(entries, cx);
            panel.set_failed_only(true, cx);
        });
        assert_eq!(panel.read_with(cx, |panel, _| panel.listed()), ["SELEC 2"]);
        panel.update(cx, |panel, cx| panel.set_failed_only(false, cx));
        assert_eq!(panel.read_with(cx, |panel, _| panel.listed()), ["SELECT 1", "SELEC 2"]);
    }

    #[gpui_kit::test]
    fn a_new_run_lays_out_only_its_own_row(cx: &mut TestAppContext) {
        let env = Env::new(cx);
        let (panel, cx) = in_root(cx, HistoryPanel::new);
        let now = Timestamp::now();
        let entry = |n: i64| HistoryEntry {
            id: format!("h{n}"),
            connection_id: env.connection.id.clone(),
            sql: format!("SELECT {n}"),
            executed_at: (now - SignedDuration::from_secs(1000 - n)).to_string(),
            success: true,
            ..Default::default()
        };
        let newest_first = |range: std::ops::Range<i64>| range.rev().map(entry).collect::<Vec<_>>();
        panel.update(cx, |panel, cx| panel.show_entries(newest_first(0..300), cx));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let first = panel.read_with(cx, |panel, _| panel.rendered.replace(0));
        assert!(first >= 300, "every row measured once: {first}");
        // One new run, and the oldest drops off the end.
        panel.update(cx, |panel, cx| panel.show_entries(newest_first(1..301), cx));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let again = panel.read_with(cx, |panel, _| panel.rendered.get());
        assert!(again < 100, "only the new row and the ones on screen: {again}");
        assert_eq!(panel.read_with(cx, |panel, _| panel.listed()[0].clone()), "SELECT 300");
    }

    #[test]
    fn rows_splice_around_what_they_kept() {
        use super::{RowKey, splice_rows};
        use gpui_kit::{ListAlignment, ListState, px};
        let keys = |ids: &[&str]| ids.iter().map(|id| RowKey::Entry(id.to_string())).collect::<Vec<_>>();
        let state = ListState::new(4, ListAlignment::Top, px(0.));
        splice_rows(&state, &keys(&["a", "b", "c", "d"]), &keys(&["n", "a", "b", "c"]));
        assert_eq!(state.item_count(), 4);
        splice_rows(&state, &keys(&["n", "a", "b", "c"]), &keys(&["x"]));
        assert_eq!(state.item_count(), 1);
        splice_rows(&state, &keys(&["x"]), &keys(&["x", "y"]));
        assert_eq!(state.item_count(), 2);
    }

    // Captions laid out before midnight update on the next draw.
    #[gpui_kit::test]
    fn the_day_captions_move_on_at_midnight(cx: &mut TestAppContext) {
        let env = Env::new(cx);
        let (panel, cx) = in_root(cx, HistoryPanel::new);
        let yesterday = ZonedDateTime::now().yesterday().unwrap();
        let entry = HistoryEntry {
            id: "h1".into(),
            connection_id: env.connection.id,
            sql: "SELECT 1".into(),
            executed_at: yesterday.timestamp().to_string(),
            success: true,
            ..Default::default()
        };
        let days = |panel: &HistoryPanel, _: &App| -> Vec<TimeBucket> {
            panel.rows.iter().filter_map(|row| if let Row::Day(day) = row { Some(*day) } else { None }).collect()
        };
        // Read before the update ends, since the window draws then.
        let before = panel.update(cx, |panel, cx| {
            panel.show_entries(vec![entry], cx);
            panel.rebuild_as_of(yesterday);
            days(panel, cx)
        });
        assert_eq!(before, [TimeBucket::Today], "laid out the day before");
        panel.update(cx, |_, cx| cx.notify());
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert_eq!(panel.read_with(cx, days), [TimeBucket::Yesterday]);
    }
}
