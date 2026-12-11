use super::*;

type AfterQuit = dyn Fn(&mut Window, &mut App);

// The Quit action. Its dispatch can hold the workspace's window, so the workspace is asked once that's done. The
// window handle stays untyped so nothing holds the root view, which dialogs update.
pub fn quit(cx: &mut App) {
    cx.defer(|cx| {
        let asked = cx.windows().into_iter().any(|window| {
            let asked = window.update(cx, |_, window, cx| {
                let workspace = Workspace::in_window(window, cx)?;
                workspace.update(cx, |this, cx| this.quit(window, cx));
                Some(())
            });
            matches!(asked, Ok(Some(())))
        });
        if !asked {
            quit_now(cx);
        }
    });
}

// For views that quit, like the updater's Restart. `then` runs after the caller's update, or on the quit
// confirmation's OK when a tab holds an open transaction.
pub(crate) fn before_quit(window: &mut Window, cx: &mut App, then: impl Fn(&mut Window, &mut App) + 'static) {
    match Workspace::in_window(window, cx) {
        Some(workspace) => workspace.update(cx, |this, cx| this.before_quit(window, cx, then)),
        None => window.defer(cx, then),
    }
}

// Imports under way, counted by the import dialog. Quitting stops them between batches, so it asks first.
#[derive(Default)]
pub(crate) struct RunningImports(pub usize);

impl Global for RunningImports {}

fn imports_running(cx: &App) -> bool {
    cx.try_global::<RunningImports>().is_some_and(|running| running.0 > 0)
}

fn confirm_stop_imports(cx: &App) -> Option<Confirm> {
    let count = cx.try_global::<RunningImports>().map_or(0, |running| running.0);
    (count > 0).then(|| Confirm {
        title: t(cx, "tabs.importTitle"),
        description: t_count(cx, "tabs.importDescription", count as i64, &[]),
        detail: None,
        confirm: t(cx, "tabs.importConfirm"),
        danger: true,
    })
}

// The test platform ignores quitting, so scenarios count the requests.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct QuitRequests(pub usize);

#[cfg(test)]
impl Global for QuitRequests {}

// BarApp::shutdown, in on_app_quit, rolls back what's still open.
pub(crate) fn quit_now(cx: &mut App) {
    #[cfg(test)]
    {
        cx.default_global::<QuitRequests>().0 += 1;
    }
    // So macOS's applicationShouldTerminate: doesn't ask again.
    #[cfg(target_os = "macos")]
    crate::system_quit::allow_terminate();
    cx.quit();
}

impl Workspace {
    pub(super) fn request_close(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(id) = self.tabs.get(ix).map(|tab| tab.view.id(cx).to_string()) {
            self.close_tabs(vec![id], window, cx);
        }
    }

    pub(super) fn close_tab_by_id(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(ix) = self.index_of(id, cx) {
            self.close_tab(ix, window, cx);
        }
    }

    // Closing the active tab activates the last one. cleanup_tab rolls back its transaction.
    pub(super) fn close_tab(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if ix >= self.tabs.len() {
            return;
        }
        let open = self.tabs.remove(ix);
        let (closing, persisted) = (EditorTab { pinned: open.pinned, ..open.view.stored(cx) }, open.view.persisted(cx));
        self.note_draft(open.view.entity_id(), false);
        self.unloaded.remove(&open.view.entity_id());
        drop(open);
        let id = closing.id.clone();
        if persisted {
            self.closed.push(closing);
            if self.closed.len() > CLOSED_TABS_LIMIT {
                self.closed.remove(0);
            }
        }
        let bar = state::bar(cx);
        state::spawn(cx, async move { bar.cleanup_tab(&id).await }).detach();
        if self.tabs.is_empty() {
            self.active = 0;
            self.sync_active_table(cx);
            self.sync_json_panel(window, cx);
            window.focus(&self.focus, cx);
            self.save_session(cx);
            cx.notify();
            return;
        }
        let next = if ix == self.active {
            self.tabs.len() - 1
        } else if ix < self.active {
            self.active - 1
        } else {
            self.active
        };
        self.activate(next, window, cx);
    }

    // Tabs of a deleted connection can't come back, so they're dropped on the way. A pinned one rejoins the pinned.
    pub(super) fn reopen_closed_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        while let Some(closed) = self.closed.pop() {
            let Some(connection) = self.sidebar.read(cx).connection(&closed.connection_id) else { continue };
            self.add_tab(closed, connection, window, cx);
            let mut ix = self.tabs.len() - 1;
            if self.tabs[ix].pinned {
                let open = self.tabs.remove(ix);
                ix = self.tabs.iter().take_while(|tab| tab.pinned).count();
                self.tabs.insert(ix, open);
            }
            return self.activate(ix, window, cx);
        }
    }

    pub(super) fn request_close_id(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(ix) = self.index_of(id, cx) {
            self.request_close(ix, window, cx);
        }
    }

    // For Close, Close Others, To the Right and All. Closing rolls back a tab's open transaction, so that asks first.
    pub(super) fn close_tabs(&mut self, ids: Vec<String>, window: &mut Window, cx: &mut Context<Self>) {
        let keys = ["tabs.rollbackTitle", "tabs.rollbackDescription", "tabs.rollbackConfirm"];
        let Some(confirm) = self.confirm_rollback(&ids, keys, cx) else {
            return self.close_tabs_saving(ids, window, cx);
        };
        let this = cx.entity().downgrade();
        dialogs::confirm(confirm, window, cx, move |window, cx| {
            let _ = this.update(cx, |this, cx| this.close_tabs_saving(ids.clone(), window, cx));
        });
    }

    // Asks before rolling back the open transactions among `ids`, listing their tabs. None when there's none.
    pub(super) fn confirm_rollback(
        &self,
        ids: &[String],
        [title, description, confirm]: [&str; 3],
        cx: &App,
    ) -> Option<Confirm> {
        let bar = state::bar(cx);
        let open: Vec<String> = ids
            .iter()
            .filter(|id| bar.transaction_status(id))
            .filter_map(|id| self.index_of(id, cx).map(|ix| self.tabs[ix].view.title(cx).to_string()))
            .collect();
        (!open.is_empty()).then(|| Confirm {
            title: t(cx, title),
            description: t_count(cx, description, open.len() as i64, &[]),
            detail: Some(open.join("\n").into()),
            confirm: t(cx, confirm),
            danger: true,
        })
    }

    // Disconnecting rolls back the transactions and stops the runs on any of the connection's databases.
    pub(super) fn confirm_disconnect(&self, id: &str, cx: &App) -> Option<Confirm> {
        let bar = state::bar(cx);
        let busy = |view: &TabView| {
            bar.transaction_status(view.id(cx)) || view.query().is_some_and(|tab| tab.read(cx).is_running())
        };
        let open: Vec<String> = self
            .tabs
            .iter()
            .filter(|open| scope::base_id(&open.view.connection(cx).id) == id && busy(&open.view))
            .map(|open| open.view.title(cx).to_string())
            .collect();
        (!open.is_empty()).then(|| Confirm {
            title: t(cx, "tabs.disconnectTitle"),
            description: t_count(cx, "tabs.disconnectDescription", open.len() as i64, &[]),
            detail: Some(open.join("\n").into()),
            confirm: t(cx, "tabs.disconnectConfirm"),
            danger: true,
        })
    }

    pub(super) fn tab_ids(&self, cx: &App) -> Vec<String> {
        self.tabs.iter().map(|tab| tab.view.id(cx).to_string()).collect()
    }

    pub(super) fn quit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.before_quit(window, cx, |_, cx| quit_now(cx));
    }

    // Asking again while the confirmation shows doesn't stack a second one.
    pub(super) fn before_quit(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        then: impl Fn(&mut Window, &mut App) + 'static,
    ) {
        let asking = self.quit_dialog.as_ref().and_then(WeakFocusHandle::upgrade);
        if asking.is_some_and(|dialog| dialog.contains_focused(window, cx)) {
            return;
        }
        let ids = self.tab_ids(cx);
        let keys = ["tabs.quitTitle", "tabs.quitDescription", "tabs.quitConfirm"];
        let discard = self.confirm_discard(&self.drafts(&ids, cx), cx);
        let asks: VecDeque<Confirm> =
            [self.confirm_rollback(&ids, keys, cx), discard, confirm_stop_imports(cx)].into_iter().flatten().collect();
        if asks.is_empty() {
            return window.defer(cx, then);
        }
        Self::ask_in_turn(cx.entity().downgrade(), asks, Rc::new(then), window, cx);
        // A dialog takes focus as it opens.
        self.quit_dialog = window.focused(cx).map(|dialog| dialog.downgrade());
    }

    // Each confirmation leads to the next, the last to `then`.
    pub(super) fn ask_in_turn(
        this: WeakEntity<Self>,
        mut asks: VecDeque<Confirm>,
        then: Rc<AfterQuit>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some(confirm) = asks.pop_front() else { return then(window, cx) };
        dialogs::confirm(confirm, window, cx, move |window, cx| {
            let last = asks.is_empty();
            Self::ask_in_turn(this.clone(), asks.clone(), then.clone(), window, cx);
            if !last {
                let _ = this.update(cx, |this, cx| this.quit_dialog = window.focused(cx).map(|d| d.downgrade()));
            }
        });
    }

    // Returns whether the window may close. On macOS it stays open while the app quits: closing it first drops GPUI's
    // AccessKit adapter, which resets the class of the content view while the Touch Bar observes it through KVO, and
    // AppKit aborts on the Touch Bar's next update.
    pub(super) fn close_window(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        // On Windows and Linux the closed window takes this view with it before on_app_quit runs.
        self.save_before_exit(cx);
        let drafts = self.tabs.iter().any(|tab| tab.view.holds_draft(cx));
        if cfg!(target_os = "macos") || drafts || state::bar(cx).any_transaction_open() || imports_running(cx) {
            self.quit(window, cx);
            return false;
        }
        // GPUI reports the deactivation as a bounds change, and on Windows that comes after the window is destroyed,
        // which then reads as not maximised.
        self.window_state = None;
        true
    }

    // Clean tabs close at once. Drafts can't be saved, so they ask first, Discard only; then query tabs.
    pub(super) fn close_tabs_saving(&mut self, ids: Vec<String>, window: &mut Window, cx: &mut Context<Self>) {
        let drafts = self.drafts(&ids, cx);
        let dirty = |this: &Self, id: &String| this.index_of(id, cx).is_some_and(|ix| this.tabs[ix].view.is_dirty(cx));
        let (dirty, clean): (Vec<String>, Vec<String>) = ids.iter().cloned().partition(|id| dirty(self, id));
        for id in clean.iter().filter(|id| !drafts.contains(id)) {
            self.close_tab_by_id(id, window, cx);
        }
        let Some(confirm) = self.confirm_discard(&drafts, cx) else {
            return self.close_unsaved(dirty, window, cx);
        };
        let this = cx.entity().downgrade();
        dialogs::confirm(confirm, window, cx, move |window, cx| {
            let _ = this.update(cx, |this, cx| {
                for id in drafts.iter().filter(|id| !dirty.contains(id)) {
                    this.close_tab_by_id(id, window, cx);
                }
                this.close_unsaved(dirty.clone(), window, cx);
            });
        });
    }

    pub(super) fn drafts(&self, ids: &[String], cx: &App) -> Vec<String> {
        let held = |id: &&String| self.index_of(id, cx).is_some_and(|ix| self.tabs[ix].view.holds_draft(cx));
        ids.iter().filter(held).cloned().collect()
    }

    pub(super) fn confirm_discard(&self, drafts: &[String], cx: &App) -> Option<Confirm> {
        let titles: Vec<String> = drafts
            .iter()
            .filter_map(|id| self.index_of(id, cx).map(|ix| self.tabs[ix].view.title(cx).to_string()))
            .collect();
        (!titles.is_empty()).then(|| Confirm {
            title: t(cx, "tabs.discardTitle"),
            description: t_count(cx, "tabs.discardDescription", titles.len() as i64, &[]),
            detail: Some(titles.join("\n").into()),
            confirm: t(cx, "tabs.discardConfirm"),
            danger: true,
        })
    }

    pub(super) fn close_unsaved(&mut self, dirty: Vec<String>, window: &mut Window, cx: &mut Context<Self>) {
        if dirty.is_empty() {
            return;
        }
        let names: Vec<String> = dirty
            .iter()
            .filter_map(|id| self.index_of(id, cx).map(|ix| self.tabs[ix].view.title(cx).to_string()))
            .collect();
        let (on_save, on_discard) = (cx.entity().downgrade(), cx.entity().downgrade());
        let save_ids = dirty.clone();
        dialogs::unsaved(
            names.join(", ").into(),
            window,
            cx,
            move |window, cx| {
                let _ = on_save.update(cx, |this, cx| {
                    for id in &save_ids {
                        if this.persist_tab(id, window, cx) {
                            this.close_tab_by_id(id, window, cx);
                        }
                    }
                });
            },
            move |window, cx| {
                let _ = on_discard.update(cx, |this, cx| {
                    for id in &dirty {
                        this.close_tab_by_id(id, window, cx);
                    }
                });
            },
        );
    }

    pub(super) fn persist_tab(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(view) = self.index_of(id, cx).and_then(|ix| self.tabs[ix].view.query().cloned()) else {
            return true;
        };
        view.update(cx, |tab, cx| {
            let sql = tab.sql(cx).to_string();
            tab.persist(sql, window, cx)
        })
    }
}
