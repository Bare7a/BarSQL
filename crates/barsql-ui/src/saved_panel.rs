use std::collections::BTreeSet;
use std::path::PathBuf;
use std::rc::Rc;

use barsql_app::BarApp;
use barsql_core::{ConnectionConfig, SavedQuery, SharedFolder};
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::base::ElementExt as _;
use gpui_kit::component::button::ButtonVariants;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::menu::{ContextMenuExt, PopupMenu, PopupMenuItem};
use gpui_kit::component::scroll::ScrollbarAxis;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{
    ActiveTheme, Icon, IconName, StyledExt, VirtualListScrollHandle, h_flex, v_flex, v_virtual_list,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use jiff::Timestamp;

use crate::dialogs::{self, Confirm, Prompt};
use crate::file_dialogs;
use crate::form;
use crate::history_panel::Scope;
use crate::hover_card::joined;
use crate::i18n::{I18n, t, t_with};
use crate::list_nav::{
    self, LIST_INSET, ListNav, NavCollapse, NavDelete, NavDown, NavExpand, NavFirst, NavLast, NavOpen, NavRename,
    NavUp, ROW_INSET,
};
use crate::relative_time::{format_relative_time, one_line_preview};
use crate::saved_queries::{self, Listed, PERSONAL, SORT_KEY, SavedQueries, SavedSort};
use crate::scrollbars::HoverScrollbar as _;
use crate::state::{set_setting, set_setting_json, setting, setting_json};
use crate::toast;
use crate::tokens::{ICON_2XS, RADIUS, TEXT_2XS, TEXT_SM, TEXT_XS};

const COLLAPSED_KEY: &str = "barsql-saved-collapsed";
// The list places rows by height, so a query row's padding and line heights are fixed.
const ROW_PAD: Rems = rems(0.231);
const NAME_LINE: f32 = std::f32::consts::GOLDEN_RATIO;
const PREVIEW_LINE: f32 = 1.45;
const GROUP_ROW_REM: f32 = 2.154;

pub enum SavedEvent {
    Open(SavedQuery),
    // Tabs linked to `from` follow the query to its new name or folder.
    Renamed { from: String, saved: SavedQuery },
}

#[derive(Clone)]
struct SavedDrag(Rc<SavedQuery>);

impl Render for SavedDrag {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        list_nav::drag_chip(SharedString::from(self.0.name.clone()), cx)
    }
}

#[derive(Clone)]
struct Group {
    key: String,
    label: SharedString,
    folder: Option<SharedFolder>,
    count: usize,
    collapsed: bool,
}

#[derive(Clone)]
enum Row {
    Group(Group),
    // `ordinal` counts query rows only, for the test selectors.
    Query { query: Rc<SavedQuery>, ordinal: usize },
}

impl Row {
    fn nav_id(&self) -> String {
        match self {
            Self::Group(group) => group_id(&group.key),
            Self::Query { query, .. } => query.id.clone(),
        }
    }
}

fn group_id(key: &str) -> String {
    format!("group:{key}")
}

fn rounded(window: &Window, rems: f32) -> Pixels {
    let scale = window.scale_factor();
    px((f32::from(window.rem_size()) * rems * scale).round() / scale)
}

fn query_row_height(window: &Window) -> Pixels {
    rounded(window, 2. * ROW_PAD.0 + TEXT_SM.0 * NAME_LINE + TEXT_XS.0 * PREVIEW_LINE)
}

pub struct SavedPanel {
    connection_id: Option<String>,
    connections: Vec<ConnectionConfig>,
    scope: Scope,
    sort: SavedSort,
    filter: Entity<InputState>,
    needle: String,
    collapsed: BTreeSet<String>,
    // Built again only once `stale`; the keys move through them.
    rows: Rc<[Row]>,
    stale: bool,
    #[cfg(test)]
    builds: usize,
    // The list builds only the rows on screen.
    nav: ListNav<VirtualListScrollHandle>,
    picking: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<SavedEvent> for SavedPanel {}

impl SavedPanel {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let placeholder = t(cx, "sidebar.filterSaved");
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        let subscriptions = vec![
            cx.subscribe(&filter, |this, filter, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.needle = filter.read(cx).value().to_string();
                    this.relist(cx);
                }
            }),
            cx.observe_global::<SavedQueries>(|this, cx| {
                this.forget_groups(cx);
                this.relist(cx);
            }),
            cx.observe_global_in::<I18n>(window, |this, window, cx| {
                this.stale = true;
                let placeholder = t(cx, "sidebar.filterSaved");
                this.filter.update(cx, |filter, cx| filter.set_placeholder(placeholder, window, cx));
            }),
        ];
        Self {
            connection_id: None,
            connections: Vec::new(),
            scope: Scope::Connection,
            sort: SavedSort::parse(&setting(cx, SORT_KEY).unwrap_or_default()),
            filter,
            needle: String::new(),
            collapsed: setting_json(cx, COLLAPSED_KEY),
            rows: Vec::new().into(),
            stale: true,
            #[cfg(test)]
            builds: 0,
            nav: ListNav::with_scroll(VirtualListScrollHandle::new(), cx),
            picking: Task::ready(()),
            _subscriptions: subscriptions,
        }
    }

    pub fn set_connection(&mut self, id: Option<String>, connections: Vec<ConnectionConfig>, cx: &mut Context<Self>) {
        self.connection_id = id;
        self.connections = connections;
        self.relist(cx);
    }

    fn relist(&mut self, cx: &mut Context<Self>) {
        self.stale = true;
        cx.notify();
    }

    fn filtering(&self) -> bool {
        !self.needle.trim().is_empty()
    }

    fn scope_id(&self) -> Option<&str> {
        match self.scope {
            Scope::Connection => self.connection_id.as_deref(),
            Scope::All => None,
        }
    }

    fn visible<'a>(&self, cx: &'a App) -> Vec<&'a SavedQuery> {
        let listed = Listed {
            connections: &self.connections,
            folders: saved_queries::folders(cx),
            pinned: saved_queries::pinned(cx),
        };
        saved_queries::visible(saved_queries::list(cx), self.scope_id(), &self.needle, self.sort, &listed)
    }

    // Grouped once a shared folder shows in the scope.
    fn build_rows(&self, cx: &App) -> Vec<Row> {
        let visible = self.visible(cx);
        let filtering = self.filtering();
        let Some(sections) = saved_queries::sections(&visible, saved_queries::folders(cx), self.scope_id(), filtering)
        else {
            let rows = visible.into_iter().enumerate();
            return rows.map(|(ordinal, query)| Row::Query { query: Rc::new(query.clone()), ordinal }).collect();
        };
        let (mut rows, mut ordinal) = (Vec::new(), 0);
        for section in sections {
            // While filtering, every group with a match shows open.
            let collapsed = !filtering && self.collapsed.contains(&section.key);
            let label = section
                .folder
                .map_or_else(|| t(cx, "sidebar.personal"), |f| f.label(saved_queries::folders(cx)).into());
            let count = section.queries.len();
            rows.push(Row::Group(Group { key: section.key, label, folder: section.folder.cloned(), count, collapsed }));
            if !collapsed {
                for query in section.queries {
                    rows.push(Row::Query { query: Rc::new(query.clone()), ordinal });
                    ordinal += 1;
                }
            }
        }
        rows
    }

    fn set_sort(&mut self, sort: SavedSort, cx: &mut Context<Self>) {
        self.sort = sort;
        set_setting(cx, SORT_KEY, sort.key());
        self.relist(cx);
    }

    // A forgotten folder's group leaves no collapsed state behind.
    fn forget_groups(&mut self, cx: &mut Context<Self>) {
        let folders = saved_queries::folders(cx);
        let count = self.collapsed.len();
        self.collapsed.retain(|key| key == PERSONAL || folders.iter().any(|folder| &folder.id == key));
        if self.collapsed.len() != count {
            set_setting_json(cx, COLLAPSED_KEY, &self.collapsed);
        }
    }

    // While filtering every group shows open, so a toggle would change nothing on screen.
    fn set_collapsed(&mut self, key: &str, collapse: bool, cx: &mut Context<Self>) {
        if self.filtering() {
            return;
        }
        let changed = if collapse { self.collapsed.insert(key.to_string()) } else { self.collapsed.remove(key) };
        if changed {
            set_setting_json(cx, COLLAPSED_KEY, &self.collapsed);
            self.relist(cx);
        }
    }

    fn rename(&mut self, query: SavedQuery, window: &mut Window, cx: &mut Context<Self>) {
        let prompt = Prompt {
            title: t(cx, "dialog.renameQueryTitle"),
            description: None,
            label: t(cx, "dialog.renameQueryLabel"),
            placeholder: SharedString::default(),
            initial: query.name.clone(),
            confirm: t(cx, "common.rename"),
        };
        let this = cx.entity().downgrade();
        dialogs::prompt(prompt, window, cx, move |name, window, cx| {
            if name == query.name {
                return;
            }
            let (renamed, from, this) = (SavedQuery { name, ..query.clone() }, query.id.clone(), this.clone());
            let save = move |bar: &BarApp| bar.save_saved_query(renamed).map_err(|error| error.message);
            saved_queries::write(window, cx, save, move |saved, window, cx| match saved {
                Ok(saved) => {
                    saved_queries::repin(&from, &saved.id, cx);
                    saved_queries::refresh(cx);
                    let event = SavedEvent::Renamed { from, saved };
                    let _ = this.update(cx, |_, cx| cx.emit(event));
                }
                Err(message) => saved_queries::failed(message, "errors.renameQueryFailed", window, cx),
            });
        });
    }

    fn delete(&mut self, query: SavedQuery, window: &mut Window, cx: &mut Context<Self>) {
        let description = match saved_queries::file_label(cx, &query.id) {
            Some(file) => t_with(cx, "dialog.deleteSharedDescription", &[("file", &file)]),
            None => t_with(cx, "dialog.deleteSavedDescription", &[("name", &query.name)]),
        };
        let confirm = Confirm {
            title: t(cx, "dialog.deleteSavedTitle"),
            description,
            detail: None,
            confirm: t(cx, "common.delete"),
            danger: true,
        };
        dialogs::confirm(confirm, window, cx, move |window, cx| {
            let id = query.id.clone();
            let delete = move |bar: &BarApp| bar.delete_saved_query(&id).map_err(|error| error.message);
            let id = query.id.clone();
            saved_queries::write(window, cx, delete, move |deleted, window, cx| {
                let detail = match deleted {
                    Ok(existed) => {
                        saved_queries::unpin(&id, cx);
                        (!existed).then(|| t(cx, "errors.deleteQueryFailedDetail").to_string())
                    }
                    Err(message) => Some(message),
                };
                if let Some(detail) = detail {
                    saved_queries::failed(detail, "errors.deleteQueryFailed", window, cx);
                }
                saved_queries::refresh(cx);
            });
        });
    }

    fn duplicate(query: &SavedQuery, window: &mut Window, cx: &mut App) {
        let copy = SavedQuery {
            name: t_with(cx, "sidebar.duplicateSuffix", &[("name", &query.name)]).to_string(),
            connection_id: query.connection_id.clone(),
            sql: query.sql.clone(),
            folder_id: query.folder_id.clone(),
            ..Default::default()
        };
        saved_queries::write(
            window,
            cx,
            move |bar| bar.save_saved_query(copy).map_err(|error| error.message),
            |saved, window, cx| match saved {
                Ok(_) => saved_queries::refresh(cx),
                Err(message) => saved_queries::failed(message, "errors.generic", window, cx),
            },
        );
    }

    // An empty `folder_id` is the library.
    fn move_query(&mut self, query: SavedQuery, folder_id: String, window: &mut Window, cx: &mut Context<Self>) {
        if query.folder_id == folder_id {
            return;
        }
        let connection_id = self.connection_id.clone().unwrap_or_default();
        let (this, from) = (cx.entity().downgrade(), query.id.clone());
        saved_queries::move_to(query, folder_id, connection_id, window, cx, move |saved, _, cx| {
            let _ = this.update(cx, |_, cx| cx.emit(SavedEvent::Renamed { from, saved }));
        });
    }

    fn add_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(connection_id) = self.connection_id.clone() else { return };
        let picked = file_dialogs::pick_folder(&t(cx, "sidebar.pickSharedFolder"), cx);
        self.picking = cx.spawn_in(window, async move |this, cx| {
            let Some(path) = picked.await else { return };
            let add = move |bar: &BarApp| bar.add_shared_folder(&path, &connection_id).map_err(|error| error.message);
            let added = this.update_in(cx, |_, window, cx| {
                saved_queries::write(window, cx, add, |added, window, cx| match added {
                    Ok(_) => {
                        saved_queries::refresh(cx);
                        saved_queries::rescan(cx);
                    }
                    Err(message) => saved_queries::failed(message, "errors.addFolderFailed", window, cx),
                })
            });
            added.ok();
        });
    }

    fn options_menu(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity().downgrade();
        let (scope, sort, connection_id) = (self.scope, self.sort, self.connection_id.clone());
        form::sidebar_menu(form::options_button("saved-options", t(cx, "tooltip.queryOptions")), move |menu, _, cx| {
            let pick_scope = |target: Scope| {
                let this = this.clone();
                move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                    let _ = this.update(cx, |this, cx| {
                        this.scope = target;
                        this.relist(cx);
                    });
                }
            };
            let mut menu = menu
                .item(
                    PopupMenuItem::new(t(cx, "sidebar.scopeConnection"))
                        .icon(Icon::new(Lucide::Database))
                        .checked(scope == Scope::Connection)
                        .on_click(pick_scope(Scope::Connection)),
                )
                .item(
                    PopupMenuItem::new(t(cx, "sidebar.scopeAll"))
                        .icon(Icon::new(IconName::Globe))
                        .checked(scope == Scope::All)
                        .on_click(pick_scope(Scope::All)),
                )
                .separator();
            for target in SavedSort::ALL {
                let (label, icon) = match target {
                    SavedSort::Name => ("sidebar.sortName", Lucide::ArrowDownAZ),
                    SavedSort::UpdatedAt => ("sidebar.sortUpdated", Lucide::Clock),
                    SavedSort::CreatedAt => ("sidebar.sortCreated", Lucide::CalendarPlus),
                };
                let this = this.clone();
                menu =
                    menu.item(PopupMenuItem::new(t(cx, label)).icon(Icon::new(icon)).checked(sort == target).on_click(
                        move |_, _, cx| {
                            let _ = this.update(cx, |this, cx| this.set_sort(target, cx));
                        },
                    ));
            }
            let Some(connection_id) = connection_id.clone() else { return menu };
            // The icon lines the caption up with the items.
            let caption = t(cx, "sidebar.sharedFolders");
            let label = caption.clone();
            let heading = PopupMenuItem::element(move |_, cx| {
                div().text_size(TEXT_2XS).text_color(cx.theme().muted_foreground).child(caption.clone())
            })
            .accessibility_label(label);
            menu = menu.separator().item(heading.icon(Icon::new(Lucide::Users)).disabled(true));
            let folders = saved_queries::folders(cx).to_vec();
            for folder in &folders {
                let (linked, folder_id, connection_id) =
                    (folder.shows_on(&connection_id), folder.id.clone(), connection_id.clone());
                menu = menu.item(
                    PopupMenuItem::new(folder.label(&folders))
                        .icon(Icon::new(IconName::Folder))
                        .checked(linked)
                        .on_click(move |_, window, cx| {
                            saved_queries::link(&folder_id, &connection_id, !linked, window, cx)
                        }),
                );
            }
            let this = this.clone();
            menu.item(
                PopupMenuItem::new(t(cx, "sidebar.addSharedFolder")).icon(Icon::new(Lucide::FolderPlus)).on_click(
                    move |_, window, cx| {
                        let _ = this.update(cx, |this, cx| this.add_folder(window, cx));
                    },
                ),
            )
        })
    }

    fn row_menu(
        &self,
        query: &Rc<SavedQuery>,
        pinned: bool,
        cx: &mut Context<Self>,
    ) -> impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static {
        let this = cx.entity().downgrade();
        let query = query.clone();
        move |menu, window, cx| {
            let with = |f: fn(&mut SavedPanel, SavedQuery, &mut Window, &mut Context<SavedPanel>)| {
                let (this, query) = (this.clone(), query.clone());
                move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                    let _ = this.update(cx, |this, cx| f(this, (*query).clone(), window, cx));
                }
            };
            let (pin_id, copy_sql, duplicate) = (query.id.clone(), query.clone(), query.clone());
            let open = this.clone();
            let open_query = query.clone();
            // The library, if the query isn't in it, then every other folder.
            let mut places: Vec<(String, SharedString)> = Vec::new();
            if !query.folder_id.is_empty() {
                places.push((String::new(), t(cx, "sidebar.personal")));
            }
            let folders = saved_queries::folders(cx);
            let others = folders.iter().filter(|folder| folder.id != query.folder_id);
            places.extend(others.map(|folder| (folder.id.clone(), folder.label(folders).into())));
            let (mover, moved) = (this.clone(), query.clone());
            menu.item(PopupMenuItem::new(t(cx, "sidebar.openQuery")).on_click(move |_, _, cx| {
                let event = SavedEvent::Open((*open_query).clone());
                let _ = open.update(cx, |_, cx| cx.emit(event));
            }))
            .item(
                PopupMenuItem::new(t(cx, if pinned { "sidebar.unpin" } else { "sidebar.pin" }))
                    .on_click(move |_, _, cx| saved_queries::toggle_pin(&pin_id, cx)),
            )
            .item(PopupMenuItem::new(t(cx, "sidebar.rename")).on_click(with(Self::rename)))
            .item(
                PopupMenuItem::new(t(cx, "sidebar.duplicate"))
                    .on_click(move |_, window, cx| Self::duplicate(&duplicate, window, cx)),
            )
            .when(!places.is_empty(), |menu| {
                menu.submenu(t(cx, "sidebar.moveQueryTo"), window, cx, move |mut menu, _, _| {
                    for (folder_id, label) in places.clone() {
                        let (mover, moved) = (mover.clone(), moved.clone());
                        menu = menu.item(PopupMenuItem::new(label).on_click(move |_, window, cx| {
                            let folder_id = folder_id.clone();
                            let _ =
                                mover.update(cx, |this, cx| this.move_query((*moved).clone(), folder_id, window, cx));
                        }));
                    }
                    menu
                })
            })
            .item(PopupMenuItem::new(t(cx, "sidebar.copySql")).on_click(move |_, _, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(copy_sql.sql.clone()));
                toast::success(t(cx, "toast.copiedClipboard"), cx);
            }))
            .separator()
            .item(
                crate::context_menu::danger_item(t(cx, "sidebar.deleteEllipsis"), Lucide::Trash, cx)
                    .on_click(with(Self::delete)),
            )
        }
    }

    fn group_menu(
        &self,
        folder: &SharedFolder,
    ) -> impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static {
        let path = PathBuf::from(&folder.path);
        let linked = self.connection_id.clone().filter(|id| folder.shows_on(id));
        let folder_id = folder.id.clone();
        move |menu, _, cx| {
            let path = path.clone();
            let menu = menu.item(
                PopupMenuItem::new(t(cx, "sidebar.openFolder"))
                    .icon(Icon::new(Lucide::FolderOpen))
                    .on_click(move |_, _, cx| file_dialogs::open_path(&path, cx)),
            );
            let Some(connection_id) = linked.clone() else { return menu };
            let folder_id = folder_id.clone();
            menu.separator().item(
                PopupMenuItem::new(t(cx, "sidebar.removeFromConnection"))
                    .on_click(move |_, window, cx| saved_queries::link(&folder_id, &connection_id, false, window, cx)),
            )
        }
    }

    #[cfg(test)]
    pub(crate) fn listed(&self, cx: &App) -> Vec<(String, bool)> {
        let pinned = saved_queries::pinned(cx);
        self.visible(cx).into_iter().map(|query| (query.name.clone(), pinned.contains(&query.id))).collect()
    }

    // (label, count, collapsed); empty for the plain list.
    #[cfg(test)]
    pub(crate) fn groups(&self, cx: &App) -> Vec<(String, usize, bool)> {
        let groups = self.build_rows(cx).into_iter().filter_map(|row| match row {
            Row::Group(group) => Some((group.label.to_string(), group.count, group.collapsed)),
            Row::Query { .. } => None,
        });
        groups.collect()
    }

    #[cfg(test)]
    pub fn focus_list(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.nav.focus_list(window, cx);
    }

    fn step(&mut self, step: isize, cx: &mut Context<Self>) {
        let rows: Vec<(String, usize)> = self.rows.iter().enumerate().map(|(ix, row)| (row.nav_id(), ix)).collect();
        self.nav.step(&rows, step);
        cx.notify();
    }

    fn nav_row(&self) -> Option<Row> {
        let id = self.nav.cursor()?;
        self.rows.iter().find(|row| row.nav_id() == id).cloned()
    }

    fn nav_query(&self) -> Option<SavedQuery> {
        match self.nav_row()? {
            Row::Query { query, .. } => Some((*query).clone()),
            Row::Group(_) => None,
        }
    }

    // Left on a query goes up to its group, and on an open group closes it.
    fn collapse(&mut self, cx: &mut Context<Self>) {
        let rows = self.rows.clone();
        let Some(at) = self.nav.cursor().and_then(|id| rows.iter().position(|row| row.nav_id() == id)) else { return };
        match &rows[at] {
            Row::Group(group) => self.set_collapsed(&group.key, true, cx),
            Row::Query { .. } => {
                let Some(group) = rows[..at].iter().rposition(|row| matches!(row, Row::Group(_))) else { return };
                self.step(group as isize - at as isize, cx);
            }
        }
    }

    fn expand(&mut self, cx: &mut Context<Self>) {
        if let Some(Row::Group(Group { key, collapsed: true, .. })) = self.nav_row() {
            self.set_collapsed(&key, false, cx);
        }
    }

    fn render_group(&self, group: &Group, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let Group { key, label, folder, count, collapsed } = group;
        let (id, folder, collapsed) = (group_id(key), folder.as_ref(), *collapsed);
        let ring = self.nav.ringed(&id, window);
        let (toggle, target) = (key.clone(), folder.map(|folder| folder.id.clone()).unwrap_or_default());
        let path: Option<SharedString> = folder.map(|folder| folder.path.clone().into());
        let menu = folder.map(|folder| self.group_menu(folder));
        let icon = Icon::new(if folder.is_some() { Lucide::Users } else { Lucide::Bookmark });
        let header = format!("saved-group-{key}");
        let row =
            list_nav::group_header(SharedString::from(header.clone()), collapsed, icon, label.clone(), *count, cx)
                .debug_selector(move || header)
                .w_full()
                .h(rounded(window, GROUP_ROW_REM))
                .px(ROW_INSET)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, window, cx| this.nav.pick(&id, window, cx)),
                )
                .on_click(cx.listener(move |this, _, _, cx| this.set_collapsed(&toggle, !collapsed, cx)))
                .drag_over::<SavedDrag>(|style, _, _, cx| list_nav::drop_ring(style, cx))
                .on_drop(cx.listener(move |this, drag: &SavedDrag, window, cx| {
                    this.move_query((*drag.0).clone(), target.clone(), window, cx)
                }))
                .when_some(path, |el, path| el.tooltip(move |window, cx| Tooltip::new(path.clone()).build(window, cx)))
                .when(ring, |el| list_nav::ring(el, cx));
        match menu {
            Some(menu) => row.context_menu(menu).into_any_element(),
            None => row.into_any_element(),
        }
    }

    fn render_row(
        &self,
        ix: usize,
        query: &Rc<SavedQuery>,
        now_ms: i64,
        draggable: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let ring = self.nav.ringed(&query.id, window);
        let theme = cx.theme().clone();
        let pinned = saved_queries::pinned(cx).contains(&query.id);
        let connection =
            saved_queries::where_it_runs(&self.connections, &query.connection_id, self.scope == Scope::All);
        let meta = row_meta(query, self.sort, connection.as_deref(), cx.global::<I18n>().lang(), now_ms);
        let menu = self.row_menu(query, pinned, cx);
        let (open, pin_id, rename, delete) = (query.clone(), query.id.clone(), query.clone(), query.clone());
        h_flex()
            .id(SharedString::from(format!("saved-{ix}-{}", query.id)))
            .debug_selector(move || format!("saved-row-{ix}"))
            .group("saved-row")
            .relative()
            .w_full()
            .h(query_row_height(window))
            .px(ROW_INSET)
            .py(ROW_PAD)
            .rounded(RADIUS)
            .gap(rems(0.462))
            .cursor_pointer()
            .hover(|s| s.bg(theme.sidebar_accent))
            .child(
                v_flex()
                    .debug_selector(move || format!("saved-text-{ix}"))
                    .flex_1()
                    .min_w_0()
                    .child(
                        h_flex()
                            .gap(rems(0.231))
                            .when(pinned, |el| {
                                el.child(Icon::new(Lucide::Pin).size(ICON_2XS).text_color(theme.primary))
                            })
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(TEXT_SM)
                                    .line_height(relative(NAME_LINE))
                                    .font_semibold()
                                    .child(query.name.clone()),
                            )
                            .children(meta.map(|meta| {
                                div().flex_none().text_size(TEXT_2XS).text_color(theme.muted_foreground).child(meta)
                            })),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_size(TEXT_XS)
                            .line_height(relative(PREVIEW_LINE))
                            .font_family(theme.mono_font_family.clone())
                            .text_color(theme.muted_foreground)
                            .child(one_line_preview(&query.sql, 120)),
                    ),
            )
            .child(
                self.nav
                    .hover_actions("saved-row", ROW_INSET, LIST_INSET, window, cx)
                    .child(
                        list_nav::row_button(
                            SharedString::from(format!("saved-pin-{ix}")),
                            if pinned { Lucide::PinOff } else { Lucide::Pin },
                        )
                        .debug_selector(move || format!("saved-pin-{ix}"))
                        .tooltip(t(cx, if pinned { "sidebar.unpin" } else { "sidebar.pin" }))
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            saved_queries::toggle_pin(&pin_id, cx);
                        }),
                    )
                    .child(
                        list_nav::row_button(SharedString::from(format!("saved-rename-{ix}")), Lucide::SquarePen)
                            .debug_selector(move || format!("saved-rename-{ix}"))
                            .tooltip(t(cx, "tooltip.renameSavedQueryBtn"))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.rename((*rename).clone(), window, cx);
                            })),
                    )
                    .child(
                        list_nav::row_button(SharedString::from(format!("saved-delete-{ix}")), Lucide::Trash)
                            .danger()
                            .outline()
                            .debug_selector(move || format!("saved-delete-{ix}"))
                            .tooltip(t(cx, "tooltip.deleteSavedQuery"))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.delete((*delete).clone(), window, cx);
                            })),
                    ),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener({
                    let id = query.id.clone();
                    move |this, _, window, cx| this.nav.pick(&id, window, cx)
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener({
                    let id = query.id.clone();
                    move |this, _, window, cx| {
                        this.nav.point_at(&id, window, cx);
                        cx.notify();
                    }
                }),
            )
            .when(ring, |el| list_nav::ring(el, cx))
            .when(draggable, |el| el.on_drag(SavedDrag(query.clone()), |drag, _, _, cx| cx.new(|_| drag.clone())))
            .on_click(cx.listener(move |_, _, _, cx| cx.emit(SavedEvent::Open((*open).clone()))))
            .context_menu(menu)
            .into_any_element()
    }
}

// The connection in the All scope, and the query's age when sorted by a date.
fn row_meta(query: &SavedQuery, sort: SavedSort, connection: Option<&str>, lang: &str, now_ms: i64) -> Option<String> {
    let date = match sort {
        SavedSort::Name => "",
        SavedSort::UpdatedAt => &query.updated_at,
        SavedSort::CreatedAt => &query.created_at,
    };
    let meta = joined([connection.unwrap_or_default().to_string(), format_relative_time(date, lang, now_ms)]);
    (!meta.is_empty()).then_some(meta)
}

impl Render for SavedPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let field = div()
            .debug_selector(|| "saved-filter".into())
            .child(form::search_input(&self.filter, window, cx).cleanable(true));
        let filter_bar = form::filter_bar(field).child(self.options_menu(cx));
        if self.stale {
            self.rows = self.build_rows(cx).into();
            self.stale = false;
            #[cfg(test)]
            {
                self.builds += 1;
            }
        }
        let rows = self.rows.clone();
        let grouped = rows.iter().any(|row| matches!(row, Row::Group(_)));
        let now_ms = Timestamp::now().as_millisecond();
        let body = if rows.is_empty() && saved_queries::list(cx).is_empty() {
            form::empty_state(Some(Icon::new(Lucide::Bookmark)), t(cx, "sidebar.noSaved"), cx)
                .child(div().text_size(TEXT_XS).child(t(cx, "sidebar.savedEmptyHint")))
                .into_any_element()
        } else if rows.is_empty() {
            let key = if !self.needle.trim().is_empty() {
                "sidebar.noMatches"
            } else if self.scope == Scope::Connection {
                "sidebar.noSavedForConnection"
            } else {
                "sidebar.noSaved"
            };
            form::empty_state(None, t(cx, key), cx).into_any_element()
        } else {
            let (query_height, group_height) = (query_row_height(window), rounded(window, GROUP_ROW_REM));
            let height = |row: &Row| if matches!(row, Row::Group(_)) { group_height } else { query_height };
            let sizes: Vec<Size<Pixels>> = rows.iter().map(|row| size(px(0.), height(row))).collect();
            let list = v_virtual_list(cx.entity(), "saved-list", Rc::new(sizes), move |this, range, window, cx| {
                range
                    .map(|ix| match &rows[ix] {
                        Row::Group(group) => this.render_group(group, window, cx),
                        Row::Query { query, ordinal } => this.render_row(*ordinal, query, now_ms, grouped, window, cx),
                    })
                    .collect::<Vec<_>>()
            })
            .track_scroll(&self.nav.scroll)
            .size_full()
            .px(LIST_INSET)
            .pb(LIST_INSET);
            div()
                .debug_selector(|| "saved-list".into())
                .key_context(list_nav::CONTEXT)
                .track_focus(&self.nav.focus)
                .relative()
                .size_full()
                .on_action(cx.listener(|this, _: &NavUp, _, cx| this.step(-1, cx)))
                .on_action(cx.listener(|this, _: &NavDown, _, cx| this.step(1, cx)))
                .on_action(cx.listener(|this, _: &NavFirst, _, cx| this.step(isize::MIN, cx)))
                .on_action(cx.listener(|this, _: &NavLast, _, cx| this.step(isize::MAX, cx)))
                .on_action(cx.listener(|this, _: &NavCollapse, _, cx| this.collapse(cx)))
                .on_action(cx.listener(|this, _: &NavExpand, _, cx| this.expand(cx)))
                .on_action(cx.listener(|this, _: &NavOpen, _, cx| match this.nav_row() {
                    Some(Row::Query { query, .. }) => cx.emit(SavedEvent::Open((*query).clone())),
                    Some(Row::Group(group)) => this.set_collapsed(&group.key, !group.collapsed, cx),
                    None => {}
                }))
                .on_action(cx.listener(|this, _: &NavDelete, window, cx| {
                    if let Some(query) = this.nav_query() {
                        this.delete(query, window, cx);
                    }
                }))
                .on_action(cx.listener(|this, _: &NavRename, window, cx| {
                    if let Some(query) = this.nav_query() {
                        this.rename(query, window, cx);
                    }
                }))
                .child(list)
                .on_prepaint(self.nav.clearance.watch(self.nav.scroll.clone()))
                .hover_scrollbar(&self.nav.scroll, ScrollbarAxis::Vertical)
                .into_any_element()
        };
        let body = div().flex_1().min_h_0().when(grouped, |el| el.key_context(list_nav::GROUPS)).child(body);
        v_flex().size_full().child(filter_bar).child(body)
    }
}

#[cfg(test)]
mod tests {
    use barsql_core::SavedQuery;
    use gpui_kit::{Entity, TestAppContext, VisualTestContext};
    use jiff::Timestamp;

    use super::{SavedPanel, row_meta};
    use crate::saved_queries::{self, PERSONAL, SavedSort};
    use crate::test_support::{Env, in_root};

    fn with_folder(cx: &mut TestAppContext) -> (Env, tempfile::TempDir, Entity<SavedPanel>, &mut VisualTestContext) {
        let env = Env::new(cx);
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("shared.sql"), "SELECT 2").unwrap();
        env.bar.add_shared_folder(dir.path(), &env.connection.id).unwrap();
        let query = SavedQuery {
            name: "Mine".into(),
            connection_id: env.connection.id.clone(),
            sql: "SELECT 1".into(),
            ..Default::default()
        };
        env.bar.save_saved_query(query).unwrap();
        cx.update(saved_queries::refresh);
        let (panel, cx) = in_root(cx, SavedPanel::new);
        let (id, connections) = (env.connection.id.clone(), env.bar.list_connections());
        panel.update(cx, |panel, cx| panel.set_connection(Some(id), connections, cx));
        cx.run_until_parked();
        (env, dir, panel, cx)
    }

    fn draw(cx: &mut VisualTestContext) {
        cx.update(|window, cx| window.draw(cx).clear(cx));
    }

    #[gpui_kit::test]
    fn a_group_clicked_while_filtering_stays_open_after(cx: &mut TestAppContext) {
        let (_env, _dir, panel, cx) = with_folder(cx);
        let set_needle = |needle: &str, panel: &mut SavedPanel, cx: &mut gpui_kit::Context<SavedPanel>| {
            panel.needle = needle.into();
            panel.relist(cx);
        };
        panel.update(cx, |panel, cx| {
            set_needle("mine", panel, cx);
            panel.set_collapsed(PERSONAL, true, cx);
            set_needle("", panel, cx);
        });
        let groups = panel.read_with(cx, |panel, cx| panel.groups(cx));
        assert!(groups.iter().all(|(_, _, collapsed)| !collapsed), "{groups:?}");
        assert!(panel.read_with(cx, |panel, _| panel.collapsed.is_empty()), "nothing saved");
    }

    #[gpui_kit::test]
    fn the_rows_are_built_again_only_when_something_changed(cx: &mut TestAppContext) {
        let (env, _dir, panel, cx) = with_folder(cx);
        let builds = |cx: &mut VisualTestContext| panel.read_with(cx, |panel, _| panel.builds);
        let before = builds(cx);
        assert!(before >= 1);
        for _ in 0..3 {
            draw(cx);
        }
        assert_eq!(builds(cx), before, "frames alone reuse the rows");
        panel.update(cx, |panel, cx| {
            panel.needle = "mine".into();
            panel.relist(cx);
        });
        draw(cx);
        assert_eq!(builds(cx), before + 1, "a filter change");
        let query = SavedQuery { name: "Mine too".into(), sql: "SELECT 3".into(), ..Default::default() };
        env.bar.save_saved_query(query).unwrap();
        cx.update(|_, cx| saved_queries::refresh(cx));
        draw(cx);
        assert_eq!(builds(cx), before + 2, "a changed list");
        let shown = panel.read_with(cx, |panel, _| panel.rows.len());
        assert_eq!(shown, 3, "the group and both matches");
    }

    #[test]
    fn a_date_sort_shows_how_old_each_query_is() {
        let now_ms = "2026-10-25T10:00:00Z".parse::<Timestamp>().unwrap().as_millisecond();
        let query = SavedQuery {
            created_at: "2026-10-22T10:00:00Z".into(),
            updated_at: "2026-10-25T09:00:00Z".into(),
            ..Default::default()
        };
        let meta = |sort, connection| row_meta(&query, sort, connection, "en", now_ms);
        assert_eq!(meta(SavedSort::UpdatedAt, None).as_deref(), Some("1 hour ago"));
        assert_eq!(meta(SavedSort::CreatedAt, None).as_deref(), Some("3 days ago"));
        assert_eq!(meta(SavedSort::CreatedAt, Some("Forum")).as_deref(), Some("Forum · 3 days ago"));
        assert_eq!(meta(SavedSort::Name, Some("Forum")).as_deref(), Some("Forum"));
        assert_eq!(meta(SavedSort::Name, None), None);
        let undated = SavedQuery::default();
        assert_eq!(row_meta(&undated, SavedSort::UpdatedAt, None, "en", now_ms), None, "no date to show");
    }
}
