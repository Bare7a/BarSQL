use std::borrow::Cow;
use std::rc::Rc;

use gpui_kit::{Action, App, Global, KeyBinding, KeyBindingContextPredicate, Keystroke};
use serde::{Deserialize, Serialize};

use crate::actions::*;
use crate::i18n::t;
use crate::state::{set_setting, setting};

// In a Binding, `ctrl` means Cmd on macOS.
pub const OVERRIDES_KEY: &str = "barsql-shortcut-overrides";
// The SQL editor, and a builder tab's canvas.
const EDITOR_CONTEXT: &str = "(QueryEditor > Input) || QueryBuilder";

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Binding {
    pub key: String,
    #[serde(default)]
    pub ctrl: bool,
    #[serde(default)]
    pub shift: bool,
    #[serde(default)]
    pub alt: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Category {
    Query,
    Tabs,
    View,
}

impl Category {
    pub fn key(self) -> &'static str {
        match self {
            Self::Query => "query",
            Self::Tabs => "tabs",
            Self::View => "view",
        }
    }
}

// Editor shortcuts only act in the SQL editor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    Global,
    Editor,
}

pub struct ShortcutDef {
    pub id: &'static str,
    pub category: Category,
    pub scope: Scope,
    key: &'static str,
    ctrl: bool,
    shift: bool,
    alt: bool,
    action: fn() -> Box<dyn Action>,
}

impl ShortcutDef {
    pub fn default_binding(&self) -> Binding {
        Binding { key: self.key.into(), ctrl: self.ctrl, shift: self.shift, alt: self.alt }
    }

    fn action(&self) -> Box<dyn Action> {
        (self.action)()
    }

    pub fn label(&self, cx: &App) -> gpui_kit::SharedString {
        t(cx, &format!("shortcuts.items.{}", self.id))
    }
}

fn boxed<A: Action + Default>() -> Box<dyn Action> {
    Box::new(A::default())
}

const fn def(
    id: &'static str,
    category: Category,
    scope: Scope,
    key: &'static str,
    (ctrl, shift, alt): (bool, bool, bool),
    action: fn() -> Box<dyn Action>,
) -> ShortcutDef {
    ShortcutDef { id, category, scope, key, ctrl, shift, alt, action }
}

const CTRL: (bool, bool, bool) = (true, false, false);
const CTRL_SHIFT: (bool, bool, bool) = (true, true, false);
const NONE: (bool, bool, bool) = (false, false, false);

const QUERY: Category = Category::Query;
const TABS: Category = Category::Tabs;
const VIEW: Category = Category::View;
const GLOBAL: Scope = Scope::Global;
const EDITOR: Scope = Scope::Editor;

pub const SHORTCUTS: [ShortcutDef; 24] = [
    def("quickSearch", TABS, GLOBAL, "p", CTRL, boxed::<QuickSearch>),
    def("commandPalette", VIEW, GLOBAL, "p", CTRL_SHIFT, boxed::<CommandPalette>),
    def("runSelection", QUERY, EDITOR, "Enter", CTRL, boxed::<RunSelection>),
    def("runAll", QUERY, EDITOR, "Enter", CTRL_SHIFT, boxed::<RunAll>),
    def("explainQuery", QUERY, EDITOR, "e", CTRL_SHIFT, boxed::<ExplainQuery>),
    // Not Ctrl+Alt, since Windows reports AltGr as Ctrl+Alt and German AltGr+E types the euro sign.
    def("explainAnalyze", QUERY, EDITOR, "a", CTRL_SHIFT, boxed::<ExplainAnalyze>),
    def("showAlgebra", QUERY, EDITOR, "r", CTRL_SHIFT, boxed::<ShowAlgebra>),
    def("openQueryBuilder", QUERY, GLOBAL, "b", CTRL_SHIFT, boxed::<OpenQueryBuilder>),
    def("saveQuery", QUERY, EDITOR, "s", CTRL, boxed::<SaveQuery>),
    def("saveQueryAs", QUERY, EDITOR, "s", CTRL_SHIFT, boxed::<SaveQueryAs>),
    def("renameSavedQuery", QUERY, EDITOR, "F2", NONE, boxed::<RenameSavedQuery>),
    def("newTab", TABS, GLOBAL, "t", CTRL, boxed::<NewTab>),
    def("closeTab", TABS, GLOBAL, "w", CTRL, boxed::<CloseTab>),
    def("reopenClosedTab", TABS, GLOBAL, "t", CTRL_SHIFT, boxed::<ReopenClosedTab>),
    def("nextTab", TABS, GLOBAL, "Tab", CTRL, boxed::<NextTab>),
    def("prevTab", TABS, GLOBAL, "Tab", CTRL_SHIFT, boxed::<PrevTab>),
    def("toggleSidebar", VIEW, GLOBAL, "b", CTRL, boxed::<ToggleSidebar>),
    def("toggleJsonPanel", VIEW, GLOBAL, "j", CTRL, boxed::<ToggleJsonPanel>),
    def("zoomIn", VIEW, GLOBAL, "=", CTRL, boxed::<ZoomIn>),
    def("zoomOut", VIEW, GLOBAL, "-", CTRL, boxed::<ZoomOut>),
    def("resetZoom", VIEW, GLOBAL, "0", CTRL, boxed::<ResetZoom>),
    def("increaseEditorFontSize", VIEW, GLOBAL, ".", CTRL_SHIFT, boxed::<IncreaseEditorFontSize>),
    def("decreaseEditorFontSize", VIEW, GLOBAL, ",", CTRL_SHIFT, boxed::<DecreaseEditorFontSize>),
    def("toggleFullscreen", VIEW, GLOBAL, "F11", NONE, boxed::<ToggleFullscreen>),
];

pub fn find(id: &str) -> Option<&'static ShortcutDef> {
    SHORTCUTS.iter().find(|def| def.id == id)
}

// The current binding of a shortcut, as menus write it.
pub fn shown(id: &str, cx: &App) -> String {
    find(id).map(|def| format(&effective(def, cx))).unwrap_or_default()
}

type Overrides = serde_json::Map<String, serde_json::Value>;

// Parsed by apply, the only place the keymap follows the setting.
struct ParsedOverrides(Overrides);

impl Global for ParsedOverrides {}

#[cfg(test)]
thread_local! {
    static PARSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn read_overrides(cx: &App) -> Cow<'_, Overrides> {
    match cx.try_global::<ParsedOverrides>() {
        Some(parsed) => Cow::Borrowed(&parsed.0),
        None => Cow::Owned(parse_overrides(cx)),
    }
}

fn parse_overrides(cx: &App) -> Overrides {
    #[cfg(test)]
    PARSES.with(|parses| parses.set(parses.get() + 1));
    setting(cx, OVERRIDES_KEY)
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .and_then(|value| match value {
            serde_json::Value::Object(map) => Some(map),
            _ => None,
        })
        .unwrap_or_default()
}

fn write_overrides(overrides: &Overrides, cx: &mut App) {
    set_setting(cx, OVERRIDES_KEY, &serde_json::Value::Object(overrides.clone()).to_string());
    apply(cx);
}

pub fn effective(def: &ShortcutDef, cx: &App) -> Binding {
    effective_in(def, &read_overrides(cx))
}

fn saved(id: &str, overrides: &Overrides) -> Option<Binding> {
    overrides
        .get(id)
        .and_then(|value| serde_json::from_value::<Binding>(value.clone()).ok())
        .filter(|binding| !binding.key.is_empty())
}

// A default another shortcut saved stays unset, so a new default never takes keys someone chose.
fn effective_in(def: &ShortcutDef, overrides: &Overrides) -> Binding {
    if let Some(binding) = saved(def.id, overrides) {
        return binding;
    }
    let default = def.default_binding();
    let key = binding_key(&default);
    let taken = SHORTCUTS.iter().any(|other| {
        other.id != def.id && saved(other.id, overrides).is_some_and(|binding| binding_key(&binding) == key)
    });
    if taken { Binding::default() } else { default }
}

pub fn set_binding(id: &str, binding: &Binding, cx: &mut App) {
    let mut overrides = read_overrides(cx).into_owned();
    overrides.insert(id.to_string(), serde_json::to_value(binding).unwrap_or_default());
    write_overrides(&overrides, cx);
}

pub fn reset_binding(id: &str, cx: &mut App) {
    let mut overrides = read_overrides(cx).into_owned();
    overrides.shift_remove(id);
    write_overrides(&overrides, cx);
}

pub fn reset_all(cx: &mut App) {
    write_overrides(&Overrides::new(), cx);
}

pub fn binding_key(binding: &Binding) -> String {
    let flag = |on: bool| if on { "1" } else { "0" };
    format!("{}:{}:{}:{}", flag(binding.ctrl), flag(binding.shift), flag(binding.alt), binding.key.to_lowercase())
}

pub fn find_conflict(id: &str, binding: &Binding, cx: &App) -> Option<&'static ShortcutDef> {
    let overrides = read_overrides(cx);
    let key = binding_key(binding);
    let keys = keystrokes(binding);
    SHORTCUTS.iter().find(|def| {
        let other = effective_in(def, &overrides);
        def.id != id && (binding_key(&other) == key || keystrokes(&other).iter().any(|other| keys.contains(other)))
    })
}

// A key without Ctrl or Alt would stop typing it, except a function key.
pub fn refusal(binding: &Binding) -> Option<&'static str> {
    if gpui_key(&binding.key).is_none() {
        return Some("shortcuts.unbindable");
    }
    let function_key =
        binding.key.strip_prefix('F').is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    (!binding.ctrl && !binding.alt && !function_key).then_some("shortcuts.needsModifier")
}

fn key_label(key: &str) -> String {
    match key {
        " " => "Space".into(),
        "-" => "\u{2212}".into(),
        _ if key.chars().count() == 1 => key.to_uppercase(),
        _ => key.into(),
    }
}

// Option, Shift, Cmd glyphs in that order on macOS, Ctrl+Alt+Shift+P elsewhere.
pub fn format_binding(binding: &Binding, mac: bool) -> String {
    let key = key_label(&binding.key);
    if mac {
        let mut label = String::new();
        for (on, glyph) in [(binding.alt, "⌥"), (binding.shift, "⇧"), (binding.ctrl, "⌘")] {
            if on {
                label.push_str(glyph);
            }
        }
        return label + &key;
    }
    let mut parts: Vec<&str> = Vec::new();
    for (on, name) in [(binding.ctrl, "Ctrl"), (binding.alt, "Alt"), (binding.shift, "Shift")] {
        if on {
            parts.push(name);
        }
    }
    parts.push(&key);
    parts.join("+")
}

pub fn format(binding: &Binding) -> String {
    format_binding(binding, cfg!(target_os = "macos"))
}

// US layout unshifted/shifted pairs. macOS and Linux report Shift+. as `>`.
const SHIFTED: [(char, char); 21] = [
    ('1', '!'),
    ('2', '@'),
    ('3', '#'),
    ('4', '$'),
    ('5', '%'),
    ('6', '^'),
    ('7', '&'),
    ('8', '*'),
    ('9', '('),
    ('0', ')'),
    ('-', '_'),
    ('=', '+'),
    ('[', '{'),
    (']', '}'),
    ('\\', '|'),
    (';', ':'),
    ('\'', '"'),
    (',', '<'),
    ('.', '>'),
    ('/', '?'),
    ('`', '~'),
];

fn shifted(key: &str) -> Option<String> {
    let mut chars = key.chars();
    let (Some(c), None) = (chars.next(), chars.next()) else { return None };
    SHIFTED.iter().find(|(plain, _)| *plain == c).map(|(_, shifted)| shifted.to_string())
}

fn unshifted(key: &str) -> Option<String> {
    let mut chars = key.chars();
    let (Some(c), None) = (chars.next(), chars.next()) else { return None };
    SHIFTED.iter().find(|(_, shifted)| *shifted == c).map(|(plain, _)| plain.to_string())
}

// Maps stored key names like Enter, ArrowUp or F5 to GPUI's.
fn gpui_key(key: &str) -> Option<String> {
    let named = match key {
        "Enter" => "enter",
        "Tab" => "tab",
        " " => "space",
        "Escape" => "escape",
        "Backspace" => "backspace",
        "Delete" => "delete",
        "Insert" => "insert",
        "ArrowUp" => "up",
        "ArrowDown" => "down",
        "ArrowLeft" => "left",
        "ArrowRight" => "right",
        "Home" => "home",
        "End" => "end",
        "PageUp" => "pageup",
        "PageDown" => "pagedown",
        _ => "",
    };
    if !named.is_empty() {
        return Some(named.into());
    }
    if let Some(n) = key.strip_prefix('F').filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())) {
        return Some(format!("f{n}"));
    }
    (key.chars().count() == 1 && !key.chars().any(char::is_whitespace)).then(|| key.to_lowercase())
}

fn stored_key(key: &str) -> String {
    match key {
        "enter" => "Enter".into(),
        "tab" => "Tab".into(),
        "space" => " ".into(),
        "escape" => "Escape".into(),
        "backspace" => "Backspace".into(),
        "delete" => "Delete".into(),
        "insert" => "Insert".into(),
        "up" => "ArrowUp".into(),
        "down" => "ArrowDown".into(),
        "left" => "ArrowLeft".into(),
        "right" => "ArrowRight".into(),
        "home" => "Home".into(),
        "end" => "End".into(),
        "pageup" => "PageUp".into(),
        "pagedown" => "PageDown".into(),
        f if f.len() > 1 && f.starts_with('f') && f[1..].bytes().all(|b| b.is_ascii_digit()) => f.to_uppercase(),
        other => other.to_lowercase(),
    }
}

const MODIFIER_KEYS: [&str; 6] = ["shift", "control", "alt", "platform", "function", "cmd"];

// A shifted symbol is stored as its unshifted key plus Shift.
pub fn binding_from_keystroke(keystroke: &Keystroke) -> Option<Binding> {
    if keystroke.key.is_empty() || MODIFIER_KEYS.contains(&keystroke.key.as_str()) {
        return None;
    }
    let modifiers = keystroke.modifiers;
    let mut binding = Binding {
        key: stored_key(&keystroke.key),
        ctrl: modifiers.control || modifiers.platform,
        shift: modifiers.shift,
        alt: modifiers.alt,
    };
    if let Some(plain) = unshifted(&binding.key) {
        binding.key = plain;
        binding.shift = true;
    }
    Some(binding)
}

// Canonical keystroke last so menus and tooltips show it. A shifted symbol also matches its shifted character,
// `=` also matches `+` for the numpad and layouts with a + key, and on macOS `ctrl` also matches Ctrl.
pub fn keystrokes(binding: &Binding) -> Vec<String> {
    let Some(key) = gpui_key(&binding.key) else { return Vec::new() };
    let mut keys: Vec<(String, bool)> = Vec::new();
    match key.as_str() {
        "=" if !binding.shift => keys.push(("+".into(), false)),
        "+" if !binding.shift => keys.push(("=".into(), false)),
        _ => {}
    }
    if binding.shift
        && let Some(shifted) = shifted(&key)
    {
        keys.push((shifted, false));
    }
    keys.push((key, binding.shift));
    let mut prefixes: Vec<&str> = Vec::new();
    if binding.ctrl {
        prefixes.push("ctrl-");
        if cfg!(target_os = "macos") {
            prefixes.push("cmd-");
        }
    } else {
        prefixes.push("");
    }
    let alt = if binding.alt { "alt-" } else { "" };
    let mut out = Vec::new();
    for prefix in prefixes {
        for (key, shift) in &keys {
            let shift = if *shift { "shift-" } else { "" };
            out.push(format!("{prefix}{alt}{shift}{key}"));
        }
    }
    out
}

fn key_bindings(def: &ShortcutDef, binding: &Binding, cx: &App) -> Vec<KeyBinding> {
    let context = match def.scope {
        Scope::Global => None,
        Scope::Editor => KeyBindingContextPredicate::parse(EDITOR_CONTEXT).ok().map(Rc::new),
    };
    keystrokes(binding)
        .iter()
        .filter_map(|keys| KeyBinding::load(keys, def.action(), context.clone(), false, None, cx).ok())
        .collect()
}

// Every binding but the remappable ones. Captured in init, which must run after all other bindings.
struct BaseKeymap(Vec<KeyBinding>);

impl Global for BaseKeymap {}

pub fn init(cx: &mut App) {
    let base = cx.key_bindings().borrow().bindings().cloned().collect();
    cx.set_global(BaseKeymap(base));
    apply(cx);
    // Shift and a symbol is bound as the character the layout types.
    cx.on_keyboard_layout_change(apply).detach();
}

pub fn apply(cx: &mut App) {
    let base = cx.try_global::<BaseKeymap>().map(|base| base.0.clone()).unwrap_or_default();
    let overrides = parse_overrides(cx);
    let shortcuts: Vec<KeyBinding> =
        SHORTCUTS.iter().flat_map(|def| key_bindings(def, &effective_in(def, &overrides), cx)).collect();
    cx.set_global(ParsedOverrides(overrides));
    cx.clear_key_bindings();
    cx.bind_keys(base);
    cx.bind_keys(shortcuts);
    set_menus(cx);
}

#[cfg(test)]
mod tests;
