mod about_dialog;
mod actions;
mod algebra_graph;
mod assets;
mod cell_content;
mod cell_viewer;
mod chart_view;
mod command_palette;
mod completion;
mod connection_dialog;
mod connections_panel;
mod context_menu;
mod database_pane;
mod dialogs;
mod editor_commands;
mod er_diagram;
mod export_dialog;
mod file_dialogs;
mod filter_syntax;
mod form;
mod fuzzy;
mod grid;
mod history_panel;
mod hover_card;
pub mod i18n;
mod import_dialog;
mod insert_row;
mod json_panel;
mod list_nav;
mod message_log;
mod modal;
mod occurrences;
mod params_dialog;
mod plan_tree;
mod plan_view;
mod query_builder;
mod query_tab;
mod quick_search;
mod relative_time;
mod result_edits;
mod results;
mod saved_panel;
mod saved_queries;
#[cfg(test)]
mod scenarios;
mod schema;
mod schema_actions;
mod schema_diff_view;
mod schema_filter_dialog;
mod schema_objects;
mod schema_tree;
mod screenshots;
mod scrollbars;
mod shortcuts;
mod shortcuts_dialog;
mod sidebar;
mod snapshot;
mod spinner;
mod sql_language;
pub mod state;
mod status_bar;
mod structure_tab;
mod syntax;
#[cfg(target_os = "macos")]
mod system_quit;
mod table_edits;
mod table_tab;
#[cfg(test)]
mod test_support;
mod theme;
mod theme_files;
mod theme_picker;
mod tips_dialog;
mod title_bar;
mod toast;
mod tokens;
mod update_dialog;
mod window_state;
mod workspace;

use std::path::PathBuf;
use std::time::Duration;

use barsql_app::BarApp;
use gpui_kit::base::{self, ReduceMotionPreference};

#[derive(Debug, Clone, Default)]
pub struct LaunchOptions {
    // Save a PNG here once the window settles, then quit.
    pub snapshot: Option<PathBuf>,
    // Run the active tab's SQL before the snapshot.
    pub snapshot_run: bool,
    // Sidebar panel or dialog to show. workspace::open has the list.
    pub snapshot_panel: Option<String>,
    // In points. Defaults to 80% of the screen.
    pub snapshot_size: Option<(f32, f32)>,
    // Play the README scenes against the forum database, save 1.png to 12.png here and quit.
    pub screenshots: Option<PathBuf>,
    // Play the demo video's tour, write its frames here and quit.
    pub demo_video: Option<PathBuf>,
    // Look for a newer release 5 s after launch. Production builds only.
    pub check_updates: bool,
}

impl LaunchOptions {
    fn unattended(&self) -> bool {
        self.snapshot.is_some() || self.screenshots.is_some() || self.demo_video.is_some()
    }
}

// Open transactions roll back on quit, best effort within GPUI's quit budget. Servers roll back abandoned
// sessions anyway.
pub fn run(bar: BarApp, options: LaunchOptions) {
    let app = gpui_kit::application().with_assets(assets::AppAssets);
    // Finder opens arrive as URLs, at launch and while running.
    let opener = bar.clone();
    app.on_open_urls(move |urls| {
        let path =
            urls.iter().filter_map(|url| barsql_app::path_from_file_url(url)).find(|p| barsql_app::is_sqlite_file(p));
        if let Some(path) = path {
            opener.open_sqlite(&path);
        }
    });
    // Snapshots, screenshots and the demo video quit unattended, with nobody to ask.
    #[cfg(target_os = "macos")]
    if !options.unattended() {
        system_quit::install();
    }
    app.run(move |cx| {
        gpui_kit::init(cx);
        if options.screenshots.is_some() || options.demo_video.is_some() {
            screenshots::begin(options.demo_video.is_some(), cx);
        }
        // No animations whatever the system says, so dialogs, menus, tooltips and toasts open and close at once.
        base::set_reduce_motion_preference(ReduceMotionPreference::Reduce, cx);
        syntax::init();
        assets::load_fonts(cx);
        state::init(bar.clone(), cx);
        #[cfg(target_os = "macos")]
        system_quit::init(bar.clone(), cx);
        schema::init(cx);
        saved_queries::init(cx);
        theme_files::init(cx);
        theme::init(cx);
        actions::init(cx);
        grid::init(cx);
        structure_tab::init(cx);
        plan_view::init(cx);
        schema_tree::init(cx);
        list_nav::init(cx);
        editor_commands::init(cx);
        query_builder::init(cx);
        completion::init(cx);
        shortcuts::init(cx);
        cx.on_app_quit(move |_| {
            let bar = bar.clone();
            let runtime = bar.runtime().clone();
            let done = runtime.spawn(async move {
                let _ = tokio::time::timeout(Duration::from_millis(150), bar.shutdown()).await;
            });
            async move {
                let _ = done.await;
            }
        })
        .detach();
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        workspace::open(options, cx);
    });
}
