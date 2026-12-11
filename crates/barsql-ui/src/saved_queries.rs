use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::rc::Rc;

use barsql_app::BarApp;
use barsql_core::shared::{self, SharedFolder};
use barsql_core::{ConnectionConfig, SavedQuery, scope};
use futures_util::FutureExt as _;
use futures_util::future::Shared;
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::Icon;
use gpui_kit::{App, AppContext as _, Global, Task, Window};
use jiff::Timestamp;
use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::is_combining_mark;

use crate::dialogs::{self, Choice, Prompt};
use crate::i18n::{t, t_with};
use crate::state::{self, set_setting_json, setting_json};

const PINNED_KEY: &str = "barsql-pinned-queries";
pub const SORT_KEY: &str = "barsql-saved-sort";
// Each connection's last Save to: a folder id, or empty for the library.
const SAVE_TO_KEY: &str = "barsql-save-to";
pub const PERSONAL: &str = "personal";

// Pins live only in the settings because saved queries have no pin field.
#[derive(Default)]
pub struct SavedQueries {
    list: Vec<SavedQuery>,
    pinned: Vec<String>,
    folders: Vec<SharedFolder>,
}

impl Global for SavedQueries {}

pub fn init(cx: &mut App) {
    cx.set_global(SavedQueries { pinned: setting_json(cx, PINNED_KEY), ..Default::default() });
    refresh(cx);
    rescan(cx);
}

pub fn refresh(cx: &mut App) {
    let bar = state::bar(cx);
    let (list, folders) = (bar.list_saved_queries(""), bar.shared_folders());
    let queries = cx.global_mut::<SavedQueries>();
    queries.list = list;
    queries.folders = folders;
}

// Off the UI thread, refreshing only when something changed.
pub fn rescan(cx: &mut App) {
    if folders(cx).is_empty() {
        return;
    }
    let bar = state::bar(cx);
    let scan = cx.background_spawn(async move { bar.rescan_shared_folders() });
    cx.spawn(async move |cx| {
        if scan.await {
            cx.update(refresh);
        }
    })
    .detach();
}

// The last store write queued, which the next one waits for.
#[derive(Default)]
struct Writes(Option<Shared<Task<()>>>);

impl Global for Writes {}

// Off the UI thread, in the order queued; `done` gets the result on the window, if it's still open.
pub fn write<R: Send + 'static>(
    window: &Window,
    cx: &mut App,
    write: impl FnOnce(&BarApp) -> R + Send + 'static,
    done: impl FnOnce(R, &mut Window, &mut App) + 'static,
) {
    let (bar, executor) = (state::bar(cx), cx.background_executor().clone());
    let before = cx.default_global::<Writes>().0.take();
    let task = window.spawn(cx, async move |cx| {
        if let Some(before) = before {
            before.await;
        }
        let result = executor.spawn(async move { write(&bar) }).await;
        cx.update(|window, cx| done(result, window, cx)).ok();
    });
    cx.global_mut::<Writes>().0 = Some(task.shared());
}

pub fn list(cx: &App) -> &[SavedQuery] {
    &cx.global::<SavedQueries>().list
}

pub fn get<'a>(cx: &'a App, id: &str) -> Option<&'a SavedQuery> {
    list(cx).iter().find(|q| q.id == id)
}

pub fn folders(cx: &App) -> &[SharedFolder] {
    &cx.global::<SavedQueries>().folders
}

pub fn folder<'a>(cx: &'a App, id: &str) -> Option<&'a SharedFolder> {
    folders(cx).iter().find(|folder| folder.id == id)
}

// From a shared query's id.
pub fn folder_of(id: &str) -> Option<&str> {
    shared::split_query_id(id).map(|(folder, _)| folder)
}

// As in "app-repo/sql/Monthly revenue.sql".
pub fn file_label(cx: &App, id: &str) -> Option<String> {
    let (folder, file) = shared::split_query_id(id)?;
    Some(format!("{}/{file}", self::folder(cx, folder)?.label(folders(cx))))
}

pub fn pinned(cx: &App) -> &[String] {
    &cx.global::<SavedQueries>().pinned
}

// Saves only a real change, as `global_mut` wakes every observer.
fn change_pins(cx: &mut App, change: impl FnOnce(&mut Vec<String>)) {
    let mut changed = pinned(cx).to_vec();
    change(&mut changed);
    if changed != pinned(cx) {
        set_setting_json(cx, PINNED_KEY, &changed);
        cx.global_mut::<SavedQueries>().pinned = changed;
    }
}

// A renamed or moved query keeps its pin.
pub fn repin(from: &str, to: &str, cx: &mut App) {
    change_pins(cx, |pinned| pinned.iter_mut().filter(|id| id.as_str() == from).for_each(|id| *id = to.to_string()));
}

pub fn unpin(id: &str, cx: &mut App) {
    change_pins(cx, |pinned| pinned.retain(|pin| pin != id));
}

// A forgotten folder leaves no pins or Save to choice behind.
fn forget(folder_id: &str, cx: &mut App) {
    let prefix = format!("{folder_id}:");
    change_pins(cx, |pinned| pinned.retain(|id| !id.starts_with(&prefix)));
    let mut last: BTreeMap<String, String> = setting_json(cx, SAVE_TO_KEY);
    let count = last.len();
    last.retain(|_, id| id != folder_id);
    if last.len() != count {
        set_setting_json(cx, SAVE_TO_KEY, &last);
    }
}

// Where a query opens, best first. A shared one prefers connections its folder is linked to.
pub fn open_order(saved: &SavedQuery, folders: &[SharedFolder], preferred: Vec<String>) -> Vec<String> {
    let ids = std::iter::once(saved.connection_id.clone()).chain(preferred).filter(|id| !id.is_empty());
    match folders.iter().find(|folder| folder.id == saved.folder_id) {
        Some(folder) => {
            let (linked, other): (Vec<_>, Vec<_>) = ids.partition(|id| folder.shows_on(id));
            linked.into_iter().chain(folder.connections.iter().cloned()).chain(other).collect()
        }
        None => ids.collect(),
    }
}

// An empty `folder_id` moves it into the library, on `connection_id`.
pub fn move_to(
    query: SavedQuery,
    folder_id: String,
    connection_id: String,
    window: &mut Window,
    cx: &mut App,
    on_moved: impl FnOnce(SavedQuery, &mut Window, &mut App) + 'static,
) {
    let from = query.id.clone();
    let move_it = move |bar: &BarApp| bar.move_saved_query(query, &folder_id, &connection_id).map_err(|e| e.message);
    write(window, cx, move_it, move |moved, window, cx| {
        refresh(cx);
        match moved {
            Ok(moved) => {
                repin(&from, &moved.id, cx);
                on_moved(moved, window, cx);
            }
            Err(message) => failed(message, "errors.moveQueryFailed", window, cx),
        }
    });
}

pub fn link(folder_id: &str, connection_id: &str, linked: bool, window: &mut Window, cx: &mut App) {
    let (folder_id, connection_id) = (folder_id.to_string(), connection_id.to_string());
    let id = folder_id.clone();
    let link_it = move |bar: &BarApp| bar.link_shared_folder(&id, &connection_id, linked).map_err(|e| e.message);
    write(window, cx, link_it, move |result, window, cx| {
        if let Err(message) = result {
            failed(message, "errors.generic", window, cx);
        }
        refresh(cx);
        if folder(cx, &folder_id).is_none() {
            forget(&folder_id, cx);
        }
    });
}

pub fn toggle_pin(id: &str, cx: &mut App) {
    change_pins(cx, |pinned| match pinned.iter().position(|pin| pin == id) {
        Some(ix) => drop(pinned.remove(ix)),
        None => pinned.push(id.to_string()),
    });
}

pub fn save_as_new(
    connection_id: String,
    sql: String,
    window: &mut Window,
    cx: &mut App,
    on_saved: impl Fn(SavedQuery, &mut Window, &mut App) + 'static,
) {
    let on_saved = Rc::new(on_saved);
    let prompt = Prompt {
        title: t(cx, "dialog.saveQueryTitle"),
        description: Some(t(cx, "dialog.saveQueryDescription")),
        label: t(cx, "dialog.queryNameLabel"),
        placeholder: t(cx, "dialog.queryNamePlaceholder"),
        initial: String::new(),
        confirm: t(cx, "common.save"),
    };
    let base = scope::base_id(&connection_id).to_string();
    let folders: Vec<SharedFolder> = folders(cx).iter().filter(|folder| folder.shows_on(&base)).cloned().collect();
    let save = move |name: String, folder_id: String, window: &mut Window, cx: &mut App| {
        let query = SavedQuery {
            name,
            connection_id: connection_id.clone(),
            sql: sql.clone(),
            folder_id,
            ..Default::default()
        };
        let on_saved = on_saved.clone();
        write(
            window,
            cx,
            move |bar| bar.save_saved_query(query).map_err(|error| error.message),
            move |saved, window, cx| match saved {
                Ok(saved) => {
                    refresh(cx);
                    on_saved(saved, window, cx);
                }
                Err(message) => failed(message, "errors.saveQueryFailed", window, cx),
            },
        );
    };
    if folders.is_empty() {
        return dialogs::prompt(prompt, window, cx, move |name, window, cx| save(name, String::new(), window, cx));
    }
    let last = setting_json::<BTreeMap<String, String>>(cx, SAVE_TO_KEY).remove(&base).unwrap_or_default();
    let labels: Vec<String> = folders.iter().map(|folder| folder.label(self::folders(cx))).collect();
    let mut options = vec![(Icon::new(Lucide::Bookmark), t(cx, "sidebar.personal"))];
    options.extend(labels.iter().map(|label| (Icon::new(Lucide::Users), label.clone().into())));
    let choice = Choice {
        label: t(cx, "dialog.saveTo"),
        options,
        picked: folders.iter().position(|folder| folder.id == last).map_or(0, |ix| ix + 1),
        hint: Rc::new(move |name: &str, picked: usize, cx: &App| {
            let file = format!("{}/{}", labels.get(picked.checked_sub(1)?)?, shared::file_for(name)?);
            Some(t_with(cx, "dialog.saveToFile", &[("file", &file)]))
        }),
    };
    dialogs::prompt_choice(prompt, choice, window, cx, move |name, picked, window, cx| {
        let folder_id = picked.checked_sub(1).and_then(|ix| folders.get(ix)).map(|f| f.id.clone()).unwrap_or_default();
        let mut last: BTreeMap<String, String> = setting_json(cx, SAVE_TO_KEY);
        last.insert(base.clone(), folder_id.clone());
        set_setting_json(cx, SAVE_TO_KEY, &last);
        save(name, folder_id, window, cx);
    });
}

// A shared file changed on disk is read again, so its tab offers the newer version.
pub fn failed(message: String, title_key: &str, window: &mut Window, cx: &mut App) {
    let message = match message == BarApp::FILE_CHANGED_ON_DISK {
        true => {
            rescan(cx);
            t(cx, "errors.fileChangedOnDisk")
        }
        false => message.into(),
    };
    crate::dialogs::alert(t(cx, title_key), message, window, cx);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SavedSort {
    #[default]
    Name,
    UpdatedAt,
    CreatedAt,
}

impl SavedSort {
    pub const ALL: [SavedSort; 3] = [SavedSort::Name, SavedSort::UpdatedAt, SavedSort::CreatedAt];

    pub fn key(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::UpdatedAt => "updatedAt",
            Self::CreatedAt => "createdAt",
        }
    }

    pub fn parse(key: &str) -> Self {
        Self::ALL.into_iter().find(|s| s.key() == key).unwrap_or_default()
    }
}

// Rough base-strength collation. Ignores case and accents and sorts punctuation, then digits, then letters.
fn collation_key(name: &str) -> Vec<(u8, char)> {
    name.nfd()
        .filter(|c| !is_combining_mark(*c))
        .flat_map(char::to_lowercase)
        .map(|c| {
            (
                if c.is_alphabetic() {
                    2
                } else if c.is_numeric() {
                    1
                } else {
                    0
                },
                c,
            )
        })
        .collect()
}

fn date_ms(iso: &str) -> i64 {
    iso.parse::<Timestamp>().map_or(0, |t| t.as_millisecond())
}

// The connection a query runs on: named with its database in the All scope, otherwise only another database.
pub fn where_it_runs(connections: &[ConnectionConfig], connection_id: &str, all: bool) -> Option<String> {
    let cfg = scope::resolve(connections, connection_id)?;
    if all { Some(cfg.label()) } else { cfg.scoped_database() }
}

pub struct Listed<'a> {
    pub connections: &'a [ConnectionConfig],
    pub folders: &'a [SharedFolder],
    pub pinned: &'a [String],
}

// Connection-less queries show everywhere, a folder's where it's linked. Pinned ones go first.
pub fn visible<'a>(
    list: &'a [SavedQuery],
    connection_id: Option<&str>,
    needle: &str,
    sort: SavedSort,
    listed: &Listed,
) -> Vec<&'a SavedQuery> {
    let Listed { connections, folders, pinned } = *listed;
    let needle = needle.trim().to_lowercase();
    let connection_name = |q: &SavedQuery| {
        scope::resolve(connections, &q.connection_id).map_or(String::new(), |c| c.label().to_lowercase())
    };
    let shown_on = |q: &SavedQuery, id: &str| match q.folder_id.is_empty() {
        true => q.connection_id.is_empty() || scope::same_connection(&q.connection_id, id),
        false => folders.iter().any(|folder| folder.id == q.folder_id && folder.shows_on(id)),
    };
    let mut items: Vec<&SavedQuery> = list
        .iter()
        .filter(|q| connection_id.is_none_or(|id| shown_on(q, id)))
        .filter(|q| {
            needle.is_empty()
                || q.name.to_lowercase().contains(&needle)
                || q.sql.to_lowercase().contains(&needle)
                || (!q.connection_id.is_empty() && connection_name(q).contains(&needle))
        })
        .collect();
    match sort {
        SavedSort::Name => items.sort_by_cached_key(|q| collation_key(&q.name)),
        SavedSort::UpdatedAt => items.sort_by_cached_key(|q| Reverse(date_ms(&q.updated_at))),
        SavedSort::CreatedAt => items.sort_by_cached_key(|q| Reverse(date_ms(&q.created_at))),
    }
    let (mut first, rest): (Vec<_>, Vec<_>) = items.into_iter().partition(|q| pinned.contains(&q.id));
    first.extend(rest);
    first
}

pub struct Section<'a> {
    pub key: String,
    pub folder: Option<&'a SharedFolder>,
    pub queries: Vec<&'a SavedQuery>,
}

// None keeps the plain list. Filtering hides groups without a match; an empty library always hides.
pub fn sections<'a>(
    visible: &[&'a SavedQuery],
    folders: &'a [SharedFolder],
    connection_id: Option<&str>,
    filtering: bool,
) -> Option<Vec<Section<'a>>> {
    let shown: Vec<&SharedFolder> = folders.iter().filter(|f| connection_id.is_none_or(|id| f.shows_on(id))).collect();
    if shown.is_empty() {
        return None;
    }
    let in_folder = |id: &str| visible.iter().copied().filter(|q| q.folder_id == id).collect::<Vec<_>>();
    let personal = Section { key: PERSONAL.into(), folder: None, queries: in_folder("") };
    let groups = shown.into_iter().map(|folder| Section {
        key: folder.id.clone(),
        folder: Some(folder),
        queries: in_folder(&folder.id),
    });
    let kept = |section: &Section| !section.queries.is_empty() || (section.folder.is_some() && !filtering);
    Some(std::iter::once(personal).chain(groups).filter(kept).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(id: &str, name: &str, connection_id: &str, created: &str, updated: &str) -> SavedQuery {
        SavedQuery {
            id: id.into(),
            name: name.into(),
            connection_id: connection_id.into(),
            sql: format!("SELECT '{name}'"),
            created_at: created.into(),
            updated_at: updated.into(),
            ..Default::default()
        }
    }

    fn shared(id: &str, name: &str, folder: &str) -> SavedQuery {
        SavedQuery { folder_id: folder.into(), ..query(id, name, "", "", "") }
    }

    fn folder(id: &str, connections: &[&str]) -> SharedFolder {
        let connections = connections.iter().map(|c| c.to_string()).collect();
        SharedFolder { id: id.into(), path: format!("/repo/{id}"), connections }
    }

    fn names<'a>(items: &[&'a SavedQuery]) -> Vec<&'a str> {
        items.iter().map(|q| q.name.as_str()).collect()
    }

    fn sorted(list: &[SavedQuery], sort: SavedSort) -> Vec<&SavedQuery> {
        visible(list, None, "", sort, &Listed { connections: &[], folders: &[], pinned: &[] })
    }

    #[gpui_kit::test]
    fn writes_leave_the_ui_thread_and_finish_in_order(cx: &mut gpui_kit::TestAppContext) {
        use std::cell::RefCell;

        use crate::saved_panel::SavedPanel;
        use crate::test_support::{Env, in_root};

        let env = Env::new(cx);
        let (_panel, cx) = in_root(cx, SavedPanel::new);
        let log = Rc::new(RefCell::new(Vec::new()));
        let (first, second) = (log.clone(), log.clone());
        cx.update(|window, cx| {
            let query = SavedQuery { name: "Alpha".into(), sql: "SELECT 1".into(), ..Default::default() };
            write(
                window,
                cx,
                move |bar| bar.save_saved_query(query).unwrap().name,
                move |name, _, _| first.borrow_mut().push(name),
            );
            let count = |bar: &BarApp| bar.list_saved_queries("").len().to_string();
            write(window, cx, count, move |count, _, _| second.borrow_mut().push(count));
        });
        assert!(env.bar.list_saved_queries("").is_empty(), "nothing written by the caller");
        assert!(log.borrow().is_empty());
        cx.run_until_parked();
        assert_eq!(*log.borrow(), ["Alpha", "1"]);
    }

    #[test]
    fn names_sort_like_locale_compare_at_base_strength() {
        let list: Vec<SavedQuery> =
            ["beta", "Alpha", "alpha", "Élan", "elan", "zeta", "_x", "10 rows", "2 rows", "Ärger", "apple"]
                .iter()
                .enumerate()
                .map(|(i, n)| query(&i.to_string(), n, "", "", ""))
                .collect();
        assert_eq!(
            names(&sorted(&list, SavedSort::Name)),
            ["_x", "10 rows", "2 rows", "Alpha", "alpha", "apple", "Ärger", "beta", "Élan", "elan", "zeta"]
        );
    }

    #[test]
    fn dates_sort_newest_first_with_unparsable_last() {
        let list = vec![
            query("1", "old", "", "2024-01-01T00:00:00Z", "2025-06-01T00:00:00Z"),
            query("2", "new", "", "2025-01-01T00:00:00Z", "2024-06-01T00:00:00Z"),
            query("3", "broken", "", "", "not a date"),
        ];
        assert_eq!(names(&sorted(&list, SavedSort::CreatedAt)), ["new", "old", "broken"]);
        assert_eq!(names(&sorted(&list, SavedSort::UpdatedAt)), ["old", "new", "broken"]);
    }

    #[test]
    fn scope_keeps_connectionless_queries_and_the_filter_reads_connection_names() {
        let list =
            vec![query("1", "mine", "c1", "", ""), query("2", "theirs", "c2", "", ""), query("3", "any", "", "", "")];
        let connections = vec![ConnectionConfig { id: "c2".into(), name: "Warehouse".into(), ..Default::default() }];
        let listed = Listed { connections: &connections, folders: &[], pinned: &[] };
        assert_eq!(names(&visible(&list, Some("c1"), "", SavedSort::Name, &listed)), ["any", "mine"]);
        assert_eq!(names(&visible(&list, None, "WARE", SavedSort::Name, &listed)), ["theirs"]);
        assert_eq!(names(&visible(&list, None, "'min", SavedSort::Name, &listed)), ["mine"]);
    }

    #[test]
    fn pinned_queries_float_up_in_sort_order() {
        let list = vec![query("1", "a", "", "", ""), query("2", "b", "", "", ""), query("3", "c", "", "", "")];
        let pinned = vec!["3".to_string(), "2".to_string()];
        let listed = Listed { connections: &[], folders: &[], pinned: &pinned };
        assert_eq!(names(&visible(&list, None, "", SavedSort::Name, &listed)), ["b", "c", "a"]);
        assert_eq!(SavedSort::parse("updatedAt"), SavedSort::UpdatedAt);
        assert_eq!(SavedSort::parse("bogus"), SavedSort::Name);
    }

    #[test]
    fn a_shared_folder_shows_on_the_connections_it_is_linked_to() {
        let folders = vec![folder("repo", &["c1"])];
        let list = vec![query("1", "mine", "c1", "", ""), shared("repo:a.sql", "a", "repo")];
        let listed = Listed { connections: &[], folders: &folders, pinned: &[] };
        assert_eq!(names(&visible(&list, Some("c1/analytics"), "", SavedSort::Name, &listed)), ["a", "mine"]);
        assert!(visible(&list, Some("c2"), "", SavedSort::Name, &listed).is_empty());
        assert_eq!(names(&visible(&list, None, "", SavedSort::Name, &listed)), ["a", "mine"]);
    }

    #[test]
    fn shared_queries_open_where_their_folder_is_linked() {
        let folders = vec![folder("repo", &["c2", "c3"])];
        let shared = shared("repo:a.sql", "a", "repo");
        let order = |saved: &SavedQuery, preferred: &[&str]| {
            open_order(saved, &folders, preferred.iter().map(|id| id.to_string()).collect())
        };
        assert_eq!(order(&shared, &["c1"]), ["c2", "c3", "c1"], "the selected one isn't linked");
        assert_eq!(order(&shared, &["c3/sales", "c1"]), ["c3/sales", "c2", "c3", "c1"]);
        assert_eq!(order(&query("1", "mine", "c1", "", ""), &["c2"]), ["c1", "c2"], "a library query keeps its own");
    }

    #[test]
    fn groups_show_only_once_a_folder_is_linked() {
        let folders = vec![folder("repo", &["c1"]), folder("empty", &["c1"]), folder("other", &["c2"])];
        let list = [query("1", "mine", "c1", "", ""), shared("repo:a.sql", "a", "repo")];
        let shown: Vec<&SavedQuery> = list.iter().collect();
        assert!(sections(&shown, &folders, Some("c3"), false).is_none(), "the plain list");
        assert!(sections(&shown, &[], None, false).is_none());
        let keys = |sections: Option<Vec<Section>>| sections.unwrap().into_iter().map(|s| s.key).collect::<Vec<_>>();
        assert_eq!(keys(sections(&shown, &folders, Some("c1"), false)), [PERSONAL, "repo", "empty"]);
        assert_eq!(keys(sections(&shown, &folders, None, false)), [PERSONAL, "repo", "empty", "other"]);
        assert_eq!(
            keys(sections(&shown, &folders, Some("c1"), true)),
            [PERSONAL, "repo"],
            "filtering hides empty ones"
        );
        let only_shared: Vec<&SavedQuery> = shown[1..].to_vec();
        assert_eq!(keys(sections(&only_shared, &folders, Some("c1"), false)), ["repo", "empty"]);
    }
}
