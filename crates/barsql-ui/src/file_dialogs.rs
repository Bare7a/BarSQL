use std::future::Future;
use std::path::{Path, PathBuf};

use gpui_kit::{App, Task};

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

use crate::i18n::t_with;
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

// Uses rfd since GPUI's prompt has no filters or start folder. macOS panels have no filter menu, so filters
// are skipped there to keep every file pickable.
pub fn pick_sqlite_file(cx: &App) -> Task<Option<PathBuf>> {
    if let Some(stub) = stubbed(cx) {
        return stub;
    }
    let dialog = rfd::AsyncFileDialog::new().set_title("Select SQLite database");
    #[cfg(not(target_os = "macos"))]
    let dialog = dialog.add_filter("SQLite Database", &["db", "sqlite", "sqlite3"]).add_filter("All Files", &["*"]);
    run(dialog.pick_file(), cx)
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
    let dialog = rfd::AsyncFileDialog::new().set_title("Select SQLite extensions");
    #[cfg(not(target_os = "macos"))]
    let dialog =
        dialog.add_filter("SQLite extension", &[std::env::consts::DLL_EXTENSION]).add_filter("All Files", &["*"]);
    let pick = dialog.pick_files();
    cx.foreground_executor().spawn(async move {
        pick.await.unwrap_or_default().into_iter().map(|file| file.path().to_path_buf()).collect()
    })
}

// The dialog reads the format from the file, so one filter covers them all.
pub fn pick_import_file(cx: &App) -> Task<Option<PathBuf>> {
    if let Some(stub) = stubbed(cx) {
        return stub;
    }
    let dialog = rfd::AsyncFileDialog::new().set_title("Select file to import");
    #[cfg(not(target_os = "macos"))]
    let dialog = dialog
        .add_filter("Data files", &["csv", "tsv", "txt", "json", "jsonl", "ndjson", "sql"])
        .add_filter("All Files", &["*"]);
    run(dialog.pick_file(), cx)
}

pub fn pick_folder(title: &str, cx: &App) -> Task<Option<PathBuf>> {
    if let Some(stub) = stubbed(cx) {
        return stub;
    }
    run(rfd::AsyncFileDialog::new().set_title(title).pick_folder(), cx)
}

pub fn pick_save_path(file_name: &str, cx: &App) -> Task<Option<PathBuf>> {
    if let Some(stub) = stubbed(cx) {
        return stub;
    }
    let dialog = rfd::AsyncFileDialog::new().set_file_name(file_name);
    #[cfg(not(target_os = "macos"))]
    let dialog = match file_name.rsplit_once('.') {
        Some((_, ext)) => dialog.add_filter(format!("{} files", ext.to_uppercase()), &[ext]),
        None => dialog,
    }
    .add_filter("All Files", &["*"]);
    let pick = dialog.save_file();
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
