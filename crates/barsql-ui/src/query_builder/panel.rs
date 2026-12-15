use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::Duration;

use barsql_sql::design::{Aggregate, ColumnRef, Condition, Design, Item, Op, Operand, Sort, shift};
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::base::{HandleEdge, resize_handle};
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu, PopupMenu, PopupMenuItem};
use gpui_kit::component::scroll::ScrollbarAxis;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme, Icon, IconName, InteractiveElementExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::{QueryBuilder, on_edit};
use crate::form::{self, ToolButton as _};
use crate::i18n::t;
use crate::scrollbars::HoverScrollbar as _;
use crate::state::{set_setting, setting};
use crate::tokens::{ICON_XS, RADIUS, STRIP_PAD, TEXT_XS};
use crate::{dialogs, list_nav};

// The panel's width in rems (default, least, most), the same in every builder.
const WIDTHS: (f32, f32, f32) = (27.692, 18.462, 46.154);
const WIDTH_KEY: &str = "barsql-builder-panel-w";
pub(super) const WIDTH_SAVE: Duration = Duration::from_millis(500);
// A drag leaves the canvas at least this many rems.
const CANVAS_LEAST: f32 = 15.385;
const CAPTION_H: f32 = 2.154;
// The panel's padding; a row keeps RING of it inside its drop ring.
const INSET: f32 = 0.923;
const RING: f32 = 0.462;
const ROW_GAP: f32 = 0.154;
// Add and remove buttons centre this far from the right, under the toolbar's help button.
const BUTTON_MID: f32 = STRIP_PAD.0 + form::FIELD_REM / 2.;

struct PanelWidth(f32);

impl Global for PanelWidth {}

fn width(cx: &App) -> f32 {
    let stored = || setting(cx, WIDTH_KEY).and_then(|value| value.parse().ok());
    cx.try_global::<PanelWidth>().map(|width| width.0).or_else(stored).unwrap_or(WIDTHS.0).clamp(WIDTHS.1, WIDTHS.2)
}

#[derive(Clone)]
pub(super) struct PanelDrag;

impl Render for PanelDrag {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        Empty
    }
}

// The panel's left edge follows the pointer across `bounds`, the canvas's and the panel's.
pub(super) fn drag_width(bounds: Bounds<Pixels>, x: Pixels, rem: Pixels, cx: &mut App) {
    let most = (bounds.size.width / rem - CANVAS_LEAST).clamp(WIDTHS.1, WIDTHS.2);
    cx.set_global(PanelWidth(((bounds.right() - x) / rem).clamp(WIDTHS.1, most)));
}

pub(super) fn keep_width(cx: &mut App) {
    set_setting(cx, WIDTH_KEY, &format!("{:.3}", width(cx)));
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Clause {
    Where,
    Having,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Field {
    Alias(usize),
    Value(Clause, usize),
    Raw(Clause, usize),
    Limit,
    Offset,
}

#[derive(Default)]
pub(super) struct Panel {
    inputs: HashMap<Field, (Entity<InputState>, Subscription)>,
    used: HashSet<Field>,
    // A row just added, whose field takes the keys once it's drawn.
    focus_next: Option<Field>,
    scroll: ScrollHandle,
}

// A picked item, a filter or a sort, dragged to another place in its list.
#[derive(Clone)]
struct ItemDrag(usize, SharedString);

impl Render for ItemDrag {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        super::chip(self.1.clone(), Lucide::Columns3, cx)
    }
}

#[derive(Clone)]
struct ConditionDrag(Clause, usize, SharedString);

impl Render for ConditionDrag {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        super::chip(self.2.clone(), Lucide::Funnel, cx)
    }
}

#[derive(Clone)]
struct SortDrag(usize, SharedString);

impl Render for SortDrag {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        super::chip(self.1.clone(), Lucide::ArrowDownAZ, cx)
    }
}

fn grip<T: Clone + Render>(id: impl Into<ElementId>, drag: T, cx: &App) -> Stateful<Div> {
    div()
        .id(id)
        .flex_none()
        .cursor_grab()
        .child(Icon::new(IconName::EllipsisVertical).size(ICON_XS).text_color(cx.theme().muted_foreground))
        .on_drag(drag, |drag, _, _, cx| cx.new(|_| drag.clone()))
}

fn remove_at<T>(list: &mut Vec<T>, ix: usize) {
    if ix < list.len() {
        list.remove(ix);
    }
}

fn list(design: &mut Design, clause: Clause) -> &mut Vec<Condition> {
    match clause {
        Clause::Where => &mut design.filters,
        Clause::Having => &mut design.having,
    }
}

fn conditions(design: &Design, clause: Clause) -> &Vec<Condition> {
    match clause {
        Clause::Where => &design.filters,
        Clause::Having => &design.having,
    }
}

// The columns a menu offers: each table by its name in the query, and its columns once they've loaded.
type Choices = Rc<Vec<(String, Option<Vec<String>>)>>;
type Pick = Rc<dyn Fn(Operand, &mut App)>;

// Read when the menu opens, not on every frame.
fn choices_of(this: &WeakEntity<QueryBuilder>, cx: &App) -> Choices {
    this.upgrade().map(|this| this.read(cx).choices(cx)).unwrap_or_default()
}

fn aggregates_of(this: &WeakEntity<QueryBuilder>, cx: &App) -> Vec<(SharedString, Operand)> {
    this.upgrade().map(|this| this.read(cx).aggregate_choices()).unwrap_or_default()
}

fn operands_menu(menu: PopupMenu, operands: &[(SharedString, Operand)], pick: &Pick) -> PopupMenu {
    operands.iter().fold(menu, |menu, (label, operand)| {
        let (pick, operand) = (pick.clone(), operand.clone());
        menu.item(PopupMenuItem::new(label.clone()).on_click(move |_, _, cx| pick(operand.clone(), cx)))
    })
}

// A caption with its add button, a hint while there are no rows, then the rows.
fn section(title: SharedString, add: AnyElement, empty: SharedString, rows: Vec<AnyElement>, cx: &App) -> Div {
    v_flex()
        .child(caption(title, Some(add), cx))
        .when(rows.is_empty(), |el| el.child(hint(empty, cx)))
        .child(v_flex().px(rems(INSET - RING)).gap(rems(ROW_GAP)).children(rows))
}

// A row that reorders by its grip.
fn list_row() -> Div {
    h_flex().h(rems(form::FIELD_REM)).px(rems(RING)).gap(rems(0.385)).rounded(RADIUS)
}

fn caption(text: SharedString, add: Option<AnyElement>, cx: &App) -> Div {
    h_flex()
        .flex_none()
        .h(rems(CAPTION_H))
        .gap(rems(0.615))
        .justify_between()
        .px(rems(INSET))
        .child(form::caption(text, cx))
        .children(add)
}

fn hint(text: SharedString, cx: &App) -> Div {
    div().px(rems(INSET)).pb(rems(0.308)).text_size(TEXT_XS).text_color(cx.theme().muted_foreground).child(text)
}

fn remove_button(id: String, cx: &App) -> Button {
    Button::new(SharedString::from(id.clone()))
        .debug_selector(move || id)
        .ghost()
        .tool_icon(Icon::new(Lucide::X), ICON_XS)
        .tooltip(t(cx, "queryBuilder.remove"))
}

// A row's or caption's last button, centred at BUTTON_MID.
fn end_button(button: Button) -> Button {
    button.w(rems(2. * (BUTTON_MID - INSET))).px_0()
}

fn add_button(id: &'static str, cx: &App) -> Button {
    end_button(
        Button::new(id)
            .debug_selector(move || id.into())
            .ghost()
            .tool_icon(Icon::new(IconName::Plus), ICON_XS)
            .tooltip(t(cx, "queryBuilder.add")),
    )
}

// form::select_small's frame, with a label cut short to fit its row.
fn row_select(id: impl Into<ElementId>, label: SharedString, cx: &App) -> Button {
    let theme = cx.theme();
    Button::new(id).outline().h(rems(form::TOOL_REM)).pl(rems(0.615)).pr(rems(0.462)).bg(theme.background).child(
        h_flex()
            .w_full()
            .gap(rems(0.462))
            .text_size(TEXT_XS)
            .child(div().flex_1().min_w_0().truncate().child(label))
            .child(Icon::new(IconName::ChevronDown).size(ICON_XS).text_color(theme.muted_foreground)),
    )
}

fn columns_menu(
    mut menu: PopupMenu,
    choices: &Choices,
    pick: &Pick,
    window: &mut Window,
    cx: &mut Context<PopupMenu>,
) -> PopupMenu {
    let item = |table: usize, column: &str, pick: &Pick| {
        let (pick, column_name) = (pick.clone(), column.to_string());
        PopupMenuItem::new(column.to_string())
            .on_click(move |_, _, cx| pick(Operand::Column(ColumnRef::new(table, column_name.clone())), cx))
    };
    if let [(_, columns)] = choices.as_slice() {
        return match columns {
            Some(columns) => columns.iter().fold(menu, |menu, column| menu.item(item(0, column, pick))),
            None => menu.item(PopupMenuItem::new(t(cx, "queryBuilder.loading")).disabled(true)),
        };
    }
    for (table, (key, columns)) in choices.iter().enumerate() {
        let (columns, pick) = (columns.clone(), pick.clone());
        menu = menu.submenu(key.clone(), window, cx, move |menu, _, cx| match &columns {
            Some(columns) => {
                columns.iter().fold(menu, |menu, column| menu.item(item(table, column, &pick))).scrollable(true)
            }
            None => menu.item(PopupMenuItem::new(t(cx, "queryBuilder.loading")).disabled(true)),
        });
    }
    menu
}

// What a one-line field holds of `text`: it drops line breaks and tabs.
fn one_line(text: &str) -> std::borrow::Cow<'_, str> {
    match text.contains(['\n', '\r', '\t']) {
        true => text.replace(['\n', '\r', '\t'], "").into(),
        false => text.into(),
    }
}

// `typed` into the field showing `old`, with the line breaks and tabs of the part it didn't change.
pub(super) fn keep_breaks(old: &str, typed: &str) -> String {
    let shown: Vec<char> = one_line(old).chars().collect();
    let typed: Vec<char> = typed.chars().collect();
    let prefix = shown.iter().zip(&typed).take_while(|(a, b)| a == b).count();
    let rest = shown.len().min(typed.len()) - prefix;
    let suffix = shown.iter().rev().zip(typed.iter().rev()).take(rest).take_while(|(a, b)| a == b).count();
    let hidden = |c: &char| matches!(c, '\n' | '\r' | '\t');
    // Byte offsets in `old` after `count` shown characters, breaks included.
    let after = |count: usize| {
        let mut seen = 0;
        for (at, c) in old.char_indices() {
            if !hidden(&c) {
                if seen == count {
                    return at;
                }
                seen += 1;
            }
        }
        old.len()
    };
    let head = &old[..after(prefix)];
    // The tail keeps the breaks between the changed span and it.
    let tail = match (suffix, shown.len() - suffix) {
        (0, _) => "",
        (_, 0) => &old[head.len()..],
        (_, first) => {
            let last = after(first - 1);
            let changed_end = last + old[last..].chars().next().map_or(0, char::len_utf8);
            &old[changed_end.max(head.len())..]
        }
    };
    let middle: String = typed[prefix..typed.len() - suffix].iter().collect();
    format!("{head}{middle}{tail}")
}

impl QueryBuilder {
    // A field passes on an Undo or Redo it has nothing for, which isn't the canvas's to take.
    pub(super) fn pass_history(&self, window: &Window, cx: &mut Context<Self>) {
        if !self.panel.inputs.values().any(|(input, _)| input.focus_handle(cx).is_focused(window)) {
            cx.propagate();
        }
    }

    fn choices(&self, cx: &App) -> Choices {
        let tables = self.design.tables.iter().enumerate();
        let choices = tables.map(|(ix, table)| {
            let columns = self.columns(ix, cx).map(|columns| columns.iter().map(|c| c.name.clone()).collect());
            (table.key().to_string(), columns)
        });
        Rc::new(choices.collect())
    }

    fn picker(&self, cx: &Context<Self>, then: impl Fn(&mut Design, Operand) + 'static) -> Pick {
        let this = cx.entity().downgrade();
        let then = Rc::new(then);
        Rc::new(move |operand, cx| {
            let then = then.clone();
            let _ = this.update(cx, |this, cx| this.edit(cx, |design| then(design, operand)));
        })
    }

    // Made on first use, showing the design's text unless it's being typed in.
    fn input(
        &mut self,
        field: Field,
        value: &str,
        placeholder: SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        self.panel.used.insert(field);
        let state = match self.panel.inputs.get(&field) {
            Some((state, _)) => state.clone(),
            None => {
                let state =
                    cx.new(|cx| InputState::new(window, cx).placeholder(placeholder).default_value(value.to_string()));
                let typed = cx.subscribe(&state, move |this, state, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        let text = state.read(cx).value().to_string();
                        this.typed(field, text, cx);
                    }
                });
                self.panel.inputs.insert(field, (state.clone(), typed));
                state
            }
        };
        let focused = state.read(cx).focus_handle(cx).is_focused(window);
        if !focused && *state.read(cx).value() != *one_line(value) {
            state.update(cx, |state, cx| state.set_value(value.to_string(), window, cx));
        }
        if self.panel.focus_next == Some(field) {
            self.panel.focus_next = None;
            state.update(cx, |state, cx| state.focus(window, cx));
        }
        state
    }

    #[cfg(test)]
    pub(super) fn field(&self, field: Field) -> Option<Entity<InputState>> {
        self.panel.inputs.get(&field).map(|(state, _)| state.clone())
    }

    pub(super) fn typed(&mut self, field: Field, text: String, cx: &mut Context<Self>) {
        let filled = |text: String| Some(text).filter(|text| !text.trim().is_empty());
        self.edit(cx, |design| match field {
            Field::Alias(ix) => design.set_alias(ix, text),
            Field::Value(clause, ix) => {
                if let Some(Condition::Compare { value, .. }) = list(design, clause).get_mut(ix) {
                    *value = keep_breaks(value, &text);
                }
            }
            Field::Raw(clause, ix) => {
                if let Some(Condition::Raw(raw)) = list(design, clause).get_mut(ix) {
                    *raw = keep_breaks(raw, &text);
                }
            }
            Field::Limit => design.limit = filled(keep_breaks(design.limit.as_deref().unwrap_or(""), &text)),
            Field::Offset => design.offset = filled(keep_breaks(design.offset.as_deref().unwrap_or(""), &text)),
        });
    }

    fn groups(&self) -> bool {
        let design = &self.design;
        design.aggregated() || !design.group_by.is_empty() || !design.having.is_empty()
    }

    pub(super) fn panel(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        self.panel.used.clear();
        let theme = cx.theme().clone();
        let items = self.items_section(window, cx);
        let filters = self.conditions_section(Clause::Where, window, cx);
        let grouping = self.groups().then(|| {
            let keys = self.group_section(cx);
            let having = self.conditions_section(Clause::Having, window, cx);
            v_flex().child(keys).child(having)
        });
        let sort = self.sort_section(cx);
        let rows = self.rows_section(window, cx);
        let Panel { inputs, used, .. } = &mut self.panel;
        inputs.retain(|field, _| used.contains(field));
        div()
            .debug_selector(|| "qb-panel".into())
            .relative()
            .flex_none()
            .w(rems(width(cx)))
            .h_full()
            .bg(theme.sidebar)
            .child(
                v_flex()
                    .id("qb-panel-scroll")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.panel.scroll)
                    .pb(rems(0.923))
                    .child(items)
                    .child(filters)
                    .children(grouping)
                    .child(sort)
                    .child(rows),
            )
            .child(
                resize_handle::<PanelDrag, PanelDrag>("qb-panel-resize", Axis::Horizontal)
                    .inside(HandleEdge::Leading)
                    .on_drag(PanelDrag, |drag, _, _, cx| {
                        cx.stop_propagation();
                        cx.new(|_| drag.clone())
                    })
                    .on_double_click(cx.listener(|_, _, _, cx| {
                        cx.set_global(PanelWidth(WIDTHS.0));
                        keep_width(cx);
                        cx.notify();
                    })),
            )
            .hover_scrollbar(&self.panel.scroll, ScrollbarAxis::Vertical)
    }

    fn table_prefix(&self, table: usize) -> Option<String> {
        let several = self.design.tables.len() > 1;
        several.then(|| self.design.tables.get(table).map(|table| table.key().to_string())).flatten()
    }

    // As the panel names a column: unquoted, after its table's name when there are several tables.
    pub(super) fn shown(&self, operand: &Operand) -> String {
        operand.format_with(|column| match self.table_prefix(column.table) {
            Some(table) => format!("{table}.{}", column.column),
            None => column.column.clone(),
        })
    }

    // What an item picks, its table's name dimmed and cut short first, and its SQL on hover.
    fn item_name(&self, ix: usize, item: &Item, sql: SharedString, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let (table, name) = match item {
            Item::Value { value: Operand::Column(column) | Operand::Aggregate { of: Some(column), .. }, .. } => {
                (self.table_prefix(column.table), column.column.clone())
            }
            Item::Value { value: Operand::Aggregate { of: None, .. }, .. } => (None, "*".to_string()),
            Item::Value { value: Operand::Expr(text) | Operand::Alias(text), .. } => (None, text.clone()),
            Item::All(table) => (table.and_then(|table| self.table_prefix(table)), "*".to_string()),
        };
        h_flex()
            .id(("qb-item-name", ix))
            .flex_1()
            .min_w_0()
            .font_family(theme.mono_font_family.clone())
            .text_size(TEXT_XS)
            .children(table.map(|table| {
                div()
                    .flex_none()
                    .max_w(rems(6.154))
                    .truncate()
                    .text_color(theme.muted_foreground)
                    .child(format!("{table}."))
            }))
            .child(div().flex_1().min_w_0().truncate().child(name))
            .tooltip(move |window, cx| Tooltip::new(sql.clone()).build(window, cx))
            .into_any_element()
    }

    fn items_section(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme().clone();
        let this = cx.entity().downgrade();
        let add = add_button("qb-add-item", cx).dropdown_menu(move |menu, _, cx| {
            let expression = this.clone();
            let count = on_edit(&this, |design| {
                let value = Operand::Aggregate { func: Aggregate::Count, of: None };
                design.add_item(Item::Value { value, alias: None })
            });
            menu.item(PopupMenuItem::new("COUNT(*)").on_click(count))
                .item(
                    PopupMenuItem::new(t(cx, "queryBuilder.everyColumn"))
                        .on_click(on_edit(&this, |design| design.add_item(Item::All(None)))),
                )
                .item(PopupMenuItem::new(t(cx, "queryBuilder.addExpression")).on_click(move |_, window, cx| {
                    let _ = expression.update(cx, |this, cx| this.ask_expression(window, cx));
                }))
        });
        let count = self.design.items.len();
        let rows: Vec<AnyElement> = (0..count).map(|ix| self.item_row(ix, window, cx)).collect();
        let distinct = self.design.distinct;
        let (title, empty) = (t(cx, "common.columns"), t(cx, "queryBuilder.columnsEmpty"));
        section(title, add.into_any_element(), empty, rows, cx)
            .child(
                div().px(rems(INSET - RING)).child(
                    form::pick_row(
                        "qb-distinct".into(),
                        distinct.then_some(theme.primary),
                        true,
                        t(cx, "queryBuilder.distinct"),
                        "",
                        cx,
                    )
                    .debug_selector(|| "qb-distinct".into())
                    .text_size(TEXT_XS)
                    .on_click(cx.listener(|this, _, _, cx| this.edit(cx, |design| design.distinct = !design.distinct))),
                ),
            )
            .text_color(theme.foreground)
    }

    fn ask_expression(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let prompt = dialogs::Prompt {
            title: t(cx, "queryBuilder.expressionTitle"),
            description: None,
            label: t(cx, "queryBuilder.expressionLabel"),
            placeholder: t(cx, "queryBuilder.expressionPlaceholder"),
            initial: String::new(),
            confirm: t(cx, "queryBuilder.add"),
        };
        let this = cx.entity().downgrade();
        dialogs::prompt(prompt, window, cx, move |text, _, cx| {
            let text = text.trim().to_string();
            if !text.is_empty() {
                let _ = this.update(cx, |this, cx| {
                    this.edit(cx, |design| design.add_item(Item::Value { value: Operand::Expr(text), alias: None }))
                });
            }
        });
    }

    fn item_row(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let item = self.design.items[ix].clone();
        let label: SharedString = self.design.item_label(&item, &self.connection.driver).into();
        let name = self.item_name(ix, &item, label.clone(), cx);
        let grip = grip(("qb-grip", ix), ItemDrag(ix, label), cx);
        let aggregate = match &item {
            Item::Value { value: Operand::Column(_), .. } | Item::Value { value: Operand::Aggregate { .. }, .. } => {
                Some(self.aggregate_select(ix, &item, cx))
            }
            _ => None,
        };
        let alias = match &item {
            Item::Value { alias, .. } => {
                let state = self.input(
                    Field::Alias(ix),
                    alias.as_deref().unwrap_or_default(),
                    t(cx, "queryBuilder.aliasPlaceholder"),
                    window,
                    cx,
                );
                Some(
                    div()
                        .debug_selector(move || format!("qb-alias-{ix}"))
                        .flex_none()
                        .w(rems(5.385))
                        .child(form::tool_input(&state, window, cx)),
                )
            }
            Item::All(_) => None,
        };
        list_row()
            .id(("qb-item", ix))
            .debug_selector(move || format!("qb-item-{ix}"))
            .drag_over::<ItemDrag>(|style, _, _, cx| list_nav::drop_ring(style, cx))
            .on_drop(cx.listener(move |this, drag: &ItemDrag, _, cx| {
                let from = drag.0;
                this.edit(cx, |design| design.move_item(from, ix));
            }))
            .child(grip)
            .child(name)
            .children(aggregate)
            .children(alias)
            .child(end_button(remove_button(format!("qb-item-remove-{ix}"), cx)).on_click(
                cx.listener(move |this, _, window, cx| this.remove(window, cx, |design| design.remove_item(ix))),
            ))
            .into_any_element()
    }

    fn aggregate_select(&self, ix: usize, item: &Item, cx: &mut Context<Self>) -> AnyElement {
        let current = match item {
            Item::Value { value: Operand::Aggregate { func, .. }, .. } => Some(*func),
            _ => None,
        };
        let star = matches!(item, Item::Value { value: Operand::Aggregate { of: None, .. }, .. });
        let label: SharedString = current.map_or_else(|| "Σ".into(), |func| func.name().into());
        let this = cx.entity().downgrade();
        row_select(("qb-aggregate", ix), label, cx)
            .debug_selector(move || format!("qb-aggregate-{ix}"))
            .w(rems(6.154))
            .tooltip(t(cx, "queryBuilder.aggregate"))
            .dropdown_menu(move |mut menu, _, cx| {
                let set = |func: Option<Aggregate>| on_edit(&this, move |design| design.set_aggregate(ix, func));
                menu = menu.item(
                    PopupMenuItem::new(t(cx, "queryBuilder.noAggregate"))
                        .checked(current.is_none())
                        .disabled(star)
                        .on_click(set(None)),
                );
                for func in Aggregate::ALL {
                    let item = PopupMenuItem::new(func.name()).checked(current == Some(func));
                    menu = menu.item(item.disabled(star && func != Aggregate::Count).on_click(set(Some(func))));
                }
                menu
            })
            .into_any_element()
    }

    fn conditions_section(&mut self, clause: Clause, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let (key, empty, id) = match clause {
            Clause::Where => ("queryBuilder.filters", "queryBuilder.filtersEmpty", "qb-add-filter"),
            Clause::Having => ("queryBuilder.having", "queryBuilder.havingEmpty", "qb-add-having"),
        };
        let count = conditions(&self.design, clause).len();
        let add = self.add_condition(clause, id, cx);
        let rows: Vec<AnyElement> = (0..count).map(|ix| self.condition_row(clause, ix, window, cx)).collect();
        section(t(cx, key), add, t(cx, empty), rows, cx)
    }

    // A column, or for HAVING an aggregate, to compare; or a condition in SQL.
    fn add_condition(&self, clause: Clause, id: &'static str, cx: &mut Context<Self>) -> AnyElement {
        let this = cx.entity().downgrade();
        let pick = self.picker(cx, move |design, left| {
            list(design, clause).push(Condition::Compare { left, op: Op::Eq, value: String::new() })
        });
        let focus = this.clone();
        let pick: Pick = Rc::new(move |operand: Operand, cx: &mut App| {
            pick(operand, cx);
            let _ = focus.update(cx, |this, _| {
                let ix = conditions(&this.design, clause).len().saturating_sub(1);
                this.panel.focus_next = Some(Field::Value(clause, ix));
            });
        });
        add_button(id, cx)
            .dropdown_menu(move |menu, window, cx| {
                let menu = match clause {
                    Clause::Having => operands_menu(menu, &aggregates_of(&this, cx), &pick),
                    Clause::Where => columns_menu(menu, &choices_of(&this, cx), &pick, window, cx),
                };
                let this = this.clone();
                menu.separator().item(PopupMenuItem::new(t(cx, "queryBuilder.rawCondition")).on_click(
                    move |_, _, cx| {
                        let _ = this.update(cx, |this, cx| {
                            let ix = conditions(&this.design, clause).len();
                            this.edit(cx, |design| list(design, clause).push(Condition::Raw(String::new())));
                            this.panel.focus_next = Some(Field::Raw(clause, ix));
                            cx.notify();
                        });
                    },
                ))
            })
            .into_any_element()
    }

    // COUNT(*) and the picked aggregates, as HAVING compares them.
    fn aggregate_choices(&self) -> Vec<(SharedString, Operand)> {
        let mut out: Vec<(SharedString, Operand)> =
            vec![("COUNT(*)".into(), Operand::Aggregate { func: Aggregate::Count, of: None })];
        for item in &self.design.items {
            if let Item::Value { value, .. } = item
                && value.is_aggregate()
                && !out.iter().any(|(_, known)| known == value)
            {
                out.push((self.shown(value).into(), value.clone()));
            }
        }
        out
    }

    fn condition_row(&mut self, clause: Clause, ix: usize, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let condition = conditions(&self.design, clause)[ix].clone();
        let tag = match clause {
            Clause::Where => "where",
            Clause::Having => "having",
        };
        let remove = end_button(remove_button(format!("qb-{tag}-remove-{ix}"), cx)).on_click(cx.listener(
            move |this, _, window, cx| this.remove(window, cx, |design| remove_at(list(design, clause), ix)),
        ));
        let label: SharedString = match &condition {
            Condition::Raw(text) => text.clone().into(),
            Condition::Compare { left, op, value } => format!("{} {} {value}", self.shown(left), op.sql()).into(),
        };
        let grip = grip(SharedString::from(format!("qb-{tag}-grip-{ix}")), ConditionDrag(clause, ix, label), cx)
            .debug_selector(move || format!("qb-{tag}-grip-{ix}"));
        // WHERE and HAVING keep their own conditions.
        let row = list_row()
            .debug_selector(move || format!("qb-{tag}-{ix}"))
            .drag_over::<ConditionDrag>(move |style, drag, _, cx| match drag.0 == clause {
                true => list_nav::drop_ring(style, cx),
                false => style,
            })
            .on_drop(cx.listener(move |this, drag: &ConditionDrag, _, cx| {
                let (to, from) = (drag.0, drag.1);
                if to == clause {
                    this.edit(cx, |design| {
                        shift(list(design, clause), from, ix);
                    });
                }
            }))
            .child(grip);
        let row = match &condition {
            Condition::Raw(text) => {
                let state = self.input(Field::Raw(clause, ix), text, t(cx, "queryBuilder.rawPlaceholder"), window, cx);
                row.child(div().flex_1().min_w_0().child(form::tool_input(&state, window, cx)))
            }
            Condition::Compare { left, op, value } => {
                let left_select = self.operand_select(clause, ix, left, cx);
                let op_select = self.op_select(clause, ix, *op, cx);
                let value_field = op.takes_value().then(|| {
                    let state =
                        self.input(Field::Value(clause, ix), value, t(cx, "queryBuilder.valuePlaceholder"), window, cx);
                    div().flex_1().min_w_0().child(form::tool_input(&state, window, cx))
                });
                row.child(div().flex_1().min_w_0().child(left_select)).child(op_select).children(value_field)
            }
        };
        row.child(remove).into_any_element()
    }

    fn operand_select(&self, clause: Clause, ix: usize, left: &Operand, cx: &mut Context<Self>) -> AnyElement {
        let label: SharedString = self.shown(left).into();
        let this = cx.entity().downgrade();
        let pick = self.picker(cx, move |design, operand| {
            if let Some(Condition::Compare { left, .. }) = list(design, clause).get_mut(ix) {
                *left = operand;
            }
        });
        row_select(SharedString::from(format!("qb-left-{clause:?}-{ix}")), label, cx)
            .w_full()
            .font_family(cx.theme().mono_font_family.clone())
            .dropdown_menu(move |menu, window, cx| match clause {
                Clause::Having => operands_menu(menu, &aggregates_of(&this, cx), &pick),
                Clause::Where => columns_menu(menu, &choices_of(&this, cx), &pick, window, cx),
            })
            .into_any_element()
    }

    fn op_select(&self, clause: Clause, ix: usize, op: Op, cx: &mut Context<Self>) -> AnyElement {
        let offered = Op::offered(self.dialect());
        let this = cx.entity().downgrade();
        row_select(SharedString::from(format!("qb-op-{clause:?}-{ix}")), op.sql().into(), cx)
            .flex_none()
            .w(rems(4.923))
            .dropdown_menu(move |mut menu, _, _| {
                for &choice in &offered {
                    let pick = on_edit(&this, move |design| {
                        if let Some(Condition::Compare { op, .. }) = list(design, clause).get_mut(ix) {
                            *op = choice;
                        }
                    });
                    menu = menu.item(PopupMenuItem::new(choice.sql()).checked(choice == op).on_click(pick));
                }
                menu.scrollable(true)
            })
            .into_any_element()
    }

    fn group_section(&mut self, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme().clone();
        let this = cx.entity().downgrade();
        let pick = self.picker(cx, |design, key| {
            if !design.group_by.contains(&key) {
                design.group_by.push(key);
            }
        });
        let add = add_button("qb-add-group", cx)
            .dropdown_menu(move |menu, window, cx| columns_menu(menu, &choices_of(&this, cx), &pick, window, cx))
            .into_any_element();
        let keys: Vec<AnyElement> = self
            .design
            .group_by
            .iter()
            .enumerate()
            .map(|(ix, key)| {
                h_flex()
                    .debug_selector(move || format!("qb-group-{ix}"))
                    .flex_none()
                    .h(rems(form::TOOL_REM))
                    .pl(rems(0.615))
                    .gap(rems(0.154))
                    .rounded(RADIUS)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.background)
                    .font_family(theme.mono_font_family.clone())
                    .text_size(TEXT_XS)
                    .child(self.shown(key))
                    .child(remove_button(format!("qb-group-remove-{ix}"), cx).on_click(cx.listener(
                        move |this, _, window, cx| {
                            this.remove(window, cx, |design| remove_at(&mut design.group_by, ix))
                        },
                    )))
                    .into_any_element()
            })
            .collect();
        // Keys sit where the other sections' controls do in their rows.
        let inset = (form::FIELD_REM - form::TOOL_REM) / 2.;
        let empty = keys.is_empty();
        v_flex()
            .child(caption(t(cx, "queryBuilder.groupBy"), Some(add), cx))
            .when(empty, |el| el.child(hint(t(cx, "queryBuilder.groupEmpty"), cx)))
            .when(!empty, |el| {
                el.child(
                    h_flex()
                        .flex_wrap()
                        .px(rems(INSET))
                        .py(rems(inset))
                        .gap_x(rems(0.308))
                        .gap_y(rems(2. * inset + ROW_GAP))
                        .children(keys),
                )
            })
    }

    // What's picked, by its name in the results, then any column.
    fn sort_section(&mut self, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme().clone();
        let this = cx.entity().downgrade();
        let named: Vec<(SharedString, Operand)> = self
            .design
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Value { alias: Some(alias), .. } => Some((alias.clone().into(), Operand::Alias(alias.clone()))),
                Item::Value { value, alias: None } if value.is_aggregate() => {
                    Some((self.shown(value).into(), value.clone()))
                }
                _ => None,
            })
            .collect();
        let add_sort = |design: &mut Design, by: Operand| {
            if !design.order_by.iter().any(|sort| sort.by == by) {
                design.order_by.push(Sort { by, desc: false, extra: String::new() });
            }
        };
        let pick = self.picker(cx, add_sort);
        let add = add_button("qb-add-sort", cx)
            .dropdown_menu(move |menu, window, cx| {
                let menu = operands_menu(menu, &named, &pick).separator();
                columns_menu(menu, &choices_of(&this, cx), &pick, window, cx)
            })
            .into_any_element();
        let rows: Vec<AnyElement> = self
            .design
            .order_by
            .iter()
            .enumerate()
            .map(|(ix, sort)| {
                let (arrow, word) = match sort.desc {
                    true => (IconName::ArrowDown, "DESC"),
                    false => (IconName::ArrowUp, "ASC"),
                };
                let label: SharedString = self.shown(&sort.by).into();
                list_row()
                    .debug_selector(move || format!("qb-sort-{ix}"))
                    .drag_over::<SortDrag>(|style, _, _, cx| list_nav::drop_ring(style, cx))
                    .on_drop(cx.listener(move |this, drag: &SortDrag, _, cx| {
                        let from = drag.0;
                        this.edit(cx, |design| {
                            shift(&mut design.order_by, from, ix);
                        });
                    }))
                    .child(
                        grip(("qb-sort-grip", ix), SortDrag(ix, label.clone()), cx)
                            .debug_selector(move || format!("qb-sort-grip-{ix}")),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_family(theme.mono_font_family.clone())
                            .text_size(TEXT_XS)
                            .child(label),
                    )
                    .child(
                        Button::new(("qb-sort-direction", ix))
                            .debug_selector(move || format!("qb-sort-direction-{ix}"))
                            .tool(Icon::new(arrow), ICON_XS, word)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.edit(cx, |design| {
                                    if let Some(sort) = design.order_by.get_mut(ix) {
                                        sort.desc = !sort.desc;
                                    }
                                })
                            })),
                    )
                    .child(end_button(remove_button(format!("qb-sort-remove-{ix}"), cx)).on_click(cx.listener(
                        move |this, _, window, cx| {
                            this.remove(window, cx, |design| remove_at(&mut design.order_by, ix))
                        },
                    )))
                    .into_any_element()
            })
            .collect();
        section(t(cx, "queryBuilder.sort"), add, t(cx, "queryBuilder.sortEmpty"), rows, cx)
    }

    fn rows_section(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let limit = self.design.limit.clone().unwrap_or_default();
        let offset = self.design.offset.clone().unwrap_or_default();
        let limit = self.input(Field::Limit, &limit, t(cx, "queryBuilder.everyRow"), window, cx);
        let offset = self.input(Field::Offset, &offset, "0".into(), window, cx);
        let field =
            |label: SharedString, state: &Entity<InputState>, selector: &'static str, window: &Window, cx: &App| {
                form::group(label, form::tool_input(state, window, cx), cx)
                    .flex_1()
                    .debug_selector(move || selector.into())
            };
        v_flex().child(caption(t(cx, "queryBuilder.rows"), None, cx)).child(
            h_flex()
                .px(rems(INSET))
                .gap(rems(0.615))
                .child(field(t(cx, "queryBuilder.limit"), &limit, "qb-limit", window, cx))
                .child(field(t(cx, "queryBuilder.offset"), &offset, "qb-offset", window, cx)),
        )
    }
}
