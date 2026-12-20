use std::cell::RefCell;

use barsql_core::{DriverType, SqlDialect};

use super::tokens::{Token, TokenKind, is_ident_like, is_keyword, is_punct, tokenize};

// The clause the caret sits in, at its own nesting level: inside `(SELECT ...` it's the subquery's.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Clause {
    Select,
    Where,
    Having,
    // A join condition.
    On,
    // UPDATE's SET list.
    Set,
    Values,
    GroupBy,
    OrderBy,
    Returning,
    // FROM or JOIN.
    From,
    // INSERT INTO or UPDATE's target.
    Target,
    Limit,
    // No clause keyword yet, like a CHECK constraint, a CALL or a T-SQL PRINT.
    #[default]
    Other,
}

// Computed from the text before the cursor only.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StatementShape {
    pub at_statement_start: bool,
    pub has_from: bool,
    pub has_join: bool,
    pub in_where: bool,
    // WHERE, HAVING or ON seen.
    pub in_filter_clause: bool,
    // SELECT present, FROM not yet.
    pub in_select_list: bool,
    // INSERT or REPLACE.
    pub has_insert: bool,
    pub has_update: bool,
    pub has_case: bool,
    pub order_by_seen: bool,
    pub group_by_seen: bool,
    // INSERT followed by VALUES or SELECT.
    pub insert_body: bool,
    // A write statement far enough along for RETURNING.
    pub returning_slot: bool,
    // FROM seen and not inside WHERE, so a JOIN would parse here.
    pub joinable: bool,
    // Caret is right after a JOIN's ON.
    pub after_on_keyword: bool,
    pub clause: Clause,
}

// `prefix` is the partial word, lowercased. `replace_len` is how many bytes it covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CursorSlot {
    // Inside a comment or a plain string literal.
    None,
    // After `alias.` or `schema.table.`. Segments are unquoted names, the prefix stays raw.
    Dot {
        segments: Vec<String>,
        prefix: String,
        replace_len: usize,
    },
    Table {
        prefix: String,
        replace_len: usize,
        leading_space: bool,
    },
    InsertColumns {
        used: Vec<String>,
        prefix: String,
        replace_len: usize,
    },
    SetColumn {
        prefix: String,
        replace_len: usize,
        leading_space: bool,
    },
    // Caret right after WHERE, AND, etc. Columns follow with a leading space.
    FilterStart,
    Value {
        prefix: String,
        replace_len: usize,
    },
    OrderGroup {
        group: bool,
        expects_expr: bool,
        direction_allowed: bool,
        trailing_keywords: Vec<&'static str>,
        prefix: String,
        replace_len: usize,
        leading_space: bool,
    },
    Limit {
        offer_offset: bool,
        prefix: String,
        replace_len: usize,
    },
    General {
        prefix: String,
        replace_len: usize,
        in_filter: bool,
        expects_expr: bool,
    },
    // The name after CALL, or EXEC on SQL Server. `schema` is a qualifier typed before it.
    Routine {
        schema: Option<String>,
        prefix: String,
        replace_len: usize,
    },
}

impl CursorSlot {
    // Clause-start slots insert at the caret with a leading space.
    pub fn leading_space(&self) -> bool {
        match self {
            Self::Table { leading_space, .. }
            | Self::SetColumn { leading_space, .. }
            | Self::OrderGroup { leading_space, .. } => *leading_space,
            Self::FilterStart => true,
            _ => false,
        }
    }

    pub fn replace_len(&self) -> usize {
        match self {
            Self::Dot { replace_len, .. }
            | Self::Table { replace_len, .. }
            | Self::InsertColumns { replace_len, .. }
            | Self::SetColumn { replace_len, .. }
            | Self::Value { replace_len, .. }
            | Self::OrderGroup { replace_len, .. }
            | Self::Limit { replace_len, .. }
            | Self::General { replace_len, .. }
            | Self::Routine { replace_len, .. } => *replace_len,
            Self::None | Self::FilterStart => 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlCursor {
    pub slot: CursorSlot,
    pub shape: StatementShape,
}

const COMPARISON_OPS: [&str; 7] = ["=", "<", ">", "<=", ">=", "<>", "!="];
const STOPS_TABLE: [&str; 12] =
    ["where", "on", "set", "group", "order", "having", "limit", "offset", "union", "returning", "values", "select"];
const BY_TERMINATORS: [&str; 7] = ["where", "from", "having", "limit", "offset", "union", "select"];
const LIMIT_TERMINATORS: [&str; 11] =
    ["select", "from", "where", "join", "group", "order", "having", "union", "values", "set", "into"];
const FILTER_START_KEYWORDS: [&str; 5] = ["where", "having", "on", "and", "or"];
// Usually followed by a column, table or expression.
const EXPRESSION_LEAD_WORDS: [&str; 24] = [
    "from", "join", "on", "where", "and", "or", "not", "having", "by", "set", "select", "in", "like", "ilike",
    "regexp", "rlike", "glob", "match", "to", "between", "distinct", "when", "then", "else",
];

fn is_comparison(t: Option<&Token>) -> bool {
    t.is_some_and(|t| t.kind == TokenKind::Op && COMPARISON_OPS.contains(&t.text))
}

#[derive(Default)]
struct Markers {
    // Last FROM, JOIN, INTO or UPDATE.
    src: Option<usize>,
    // `by` of the last ORDER BY or GROUP BY.
    by: Option<usize>,
    by_group: bool,
    // Last LIMIT or OFFSET.
    limit: Option<usize>,
    offset_seen: bool,
    // Last UPDATE's SET.
    set: Option<usize>,
    // `into` of the last INSERT INTO or REPLACE INTO.
    into: Option<usize>,
    select_seen: bool,
    delete_seen: bool,
}

// Walks back from the caret. Groups that close before it are skipped, and an open paren it sits inside is
// stepped over, so a function's arguments belong to the clause around the call.
fn innermost_clause(code: &[&Token], partial: Option<usize>) -> Clause {
    let end = partial.unwrap_or(code.len()).min(code.len());
    let mut depth = 0usize;
    for i in (0..end).rev() {
        let t = code[i];
        if t.is_punct(")") {
            depth += 1;
            continue;
        }
        if t.is_punct("(") {
            depth = depth.saturating_sub(1);
            continue;
        }
        if depth > 0 || t.kind != TokenKind::Ident {
            continue;
        }
        let after = |word: &str| i > 0 && code[i - 1].is_keyword(word);
        return match t.lower.as_str() {
            "select" => Clause::Select,
            "where" => Clause::Where,
            "having" => Clause::Having,
            "on" => Clause::On,
            "set" => Clause::Set,
            "values" => Clause::Values,
            "returning" => Clause::Returning,
            "limit" | "offset" | "fetch" => Clause::Limit,
            "by" if after("group") => Clause::GroupBy,
            "by" if after("order") => Clause::OrderBy,
            "from" if !after("distinct") => Clause::From,
            "join" => Clause::From,
            "into" | "update" => Clause::Target,
            _ => continue,
        };
    }
    Clause::Other
}

// Tokens of the caret's own query: from the subquery it sits in, without groups that close before it.
// Unclosed calls and column lists stay in, like innermost_clause's.
fn caret_scope(code: &[&Token]) -> Vec<bool> {
    let mut scope = vec![false; code.len()];
    let mut depth = 0usize;
    for i in (0..code.len()).rev() {
        let t = code[i];
        if t.is_punct(")") {
            depth += 1;
        } else if t.is_punct("(") {
            if depth == 0 {
                if code.get(i + 1).is_some_and(|n| n.is_keyword("select") || n.is_keyword("with")) {
                    break;
                }
                continue;
            }
            depth -= 1;
            continue;
        }
        scope[i] = depth == 0;
    }
    scope
}

fn compute_shape(code: &[&Token], partial: Option<usize>) -> (StatementShape, Markers) {
    let mut m = Markers::default();
    let mut s = StatementShape::default();
    let prev_is = |i: usize, word: &str| i > 0 && code[i - 1].is_keyword(word);
    let scope = caret_scope(code);
    for (i, t) in code.iter().enumerate() {
        if t.kind != TokenKind::Ident || Some(i) == partial || !scope[i] {
            continue;
        }
        match t.lower.as_str() {
            "from" => {
                if !prev_is(i, "distinct") {
                    s.has_from = true;
                    m.src = Some(i);
                }
            }
            "join" => {
                s.has_join = true;
                m.src = Some(i);
            }
            "into" => {
                if prev_is(i, "insert") || prev_is(i, "replace") {
                    m.src = Some(i);
                    m.into = Some(i);
                }
            }
            "update" => {
                s.has_update = true;
                m.src = Some(i);
            }
            "where" => {
                s.in_where = true;
                s.in_filter_clause = true;
            }
            "having" | "on" => s.in_filter_clause = true,
            "select" => {
                m.select_seen = true;
                if s.has_insert {
                    s.insert_body = true;
                }
            }
            "values" => {
                if s.has_insert {
                    s.insert_body = true;
                }
            }
            "insert" | "replace" => s.has_insert = true,
            "delete" => m.delete_seen = true,
            "case" => s.has_case = true,
            "set" => {
                if s.has_update {
                    m.set = Some(i);
                }
            }
            "by" => {
                if prev_is(i, "order") || prev_is(i, "group") {
                    m.by = Some(i);
                    m.by_group = prev_is(i, "group");
                    if m.by_group {
                        s.group_by_seen = true;
                    } else {
                        s.order_by_seen = true;
                    }
                }
            }
            "limit" | "offset" => {
                m.limit = Some(i);
                if t.lower == "offset" {
                    m.offset_seen = true;
                }
            }
            _ => {}
        }
    }
    s.at_statement_start = code.is_empty() || (code.len() == 1 && partial == Some(0));
    s.clause = innermost_clause(code, partial);
    s.in_select_list = m.select_seen && !s.has_from;
    s.returning_slot = s.insert_body || m.delete_seen || (s.has_update && m.set.is_some());
    s.joinable = s.has_from && !s.in_where;
    (s, m)
}

fn expects_expression(prev: Option<&Token>) -> bool {
    let Some(prev) = prev else { return true };
    match prev.kind {
        TokenKind::Punct => prev.text == "," || prev.text == "(",
        TokenKind::Op => COMPARISON_OPS.contains(&prev.text),
        TokenKind::Ident => EXPRESSION_LEAD_WORDS.contains(&prev.lower.as_str()),
        _ => false,
    }
}

fn lower_ident(t: &Token) -> String {
    t.ident_text().to_lowercase()
}

type LastCursor = Option<(Option<DriverType>, String, SqlCursor)>;

thread_local! {
    // One completion request asks about the same text several times.
    static LAST: RefCell<LastCursor> = const { RefCell::new(None) };
    #[cfg(test)]
    static ANALYZED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub fn analyze_cursor(before: &str, driver: Option<&DriverType>) -> SqlCursor {
    let hit = LAST.with_borrow(|last| {
        last.as_ref().filter(|(d, text, _)| d.as_ref() == driver && text == before).map(|(_, _, c)| c.clone())
    });
    hit.unwrap_or_else(|| {
        let cursor = analyze(before, driver);
        LAST.set(Some((driver.cloned(), before.to_string(), cursor.clone())));
        cursor
    })
}

fn analyze(before: &str, driver: Option<&DriverType>) -> SqlCursor {
    #[cfg(test)]
    ANALYZED.set(ANALYZED.get() + 1);
    let all = tokenize(before, driver);
    let len = before.len();

    // Only an unclosed comment puts the cursor inside a comment. One that closes at the cursor is code.
    if let Some(last) = all.last()
        && last.kind == TokenKind::Comment
        && last.end >= len
        && last.unterminated
    {
        return SqlCursor { slot: CursorSlot::None, shape: compute_shape(&[], None).0 };
    }

    let code: Vec<&Token> = all.iter().filter(|t| t.kind != TokenKind::Comment).collect();
    let at = |i: isize| -> Option<&Token> { usize::try_from(i).ok().and_then(|i| code.get(i).copied()) };

    // Token under the cursor that's still being typed.
    let mut partial: Option<usize> = None;
    if let Some(last) = code.last()
        && last.end >= len
    {
        if matches!(last.kind, TokenKind::Ident | TokenKind::Number)
            || (last.kind == TokenKind::Quoted && last.unterminated)
        {
            partial = Some(code.len() - 1);
        } else if last.kind == TokenKind::String && last.unterminated {
            // Inside a string literal, only offer values after a comparison.
            let (shape, _) = compute_shape(&code, None);
            if is_comparison(at(code.len() as isize - 2)) {
                let prefix = before[last.start + 1..].to_lowercase();
                return SqlCursor { slot: CursorSlot::Value { prefix, replace_len: len - last.start }, shape };
            }
            return SqlCursor { slot: CursorSlot::None, shape };
        }
    }

    let (mut shape, m) = compute_shape(&code, partial);
    let complete_end = if partial.is_some() { code.len() - 1 } else { code.len() };
    let ce = complete_end as isize;
    let prev = at(ce - 1);
    let partial_tok = partial.map(|p| code[p]);
    let prefix = partial_tok.map(lower_ident).unwrap_or_default();
    let replace_len = partial_tok.map_or(0, |p| len - p.start);
    shape.after_on_keyword = shape.has_join && (is_keyword(prev, "on") || partial_tok.is_some_and(|p| p.lower == "on"));

    if let Some(slot) = routine_slot(&code, partial, &prefix, replace_len, driver) {
        return SqlCursor { slot, shape };
    }

    // After `alias.` or `schema.table.`, with or without a partial word.
    if is_punct(prev, ".") && is_ident_like(at(ce - 2)) {
        let mut segments = vec![at(ce - 2).map(Token::ident_text).unwrap_or_default()];
        if is_punct(at(ce - 3), ".") && is_ident_like(at(ce - 4)) {
            segments.insert(0, at(ce - 4).map(Token::ident_text).unwrap_or_default());
        }
        let prefix = partial_tok.map(|p| p.text.to_string()).unwrap_or_default();
        return SqlCursor { slot: CursorSlot::Dot { segments, prefix, replace_len }, shape };
    }

    // An alias is being named, so there's nothing to offer.
    if is_keyword(prev, "as") && matches!(shape.clause, Clause::Select | Clause::From) {
        return SqlCursor { slot: CursorSlot::None, shape };
    }

    if is_comparison(prev) {
        return SqlCursor { slot: CursorSlot::Value { prefix, replace_len }, shape };
    }

    if let Some(p) = partial_tok.filter(|p| p.kind == TokenKind::Ident)
        && let Some(slot) = keyword_slot(p, at(code.len() as isize - 2), &shape)
    {
        return SqlCursor { slot, shape };
    }

    let caret = Caret { code, partial, complete_end, prefix, replace_len };
    let slot = caret.clause_slot(&m, &shape).unwrap_or_else(|| caret.general(&m, &shape));
    SqlCursor { slot, shape }
}

// Words a CALL follows inside a routine's body, as a statement of its own.
const CALL_LEADS: [&str; 6] = ["begin", "then", "else", "do", "loop", "repeat"];
// T-SQL's EXEC starts a statement anywhere but in a permission or an EXECUTE AS clause.
const NOT_EXEC_LEADS: [&str; 4] = ["grant", "revoke", "deny", "with"];

// The caret on the procedure name of `CALL name`, `CALL schema.name` or T-SQL's `EXEC [@rc =] name`.
fn routine_slot(
    code: &[&Token],
    partial: Option<usize>,
    prefix: &str,
    replace_len: usize,
    driver: Option<&DriverType>,
) -> Option<CursorSlot> {
    let tsql = driver.and_then(DriverType::dialect) == Some(SqlDialect::TSql);
    let mut at = partial.unwrap_or(code.len());
    let mut schema = None;
    if at >= 2 && code[at - 1].is_punct(".") && code[at - 2].is_ident_like() {
        schema = Some(code[at - 2].ident_text());
        at -= 2;
    }
    if tsql && schema.is_none() && at >= 2 && code[at - 1].text == "=" && code[at - 2].text.starts_with('@') {
        at -= 2;
    }
    let keyword = code[..at].last()?;
    let lead = at.checked_sub(2).map(|i| code[i]);
    let starts = if tsql {
        (keyword.is_keyword("exec") || keyword.is_keyword("execute"))
            && !lead.is_some_and(|t| t.is_punct(",") || NOT_EXEC_LEADS.iter().any(|w| t.is_keyword(w)))
    } else {
        keyword.is_keyword("call") && lead.is_none_or(|t| t.is_punct(";") || CALL_LEADS.iter().any(|w| t.is_keyword(w)))
    };
    starts.then(|| CursorSlot::Routine { schema, prefix: prefix.to_string(), replace_len })
}

// Caret touching a just-typed clause keyword like `WHERE|` or `ORDER BY|`. Offer the clause body with
// a leading space instead of filtering on the keyword as a prefix.
fn keyword_slot(p: &Token, prev_kw: Option<&Token>, shape: &StatementShape) -> Option<CursorSlot> {
    let kw = p.lower.as_str();
    if kw == "by" && (is_keyword(prev_kw, "order") || is_keyword(prev_kw, "group")) {
        return Some(CursorSlot::OrderGroup {
            group: is_keyword(prev_kw, "group"),
            expects_expr: true,
            direction_allowed: false,
            trailing_keywords: Vec::new(),
            prefix: String::new(),
            replace_len: 0,
            leading_space: true,
        });
    }
    if kw == "set" && shape.has_update {
        return Some(CursorSlot::SetColumn { prefix: String::new(), replace_len: 0, leading_space: true });
    }
    if FILTER_START_KEYWORDS.contains(&kw) || (kw == "from" && is_keyword(prev_kw, "distinct")) {
        return Some(CursorSlot::FilterStart);
    }
    if kw == "from" || kw == "join" {
        return Some(CursorSlot::Table { prefix: String::new(), replace_len: 0, leading_space: true });
    }
    None
}

struct Caret<'a, 't> {
    code: Vec<&'a Token<'t>>,
    partial: Option<usize>,
    complete_end: usize,
    prefix: String,
    replace_len: usize,
}

impl<'a, 't> Caret<'a, 't> {
    fn at(&self, i: isize) -> Option<&'a Token<'t>> {
        usize::try_from(i).ok().and_then(|i| self.code.get(i).copied())
    }

    fn prev(&self) -> Option<&'a Token<'t>> {
        self.at(self.complete_end as isize - 1)
    }

    fn clause_slot(&self, m: &Markers, shape: &StatementShape) -> Option<CursorSlot> {
        m.set
            .filter(|_| !shape.in_where)
            .and_then(|set| self.set_column(set))
            .or_else(|| m.into.and_then(|into| self.insert_column(into)))
            .or_else(|| m.src.and_then(|src| self.table(src)))
            .or_else(|| m.by.and_then(|by| self.order_group(by, m.by_group)))
            .or_else(|| m.limit.and_then(|limit| self.limit(limit, m.offset_seen)))
    }

    // UPDATE ... SET list, at a column position right after SET or a comma.
    fn set_column(&self, set: usize) -> Option<CursorSlot> {
        let mut fresh = true;
        for t in &self.code[set + 1..self.complete_end] {
            if t.is_punct(",") {
                fresh = true;
            } else if t.kind == TokenKind::Op && t.text == "=" {
                fresh = false;
            }
        }
        fresh.then(|| CursorSlot::SetColumn {
            prefix: self.prefix.clone(),
            replace_len: self.replace_len,
            leading_space: false,
        })
    }

    // Inside the column list of `INSERT INTO tbl (`.
    fn insert_column(&self, into: usize) -> Option<CursorSlot> {
        let ce = self.complete_end as isize;
        let mut i = into as isize + 1;
        if !is_ident_like(self.at(i)) {
            return None;
        }
        i += 1;
        if is_punct(self.at(i), ".") && is_ident_like(self.at(i + 1)) {
            i += 2;
        }
        if !is_punct(self.at(i), "(") {
            return None;
        }
        let mut open = true;
        let mut used = Vec::new();
        for j in (i + 1)..ce {
            let t = self.at(j);
            if is_punct(t, ")") {
                open = false;
                break;
            }
            if let Some(t) = t.filter(|t| t.is_ident_like())
                && !is_punct(self.at(j + 1), ".")
                && !is_punct(self.at(j - 1), ".")
            {
                used.push(lower_ident(t));
            }
        }
        (open && i < ce).then(|| CursorSlot::InsertColumns {
            used,
            prefix: self.prefix.clone(),
            replace_len: self.replace_len,
        })
    }

    // Right after the last FROM, JOIN, INTO or UPDATE, or after a comma in its table list.
    fn table(&self, src: usize) -> Option<CursorSlot> {
        let complete_end = self.complete_end;
        let stopped = self.code[(src + 1).min(complete_end)..complete_end]
            .iter()
            .any(|t| t.kind == TokenKind::Ident && STOPS_TABLE.contains(&t.lower.as_str()));
        let tail_len = complete_end.saturating_sub(src + 1);
        (!stopped && (tail_len == 0 || is_punct(self.prev(), ","))).then(|| CursorSlot::Table {
            prefix: self.prefix.clone(),
            replace_len: self.replace_len,
            leading_space: false,
        })
    }

    // ORDER BY or GROUP BY list, until a later clause ends it.
    fn order_group(&self, by: usize, by_group: bool) -> Option<CursorSlot> {
        let complete_end = self.complete_end;
        let mut term_start = by + 1;
        for (i, t) in self.code.iter().enumerate().take(complete_end).skip(by + 1) {
            if t.kind == TokenKind::Ident && BY_TERMINATORS.contains(&t.lower.as_str()) {
                return None;
            }
            if t.is_punct(",") {
                term_start = i + 1;
            }
        }
        let expects_expr = expects_expression(self.prev());
        let term_last = if term_start < complete_end { Some(self.code[complete_end - 1]) } else { None };
        let direction_allowed = !by_group
            && term_last.is_some_and(|t| {
                !(t.kind == TokenKind::Ident && (t.lower == "asc" || t.lower == "desc"))
                    && (matches!(t.kind, TokenKind::Ident | TokenKind::Quoted | TokenKind::Number) || t.is_punct(")"))
            });
        let trailing_keywords = if expects_expr {
            Vec::new()
        } else if by_group {
            vec!["HAVING", "ORDER BY", "LIMIT", "OFFSET"]
        } else {
            vec!["LIMIT", "OFFSET"]
        };
        Some(CursorSlot::OrderGroup {
            group: by_group,
            expects_expr,
            direction_allowed,
            trailing_keywords,
            prefix: self.prefix.clone(),
            replace_len: self.replace_len,
            leading_space: false,
        })
    }

    // After LIMIT or OFFSET only a number fits, plus at most one OFFSET.
    fn limit(&self, limit: usize, offset_seen: bool) -> Option<CursorSlot> {
        if Some(limit) == self.partial {
            return None;
        }
        let mut limit_has_value = false;
        for (i, t) in self.code.iter().enumerate().skip(limit + 1) {
            if Some(i) == self.partial {
                continue;
            }
            if t.is_punct(")") || (t.kind == TokenKind::Ident && LIMIT_TERMINATORS.contains(&t.lower.as_str())) {
                return None;
            }
            if t.kind == TokenKind::Number || (t.kind == TokenKind::Ident && t.lower == "all") {
                limit_has_value = true;
            }
        }
        let offer_offset = self.code[limit].lower == "limit" && limit_has_value && !offset_seen;
        Some(CursorSlot::Limit { offer_offset, prefix: self.prefix.clone(), replace_len: self.replace_len })
    }

    // In a filter once WHERE, HAVING, ON, AND or OR appears in a statement that filters.
    fn general(self, m: &Markers, shape: &StatementShape) -> CursorSlot {
        let filter_keyword_seen = shape.in_filter_clause
            || self.code[..self.complete_end]
                .iter()
                .any(|t| t.kind == TokenKind::Ident && (t.lower == "and" || t.lower == "or"));
        let in_filter = filter_keyword_seen
            && ((shape.has_from && (m.select_seen || m.delete_seen)) || (shape.has_update && m.set.is_some()));
        let expects_expr = expects_expression(self.prev());
        CursorSlot::General { prefix: self.prefix, replace_len: self.replace_len, in_filter, expects_expr }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::{
        Catalog, ColumnMap, CompletionContext, SqlLabels, bindings_needing_columns, build_completion_items,
        completion_replace_range, parse_query,
    };

    #[test]
    fn a_completion_request_analyzes_the_cursor_once() {
        let (catalog, columns, labels) = (Catalog::default(), ColumnMap::new(), SqlLabels::default());
        let ctx = CompletionContext { catalog: &catalog, columns_by_table: &columns, columns: &[], labels: &labels };
        let text = "SELECT a FROM t WHERE a";
        let parsed = parse_query(text, &catalog);
        let before = ANALYZED.get();
        bindings_needing_columns(text, &parsed, Some(&catalog));
        build_completion_items(&ctx, text, text.len(), &parsed, 0);
        let range = completion_replace_range(text.len(), text, 0..0, Some(&catalog.driver));
        assert_eq!(ANALYZED.get() - before, 1);
        assert_eq!(range, text.len() - 1..text.len());
        assert_eq!(analyze_cursor(text, None), analyze(text, None));
        assert_eq!(analyze_cursor(text, Some(&catalog.driver)), analyze(text, Some(&catalog.driver)));
    }
}
