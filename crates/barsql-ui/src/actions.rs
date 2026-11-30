use std::rc::Rc;

use gpui_kit::component::GlobalState;
use gpui_kit::component::ThemeMode;
use gpui_kit::component::input::{Copy, Cut, Paste, Redo, SelectAll, Undo};
use gpui_kit::component::kbd::Kbd;
use gpui_kit::component::menu::AppMenuBar;
use gpui_kit::{
    Action, App, Entity, Global, KeyBinding, KeyBindingContextPredicate, KeybindingKeystroke, Keystroke, Menu,
    MenuItem, OsAction, SharedString, SystemMenuType, WeakEntity, Window, actions,
};

use crate::i18n::{I18n, t};
use crate::state::setting_bool;
use crate::theme::{MenuEntry, ThemeChoice};

actions!(
    barsql,
    [
        Quit,
        About,
        NewTab,
        CloseTab,
        ReopenClosedTab,
        QuickSearch,
        CommandPalette,
        EditTableStructure,
        NewTable,
        ThemeDark,
        ThemeLight,
        ThemeSystem,
        SelectTheme,
        CustomizeTheme,
        OpenThemesFolder,
        LanguageEn,
        LanguageDe,
        LanguageBg,
        LanguageEs,
        ZoomIn,
        ZoomOut,
        ResetZoom,
        IncreaseEditorFontSize,
        DecreaseEditorFontSize,
        ResetEditorFontSize,
        ToggleEnterAcceptsSuggestions,
        ToggleSidebar,
        ToggleJsonPanel,
        ToggleGridStripes,
        ToggleGridTypeColors,
        ToggleFullscreen,
        KeyboardTips,
        KeyboardShortcuts,
        RunSelection,
        RunAll,
        ExplainQuery,
        ExplainAnalyze,
        ShowAlgebra,
        OpenQueryBuilder,
        NextTab,
        PrevTab,
        FormatQuery,
        TriggerSuggest,
        SaveQuery,
        SaveQueryAs,
        RenameSavedQuery,
        BeginTransaction,
        CommitTransaction,
        RollbackTransaction,
        HideApp,
        HideOtherApps,
        ShowAllApps,
        MinimizeWindow,
        ZoomWindow,
        BringAllToFront,
    ]
);

// The theme lists' items. No keymap can name a theme, so it needs no JSON form.
#[derive(Clone, Debug, PartialEq, Action)]
#[action(namespace = barsql, no_json)]
pub struct SetTheme {
    pub name: SharedString,
}

// Quit isn't remappable. Remappable shortcuts and their menu accelerators come from `shortcuts`.
pub fn init(cx: &mut App) {
    cx.on_action(|_: &Quit, cx| crate::workspace::quit(cx));
    cx.on_action(|_: &HideApp, cx| cx.hide());
    cx.on_action(|_: &HideOtherApps, cx| cx.hide_other_apps());
    cx.on_action(|_: &ShowAllApps, cx| cx.unhide_other_apps());
    cx.on_action(|_: &BringAllToFront, cx| cx.activate(true));
    // Suggestions open with Ctrl+Space on every platform, macOS included.
    cx.bind_keys([os_binding("secondary-q", Quit, None, cx), KeyBinding::new("ctrl-space", TriggerSuggest, None)]);
    if cfg!(target_os = "macos") {
        cx.bind_keys([
            KeyBinding::new("cmd-h", HideApp, None),
            KeyBinding::new("alt-cmd-h", HideOtherApps, None),
            KeyBinding::new("cmd-m", MinimizeWindow, None),
            KeyBinding::new("ctrl-cmd-f", ToggleFullscreen, None),
        ]);
    }
}

// KeyBinding::new panics on `secondary-` (Cmd on macOS, Ctrl elsewhere), which a loaded binding resolves.
pub fn os_binding(keys: &str, action: impl Action, context: Option<&str>, cx: &App) -> KeyBinding {
    let context = context.map(|context| Rc::new(KeyBindingContextPredicate::parse(context).unwrap()));
    KeyBinding::load(keys, Box::new(action), context, false, None, cx).unwrap()
}

// Key glyphs on macOS, Ctrl+J style text elsewhere.
pub fn shortcut_label(action: &dyn Action, window: &Window) -> Option<String> {
    let binding = window.highest_precedence_binding_for_action(action)?;
    Some(keystroke_label(binding.keystrokes().first()?))
}

// The keys to press. Windows matches Shift and a symbol by the character typed, so Ctrl+Shift+. is bound as ctrl->.
pub fn keystroke_label(key: &KeybindingKeystroke) -> String {
    Kbd::format(&Keystroke { modifiers: *key.modifiers(), key: key.key().into(), key_char: None })
}

fn menu(name: impl Into<gpui_kit::SharedString>, items: Vec<MenuItem>) -> Menu {
    Menu { name: name.into(), items, disabled: false }
}

// In-window menu bars on Windows and Linux, reloaded by set_menus.
#[derive(Default)]
struct MenuBars(Vec<WeakEntity<AppMenuBar>>);

impl Global for MenuBars {}

pub fn register_menu_bar(bar: &Entity<AppMenuBar>, cx: &mut App) {
    cx.default_global::<MenuBars>().0.push(bar.downgrade());
}

// Rerun when the language or a checked item changes. GPUI Kit's AppMenuBar on Windows and Linux reads its own copy
// of the menus, so that copy is set too.
pub fn set_menus(cx: &mut App) {
    let owned = menus(cx).into_iter().map(Menu::owned).collect();
    GlobalState::global_mut(cx).set_app_menus(owned);
    let menus = menus(cx);
    cx.set_menus(menus);
    let bars = cx.try_global::<MenuBars>().map(|bars| bars.0.clone()).unwrap_or_default();
    for bar in bars.iter().filter_map(WeakEntity::upgrade) {
        bar.update(cx, |bar, cx| bar.reload(cx));
    }
}

// README screenshots show the Windows menus, even on macOS.
fn menus(cx: &App) -> Vec<Menu> {
    let mac = cfg!(target_os = "macos") && !crate::screenshots::windows_title_bar(cx);
    let mut file = vec![
        MenuItem::action(t(cx, "menu.newTab"), NewTab),
        MenuItem::action(t(cx, "menu.closeTab"), CloseTab),
        MenuItem::action(t(cx, "menu.reopenClosedTab"), ReopenClosedTab),
        MenuItem::separator(),
        MenuItem::action(t(cx, "menu.quickSearch"), QuickSearch),
    ];
    if !mac {
        file.extend([MenuItem::separator(), MenuItem::action(t(cx, "menu.exit"), Quit)]);
    }
    let edit = vec![
        MenuItem::os_action(t(cx, "menu.undo"), Undo, OsAction::Undo),
        MenuItem::os_action(t(cx, "menu.redo"), Redo, OsAction::Redo),
        MenuItem::separator(),
        MenuItem::os_action(t(cx, "menu.cut"), Cut, OsAction::Cut),
        MenuItem::os_action(t(cx, "menu.copy"), Copy, OsAction::Copy),
        MenuItem::os_action(t(cx, "menu.paste"), Paste, OsAction::Paste),
        MenuItem::os_action(t(cx, "menu.selectAll"), SelectAll, OsAction::SelectAll),
    ];
    let choice = crate::theme::choice(cx);
    let theme_list = |mode: ThemeMode, label: &str| {
        let items = crate::theme::menu_entries(mode, cx).into_iter().map(|entry| match entry {
            MenuEntry::Theme { name, checked } => MenuItem::action(name.clone(), SetTheme { name }).checked(checked),
            MenuEntry::Separator => MenuItem::separator(),
        });
        MenuItem::submenu(menu(t(cx, label), items.collect()))
    };
    let theme = menu(
        t(cx, "viewSections.theme"),
        vec![
            MenuItem::action(t(cx, "theme.dark"), ThemeDark).checked(choice == ThemeChoice::Dark),
            MenuItem::action(t(cx, "theme.light"), ThemeLight).checked(choice == ThemeChoice::Light),
            MenuItem::action(t(cx, "theme.system"), ThemeSystem).checked(choice == ThemeChoice::System),
            MenuItem::separator(),
            theme_list(ThemeMode::Dark, "theme.darkThemes"),
            theme_list(ThemeMode::Light, "theme.lightThemes"),
            MenuItem::separator(),
            MenuItem::action(t(cx, "theme.select"), SelectTheme),
            MenuItem::action(t(cx, "theme.customize"), CustomizeTheme),
            MenuItem::action(t(cx, "theme.openFolder"), OpenThemesFolder),
        ],
    );
    let lang = cx.global::<I18n>().lang();
    let language = menu(
        t(cx, "viewSections.language"),
        vec![
            MenuItem::action(t(cx, "language.en"), LanguageEn).checked(lang == "en"),
            MenuItem::action(t(cx, "language.de"), LanguageDe).checked(lang == "de"),
            MenuItem::action(t(cx, "language.bg"), LanguageBg).checked(lang == "bg"),
            MenuItem::action(t(cx, "language.es"), LanguageEs).checked(lang == "es"),
        ],
    );
    let (sidebar_open, json_open) =
        (setting_bool(cx, "barsql-sidebar-open", true), setting_bool(cx, "barsql-json-open", false));
    let stripes = setting_bool(cx, crate::grid::STRIPES_KEY, false);
    let type_colors = setting_bool(cx, crate::grid::TYPE_COLORS_KEY, false);
    let enter_accepts = crate::completion::enter_accepts_suggestions(cx);
    let view = vec![
        MenuItem::action(t(cx, "menu.commandPalette"), CommandPalette),
        MenuItem::separator(),
        MenuItem::submenu(theme),
        MenuItem::submenu(language),
        MenuItem::separator(),
        MenuItem::action(t(cx, "shortcuts.items.zoomIn"), ZoomIn),
        MenuItem::action(t(cx, "shortcuts.items.zoomOut"), ZoomOut),
        MenuItem::action(t(cx, "shortcuts.items.resetZoom"), ResetZoom),
        MenuItem::separator(),
        MenuItem::action(t(cx, "shortcuts.items.increaseEditorFontSize"), IncreaseEditorFontSize),
        MenuItem::action(t(cx, "shortcuts.items.decreaseEditorFontSize"), DecreaseEditorFontSize),
        MenuItem::action(t(cx, "editor.resetFontSize"), ResetEditorFontSize),
        MenuItem::action(t(cx, "menu.enterAcceptsSuggestions"), ToggleEnterAcceptsSuggestions).checked(enter_accepts),
        MenuItem::separator(),
        MenuItem::action(t(cx, "menu.toggleSidebar"), ToggleSidebar).checked(sidebar_open),
        MenuItem::action(t(cx, "menu.toggleJsonPanel"), ToggleJsonPanel).checked(json_open),
        MenuItem::action(t(cx, "menu.stripedRows"), ToggleGridStripes).checked(stripes),
        MenuItem::action(t(cx, "menu.typeColors"), ToggleGridTypeColors).checked(type_colors),
        MenuItem::separator(),
        MenuItem::action(t(cx, "menu.toggleFullscreen"), ToggleFullscreen),
    ];
    let help = vec![
        MenuItem::action(t(cx, "menu.keyboardTips"), KeyboardTips),
        MenuItem::action(t(cx, "menu.keyboardShortcuts"), KeyboardShortcuts),
        MenuItem::separator(),
        MenuItem::action(t(cx, "menu.about"), About),
    ];
    let mut menus = Vec::new();
    if mac {
        menus.push(menu(
            "BarSQL",
            vec![
                MenuItem::action(t(cx, "menu.about"), About),
                MenuItem::separator(),
                MenuItem::os_submenu(t(cx, "menu.services"), SystemMenuType::Services),
                MenuItem::separator(),
                MenuItem::action(t(cx, "menu.hideApp"), HideApp),
                MenuItem::action(t(cx, "menu.hideOthers"), HideOtherApps),
                MenuItem::action(t(cx, "menu.showAll"), ShowAllApps),
                MenuItem::separator(),
                MenuItem::action(t(cx, "menu.quitApp"), Quit),
            ],
        ));
    }
    menus.extend([menu(t(cx, "menu.file"), file), menu(t(cx, "menu.edit"), edit), menu(t(cx, "menu.view"), view)]);
    if mac {
        menus.push(menu(
            t(cx, "menu.window"),
            vec![
                MenuItem::action(t(cx, "menu.minimize"), MinimizeWindow),
                MenuItem::action(t(cx, "menu.zoom"), ZoomWindow),
                MenuItem::separator(),
                MenuItem::action(t(cx, "menu.bringAllToFront"), BringAllToFront),
            ],
        ));
    }
    menus.push(menu(t(cx, "menu.help"), help));
    menus
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use gpui_kit::{KeybindingKeystroke, Keystroke, Modifiers};

    #[test]
    fn a_shifted_symbol_shows_the_keys_pressed() {
        let key = KeybindingKeystroke::new(Keystroke::parse("ctrl->").unwrap(), Modifiers::control_shift(), ".".into());
        assert_eq!(super::keystroke_label(&key), "Ctrl+Shift+.");
    }
}
