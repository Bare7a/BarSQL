use std::fs::File;
use std::io::Read;
use std::path::Path;

use serde::{Deserialize, Serialize};

const SNIFF_BYTES: u64 = 4096;
// Words a script starts with, then a space or ;. A CSV header has its delimiter or a line break there instead.
const SQL_STARTS: [&str; 27] = [
    "alter", "begin", "call", "comment", "commit", "copy", "create", "declare", "delete", "do", "drop", "exec",
    "execute", "go", "grant", "insert", "lock", "merge", "pragma", "replace", "select", "set", "start", "truncate",
    "update", "use", "with",
];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FileFormat {
    #[default]
    Csv,
    Json,
    Sql,
}

// By extension, else by the first few KB. A file that can't be read is CSV, whose preview then says why.
pub fn detect_format(path: &Path) -> FileFormat {
    let ext = path.extension().and_then(|ext| ext.to_str()).map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("csv" | "tsv" | "tab" | "psv") => return FileFormat::Csv,
        Some("json" | "jsonl" | "ndjson") => return FileFormat::Json,
        Some("sql") => return FileFormat::Sql,
        _ => {}
    }
    let mut head = Vec::new();
    match File::open(path).and_then(|file| file.take(SNIFF_BYTES).read_to_end(&mut head)) {
        Ok(_) => sniff_format(&head),
        Err(_) => FileFormat::Csv,
    }
}

pub fn sniff_format(head: &[u8]) -> FileFormat {
    let text = String::from_utf8_lossy(head);
    let text = text.trim_start_matches('\u{feff}').trim_start();
    if text.starts_with(['[', '{']) {
        return FileFormat::Json;
    }
    if text.starts_with("--") || text.starts_with("/*") {
        return FileFormat::Sql;
    }
    let word = text.split(|c: char| !c.is_ascii_alphabetic()).next().unwrap_or_default();
    let spaced = text[word.len()..].starts_with([' ', '\t', ';']);
    let keyword = spaced && SQL_STARTS.contains(&word.to_ascii_lowercase().as_str());
    if keyword && !looks_delimited(text) { FileFormat::Sql } else { FileFormat::Csv }
}

// A header of plain names that the next line splits into as many fields, like "Start Date,End Date".
fn looks_delimited(text: &str) -> bool {
    let mut lines = text.lines().filter(|line| !line.trim().is_empty());
    let Some(header) = lines.next() else { return false };
    let next = lines.next();
    [',', '\t', ';', '|'].into_iter().any(|delim| {
        let fields: Vec<&str> = header.split(delim).collect();
        fields.len() > 1
            && fields.iter().all(|f| !f.trim().is_empty() && !f.contains(['(', ')', '=', ';', '*', '\'']))
            && next.is_none_or(|line| line.split(delim).count() == fields.len())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_extension_decides_first() {
        let dir = tempfile::tempdir().unwrap();
        for (name, want) in [
            ("a.JSON", FileFormat::Json),
            ("a.jsonl", FileFormat::Json),
            ("a.ndjson", FileFormat::Json),
            ("a.csv", FileFormat::Csv),
            ("a.tsv", FileFormat::Csv),
            ("a.sql", FileFormat::Sql),
        ] {
            let path = dir.path().join(name);
            std::fs::write(&path, "[{\"looks\": \"like json\"}]").unwrap();
            assert_eq!(detect_format(&path), want, "{name}");
        }
        let txt = dir.path().join("rows.txt");
        std::fs::write(&txt, "{\"a\":1}\n").unwrap();
        assert_eq!(detect_format(&txt), FileFormat::Json, "a .txt is sniffed");
        assert_eq!(detect_format(&dir.path().join("missing.dat")), FileFormat::Csv);
    }

    #[test]
    fn content_decides_without_a_known_extension() {
        for (head, want) in [
            (&b"[{}]"[..], FileFormat::Json),
            (b"\xef\xbb\xbf  {\"a\":1}", FileFormat::Json),
            (b"-- seed\nINSERT INTO t VALUES (1);", FileFormat::Sql),
            (b"/* dump */", FileFormat::Sql),
            (b"\n  CREATE TABLE t (id int);", FileFormat::Sql),
            (b"insert into t values (1);", FileFormat::Sql),
            (b"select,count\n1,2\n", FileFormat::Csv),
            (b"comment\nfirst one\n", FileFormat::Csv),
            (b"COMMIT;", FileFormat::Sql),
            (b"name,age\nann,31\n", FileFormat::Csv),
            (b"", FileFormat::Csv),
        ] {
            assert_eq!(sniff_format(head), want, "{:?}", String::from_utf8_lossy(head));
        }
    }

    #[test]
    fn a_delimited_header_starting_with_a_keyword_is_csv() {
        for (head, want) in [
            (&b"Start Date,End Date\n2026-01-01,2026-02-01\n"[..], FileFormat::Csv),
            (b"comment\tauthor\nnice\tann\n", FileFormat::Csv),
            (b"comment;author\nnice;ann\n", FileFormat::Csv),
            (b"Start Date,End Date", FileFormat::Csv),
            (b"select a, b\nfrom t;\n", FileFormat::Sql),
            (b"select a,\n  b\nfrom t", FileFormat::Sql),
            (b"drop table a, b;\n", FileFormat::Sql),
            (b"use shop;\nselect 1;\n", FileFormat::Sql),
            (b"set a = 1, b = 2;\n", FileFormat::Sql),
        ] {
            assert_eq!(sniff_format(head), want, "{:?}", String::from_utf8_lossy(head));
        }
    }
}
