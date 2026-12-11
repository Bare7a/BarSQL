use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

use barsql_core::DriverType;
use barsql_sql::dml::sql_type_for;
use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::value::RawValue;

use crate::csv::Source;
use crate::csv_import::{
    INFER_BOOL, INFER_DATE, INFER_FLOAT, INFER_INT, INFER_JSON, INFER_TEXT, INFER_TIMESTAMP, ImportPreview,
    MAX_ROW_COUNT_BYTES, PREVIEW_ROW_LIMIT, open_error, unique_column_names,
};
use crate::time_layouts::{matches_date, matches_timestamp};

// Files too big to read twice take their columns from this many rows.
pub const SAMPLE_ROWS: usize = 1000;
// A row this big means the JSON broke and swallowed the rest of the file.
const MAX_RECORD_BYTES: usize = if cfg!(test) { 1024 } else { 64 << 20 };
const CHUNK: usize = 64 * 1024;
const NOT_UTF8: &str = "the file isn't UTF-8 text. Save it as UTF-8 and import it again.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum JsonShape {
    Array,
    Lines,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JsonError {
    // That record is left out and the reading goes on.
    Row(String),
    // Nothing after this point can be read.
    Fatal(String),
}

impl JsonError {
    pub fn message(&self) -> &str {
        match self {
            Self::Row(message) | Self::Fatal(message) => message,
        }
    }
}

// Fields in file order, a repeated key each time it appears.
pub struct JsonRecord<'a> {
    pub line: u64,
    pub fields: Vec<(Cow<'a, str>, &'a RawValue)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JsonCell<'a> {
    Null,
    Bool(bool),
    // As written, so no digit is lost.
    Number(&'a str),
    Text(Cow<'a, str>),
    // An object or array, as written.
    Json(&'a str),
}

pub fn json_cell(raw: &RawValue) -> JsonCell<'_> {
    let text = raw.get();
    match text.as_bytes().first() {
        Some(b'n') => JsonCell::Null,
        Some(b't') => JsonCell::Bool(true),
        Some(b'f') => JsonCell::Bool(false),
        Some(b'"') if !text.contains('\\') => JsonCell::Text(Cow::Borrowed(&text[1..text.len() - 1])),
        Some(b'"') => JsonCell::Text(Cow::Owned(
            serde_json::from_str(text).unwrap_or_else(|_| unescape_lossy(&text[1..text.len() - 1])),
        )),
        Some(b'{' | b'[') => JsonCell::Json(text),
        _ => JsonCell::Number(text),
    }
}

// For what serde_json refuses: a lone surrogate escape becomes U+FFFD.
fn unescape_lossy(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    let mut units: Vec<u16> = Vec::new();
    let mut chars = body.chars();
    while let Some(c) = chars.next() {
        let escaped = if c == '\\' { chars.next() } else { None };
        if escaped == Some('u') {
            let hex: String = chars.by_ref().take(4).collect();
            units.push(u16::from_str_radix(&hex, 16).unwrap_or(0xfffd));
            continue;
        }
        out.extend(char::decode_utf16(units.drain(..)).map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER)));
        out.push(match escaped {
            None => c,
            Some('b') => '\u{8}',
            Some('f') => '\u{c}',
            Some('n') => '\n',
            Some('r') => '\r',
            Some('t') => '\t',
            Some(other) => other,
        });
    }
    out.extend(char::decode_utf16(units).map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER)));
    out
}

// Reads one record at a time, from a top-level array or from JSON Lines.
pub struct JsonReader<R> {
    src: Source<R>,
    shape: JsonShape,
    // JSON Lines takes a record per line, unless its first record spans lines as pretty-printed ones do.
    by_line: bool,
    line: u64,
    ended: bool,
    buf: Vec<u8>,
}

impl<R: Read> JsonReader<R> {
    pub fn new(inner: R) -> Result<Self, String> {
        let mut src = Source::new(inner);
        let head = src.peek(3).map_err(|e| e.to_string())?;
        if head.starts_with(b"\xff\xfe") || head.starts_with(b"\xfe\xff") {
            return Err(NOT_UTF8.into());
        }
        if head == b"\xef\xbb\xbf" {
            src.discard(3);
        }
        let mut reader = Self { src, shape: JsonShape::Lines, by_line: false, line: 1, ended: false, buf: Vec::new() };
        match reader.skip_space().map_err(|e| e.to_string())? {
            None => return Err("the file is empty".into()),
            Some(b'[') => {
                reader.src.discard(1);
                reader.shape = JsonShape::Array;
            }
            Some(b'{') => reader.by_line = reader.first_line_holds_a_record().map_err(|e| e.to_string())?,
            Some(_) => {
                let head = reader.src.peek(4).map_err(|e| e.to_string())?;
                let first = String::from_utf8_lossy(head).chars().next().unwrap_or('?');
                return Err(format!("the file isn't JSON: it starts with {first}"));
            }
        }
        Ok(reader)
    }

    pub fn shape(&self) -> JsonShape {
        self.shape
    }

    pub fn bytes_read(&self) -> u64 {
        self.src.bytes_read()
    }

    pub fn read(&mut self) -> Result<Option<JsonRecord<'_>>, JsonError> {
        let Some(line) = self.next_record()? else { return Ok(None) };
        match serde_json::from_slice::<Fields<'_>>(&self.buf) {
            Ok(Fields(fields)) => Ok(Some(JsonRecord { line, fields })),
            Err(err) => Err(JsonError::Row(error_at(line, &err))),
        }
    }

    // Fills buf with the next record and gives the line it starts on.
    fn next_record(&mut self) -> Result<Option<u64>, JsonError> {
        if self.ended {
            return Ok(None);
        }
        loop {
            let next = self.skip_space().map_err(fatal)?;
            match (self.shape, next) {
                (JsonShape::Array, None) => {
                    self.ended = true;
                    return Err(JsonError::Row("the file ends before the JSON array's closing ]".into()));
                }
                (JsonShape::Lines, None) => return Ok(None),
                // Extra and trailing commas are let off.
                (JsonShape::Array, Some(b',')) => self.src.discard(1),
                (JsonShape::Array, Some(b']')) => {
                    self.src.discard(1);
                    self.ended = true;
                    return match self.skip_space().map_err(fatal)? {
                        Some(_) => {
                            Err(JsonError::Row(format!("line {}: text after the JSON array's closing ]", self.line)))
                        }
                        None => Ok(None),
                    };
                }
                (JsonShape::Lines, Some(_)) if self.by_line => return self.take_line().map(Some),
                (_, Some(_)) => return self.take_value().map(Some),
            }
        }
    }

    fn take_line(&mut self) -> Result<u64, JsonError> {
        let start = self.line;
        self.buf.clear();
        loop {
            let chunk = self.src.peek(CHUNK).map_err(fatal)?;
            if chunk.is_empty() {
                break;
            }
            let newline = chunk.iter().position(|&b| b == b'\n');
            let taken = newline.map_or(chunk.len(), |end| end + 1);
            self.buf.extend_from_slice(&chunk[..taken]);
            self.src.discard(taken);
            if self.buf.len() > MAX_RECORD_BYTES {
                return Err(runaway(start));
            }
            if newline.is_some() {
                self.line += 1;
                break;
            }
        }
        while self.buf.last().is_some_and(|b| matches!(b, b'\n' | b'\r')) {
            self.buf.pop();
        }
        Ok(start)
    }

    // A value cut off by the end of the file still comes back, for its parse error to name.
    fn take_value(&mut self) -> Result<u64, JsonError> {
        let start = self.line;
        self.buf.clear();
        let mut scan = Scan::default();
        loop {
            let chunk = self.src.peek(CHUNK).map_err(fatal)?;
            if chunk.is_empty() {
                self.ended = true;
                return Ok(start);
            }
            let end = scan.end(chunk);
            let taken = end.unwrap_or(chunk.len());
            self.line += newlines(&chunk[..taken]);
            self.buf.extend_from_slice(&chunk[..taken]);
            self.src.discard(taken);
            if self.buf.len() > MAX_RECORD_BYTES {
                return Err(runaway(start));
            }
            if end.is_some() {
                return Ok(start);
            }
        }
    }

    // The next byte that isn't JSON whitespace, left unread.
    fn skip_space(&mut self) -> io::Result<Option<u8>> {
        loop {
            let chunk = self.src.peek(CHUNK)?;
            if chunk.is_empty() {
                return Ok(None);
            }
            let found = chunk.iter().position(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'));
            let skipped = found.unwrap_or(chunk.len());
            let next = found.map(|ix| chunk[ix]);
            self.line += newlines(&chunk[..skipped]);
            self.src.discard(skipped);
            if next.is_some() {
                return Ok(next);
            }
        }
    }

    // A first line that's cut off mid-value means the records span lines.
    fn first_line_holds_a_record(&mut self) -> io::Result<bool> {
        let mut want = CHUNK;
        loop {
            let head = self.src.peek(want)?;
            let line = match head.iter().position(|&b| b == b'\n') {
                Some(end) => &head[..end],
                None if head.len() < want || want >= MAX_RECORD_BYTES => head,
                None => {
                    want *= 2;
                    continue;
                }
            };
            return Ok(!serde_json::from_slice::<de::IgnoredAny>(line).is_err_and(|e| e.is_eof()));
        }
    }
}

// Where a top-level value ends: its closing bracket or quote, or for a bare number or word, the next separator.
#[derive(Default)]
struct Scan {
    started: bool,
    bare: bool,
    depth: usize,
    in_string: bool,
    escaped: bool,
}

impl Scan {
    fn end(&mut self, chunk: &[u8]) -> Option<usize> {
        for (i, &b) in chunk.iter().enumerate() {
            if !self.started {
                self.started = true;
                match b {
                    b'"' => self.in_string = true,
                    b'{' | b'[' => self.depth = 1,
                    _ => self.bare = true,
                }
                continue;
            }
            if self.in_string {
                if self.escaped {
                    self.escaped = false;
                } else if b == b'\\' {
                    self.escaped = true;
                } else if b == b'"' {
                    self.in_string = false;
                    if self.depth == 0 {
                        return Some(i + 1);
                    }
                }
            } else if self.bare {
                if matches!(b, b',' | b']' | b'}' | b' ' | b'\t' | b'\r' | b'\n') {
                    return Some(i);
                }
            } else {
                match b {
                    b'"' => self.in_string = true,
                    b'{' | b'[' => self.depth += 1,
                    b'}' | b']' => {
                        self.depth -= 1;
                        if self.depth == 0 {
                            return Some(i + 1);
                        }
                    }
                    _ => {}
                }
            }
        }
        None
    }
}

fn newlines(bytes: &[u8]) -> u64 {
    bytes.iter().filter(|&&b| b == b'\n').count() as u64
}

fn fatal(err: io::Error) -> JsonError {
    JsonError::Fatal(err.to_string())
}

fn runaway(start: u64) -> JsonError {
    JsonError::Fatal(format!(
        "line {start}: a row runs past {} MB, so the JSON is probably broken there",
        MAX_RECORD_BYTES >> 20
    ))
}

// serde_json counts lines from the record's start, so they move to the file's.
fn error_at(start: u64, err: &serde_json::Error) -> String {
    let text = err.to_string();
    let message = text.rfind(" at line ").map_or(text.as_str(), |ix| &text[..ix]);
    let line = start + (err.line() as u64).saturating_sub(1);
    format!("line {line}: {message}")
}

struct Fields<'a>(Vec<(Cow<'a, str>, &'a RawValue)>);

impl<'de> Deserialize<'de> for Fields<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Object;
        impl<'de> Visitor<'de> for Object {
            type Value = Fields<'de>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object")
            }

            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
                let mut fields = Vec::with_capacity(map.size_hint().unwrap_or(0));
                while let Some(Key(key)) = map.next_key()? {
                    fields.push((key, map.next_value()?));
                }
                Ok(Fields(fields))
            }
        }
        deserializer.deserialize_map(Object)
    }
}

// Borrowed unless the key has escapes.
struct Key<'a>(Cow<'a, str>);

impl<'de> Deserialize<'de> for Key<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Name;
        impl<'de> Visitor<'de> for Name {
            type Value = Key<'de>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a key")
            }

            fn visit_borrowed_str<E: de::Error>(self, v: &'de str) -> Result<Self::Value, E> {
                Ok(Key(Cow::Borrowed(v)))
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(Key(Cow::Owned(v.to_string())))
            }

            fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(Key(Cow::Owned(v)))
            }
        }
        deserializer.deserialize_str(Name)
    }
}

#[derive(Clone, Copy)]
struct Kinds {
    int: bool,
    float: bool,
    boolean: bool,
    json: bool,
    text: bool,
    // Over the strings that aren't blank.
    all_dates: bool,
    all_timestamps: bool,
}

impl Default for Kinds {
    fn default() -> Self {
        Self {
            int: false,
            float: false,
            boolean: false,
            json: false,
            text: false,
            all_dates: true,
            all_timestamps: true,
        }
    }
}

impl Kinds {
    fn add(&mut self, cell: &JsonCell<'_>) {
        match cell {
            JsonCell::Null => {}
            JsonCell::Bool(_) => self.boolean = true,
            JsonCell::Number(n) if is_integer(n) => self.int = true,
            JsonCell::Number(_) => self.float = true,
            JsonCell::Json(_) => self.json = true,
            JsonCell::Text(s) => {
                let s = s.trim();
                if !s.is_empty() {
                    self.text = true;
                    self.all_dates &= matches_date(s);
                    self.all_timestamps &= matches_timestamp(s);
                }
            }
        }
    }

    // A string never reads as a number, so "007" stays text.
    fn inferred(&self) -> &'static str {
        let numbers = self.int || self.float;
        match (self.json, numbers, self.boolean, self.text) {
            (true, ..) => INFER_JSON,
            (false, true, false, false) if self.float => INFER_FLOAT,
            (false, true, false, false) => INFER_INT,
            (false, false, true, false) => INFER_BOOL,
            (false, false, false, true) if self.all_dates => INFER_DATE,
            (false, false, false, true) if self.all_timestamps => INFER_TIMESTAMP,
            _ => INFER_TEXT,
        }
    }
}

// Whole numbers that fit an i64, as CSV infers them.
fn is_integer(n: &str) -> bool {
    !n.contains(['.', 'e', 'E']) && n.parse::<i64>().is_ok()
}

// Nested values go on one line.
fn shown(cell: &JsonCell<'_>) -> String {
    match cell {
        JsonCell::Null => String::new(),
        JsonCell::Bool(b) => b.to_string(),
        JsonCell::Number(n) => n.to_string(),
        JsonCell::Text(s) => s.to_string(),
        JsonCell::Json(raw) => {
            serde_json::from_str::<serde_json::Value>(raw).map_or_else(|_| raw.to_string(), |value| value.to_string())
        }
    }
}

pub fn preview_json(path: &Path, driver: &DriverType) -> Result<ImportPreview, String> {
    if path.as_os_str().is_empty() {
        return Err("no file selected".into());
    }
    let file = File::open(path).map_err(|e| open_error(path, &e))?;
    let total_bytes = file.metadata().map(|m| m.len()).unwrap_or(0);
    let mut reader = JsonReader::new(file)?;
    let mut preview = scan_preview(&mut reader, total_bytes <= MAX_ROW_COUNT_BYTES, driver)?;
    preview.total_bytes = total_bytes;
    Ok(preview)
}

// Reads every row when `whole`, else the first SAMPLE_ROWS.
fn scan_preview<R: Read>(
    reader: &mut JsonReader<R>,
    whole: bool,
    driver: &DriverType,
) -> Result<ImportPreview, String> {
    let mut keys: Vec<String> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    let mut kinds: Vec<Kinds> = Vec::new();
    let mut rows: Vec<Vec<String>> = Vec::new();
    let (mut good, mut truncated, mut first_error) = (0u64, false, None);
    loop {
        if !whole && good as usize >= SAMPLE_ROWS {
            truncated |= !matches!(reader.read(), Ok(None));
            break;
        }
        match reader.read() {
            Ok(Some(record)) => {
                good += 1;
                let mut row = (rows.len() < PREVIEW_ROW_LIMIT).then(Vec::new);
                truncated |= row.is_none();
                for (key, raw) in &record.fields {
                    let ix = match index.get(key.as_ref()) {
                        Some(&ix) => ix,
                        None => {
                            index.insert(key.to_string(), keys.len());
                            keys.push(key.to_string());
                            kinds.push(Kinds::default());
                            keys.len() - 1
                        }
                    };
                    let cell = json_cell(raw);
                    kinds[ix].add(&cell);
                    if let Some(row) = row.as_mut() {
                        if row.len() <= ix {
                            row.resize(ix + 1, String::new());
                        }
                        row[ix] = shown(&cell);
                    }
                }
                rows.extend(row);
            }
            Ok(None) => break,
            Err(JsonError::Row(error)) => {
                first_error.get_or_insert(error);
            }
            Err(JsonError::Fatal(error)) => return Err(error),
        }
    }
    if good == 0 {
        return Err(first_error.unwrap_or_else(|| "the file has no rows".into()));
    }
    if keys.is_empty() {
        return Err("the file has no columns".into());
    }
    for row in &mut rows {
        row.resize(keys.len(), String::new());
    }
    let inferred: Vec<String> = kinds.iter().map(|kinds| kinds.inferred().to_string()).collect();
    let sql_types = inferred.iter().map(|t| sql_type_for(driver, t).to_string()).collect();
    Ok(ImportPreview {
        columns: unique_column_names(&keys),
        rows,
        inferred_types: inferred,
        sql_types,
        truncated,
        total_rows: if whole { good } else { 0 },
        json_shape: Some(reader.shape()),
        keys,
        sampled: !whole,
        ..Default::default()
    })
}

// Rows that read. 0 when the file is too big to read twice or breaks off.
// Always rewinds the file.
pub fn count_json_rows(file: &mut File, total_bytes: u64) -> u64 {
    let counted = (|| {
        if total_bytes > MAX_ROW_COUNT_BYTES {
            return None;
        }
        file.seek(SeekFrom::Start(0)).ok()?;
        let mut reader = JsonReader::new(&mut *file).ok()?;
        let mut rows = 0;
        loop {
            match reader.read() {
                Ok(Some(_)) => rows += 1,
                Ok(None) => return Some(rows),
                Err(JsonError::Row(_)) => {}
                Err(JsonError::Fatal(_)) => return None,
            }
        }
    })();
    let _ = file.seek(SeekFrom::Start(0));
    counted.unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(input: &str) -> Vec<String> {
        let mut reader = JsonReader::new(input.as_bytes()).unwrap();
        let mut out = Vec::new();
        loop {
            match reader.read() {
                Ok(Some(record)) => {
                    let fields: Vec<String> = record.fields.iter().map(|(k, v)| format!("{k}={}", v.get())).collect();
                    out.push(format!("{}: {}", record.line, fields.join(" ")));
                }
                Ok(None) => return out,
                Err(JsonError::Row(error)) => out.push(format!("skip {error}")),
                Err(JsonError::Fatal(error)) => {
                    out.push(format!("stop {error}"));
                    return out;
                }
            }
        }
    }

    fn shape(input: &str) -> JsonShape {
        JsonReader::new(input.as_bytes()).unwrap().shape()
    }

    #[test]
    fn reads_an_array_of_objects() {
        let input = "[{\"a\":1,\"b\":\"x\"},\n {\"a\":2}]";
        assert_eq!(shown(input), ["1: a=1 b=\"x\"", "2: a=2"]);
        assert_eq!(shape(input), JsonShape::Array);
        assert_eq!(shown("[]"), Vec::<String>::new());
        assert_eq!(shown("[{\"a\":1},]"), ["1: a=1"], "a trailing comma is let off");
    }

    #[test]
    fn reads_json_lines_and_skips_blank_lines() {
        let input = "{\"a\":1}\n\n  {\"a\":2}\r\n";
        assert_eq!(shown(input), ["1: a=1", "3: a=2"]);
        assert_eq!(shape(input), JsonShape::Lines);
    }

    // What jq prints: whole objects back to back, each over several lines.
    #[test]
    fn reads_pretty_printed_objects_back_to_back() {
        assert_eq!(shown("{\n  \"a\": 1\n}\n{\n  \"a\": 2\n}\n"), ["1: a=1", "4: a=2"]);
        assert_eq!(shown("{\"a\":\n1}"), ["1: a=1"]);
    }

    #[test]
    fn strips_a_bom() {
        assert_eq!(shown("\u{feff}[{\"a\":1}]"), ["1: a=1"]);
        assert_eq!(shown("\u{feff}{\"a\":1}"), ["1: a=1"]);
    }

    #[test]
    fn a_bad_row_is_skipped_and_the_rest_still_read() {
        assert_eq!(shown("[{\"a\":1},\n{\"a\":tru},\n{\"a\":3}]"), ["1: a=1", "skip line 2: expected ident", "3: a=3"]);
        assert_eq!(shown("{\"a\":1}\n{\"a\":}\n{\"a\":3}\n"), ["1: a=1", "skip line 2: expected value", "3: a=3"]);
    }

    #[test]
    fn a_cut_off_line_in_json_lines_loses_only_that_line() {
        assert_eq!(
            shown("{\"a\":1}\n{\"a\":2\n{\"a\":3}\n"),
            ["1: a=1", "skip line 2: EOF while parsing an object", "3: a=3"]
        );
    }

    #[test]
    fn a_row_that_isnt_an_object_is_skipped() {
        assert_eq!(
            shown("[{\"a\":1}, 5, \"x\", [1], null]"),
            [
                "1: a=1",
                "skip line 1: invalid type: integer `5`, expected a JSON object",
                "skip line 1: invalid type: string \"x\", expected a JSON object",
                "skip line 1: invalid type: sequence, expected a JSON object",
                "skip line 1: invalid type: null, expected a JSON object",
            ]
        );
    }

    #[test]
    fn an_array_the_file_never_closes_is_reported_once_at_the_end() {
        assert_eq!(
            shown("[{\"a\":1},\n{\"a\":2}\n"),
            ["1: a=1", "2: a=2", "skip the file ends before the JSON array's closing ]"]
        );
        assert_eq!(shown("[{\"a\":1},{\"a\":"), ["1: a=1", "skip line 1: EOF while parsing a value"]);
    }

    #[test]
    fn text_after_the_array_is_reported() {
        assert_eq!(shown("[{\"a\":1}]\nx"), ["1: a=1", "skip line 2: text after the JSON array's closing ]"]);
        assert_eq!(shown("[{\"a\":1}]\n\n"), ["1: a=1"]);
    }

    #[test]
    fn a_row_that_never_ends_stops_the_read() {
        let input = format!("[{{\"a\":1}},\n{{\"a\":\"{}", "x".repeat(MAX_RECORD_BYTES + 10));
        let got = shown(&input);
        assert_eq!(got[0], "1: a=1");
        assert!(got[1].starts_with("stop line 2: a row runs past"), "{got:?}");
    }

    #[test]
    fn values_keep_their_text() {
        assert_eq!(
            shown("[{\"n\":12345678901234567890123,\"f\":0.10,\"e\":-1E+3,\"o\":{\"k\": [1, 2]}}]"),
            ["1: n=12345678901234567890123 f=0.10 e=-1E+3 o={\"k\": [1, 2]}"]
        );
    }

    #[test]
    fn repeated_keys_are_all_kept_in_order() {
        assert_eq!(shown("{\"a\":1,\"a\":2}"), ["1: a=1 a=2"]);
    }

    #[test]
    fn cells_by_kind() {
        let raw = |s: &str| serde_json::from_str::<Box<RawValue>>(s).unwrap();
        assert_eq!(json_cell(&raw("null")), JsonCell::Null);
        assert_eq!(json_cell(&raw("true")), JsonCell::Bool(true));
        assert_eq!(json_cell(&raw("false")), JsonCell::Bool(false));
        assert_eq!(json_cell(&raw("-1.50")), JsonCell::Number("-1.50"));
        assert_eq!(json_cell(&raw(r#""a\"b\\cé""#)), JsonCell::Text("a\"b\\c\u{e9}".into()));
        assert!(matches!(json_cell(&raw(r#""plain""#)), JsonCell::Text(Cow::Borrowed("plain"))));
        assert_eq!(json_cell(&raw("[1, {\"a\": null}]")), JsonCell::Json("[1, {\"a\": null}]"));
    }

    #[test]
    fn a_lone_surrogate_becomes_a_replacement_character() {
        let raw = |s: &str| serde_json::from_str::<Box<RawValue>>(s).unwrap();
        let text = |s: &str| match json_cell(&raw(s)) {
            JsonCell::Text(text) => text.into_owned(),
            other => panic!("{other:?}"),
        };
        assert_eq!(text(r#""a\ud800b""#), "a\u{fffd}b");
        assert_eq!(text(r#""\udc00\t\u00e9\ud83d\ude00\"\/""#), "\u{fffd}\t\u{e9}\u{1f600}\"/");
        assert_eq!(text(r#""x\ud83d""#), "x\u{fffd}");
        assert_eq!(shown("{\"a\":\"\\ud800\"}"), ["1: a=\"\\ud800\""]);
    }

    #[test]
    fn files_that_arent_json_are_refused() {
        let error = |input: &[u8]| JsonReader::new(input).err().unwrap_or_default();
        assert_eq!(error(b"name,age\n"), "the file isn't JSON: it starts with n");
        assert_eq!(error(b" \n "), "the file is empty");
        assert_eq!(error(b"\xff\xfe[\x00"), "the file isn't UTF-8 text. Save it as UTF-8 and import it again.");
    }

    fn preview(content: &str) -> Result<ImportPreview, String> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rows.json");
        std::fs::write(&path, content).unwrap();
        preview_json(&path, &DriverType::Postgres)
    }

    #[test]
    fn previews_keys_in_the_order_they_first_appear() {
        let content = "{\"id\":1,\"name\":\"ann\"}\n\
                       {\"id\":2,\"tags\":[\"x\"],\"when\":\"2026-01-02\"}\n\
                       {\"id\":3,\"score\":1.5,\"ok\":true,\"when\":\"2026-02-03\",\"name\":null}\n";
        let preview = preview(content).unwrap();
        assert_eq!(preview.columns, ["id", "name", "tags", "when", "score", "ok"]);
        assert_eq!(preview.keys, preview.columns);
        assert_eq!(preview.inferred_types, ["int", "text", "json", "date", "float", "bool"]);
        assert_eq!(preview.sql_types, ["bigint", "text", "jsonb", "date", "double precision", "boolean"]);
        assert_eq!(
            preview.rows,
            [
                vec!["1", "ann", "", "", "", ""],
                vec!["2", "", "[\"x\"]", "2026-01-02", "", ""],
                vec!["3", "", "", "2026-02-03", "1.5", "true"],
            ]
        );
        assert_eq!((preview.json_shape, preview.total_rows, preview.truncated), (Some(JsonShape::Lines), 3, false));
        assert!(!preview.sampled);
    }

    #[test]
    fn inferred_types_follow_the_json_kinds() {
        let types = |rows: &str| preview(rows).unwrap().inferred_types;
        assert_eq!(types(r#"[{"zip":"007","n":"1","b":"true"}]"#), ["text", "text", "text"], "strings stay strings");
        assert_eq!(types(r#"[{"a":1,"b":{"x":1}},{"a":"x","b":2}]"#), ["text", "json"]);
        assert_eq!(types(r#"[{"a":1,"b":true},{"a":2.5,"b":null}]"#), ["float", "bool"]);
        assert_eq!(types(r#"[{"a":null,"b":""},{"a":null,"b":"2026-01-02 10:00:00"}]"#), ["text", "timestamp"]);
        assert_eq!(types(r#"[{"big":123456789012345678901234}]"#), ["float"], "past i64, as CSV infers it");
    }

    #[test]
    fn nested_values_preview_on_one_line_and_a_repeated_key_keeps_its_last_value() {
        let preview = preview("[{\"o\": {\n  \"k\": 1\n}, \"a\": 1, \"a\": 2}]").unwrap();
        assert_eq!(preview.columns, ["o", "a"]);
        assert_eq!(preview.rows, [vec!["{\"k\":1}", "2"]]);
        assert_eq!(preview.json_shape, Some(JsonShape::Array));
    }

    #[test]
    fn blank_and_clashing_keys_get_column_names_of_their_own() {
        let preview = preview(r#"{"": 1, "a": 2, "A": 3}"#).unwrap();
        assert_eq!(preview.keys, ["", "a", "A"]);
        assert_eq!(preview.columns, ["col1", "a", "A_2"]);
    }

    #[test]
    fn a_file_without_good_rows_says_why() {
        assert_eq!(preview("[1, 2]").unwrap_err(), "line 1: invalid type: integer `1`, expected a JSON object");
        assert_eq!(preview("[]").unwrap_err(), "the file has no rows");
        assert_eq!(preview("[{}, {}]").unwrap_err(), "the file has no columns");
    }

    #[test]
    fn bad_rows_are_left_out_of_the_preview_and_the_count() {
        let preview = preview("{\"a\":1}\n{\"a\":}\n{\"a\":3}\n").unwrap();
        assert_eq!((preview.rows.len(), preview.total_rows), (2, 2));
    }

    #[test]
    fn a_file_too_big_to_read_twice_takes_its_columns_from_a_sample() {
        let mut rows: String = (0..SAMPLE_ROWS).map(|i| format!("{{\"id\":{i}}}\n")).collect();
        rows.push_str("{\"id\":1,\"late\":true}\n");
        let mut reader = JsonReader::new(rows.as_bytes()).unwrap();
        let preview = scan_preview(&mut reader, false, &DriverType::Postgres).unwrap();
        assert_eq!(preview.columns, ["id"]);
        assert_eq!((preview.sampled, preview.total_rows, preview.truncated), (true, 0, true));
        assert_eq!(preview.rows.len(), crate::csv_import::PREVIEW_ROW_LIMIT);
    }

    #[test]
    fn counts_the_rows_that_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("count.jsonl");
        std::fs::write(&path, "{\"a\":1}\n{\"a\":}\n{\"a\":3}\n").unwrap();
        let mut file = File::open(&path).unwrap();
        let len = file.metadata().unwrap().len();
        assert_eq!(count_json_rows(&mut file, len), 2);
        let mut first = String::new();
        file.read_to_string(&mut first).unwrap();
        assert!(first.starts_with("{\"a\":1}"), "the count rewinds the file");
        assert_eq!(count_json_rows(&mut file, crate::csv_import::MAX_ROW_COUNT_BYTES + 1), 0);
    }
}
