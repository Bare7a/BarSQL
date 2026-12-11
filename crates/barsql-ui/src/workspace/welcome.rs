use super::*;

impl Workspace {
    // With no tab open the main area is the way in. Without connections that's a new one or a SQLite file, which can
    // be dropped on the window too. With them, a query tab, or the tab closed last.
    pub(super) fn empty_state(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let has_connections = self.sidebar.read(cx).has_connections();
        let button = |id: &'static str| Button::new(id).debug_selector(move || id.into());
        let actions: Vec<Button> = match has_connections {
            false => vec![
                button("welcome-new-connection")
                    .primary()
                    .large_with_icon(IconName::Plus, t(cx, "sidebar.newConnection"))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.sidebar.update(cx, |sidebar, cx| sidebar.add_connection(window, cx))
                    })),
                button("welcome-open-sqlite")
                    .large_with_icon(engine_icon(&DriverType::Sqlite), t(cx, "app.openSqlite"))
                    .on_click(cx.listener(|this, _, window, cx| this.pick_sqlite(window, cx))),
            ],
            true => {
                let mut actions = vec![
                    button("welcome-new-query")
                        .primary()
                        .large_with_icon(IconName::Plus, t(cx, "app.newQuery"))
                        .on_click(cx.listener(|this, _, window, cx| this.welcome_query(window, cx))),
                ];
                if !self.closed.is_empty() {
                    actions.push(
                        button("welcome-reopen")
                            .large()
                            .label(t(cx, "tabs.reopenClosed"))
                            .on_click(cx.listener(|this, _, window, cx| this.reopen_closed_tab(window, cx))),
                    );
                }
                actions
            }
        };
        let hint = |id: &str, key: &str| (shortcuts::shown(id, cx), t(cx, key));
        let mut hints = vec![
            hint("quickSearch", "shortcuts.items.quickSearch"),
            hint("commandPalette", "shortcuts.items.commandPalette"),
        ];
        if has_connections {
            hints.push(hint("newTab", "shortcuts.items.newTab"));
        }
        v_flex()
            .debug_selector(|| "welcome".into())
            .size_full()
            .items_center()
            .justify_center()
            .gap(rems(1.538))
            .p(rems(2.462))
            .child(
                v_flex()
                    .items_center()
                    .gap(rems(0.308))
                    .child(vector_img(LOGO, rems(4.308)).mb(rems(0.462)))
                    .child(div().text_size(TEXT_LG).font_semibold().child(t(cx, "app.emptyTitle")))
                    .child(div().text_color(theme.muted_foreground).child(t(cx, "about.tagline"))),
            )
            .child(v_flex().items_center().gap(rems(0.615)).child(h_flex().gap(rems(0.615)).children(actions)).when(
                !has_connections,
                |el| {
                    el.child(
                        div().text_size(TEXT_SM).text_color(theme.muted_foreground).child(t(cx, "app.welcomeDrop")),
                    )
                },
            ))
            .child(match has_connections {
                true => self.welcome_recent(cx).into_any_element(),
                false => self.welcome_engines(cx).into_any_element(),
            })
            .child(form::shortcut_hints(hints, cx))
    }

    // By last query, newest first, then the rest in saved order.
    pub(super) fn welcome_recent(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme().clone();
        let sidebar = self.sidebar.read(cx);
        let last = state::bar(cx).last_runs();
        let used = last.iter().filter_map(|(id, at)| sidebar.connection(id).map(|c| (c, Some(at.clone()))));
        let unused = sidebar.connections().iter().filter(|c| !last.iter().any(|(id, _)| *id == c.id));
        let recent: Vec<(ConnectionConfig, Option<String>, String)> = used
            .chain(unused.map(|c| (c.clone(), None)))
            .take(RECENT_CONNECTIONS)
            .map(|(c, at)| {
                let subtitle = connection_detail(&c, sidebar.connections(), sidebar.folders());
                (c, at, subtitle)
            })
            .collect();
        let (lang, now) = (cx.global::<I18n>().lang(), jiff::Timestamp::now().as_millisecond());
        let rows = recent.into_iter().enumerate().map(|(ix, (connection, at, subtitle))| {
            let color = parse_color(&connection.color).unwrap_or(theme.primary);
            let when = at.map(|at| format_relative_time(&at, lang, now));
            h_flex()
                .id(("welcome-connection", ix))
                .debug_selector(move || format!("welcome-connection-{ix}"))
                .w_full()
                .gap(rems(0.615))
                .px(rems(0.769))
                .py(rems(0.538))
                .rounded(RADIUS)
                .cursor_pointer()
                .hover(|style| style.bg(theme.secondary))
                .child(engine_icon(&connection.driver).size(ICON_MD).text_color(color))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .child(div().truncate().text_color(theme.foreground).child(connection.name.clone()))
                        .child(div().truncate().text_size(TEXT_XS).text_color(theme.muted_foreground).child(subtitle)),
                )
                .children(
                    when.map(|when| {
                        div().flex_none().text_size(TEXT_XS).text_color(theme.muted_foreground).child(when)
                    }),
                )
                .on_click(cx.listener(move |this, _, window, cx| this.open_query_tab(connection.clone(), window, cx)))
                .test_support()
        });
        v_flex()
            .w(rems(26.154))
            .gap(rems(0.308))
            .child(div().px(rems(0.769)).child(form::caption(t(cx, "app.recentConnections"), cx)))
            .children(rows)
    }

    pub(super) fn welcome_engines(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme().clone();
        let engines = DriverType::KNOWN.into_iter().filter(|driver| driver.is_supported()).map(|driver| {
            let name = connection_dialog::engine_name(&driver, cx);
            let id = SharedString::from(format!("welcome-engine-{driver}"));
            h_flex()
                .id(id.clone())
                .debug_selector(move || id.to_string())
                .w(rems(11.538))
                .gap(rems(0.615))
                .px(rems(0.769))
                .py(rems(0.615))
                .rounded(RADIUS)
                .border_1()
                .border_color(theme.border)
                .cursor_pointer()
                .hover(|style| style.bg(theme.secondary))
                .child(engine_icon(&driver).size(ICON_MD).text_color(theme.muted_foreground))
                .child(div().min_w_0().truncate().text_size(TEXT_SM).child(name))
                .on_click(cx.listener(move |this, _, window, cx| {
                    let driver = driver.clone();
                    this.sidebar.update(cx, |sidebar, cx| sidebar.add_connection_for(driver, window, cx))
                }))
                .test_support()
        });
        v_flex()
            .w_full()
            .max_w(rems(36.))
            .items_center()
            .gap(rems(0.615))
            .child(form::caption(t(cx, "app.pickEngine"), cx))
            .child(h_flex().w_full().flex_wrap().justify_center().gap(rems(0.615)).children(engines))
    }

    // A query tab on the selected connection, or the first one when none is picked yet.
    pub(super) fn welcome_query(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let sidebar = self.sidebar.read(cx);
        if let Some(connection) = sidebar.selected().or_else(|| sidebar.connections().first().cloned()) {
            self.open_query_tab(connection, window, cx);
        }
    }

    // A picked file becomes a prefilled connection, as a dropped one does.
    pub(super) fn pick_sqlite(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pick = file_dialogs::pick_sqlite_file(cx);
        cx.spawn_in(window, async move |this, cx| {
            let Some(path) = pick.await else { return };
            let _ = this.update_in(cx, |this, window, cx| {
                let Some(path) = file_dialogs::path_text(&path, cx) else { return };
                let (file_path, name) = sqlite_file_payload(&path);
                this.open_sqlite(file_path, name, window, cx);
            });
        })
        .detach();
    }
}
