use std::collections::HashSet;
use std::sync::Arc;

use barsql_core::DriverType;

use super::catalog::{Catalog, OrderedMap, TableBinding};
use super::quoting::is_alias_stop_word;
use super::tokens::{Token, TokenKind, is_keyword, is_punct, next_code_token, prev_code_token, tokenize};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryTableRef {
    pub schema: String,
    pub table: String,
    pub alias: Option<String>,
    // Offset of the FROM, JOIN, UPDATE or INSERT keyword.
    pub index: usize,
    // Span of the table name, for diagnostics and hover.
    pub name_start: usize,
    pub name_end: usize,
    // False when the name didn't resolve against the schema, so it may be a typo.
    pub known: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedQuery {
    pub query_tables: Vec<QueryTableRef>,
    // Keyed by lowercased table name and alias.
    pub bindings: OrderedMap<TableBinding>,
    // CTE names from a leading WITH, offered like tables in FROM/JOIN.
    pub ctes: Vec<String>,
    // Columns of CTEs and derived tables by lowercased name. Empty when opaque, e.g. SELECT *.
    pub virtual_columns: OrderedMap<Vec<String>>,
}

impl ParsedQuery {
    pub fn is_cte(&self, lower: &str) -> bool {
        self.ctes.iter().any(|c| c.to_lowercase() == lower)
    }
}

struct RawRef {
    name1: usize,
    name2: Option<usize>,
    alias: Option<usize>,
    // Last token the ref consumed.
    last: usize,
}

// `name[.name] [AS] [alias]`. A bare alias can't be a reserved word, so `FROM t JOIN` has no alias.
fn read_table_ref(tokens: &[Token], at: usize, allow_alias: bool) -> Option<RawRef> {
    if !tokens[at].is_ident_like() {
        return None;
    }
    let mut last = at;
    let mut name2 = None;
    let mut j = next_code_token(tokens, Some(last));
    if let Some(dot) = j.filter(|&j| tokens[j].is_punct(".")) {
        let Some(k) = next_code_token(tokens, Some(dot)).filter(|&k| tokens[k].is_ident_like()) else {
            // A dangling `schema.` while typing binds the first part only.
            return Some(RawRef { name1: at, name2: None, alias: None, last });
        };
        name2 = Some(k);
        last = k;
        j = next_code_token(tokens, Some(last));
    }
    let mut alias = None;
    if allow_alias && let Some(j) = j {
        let t = &tokens[j];
        if t.is_keyword("as") {
            if let Some(k) = next_code_token(tokens, Some(j)).filter(|&k| tokens[k].is_ident_like()) {
                alias = Some(k);
                last = k;
            }
        } else if t.is_ident_like() && (t.kind == TokenKind::Quoted || !is_alias_stop_word(&t.lower)) {
            alias = Some(j);
            last = j;
        }
    }
    Some(RawRef { name1: at, name2, alias, last })
}

// A keyword like SET, ON or SELECT where a table name would go, as in `DO UPDATE SET`.
fn is_table_name_start(tokens: &[Token], at: usize) -> bool {
    let t = &tokens[at];
    t.kind == TokenKind::Quoted || (t.kind == TokenKind::Ident && !is_alias_stop_word(&t.lower))
}

// The FROM of EXTRACT(YEAR FROM x), TRIM(BOTH ' ' FROM x) or SUBSTRING(x FROM 2): inside parens that
// don't hold a statement.
fn in_function_args(tokens: &[Token], at: usize) -> bool {
    let mut depth = 0;
    for o in (0..at).rev() {
        let t = &tokens[o];
        if t.is_punct(")") {
            depth += 1;
        } else if t.is_punct("(") {
            if depth == 0 {
                let first = next_code_token(tokens, Some(o)).map(|k| &tokens[k]);
                return !first.is_some_and(|f| {
                    f.is_punct("(")
                        || ["select", "with", "values", "table", "delete", "update", "insert", "merge"]
                            .iter()
                            .any(|w| f.is_keyword(w))
                });
            }
            depth -= 1;
        }
    }
    false
}

fn statement_head<'t>(tokens: &'t [Token], at: usize) -> Option<&'t Token<'t>> {
    let start = (0..at).rev().find(|&k| tokens[k].is_punct(";"));
    next_code_token(tokens, start).filter(|&k| k <= at).map(|k| &tokens[k])
}

// UPDATE as an action rather than a statement: FOR UPDATE, ON UPDATE CASCADE, ON DUPLICATE KEY UPDATE,
// triggers' BEFORE UPDATE OF and GRANT UPDATE.
const NON_STATEMENT_UPDATE_PREV: [&str; 10] =
    ["for", "on", "do", "key", "of", "or", "before", "after", "grant", "revoke"];

// System catalogs and temporary tables that the loaded catalog never lists.
fn is_builtin_table(name: &str, schema: Option<&str>) -> bool {
    let name = name.to_lowercase();
    let schema = schema.map(str::to_lowercase);
    name.starts_with(['#', '@'])
        || name.starts_with("pg_")
        || name.starts_with("sqlite_")
        || schema.as_deref().is_some_and(|s| {
            ["information_schema", "pg_catalog", "sys", "mysql", "performance_schema", "system", "temp"].contains(&s)
        })
        || (schema.is_none() && name == "dual")
}

// A set-returning call like generate_series(1, 3) [AS] g[(n)]: the last token it consumed.
fn function_source_end(tokens: &[Token], raw: &RawRef) -> Option<usize> {
    if raw.alias.is_some() {
        return None;
    }
    let open = next_code_token(tokens, Some(raw.last)).filter(|&o| tokens[o].is_punct("("))?;
    let mut last = match_paren(tokens, open).unwrap_or(tokens.len() - 1);
    let mut next = next_code_token(tokens, Some(last));
    if next.is_some_and(|k| tokens[k].is_keyword("as")) {
        next = next_code_token(tokens, next);
    }
    if let Some(alias) = next.filter(|&k| is_table_name_start(tokens, k)) {
        last = alias;
        if let Some(cols) = next_code_token(tokens, Some(alias)).filter(|&k| tokens[k].is_punct("(")) {
            last = match_paren(tokens, cols).unwrap_or(tokens.len() - 1);
        }
    }
    Some(last)
}

fn match_paren(tokens: &[Token], open: usize) -> Option<usize> {
    let mut depth = 0;
    for (i, t) in tokens.iter().enumerate().skip(open) {
        if t.kind != TokenKind::Punct {
            continue;
        }
        if t.text == "(" {
            depth += 1;
        } else if t.text == ")" {
            depth -= 1;
            if depth == 0 {
                return Some(i);
            }
        }
    }
    None
}

// Unaliased expressions and `*` add no column name.
fn extract_projection(tokens: &[Token], start: usize, end: usize) -> Vec<String> {
    let mut cols = Vec::new();
    let mut i = start;
    let mut depth = 0i32;
    while i < end {
        let t = &tokens[i];
        if t.kind == TokenKind::Punct {
            if t.text == "(" {
                depth += 1;
            } else if t.text == ")" {
                depth -= 1;
            }
        } else if depth == 0 && t.is_keyword("select") {
            break;
        }
        i += 1;
    }
    if i >= end {
        return cols;
    }
    let mut at = next_code_token(tokens, Some(i));
    if at.is_some_and(|k| tokens[k].is_keyword("distinct") || tokens[k].is_keyword("all")) {
        at = next_code_token(tokens, at);
    }
    let Some(mut i) = at else { return cols };

    let mut item: Vec<&Token> = Vec::new();
    let flush = |item: &mut Vec<&Token>, cols: &mut Vec<String>| {
        if let Some(last) = item.last().filter(|t| t.is_ident_like()) {
            let prev = item.len().checked_sub(2).map(|p| item[p]);
            let aliased = prev.is_some_and(|p| {
                matches!(p.kind, TokenKind::Ident | TokenKind::Quoted | TokenKind::Number) || p.is_punct(")")
            });
            if (item.len() == 1 || is_punct(prev, ".") || aliased) && !last.is_keyword("as") {
                cols.push(last.ident_text());
            }
        }
        item.clear();
    };

    let mut inner = 0;
    while i < end {
        let t = &tokens[i];
        i += 1;
        if t.kind == TokenKind::Comment {
            continue;
        }
        if t.kind == TokenKind::Punct {
            if t.text == "(" {
                inner += 1;
            } else if t.text == ")" {
                if inner == 0 {
                    break;
                }
                inner -= 1;
            } else if t.text == "," && inner == 0 {
                flush(&mut item, &mut cols);
                continue;
            }
        }
        if inner == 0 && t.is_keyword("from") {
            break;
        }
        item.push(t);
    }
    flush(&mut item, &mut cols);
    cols
}

// Reads a leading WITH only. Bodies are skipped by matching parens, and the main pass finds their refs.
fn collect_ctes(tokens: &[Token], virtual_columns: &mut OrderedMap<Vec<String>>) -> Vec<String> {
    let mut ctes = Vec::new();
    let mut i = next_code_token(tokens, None);
    if !i.is_some_and(|i| tokens[i].is_keyword("with")) {
        return ctes;
    }
    i = next_code_token(tokens, i);
    if i.is_some_and(|i| tokens[i].is_keyword("recursive")) {
        i = next_code_token(tokens, i);
    }
    while let Some(name_ix) = i.filter(|&i| tokens[i].is_ident_like()) {
        let name = tokens[name_ix].ident_text();
        let mut explicit: Option<Vec<String>> = None;
        let mut j = next_code_token(tokens, Some(name_ix));
        if let Some(open) = j.filter(|&j| tokens[j].is_punct("(")) {
            let Some(close) = match_paren(tokens, open) else { break };
            explicit =
                Some(tokens[open + 1..close].iter().filter(|t| t.is_ident_like()).map(Token::ident_text).collect());
            j = next_code_token(tokens, Some(close));
        }
        if !j.is_some_and(|j| tokens[j].is_keyword("as")) {
            break;
        }
        j = next_code_token(tokens, j);
        if j.is_some_and(|j| tokens[j].is_keyword("not")) {
            j = next_code_token(tokens, j);
        }
        if j.is_some_and(|j| tokens[j].is_keyword("materialized")) {
            j = next_code_token(tokens, j);
        }
        let Some(open) = j.filter(|&j| tokens[j].is_punct("(")) else { break };
        // Past `AS (`. The body may still be unterminated while typing.
        ctes.push(name.clone());
        let close = match_paren(tokens, open);
        let body_end = close.unwrap_or(tokens.len());
        let cols = explicit.unwrap_or_else(|| extract_projection(tokens, open + 1, body_end));
        virtual_columns.insert(name.to_lowercase(), cols);
        let Some(close) = close else { break };
        let Some(comma) = next_code_token(tokens, Some(close)).filter(|&c| tokens[c].is_punct(",")) else { break };
        i = next_code_token(tokens, Some(comma));
    }
    ctes
}

pub fn parse_query(sql: &str, catalog: &Catalog) -> Arc<ParsedQuery> {
    catalog.cached_parse(sql, || parse_uncached(sql, catalog))
}

fn parse_uncached(sql: &str, catalog: &Catalog) -> ParsedQuery {
    let tokens = tokenize(sql, Some(&catalog.driver));
    let mut query_tables = Vec::new();
    let mut virtual_columns = OrderedMap::default();

    let push_ref = |query_tables: &mut Vec<QueryTableRef>, kw_offset: usize, raw: &RawRef| {
        let name_tok = &tokens[raw.name2.unwrap_or(raw.name1)];
        let name = name_tok.ident_text();
        let schema_hint = raw.name2.map(|_| tokens[raw.name1].ident_text());
        let binding = catalog.resolve_table_name(&name, schema_hint.as_deref());
        let alias = raw
            .alias
            .map(|a| tokens[a].ident_text())
            .filter(|a| !a.is_empty() && !is_alias_stop_word(&a.to_lowercase()));
        // A lone name matching a schema is a qualifier still being typed, like `FROM public.`, not a typo.
        let known = catalog.lookup_table(&name, schema_hint.as_deref()).is_some()
            || (raw.name2.is_none() && catalog.has_schema_of_tables(&name.to_lowercase()))
            || is_builtin_table(&name, schema_hint.as_deref());
        query_tables.push(QueryTableRef {
            schema: binding.schema,
            table: binding.table,
            alias,
            index: kw_offset,
            name_start: name_tok.start,
            name_end: name_tok.end,
            known,
        });
    };

    for i in 0..tokens.len() {
        let t = &tokens[i];
        if t.kind != TokenKind::Ident {
            continue;
        }
        match t.lower.as_str() {
            "from" | "join" => {
                // The FROM of `IS [NOT] DISTINCT FROM` is a comparison operator, not a table source.
                if t.lower == "from"
                    && (is_keyword(prev_code_token(&tokens, i).map(|p| &tokens[p]), "distinct")
                        || in_function_args(&tokens, i)
                        || is_keyword(statement_head(&tokens, i), "revoke"))
                {
                    continue;
                }
                let join = t.lower == "join";
                // FROM takes a comma list, JOIN a single ref.
                let mut at = next_code_token(&tokens, Some(i));
                loop {
                    if at.is_some_and(|a| tokens[a].is_keyword("lateral")) {
                        at = next_code_token(&tokens, at);
                    }
                    if let Some(open) = at.filter(|&a| tokens[a].is_punct("(")) {
                        // Derived table `(SELECT ...) alias`. The main loop still walks the body for its
                        // inner refs.
                        let Some(close) = match_paren(&tokens, open) else { break };
                        let mut alias_ix = next_code_token(&tokens, Some(close));
                        if alias_ix.is_some_and(|a| tokens[a].is_keyword("as")) {
                            alias_ix = next_code_token(&tokens, alias_ix);
                        }
                        let Some(alias_ix) = alias_ix.filter(|&a| {
                            let a = &tokens[a];
                            a.kind == TokenKind::Quoted || (a.kind == TokenKind::Ident && !is_alias_stop_word(&a.lower))
                        }) else {
                            break;
                        };
                        virtual_columns.insert(
                            tokens[alias_ix].ident_text().to_lowercase(),
                            extract_projection(&tokens, open + 1, close),
                        );
                        if join {
                            break;
                        }
                        let Some(comma) = next_code_token(&tokens, Some(alias_ix)).filter(|&c| tokens[c].is_punct(","))
                        else {
                            break;
                        };
                        at = next_code_token(&tokens, Some(comma));
                        continue;
                    }
                    let Some(a) = at.filter(|&a| is_table_name_start(&tokens, a)) else { break };
                    let Some(raw) = read_table_ref(&tokens, a, true) else { break };
                    let last = match function_source_end(&tokens, &raw) {
                        Some(last) => last,
                        None => {
                            push_ref(&mut query_tables, t.start, &raw);
                            raw.last
                        }
                    };
                    if join {
                        break;
                    }
                    let Some(comma) = next_code_token(&tokens, Some(last)).filter(|&c| tokens[c].is_punct(",")) else {
                        break;
                    };
                    at = next_code_token(&tokens, Some(comma));
                }
            }
            "update" => {
                let prev = prev_code_token(&tokens, i).map(|p| &tokens[p]);
                if prev.is_some_and(|p| p.is_punct(",") || NON_STATEMENT_UPDATE_PREV.iter().any(|w| p.is_keyword(w))) {
                    continue;
                }
                if let Some(raw) = next_code_token(&tokens, Some(i))
                    .filter(|&a| is_table_name_start(&tokens, a))
                    .and_then(|a| read_table_ref(&tokens, a, true))
                {
                    push_ref(&mut query_tables, t.start, &raw);
                }
            }
            "into" => {
                if let Some(p) = prev_code_token(&tokens, i)
                    .filter(|&p| tokens[p].is_keyword("insert") || tokens[p].is_keyword("replace"))
                    && let Some(raw) = next_code_token(&tokens, Some(i)).and_then(|a| read_table_ref(&tokens, a, false))
                {
                    push_ref(&mut query_tables, tokens[p].start, &raw);
                }
            }
            _ => {}
        }
    }

    let mut deduped: Vec<QueryTableRef> = Vec::new();
    let mut seen = HashSet::new();
    for r in query_tables {
        let key = format!("{}|{}|{}", r.schema, r.table, r.alias.as_deref().unwrap_or("")).to_lowercase();
        if seen.insert(key) {
            deduped.push(r);
        }
    }

    let mut bindings = OrderedMap::default();
    for r in &deduped {
        let binding = TableBinding { schema: r.schema.clone(), table: r.table.clone() };
        bindings.insert(r.table.to_lowercase(), binding.clone());
        if let Some(alias) = &r.alias {
            bindings.insert(alias.to_lowercase(), binding);
        }
    }

    let ctes = collect_ctes(&tokens, &mut virtual_columns);
    ParsedQuery { query_tables: deduped, bindings, ctes, virtual_columns }
}

// The names right before a dot, unquoted: `sales` and `o` in `sales.orders o WHERE o.id`.
pub fn qualifiers(sql: &str, driver: Option<&DriverType>) -> Vec<String> {
    let tokens = tokenize(sql, driver);
    tokens
        .windows(2)
        .filter(|pair| pair[0].is_ident_like() && pair[1].is_punct("."))
        .map(|pair| pair[0].ident_text())
        .collect()
}

pub fn resolve_qualifier_to_table(qualifier: &str, parsed: &ParsedQuery, catalog: &Catalog) -> Option<TableBinding> {
    let key = qualifier.to_lowercase();
    // A schema qualifier like `analytics.` should list that schema's tables, not resolve to a same-named
    // alias or table.
    if catalog.has_schema_of_tables(&key) {
        return None;
    }
    if let Some(bound) = parsed.bindings.get(&key) {
        return Some(bound.clone());
    }
    Some(catalog.resolve_table_name(qualifier, None))
}

// `segments` are the unquoted names before the dot, either [qualifier] or [schema, table].
pub fn resolve_dot_completion(segments: &[String], parsed: &ParsedQuery, catalog: &Catalog) -> Option<TableBinding> {
    if segments.len() == 2 {
        return Some(catalog.resolve_table_name(&segments[1], Some(&segments[0])));
    }
    resolve_qualifier_to_table(segments.first()?, parsed, catalog)
}
