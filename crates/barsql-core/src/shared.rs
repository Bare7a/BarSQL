// Folders of `.sql` files, listed in the Saved panel beside the library.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::scope::same_connection;

// Its connections are kept per machine, as connection ids differ between machines.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SharedFolder {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub connections: Vec<String>,
}

impl SharedFolder {
    // Its name, with as many parents as it takes to tell it from the other `folders`, as in "app-repo/sql".
    pub fn label(&self, folders: &[SharedFolder]) -> String {
        let names = |folder: &SharedFolder| -> Vec<String> {
            let path = Path::new(&folder.path);
            path.ancestors().map_while(Path::file_name).map(|name| name.to_string_lossy().into()).collect()
        };
        let own = names(self);
        let others: Vec<_> = folders.iter().filter(|other| other.path != self.path).map(names).collect();
        match (1..=own.len()).find(|&depth| others.iter().all(|other| other.get(..depth) != Some(&own[..depth]))) {
            Some(depth) => own[..depth].iter().rev().map(String::as_str).collect::<Vec<_>>().join("/"),
            None => self.path.clone(),
        }
    }

    pub fn shows_on(&self, connection_id: &str) -> bool {
        self.connections.iter().any(|linked| same_connection(linked, connection_id))
    }
}

// `<folder id>:<path in the folder>`
pub fn query_id(folder_id: &str, file: &str) -> String {
    format!("{folder_id}:{file}")
}

pub fn split_query_id(id: &str) -> Option<(&str, &str)> {
    id.split_once(':').filter(|(folder, file)| !folder.is_empty() && !file.is_empty())
}

pub fn name_of(file: &str) -> String {
    match file.len().checked_sub(4) {
        Some(stem) if file.is_char_boundary(stem) && file[stem..].eq_ignore_ascii_case(".sql") => file[..stem].into(),
        _ => file.into(),
    }
}

// A `/` starts a subfolder, and what Windows can't store becomes `-`.
pub fn file_for(name: &str) -> Option<String> {
    let raw: Vec<&str> = name.split(['/', '\\']).collect();
    let (last, folders) = raw.split_last()?;
    let mut parts: Vec<String> = folders.iter().map(|part| clean_part(part)).filter(|part| !part.is_empty()).collect();
    let last = clean_part(&name_of(last.trim()));
    if last.is_empty() {
        return None;
    }
    parts.push(last);
    Some(format!("{}.sql", parts.join("/")))
}

fn clean_part(part: &str) -> String {
    let swapped: String =
        part.chars().map(|c| if c.is_control() || r#"<>:"|?*"#.contains(c) { '-' } else { c }).collect();
    // A leading dot would hide the file from the scan.
    let trimmed = swapped.trim().trim_start_matches('.').trim_end_matches(['.', ' ']);
    let stem = trimmed.split('.').next().unwrap_or_default().to_ascii_uppercase();
    let numbered = |prefix: &str| {
        stem.strip_prefix(prefix).is_some_and(|n| n.len() == 1 && n.as_bytes()[0].is_ascii_digit() && n != "0")
    };
    match matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL") || numbered("COM") || numbered("LPT") {
        true => format!("{trimmed}_"),
        false => trimmed.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_become_files_any_system_can_store() {
        let cases = [
            ("Monthly revenue", Some("Monthly revenue.sql")),
            ("reports/Churn by plan", Some("reports/Churn by plan.sql")),
            ("reports\\Churn", Some("reports/Churn.sql")),
            ("Top: 10 <users>?", Some("Top- 10 -users--.sql")),
            ("  padded name.  ", Some("padded name.sql")),
            ("already.sql", Some("already.sql")),
            ("UPPER.SQL", Some("UPPER.sql")),
            (".hidden", Some("hidden.sql")),
            ("../escape", Some("escape.sql")),
            ("a//b", Some("a/b.sql")),
            ("con", Some("con_.sql")),
            ("COM1.backup", Some("COM1.backup_.sql")),
            ("COM0", Some("COM0.sql")),
            ("Control\u{7}char", Some("Control-char.sql")),
            ("Ünïcödé", Some("Ünïcödé.sql")),
            ("", None),
            ("  /  ", None),
            ("..", None),
            (".sql", None),
        ];
        for (name, file) in cases {
            assert_eq!(file_for(name).as_deref(), file, "{name:?}");
        }
    }

    #[test]
    fn ids_hold_the_folder_and_the_file() {
        let id = query_id("f1", "reports/Churn.sql");
        assert_eq!(split_query_id(&id), Some(("f1", "reports/Churn.sql")));
        assert_eq!(split_query_id("1b4e28ba-2fa1-11d2-883f-0016d3cca427"), None, "a library id has no colon");
        assert_eq!(split_query_id(":x.sql"), None);
        assert_eq!(name_of("reports/Churn.SQL"), "reports/Churn");
        assert_eq!(name_of("notes.txt"), "notes.txt");
        assert_eq!(name_of("ü"), "ü");
    }

    #[test]
    fn labels_add_parents_only_to_tell_folders_apart() {
        let folder = |path: &str| SharedFolder { path: path.into(), ..Default::default() };
        let folders =
            [folder("/code/app/sql"), folder("/code/reports/sql"), folder("/code/app"), folder("/sql"), folder("/")];
        let labels: Vec<String> = folders.iter().map(|folder| folder.label(&folders)).collect();
        assert_eq!(labels, ["app/sql", "reports/sql", "app", "/sql", "/"]);
        assert_eq!(folder("/code/app/sql").label(&[]), "sql");
        let linked = SharedFolder { connections: vec!["c1".into()], ..folder("/x") };
        assert!(linked.shows_on("c1") && linked.shows_on("c1/analytics") && !linked.shows_on("c2"));
    }
}
