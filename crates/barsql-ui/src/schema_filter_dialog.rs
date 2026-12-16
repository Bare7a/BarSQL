use std::rc::Rc;

use barsql_core::{ConnectionConfig, SchemaFilter};
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::{Disableable, Sizable, WindowExt, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::form;
use crate::i18n::{t, t_with};
use crate::modal::{self, Modal};
use crate::state;

type OnSaved = Rc<dyn Fn(&mut Window, &mut App)>;

pub(crate) struct SchemaFilterForm {
    connection: ConnectionConfig,
    enabled: bool,
    include: Entity<InputState>,
    exclude: Entity<InputState>,
    tables_include: Entity<InputState>,
    tables_exclude: Entity<InputState>,
    // Kept as each pattern changes, since a large regex takes milliseconds to compile.
    include_error: Option<String>,
    exclude_error: Option<String>,
    tables_include_error: Option<String>,
    tables_exclude_error: Option<String>,
    error: Option<SharedString>,
    saving: bool,
    on_saved: OnSaved,
    _subscriptions: Vec<Subscription>,
}

impl SchemaFilterForm {
    fn filter(&self, cx: &App) -> SchemaFilter {
        SchemaFilter {
            enabled: self.enabled,
            include: self.include.read(cx).value().to_string(),
            exclude: self.exclude.read(cx).value().to_string(),
            tables_include: self.tables_include.read(cx).value().to_string(),
            tables_exclude: self.tables_exclude.read(cx).value().to_string(),
            ..self.connection.schema_filter.clone()
        }
    }

    // A filter that's off doesn't use its patterns, so they don't stop it saving.
    fn valid(&self) -> bool {
        !self.enabled
            || [&self.include_error, &self.exclude_error, &self.tables_include_error, &self.tables_exclude_error]
                .iter()
                .all(|error| error.is_none())
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.saving || !self.valid() {
            return;
        }
        let config = ConnectionConfig { schema_filter: self.filter(cx), ..self.connection.clone() };
        self.saving = true;
        self.error = None;
        cx.notify();
        let bar = state::bar(cx);
        let task = state::spawn(cx, async move { bar.save_connection(config).await });
        let on_saved = self.on_saved.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let saved = matches!(result, Some(Ok(_)));
            let _ = this.update_in(cx, |this, window, cx| {
                this.saving = false;
                match result {
                    Some(Ok(_)) => window.close_dialog(cx),
                    Some(Err(error)) => this.error = Some(error.message.into()),
                    None => {}
                }
                cx.notify();
            });
            // Also when a click closed the dialog during the save and the form is gone.
            if saved {
                let _ = cx.update(|window, cx| on_saved(window, cx));
            }
        })
        .detach();
    }

    fn field(
        &self,
        id: &'static str,
        label: &str,
        input: &Entity<InputState>,
        error: Option<&String>,
        window: &Window,
        cx: &App,
    ) -> Div {
        let error = error
            .filter(|_| self.enabled)
            .map(|reason| t_with(cx, "schemaFilter.invalid", &[("error", reason.as_str())]));
        let text = input.read(cx).value();
        let spaced = self.enabled && error.is_none() && !text.trim().is_empty() && text.trim().len() != text.len();
        let input = form::input(input, window, cx).disabled(!self.enabled || self.saving);
        let control = v_flex()
            .gap(rems(0.462))
            .child(div().debug_selector(move || id.into()).child(input))
            .children(error.map(|error| form::error(error, cx)))
            .when(spaced, |el| el.child(form::hint(t(cx, "schemaFilter.spaces"), cx)));
        form::group(t(cx, label), control, cx)
    }
}

impl Render for SchemaFilterForm {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (enabled, saving) = (self.enabled, self.saving);
        let toggle = form::checkbox("schema-filter-enabled", enabled, t(cx, "schemaFilter.enabled"), saving, cx)
            .debug_selector(|| "schema-filter-enabled".into())
            .when(!saving, |el| {
                el.on_click(cx.listener(|form, _, window, cx| {
                    form.enabled = !form.enabled;
                    if form.enabled {
                        focus_later(&form.include, window, cx);
                    }
                    cx.notify();
                }))
            });
        let (include, exclude) = (self.include_error.as_ref(), self.exclude_error.as_ref());
        let body = modal::body()
            .child(toggle)
            .child(self.field("schema-filter-include", "schemaFilter.include", &self.include, include, window, cx))
            .child(self.field("schema-filter-exclude", "schemaFilter.exclude", &self.exclude, exclude, window, cx))
            .child(self.field(
                "schema-filter-tables-include",
                "schemaFilter.tablesInclude",
                &self.tables_include,
                self.tables_include_error.as_ref(),
                window,
                cx,
            ))
            .child(self.field(
                "schema-filter-tables-exclude",
                "schemaFilter.tablesExclude",
                &self.tables_exclude,
                self.tables_exclude_error.as_ref(),
                window,
                cx,
            ))
            .child(form::hint(t(cx, "schemaFilter.hint"), cx))
            .children(self.error.clone().map(|error| form::error(error, cx)));
        modal::scroll_content().child(modal::scroll_body(body)).child(
            modal::footer(cx)
                .child(
                    Button::new("schema-filter-cancel")
                        .large()
                        .label(t(cx, "common.cancel"))
                        .disabled(saving)
                        .on_click(|_, window, cx| window.close_dialog(cx)),
                )
                .child(
                    Button::new("schema-filter-save")
                        .large()
                        .debug_selector(|| "schema-filter-save".into())
                        .primary()
                        .label(t(cx, "common.save"))
                        .disabled(saving || !self.valid())
                        .on_click(cx.listener(|form, _, window, cx| form.save(window, cx))),
                ),
        )
    }
}

// `connection` is the saved connection, whose filter is edited.
pub fn open(
    connection: ConnectionConfig,
    window: &mut Window,
    cx: &mut App,
    on_saved: impl Fn(&mut Window, &mut App) + 'static,
) {
    let form = cx.new(|cx| {
        let filter = &connection.schema_filter;
        // The examples are regexes, the same in every language.
        let mut input = |value: &str, example: &'static str, cx: &mut Context<SchemaFilterForm>| {
            let value = value.to_string();
            cx.new(|cx| InputState::new(window, cx).placeholder(example).default_value(value))
        };
        let include = input(&filter.include, r"^test.*|-\d$", cx);
        let exclude = input(&filter.exclude, r"^pg_|_old$", cx);
        let tables_include = input(&filter.tables_include, r"^app_|^users$", cx);
        let tables_exclude = input(&filter.tables_exclude, r"^sqlite_|_backup$", cx);
        let watch = |cx: &mut Context<SchemaFilterForm>,
                     input: &Entity<InputState>,
                     set: fn(&mut SchemaFilterForm, Option<String>)| {
            cx.subscribe(input, move |form, input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    set(form, SchemaFilter::pattern_error(&input.read(cx).value()));
                    cx.notify();
                }
            })
        };
        let _subscriptions = vec![
            watch(cx, &include, |form, error| form.include_error = error),
            watch(cx, &exclude, |form, error| form.exclude_error = error),
            watch(cx, &tables_include, |form, error| form.tables_include_error = error),
            watch(cx, &tables_exclude, |form, error| form.tables_exclude_error = error),
        ];
        SchemaFilterForm {
            enabled: filter.enabled,
            include_error: SchemaFilter::pattern_error(&filter.include),
            exclude_error: SchemaFilter::pattern_error(&filter.exclude),
            tables_include_error: SchemaFilter::pattern_error(&filter.tables_include),
            tables_exclude_error: SchemaFilter::pattern_error(&filter.tables_exclude),
            connection,
            include,
            exclude,
            tables_include,
            tables_exclude,
            error: None,
            saving: false,
            on_saved: Rc::new(on_saved),
            _subscriptions,
        }
    });
    let (enabled, include) = (form.read(cx).enabled, form.read(cx).include.clone());
    window.open_dialog(cx, move |dialog, window, cx| {
        let saving = form.read(cx).saving;
        let entry = form.clone();
        Modal::new("schema-filter", t(cx, "schemaFilter.title"))
            .size(modal::Size::Sm)
            .closable(!saving)
            .build(dialog, form.clone(), window, cx)
            .keyboard(!saving)
            .overlay_closable(!saving)
            .on_ok(move |_, window, cx| {
                entry.update(cx, |form, cx| form.save(window, cx));
                false
            })
    });
    if enabled {
        focus_later(&include, window, cx);
    }
}

// Deferred, so it lands after the dialog takes focus.
fn focus_later(input: &Entity<InputState>, window: &mut Window, cx: &mut App) {
    let input = input.clone();
    window.defer(cx, move |window, cx| input.update(cx, |input, cx| input.focus(window, cx)));
}
