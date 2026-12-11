use super::*;

type TabAction = Box<dyn Fn(&mut Workspace, &mut Window, &mut Context<Workspace>)>;

#[derive(Clone)]
struct TabDrag {
    ix: usize,
    title: SharedString,
}

impl Render for TabDrag {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        div()
            .px(rems(0.462))
            .py(rems(0.231))
            .rounded(RADIUS)
            .border_1()
            .border_color(theme.border)
            .bg(theme.popover)
            .text_size(TEXT_SM)
            .opacity(0.9)
            .child(self.title.clone())
    }
}

impl Workspace {
    pub(super) fn tab_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let workspace = cx.entity().downgrade();
        let tabs: Vec<AnyElement> = self
            .tabs
            .iter()
            .enumerate()
            .map(|(ix, open)| {
                let pinned_id = open.pinned.then(|| open.view.id(cx).to_string());
                let connection = open.view.connection(cx);
                let tab_color = match &open.view {
                    TabView::Query(tab) => tab.read(cx).color(),
                    TabView::Table(_) | TabView::Diagram(_) | TabView::Structure(_) => &connection.color,
                };
                let color = parse_color(tab_color).unwrap_or(theme.muted_foreground);
                let active = ix == self.active;
                let read_only = connection.read_only;
                let dirty = open.view.is_dirty(cx);
                let close_hovered = self.hovered_close == Some(ix);
                // Unsaved changes show as a dot in the button's place, as in most editors. Under the pointer the
                // button comes back.
                let unsaved = dirty && !close_hovered;
                let dot = || {
                    let color = if active { theme.foreground } else { theme.muted_foreground };
                    div()
                        .debug_selector(move || format!("unsaved-tab-{ix}"))
                        .size(ICON_XS)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(div().size(DOT_SM).rounded_full().bg(color))
                        .into_any_element()
                };
                h_flex()
                    .id(("editor-tab", ix))
                    .debug_selector(move || format!("editor-tab-{ix}"))
                    .relative()
                    .flex_none()
                    .h_full()
                    .gap(rems(0.462))
                    .px(rems(0.923))
                    .border_r_1()
                    .border_color(theme.border)
                    .whitespace_nowrap()
                    .text_size(TEXT_SM)
                    .cursor_pointer()
                    .map(|el| match active {
                        true => el.bg(theme.background).text_color(theme.foreground),
                        false => el.text_color(theme.muted_foreground),
                    })
                    .when(active, |el| el.child(div().absolute().top_0().left_0().right_0().h(rems(0.154)).bg(color)))
                    .child(
                        div()
                            .id(("editor-tab-icon", ix))
                            .flex_none()
                            .size(rems(1.077))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(Icon::new(open.view.icon(cx)).size(ICON_XS).text_color(color))
                            // A shared query's tab names the file it saves to.
                            .when_some(
                                open.view
                                    .query()
                                    .and_then(|tab| saved_queries::file_label(cx, tab.read(cx).saved_query_id())),
                                |el, file| {
                                    let file = SharedString::from(file);
                                    el.tooltip(move |window, cx| Tooltip::new(file.clone()).build(window, cx))
                                },
                            ),
                    )
                    .when(read_only, |el| {
                        let lock = if active { theme.foreground.opacity(0.7) } else { theme.muted_foreground };
                        el.child(Icon::new(Lucide::Lock).size(ICON_XS).text_color(lock))
                    })
                    // The title, as the tab's context menu hides the tab from test lookups.
                    .child(
                        div()
                            .id(("editor-tab-title", ix))
                            .max_w(rems(15.385))
                            .truncate()
                            .child(open.view.title(cx))
                            .test_support(),
                    )
                    // A tab on another database of its connection names it.
                    .children(open.view.connection(cx).scoped_database().map(|database| {
                        div()
                            .debug_selector(move || format!("tab-database-{ix}"))
                            .max_w(rems(9.231))
                            .truncate()
                            .child(form::badge(database, color))
                    }))
                    .child(
                        match pinned_id {
                            // A pinned tab shows its pin, which unpins it, in place of the close button.
                            Some(id) => div()
                                .id(("unpin-tab", ix))
                                .debug_selector(move || format!("unpin-tab-{ix}"))
                                .flex_none()
                                .ml(rems(0.308))
                                .px(rems(0.154))
                                .opacity(if close_hovered || unsaved { 1. } else { 0.7 })
                                .child(match unsaved {
                                    true => dot(),
                                    false => Icon::new(Lucide::Pin).size(ICON_XS).into_any_element(),
                                })
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.set_pinned(&id, false, window, cx);
                                })),
                            None => div()
                                .id(("close-tab", ix))
                                .debug_selector(move || format!("close-tab-{ix}"))
                                .flex_none()
                                .ml(rems(0.308))
                                .px(rems(0.154))
                                .opacity(if close_hovered || unsaved { 1. } else { 0.5 })
                                .child(match unsaved {
                                    true => dot(),
                                    false => Icon::new(IconName::Close)
                                        .size(ICON_XS)
                                        .when(close_hovered, |icon| icon.text_color(theme.danger))
                                        .into_any_element(),
                                })
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.hovered_close = None;
                                    this.request_close(ix, window, cx);
                                })),
                        }
                        .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                            let hovered = hovered.then_some(ix);
                            if this.hovered_close != hovered && (hovered.is_some() || this.hovered_close == Some(ix)) {
                                this.hovered_close = hovered;
                                cx.notify();
                            }
                        })),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| this.activate(ix, window, cx)))
                    .on_mouse_down(
                        MouseButton::Middle,
                        cx.listener(move |this, _, window, cx| this.request_close(ix, window, cx)),
                    )
                    .on_drag(TabDrag { ix, title: open.view.title(cx) }, |drag, _, _, cx| cx.new(|_| drag.clone()))
                    .drag_over::<TabDrag>(|style, _, window, cx| {
                        style.shadow(vec![BoxShadow {
                            color: cx.theme().primary,
                            offset: point(window.rem_size() * 0.154, px(0.)),
                            blur_radius: px(0.),
                            spread_radius: px(0.),
                            inset: true,
                        }])
                    })
                    .on_drop(
                        cx.listener(move |this, drag: &TabDrag, window, cx| this.move_tab(drag.ix, ix, window, cx)),
                    )
                    .context_menu({
                        let workspace = workspace.clone();
                        move |menu, _, cx| Workspace::tab_menu(&workspace, ix, menu, cx)
                    })
                    .into_any_element()
            })
            .collect();
        let add = div()
            .id("new-tab")
            .debug_selector(|| "new-tab".into())
            .flex_none()
            .mx(rems(0.615))
            .p(rems(0.308))
            .rounded(RADIUS)
            .border_1()
            .border_color(theme.border)
            .bg(theme.secondary)
            .text_color(theme.muted_foreground)
            .cursor_pointer()
            .hover(|style| style.bg(theme.secondary_hover).text_color(theme.foreground))
            .child(Icon::new(IconName::Plus).size(ICON_XS))
            .on_click(cx.listener(|this, _, window, cx| this.new_tab(window, cx)))
            .test_support();
        div()
            .debug_selector(|| "tab-bar".into())
            .relative()
            .flex_none()
            .h(TOP_BAR)
            .bg(theme.tab_bar)
            .border_b_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .id("editor-tabs")
                    .debug_selector(|| "editor-tabs".into())
                    .size_full()
                    .overflow_x_scroll()
                    .track_scroll(&self.tab_scroll)
                    .children(tabs)
                    .child(add),
            )
            // Not on hover: its track would take clicks on the tabs' lower half.
            .child(
                div()
                    .absolute()
                    .left_0()
                    .right_0()
                    .bottom_0()
                    .h(Scrollbar::width())
                    .child(scrollbars::system_bar(Scrollbar::horizontal(&self.tab_scroll), cx)),
            )
    }

    // On a tab. Close Others, To the Right and All leave pinned tabs open.
    fn tab_menu(this: &WeakEntity<Self>, ix: usize, menu: PopupMenu, cx: &mut Context<PopupMenu>) -> PopupMenu {
        let Some(workspace) = this.upgrade() else { return menu };
        let state = workspace.read(cx);
        let Some(open) = state.tabs.get(ix) else { return menu };
        let (id, pinned, active, query) =
            (open.view.id(cx).to_string(), open.pinned, ix == state.active, open.view.query().cloned());
        let unpinned = |tabs: &mut dyn Iterator<Item = (usize, &OpenTab)>| -> Vec<String> {
            tabs.filter(|(_, tab)| !tab.pinned).map(|(_, tab)| tab.view.id(cx).to_string()).collect()
        };
        let others = unpinned(&mut state.tabs.iter().enumerate().filter(|(i, _)| *i != ix));
        let right = unpinned(&mut state.tabs.iter().enumerate().skip(ix + 1));
        let all = unpinned(&mut state.tabs.iter().enumerate());
        let can_reopen = !state.closed.is_empty();
        let run = |f: TabAction| {
            let workspace = workspace.downgrade();
            move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                let _ = workspace.update(cx, |this, cx| f(this, window, cx));
            }
        };
        let close_id = id.clone();
        let menu = menu
            .action_context(state.focus.clone())
            .item(
                PopupMenuItem::new(t(cx, "tabs.close"))
                    .when(active, |item| item.action(Box::new(CloseTab)))
                    .on_click(run(Box::new(move |this, window, cx| this.request_close_id(&close_id, window, cx)))),
            )
            .item(
                PopupMenuItem::new(t(cx, "tabs.closeOthers"))
                    .disabled(others.is_empty())
                    .on_click(run(Box::new(move |this, window, cx| this.close_tabs(others.clone(), window, cx)))),
            )
            .item(
                PopupMenuItem::new(t(cx, "tabs.closeRight"))
                    .disabled(right.is_empty())
                    .on_click(run(Box::new(move |this, window, cx| this.close_tabs(right.clone(), window, cx)))),
            )
            .item(
                PopupMenuItem::new(t(cx, "tabs.closeAll"))
                    .disabled(all.is_empty())
                    .on_click(run(Box::new(move |this, window, cx| this.close_tabs(all.clone(), window, cx)))),
            )
            .separator()
            .item(
                PopupMenuItem::new(t(cx, "tabs.reopenClosed"))
                    .action(Box::new(ReopenClosedTab))
                    .disabled(!can_reopen)
                    .on_click(run(Box::new(|this, window, cx| this.reopen_closed_tab(window, cx)))),
            )
            .separator();
        let pin_id = id.clone();
        let menu = menu.item(
            PopupMenuItem::new(t(cx, if pinned { "tabs.unpin" } else { "tabs.pin" }))
                .on_click(run(Box::new(move |this, window, cx| this.set_pinned(&pin_id, !pinned, window, cx)))),
        );
        let Some(query) = query else { return menu };
        let (rename, copy) = (query.clone(), query);
        menu.item(
            PopupMenuItem::new(t(cx, "tabs.duplicate"))
                .on_click(run(Box::new(move |this, window, cx| this.duplicate_tab(&id, window, cx)))),
        )
        .item(PopupMenuItem::new(t(cx, "tabs.rename")).on_click(move |_, window, cx| {
            rename.update(cx, |tab, cx| tab.rename(window, cx));
        }))
        .separator()
        .item(PopupMenuItem::new(t(cx, "tabs.copySql")).on_click(move |_, _, cx| {
            let sql = copy.read(cx).sql(cx).to_string();
            cx.write_to_clipboard(ClipboardItem::new_string(sql));
            toast::success(t(cx, "toast.copiedClipboard"), cx);
        }))
    }

    // Pinned tabs move only among themselves, and so do the others.
    pub(super) fn move_tab(&mut self, from: usize, to: usize, window: &mut Window, cx: &mut Context<Self>) {
        if from == to
            || from >= self.tabs.len()
            || to >= self.tabs.len()
            || self.tabs[from].pinned != self.tabs[to].pinned
        {
            return;
        }
        let active = self.active_tab().map(|tab| tab.id(cx));
        let moved = self.tabs.remove(from);
        self.tabs.insert(to, moved);
        let ix = active.and_then(|id| self.index_of(id, cx)).unwrap_or(0);
        self.activate(ix, window, cx);
    }

    pub(super) fn new_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(connection) = self.sidebar.read(cx).selected() {
            self.open_query_tab(connection, window, cx);
        }
    }
}
