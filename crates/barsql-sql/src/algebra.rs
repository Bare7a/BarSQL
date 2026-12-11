use std::cell::Cell;
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;

use barsql_core::SqlDialect;

use crate::lang::tokens::TokenKind;
use crate::lex::LexRules;
use crate::select::{
    Alias, Cte, Expr, ExprKind, FromItem, Ident, JoinKind, ParseError, Query, Select, SelectItem, SetExpr, SetOp,
    TableFactor, Top, code_tokens, parse_query,
};

// One operator of a query in relational algebra, with what it works on below it. A table has no symbol and no
// children.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlgebraNode {
    pub op: Operator,
    // The op's sign as drawn.
    pub symbol: &'static str,
    pub detail: String,
    pub children: Vec<AlgebraNode>,
    // What a projection, a grouping or a sort lists, one by one, or the columns a rename names.
    pub items: Vec<Item>,
    // The bytes of the statement this operator comes from.
    pub span: Option<Range<usize>>,
    // The table a leaf reads.
    pub table: Option<TableRef>,
    // How many rows a VALUES leaf has.
    pub rows: Option<usize>,
    // A leaf's alias, which ends its detail.
    pub alias: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Operator {
    Table,
    Select,
    Project,
    // `condition` is ON's text, USING (…), NATURAL or empty.
    Join { kind: JoinKind, condition: String },
    Product,
    Group,
    Sort,
    Limit,
    Distinct,
    Union,
    Intersect,
    Except,
    Rename,
}

impl Operator {
    pub fn symbol(&self) -> &'static str {
        match self {
            Self::Table => "",
            Self::Select => "σ",
            Self::Project => "π",
            Self::Join { .. } => "⋈",
            Self::Product => "×",
            Self::Group => "γ",
            Self::Sort => "τ",
            Self::Limit => "limit",
            Self::Distinct => "δ",
            Self::Union => "∪",
            Self::Intersect => "∩",
            Self::Except => "−",
            Self::Rename => "ρ",
        }
    }

    // A join's kind as written, none for an inner one.
    pub fn join_tag(&self) -> Option<&'static str> {
        let Self::Join { kind, .. } = self else { return None };
        match kind {
            JoinKind::Inner => None,
            JoinKind::Left => Some("LEFT"),
            JoinKind::Right => Some("RIGHT"),
            JoinKind::Full => Some("FULL"),
            JoinKind::Cross => Some("CROSS"),
            JoinKind::Semi => Some("SEMI"),
            JoinKind::Anti => Some("ANTI"),
            JoinKind::CrossApply => Some("CROSS APPLY"),
            JoinKind::OuterApply => Some("OUTER APPLY"),
            JoinKind::Array => Some("ARRAY"),
            JoinKind::LeftArray => Some("LEFT ARRAY"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    // The alias, else the expression as written.
    pub label: String,
    pub expr: String,
    pub source: Source,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    Column { qualifier: Option<String>, name: String },
    // `*`, or `t.*`.
    Wildcard(Option<String>),
    // A function's lowercased name.
    Call(String),
    Expr,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableRef {
    // As written, quotes and all.
    pub name: String,
    // Unquoted, with an empty schema for T-SQL's db..t.
    pub parts: Vec<String>,
    pub alias: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AlgebraError {
    // Not a lone SELECT, or a statement that doesn't return rows.
    NotQuery,
    // The byte where the statement stops making sense.
    Syntax(usize),
}

// A CTE in scope, with its tree once that's built.
#[derive(Clone)]
struct Named {
    name: String,
    columns: Vec<String>,
    node: Option<Rc<AlgebraNode>>,
    size: usize,
}

type Ctes = HashMap<String, Named>;

// Cap on nodes copied by inlining CTEs.
const MAX_INLINED: usize = 4000;

impl AlgebraNode {
    fn new(op: Operator, detail: impl Into<String>, children: Vec<AlgebraNode>) -> Self {
        let (detail, symbol) = (detail.into(), op.symbol());
        Self { op, symbol, detail, children, items: vec![], span: None, table: None, rows: None, alias: None }
    }

    fn items(mut self, items: Vec<Item>) -> Self {
        self.items = items;
        self
    }

    fn span(mut self, span: Option<Range<usize>>) -> Self {
        self.span = span;
        self
    }

    fn size(&self) -> usize {
        1 + self.children.iter().map(Self::size).sum::<usize>()
    }
}

fn list<'a>(texts: impl IntoIterator<Item = &'a str>) -> String {
    texts.into_iter().collect::<Vec<_>>().join(", ")
}

fn spans(spans: impl IntoIterator<Item = Range<usize>>) -> Option<Range<usize>> {
    spans.into_iter().reduce(|a, b| a.start.min(b.start)..a.end.max(b.end))
}

fn values(idents: &[Ident]) -> Vec<String> {
    idents.iter().map(|ident| ident.value.clone()).collect()
}

// The query as a tree, from the tables at the leaves to the last operator at the root: ⋈ joins, σ filters, γ groups,
// π projects, δ removes duplicates, τ sorts. A CTE is inlined where it's used.
pub fn algebra(sql: &str, dialect: SqlDialect) -> Result<AlgebraNode, AlgebraError> {
    let query = parse_query(sql, dialect).map_err(|error| match error {
        ParseError::NotQuery => AlgebraError::NotQuery,
        ParseError::Syntax { at, .. } => AlgebraError::Syntax(at),
    })?;
    Ok(Builder { sql, dialect, inlined: Cell::new(0) }.query(&query, &Ctes::new()))
}

struct Builder<'a> {
    sql: &'a str,
    dialect: SqlDialect,
    inlined: Cell<usize>,
}

impl Builder<'_> {
    fn query(&self, query: &Query, outer: &Ctes) -> AlgebraNode {
        let mut ctes = outer.clone();
        let named = |cte: &Cte, node: Option<AlgebraNode>| Named {
            name: cte.name.value.clone(),
            columns: values(&cte.columns),
            size: node.as_ref().map_or(0, AlgebraNode::size),
            node: node.map(Rc::new),
        };
        // WITH RECURSIVE: every CTE is in scope from the start.
        if query.recursive {
            for cte in &query.ctes {
                ctes.insert(cte.name.value.to_lowercase(), named(cte, None));
            }
        }
        for cte in &query.ctes {
            let node = self.query(&cte.query, &ctes);
            ctes.insert(cte.name.value.to_lowercase(), named(cte, Some(node)));
        }
        // A lone SELECT's TOP picks rows after the sort, as LIMIT does.
        let (mut root, top) = match &query.body {
            SetExpr::Select(select) => (self.select(select, &ctes), select.top.as_ref()),
            body => (self.set_expr(body, &ctes), None),
        };
        if !query.order_by.is_empty() {
            let keys = &query.order_by;
            let sort = |input| {
                let items = keys
                    .iter()
                    .map(|key| Item { label: key.text.clone(), ..item_of(&key.expr, key.text.clone()) })
                    .collect();
                AlgebraNode::new(Operator::Sort, list(keys.iter().map(|key| key.text.as_str())), vec![input])
                    .items(items)
                    .span(spans(keys.iter().map(|key| key.span.clone())))
            };
            // DISTINCT ON keeps each group's first row in this order, so it sorts first.
            let distinct_on = match &query.body {
                SetExpr::Select(select) => select.distinct.as_ref().is_some_and(|distinct| !distinct.on.is_empty()),
                _ => false,
            };
            if distinct_on && let Some(input) = root.children.pop() {
                root.children.push(sort(input));
            } else {
                root = sort(root);
            }
        }
        if let Some(by) = &query.limit_by {
            let offset = by.offset.as_ref().map_or(String::new(), |offset| format!(" OFFSET {}", offset.text));
            let detail = format!("{}{offset} BY {}", by.count.text, list(by.by.iter().map(|e| e.text.as_str())));
            let span = spans([&by.count].into_iter().chain(&by.offset).chain(&by.by).map(|e| e.span.clone()));
            root = AlgebraNode::new(Operator::Limit, detail, vec![root]).span(span);
        }
        if let Some(top) = top {
            root = top_node(top, root);
        }
        if let Some(limit) = &query.limit {
            let mut parts: Vec<String> = limit
                .count
                .iter()
                .map(|count| count.text.clone())
                .chain(limit.offset.iter().map(|offset| format!("OFFSET {}", offset.text)))
                .collect();
            if limit.with_ties {
                parts.push("WITH TIES".into());
            }
            if !parts.is_empty() {
                let span = spans(limit.count.iter().chain(&limit.offset).map(|e| e.span.clone()));
                root = AlgebraNode::new(Operator::Limit, parts.join(" "), vec![root]).span(span);
            }
        }
        root
    }

    fn set_expr(&self, body: &SetExpr, ctes: &Ctes) -> AlgebraNode {
        match body {
            SetExpr::Select(select) => {
                let node = self.select(select, ctes);
                match &select.top {
                    Some(top) => top_node(top, node),
                    None => node,
                }
            }
            SetExpr::Query(query) => self.query(query, ctes),
            SetExpr::SetOp { op, all, left, right, span } => {
                let op = match op {
                    SetOp::Union => Operator::Union,
                    SetOp::Intersect => Operator::Intersect,
                    SetOp::Except => Operator::Except,
                };
                let detail = if *all { "ALL" } else { "" };
                let children = vec![self.set_expr(left, ctes), self.set_expr(right, ctes)];
                AlgebraNode::new(op, detail, children).span(Some(span.clone()))
            }
            SetExpr::Values { rows, span } => {
                let mut leaf = AlgebraNode::new(Operator::Table, "VALUES", vec![]).span(Some(span.clone()));
                leaf.rows = Some(rows.len());
                leaf
            }
        }
    }

    fn select(&self, select: &Select, ctes: &Ctes) -> AlgebraNode {
        let mut root = match select.from.split_first() {
            Some((first, rest)) => rest.iter().fold(self.joins(first, ctes), |left, item| {
                let span = first.span.start..item.span.end;
                AlgebraNode::new(Operator::Product, "", vec![left, self.joins(item, ctes)]).span(Some(span))
            }),
            None => AlgebraNode::new(Operator::Table, "()", vec![]).span(Some(select.span.clone())),
        };
        for filter in [&select.prewhere, &select.filter].into_iter().flatten() {
            root = selection(filter, root);
        }
        if let Some(group) = &select.group_by {
            let mut detail =
                if group.all { "ALL".to_string() } else { list(group.keys.iter().map(|k| k.text.as_str())) };
            for modifier in &group.modifiers {
                detail += &format!(" WITH {modifier}");
            }
            let items = group.keys.iter().map(|key| item_of(key, key.text.clone())).collect();
            root = AlgebraNode::new(Operator::Group, detail, vec![root]).items(items).span(Some(group.span.clone()));
        } else if select.having.is_some() || select.items.iter().any(|item| aggregates(&item.expr, self.dialect)) {
            // One group of every row.
            root = AlgebraNode::new(Operator::Group, "", vec![root]);
        }
        if let Some(having) = &select.having {
            root = selection(having, root);
        }
        let items = select.items.iter().map(select_item).collect();
        let span = spans(select.items.iter().map(|item| item.span.clone()));
        root =
            AlgebraNode::new(Operator::Project, list(select.items.iter().map(|item| item.text.as_str())), vec![root])
                .items(items)
                .span(span);
        if let Some(qualify) = &select.qualify {
            root = selection(qualify, root);
        }
        if let Some(distinct) = &select.distinct {
            let detail = match distinct.on.is_empty() {
                true => String::new(),
                false => format!("ON ({})", list(distinct.on.iter().map(|e| e.text.as_str()))),
            };
            root = AlgebraNode::new(Operator::Distinct, detail, vec![root]).span(Some(distinct.span.clone()));
        }
        root
    }

    fn joins(&self, item: &FromItem, ctes: &Ctes) -> AlgebraNode {
        item.joins.iter().fold(self.factor(&item.factor, ctes), |left, join| {
            let (on, condition) = match (&join.on, join.using.is_empty()) {
                (Some(on), _) => (format!("ON {}", on.text), on.text.clone()),
                (None, false) => {
                    let using = format!("USING ({})", list(join.using.iter().map(|c| c.value.as_str())));
                    (using.clone(), using)
                }
                (None, true) if join.natural => ("NATURAL".into(), "NATURAL".into()),
                (None, true) => (String::new(), String::new()),
            };
            let op = Operator::Join { kind: join.kind, condition };
            let detail = [op.join_tag().unwrap_or(""), on.as_str()]
                .iter()
                .filter(|s| !s.is_empty())
                .copied()
                .collect::<Vec<_>>()
                .join(" ");
            let right = self.factor(&join.factor, ctes);
            AlgebraNode::new(op, detail, vec![left, right]).span(Some(join.span.clone()))
        })
    }

    fn factor(&self, factor: &TableFactor, ctes: &Ctes) -> AlgebraNode {
        let span = Some(factor.span());
        match factor {
            TableFactor::Table { name, alias, .. } => {
                let written = match (name.first(), name.last()) {
                    (Some(first), Some(last)) => self.sql[first.span.start..last.span.end].to_string(),
                    _ => String::new(),
                };
                let cte = match name.as_slice() {
                    [one] => ctes.get(&one.value.to_lowercase()),
                    _ => None,
                };
                if let Some(cte) = cte {
                    return self.inline(cte, &written, alias.as_ref(), span);
                }
                let mut leaf = leaf(&written, alias.as_ref(), span);
                leaf.table = Some(TableRef { name: written, parts: values(name), alias: leaf.alias.clone() });
                leaf
            }
            TableFactor::Derived { query, alias, .. } => renamed(self.query(query, ctes), alias.as_ref(), span),
            TableFactor::Nested { item, alias, .. } => renamed(self.joins(item, ctes), alias.as_ref(), span),
            TableFactor::Function { call, alias, .. } => leaf(&call.text, alias.as_ref(), span),
            TableFactor::Arrays { text, .. } => AlgebraNode::new(Operator::Table, text.clone(), vec![]).span(span),
        }
    }

    // A CTE's tree renamed for this use, or a leaf while unbuilt.
    fn inline(&self, cte: &Named, written: &str, alias: Option<&Alias>, span: Option<Range<usize>>) -> AlgebraNode {
        let inlined = self.inlined.get() + cte.size;
        let Some(node) = cte.node.as_ref().filter(|_| inlined <= MAX_INLINED) else {
            return leaf(written, alias, span);
        };
        self.inlined.set(inlined);
        let (name, columns) = match alias {
            Some(alias) if !alias.columns.is_empty() => (alias.name.value.clone(), values(&alias.columns)),
            Some(alias) => (alias.name.value.clone(), cte.columns.clone()),
            None => (cte.name.clone(), cte.columns.clone()),
        };
        rename(AlgebraNode::clone(node), name, columns, span)
    }
}

fn leaf(text: &str, alias: Option<&Alias>, span: Option<Range<usize>>) -> AlgebraNode {
    let alias = alias.map(|alias| alias.name.value.clone());
    let detail = match &alias {
        Some(alias) => format!("{text} {alias}"),
        None => text.to_string(),
    };
    AlgebraNode { alias, ..AlgebraNode::new(Operator::Table, detail, vec![]).span(span) }
}

fn top_node(top: &Top, input: AlgebraNode) -> AlgebraNode {
    let mut detail = top.count.text.clone();
    if top.percent {
        detail += " PERCENT";
    }
    if top.with_ties {
        detail += " WITH TIES";
    }
    AlgebraNode::new(Operator::Limit, detail, vec![input]).span(Some(top.span.clone()))
}

fn selection(filter: &Expr, input: AlgebraNode) -> AlgebraNode {
    AlgebraNode::new(Operator::Select, filter.text.clone(), vec![input])
        .items(conjuncts(filter))
        .span(Some(filter.span.clone()))
}

// ρ names a subquery or CTE, and its columns.
fn rename(inner: AlgebraNode, name: String, columns: Vec<String>, span: Option<Range<usize>>) -> AlgebraNode {
    let items =
        columns.into_iter().map(|column| Item { label: column.clone(), expr: column, source: Source::Expr }).collect();
    AlgebraNode::new(Operator::Rename, name, vec![inner]).items(items).span(span)
}

fn renamed(inner: AlgebraNode, alias: Option<&Alias>, span: Option<Range<usize>>) -> AlgebraNode {
    match alias {
        Some(alias) => rename(inner, alias.name.value.clone(), values(&alias.columns), span),
        None => inner,
    }
}

fn source_of(expr: &Expr) -> Source {
    let joined = |parts: &[Ident]| {
        (!parts.is_empty()).then(|| parts.iter().map(|part| part.value.as_str()).collect::<Vec<_>>().join("."))
    };
    match &expr.kind {
        ExprKind::Column { qualifier, name } => {
            Source::Column { qualifier: joined(qualifier), name: name.value.clone() }
        }
        ExprKind::Wildcard(qualifier) => Source::Wildcard(joined(qualifier)),
        ExprKind::Call { name, .. } => Source::Call(name.last().map(|n| n.value.to_lowercase()).unwrap_or_default()),
        // `count(*) OVER w` or `sum(x)::int` types as the call.
        ExprKind::Other => {
            let name = expr.text.split_once('(').map_or("", |(name, _)| name.trim_end());
            match !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_') {
                true => Source::Call(name.to_lowercase()),
                false => Source::Expr,
            }
        }
        _ => Source::Expr,
    }
}

const AGGREGATES: &[&str] = &[
    "any_value",
    "array_agg",
    "avg",
    "bit_and",
    "bit_or",
    "bool_and",
    "bool_or",
    "count",
    "count_big",
    "every",
    "group_concat",
    "json_agg",
    "json_arrayagg",
    "json_group_array",
    "json_objectagg",
    "jsonb_agg",
    "listagg",
    "max",
    "min",
    "percentile_cont",
    "percentile_disc",
    "stddev",
    "stddev_pop",
    "stddev_samp",
    "string_agg",
    "sum",
    "uniq",
    "var_pop",
    "var_samp",
    "variance",
];

// Whether `expr` calls an aggregate outside a window and a subquery, as `count(*) + 1` does.
fn aggregates(expr: &Expr, dialect: SqlDialect) -> bool {
    let tokens = code_tokens(&expr.text, LexRules::of(dialect));
    let close = |open: usize| {
        let mut depth = 0usize;
        (open..tokens.len())
            .find(|&ix| {
                depth = match &tokens[ix] {
                    t if t.is_punct("(") => depth + 1,
                    t if t.is_punct(")") => depth.saturating_sub(1),
                    _ => depth,
                };
                depth == 0
            })
            .unwrap_or(tokens.len())
    };
    let opens = |ix: usize| tokens.get(ix).is_some_and(|t| t.is_punct("("));
    let mut ix = 0;
    while ix < tokens.len() {
        let token = &tokens[ix];
        if token.is_punct("(") && tokens.get(ix + 1).is_some_and(|t| t.is_keyword("select") || t.is_keyword("with")) {
            ix = close(ix) + 1;
            continue;
        }
        if token.kind == TokenKind::Ident && AGGREGATES.contains(&token.lower.as_str()) && opens(ix + 1) {
            let mut end = close(ix + 1) + 1;
            loop {
                match tokens.get(end) {
                    Some(t) if t.is_keyword("filter") && opens(end + 1) => end = close(end + 1) + 1,
                    Some(t) if t.is_keyword("within") && opens(end + 2) => end = close(end + 2) + 1,
                    _ => break,
                }
            }
            if !tokens.get(end).is_some_and(|t| t.is_keyword("over")) {
                return true;
            }
        }
        ix += 1;
    }
    false
}

// The conditions a predicate requires together: `a AND b AND c` as three.
fn conjuncts(expr: &Expr) -> Vec<Item> {
    match &expr.kind {
        ExprKind::And(terms) => terms.iter().map(|term| item_of(term, term.text.clone())).collect(),
        _ => vec![item_of(expr, expr.text.clone())],
    }
}

fn item_of(expr: &Expr, text: String) -> Item {
    Item { label: expr.text.clone(), expr: text, source: source_of(expr) }
}

fn select_item(item: &SelectItem) -> Item {
    match &item.alias {
        Some(alias) => Item { label: alias.value.clone(), ..item_of(&item.expr, item.expr.text.clone()) },
        None => item_of(&item.expr, item.expr.text.clone()),
    }
}

// A table's columns as (name, type) pairs.
pub type TableColumns = Vec<(String, String)>;

// A column that leaves an operator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Column {
    // The table or alias it comes from, empty for a computed one.
    pub table: String,
    pub name: String,
    pub data_type: String,
}

// The columns `node` puts out; `lookup` gives a table's (name, type) pairs.
pub fn columns(node: &AlgebraNode, lookup: &dyn Fn(&TableRef) -> Option<TableColumns>) -> Vec<Column> {
    let child = |ix: usize| node.children.get(ix).map(|child| columns(child, lookup)).unwrap_or_default();
    match node.op {
        Operator::Table => {
            let Some(table) = &node.table else { return vec![] };
            let shown = table.alias.clone().or_else(|| table.parts.last().cloned()).unwrap_or_default();
            lookup(table)
                .unwrap_or_default()
                .into_iter()
                .map(|(name, data_type)| Column { table: shown.clone(), name, data_type })
                .collect()
        }
        Operator::Rename => child(0)
            .into_iter()
            .enumerate()
            .map(|(ix, column)| Column {
                table: node.detail.clone(),
                name: node.items.get(ix).map_or(column.name, |item| item.label.clone()),
                data_type: column.data_type,
            })
            .collect(),
        // A group of every row still shows where SQLite's and MySQL's bare columns come from.
        Operator::Group if node.items.is_empty() && node.detail.is_empty() => child(0),
        Operator::Project | Operator::Group => project(&node.items, &child(0)),
        Operator::Join { .. } | Operator::Product => {
            let mut out = child(0);
            out.extend(child(1));
            out
        }
        _ => child(0),
    }
}

fn project(items: &[Item], input: &[Column]) -> Vec<Column> {
    let mut out = vec![];
    for item in items {
        match &item.source {
            Source::Wildcard(qualifier) => out.extend(
                input.iter().filter(|c| qualifier.as_ref().is_none_or(|q| c.table.eq_ignore_ascii_case(q))).cloned(),
            ),
            Source::Column { qualifier, name } => {
                let found = input.iter().find(|c| {
                    c.name.eq_ignore_ascii_case(name)
                        && qualifier.as_ref().is_none_or(|q| c.table.eq_ignore_ascii_case(q))
                });
                // Without an alias it keeps the column's own name, not the `t.name` it was written as.
                let shown = if item.label == item.expr { name.clone() } else { item.label.clone() };
                out.push(Column {
                    table: found.map(|c| c.table.clone()).unwrap_or_default(),
                    name: shown,
                    data_type: found.map(|c| c.data_type.clone()).unwrap_or_default(),
                });
            }
            Source::Call(_) | Source::Expr => {
                let numeric =
                    matches!(&item.source, Source::Call(f) if matches!(f.as_str(), "count" | "sum" | "avg" | "round"));
                let data_type = if numeric { "number" } else { "" }.into();
                out.push(Column { table: String::new(), name: item.label.clone(), data_type });
            }
        }
    }
    out
}
