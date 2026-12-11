use std::rc::Rc;

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::menu::PopupMenuItem;
use gpui_kit::component::{ActiveTheme, Disableable, Icon, Side, Sizable, StyledExt, WindowExt, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::form::{self, SelectMenu as _};
use crate::i18n::{t, t_count, t_with};
use crate::modal::{self, Modal};
use crate::tokens::TEXT_SM;

type OnText = Rc<dyn Fn(String, usize, &mut Window, &mut App)>;

// Passes on the trimmed value, never an empty one.
pub struct Prompt {
    pub title: SharedString,
    pub description: Option<SharedString>,
    pub label: SharedString,
    pub placeholder: SharedString,
    pub initial: String,
    pub confirm: SharedString,
}

// A line under a choice, from the typed text and the picked option.
pub type Hint = Rc<dyn Fn(&str, usize, &App) -> Option<SharedString>>;

// A select under a prompt's field, each option with an icon.
pub struct Choice {
    pub label: SharedString,
    pub options: Vec<(Icon, SharedString)>,
    pub picked: usize,
    pub hint: Hint,
}

struct PromptForm {
    input: Entity<InputState>,
    description: Option<SharedString>,
    label: SharedString,
    confirm: SharedString,
    choice: Option<Choice>,
    on_confirm: OnText,
    _subscriptions: Vec<Subscription>,
}

impl PromptForm {
    fn value(&self, cx: &App) -> Option<(String, usize, OnText)> {
        let value = self.input.read(cx).value().trim().to_string();
        let picked = self.choice.as_ref().map_or(0, |choice| choice.picked);
        (!value.is_empty()).then(|| (value, picked, self.on_confirm.clone()))
    }

    fn choice(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<Div> {
        let choice = self.choice.as_ref()?;
        let (icon, label) = choice.options.get(choice.picked)?.clone();
        let (this, options, picked) = (cx.entity().downgrade(), choice.options.clone(), choice.picked);
        let select = form::select_with_icon("prompt-choice", icon, label, cx)
            .debug_selector(|| "prompt-choice".into())
            .select_menu(window, cx, move |mut menu, _, _| {
                menu = menu.check_side(Side::Right);
                for (ix, (icon, label)) in options.iter().cloned().enumerate() {
                    let this = this.clone();
                    let item = PopupMenuItem::new(label).icon(icon).checked(ix == picked);
                    menu = menu.item(item.on_click(move |_, window, cx| {
                        let _ = this.update(cx, |form, cx| form.pick(ix, window, cx));
                    }));
                }
                menu
            });
        let text = self.input.read(cx).value().trim().to_string();
        let hint = (choice.hint)(&text, choice.picked, cx).map(|hint| form::hint(hint, cx));
        Some(form::group(choice.label.clone(), select, cx).children(hint))
    }

    // Back to the field once the menu has closed, so Enter still saves.
    fn pick(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(choice) = self.choice.as_mut() {
            choice.picked = ix;
        }
        let input = self.input.clone();
        window.defer(cx, move |window, cx| input.update(cx, |input, cx| input.focus(window, cx)));
        cx.notify();
    }
}

fn submit(entry: Option<(String, usize, OnText)>, window: &mut Window, cx: &mut App) {
    if let Some((value, picked, on_confirm)) = entry {
        window.close_dialog(cx);
        on_confirm(value, picked, window, cx);
    }
}

impl Render for PromptForm {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let empty = self.value(cx).is_none();
        let choice = self.choice(window, cx);
        v_flex()
            .child(
                modal::body()
                    .children(self.description.clone().map(|d| modal::description(d, cx)))
                    .child(form::group(self.label.clone(), form::input(&self.input, window, cx), cx))
                    .children(choice),
            )
            .child(
                modal::footer(cx)
                    .child(
                        Button::new("prompt-cancel")
                            .large()
                            .label(t(cx, "common.cancel"))
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("prompt-confirm")
                            .large()
                            .primary()
                            .label(self.confirm.clone())
                            .disabled(empty)
                            .on_click(cx.listener(|form, _, window, cx| submit(form.value(cx), window, cx))),
                    ),
            )
    }
}

pub fn prompt(
    prompt: Prompt,
    window: &mut Window,
    cx: &mut App,
    on_confirm: impl Fn(String, &mut Window, &mut App) + 'static,
) {
    open_prompt(prompt, None, window, cx, Rc::new(move |value, _, window, cx| on_confirm(value, window, cx)));
}

// `on_confirm` also gets the picked option's index.
pub fn prompt_choice(
    prompt: Prompt,
    choice: Choice,
    window: &mut Window,
    cx: &mut App,
    on_confirm: impl Fn(String, usize, &mut Window, &mut App) + 'static,
) {
    open_prompt(prompt, Some(choice), window, cx, Rc::new(on_confirm));
}

fn open_prompt(prompt: Prompt, choice: Option<Choice>, window: &mut Window, cx: &mut App, on_confirm: OnText) {
    let form = cx.new(|cx| {
        let input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(prompt.placeholder.clone()).default_value(prompt.initial.clone())
        });
        let subscriptions = vec![cx.subscribe(&input, |_, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        })];
        PromptForm {
            input,
            description: prompt.description.clone(),
            label: prompt.label.clone(),
            confirm: prompt.confirm.clone(),
            choice,
            on_confirm,
            _subscriptions: subscriptions,
        }
    });
    let input = form.read(cx).input.clone();
    let title = prompt.title;
    window.open_dialog(cx, move |dialog, window, cx| {
        let entry = form.clone();
        Modal::new("prompt", title.clone()).size(modal::Size::Sm).build(dialog, form.clone(), window, cx).on_ok(
            move |_, window, cx| {
                submit(entry.read(cx).value(cx), window, cx);
                false
            },
        )
    });
    window.defer(cx, move |window, cx| input.update(cx, |state, cx| state.focus(window, cx)));
}

// Enter presses OK, as in every dialog. `danger` only colours it.
#[derive(Clone)]
pub struct Confirm {
    pub title: SharedString,
    pub description: SharedString,
    pub detail: Option<SharedString>,
    pub confirm: SharedString,
    pub danger: bool,
}

impl Confirm {
    pub fn save_rows(connection: &barsql_core::ConnectionConfig, rows: usize, cx: &App) -> Self {
        let label = connection.label();
        let name = [("name", label.as_str())];
        Self {
            title: t_with(cx, "safety.changesTitle", &name),
            description: t_count(cx, "safety.saveRows", rows as i64, &name),
            detail: None,
            confirm: t(cx, "common.save"),
            danger: true,
        }
    }
}

// The latest confirmation's title and detail.
#[cfg(test)]
pub struct Asked(pub SharedString, pub Option<SharedString>);

#[cfg(test)]
impl Global for Asked {}

pub fn confirm(
    confirm: Confirm,
    window: &mut Window,
    cx: &mut App,
    on_confirm: impl Fn(&mut Window, &mut App) + 'static,
) {
    #[cfg(test)]
    cx.set_global(Asked(confirm.title.clone(), confirm.detail.clone()));
    let on_confirm = Rc::new(on_confirm);
    let scroll = ScrollHandle::new();
    let cancel = cx.focus_handle();
    window.open_dialog(cx, move |dialog, window, cx| {
        let (on_ok, on_click) = (on_confirm.clone(), on_confirm.clone());
        let detail = confirm.detail.clone().map(|detail| modal::detail("confirm-detail", detail, &scroll, cx));
        let content = v_flex()
            .child(modal::body().child(modal::description(confirm.description.clone(), cx)).children(detail))
            .child(
                modal::footer(cx)
                    .child(
                        Button::new("confirm-cancel")
                            .track_focus(&cancel)
                            .large()
                            .label(t(cx, "common.cancel"))
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("confirm-ok")
                            .large()
                            .debug_selector(|| "confirm-ok".into())
                            .map(|button| if confirm.danger { button.danger().outline() } else { button.primary() })
                            .label(confirm.confirm.clone())
                            .on_click(move |_, window, cx| {
                                window.close_dialog(cx);
                                on_click(window, cx);
                            }),
                    ),
            );
        Modal::new("confirm", confirm.title.clone())
            .size(modal::Size::Sm)
            .danger(confirm.danger)
            .build(dialog, content, window, cx)
            .overlay_closable(false)
            .on_ok({
                let cancel = cancel.clone();
                // Enter on a focused Cancel cancels.
                move |_, window, cx| {
                    let cancelled = cancel.is_focused(window);
                    window.close_dialog(cx);
                    if !cancelled {
                        on_ok(window, cx);
                    }
                    false
                }
            })
    });
}

// The latest alert's title and message.
#[cfg(test)]
pub struct Alerted(pub SharedString, pub SharedString);

#[cfg(test)]
impl Global for Alerted {}

pub fn alert(title: SharedString, message: SharedString, window: &mut Window, cx: &mut App) {
    #[cfg(test)]
    cx.set_global(Alerted(title.clone(), message.clone()));
    window.open_dialog(cx, move |dialog, window, cx| {
        let content = v_flex().child(modal::body().child(modal::description(message.clone(), cx))).child(
            modal::footer(cx).child(
                Button::new("alert-ok")
                    .large()
                    .primary()
                    .label(t(cx, "common.ok"))
                    .on_click(|_, window, cx| window.close_dialog(cx)),
            ),
        );
        Modal::new("alert", title.clone())
            .size(modal::Size::Sm)
            .build(dialog, content, window, cx)
            .overlay_closable(false)
    });
}

pub fn unsaved(
    name: SharedString,
    window: &mut Window,
    cx: &mut App,
    on_save: impl Fn(&mut Window, &mut App) + 'static,
    on_discard: impl Fn(&mut Window, &mut App) + 'static,
) {
    let (on_save, on_discard) = (Rc::new(on_save), Rc::new(on_discard));
    let (cancel_focus, discard_focus) = (cx.focus_handle(), cx.focus_handle());
    window.open_dialog(cx, move |dialog, window, cx| {
        let (save, save_on_enter, discard) = (on_save.clone(), on_save.clone(), on_discard.clone());
        let discard_on_enter = on_discard.clone();
        let (cancel_on_enter, discard_focused) = (cancel_focus.clone(), discard_focus.clone());
        let content = v_flex()
            .child(modal::body().child(modal::description(t(cx, "dialog.unsavedDescription"), cx)).when(
                !name.is_empty(),
                |el| {
                    el.child(
                        div()
                            .text_size(TEXT_SM)
                            .font_semibold()
                            .text_color(cx.theme().muted_foreground)
                            .child(name.clone()),
                    )
                },
            ))
            .child(
                modal::footer(cx)
                    .flex_wrap()
                    .child(
                        Button::new("unsaved-cancel")
                            .track_focus(&cancel_focus)
                            .large()
                            .label(t(cx, "dialog.unsavedCancel"))
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("unsaved-discard")
                            .track_focus(&discard_focus)
                            .large()
                            .danger()
                            .outline()
                            .label(t(cx, "dialog.unsavedDiscard"))
                            .on_click(move |_, window, cx| {
                                window.close_dialog(cx);
                                discard(window, cx);
                            }),
                    )
                    .child(Button::new("unsaved-save").large().primary().label(t(cx, "dialog.unsavedSave")).on_click(
                        move |_, window, cx| {
                            window.close_dialog(cx);
                            save(window, cx);
                        },
                    )),
            );
        // Enter saves, the main button, unless another one has the focus.
        Modal::new("unsaved", t(cx, "dialog.unsavedTitle"))
            .size(modal::Size::Sm)
            .build(dialog, content, window, cx)
            .on_ok(move |_, window, cx| {
                let (cancelled, discarded) = (cancel_on_enter.is_focused(window), discard_focused.is_focused(window));
                window.close_dialog(cx);
                if discarded {
                    discard_on_enter(window, cx);
                } else if !cancelled {
                    save_on_enter(window, cx);
                }
                false
            })
    });
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;

    use gpui_kit::base::test_support::find;
    use gpui_kit::component::WindowExt as _;
    use gpui_kit::{Context, IntoElement, Render, TestAppContext, VisualTestContext, Window, div};

    use super::{Confirm, confirm, unsaved};
    use crate::test_support::{Env, in_root};

    struct Blank;

    impl Render for Blank {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
        }
    }

    fn ask() -> Confirm {
        Confirm {
            title: "Drop things?".into(),
            description: "This can't be undone.".into(),
            detail: None,
            confirm: "Drop".into(),
            danger: true,
        }
    }

    fn assert_no_button_focused(cx: &mut VisualTestContext) {
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
        for id in ["confirm-cancel", "confirm-ok"] {
            let button = cx.update(|window, _| find(window, &[], &id.into())).expect(id);
            assert_eq!(button.focused(), Some(false), "{id}");
        }
    }

    // Enter confirms, so a focused Cancel would show one choice and take another.
    #[gpui_kit::test]
    fn a_new_confirmation_focuses_neither_button(cx: &mut TestAppContext) {
        let _env = Env::new(cx);
        let (_, cx) = in_root(cx, |_, _| Blank);
        let confirmed = Rc::new(Cell::new(false));
        let done = confirmed.clone();
        cx.update(|window, cx| confirm(ask(), window, cx, move |_, _| done.set(true)));
        assert_no_button_focused(cx);
        cx.simulate_keystrokes("enter");
        assert!(confirmed.get());
    }

    fn focused(id: &'static str, cx: &mut VisualTestContext) -> Option<bool> {
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.update(|window, _| find(window, &[], &id.into())).and_then(|button| button.focused())
    }

    // Enter presses the button with the focus, so Tab to Cancel and Enter doesn't drop things.
    #[gpui_kit::test]
    fn enter_on_a_focused_cancel_or_discard_presses_that_button(cx: &mut TestAppContext) {
        let _env = Env::new(cx);
        let (_, cx) = in_root(cx, |_, _| Blank);
        let confirmed = Rc::new(Cell::new(false));
        let done = confirmed.clone();
        cx.update(|window, cx| confirm(ask(), window, cx, move |_, _| done.set(true)));
        assert_no_button_focused(cx);
        cx.simulate_keystrokes("tab");
        assert_eq!(focused("confirm-cancel", cx), Some(true));
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert!(!confirmed.get());
        assert!(!cx.update(|window, cx| window.has_active_dialog(cx)));

        let pressed = Rc::new(Cell::new((0, 0)));
        let (saved, discarded) = (pressed.clone(), pressed.clone());
        let ask_unsaved = |cx: &mut VisualTestContext| {
            let (saved, discarded) = (saved.clone(), discarded.clone());
            cx.update(|window, cx| {
                unsaved(
                    "Query 1".into(),
                    window,
                    cx,
                    move |_, _| saved.set((saved.get().0 + 1, saved.get().1)),
                    move |_, _| discarded.set((discarded.get().0, discarded.get().1 + 1)),
                )
            });
            cx.run_until_parked();
            cx.update(|window, cx| window.draw(cx).clear(cx));
        };
        ask_unsaved(cx);
        cx.simulate_keystrokes("tab");
        assert_eq!(focused("unsaved-cancel", cx), Some(true));
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(pressed.get(), (0, 0), "Cancel");
        ask_unsaved(cx);
        cx.simulate_keystrokes("tab tab");
        assert_eq!(focused("unsaved-discard", cx), Some(true));
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(pressed.get(), (0, 1), "Discard, once");
        ask_unsaved(cx);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(pressed.get(), (1, 1), "with no button focused, Save");
    }

    // As when quitting asks to roll back and then to discard drafts.
    #[gpui_kit::test]
    fn a_confirmation_right_after_another_focuses_neither_button(cx: &mut TestAppContext) {
        let _env = Env::new(cx);
        let (_, cx) = in_root(cx, |_, _| Blank);
        cx.update(|window, cx| confirm(ask(), window, cx, |window, cx| confirm(ask(), window, cx, |_, _| {})));
        assert_no_button_focused(cx);
        cx.simulate_keystrokes("enter");
        assert_no_button_focused(cx);
    }
}
