use std::rc::Rc;

use barsql_core::{ConnectionConfig, SchemaFilter};
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::{Disableable, Sizable, WindowExt, v_flex};
use gpui_kit::*;
use regex::{Regex, RegexBuilder};

use crate::form;
use crate::i18n::{t, t_with};
use crate::modal::{self, Modal};
use crate::{state, toast};

type OnSaved = Rc<dyn Fn(&mut Window, &mut App)>;

// An empty pattern is no pattern. The form trims what it saves.
fn pattern(text: &str) -> Result<Option<Regex>, regex::Error> {
    if text.is_empty() {
        return Ok(None);
    }
    RegexBuilder::new(text).case_insensitive(true).build().map(Some)
}

// Whether the schema tree lists a schema. A pattern that doesn't compile keeps everything, as the dialog won't save one.
pub(crate) fn keeps(filter: &SchemaFilter) -> impl Fn(&str) -> bool + use<> {
    let compiled = |text: &str| if filter.enabled { pattern(text).ok().flatten() } else { None };
    let (include, exclude) = (compiled(&filter.include), compiled(&filter.exclude));
    move |name| include.as_ref().is_none_or(|r| r.is_match(name)) && exclude.as_ref().is_none_or(|r| !r.is_match(name))
}

pub(crate) struct SchemaFilterForm {
    connection: ConnectionConfig,
    enabled: bool,
    include: Entity<InputState>,
    exclude: Entity<InputState>,
    saving: bool,
    on_saved: OnSaved,
    _subscriptions: Vec<Subscription>,
}

impl SchemaFilterForm {
    fn filter(&self, cx: &App) -> SchemaFilter {
        SchemaFilter {
            enabled: self.enabled,
            include: self.include.read(cx).value().trim().to_string(),
            exclude: self.exclude.read(cx).value().trim().to_string(),
        }
    }

    fn error(input: &Entity<InputState>, cx: &App) -> Option<SharedString> {
        let error = pattern(input.read(cx).value().trim()).err()?;
        // The regex crate's message spans several lines, with the pattern drawn above a caret.
        let reason = error.to_string().lines().last().unwrap_or_default().trim_start_matches("error: ").to_string();
        Some(t_with(cx, "schemaFilter.invalid", &[("error", &reason)]))
    }

    fn valid(&self, cx: &App) -> bool {
        Self::error(&self.include, cx).is_none() && Self::error(&self.exclude, cx).is_none()
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.saving || !self.valid(cx) {
            return;
        }
        let config = ConnectionConfig { schema_filter: self.filter(cx), ..self.connection.clone() };
        self.saving = true;
        cx.notify();
        let bar = state::bar(cx);
        let task = state::spawn(cx, async move { bar.save_connection(config).await });
        let on_saved = self.on_saved.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.saving = false;
                match result {
                    Some(Ok(_)) => {
                        window.close_dialog(cx);
                        on_saved(window, cx);
                    }
                    Some(Err(error)) => toast::error_in(t(cx, "schemaFilter.failed"), error.message, cx),
                    None => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn field(&self, id: &'static str, label: &str, input: &Entity<InputState>, window: &Window, cx: &App) -> Div {
        let control = v_flex()
            .gap(rems(0.462))
            .child(
                div().debug_selector(move || id.into()).child(form::input(input, window, cx).disabled(!self.enabled)),
            )
            .children(Self::error(input, cx).map(|error| form::error(error, cx)));
        form::group(t(cx, label), control, cx)
    }
}

impl Render for SchemaFilterForm {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let enabled = self.enabled;
        let toggle = form::checkbox("schema-filter-enabled", enabled, t(cx, "schemaFilter.enabled"), false, cx)
            .debug_selector(|| "schema-filter-enabled".into())
            .on_click(cx.listener(move |form, _, _, cx| {
                form.enabled = !enabled;
                cx.notify();
            }));
        let body = modal::body()
            .child(toggle)
            .child(self.field("schema-filter-include", "schemaFilter.include", &self.include, window, cx))
            .child(self.field("schema-filter-exclude", "schemaFilter.exclude", &self.exclude, window, cx))
            .child(form::hint(t(cx, "schemaFilter.hint"), cx));
        modal::scroll_content().child(modal::scroll_body(body)).child(
            modal::footer(cx)
                .child(
                    Button::new("schema-filter-cancel")
                        .large()
                        .label(t(cx, "common.cancel"))
                        .on_click(|_, window, cx| window.close_dialog(cx)),
                )
                .child(
                    Button::new("schema-filter-save")
                        .large()
                        .debug_selector(|| "schema-filter-save".into())
                        .primary()
                        .label(t(cx, "common.save"))
                        .disabled(self.saving || !self.valid(cx))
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
        let changed = |cx: &mut Context<SchemaFilterForm>, input: &Entity<InputState>| {
            cx.subscribe(input, |_, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            })
        };
        let _subscriptions = vec![changed(cx, &include), changed(cx, &exclude)];
        SchemaFilterForm {
            enabled: filter.enabled,
            connection,
            include,
            exclude,
            saving: false,
            on_saved: Rc::new(on_saved),
            _subscriptions,
        }
    });
    window.open_dialog(cx, move |dialog, window, cx| {
        let entry = form.clone();
        Modal::new("schema-filter", t(cx, "schemaFilter.title"))
            .size(modal::Size::Sm)
            .build(dialog, form.clone(), window, cx)
            .on_ok(move |_, window, cx| {
                entry.update(cx, |form, cx| form.save(window, cx));
                false
            })
    });
}

#[cfg(test)]
mod tests {
    use super::{SchemaFilter, keeps, pattern};

    fn filter(enabled: bool, include: &str, exclude: &str) -> SchemaFilter {
        SchemaFilter { enabled, include: include.into(), exclude: exclude.into() }
    }

    #[test]
    fn keeps_what_include_finds_unless_exclude_does() {
        let keep = keeps(&filter(true, "^app|sales", "_old$"));
        assert!(keep("App_core"));
        assert!(keep("eu_sales"));
        assert!(!keep("app_old"));
        assert!(!keep("public"));
    }

    #[test]
    fn the_dialogs_example_is_an_or() {
        let keep = keeps(&filter(true, r"^test.*|-\d$", ""));
        assert!(keep("Test_orders"));
        assert!(keep("shop-2"));
        assert!(!keep("shop-v"));
        assert!(!keep("my_test"));
    }

    #[test]
    fn empty_include_keeps_all_and_off_ignores_patterns() {
        assert!(keeps(&filter(true, "", "^pg_"))("public"));
        assert!(!keeps(&filter(true, "", "^pg_"))("PG_toast"));
        assert!(keeps(&filter(false, "^app", "^pg_"))("pg_toast"));
    }

    #[test]
    fn a_broken_pattern_keeps_everything() {
        assert!(pattern("(").is_err());
        assert!(keeps(&filter(true, "(", "["))("public"));
    }
}
