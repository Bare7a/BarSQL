use std::future::Future;
use std::path::{Path, PathBuf};

use gpui_kit::{App, SharedString, Task};

// The test platform can't open files, so tests read what would have opened here.
#[cfg(test)]
#[derive(Default)]
pub struct Opened(pub Vec<PathBuf>);

#[cfg(test)]
impl gpui_kit::Global for Opened {}

pub fn open_path(path: &Path, cx: &mut App) {
    #[cfg(test)]
    return cx.default_global::<Opened>().0.push(path.to_path_buf());
    #[cfg(not(test))]
    cx.open_with_system(path);
}

#[cfg(test)]
#[derive(Default)]
pub struct Revealed(pub Vec<PathBuf>);

#[cfg(test)]
impl gpui_kit::Global for Revealed {}

// Opens the file's folder with the file picked.
pub fn reveal_path(path: &Path, cx: &mut App) {
    #[cfg(test)]
    return cx.default_global::<Revealed>().0.push(path.to_path_buf());
    #[cfg(not(test))]
    cx.reveal_path(path);
}

use crate::i18n::{t, t_with};
use crate::toast;

// Tests answer the pickers themselves.
#[cfg(test)]
pub(crate) struct Stub(pub Option<PathBuf>);

#[cfg(test)]
impl gpui_kit::Global for Stub {}

#[cfg(test)]
fn stubbed(cx: &App) -> Option<Task<Option<PathBuf>>> {
    cx.try_global::<Stub>().map(|stub| Task::ready(stub.0.clone()))
}

#[cfg(not(test))]
fn stubbed(_: &App) -> Option<Task<Option<PathBuf>>> {
    None
}

#[derive(Clone, Copy)]
enum Picker<'a> {
    Sqlite,
    Extensions,
    Import,
    // The suggested file name, whose extension makes the first filter.
    Save(&'a str),
}

type Filter = (SharedString, Vec<String>);

// The title and filters a picker shows, All files last.
fn labels(picker: Picker, cx: &App) -> (Option<SharedString>, Vec<Filter>) {
    let exts = |list: &[&str]| list.iter().map(|ext| ext.to_string()).collect::<Vec<_>>();
    let (title, mut filters) = match picker {
        Picker::Sqlite => {
            (Some(t(cx, "dialog.pickSqlite")), vec![(t(cx, "dialog.sqliteFiles"), exts(&["db", "sqlite", "sqlite3"]))])
        }
        Picker::Extensions => (
            Some(t(cx, "dialog.pickExtensions")),
            vec![(t(cx, "dialog.extensionFiles"), exts(&[std::env::consts::DLL_EXTENSION]))],
        ),
        Picker::Import => (
            Some(t(cx, "dialog.pickImport")),
            vec![(t(cx, "dialog.dataFiles"), exts(&["csv", "tsv", "txt", "json", "jsonl", "ndjson", "sql"]))],
        ),
        Picker::Save(file_name) => {
            let typed = file_name.rsplit_once('.').map(|(_, ext)| {
                (t_with(cx, "dialog.typeFiles", &[("ext", &ext.to_uppercase())]), vec![ext.to_string()])
            });
            (None, typed.into_iter().collect())
        }
    };
    filters.push((t(cx, "dialog.allFiles"), exts(&["*"])));
    (title, filters)
}

// Uses rfd since GPUI's prompt has no filters or start folder. macOS panels have no filter menu, so filters
// are skipped there to keep every file pickable.
fn dialog(picker: Picker, cx: &App) -> rfd::AsyncFileDialog {
    let (title, filters) = labels(picker, cx);
    let mut dialog = rfd::AsyncFileDialog::new();
    if let Some(title) = title {
        dialog = dialog.set_title(title.to_string());
    }
    #[cfg(not(target_os = "macos"))]
    for (name, exts) in filters {
        dialog = dialog.add_filter(name.to_string(), &exts);
    }
    #[cfg(target_os = "macos")]
    let _ = filters;
    dialog
}

// Characters Windows refuses become _, and trailing dots and spaces go.
pub fn safe_stem(name: &str) -> String {
    let unsafe_char = |c: char| c.is_control() || r#"\/:*?"<>|"#.contains(c);
    let name: String = name.chars().map(|c| if unsafe_char(c) { '_' } else { c }).collect();
    name.trim().trim_end_matches('.').trim_end().to_string()
}

fn safe_file_name(file_name: &str) -> String {
    match file_name.rsplit_once('.') {
        Some((stem, ext)) => format!("{}.{}", safe_stem(stem), safe_stem(ext)),
        None => safe_stem(file_name),
    }
}

// The names the save picker suggested, for tests.
#[cfg(test)]
thread_local! {
    pub(crate) static SUGGESTED: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

pub fn pick_sqlite_file(cx: &App) -> Task<Option<PathBuf>> {
    if let Some(stub) = stubbed(cx) {
        return stub;
    }
    run(dialog(Picker::Sqlite, cx).pick_file(), cx)
}

// Keys and known_hosts live in ~/.ssh, where the picker starts.
pub fn pick_ssh_file(title: &str, cx: &App) -> Task<Option<PathBuf>> {
    if let Some(stub) = stubbed(cx) {
        return stub;
    }
    let mut dialog = rfd::AsyncFileDialog::new().set_title(title);
    if let Some(ssh) = dirs::home_dir().map(|home| home.join(".ssh")).filter(|dir| dir.is_dir()) {
        dialog = dialog.set_directory(ssh);
    }
    run(dialog.pick_file(), cx)
}

pub fn pick_extension_files(cx: &App) -> Task<Vec<PathBuf>> {
    if let Some(stub) = stubbed(cx) {
        return cx.foreground_executor().spawn(async move { stub.await.into_iter().collect() });
    }
    let pick = dialog(Picker::Extensions, cx).pick_files();
    cx.foreground_executor().spawn(async move {
        pick.await.unwrap_or_default().into_iter().map(|file| file.path().to_path_buf()).collect()
    })
}

// The dialog reads the format from the file, so one filter covers them all.
pub fn pick_import_file(cx: &App) -> Task<Option<PathBuf>> {
    if let Some(stub) = stubbed(cx) {
        return stub;
    }
    run(dialog(Picker::Import, cx).pick_file(), cx)
}

pub fn pick_folder(title: &str, cx: &App) -> Task<Option<PathBuf>> {
    if let Some(stub) = stubbed(cx) {
        return stub;
    }
    run(rfd::AsyncFileDialog::new().set_title(title).pick_folder(), cx)
}

pub fn pick_save_path(file_name: &str, cx: &App) -> Task<Option<PathBuf>> {
    let file_name = safe_file_name(file_name);
    #[cfg(test)]
    SUGGESTED.with_borrow_mut(|names| names.push(file_name.clone()));
    if let Some(stub) = stubbed(cx) {
        return stub;
    }
    let pick = dialog(Picker::Save(&file_name), cx).set_file_name(file_name.as_str()).save_file();
    cx.foreground_executor().spawn(async move { pick.await.map(|file| file.path().to_path_buf()) })
}

// Picked and dropped paths are kept as text, so one that isn't valid UTF-8 could never be found again. It gets a toast instead.
pub fn path_text(path: &Path, cx: &mut App) -> Option<String> {
    let text = path.to_str().map(str::to_string);
    if text.is_none() {
        toast::error(t_with(cx, "errors.pathNotText", &[("path", &path.display().to_string())]), cx);
    }
    text
}

// macOS panels must run on the main thread.
fn run(pick: impl Future<Output = Option<rfd::FileHandle>> + 'static, cx: &App) -> Task<Option<PathBuf>> {
    cx.foreground_executor().spawn(async move { pick.await.map(|file| file.path().to_path_buf()) })
}

#[cfg(test)]
mod picker_tests {
    use gpui_kit::TestAppContext;

    use super::{Picker, SUGGESTED, Stub, labels, pick_save_path};
    use crate::i18n::I18n;
    use crate::test_support::Env;

    #[gpui_kit::test]
    fn pickers_speak_the_ui_language(cx: &mut TestAppContext) {
        let _env = Env::new(cx);
        cx.update(|cx| cx.set_global(I18n::new("de")));
        let (title, filters) = cx.update(|cx| labels(Picker::Import, cx));
        assert_eq!(title.as_deref(), Some("Datei zum Importieren auswählen"));
        let names: Vec<String> = filters.iter().map(|(name, _)| name.to_string()).collect();
        assert_eq!(names, ["Datendateien", "Alle Dateien"]);
        let (title, filters) = cx.update(|cx| labels(Picker::Save("a.csv"), cx));
        assert_eq!(
            (title, filters[0].0.as_ref(), filters[0].1.clone()),
            (None, "CSV-Dateien", vec!["csv".to_string()])
        );
    }

    #[gpui_kit::test]
    fn every_saver_gets_a_name_windows_takes(cx: &mut TestAppContext) {
        let _env = Env::new(cx);
        cx.update(|cx| cx.set_global(Stub(None)));
        SUGGESTED.with_borrow_mut(Vec::clear);
        for name in ["a/b.svg", "q?", "notes. .sql", "plain.sql"] {
            drop(cx.update(|cx| pick_save_path(name, cx)));
        }
        assert_eq!(SUGGESTED.with_borrow(Vec::clone), ["a_b.svg", "q_", "notes.sql", "plain.sql"]);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    use gpui_kit::TestAppContext;

    use super::path_text;
    use crate::test_support::Env;

    #[gpui_kit::test]
    fn a_path_that_isnt_utf8_gets_a_toast_instead(cx: &mut TestAppContext) {
        let _env = Env::new(cx);
        let bad = Path::new(OsStr::from_bytes(b"/x/\xffapp.db"));
        let (good, refused) = cx.update(|cx| (path_text(Path::new("/x/app.db"), cx), path_text(bad, cx)));
        assert_eq!((good.as_deref(), refused), (Some("/x/app.db"), None));
        let toasts = cx.update(|cx| crate::toast::messages(cx));
        let said = "Can't use /x/\u{fffd}app.db: its path isn't valid UTF-8. Rename it and try again.";
        assert!(toasts.iter().any(|(_, text)| text == said), "{toasts:?}");
    }
}
