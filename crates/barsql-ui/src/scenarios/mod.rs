// Whole-window tests. `Driver` sends keys, clicks and menu actions to the window, on Env's SQLite database.
mod driver;

mod algebra;
mod connections;
mod editor;
#[cfg(feature = "e2e")]
mod engines;
mod import;
mod plans;
mod result_edits;
mod results;
mod schema;
mod shared_folders;
mod shell;
mod sidebar;
mod structure;
mod table_view;
mod themes;
