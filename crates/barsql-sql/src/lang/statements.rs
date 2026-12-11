use std::collections::VecDeque;
use std::ops::Range;
use std::sync::{Arc, LazyLock, Mutex};

use barsql_core::DriverType;

use super::text::is_space;
use crate::lex::LexRules;
use crate::lex::boundary::{Boundary, Mode, boundaries};
use crate::lex::prim::skip_trivia;
use crate::split::trivia_rules;

// Used for run glyphs, run-at-cursor and completion scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorStatement<'a> {
    // Trimmed. Keeps a trailing `;` but not a custom DELIMITER.
    pub text: &'a str,
    // 1-based line of the first code character, where the run glyph goes.
    pub run_line: usize,
    // Contiguous with the previous statement's end.
    pub start: usize,
    pub end: usize,
    // Ends with `;`, a custom DELIMITER or a GO line, so the text after it starts a new region.
    pub terminated: bool,
}

pub(crate) fn trim_spaces(s: &str) -> &str {
    s.trim_matches(is_space)
}

fn first_code_offset(text: &str, from: usize, to: usize, trivia: &LexRules) -> Option<usize> {
    let to = to.min(text.len());
    Some(skip_trivia(&text[..to], from, trivia)).filter(|&i| i < to)
}

#[derive(Debug, Clone)]
struct Span {
    text: Range<usize>,
    run_line: usize,
    start: usize,
    end: usize,
    terminated: bool,
}

// The statements of one text as offsets, shared with the split cache so a repeat call copies nothing.
#[derive(Debug, Clone)]
pub struct StatementSpans(Arc<[Span]>);

impl StatementSpans {
    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    // `sql` must be the text these spans were split from.
    pub fn iter<'s, 'a>(&'s self, sql: &'a str) -> impl Iterator<Item = EditorStatement<'a>> + use<'s, 'a> {
        self.0.iter().map(move |s| EditorStatement {
            text: &sql[s.text.clone()],
            run_line: s.run_line,
            start: s.start,
            end: s.end,
            terminated: s.terminated,
        })
    }

    // Same as `current_statement_range` over `parse_statements`.
    pub fn current_range(&self, offset: usize, text_len: usize) -> Range<usize> {
        range_in(self.0.iter().map(|s| (s.start, s.end, s.terminated)), offset, text_len)
    }
}

type Recent = VecDeque<(Option<DriverType>, String, Arc<[Span]>)>;

// Glyphs, completion, hover and diagnostics split the same buffer for each keystroke.
static RECENT: LazyLock<Mutex<Recent>> = LazyLock::new(|| Mutex::new(VecDeque::new()));
const RECENT_TEXTS: usize = 8;
const RECENT_BYTES: usize = 4 << 20;

pub fn parse_statements<'a>(sql: &'a str, driver: Option<&DriverType>) -> Vec<EditorStatement<'a>> {
    statement_spans(sql, driver).iter(sql).collect()
}

pub fn statement_spans(sql: &str, driver: Option<&DriverType>) -> StatementSpans {
    let lock = || RECENT.lock().unwrap_or_else(|e| e.into_inner());
    let hit = lock().iter().find(|(d, text, _)| d.as_ref() == driver && text == sql).map(|(_, _, spans)| spans.clone());
    let spans = hit.unwrap_or_else(|| {
        let spans: Arc<[Span]> = split(sql, driver)
            .into_iter()
            .map(|s| {
                let at = s.text.as_ptr() as usize - sql.as_ptr() as usize;
                Span {
                    text: at..at + s.text.len(),
                    run_line: s.run_line,
                    start: s.start,
                    end: s.end,
                    terminated: s.terminated,
                }
            })
            .collect();
        let mut recent = lock();
        recent.push_front((driver.cloned(), sql.to_string(), spans.clone()));
        let mut bytes = 0;
        let keep = recent.iter().take(RECENT_TEXTS).take_while(|(_, text, _)| {
            bytes += text.len();
            bytes <= RECENT_BYTES
        });
        let keep = keep.count().max(1);
        recent.truncate(keep);
        spans
    });
    StatementSpans(spans)
}

fn split<'a>(sql: &'a str, driver: Option<&DriverType>) -> Vec<EditorStatement<'a>> {
    let rules = LexRules::for_driver(driver);
    let trivia = trivia_rules(driver, &rules);
    let b = sql.as_bytes();
    let len = b.len();
    let mut statements = Vec::new();
    let mut stmt_start = 0;

    // Statements come in source order, so line numbers are counted incrementally.
    let (mut line_pos, mut line) = (0, 1);
    let mut line_at = |offset: usize| {
        line += b[line_pos..offset].iter().filter(|&&c| c == b'\n').count();
        line_pos = offset;
        line
    };

    // Text is stmt_start..content_end, but the statement's region runs to slice_end.
    let mut push = |content_end: usize, slice_end: usize, stmt_start: &mut usize, closed: bool| {
        let start = *stmt_start;
        *stmt_start = slice_end;
        let text = trim_spaces(&sql[start..content_end]);
        if text.is_empty() {
            return;
        }
        if let Some(code_at) = first_code_offset(sql, start, content_end, &trivia) {
            let terminated = closed || text.ends_with(';');
            statements.push(EditorStatement { text, run_line: line_at(code_at), start, end: slice_end, terminated });
        }
    };

    for boundary in boundaries(sql, &rules, Mode::Statements) {
        match boundary {
            Boundary::Terminator { at, custom: false, .. } => push(at + 1, at + 1, &mut stmt_start, false),
            // A custom DELIMITER isn't part of the statement's text, but its region covers it.
            Boundary::Terminator { at, len, custom: true } => push(at, at + len, &mut stmt_start, true),
            // DELIMITER and GO lines belong to no statement.
            Boundary::DelimiterLine { at, end } => {
                push(at, at, &mut stmt_start, false);
                stmt_start = end;
            }
            Boundary::BatchSeparator { at, end, .. } => {
                push(at, at, &mut stmt_start, true);
                stmt_start = end;
            }
        }
    }

    let trailing = trim_spaces(&sql[stmt_start..]);
    if !trailing.is_empty()
        && let Some(code_at) = first_code_offset(sql, stmt_start, len, &trivia)
    {
        let terminated = trailing.ends_with(';');
        statements.push(EditorStatement {
            text: trailing,
            run_line: line_at(code_at),
            start: stmt_start,
            end: len,
            terminated,
        });
    }
    statements
}

pub fn statement_at_run_line<'s, 'a>(
    statements: &'s [EditorStatement<'a>],
    line: usize,
) -> Option<&'s EditorStatement<'a>> {
    statements.iter().find(|s| s.run_line == line)
}

pub fn statement_at_offset<'s, 'a>(
    statements: &'s [EditorStatement<'a>],
    offset: usize,
) -> Option<&'s EditorStatement<'a>> {
    statements.iter().find(|s| offset >= s.start && offset < s.end)
}

// Keeps completion context from leaking across `;`. In a fresh region after a terminator this is the
// previous statement's end.
pub fn current_statement_start(statements: &[EditorStatement], offset: usize) -> usize {
    start_in(statements.iter().map(|s| (s.start, s.end, s.terminated)), offset)
}

// In a fresh region after a terminator the range runs to the next statement or the end of the text.
pub fn current_statement_range(statements: &[EditorStatement], offset: usize, text_len: usize) -> Range<usize> {
    range_in(statements.iter().map(|s| (s.start, s.end, s.terminated)), offset, text_len)
}

// Items are (start, end, terminated).
fn start_in(spans: impl Iterator<Item = (usize, usize, bool)>, offset: usize) -> usize {
    let mut start = 0;
    for (s_start, s_end, terminated) in spans {
        if s_start > offset {
            break;
        }
        start = if offset < s_end {
            s_start
        } else if terminated {
            // Right after a `;` a new region starts, but an unterminated trailing statement is still
            // being edited.
            s_end
        } else {
            s_start
        };
    }
    start
}

fn range_in(spans: impl Iterator<Item = (usize, usize, bool)> + Clone, offset: usize, text_len: usize) -> Range<usize> {
    let start = start_in(spans.clone(), offset);
    if let Some((_, end, _)) = spans.clone().find(|&(s, e, _)| offset >= s && offset < e) {
        return start..end;
    }
    let mut spans = spans;
    let next = spans.find(|&(s, _, _)| s >= offset);
    start..next.map_or(text_len, |(s, _, _)| s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_documents_are_bounded_by_size() {
        for i in 0..8 {
            let sql = format!("SELECT {i}, '{}'", "x".repeat(1 << 20));
            assert_eq!(parse_statements(&sql, None).len(), 1);
        }
        let recent = RECENT.lock().unwrap_or_else(|e| e.into_inner());
        let bytes: usize = recent.iter().map(|(_, text, _)| text.len()).sum();
        assert!(recent.len() == 1 || bytes <= RECENT_BYTES, "{} texts, {bytes} bytes", recent.len());
    }

    #[test]
    fn a_repeat_split_shares_its_spans() {
        let sql = "SELECT 1;\nSELECT 2;\nSELECT 'spans shared'";
        let (a, b) = (statement_spans(sql, None), statement_spans(sql, None));
        assert!(Arc::ptr_eq(&a.0, &b.0));
        assert_eq!(a.iter(sql).collect::<Vec<_>>(), split(sql, None));
        for offset in 0..=sql.len() {
            let statements = parse_statements(sql, None);
            assert_eq!(a.current_range(offset, sql.len()), current_statement_range(&statements, offset, sql.len()));
        }
    }
}
