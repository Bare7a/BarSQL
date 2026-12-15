use std::ops::Range;
use std::rc::Rc;

use barsql_core::{ColumnInfo, ConnectionConfig};
use barsql_sql::schema_diff::{ColumnDiff, TableDiff, Tables, diff, sync_script};
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::menu::{DropdownMenu, PopupMenu, PopupMenuItem};
use gpui_kit::component::scroll::ScrollbarAxis;
use gpui_kit::component::{ActiveTheme, Disableable, Icon, IconName, Sizable, StyledExt, WindowExt, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::form::{self, LargeButton as _};
use crate::i18n::{t, t_count, t_with};
use crate::modal::{self, Modal};
use crate::schema::{self, Schemas, TableColumns};
use crate::scrollbars::HoverScrollbar as _;
use crate::state;
use crate::toast;
use crate::tokens::{ICON_XS, TEXT_SM, TEXT_XS};

// Tables a side loads. The result says when a side has more.
const MAX_TABLES: usize = 500;

type OnScript = Rc<dyn Fn(ConnectionConfig, String, &mut Window, &mut App)>;

enum Compare {
    Idle,
    Loading,
    // `partial` says which sides had more tables than were compared. `rows` are the listed table and column
    // indices in `diffs`.
    Ready { diffs: Vec<TableDiff>, rows: Vec<(usize, Option<usize>)>, script: SharedString, partial: Vec<SharedString> },
    Failed(String),
}

// Each table, then each changed table's columns under it.
fn list_rows(diffs: &[TableDiff]) -> Vec<(usize, Option<usize>)> {
    let mut rows = Vec::new();
    for (ix, table) in diffs.iter().enumerate() {
        rows.push((ix, None));
        if let TableDiff::Changed { columns, .. } = table {
            rows.extend((0..columns.len()).map(|column| (ix, Some(column))));
        }
    }
    rows
}

// Compares one schema with another of the same kind of database, and writes the SQL that brings the second up to
// the first.
pub struct SchemaDiffView {
    source: ConnectionConfig,
    source_schema: String,
    targets: Vec<ConnectionConfig>,
    target: usize,
    target_schema: Option<String>,
    state: Compare,
    max_tables: usize,
    scroll: UniformListScrollHandle,
    on_script: OnScript,
    _schemas: Subscription,
    _task: Task<()>,
}

impl SchemaDiffView {
    fn new(source: ConnectionConfig, source_schema: String, on_script: OnScript, cx: &mut Context<Self>) -> Self {
        // The source's own connection first, so another schema of it is one pick away. Databases opened under a
        // connection count as targets too.
        let saved = state::bar(cx).list_connections();
        let opened = schema::opened_databases(&saved, cx);
        let mut targets: Vec<ConnectionConfig> =
            saved.into_iter().chain(opened).filter(|c| c.driver == source.driver && c.id != source.id).collect();
        targets.insert(0, source.clone());
        let mut this = Self {
            source,
            source_schema,
            targets,
            target: 0,
            target_schema: None,
            state: Compare::Idle,
            max_tables: MAX_TABLES,
            scroll: UniformListScrollHandle::new(),
            on_script,
            _schemas: cx.observe_global::<Schemas>(|this, cx| {
                this.pick_default_schema(cx);
                cx.notify();
            }),
            _task: Task::ready(()),
        };
        this.set_target(0, cx);
        this
    }

    fn target(&self) -> &ConnectionConfig {
        &self.targets[self.target]
    }

    fn schemas(&self, cx: &App) -> Option<Vec<String>> {
        let target = self.target();
        let schemas = schema::get(cx, &target.id)?.schemas()?;
        Some(schemas.iter().map(|s| s.name.clone()).collect())
    }

    fn set_target(&mut self, ix: usize, cx: &mut Context<Self>) {
        self.target = ix.min(self.targets.len() - 1);
        self.target_schema = None;
        self.reset();
        let target = self.target().clone();
        schema::ensure_loaded(&target.id, target.driver.clone(), cx);
        self.pick_default_schema(cx);
        cx.notify();
    }

    fn set_target_schema(&mut self, schema: String, cx: &mut Context<Self>) {
        self.target_schema = Some(schema);
        self.reset();
        cx.notify();
    }

    // Drops the result and any comparison still running, which was for the old target.
    fn reset(&mut self) {
        self.state = Compare::Idle;
        self._task = Task::ready(());
    }

    // Another schema of the same connection, or the same-named one elsewhere.
    fn pick_default_schema(&mut self, cx: &App) {
        if self.target_schema.is_some() {
            return;
        }
        let Some(schemas) = self.schemas(cx) else { return };
        let same = self.target().id == self.source.id;
        self.target_schema = match same {
            true => schemas.iter().find(|s| **s != self.source_schema).cloned(),
            false => schemas.iter().find(|s| **s == self.source_schema).or(schemas.first()).cloned(),
        };
    }

    fn can_compare(&self) -> bool {
        self.target_schema.is_some() && !matches!(self.state, Compare::Loading)
    }

    // The script that syncs the target, once a comparison found differences.
    fn script(&self) -> Option<SharedString> {
        match &self.state {
            Compare::Ready { script, .. } if !script.is_empty() => Some(script.clone()),
            _ => None,
        }
    }

    fn open_script(&self, window: &mut Window, cx: &mut App) {
        let Some(script) = self.script() else { return };
        let (on_script, target) = (self.on_script.clone(), self.target().clone());
        window.close_dialog(cx);
        on_script(target, script.to_string(), window, cx);
    }

    // Enter opens the script once there is one, else compares.
    fn enter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.script() {
            Some(_) => self.open_script(window, cx),
            None => self.compare(cx),
        }
    }

    fn compare(&mut self, cx: &mut Context<Self>) {
        if !self.can_compare() {
            return;
        }
        let Some(target_schema) = self.target_schema.clone() else { return };
        let target = self.target().clone();
        // Views have no table to create or alter, so neither side lists them.
        let source = schema::load_table_columns(&self.source.id, &self.source_schema, self.max_tables, cx);
        let other = schema::load_table_columns(&target.id, &target_schema, self.max_tables, cx);
        self.state = Compare::Loading;
        self._task = cx.spawn(async move |this, cx| {
            let (source, other) = (source.await, other.await);
            let _ = this.update(cx, |this, cx| {
                if this.target().id != target.id || this.target_schema.as_ref() != Some(&target_schema) {
                    return;
                }
                let sides =
                    [(this.source.label(), this.source_schema.clone()), (target.label(), target_schema.clone())];
                this.state = match (source, other) {
                    (Ok((source_total, source)), Ok((other_total, other))) => {
                        let counts = [(source.len(), source_total), (other.len(), other_total)];
                        let partial = sides
                            .iter()
                            .zip(counts)
                            .filter(|(_, (compared, total))| compared < total)
                            .map(|((label, schema), (compared, total))| {
                                let (compared, total) = (compared.to_string(), total.to_string());
                                let name = format!("{label} · {schema}");
                                let args = [
                                    ("compared", compared.as_str()),
                                    ("total", total.as_str()),
                                    ("name", name.as_str()),
                                ];
                                t_with(cx, "schemaDiff.partial", &args)
                            })
                            .collect();
                        match (complete(source), complete(other)) {
                            (Ok(source), Ok(other)) => {
                                let diffs = diff(&source, &other);
                                let script = sync_script(&target.driver, &target_schema, &diffs).into();
                                Compare::Ready { rows: list_rows(&diffs), diffs, script, partial }
                            }
                            (Err((table, error)), _) | (_, Err((table, error))) => {
                                let args = [("table", table.as_str()), ("error", error.as_str())];
                                Compare::Failed(t_with(cx, "schemaDiff.columnsFailed", &args).to_string())
                            }
                        }
                    }
                    (Err(error), _) | (_, Err(error)) => Compare::Failed(error),
                };
                cx.notify();
            });
        });
        cx.notify();
    }

    fn pickers(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let this = cx.entity().downgrade();
        let connections: Vec<(usize, SharedString)> =
            self.targets.iter().enumerate().map(|(ix, c)| (ix, SharedString::from(c.label()))).collect();
        let current = self.target;
        let connection = form::select("diff-target-connection", self.target().label(), cx)
            .debug_selector(|| "diff-target-connection".into())
            .dropdown_menu({
                let this = this.clone();
                move |menu: PopupMenu, window, _| {
                    let mut menu = crate::context_menu::fit_to_window(menu, window);
                    for (ix, name) in &connections {
                        let (this, ix) = (this.clone(), *ix);
                        menu = menu.item(PopupMenuItem::new(name.clone()).checked(current == ix).on_click(
                            move |_, _, cx| {
                                let _ = this.update(cx, |view, cx| view.set_target(ix, cx));
                            },
                        ));
                    }
                    menu
                }
            });
        let schemas = self.schemas(cx).unwrap_or_default();
        let picked = self.target_schema.clone();
        let schema = match &picked {
            Some(name) => form::select("diff-target-schema", name.clone(), cx),
            None => form::select_placeholder("diff-target-schema", t(cx, "schemaDiff.pickSchema"), cx),
        };
        let schema = schema.debug_selector(|| "diff-target-schema".into()).disabled(schemas.is_empty()).dropdown_menu(
            move |menu: PopupMenu, window, _| {
                let mut menu = crate::context_menu::fit_to_window(menu, window);
                for name in &schemas {
                    let (this, name) = (this.clone(), name.clone());
                    let checked = picked.as_deref() == Some(name.as_str());
                    menu = menu.item(PopupMenuItem::new(name.clone()).checked(checked).on_click(move |_, _, cx| {
                        let _ = this.update(cx, |view, cx| view.set_target_schema(name.clone(), cx));
                    }));
                }
                menu
            },
        );
        let theme = cx.theme();
        h_flex()
            .flex_none()
            .flex_wrap()
            .gap(rems(0.615))
            .px(rems(1.231))
            .py(rems(0.769))
            .border_b_1()
            .border_color(theme.border)
            .text_size(TEXT_SM)
            .child(div().font_semibold().child(format!("{} · {}", self.source.label(), self.source_schema)))
            .child(div().text_color(theme.muted_foreground).child(t(cx, "schemaDiff.with")))
            .child(div().w(rems(13.846)).child(connection))
            .child(div().w(rems(13.846)).child(schema))
            .child(
                form::field_button("diff-compare")
                    .debug_selector(|| "diff-compare".into())
                    .primary()
                    .label(t(cx, "schemaDiff.compare"))
                    .disabled(!self.can_compare())
                    .on_click(cx.listener(|view, _, _, cx| view.compare(cx))),
            )
    }

    // The differences scroll in a list that builds only the rows on screen; everything else is short.
    fn listed(&self) -> bool {
        matches!(&self.state, Compare::Ready { diffs, .. } if !diffs.is_empty())
    }

    fn results(&self, cx: &mut Context<Self>) -> AnyElement {
        let note = |text: SharedString, cx: &App| form::empty_state(None, text, cx).into_any_element();
        let Compare::Ready { diffs, rows, partial, .. } = &self.state else {
            return match &self.state {
                Compare::Loading => form::loading_state(t(cx, "schemaDiff.loading"), cx).into_any_element(),
                Compare::Failed(error) => form::error(error.clone(), cx).m(rems(1.231)).into_any_element(),
                _ => note(t(cx, "schemaDiff.hint"), cx),
            };
        };
        let partial = (!partial.is_empty()).then(|| {
            v_flex()
                .debug_selector(|| "diff-partial".into())
                .flex_none()
                .mx(rems(1.231))
                .mt(rems(0.769))
                .gap(rems(0.231))
                .text_size(TEXT_XS)
                .text_color(cx.theme().warning)
                .children(partial.iter().cloned())
        });
        if diffs.is_empty() {
            return v_flex().children(partial).child(note(t(cx, "schemaDiff.same"), cx)).into_any_element();
        }
        let list = uniform_list("diff-rows", rows.len(), cx.processor(Self::render_rows))
            .track_scroll(&self.scroll)
            .size_full()
            .px(rems(1.231))
            .py(rems(0.769));
        let area =
            div().relative().flex_1().min_h_0().child(list).hover_scrollbar(&self.scroll, ScrollbarAxis::Vertical);
        v_flex().flex_1().min_h_0().children(partial).child(area).into_any_element()
    }

    fn render_rows(&mut self, range: Range<usize>, _: &mut Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let Compare::Ready { diffs, rows, .. } = &self.state else { return Vec::new() };
        #[cfg(test)]
        BUILT.set(BUILT.get() + range.len());
        let theme = cx.theme();
        let target = self.target_schema.clone().unwrap_or_default();
        let (added, removed, changed) = (theme.success, theme.danger, theme.warning);
        let line = |icon: Lucide, color: Hsla, text: String, detail: String, indent: bool| {
            h_flex()
                .w_full()
                .text_size(TEXT_SM)
                .gap(rems(0.462))
                .py(rems(0.231))
                .when(indent, |el| el.pl(rems(1.538)))
                .child(Icon::new(icon).size(ICON_XS).text_color(color))
                .child(div().min_w_0().truncate().child(text))
                .child(div().flex_none().text_size(TEXT_XS).text_color(theme.muted_foreground).child(detail))
        };
        let type_of = |c: &ColumnInfo| c.data_type.to_lowercase();
        let row = |table: &TableDiff, column: Option<usize>| match (table, column) {
            (TableDiff::Missing { name, columns }, _) => line(
                Lucide::Plus,
                added,
                name.clone(),
                t_with(cx, "schemaDiff.missingTable", &[("schema", &target), ("count", &columns.len().to_string())])
                    .to_string(),
                false,
            ),
            (TableDiff::Extra { name }, _) => line(
                Lucide::Minus,
                removed,
                name.clone(),
                t_with(cx, "schemaDiff.extraTable", &[("schema", &target)]).to_string(),
                false,
            ),
            (TableDiff::Changed { name, columns }, None) => {
                let count = t_count(cx, "schemaDiff.changedTable", columns.len() as i64, &[]).to_string();
                line(Lucide::Pencil, changed, name.clone(), count, false)
            }
            (TableDiff::Changed { columns, .. }, Some(column)) => match &columns[column] {
                ColumnDiff::Missing(c) => line(Lucide::Plus, added, c.name.clone(), type_of(c), true),
                ColumnDiff::Extra(c) => line(Lucide::Minus, removed, c.name.clone(), type_of(c), true),
                ColumnDiff::Changed { source, target } => line(
                    Lucide::Pencil,
                    changed,
                    source.name.clone(),
                    format!("{} → {}", describe(target), describe(source)),
                    true,
                ),
            },
        };
        range
            .filter_map(|ix| {
                let (table, column) = rows.get(ix).copied()?;
                let row = row(&diffs[table], column).debug_selector(move || format!("diff-row-{ix}"));
                Some(row.into_any_element())
            })
            .collect()
    }
}

#[cfg(test)]
thread_local! {
    static BUILT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

// Every table with its columns, or the first whose columns failed and why: an empty list would read as all dropped.
fn complete(tables: TableColumns) -> Result<Tables, (String, String)> {
    tables
        .into_iter()
        .map(|(name, columns)| columns.map(|columns| (name.clone(), columns)).map_err(|e| (name, e)))
        .collect()
}

fn describe(column: &ColumnInfo) -> String {
    let mut text = column.data_type.to_lowercase();
    if !column.is_nullable {
        text.push_str(" not null");
    }
    if column.is_primary {
        text.push_str(" pk");
    }
    if column.is_identity {
        text.push_str(" identity");
    }
    // Catalogs that give a generated column's expression give it as the default.
    match (column.default_val.trim(), column.is_computed) {
        ("", true) => text.push_str(" generated"),
        (expression, true) => text.push_str(&format!(" generated ({expression})")),
        ("", false) => {}
        (default, false) => text.push_str(&format!(" default {default}")),
    }
    text
}

impl Render for SchemaDiffView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let copy = self.script();
        let open = copy.is_some();
        let results = self.results(cx);
        let body = match self.listed() {
            true => v_flex().flex_auto().min_h_0().child(results).into_any_element(),
            false => modal::scroll_body(v_flex().child(results)).into_any_element(),
        };
        modal::scroll_content().child(self.pickers(cx)).child(body).child(
            modal::footer(cx)
                .child(
                    Button::new("diff-copy-script")
                        .large_with_icon(Icon::new(IconName::Copy), t(cx, "schemaDiff.copyScript"))
                        .disabled(copy.is_none())
                        .on_click(move |_, _, cx| {
                            if let Some(script) = &copy {
                                cx.write_to_clipboard(ClipboardItem::new_string(script.to_string()));
                                toast::success(t(cx, "toast.copiedClipboard"), cx);
                            }
                        }),
                )
                .child(
                    Button::new("diff-open-script")
                        .large()
                        .primary()
                        .debug_selector(|| "diff-open-script".into())
                        .label(t(cx, "schemaDiff.openScript"))
                        .disabled(!open)
                        .on_click(cx.listener(|view, _, window, cx| view.open_script(window, cx))),
                ),
        )
    }
}

// `on_script` gets the target connection and the script, to open it in a tab without running it.
pub fn open(
    source: ConnectionConfig,
    schema: String,
    window: &mut Window,
    cx: &mut App,
    on_script: impl Fn(ConnectionConfig, String, &mut Window, &mut App) + 'static,
) {
    let title = t(cx, "schemaDiff.title");
    let view = cx.new(|cx| SchemaDiffView::new(source, schema, Rc::new(on_script), cx));
    #[cfg(feature = "snapshot")]
    cx.set_global(Opened(view.downgrade()));
    window.open_dialog(cx, move |dialog, window, cx| {
        let height = window.viewport_size().height * 0.75;
        let entry = view.clone();
        Modal::new("schema-diff", title.clone())
            .size(modal::Size::Xl)
            .height(height)
            .build(dialog, view.clone(), window, cx)
            .on_ok(move |_, window, cx| {
                entry.update(cx, |view, cx| view.enter(window, cx));
                false
            })
    });
}

// Last opened dialog, for the demo video.
#[cfg(feature = "snapshot")]
pub(crate) struct Opened(pub WeakEntity<SchemaDiffView>);

#[cfg(feature = "snapshot")]
impl Global for Opened {}

#[cfg(feature = "snapshot")]
impl SchemaDiffView {
    pub(crate) fn ready(&self) -> bool {
        matches!(self.state, Compare::Ready { .. })
    }

    pub(crate) fn target_schema(&self) -> Option<&str> {
        self.target_schema.as_deref()
    }
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;

    use gpui_kit::{AppContext as _, Entity, TestAppContext, VisualTestContext};

    use barsql_core::ColumnInfo;
    use barsql_sql::schema_diff::TableDiff;

    use super::{BUILT, Compare, SchemaDiffView, describe, list_rows};
    use crate::schema;
    use crate::test_support::{Env, in_root, settle};

    // SQLite has the one schema, so `main` is compared with itself. Its tables are in before a compare, whose wait
    // for them runs on a timer the test clock doesn't advance.
    fn open<'a>(env: &Env, cx: &'a mut TestAppContext) -> (Entity<SchemaDiffView>, &'a mut VisualTestContext) {
        let cx = cx.add_empty_window();
        let (source, id) = (env.connection.clone(), env.connection.id.clone());
        let view =
            cx.update(|_, cx| cx.new(|cx| SchemaDiffView::new(source, "main".into(), Rc::new(|_, _, _, _| {}), cx)));
        view.update(cx, |view, cx| view.set_target_schema("main".into(), cx));
        settle(cx, |cx| cx.update(|_, cx| schema::get(cx, &id).is_some_and(|e| e.tables("main").is_some())));
        (view, cx)
    }

    // Until every table of `main` has finished loading its columns, whichever way it went.
    fn columns_settled(env: &Env, cx: &mut VisualTestContext) {
        let id = env.connection.id.clone();
        let tables: Vec<String> = cx.update(|_, cx| {
            schema::get(cx, &id).unwrap().tables("main").unwrap().iter().map(|t| t.name.clone()).collect()
        });
        cx.update(|_, cx| tables.iter().for_each(|table| drop(schema::columns(&id, "main", table, cx))));
        settle(cx, |cx| {
            cx.update(|_, cx| tables.iter().all(|t| !schema::get(cx, &id).unwrap().columns_loading("main", t)))
        });
        cx.run_until_parked();
    }

    // Past 20 entries GPUI Kit caps a menu at half the window and squeezes its rows; the target picker keeps them.
    #[gpui_kit::test]
    fn a_long_target_picker_keeps_its_row_height(cx: &mut TestAppContext) {
        use barsql_core::{ConnectionConfig, DriverType};
        use gpui_kit::test::TestQueryExt as _;
        use gpui_kit::{Modifiers, Role, px};

        let env = Env::new(cx);
        for n in 0..25 {
            let file_path = format!("/tmp/barsql-diff-{n}.db");
            let config = ConnectionConfig {
                name: format!("Conn {n:02}"),
                driver: DriverType::Sqlite,
                file_path,
                ..Default::default()
            };
            env.runtime.block_on(env.bar.save_connection(config)).unwrap();
        }
        let source = env.connection.clone();
        let (_view, cx) = in_root(cx, |_, cx| SchemaDiffView::new(source, "main".into(), Rc::new(|_, _, _, _| {}), cx));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let picker = cx.debug_bounds("diff-target-connection").expect("the picker is drawn").center();
        cx.simulate_click(picker, Modifiers::none());
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let (tall, items) = cx.update(|window, _| (window.rem_size() * 1.625, window.find_all_by_role(Role::MenuItem)));
        assert_eq!(items.len(), 26, "the source and the 25 saved connections");
        let heights: Vec<_> = items.iter().map(|item| item.bounds().size.height).collect();
        assert!(heights.iter().all(|height| *height >= tall - px(1.)), "rows of {tall:?}: {heights:?}");
    }

    #[gpui_kit::test]
    fn a_comparison_for_an_old_target_is_dropped(cx: &mut TestAppContext) {
        let env = Env::new(cx);
        let (view, cx) = open(&env, cx);
        view.update(cx, |view, cx| {
            view.compare(cx);
            view.set_target_schema("other".into(), cx);
        });
        columns_settled(&env, cx);
        let (idle, script) = view.read_with(cx, |view, _| (matches!(view.state, Compare::Idle), view.script()));
        assert!(idle && script.is_none(), "the result for `main` isn't offered against `other`");
    }

    // A table whose columns fail isn't compared as one without columns, which would script dropping them all. SQLite
    // fails only a view's columns, and views aren't compared, so this takes the loaded lists as they come.
    #[test]
    fn a_failed_column_load_fails_the_comparison() {
        let column = barsql_core::ColumnInfo { name: "a".into(), ..Default::default() };
        let loaded = vec![("fine".to_string(), Ok(vec![column])), ("broken".to_string(), Err("no such table".into()))];
        assert_eq!(super::complete(loaded).unwrap_err(), ("broken".to_string(), "no such table".to_string()));
    }

    // A broken view would fail the comparison if it were compared as a table. One table of two is loaded, which
    // each side says.
    #[gpui_kit::test]
    fn views_are_left_out_and_a_side_with_more_tables_says_so(cx: &mut TestAppContext) {
        let env = Env::new(cx);
        let id = env.connection.id.clone();
        let seed = ["CREATE TABLE gone (a INTEGER)", "CREATE VIEW broken AS SELECT a FROM gone", "DROP TABLE gone"];
        for sql in seed.into_iter().chain(["CREATE TABLE more (a INTEGER)"]) {
            env.runtime.block_on(env.bar.execute_query(&id, sql)).unwrap();
        }
        let (view, cx) = open(&env, cx);
        view.update(cx, |view, cx| {
            view.max_tables = 1;
            view.compare(cx);
        });
        settle(cx, |cx| view.read_with(cx, |view, _| !matches!(view.state, Compare::Loading)));
        let partial = view.read_with(cx, |view, _| match &view.state {
            Compare::Ready { partial, .. } => partial.iter().map(|note| note.to_string()).collect::<Vec<_>>(),
            Compare::Failed(error) => panic!("{error}"),
            _ => panic!("the comparison didn't finish"),
        });
        assert_eq!(partial.len(), 2, "{partial:?}");
        assert!(partial.iter().all(|note| note.contains("first 1 of the 2 tables")), "{partial:?}");
    }

    #[test]
    fn a_changed_column_shows_what_differs() {
        let column = |data_type: &str| ColumnInfo {
            name: "a".into(),
            data_type: data_type.into(),
            is_nullable: true,
            ..Default::default()
        };
        let pairs = [
            (ColumnInfo { default_val: "'x'".into(), ..column("text") }, column("text")),
            (ColumnInfo { is_identity: true, ..column("integer") }, column("integer")),
            (ColumnInfo { is_computed: true, default_val: "b * 2".into(), ..column("integer") }, column("integer")),
        ];
        for (source, target) in &pairs {
            assert_ne!(describe(source), describe(target));
        }
        assert_eq!(describe(&pairs[0].0), "text default 'x'");
        assert_eq!(describe(&pairs[1].0), "integer identity");
        assert_eq!(describe(&pairs[2].0), "integer generated (b * 2)");
    }

    // Two thousand differences build only the rows on screen.
    #[gpui_kit::test]
    fn the_differences_build_only_the_rows_on_screen(cx: &mut TestAppContext) {
        let env = Env::new(cx);
        let source = env.connection;
        let (view, cx) = in_root(cx, |_, cx| SchemaDiffView::new(source, "main".into(), Rc::new(|_, _, _, _| {}), cx));
        cx.run_until_parked();
        view.update(cx, |view, cx| {
            let diffs: Vec<TableDiff> = (0..2000).map(|ix| TableDiff::Extra { name: format!("t{ix}") }).collect();
            let rows = list_rows(&diffs);
            view.state = Compare::Ready { diffs, rows, script: "DROP".into(), partial: Vec::new() };
            cx.notify();
        });
        BUILT.set(0);
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let first = BUILT.get();
        assert!(first > 0 && first < 200, "{first}");
        assert!(cx.debug_bounds("diff-row-0").is_some() && cx.debug_bounds("diff-row-1999").is_none());
    }
}
