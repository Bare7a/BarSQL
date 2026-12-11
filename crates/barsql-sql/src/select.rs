use std::ops::Range;

use barsql_core::SqlDialect;

use crate::enum_values::unquote;
use crate::lang::tokens::{Token, TokenKind, tokenize_with};
use crate::lex::LexRules;
use crate::lex::prim::dollar_quoted_end;

// A query read down to its clauses, its expressions kept as written and tagged by shape.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Query {
    pub ctes: Vec<Cte>,
    pub recursive: bool,
    pub body: SetExpr,
    pub order_by: Vec<OrderKey>,
    // ClickHouse's LIMIT n BY columns.
    pub limit_by: Option<LimitBy>,
    pub limit: Option<Limit>,
    pub span: Range<usize>,
    // Clauses read past without keeping, like FOR UPDATE or SETTINGS, for the statement as a whole.
    pub skipped: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cte {
    pub name: Ident,
    pub columns: Vec<Ident>,
    pub query: Query,
    pub span: Range<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetExpr {
    Select(Box<Select>),
    Query(Box<Query>),
    Values { rows: Vec<Vec<Expr>>, span: Range<usize> },
    SetOp { op: SetOp, all: bool, left: Box<SetExpr>, right: Box<SetExpr>, span: Range<usize> },
}

impl SetExpr {
    pub fn span(&self) -> Range<usize> {
        match self {
            Self::Select(select) => select.span.clone(),
            Self::Query(query) => query.span.clone(),
            Self::Values { span, .. } | Self::SetOp { span, .. } => span.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetOp {
    Union,
    Intersect,
    Except,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Select {
    pub distinct: Option<Distinct>,
    pub top: Option<Top>,
    pub items: Vec<SelectItem>,
    pub from: Vec<FromItem>,
    // ClickHouse's PREWHERE, which filters before WHERE.
    pub prewhere: Option<Expr>,
    pub filter: Option<Expr>,
    pub group_by: Option<GroupBy>,
    pub having: Option<Expr>,
    pub qualify: Option<Expr>,
    pub span: Range<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Distinct {
    // Empty unless DISTINCT ON.
    pub on: Vec<Expr>,
    pub span: Range<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Top {
    pub count: Expr,
    pub percent: bool,
    pub with_ties: bool,
    pub span: Range<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectItem {
    pub expr: Expr,
    pub alias: Option<Ident>,
    // Alias and all.
    pub text: String,
    pub span: Range<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupBy {
    pub keys: Vec<Expr>,
    pub all: bool,
    // ROLLUP, CUBE or TOTALS, from WITH.
    pub modifiers: Vec<String>,
    pub span: Range<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderKey {
    pub expr: Expr,
    pub desc: bool,
    // With its direction.
    pub text: String,
    pub span: Range<usize>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Limit {
    pub count: Option<Expr>,
    pub offset: Option<Expr>,
    pub with_ties: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LimitBy {
    pub count: Expr,
    pub offset: Option<Expr>,
    pub by: Vec<Expr>,
}

// One entry of a FROM list: a table and the joins after it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FromItem {
    pub factor: TableFactor,
    pub joins: Vec<Join>,
    pub span: Range<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TableFactor {
    Table { name: Vec<Ident>, alias: Option<Alias>, span: Range<usize> },
    Derived { lateral: bool, query: Box<Query>, alias: Option<Alias>, span: Range<usize> },
    Nested { item: Box<FromItem>, alias: Option<Alias>, span: Range<usize> },
    Function { call: Expr, alias: Option<Alias>, span: Range<usize> },
    // What ClickHouse's ARRAY JOIN unrolls.
    Arrays { text: String, span: Range<usize> },
}

impl TableFactor {
    pub fn span(&self) -> Range<usize> {
        match self {
            Self::Table { span, .. }
            | Self::Derived { span, .. }
            | Self::Nested { span, .. }
            | Self::Function { span, .. }
            | Self::Arrays { span, .. } => span.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Alias {
    pub name: Ident,
    pub columns: Vec<Ident>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Join {
    pub kind: JoinKind,
    pub natural: bool,
    pub factor: TableFactor,
    pub on: Option<Expr>,
    pub using: Vec<Ident>,
    // From the joined table to the end of its condition.
    pub span: Range<usize>,
    // A word the kind leaves out, like ASOF, GLOBAL or HASH.
    pub hint: Option<String>,
}

impl Join {
    fn awaits_condition(&self) -> bool {
        let conditional = matches!(
            self.kind,
            JoinKind::Inner | JoinKind::Left | JoinKind::Right | JoinKind::Full | JoinKind::Semi | JoinKind::Anti
        );
        conditional && !self.natural && self.on.is_none() && self.using.is_empty()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinKind {
    Inner,
    Left,
    Right,
    Full,
    Cross,
    Semi,
    Anti,
    CrossApply,
    OuterApply,
    Array,
    LeftArray,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ident {
    // Unquoted.
    pub value: String,
    pub quoted: bool,
    pub span: Range<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expr {
    // As written, less comments, with each run of space as one.
    pub text: String,
    pub kind: ExprKind,
    pub span: Range<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExprKind {
    Column { qualifier: Vec<Ident>, name: Ident },
    // `*` or `t.*`.
    Wildcard(Vec<Ident>),
    // A literal, a parameter, NULL or the like.
    Value,
    Call { name: Vec<Ident>, args: Vec<Expr> },
    // One comparison at the top: `a = b`, `a NOT LIKE b`, `a IN (...)`, `a IS NULL`.
    Compare { left: Box<Expr>, op: String, right: Box<Expr> },
    // Conditions that must all hold. BETWEEN's AND isn't one.
    And(Vec<Expr>),
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseError {
    // Not a single SELECT, VALUES or WITH statement.
    NotQuery,
    // `at` is the byte where something else turned up.
    Syntax { expected: &'static str, at: usize },
}

type Parsed<T> = Result<T, ParseError>;

// Where an expression ends, besides at a comma, an unmatched `)` or the next clause.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ctx {
    Item,
    Filter,
    // An ON condition, which the next join ends.
    Join,
    Group,
    Order,
    Limit,
}

#[derive(Default)]
struct Tail {
    order_by: Vec<OrderKey>,
    limit_by: Option<LimitBy>,
    limit: Option<Limit>,
}

impl Tail {
    fn is_empty(&self) -> bool {
        self.order_by.is_empty() && self.limit_by.is_none() && self.limit.is_none()
    }

    fn wrap(self, body: SetExpr, span: Range<usize>) -> SetExpr {
        let Tail { order_by, limit_by, limit } = self;
        let skipped = vec![];
        SetExpr::Query(Box::new(Query {
            ctes: vec![],
            recursive: false,
            body,
            order_by,
            limit_by,
            limit,
            span,
            skipped,
        }))
    }
}

// Words a table can't take as an alias without AS.
pub(crate) const RESERVED: &[&str] = &[
    "all",
    "and",
    "anti",
    "any",
    "apply",
    "array",
    "as",
    "asof",
    "by",
    "cross",
    "except",
    "fetch",
    "final",
    "for",
    "force",
    "format",
    "from",
    "full",
    "global",
    "group",
    "having",
    "ignore",
    "indexed",
    "inner",
    "intersect",
    "into",
    "join",
    "lateral",
    "left",
    "limit",
    "lock",
    "minus",
    "natural",
    "not",
    "offset",
    "on",
    "option",
    "or",
    "order",
    "outer",
    "partition",
    "pivot",
    "prewhere",
    "qualify",
    "returning",
    "right",
    "sample",
    "select",
    "semi",
    "set",
    "settings",
    "straight_join",
    "tablesample",
    "union",
    "unpivot",
    "use",
    "using",
    "values",
    "when",
    "where",
    "window",
    "with",
];

const NOT_NAMES: &[&str] = &[
    "as",
    "cross",
    "except",
    "fetch",
    "from",
    "full",
    "group",
    "having",
    "inner",
    "intersect",
    "join",
    "left",
    "limit",
    "natural",
    "offset",
    "on",
    "order",
    "right",
    "select",
    "union",
    "using",
    "where",
];

// Words that can't end a select item as its alias.
const NOT_ALIAS: &[&str] = &[
    "all",
    "and",
    "any",
    "as",
    "asc",
    "between",
    "case",
    "collate",
    "desc",
    "distinct",
    "else",
    "end",
    "escape",
    "exists",
    "false",
    "filter",
    "ilike",
    "in",
    "is",
    "like",
    "not",
    "null",
    "or",
    "over",
    "precision",
    "then",
    "true",
    "varying",
    "when",
    "zone",
];

// Words after which a name is an operand, not an alias.
const OPERATORS: &[&str] = &[
    "all", "and", "any", "as", "at", "between", "binary", "case", "collate", "distinct", "div", "else", "escape",
    "exists", "from", "glob", "ilike", "in", "interval", "is", "like", "match", "mod", "not", "or", "over", "regexp",
    "rlike", "similar", "some", "then", "to", "when", "xor", "zone",
];

const VALUE_WORDS: &[&str] = &[
    "current_date",
    "current_time",
    "current_timestamp",
    "current_user",
    "false",
    "localtime",
    "localtimestamp",
    "null",
    "session_user",
    "true",
    "unknown",
];

// Prefixes that make a typed literal of the string after them.
const TYPED: &[&str] = &["b", "date", "e", "interval", "n", "time", "timestamp", "x"];

const INTERVAL_UNITS: &[&str] = &[
    "day",
    "day_hour",
    "day_microsecond",
    "day_minute",
    "day_second",
    "hour",
    "hour_microsecond",
    "hour_minute",
    "hour_second",
    "microsecond",
    "millisecond",
    "minute",
    "minute_microsecond",
    "minute_second",
    "month",
    "nanosecond",
    "quarter",
    "second",
    "second_microsecond",
    "week",
    "year",
    "year_month",
];

const NOT_CALLS: &[&str] = &["all", "any", "case", "exists", "in", "not", "some"];

const COMPARE: &[&str] = &["=", "==", "<>", "!=", "<", "<=", ">", ">=", "<=>"];

// Words an expression can't end on.
const TRAILING: &[&str] = &["and", "between", "ilike", "in", "is", "like", "not", "or"];

// Clause words that name a column at the start of an expression.
const SOFT: &[&str] = &["fetch", "format", "limit", "offset", "option", "prewhere", "qualify", "settings", "window"];

// Caps recursion here and in the graph.
const MAX_DEPTH: usize = 128;
// Set operations, joins and comma-separated FROM items together, each a level of the graph.
const MAX_LINKS: usize = 1000;

const STATEMENTS: &[&str] = &[
    "alter",
    "analyze",
    "attach",
    "begin",
    "call",
    "commit",
    "copy",
    "create",
    "deallocate",
    "declare",
    "delete",
    "describe",
    "detach",
    "do",
    "drop",
    "exec",
    "execute",
    "explain",
    "grant",
    "insert",
    "kill",
    "lock",
    "merge",
    "optimize",
    "pragma",
    "prepare",
    "rename",
    "replace",
    "revoke",
    "rollback",
    "savepoint",
    "set",
    "show",
    "start",
    "system",
    "table",
    "truncate",
    "update",
    "upsert",
    "use",
    "vacuum",
];

pub(crate) const MYSQL_MODIFIERS: &[&str] = &[
    "high_priority",
    "sql_big_result",
    "sql_buffer_result",
    "sql_cache",
    "sql_calc_found_rows",
    "sql_no_cache",
    "sql_small_result",
    "straight_join",
];

pub fn parse_query(sql: &str, dialect: SqlDialect) -> Result<Query, ParseError> {
    parser(sql, dialect)?.statement()
}

// One expression on its own, read as a WHERE condition is.
pub fn parse_expr(sql: &str, dialect: SqlDialect) -> Result<Expr, ParseError> {
    let mut parser = parser(sql, dialect)?;
    let expr = parser.expr(Ctx::Filter)?;
    match parser.peek() {
        None => Ok(expr),
        Some(_) => Err(parser.error("the end of the expression")),
    }
}

fn parser(sql: &str, dialect: SqlDialect) -> Result<Parser<'_>, ParseError> {
    let tokens = code_tokens(sql, LexRules::of(dialect));
    if let Some(open) = tokens.iter().find(|t| t.unterminated) {
        return Err(ParseError::Syntax { expected: "a closing quote", at: open.start });
    }
    let (at, links) = too_big(&tokens);
    if let Some(at) = at {
        return Err(ParseError::Syntax { expected: "a smaller query", at });
    }
    Ok(Parser { tokens, pos: 0, dialect, len: sql.len(), pending: None, skipped: vec![], links })
}

// Where the query gets too deep, and its set operations.
fn too_big(tokens: &[Token]) -> (Option<usize>, usize) {
    let (mut depth, mut set_ops) = (0usize, 0usize);
    let token = tokens.iter().find(|token| {
        depth = depth.saturating_add_signed(nesting(token));
        set_ops += usize::from(matches!(token.lower.as_str(), "union" | "intersect" | "except"));
        depth > MAX_DEPTH || set_ops > MAX_LINKS
    });
    (token.map(|token| token.start), set_ops)
}

// Without comments, and with each dollar-quoted body as one string.
pub(crate) fn code_tokens(sql: &str, rules: LexRules) -> Vec<Token<'_>> {
    let mut out = Vec::new();
    let mut from = 0;
    let mut rest = lex(sql, rules).into_iter();
    while let Some(token) = rest.next() {
        let (start, end) = (from + token.start, from + token.end);
        if token.kind == TokenKind::Comment {
            continue;
        }
        let tag = token.text;
        if token.kind == TokenKind::Op && tag.len() > 1 && tag.starts_with('$') && tag.ends_with('$') {
            let close = dollar_quoted_end(sql.as_bytes(), start);
            let stop = close.unwrap_or(sql.len());
            let text = &sql[start..stop];
            out.push(Token {
                kind: TokenKind::String,
                text,
                lower: String::new(),
                start,
                end: stop,
                unterminated: close.is_none(),
            });
            while rest.as_slice().first().is_some_and(|t| from + t.end <= stop) {
                rest.next();
            }
            // Lexed again only where a token runs past the close, or E'…' right after it would read differently.
            let across = rest.as_slice().first().is_some_and(|t| from + t.start < stop);
            if across || matches!(sql.as_bytes().get(stop + 1), Some(b'\'' | b'"')) {
                rest = lex(&sql[stop..], rules).into_iter();
                from = stop;
            }
            continue;
        }
        out.push(Token { start, end, ..token });
    }
    whole_words(sql, out)
}

fn lex(sql: &str, rules: LexRules) -> Vec<Token<'_>> {
    #[cfg(test)]
    tests::LEX_PASSES.with(|n| n.set(n.get() + 1));
    tokenize_with(sql, rules)
}

// Rejoins names split at non-ASCII letters, like café.
fn whole_words<'a>(sql: &'a str, tokens: Vec<Token<'a>>) -> Vec<Token<'a>> {
    let part = |t: &Token| match t.kind {
        TokenKind::Ident => true,
        TokenKind::Number => t.text.bytes().all(|b| b.is_ascii_digit()),
        TokenKind::Op => !t.text.is_ascii() && t.text.chars().all(char::is_alphanumeric),
        _ => false,
    };
    let mut out: Vec<Token<'a>> = Vec::with_capacity(tokens.len());
    for token in tokens {
        match out.last_mut() {
            Some(last)
                if last.end == token.start
                    && part(&*last)
                    && part(&token)
                    && !(last.text.is_ascii() && token.text.is_ascii()) =>
            {
                last.end = token.end;
                last.text = &sql[last.start..last.end];
                last.kind = TokenKind::Ident;
                last.lower = last.text.to_ascii_lowercase();
            }
            _ => out.push(token),
        }
    }
    out
}

fn to_ident(token: &Token) -> Ident {
    let value = match token.kind {
        TokenKind::String => unquote(token.text, false),
        _ => token.ident_text(),
    };
    Ident { value, quoted: token.kind != TokenKind::Ident, span: token.start..token.end }
}

fn is_op(token: &Token, text: &str) -> bool {
    token.kind == TokenKind::Op && token.text == text
}

fn opens(token: &Token) -> bool {
    token.is_punct("(") || is_op(token, "[") || is_op(token, "{")
}

fn closes(token: &Token) -> bool {
    token.is_punct(")") || is_op(token, "]") || is_op(token, "}")
}

// How a token moves the bracket depth.
fn nesting(token: &Token) -> isize {
    isize::from(opens(token)) - isize::from(closes(token))
}

fn case_nesting(token: &Token) -> isize {
    isize::from(token.is_keyword("case")) - isize::from(token.is_keyword("end"))
}

fn is_value(tokens: &[Token]) -> bool {
    let touching = |a: &Token, b: &Token| a.end == b.start;
    match tokens {
        [one] => match one.kind {
            TokenKind::String | TokenKind::Number => true,
            TokenKind::Ident => VALUE_WORDS.contains(&one.lower.as_str()) || one.text.starts_with('@'),
            _ => is_op(one, "?"),
        },
        [a, b] => match (a.kind, b.kind) {
            (TokenKind::Op, TokenKind::Number) => matches!(a.text, "-" | "+") || (a.text == "?" && touching(a, b)),
            (TokenKind::Op, TokenKind::Ident) => matches!(a.text, ":" | "@") && touching(a, b),
            (TokenKind::Ident, TokenKind::String) => TYPED.contains(&a.lower.as_str()),
            _ => false,
        },
        [a, b, c] => a.is_keyword("interval") && b.kind == TokenKind::String && c.kind == TokenKind::Ident,
        _ => false,
    }
}

// Whether an INTERVAL outside brackets starts the value that `tokens` end with, like `ttl` or `(a + b)`.
fn interval_before(tokens: &[Token]) -> bool {
    let mut depth = 0isize;
    for (ix, token) in tokens.iter().enumerate().rev() {
        depth -= nesting(token);
        if depth < 0 {
            return false;
        }
        if depth == 0 && ix + 1 < tokens.len() && token.is_keyword("interval") {
            return true;
        }
    }
    false
}

// Whether `last` names what `prev` ends, as in `count(*) n`.
fn bare_alias(prev: &Token, last: &Token, strings: bool) -> bool {
    let named = match last.kind {
        TokenKind::Quoted => true,
        // T-SQL's and MySQL's 'Label' without AS, but not DATE '…' or MySQL's 'a' 'b'.
        TokenKind::String => {
            strings && prev.kind != TokenKind::String && prev.end < last.start && !TYPED.contains(&prev.lower.as_str())
        }
        TokenKind::Ident => !NOT_ALIAS.contains(&last.lower.as_str()) && !last.text.starts_with('@'),
        _ => false,
    };
    let operand = match prev.kind {
        TokenKind::Ident => !OPERATORS.contains(&prev.lower.as_str()),
        TokenKind::Quoted | TokenKind::String | TokenKind::Number => true,
        TokenKind::Punct => prev.text == ")",
        TokenKind::Op => prev.text == "]",
        TokenKind::Comment => false,
    };
    named && operand
}

fn wants_operand(token: &Token) -> bool {
    token.kind == TokenKind::Op && !matches!(token.text, "*" | "?" | "]" | "}")
}

fn combine(op: SetOp, all: bool, left: SetExpr, right: SetExpr) -> SetExpr {
    let span = left.span().start..right.span().end;
    SetExpr::SetOp { op, all, left: Box::new(left), right: Box::new(right), span }
}

// ClickHouse's ORDER BY and LIMIT after a set operation go to its last SELECT.
fn last_with(body: SetExpr, tail: Tail, end: usize) -> SetExpr {
    match body {
        SetExpr::SetOp { op, all, left, right, span } => {
            let right = Box::new(last_with(*right, tail, end));
            SetExpr::SetOp { op, all, left, right, span: span.start..end }
        }
        operand => {
            let span = operand.span().start..end;
            tail.wrap(operand, span)
        }
    }
}

struct Parser<'a> {
    tokens: Vec<Token<'a>>,
    pos: usize,
    dialect: SqlDialect,
    len: usize,
    // A SELECT's own ORDER BY and LIMIT, for the query around it.
    pending: Option<Tail>,
    skipped: Vec<String>,
    links: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<&Token<'a>> {
        self.tokens.get(self.pos)
    }

    fn at(&self, ahead: usize) -> Option<&Token<'a>> {
        self.tokens.get(self.pos + ahead)
    }

    fn kw(&self, word: &str) -> bool {
        self.kw_at(0, word)
    }

    fn kw_at(&self, ahead: usize, word: &str) -> bool {
        self.at(ahead).is_some_and(|t| t.is_keyword(word))
    }

    fn prev(&self) -> Option<&Token<'a>> {
        self.pos.checked_sub(1).and_then(|ix| self.tokens.get(ix))
    }

    // A word right after a dot is a name: `k.offset`.
    fn after_dot(&self) -> bool {
        match (self.prev(), self.peek()) {
            (Some(dot), Some(next)) => dot.is_punct(".") && dot.end == next.start,
            _ => false,
        }
    }

    fn prev_kw(&self, back: usize, word: &str) -> bool {
        self.pos.checked_sub(back).and_then(|i| self.tokens.get(i)).is_some_and(|t| t.is_keyword(word))
    }

    fn punct(&self, ch: &str) -> bool {
        self.peek().is_some_and(|t| t.is_punct(ch))
    }

    fn punct_at(&self, ahead: usize, ch: &str) -> bool {
        self.at(ahead).is_some_and(|t| t.is_punct(ch))
    }

    fn eat_kw(&mut self, word: &str) -> bool {
        let hit = self.kw(word);
        self.pos += usize::from(hit);
        hit
    }

    fn eat_kws(&mut self, words: &[&str]) -> bool {
        let hit = words.iter().enumerate().all(|(ahead, word)| self.kw_at(ahead, word));
        if hit {
            self.pos += words.len();
        }
        hit
    }

    fn eat_punct(&mut self, ch: &str) -> bool {
        let hit = self.punct(ch);
        self.pos += usize::from(hit);
        hit
    }

    fn expect_kw(&mut self, word: &'static str) -> Parsed<()> {
        if self.eat_kw(word) { Ok(()) } else { Err(self.error(word)) }
    }

    fn expect_punct(&mut self, ch: &'static str) -> Parsed<()> {
        if self.eat_punct(ch) { Ok(()) } else { Err(self.error(ch)) }
    }

    fn error(&self, expected: &'static str) -> ParseError {
        ParseError::Syntax { expected, at: self.peek().map_or(self.len, |t| t.start) }
    }

    fn link(&mut self) -> Parsed<()> {
        self.links += 1;
        if self.links > MAX_LINKS { Err(self.error("a smaller query")) } else { Ok(()) }
    }

    // From token `from` to the last one read.
    fn span(&self, from: usize) -> Range<usize> {
        self.tokens[from].start..self.tokens[self.pos.max(from + 1) - 1].end
    }

    fn word(&self) -> Option<String> {
        self.peek().filter(|t| t.kind == TokenKind::Ident).map(|t| t.lower.clone())
    }

    fn ident(&mut self, expected: &'static str) -> Parsed<Ident> {
        let ident = self.peek().filter(|t| t.is_ident_like()).map(to_ident).ok_or_else(|| self.error(expected))?;
        self.pos += 1;
        Ok(ident)
    }

    fn ident_list(&mut self) -> Parsed<Vec<Ident>> {
        self.expect_punct("(")?;
        let mut out = vec![self.ident("a column name")?];
        while self.eat_punct(",") {
            out.push(self.ident("a column name")?);
        }
        self.expect_punct(")")?;
        Ok(out)
    }

    fn close_of(&self, open: usize) -> Option<usize> {
        let mut depth = 0usize;
        for (ix, token) in self.tokens.iter().enumerate().skip(open) {
            depth = depth.saturating_add_signed(nesting(token));
            if depth == 0 && closes(token) {
                return Some(ix);
            }
        }
        None
    }

    fn skip_parens(&mut self) -> Parsed<()> {
        if !self.punct("(") {
            return Err(self.error("("));
        }
        let close = self.close_of(self.pos).ok_or(ParseError::Syntax { expected: ")", at: self.len })?;
        self.pos = close + 1;
        Ok(())
    }

    // A `(` at `open` whose inside starts a query.
    fn holds_query(&self, open: usize) -> bool {
        let mut ix = open;
        while self.tokens.get(ix).is_some_and(|t| t.is_punct("(")) {
            ix += 1;
        }
        self.tokens.get(ix).is_some_and(|t| t.is_keyword("select") || t.is_keyword("with") || t.is_keyword("values"))
    }

    // `((SELECT …) t JOIN u …)`: a join that starts with a query.
    fn joins_inside(&self, open: usize) -> bool {
        if !self.tokens.get(open + 1).is_some_and(|t| t.is_punct("(")) {
            return false;
        }
        let after = self.close_of(open + 1).and_then(|close| self.tokens.get(close + 1));
        after.is_some_and(|t| {
            let query_goes_on = matches!(
                t.lower.as_str(),
                "union"
                    | "intersect"
                    | "except"
                    | "order"
                    | "limit"
                    | "offset"
                    | "fetch"
                    | "for"
                    | "settings"
                    | "format"
            );
            t.is_ident_like() && !query_goes_on
        })
    }

    fn statement(mut self) -> Parsed<Query> {
        while self.eat_punct(";") {}
        match self.peek() {
            None => return Err(ParseError::NotQuery),
            Some(t) if t.kind == TokenKind::Ident && STATEMENTS.contains(&t.lower.as_str()) => {
                return Err(ParseError::NotQuery);
            }
            Some(_) => {}
        }
        let mut query = self.query()?;
        query.skipped = std::mem::take(&mut self.skipped);
        let mut ended = false;
        while self.eat_punct(";") {
            ended = true;
        }
        match self.peek() {
            None => Ok(query),
            Some(_) if ended => Err(ParseError::NotQuery),
            Some(_) => Err(self.error("the end of the query")),
        }
    }

    fn query(&mut self) -> Parsed<Query> {
        let start = self.pos;
        let (mut ctes, mut recursive) = (vec![], false);
        if self.eat_kw("with") {
            recursive = self.eat_kw("recursive");
            loop {
                ctes.extend(self.cte()?);
                if !self.eat_punct(",") {
                    break;
                }
            }
        }
        let mut body = self.set_expr()?;
        let mut tail = self.pending.take().unwrap_or_default();
        self.tail(&mut tail)?;
        if self.dialect == SqlDialect::ClickHouse && matches!(body, SetExpr::SetOp { .. }) && !tail.is_empty() {
            body = last_with(body, std::mem::take(&mut tail), self.tokens[self.pos - 1].end);
        }
        let Tail { order_by, limit_by, limit } = tail;
        Ok(Query { ctes, recursive, body, order_by, limit_by, limit, span: self.span(start), skipped: vec![] })
    }

    fn cte(&mut self) -> Parsed<Option<Cte>> {
        let start = self.pos;
        if self.dialect == SqlDialect::ClickHouse && !self.cte_ahead() {
            // WITH expression AS name names a value, not a table.
            self.skip_until(|_, token| token.is_keyword("as"));
            self.expect_kw("as")?;
            self.ident("a name")?;
            self.skipped.push("WITH".into());
            return Ok(None);
        }
        let name = self.ident("a name")?;
        let columns = if self.punct("(") { self.ident_list()? } else { vec![] };
        self.expect_kw("as")?;
        if !self.eat_kws(&["not", "materialized"]) {
            self.eat_kw("materialized");
        }
        if self.punct("(") && !self.holds_query(self.pos) {
            // A data-modifying CTE, opaque to the graph.
            self.skip_parens()?;
            self.skipped.push("WITH".into());
            return Ok(None);
        }
        self.expect_punct("(")?;
        let query = self.query()?;
        self.expect_punct(")")?;
        Ok(Some(Cte { name, columns, query, span: self.span(start) }))
    }

    fn cte_ahead(&self) -> bool {
        let mut ix = self.pos;
        if !self.tokens.get(ix).is_some_and(Token::is_ident_like) {
            return false;
        }
        ix += 1;
        if self.tokens.get(ix).is_some_and(|t| t.is_punct("(")) {
            let Some(close) = self.close_of(ix) else { return false };
            ix = close + 1;
        }
        for word in ["as", "not", "materialized"] {
            if self.tokens.get(ix).is_some_and(|t| t.is_keyword(word)) {
                ix += 1;
            } else if word == "as" {
                return false;
            }
        }
        self.holds_query(ix)
    }

    fn set_op(&mut self, accept: impl Fn(SetOp) -> bool) -> Option<(SetOp, bool)> {
        let op = match self.word()?.as_str() {
            "union" => SetOp::Union,
            "intersect" => SetOp::Intersect,
            "except" => SetOp::Except,
            _ => return None,
        };
        if !accept(op) {
            return None;
        }
        self.pos += 1;
        let all = self.eat_kw("all");
        if !all {
            self.eat_kw("distinct");
        }
        Some((op, all))
    }

    // INTERSECT binds tighter than UNION and EXCEPT, but not in SQLite.
    fn set_expr(&mut self) -> Parsed<SetExpr> {
        let flat = self.dialect == SqlDialect::Sqlite;
        let mut left = if flat { self.set_primary()? } else { self.set_term()? };
        while let Some((op, all)) = self.set_op(|op| flat || op != SetOp::Intersect) {
            let right = if flat { self.set_primary()? } else { self.set_term()? };
            left = combine(op, all, left, right);
        }
        Ok(left)
    }

    fn set_term(&mut self) -> Parsed<SetExpr> {
        let mut left = self.set_primary()?;
        while let Some((op, all)) = self.set_op(|op| op == SetOp::Intersect) {
            let right = self.set_primary()?;
            left = combine(op, all, left, right);
        }
        Ok(left)
    }

    fn set_primary(&mut self) -> Parsed<SetExpr> {
        let start = self.pos;
        let operand = if self.kw("select") {
            SetExpr::Select(Box::new(self.select()?))
        } else if self.kw("values") {
            self.values()?
        } else if self.punct("(") && self.holds_query(self.pos) {
            self.pos += 1;
            let query = self.query()?;
            self.expect_punct(")")?;
            return Ok(SetExpr::Query(Box::new(query)));
        } else {
            return match self.word() {
                Some(word) if STATEMENTS.contains(&word.as_str()) => Err(ParseError::NotQuery),
                _ => Err(self.error("SELECT")),
            };
        };
        let mut tail = Tail::default();
        self.tail(&mut tail)?;
        if !tail.is_empty() && self.word().is_some_and(|w| matches!(w.as_str(), "union" | "intersect" | "except")) {
            return Ok(tail.wrap(operand, self.span(start)));
        }
        self.pending = Some(tail).filter(|tail| !tail.is_empty());
        Ok(operand)
    }

    fn values(&mut self) -> Parsed<SetExpr> {
        let start = self.pos;
        self.pos += 1;
        let mut rows = vec![];
        loop {
            self.eat_kw("row");
            self.expect_punct("(")?;
            rows.push(if self.punct(")") { vec![] } else { self.exprs(Ctx::Item)? });
            self.expect_punct(")")?;
            if !self.eat_punct(",") {
                break;
            }
        }
        Ok(SetExpr::Values { rows, span: self.span(start) })
    }

    fn select(&mut self) -> Parsed<Select> {
        let start = self.pos;
        self.pos += 1;
        let distinct_start = self.pos;
        let mut distinct = None;
        if self.eat_kw("distinct") || (self.dialect == SqlDialect::MySql && self.eat_kw("distinctrow")) {
            let mut on = vec![];
            if self.kw("on") && self.punct_at(1, "(") {
                self.pos += 2;
                on = self.exprs(Ctx::Item)?;
                self.expect_punct(")")?;
            }
            distinct = Some(Distinct { on, span: self.span(distinct_start) });
        } else {
            self.eat_kw("all");
        }
        let top = if self.dialect == SqlDialect::TSql && self.kw("top") { Some(self.top()?) } else { None };
        while self.dialect == SqlDialect::MySql && self.word().is_some_and(|w| MYSQL_MODIFIERS.contains(&w.as_str())) {
            self.skipped.push(self.tokens[self.pos].text.to_uppercase());
            self.pos += 1;
        }
        let mut items = vec![];
        if !self.kw("from") {
            items.push(self.select_item()?);
            while self.eat_punct(",") {
                items.push(self.select_item()?);
            }
        }
        if self.eat_kw("into") {
            self.skipped.push("INTO".into());
            self.skip_clause();
        }
        let mut from = vec![];
        if self.eat_kw("from") {
            from.push(self.joined()?);
            while self.eat_punct(",") {
                self.link()?;
                from.push(self.joined()?);
            }
        }
        let prewhere = self.filter("prewhere")?;
        let filter = self.filter("where")?;
        let group_by = if self.eat_kws(&["group", "by"]) { Some(self.group_by()?) } else { None };
        let having = self.filter("having")?;
        if self.eat_kw("window") {
            self.skipped.push("WINDOW".into());
            loop {
                self.ident("a window name")?;
                self.expect_kw("as")?;
                self.skip_parens()?;
                if !self.eat_punct(",") {
                    break;
                }
            }
        }
        let qualify = self.filter("qualify")?;
        Ok(Select { distinct, top, items, from, prewhere, filter, group_by, having, qualify, span: self.span(start) })
    }

    fn filter(&mut self, word: &str) -> Parsed<Option<Expr>> {
        if self.eat_kw(word) { Ok(Some(self.expr(Ctx::Filter)?)) } else { Ok(None) }
    }

    fn top(&mut self) -> Parsed<Top> {
        let start = self.pos;
        self.pos += 1;
        let count = if self.eat_punct("(") {
            let count = self.expr(Ctx::Item)?;
            self.expect_punct(")")?;
            count
        } else {
            if !self.peek().is_some_and(|t| matches!(t.kind, TokenKind::Number | TokenKind::Ident)) {
                return Err(self.error("a row count"));
            }
            self.pos += 1;
            self.build(self.pos - 1..self.pos)
        };
        let percent = self.eat_kw("percent");
        let with_ties = self.eat_kws(&["with", "ties"]);
        Ok(Top { count, percent, with_ties, span: self.span(start) })
    }

    fn select_item(&mut self) -> Parsed<SelectItem> {
        let item = self.scan(Ctx::Item)?;
        let (lo, hi) = (item.start, item.end);
        if self.tokens[hi - 1].is_keyword("as") {
            return Err(self.error("an alias"));
        }
        let tokens = &self.tokens;
        let strings = matches!(self.dialect, SqlDialect::TSql | SqlDialect::MySql);
        let named = |end: usize| {
            let unit = end >= lo + 3
                && INTERVAL_UNITS.contains(&tokens[end - 1].lower.as_str())
                && interval_before(&tokens[lo..end - 1]);
            end >= lo + 2 && !unit && bare_alias(&tokens[end - 2], &tokens[end - 1], strings)
        };
        let (expr, alias, bare) = if self.dialect == SqlDialect::TSql
            && hi - lo >= 3
            && tokens[lo].is_ident_like()
            && is_op(&tokens[lo + 1], "=")
        {
            (lo + 2..hi, Some(lo), false)
        } else if hi - lo >= 3
            && tokens[hi - 2].is_keyword("as")
            && (tokens[hi - 1].is_ident_like() || tokens[hi - 1].kind == TokenKind::String)
        {
            (lo..hi - 2, Some(hi - 1), false)
        } else if named(hi) {
            (lo..hi - 1, Some(hi - 1), true)
        } else {
            (lo..hi, None, false)
        };
        // `a b c` is two items missing their comma, not `a b` named c.
        if bare && named(expr.end) {
            let at = tokens.get(expr.end).map_or(self.len, |t| t.start);
            return Err(ParseError::Syntax { expected: "a comma", at });
        }
        Ok(SelectItem {
            expr: self.build(expr),
            alias: alias.map(|ix| to_ident(&self.tokens[ix])),
            text: self.text(item),
            span: self.tokens[lo].start..self.tokens[hi - 1].end,
        })
    }

    // SELECT INTO's target, or a closing clause that leaves the rows alone.
    fn skip_clause(&mut self) {
        self.skip_until(|this, token| token.is_punct(";") || this.stops(Ctx::Item));
    }

    // Skips to a top-level token `stop` takes, or a closer.
    fn skip_until(&mut self, stop: impl Fn(&Self, &Token) -> bool) {
        let mut depth = 0usize;
        while let Some(token) = self.peek() {
            if depth == 0 && (closes(token) || stop(self, token)) {
                break;
            }
            depth = depth.saturating_add_signed(nesting(token));
            self.pos += 1;
        }
    }

    fn joined(&mut self) -> Parsed<FromItem> {
        let start = self.pos;
        let factor = self.factor()?;
        let mut joins: Vec<Join> = vec![];
        loop {
            if let Some((words, kind, natural, hint)) = self.join_words() {
                self.link()?;
                self.pos += words;
                joins.push(self.join(kind, natural, hint)?);
                continue;
            }
            // `a JOIN b JOIN c ON … ON …`: the second ON joins `b JOIN c` as one table.
            let open = joins.iter().rposition(Join::awaits_condition);
            let Some(open) = open.filter(|_| self.kw("on") || self.kw("using")) else { break };
            let mut inner = joins.split_off(open);
            let outer = inner.remove(0);
            let span = outer.factor.span().start..inner.last().map_or(outer.span.end, |join| join.span.end);
            let item = FromItem { factor: outer.factor, joins: inner, span: span.clone() };
            let factor = TableFactor::Nested { item: Box::new(item), alias: None, span };
            let (on, using) = self.condition()?;
            let span = outer.span.start..self.tokens[self.pos - 1].end;
            joins.push(Join { kind: outer.kind, natural: false, factor, on, using, span, hint: outer.hint });
        }
        Ok(FromItem { factor, joins, span: self.span(start) })
    }

    // How many join keywords start here, the kind of join and whether it's NATURAL.
    fn join_words(&self) -> Option<(usize, JoinKind, bool, Option<String>)> {
        // After an operator these words are columns, except JOIN.
        if self.after_dot() || (self.prev().is_some_and(wants_operand) && !self.kw("join")) {
            return None;
        }
        let mut words: Vec<&str> = vec![];
        for token in self.tokens.iter().skip(self.pos).take(6) {
            if token.kind != TokenKind::Ident {
                return None;
            }
            let word = token.lower.as_str();
            match word {
                "join" => {}
                "straight_join" if words.is_empty() => {}
                "apply" if matches!(words.as_slice(), ["cross"] | ["outer"]) => {}
                "natural" | "inner" | "left" | "right" | "full" | "outer" | "cross" | "semi" | "anti" | "any"
                | "all" | "asof" | "global" | "array" => {
                    words.push(word);
                    continue;
                }
                "loop" | "hash" | "merge" | "remote" if !words.is_empty() => {
                    words.push(word);
                    continue;
                }
                _ => return None,
            }
            let has = |w: &str| words.contains(&w);
            let kind = match () {
                _ if word == "apply" && has("outer") => JoinKind::OuterApply,
                _ if word == "apply" => JoinKind::CrossApply,
                _ if has("array") && has("left") => JoinKind::LeftArray,
                _ if has("array") => JoinKind::Array,
                _ if has("semi") => JoinKind::Semi,
                _ if has("anti") => JoinKind::Anti,
                _ if has("left") => JoinKind::Left,
                _ if has("right") => JoinKind::Right,
                _ if has("full") => JoinKind::Full,
                _ if has("cross") => JoinKind::Cross,
                _ => JoinKind::Inner,
            };
            let hints = ["any", "all", "asof", "global", "loop", "hash", "merge", "remote"];
            let hint = words.iter().find(|word| hints.contains(word)).copied();
            let hint = hint.or((word == "straight_join").then_some(word)).map(str::to_uppercase);
            return Some((words.len() + 1, kind, has("natural"), hint));
        }
        None
    }

    fn join(&mut self, kind: JoinKind, natural: bool, hint: Option<String>) -> Parsed<Join> {
        let start = self.pos;
        let factor = match kind {
            JoinKind::Array | JoinKind::LeftArray => {
                loop {
                    self.scan(Ctx::Join)?;
                    if !self.eat_punct(",") {
                        break;
                    }
                }
                TableFactor::Arrays { text: self.text(start..self.pos), span: self.span(start) }
            }
            _ => self.factor()?,
        };
        let (on, using) = self.condition()?;
        Ok(Join { kind, natural, factor, on, using, span: self.span(start), hint })
    }

    fn condition(&mut self) -> Parsed<(Option<Expr>, Vec<Ident>)> {
        if self.eat_kw("on") {
            return Ok((Some(self.expr(Ctx::Join)?), vec![]));
        }
        let using = match self.eat_kw("using") {
            true if self.punct("(") => self.ident_list()?,
            true => vec![self.ident("a column name")?],
            false => vec![],
        };
        Ok((None, using))
    }

    fn factor(&mut self) -> Parsed<TableFactor> {
        let start = self.pos;
        let lateral = self.eat_kw("lateral");
        if self.punct("(") {
            let derived = self.holds_query(self.pos) && !self.joins_inside(self.pos);
            self.pos += 1;
            if derived {
                let query = Box::new(self.query()?);
                self.expect_punct(")")?;
                let alias = self.alias()?;
                self.table_hints()?;
                return Ok(TableFactor::Derived { lateral, query, alias, span: self.span(start) });
            }
            let item = Box::new(self.joined()?);
            self.expect_punct(")")?;
            let alias = self.alias()?;
            return Ok(TableFactor::Nested { item, alias, span: self.span(start) });
        }
        if self.dialect == SqlDialect::Postgres && self.kw("only") && self.at(1).is_some_and(Token::is_ident_like) {
            self.pos += 1;
        }
        if self.word().is_some_and(|w| NOT_NAMES.contains(&w.as_str())) {
            return Err(self.error("a table name"));
        }
        let name_start = self.pos;
        let mut name = vec![self.ident("a table name")?];
        while self.eat_punct(".") {
            // T-SQL's db..table leaves out the schema.
            if self.punct(".") {
                let at = self.tokens[self.pos].start;
                name.push(Ident { value: String::new(), quoted: false, span: at..at });
                self.pos += 1;
            }
            name.push(self.ident("a name")?);
        }
        if self.punct("(") {
            self.skip_parens()?;
            let call = self.build(name_start..self.pos);
            self.eat_kws(&["with", "ordinality"]);
            if self.dialect == SqlDialect::TSql && self.kw("with") && self.punct_at(1, "(") {
                self.pos += 1;
                self.skip_parens()?;
            }
            let alias = self.alias()?;
            self.table_hints()?;
            return Ok(TableFactor::Function { call, alias, span: self.span(start) });
        }
        self.table_hints()?;
        let alias = self.alias()?;
        self.table_hints()?;
        Ok(TableFactor::Table { name, alias, span: self.span(start) })
    }

    // Hints and samples after a table's name, which don't change the shape of its rows.
    fn table_hints(&mut self) -> Parsed<()> {
        while let Some(word) = self.word() {
            match (self.dialect, word.as_str()) {
                (SqlDialect::ClickHouse, "final") => self.pos += 1,
                (SqlDialect::ClickHouse, "sample") => {
                    self.pos += 1;
                    self.sample_size();
                    if self.eat_kw("offset") {
                        self.sample_size();
                    }
                }
                (_, "tablesample") => {
                    self.pos += 1;
                    self.ident("a sampling method")?;
                    self.skip_parens()?;
                    if self.eat_kw("repeatable") {
                        self.skip_parens()?;
                    }
                }
                (SqlDialect::MySql, "partition") if self.punct_at(1, "(") => {
                    self.pos += 1;
                    self.skip_parens()?;
                }
                (SqlDialect::MySql, "use" | "force" | "ignore") if self.kw_at(1, "index") || self.kw_at(1, "key") => {
                    self.pos += 2;
                    if self.eat_kw("for") && !self.eat_kw("join") && !self.eat_kws(&["order", "by"]) {
                        self.eat_kws(&["group", "by"]);
                    }
                    self.skip_parens()?;
                }
                (SqlDialect::Sqlite, "indexed") if self.kw_at(1, "by") => {
                    self.pos += 2;
                    self.ident("an index name")?;
                }
                (SqlDialect::Sqlite, "not") if self.kw_at(1, "indexed") => self.pos += 2,
                (SqlDialect::TSql, "with") if self.punct_at(1, "(") => {
                    self.pos += 1;
                    self.skip_parens()?;
                }
                (SqlDialect::TSql, "pivot" | "unpivot") if self.punct_at(1, "(") => {
                    self.pos += 1;
                    self.skip_parens()?;
                    self.alias()?;
                }
                (_, "for") if self.kw_at(1, "system_time") => {
                    self.pos += 2;
                    self.system_time()?;
                }
                _ => break,
            }
        }
        Ok(())
    }

    fn sample_size(&mut self) {
        while self.peek().is_some_and(|t| t.kind == TokenKind::Number || is_op(t, "/")) {
            self.pos += 1;
        }
    }

    fn system_time(&mut self) -> Parsed<()> {
        if self.eat_kws(&["as", "of"]) {
            return self.skip_value();
        }
        if self.eat_kw("from") || self.eat_kw("between") {
            self.skip_value()?;
            if !self.eat_kw("to") {
                self.expect_kw("and")?;
            }
            return self.skip_value();
        }
        if self.eat_kws(&["contained", "in"]) {
            return self.skip_parens();
        }
        self.expect_kw("all")
    }

    fn skip_value(&mut self) -> Parsed<()> {
        if self.peek().is_some_and(Token::is_ident_like) && self.punct_at(1, "(") {
            self.pos += 1;
        }
        if self.punct("(") {
            return self.skip_parens();
        }
        if self.peek().is_none_or(|t| t.kind == TokenKind::Punct) {
            return Err(self.error("a value"));
        }
        self.pos += 1;
        Ok(())
    }

    fn alias(&mut self) -> Parsed<Option<Alias>> {
        let explicit = self.eat_kw("as");
        let usable = self.peek().is_some_and(|t| match t.kind {
            TokenKind::Quoted => true,
            TokenKind::Ident => explicit || !RESERVED.contains(&t.lower.as_str()),
            _ => false,
        });
        if !usable {
            return if explicit { Err(self.error("an alias")) } else { Ok(None) };
        }
        let name = self.ident("an alias")?;
        let columns = if self.punct("(") { self.ident_list()? } else { vec![] };
        Ok(Some(Alias { name, columns }))
    }

    fn group_by(&mut self) -> Parsed<GroupBy> {
        let start = self.pos;
        let all = self.kw("all")
            && self.at(1).is_none_or(|t| match t.kind {
                TokenKind::Punct => t.text == ";" || t.text == ")",
                TokenKind::Ident => matches!(
                    t.lower.as_str(),
                    "having"
                        | "order"
                        | "limit"
                        | "window"
                        | "qualify"
                        | "union"
                        | "intersect"
                        | "except"
                        | "with"
                        | "settings"
                        | "format"
                        | "offset"
                        | "fetch"
                ),
                _ => false,
            });
        let keys = if all {
            self.pos += 1;
            vec![]
        } else {
            if !self.eat_kw("distinct") {
                self.eat_kw("all");
            }
            self.exprs(Ctx::Group)?
        };
        let mut modifiers = vec![];
        while self.kw("with") && ["rollup", "cube", "totals"].iter().any(|w| self.kw_at(1, w)) {
            modifiers.push(self.at(1).map(|t| t.text.to_uppercase()).unwrap_or_default());
            self.pos += 2;
        }
        Ok(GroupBy { keys, all, modifiers, span: self.span(start) })
    }

    fn order_keys(&mut self) -> Parsed<Vec<OrderKey>> {
        let mut keys = vec![];
        loop {
            let start = self.pos;
            let expr = self.expr(Ctx::Order)?;
            let desc = self.eat_kw("desc");
            if !desc {
                self.eat_kw("asc");
            }
            if self.kw("nulls") && (self.kw_at(1, "first") || self.kw_at(1, "last")) {
                self.pos += 2;
            }
            if self.eat_kws(&["with", "fill"]) {
                while self.eat_kw("from") || self.eat_kw("to") || self.eat_kw("step") {
                    self.scan(Ctx::Limit)?;
                }
            }
            keys.push(OrderKey { expr, desc, text: self.text(start..self.pos), span: self.span(start) });
            if !self.eat_punct(",") {
                return Ok(keys);
            }
        }
    }

    fn tail(&mut self, tail: &mut Tail) -> Parsed<()> {
        loop {
            if self.eat_kws(&["order", "by"]) {
                tail.order_by = self.order_keys()?;
            } else if self.eat_kw("limit") {
                if self.eat_kw("all") {
                    continue;
                }
                let first = self.expr(Ctx::Limit)?;
                let (mut offset, count) =
                    if self.eat_punct(",") { (Some(first), self.expr(Ctx::Limit)?) } else { (None, first) };
                if offset.is_none() && self.eat_kw("offset") {
                    offset = Some(self.expr(Ctx::Limit)?);
                }
                if self.eat_kw("by") {
                    tail.limit_by = Some(LimitBy { count, offset, by: self.exprs(Ctx::Item)? });
                    continue;
                }
                let limit = tail.limit.get_or_insert_with(Limit::default);
                limit.count = Some(count);
                if offset.is_some() {
                    limit.offset = offset;
                }
                limit.with_ties |= self.eat_kws(&["with", "ties"]);
            } else if self.eat_kw("offset") {
                let offset = self.expr(Ctx::Limit)?;
                if !self.eat_kw("rows") {
                    self.eat_kw("row");
                }
                tail.limit.get_or_insert_with(Limit::default).offset = Some(offset);
            } else if self.eat_kw("fetch") {
                if !self.eat_kw("first") && !self.eat_kw("next") {
                    return Err(self.error("FIRST or NEXT"));
                }
                let count = if self.kw("row") || self.kw("rows") {
                    let word = &self.tokens[self.pos - 1];
                    Expr { text: "1".into(), kind: ExprKind::Value, span: word.start..word.end }
                } else {
                    self.expr(Ctx::Limit)?
                };
                if !self.eat_kw("rows") && !self.eat_kw("row") {
                    return Err(self.error("ROWS"));
                }
                let with_ties = self.eat_kws(&["with", "ties"]);
                if !with_ties && !self.eat_kw("only") {
                    return Err(self.error("ONLY"));
                }
                let limit = tail.limit.get_or_insert_with(Limit::default);
                limit.count = Some(count);
                limit.with_ties = with_ties;
            } else if let Some(word) =
                self.word().filter(|w| matches!(w.as_str(), "for" | "lock" | "settings" | "format" | "option" | "into"))
                && self.stops(Ctx::Item)
            {
                // FOR and LOCK by what they lock: FOR UPDATE, LOCK IN.
                let next = self.at(1).filter(|t| t.kind == TokenKind::Ident && matches!(word.as_str(), "for" | "lock"));
                let what = next.map_or(word.clone(), |next| format!("{word} {}", next.lower));
                self.skipped.push(what.to_uppercase());
                self.pos += 1;
                self.skip_clause();
            } else {
                return Ok(());
            }
        }
    }

    fn exprs(&mut self, ctx: Ctx) -> Parsed<Vec<Expr>> {
        let mut out = vec![self.expr(ctx)?];
        while self.eat_punct(",") {
            out.push(self.expr(ctx)?);
        }
        Ok(out)
    }

    fn expr(&mut self, ctx: Ctx) -> Parsed<Expr> {
        let range = self.scan(ctx)?;
        Ok(self.build(range))
    }

    // Whether the word here ends the expression being read.
    fn stops(&self, ctx: Ctx) -> bool {
        let Some(word) = self.peek().filter(|t| t.kind == TokenKind::Ident).map(|t| t.lower.as_str()) else {
            return false;
        };
        let next = |w: &str| self.kw_at(1, w);
        let clickhouse = self.dialect == SqlDialect::ClickHouse;
        // ClickHouse's `* EXCEPT (…)` belongs to its item.
        if self.after_dot() || (clickhouse && word == "except" && self.prev().is_some_and(|t| is_op(t, "*"))) {
            return false;
        }
        let clause = match word {
            "where" | "having" | "order" | "limit" | "offset" | "fetch" | "union" | "intersect" | "except" | "into" => {
                true
            }
            "from" => !(self.prev_kw(1, "distinct") && (self.prev_kw(2, "is") || self.prev_kw(2, "not"))),
            "group" => !self.prev_kw(1, "within"),
            "window" => self.at(1).is_some_and(Token::is_ident_like) && self.kw_at(2, "as"),
            "for" => ["update", "share", "no", "key", "xml", "json", "browse"].into_iter().any(next),
            "lock" => next("in") && self.kw_at(2, "share"),
            "prewhere" | "qualify" | "settings" => clickhouse,
            "format" => clickhouse && !self.punct_at(1, "("),
            "option" => self.dialect == SqlDialect::TSql && self.punct_at(1, "("),
            _ => false,
        };
        clause
            || match ctx {
                Ctx::Join => word == "on" || self.join_words().is_some(),
                Ctx::Group => word == "with" && ["rollup", "cube", "totals"].into_iter().any(next),
                Ctx::Order => {
                    matches!(word, "asc" | "desc")
                        || (word == "nulls" && (next("first") || next("last")))
                        || (word == "with" && next("fill"))
                }
                Ctx::Limit => {
                    matches!(word, "row" | "rows" | "by" | "only" | "percent") || (word == "with" && next("ties"))
                }
                Ctx::Item | Ctx::Filter => false,
            }
    }

    // The tokens of one expression, from here to where `ctx` says it ends.
    fn scan(&mut self, ctx: Ctx) -> Parsed<Range<usize>> {
        let start = self.pos;
        let (mut depth, mut cases) = (0usize, 0usize);
        while let Some(token) = self.peek() {
            if depth == 0 && (closes(token) || token.is_punct(";")) {
                break;
            }
            // `SELECT format FROM t`: a clause word that starts an expression is a name.
            let soft = self.pos == start && SOFT.contains(&token.lower.as_str());
            if depth == 0 && cases == 0 && (token.is_punct(",") || (!soft && self.stops(ctx))) {
                break;
            }
            depth = depth.saturating_add_signed(nesting(token));
            cases = cases.saturating_add_signed(case_nesting(token));
            self.pos += 1;
        }
        if depth > 0 {
            return Err(self.error(")"));
        }
        if cases > 0 {
            return Err(self.error("END"));
        }
        let dangling = self.pos > start && {
            let last = &self.tokens[self.pos - 1];
            last.is_punct(".") || wants_operand(last) || TRAILING.contains(&last.lower.as_str())
        };
        if self.pos == start || dangling {
            return Err(self.error("an expression"));
        }
        Ok(start..self.pos)
    }

    fn build(&self, range: Range<usize>) -> Expr {
        let span = self.tokens[range.start].start..self.tokens[range.end - 1].end;
        Expr { text: self.text(range.clone()), kind: self.classify(range), span }
    }

    // A space wherever the source had space or a comment.
    fn text(&self, range: Range<usize>) -> String {
        let mut out = String::new();
        for ix in range.clone() {
            if ix > range.start && self.tokens[ix - 1].end < self.tokens[ix].start {
                out.push(' ');
            }
            out.push_str(self.tokens[ix].text);
        }
        out
    }

    fn classify(&self, range: Range<usize>) -> ExprKind {
        let (mut depth, mut cases, mut betweens) = (0usize, 0usize, 0usize);
        let (mut ands, mut compares, mut or) = (vec![], vec![], false);
        let mut ix = range.start;
        while ix < range.end {
            let token = &self.tokens[ix];
            if depth == 0 && cases == 0 {
                if let Some((len, op)) = self.compare_op(ix, range.end) {
                    compares.push((ix, len, op));
                    ix += len;
                    continue;
                }
                match token.lower.as_str() {
                    "or" | "xor" => or = true,
                    "between" => betweens += 1,
                    "and" if betweens > 0 => betweens -= 1,
                    "and" => ands.push(ix),
                    _ => {}
                }
            }
            depth = depth.saturating_add_signed(nesting(token));
            cases = cases.saturating_add_signed(case_nesting(token));
            ix += self.op_len(ix, range.end);
        }
        if or {
            return ExprKind::Other;
        }
        if !ands.is_empty() {
            let mut terms = vec![];
            let mut from = range.start;
            for end in ands.into_iter().chain([range.end]) {
                if from == end {
                    return ExprKind::Other;
                }
                terms.push(self.build(from..end));
                from = end + 1;
            }
            return ExprKind::And(terms);
        }
        if let [(at, len, op)] = compares.as_slice()
            && *at > range.start
            && at + len < range.end
            && !self.tokens[range.start].is_keyword("not")
        {
            let left = Box::new(self.build(range.start..*at));
            let right = Box::new(self.build(at + len..range.end));
            return ExprKind::Compare { left, op: op.clone(), right };
        }
        if let Some(kind) = self.dotted(range.clone()) {
            return kind;
        }
        if is_value(&self.tokens[range.clone()]) {
            return ExprKind::Value;
        }
        self.call(range).unwrap_or(ExprKind::Other)
    }

    // How many tokens the operator at `ix` spans, so `->>` reads as one.
    fn op_len(&self, ix: usize, end: usize) -> usize {
        let mut len = 0;
        while ix + len < end {
            let token = &self.tokens[ix + len];
            let touching = len == 0 || self.tokens[ix + len - 1].end == token.start;
            if token.kind != TokenKind::Op || opens(token) || closes(token) || !touching {
                break;
            }
            len += 1;
        }
        len.max(1)
    }

    fn compare_op(&self, ix: usize, end: usize) -> Option<(usize, String)> {
        let token = &self.tokens[ix];
        if token.kind == TokenKind::Op {
            let mut len = self.op_len(ix, end);
            let mut lexeme: String = self.tokens[ix..ix + len].iter().map(|t| t.text).collect();
            // A sign after the operator belongs to the number: `a=-1`.
            while len > 1 && lexeme.ends_with(['-', '+']) && !COMPARE.contains(&lexeme.as_str()) {
                lexeme.pop();
                len -= 1;
            }
            return COMPARE.contains(&lexeme.as_str()).then_some((len, lexeme));
        }
        let word = |ahead: usize| {
            self.tokens[..end].get(ix + ahead).filter(|t| t.kind == TokenKind::Ident).map(|t| t.lower.as_str())
        };
        let matcher = |w: &str| matches!(w, "like" | "ilike" | "glob" | "regexp" | "rlike" | "in");
        let (len, op) = match (word(0)?, word(1)) {
            ("is", Some("not")) if word(2) == Some("distinct") && word(3) == Some("from") => {
                (4, "IS NOT DISTINCT FROM".to_string())
            }
            ("is", Some("distinct")) if word(2) == Some("from") => (3, "IS DISTINCT FROM".to_string()),
            ("is", Some("not")) => (2, "IS NOT".to_string()),
            ("is", _) => (1, "IS".to_string()),
            ("not", Some("similar")) if word(2) == Some("to") => (3, "NOT SIMILAR TO".to_string()),
            ("similar", Some("to")) => (2, "SIMILAR TO".to_string()),
            ("not", Some(w)) if matcher(w) => (2, format!("NOT {}", w.to_uppercase())),
            (w, _) if matcher(w) => (1, w.to_uppercase()),
            _ => return None,
        };
        Some((len, op))
    }

    // `a`, `s.t.a`, `*` or `t.*`.
    fn dotted(&self, range: Range<usize>) -> Option<ExprKind> {
        let mut parts = vec![];
        let mut ix = range.start;
        loop {
            let token = &self.tokens[ix];
            let modified = self.dialect == SqlDialect::ClickHouse
                && self.tokens[..range.end]
                    .get(ix + 1)
                    .is_some_and(|t| matches!(t.lower.as_str(), "except" | "replace" | "apply"));
            if is_op(token, "*") && (ix + 1 == range.end || modified) {
                return Some(ExprKind::Wildcard(parts));
            }
            if !token.is_ident_like() {
                return None;
            }
            parts.push(to_ident(token));
            ix += 1;
            if ix == range.end {
                break;
            }
            if !self.tokens[ix].is_punct(".") || ix + 1 == range.end {
                return None;
            }
            ix += 1;
        }
        let name = parts.pop()?;
        let value = !name.quoted
            && (VALUE_WORDS.contains(&name.value.to_ascii_lowercase().as_str()) || name.value.starts_with('@'));
        (!value || !parts.is_empty()).then_some(ExprKind::Column { qualifier: parts, name })
    }

    fn call(&self, range: Range<usize>) -> Option<ExprKind> {
        let mut name = vec![];
        let mut ix = range.start;
        loop {
            let token = self.tokens[..range.end].get(ix).filter(|t| t.is_ident_like())?;
            name.push(to_ident(token));
            ix += 1;
            if ix + 1 < range.end && self.tokens[ix].is_punct(".") {
                ix += 1;
            } else {
                break;
            }
        }
        let keyword = |ident: &Ident| !ident.quoted && NOT_CALLS.contains(&ident.value.to_ascii_lowercase().as_str());
        if ix >= range.end || !self.tokens[ix].is_punct("(") || self.close_of(ix) != Some(range.end - 1) {
            return None;
        }
        if name.len() == 1 && keyword(&name[0]) {
            return None;
        }
        let (mut args, mut from, mut depth) = (vec![], ix + 1, 0usize);
        for at in ix + 1..range.end - 1 {
            let token = &self.tokens[at];
            let step = nesting(token) + case_nesting(token);
            depth = depth.saturating_add_signed(step);
            if step == 0 && depth == 0 && token.is_punct(",") {
                if from < at {
                    args.push(self.build(from..at));
                }
                from = at + 1;
            }
        }
        if from < range.end - 1 {
            args.push(self.build(from..range.end - 1));
        }
        Some(ExprKind::Call { name, args })
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    thread_local! {
        pub(super) static LEX_PASSES: Cell<usize> = const { Cell::new(0) };
    }

    // code_tokens as it was, lexing the rest again after every dollar-quoted string.
    fn relexed(sql: &str, rules: LexRules) -> Vec<Token<'_>> {
        let mut out = Vec::new();
        let mut from = 0;
        'text: while from < sql.len() {
            for token in tokenize_with(&sql[from..], rules) {
                let (start, end) = (from + token.start, from + token.end);
                if token.kind == TokenKind::Comment {
                    continue;
                }
                let tag = token.text;
                if token.kind == TokenKind::Op && tag.len() > 1 && tag.starts_with('$') && tag.ends_with('$') {
                    let close = dollar_quoted_end(sql.as_bytes(), start);
                    let stop = close.unwrap_or(sql.len());
                    let (text, unterminated) = (&sql[start..stop], close.is_none());
                    out.push(Token {
                        kind: TokenKind::String,
                        text,
                        lower: String::new(),
                        start,
                        end: stop,
                        unterminated,
                    });
                    from = stop;
                    continue 'text;
                }
                out.push(Token { start, end, ..token });
            }
            break;
        }
        whole_words(sql, out)
    }

    #[test]
    fn dollar_quoted_strings_are_lexed_once() {
        let sql = (0..50).map(|n| format!("SELECT $${n}$$, $f$ x $f$ AS a{n};")).collect::<String>();
        let rules = LexRules::of(SqlDialect::Postgres);
        LEX_PASSES.with(|n| n.set(0));
        assert_eq!(code_tokens(&sql, rules), relexed(&sql, rules));
        assert_eq!(LEX_PASSES.with(Cell::get), 1);
    }

    #[test]
    fn tokens_after_a_dollar_quote_match_lexing_the_rest_again() {
        let rules = LexRules::of(SqlDialect::Postgres);
        for sql in [
            "SELECT $$ 'a $$ || 'b' -- c\n, 1",
            "SELECT $$x$$E'\\n', $a$ \"q $a$\" y",
            "SELECT $$a$$ /* $$ */ 1, $t$ unterminated",
            "SELECT $$ -- $$ x, $$é$$café",
            "SELECT $$$$, $1, $_x$ $$ $_x$'s'",
        ] {
            LEX_PASSES.with(|n| n.set(0));
            assert_eq!(code_tokens(sql, rules), relexed(sql, rules), "{sql}");
        }
    }
}
