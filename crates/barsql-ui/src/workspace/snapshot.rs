use super::*;

// What a screenshot run does once the window is open, by the panel BARSQL_SNAPSHOT_PANEL names.
pub(super) fn after_open(
    panel: Option<&str>,
    view: &Entity<Workspace>,
    window: &mut Window,
    cx: &mut App,
) -> Option<crate::snapshot::AfterRun> {
    let mut after: Option<crate::snapshot::AfterRun> = None;
    match panel {
        Some("plan") => {
            let view = view.clone();
            after = Some(Box::new(move |window, cx| {
                if let Some(tab) = view.read(cx).active_query().cloned() {
                    tab.update(cx, |tab, cx| tab.focus_editor(window, cx));
                }
                window.dispatch_action(Box::new(ExplainAnalyze), cx);
            }));
        }
        Some("json") => {
            let view = view.clone();
            after = Some(Box::new(move |window, cx| {
                view.update(cx, |workspace, cx| {
                    if !workspace.side.json_open {
                        workspace.toggle_json_panel(window, cx);
                    }
                })
            }));
        }
        Some("about") => after = Some(Box::new(about_dialog::open)),
        // The first table of `main`, or of the connection's default schema. `structure=<table>` picks one.
        Some(structure) if structure.starts_with("structure") => {
            let (view, table) = (view.clone(), structure.strip_prefix("structure=").map(str::to_string));
            after = Some(Box::new(move |window, cx| {
                view.update(cx, |workspace, cx| workspace.snapshot_structure(table.clone(), window, cx))
            }));
        }
        Some("er") => {
            let view = view.clone();
            after = Some(Box::new(move |_, cx| {
                let tree = view.read(cx).sidebar.read(cx).schema_tree();
                tree.update(cx, |tree, cx| tree.open_er_diagram("main".into(), cx));
            }));
        }
        // Run with BARSQL_SNAPSHOT_RUN, so there's a result to chart.
        Some("chart") => {
            let view = view.clone();
            after = Some(Box::new(move |window, cx| {
                if let Some(tab) = view.read(cx).active_query().cloned() {
                    tab.read(cx).results().update(cx, |results, cx| results.toggle_chart(window, cx));
                }
            }));
        }
        // From the editor, so its commands are listed too.
        Some("palette") => {
            let view = view.clone();
            after = Some(Box::new(move |window, cx| {
                if let Some(tab) = view.read(cx).active_query().cloned() {
                    tab.update(cx, |tab, cx| tab.focus_editor(window, cx));
                }
                window.dispatch_action(Box::new(CommandPalette), cx);
            }));
        }
        Some("shortcuts") => {
            after = Some(Box::new(|window, cx| {
                shortcuts_dialog::open(window, cx);
            }))
        }
        Some("tips") => after = Some(Box::new(tips_dialog::open)),
        Some("toasts") => {
            after = Some(Box::new(|_, cx| {
                toast::success(t(cx, "toast.copiedClipboard"), cx);
                toast::error_in(t(cx, "errors.ddlFailed"), "relation \"nope\" does not exist", cx);
                let action = toast::ToastAction { label: t(cx, "toast.update"), on_click: std::rc::Rc::new(|_, _| {}) };
                let message = t_with(cx, "toast.updateAvailable", &[("version", "1.1.0")]);
                toast::push(message, toast::ToastKind::Info, Some(Duration::ZERO), Some(action), cx);
            }))
        }
        Some(update) if update.starts_with("update") => {
            let state = snapshot_update_state(update);
            after = Some(Box::new(move |window, cx| {
                about_dialog::open(window, cx);
                update_dialog::open_in(String::new(), Some(state), window, cx);
            }));
        }
        Some(quick) if quick.starts_with("quick") => {
            let (view, query) = (view.clone(), quick.strip_prefix("quick=").unwrap_or_default().to_string());
            after = Some(Box::new(move |window, cx| {
                let dialog = view.update(cx, |workspace, cx| workspace.open_quick_search(window, cx));
                if let Some(dialog) = dialog.filter(|_| !query.is_empty()) {
                    quick_search::type_query(&dialog, &query, window, cx);
                }
            }));
        }
        Some(suggest) if suggest.starts_with("suggest=") => {
            let (view, text) = (view.clone(), suggest["suggest=".len()..].to_string());
            after = Some(Box::new(move |window, cx| {
                let (query, table) = match view.read(cx).active_tab() {
                    Some(TabView::Query(tab)) => (Some(tab.read(cx).completion()), None),
                    Some(TabView::Table(tab)) => (None, Some(tab.read(cx).completion())),
                    Some(TabView::Diagram(_) | TabView::Structure(_)) | None => (None, None),
                };
                if let Some(completion) = query {
                    completion.update(cx, |completion, cx| completion.preview(&text, window, cx));
                }
                if let Some(completion) = table {
                    completion.update(cx, |completion, cx| completion.preview(&text, window, cx));
                }
            }));
        }
        Some(hover) if hover.starts_with("hover=") => {
            let (view, name) = (view.clone(), hover["hover=".len()..].to_string());
            after = Some(Box::new(move |_, cx| {
                if let Some(tab) = view.read(cx).active_query().cloned() {
                    let card = tab.read(cx).hover();
                    card.update(cx, |card, cx| card.preview(&name, cx));
                }
            }));
        }
        Some(action @ ("cell" | "export")) => {
            let (view, action) = (view.clone(), action.to_string());
            after = Some(Box::new(move |window, cx| {
                let focus = view.read(cx).active_query().and_then(|tab| tab.read(cx).results_focus(cx));
                if let Some(focus) = focus {
                    window.focus(&focus, cx);
                }
                let action: Box<dyn Action> =
                    if action == "cell" { Box::new(grid::ViewCell) } else { Box::new(grid::ExportResults) };
                window.dispatch_action(action, cx);
            }));
        }
        Some(panel) => {
            let (sidebar, panel) = (view.read(cx).sidebar.clone(), panel.to_string());
            window
                .defer(cx, move |window, cx| sidebar.update(cx, |sidebar, cx| sidebar.show_panel(&panel, window, cx)));
        }
        None => {}
    }
    after
}

fn snapshot_update_state(panel: &str) -> update_dialog::UpdateState {
    use barsql_app::update::{Asset, Release, Stage, Staged};
    use update_dialog::{Transfer, UpdateState};
    let release = Release {
        version: "1.1.0".into(),
        name: "BarSQL v1.1.0".into(),
        notes: "## What's new\n\n- Faster grids and lower memory use\n- Suggestions in the table filter\n\n## Fixes\n\n- Cancel stops the server-side query".into(),
        html_url: "https://github.com/Bare7a/BarSQL/releases".into(),
        asset: Asset { name: "BarSQL-darwin-arm64.zip".into(), size: 14_680_064, url: String::new() },
        digest: None,
    };
    match panel {
        "update-current" => UpdateState::UpToDate,
        "update-downloading" => {
            UpdateState::Downloading(release, Some(Transfer { written: 6_291_456, total: 14_680_064, rate: 2_202_009 }))
        }
        "update-ready" => {
            let staged = Staged { path: "BarSQL.app".into(), dir: std::env::temp_dir() };
            UpdateState::Ready(release, staged)
        }
        "update-failed" => UpdateState::Failed {
            stage: Stage::Verify,
            message: "the release lists no SHA-256 for BarSQL-darwin-arm64.zip".into(),
            release: Some(release),
        },
        _ => UpdateState::Available(release),
    }
}
