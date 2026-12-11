use std::ops::Range;

use barsql_core::{DriverType, SqlDialect};

use crate::lang::quoting::format_sql_identifier;
use crate::lang::tokens::{Token, TokenKind, tokenize_with};
use crate::lex::LexRules;
use crate::select::{self, Expr, ExprKind, Ident, OrderKey, ParseError, SetExpr, SetOp, TableFactor};

// A SELECT as the visual builder edits it; what it can't take apart stays as written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Design {
    // How the SQL kept as written is read.
    pub dialect: SqlDialect,
    pub tables: Vec<Table>,
    // Empty for `*`.
    pub items: Vec<Item>,
    pub distinct: bool,
    pub filters: Vec<Condition>,
    pub group_by: Vec<Operand>,
    pub having: Vec<Condition>,
    pub order_by: Vec<Sort>,
    pub limit: Option<String>,
    pub offset: Option<String>,
}

impl Default for Design {
    fn default() -> Self {
        Self {
            dialect: SqlDialect::Postgres,
            tables: vec![],
            items: vec![],
            distinct: false,
            filters: vec![],
            group_by: vec![],
            having: vec![],
            order_by: vec![],
            limit: None,
            offset: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Table {
    // The schema, or database and schema, it's named with.
    pub qualifier: Vec<String>,
    pub name: String,
    pub alias: Option<String>,
    // How it joins the tables before it; None is a cross join, and always so for the first.
    pub join: Option<Join>,
}

impl Table {
    pub fn key(&self) -> &str {
        self.alias.as_deref().unwrap_or(&self.name)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Join {
    pub kind: JoinKind,
    pub on: Vec<Pair>,
    pub using: Vec<String>,
    // ON terms that aren't one column equal to another.
    pub extra: Vec<String>,
}

impl Join {
    fn is_empty(&self) -> bool {
        self.on.is_empty() && self.using.is_empty() && self.extra.is_empty()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinKind {
    Inner,
    Left,
    Right,
    Full,
}

impl JoinKind {
    const ALL: [Self; 4] = [Self::Inner, Self::Left, Self::Right, Self::Full];

    pub fn keyword(self) -> &'static str {
        match self {
            Self::Inner => "INNER",
            Self::Left => "LEFT",
            Self::Right => "RIGHT",
            Self::Full => "FULL",
        }
    }

    // MySQL has no FULL JOIN.
    pub fn offered(dialect: SqlDialect) -> &'static [Self] {
        match dialect {
            SqlDialect::MySql => &Self::ALL[..3],
            _ => &Self::ALL,
        }
    }
}

// `left = right`, `left` being the joined table's column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pair {
    pub left: ColumnRef,
    pub right: ColumnRef,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnRef {
    pub table: usize,
    pub column: String,
}

impl ColumnRef {
    pub fn new(table: usize, column: impl Into<String>) -> Self {
        Self { table, column: column.into() }
    }

    pub fn same(&self, other: &Self) -> bool {
        self.table == other.table && self.column.eq_ignore_ascii_case(&other.column)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Aggregate {
    Count,
    CountDistinct,
    Sum,
    Avg,
    Min,
    Max,
}

impl Aggregate {
    pub const ALL: [Self; 6] = [Self::Count, Self::CountDistinct, Self::Sum, Self::Avg, Self::Min, Self::Max];

    pub fn name(self) -> &'static str {
        match self {
            Self::Count => "COUNT",
            Self::CountDistinct => "COUNT DISTINCT",
            Self::Sum => "SUM",
            Self::Avg => "AVG",
            Self::Min => "MIN",
            Self::Max => "MAX",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Operand {
    Column(ColumnRef),
    // COUNT(*) when `of` is None.
    Aggregate { func: Aggregate, of: Option<ColumnRef> },
    Expr(String),
    // A picked item by its name in the results.
    Alias(String),
}

impl Operand {
    pub fn column_ref(&self) -> Option<&ColumnRef> {
        match self {
            Self::Column(c) | Self::Aggregate { of: Some(c), .. } => Some(c),
            _ => None,
        }
    }

    fn column_mut(&mut self) -> Option<&mut ColumnRef> {
        match self {
            Self::Column(c) | Self::Aggregate { of: Some(c), .. } => Some(c),
            _ => None,
        }
    }

    pub fn reads(&self, column: &ColumnRef) -> bool {
        self.column_ref().is_some_and(|c| c.same(column))
    }

    pub fn is_aggregate(&self) -> bool {
        matches!(self, Self::Aggregate { .. })
    }

    // An aggregate the builder took apart, or SQL that calls one.
    fn aggregates(&self, dialect: SqlDialect) -> bool {
        match self {
            Self::Aggregate { .. } => true,
            Self::Expr(text) => calls_aggregate(&select::code_tokens(text, LexRules::of(dialect))),
            _ => false,
        }
    }

    // What GROUP BY can take: no aggregate, window, constant or position.
    fn groups(&self, dialect: SqlDialect) -> bool {
        match self {
            Self::Column(_) => true,
            Self::Expr(text) => {
                let tokens = select::code_tokens(text, LexRules::of(dialect));
                let constant =
                    matches!(tokens.as_slice(), [one] if matches!(one.kind, TokenKind::Number | TokenKind::String));
                !constant && !calls_aggregate(&tokens) && !tokens.iter().any(|t| t.is_keyword("over"))
            }
            Self::Aggregate { .. } | Self::Alias(_) => false,
        }
    }

    // As SQL, with each column written by `column`.
    pub fn format_with(&self, column: impl Fn(&ColumnRef) -> String) -> String {
        match self {
            Self::Column(c) => column(c),
            Self::Aggregate { func, of } => {
                let arg = of.as_ref().map_or_else(|| "*".to_string(), &column);
                match func {
                    Aggregate::CountDistinct => format!("COUNT(DISTINCT {arg})"),
                    func => format!("{}({arg})", func.name()),
                }
            }
            Self::Expr(text) | Self::Alias(text) => text.clone(),
        }
    }
}

// Aggregates the engines share, and common ones of their own.
const AGGREGATES: &[&str] = &[
    "approx_count_distinct",
    "argmax",
    "argmin",
    "array_agg",
    "avg",
    "avgif",
    "bit_and",
    "bit_or",
    "bit_xor",
    "bool_and",
    "bool_or",
    "checksum_agg",
    "corr",
    "count",
    "count_big",
    "countif",
    "covar_pop",
    "covar_samp",
    "every",
    "group_concat",
    "grouparray",
    "groupuniqarray",
    "json_agg",
    "json_arrayagg",
    "json_object_agg",
    "json_objectagg",
    "jsonb_agg",
    "jsonb_object_agg",
    "listagg",
    "max",
    "maxif",
    "median",
    "min",
    "minif",
    "mode",
    "percentile_cont",
    "percentile_disc",
    "quantile",
    "quantiles",
    "stddev",
    "stddev_pop",
    "stddev_samp",
    "stdev",
    "stdevp",
    "string_agg",
    "sum",
    "sumif",
    "topk",
    "uniq",
    "uniqexact",
    "var",
    "var_pop",
    "var_samp",
    "variance",
    "varp",
    "xmlagg",
];

// A call to an aggregate that isn't a window function's.
fn calls_aggregate(tokens: &[Token]) -> bool {
    (0..tokens.len()).any(|ix| {
        let token = &tokens[ix];
        if token.kind != TokenKind::Ident || !tokens.get(ix + 1).is_some_and(|t| t.is_punct("(")) {
            return false;
        }
        if !AGGREGATES.contains(&token.lower.as_str()) || (ix > 0 && tokens[ix - 1].is_punct(".")) {
            return false;
        }
        let (mut depth, mut commas, mut end) = (0usize, 0usize, tokens.len());
        for (at, token) in tokens.iter().enumerate().skip(ix + 1) {
            if token.is_punct("(") {
                depth += 1;
            } else if token.is_punct(")") {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    end = at;
                    break;
                }
            } else if depth == 1 && token.is_punct(",") {
                commas += 1;
            }
        }
        // SQLite's MIN(a, b) and MAX(a, b) compare their arguments.
        let scalar = matches!(token.lower.as_str(), "min" | "max") && commas > 0;
        let mut next = end + 1;
        if tokens.get(next).is_some_and(|t| t.is_keyword("filter")) {
            next += 1;
            let mut depth = 0usize;
            while let Some(token) = tokens.get(next) {
                next += 1;
                depth = match () {
                    _ if token.is_punct("(") => depth + 1,
                    _ if token.is_punct(")") => depth.saturating_sub(1),
                    _ => depth,
                };
                if depth == 0 {
                    break;
                }
            }
        }
        !scalar && !tokens.get(next).is_some_and(|t| t.is_keyword("over"))
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Item {
    // `*`, or one table's `t.*`.
    All(Option<usize>),
    Value { value: Operand, alias: Option<String> },
}

impl Item {
    pub fn column(column: ColumnRef) -> Self {
        Self::Value { value: Operand::Column(column), alias: None }
    }

    pub fn value(&self) -> Option<&Operand> {
        match self {
            Self::Value { value, .. } => Some(value),
            Self::All(_) => None,
        }
    }

    pub fn is_aggregate(&self) -> bool {
        self.value().is_some_and(Operand::is_aggregate)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Like,
    NotLike,
    ILike,
    NotILike,
    In,
    NotIn,
    IsNull,
    IsNotNull,
}

impl Op {
    pub fn sql(self) -> &'static str {
        match self {
            Self::Eq => "=",
            Self::Ne => "<>",
            Self::Lt => "<",
            Self::Le => "<=",
            Self::Gt => ">",
            Self::Ge => ">=",
            Self::Like => "LIKE",
            Self::NotLike => "NOT LIKE",
            Self::ILike => "ILIKE",
            Self::NotILike => "NOT ILIKE",
            Self::In => "IN",
            Self::NotIn => "NOT IN",
            Self::IsNull => "IS NULL",
            Self::IsNotNull => "IS NOT NULL",
        }
    }

    pub fn takes_value(self) -> bool {
        !matches!(self, Self::IsNull | Self::IsNotNull)
    }

    const ALL: [Self; 14] = [
        Self::Eq,
        Self::Ne,
        Self::Lt,
        Self::Le,
        Self::Gt,
        Self::Ge,
        Self::Like,
        Self::NotLike,
        Self::ILike,
        Self::NotILike,
        Self::In,
        Self::NotIn,
        Self::IsNull,
        Self::IsNotNull,
    ];

    pub fn offered(dialect: SqlDialect) -> Vec<Self> {
        let ilike = matches!(dialect, SqlDialect::Postgres | SqlDialect::ClickHouse);
        Self::ALL.into_iter().filter(|op| ilike || !matches!(op, Self::ILike | Self::NotILike)).collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Condition {
    // `value` is SQL as typed, left out of the query while empty.
    Compare { left: Operand, op: Op, value: String },
    Raw(String),
}

impl Condition {
    fn left(&self) -> Option<&Operand> {
        match self {
            Self::Compare { left, .. } => Some(left),
            Self::Raw(_) => None,
        }
    }

    pub fn complete(&self) -> bool {
        match self {
            Self::Compare { op, value, .. } => !op.takes_value() || !value.trim().is_empty(),
            Self::Raw(text) => !text.trim().is_empty(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sort {
    pub by: Operand,
    pub desc: bool,
    // NULLS FIRST and the like, as written.
    pub extra: String,
}

impl Design {
    // Another copy of a table gets a numbered alias.
    pub fn add_table(&mut self, qualifier: Vec<String>, name: &str) -> usize {
        let taken = |key: &str, tables: &[Table]| tables.iter().any(|t| t.key().eq_ignore_ascii_case(key));
        let alias = match taken(name, &self.tables) {
            true => (2..).map(|n| format!("{name}{n}")).find(|alias| !taken(alias, &self.tables)),
            false => None,
        };
        self.tables.push(Table { qualifier, name: name.to_string(), alias, join: None });
        self.tables.len() - 1
    }

    // Takes what reads the table with it.
    pub fn remove_table(&mut self, ix: usize) {
        if ix >= self.tables.len() {
            return;
        }
        let was = self.aggregated();
        self.tables.remove(ix);
        let gone = |operand: &Operand| operand.column_ref().is_some_and(|c| c.table == ix);
        self.items.retain(|item| match item {
            Item::All(table) => *table != Some(ix),
            Item::Value { value, .. } => !gone(value),
        });
        for list in [&mut self.filters, &mut self.having] {
            list.retain(|condition| !condition.left().is_some_and(&gone));
        }
        self.group_by.retain(|key| !gone(key));
        self.order_by.retain(|sort| !gone(&sort.by));
        for table in &mut self.tables {
            if let Some(join) = &mut table.join {
                join.on.retain(|pair| pair.left.table != ix && pair.right.table != ix);
            }
        }
        self.each_ref(&mut |table| {
            if *table > ix {
                *table -= 1;
            }
        });
        if let Some(first) = self.tables.first_mut() {
            first.join = None;
        }
        for table in &mut self.tables {
            if table.join.as_ref().is_some_and(Join::is_empty) {
                table.join = None;
            }
        }
        self.prune_aliases();
        self.regroup(was);
    }

    fn each_ref(&mut self, f: &mut dyn FnMut(&mut usize)) {
        fn operand(operand: &mut Operand, f: &mut dyn FnMut(&mut usize)) {
            if let Some(column) = operand.column_mut() {
                f(&mut column.table);
            }
        }
        for item in &mut self.items {
            match item {
                Item::All(Some(table)) => f(table),
                Item::All(None) => {}
                Item::Value { value, .. } => operand(value, f),
            }
        }
        for condition in self.filters.iter_mut().chain(self.having.iter_mut()) {
            if let Condition::Compare { left, .. } = condition {
                operand(left, f);
            }
        }
        for key in &mut self.group_by {
            operand(key, f);
        }
        for sort in &mut self.order_by {
            operand(&mut sort.by, f);
        }
        for join in self.tables.iter_mut().filter_map(|table| table.join.as_mut()) {
            for pair in &mut join.on {
                f(&mut pair.left.table);
                f(&mut pair.right.table);
            }
        }
    }

    pub fn picked(&self, column: &ColumnRef) -> bool {
        self.items.iter().filter_map(Item::value).any(|value| value.reads(column))
    }

    pub fn aggregate_of(&self, column: &ColumnRef) -> Option<Aggregate> {
        self.items.iter().filter_map(Item::value).find_map(|value| match value {
            Operand::Aggregate { func, of: Some(c) } if c.same(column) => Some(*func),
            _ => None,
        })
    }

    pub fn sort_of(&self, column: &ColumnRef) -> Option<bool> {
        self.order_by.iter().find(|sort| matches!(&sort.by, Operand::Column(c) if c.same(column))).map(|sort| sort.desc)
    }

    pub fn filters_on(&self, column: &ColumnRef) -> bool {
        self.filters.iter().chain(&self.having).filter_map(Condition::left).any(|left| left.reads(column))
    }

    // Picked, joined on, filtered, grouped or sorted by.
    pub fn uses(&self, column: &ColumnRef) -> bool {
        let joined = self.tables.iter().enumerate().any(|(ix, table)| {
            table.join.as_ref().is_some_and(|join| {
                let using = (column.table == ix || column.table + 1 == ix)
                    && join.using.iter().any(|name| name.eq_ignore_ascii_case(&column.column));
                using || join.on.iter().any(|pair| pair.left.same(column) || pair.right.same(column))
            })
        });
        joined
            || self.picked(column)
            || self.filters_on(column)
            || self.group_by.iter().any(|key| key.reads(column))
            || self.order_by.iter().any(|sort| sort.by.reads(column))
    }

    // Picks the column, or drops every item that reads it.
    pub fn toggle_column(&mut self, column: ColumnRef) {
        let was = self.aggregated();
        let before = self.items.len();
        self.items.retain(|item| !item.value().is_some_and(|value| value.reads(&column)));
        if self.items.len() == before {
            self.items.push(Item::column(column));
        }
        self.prune_aliases();
        self.regroup(was);
    }

    // Joins the later table on the pair; false if it already is, or both are one table.
    pub fn link(&mut self, a: ColumnRef, b: ColumnRef) -> bool {
        let len = self.tables.len();
        if a.table == b.table || a.table >= len || b.table >= len {
            return false;
        }
        let (earlier, later) = if a.table < b.table { (a, b) } else { (b, a) };
        // USING joins a table to the one before it on the columns of one name.
        let same = earlier.table + 1 == later.table && earlier.column.eq_ignore_ascii_case(&later.column);
        let join = self.tables[later.table].join.get_or_insert_with(|| Join {
            kind: JoinKind::Inner,
            on: vec![],
            using: vec![],
            extra: vec![],
        });
        if same && join.using.iter().any(|name| name.eq_ignore_ascii_case(&later.column)) {
            return false;
        }
        if same && !join.using.is_empty() && join.on.is_empty() {
            join.using.push(later.column);
            return true;
        }
        // ON and USING don't mix, so USING's columns become pairs.
        for column in std::mem::take(&mut join.using) {
            join.on.push(Pair {
                left: ColumnRef::new(later.table, &column),
                right: ColumnRef::new(later.table - 1, column),
            });
        }
        let exists = join.on.iter().any(|pair| {
            (pair.left.same(&later) && pair.right.same(&earlier))
                || (pair.left.same(&earlier) && pair.right.same(&later))
        });
        if exists {
            return false;
        }
        join.on.push(Pair { left: later, right: earlier });
        true
    }

    pub fn set_join_kind(&mut self, table: usize, kind: JoinKind) {
        if let Some(join) = self.tables.get_mut(table).and_then(|t| t.join.as_mut()) {
            join.kind = kind;
        }
    }

    // None turns an aggregate back into its column, which COUNT(*) hasn't.
    pub fn set_aggregate(&mut self, item: usize, func: Option<Aggregate>) {
        let was = self.aggregated();
        let Some(Item::Value { value, .. }) = self.items.get_mut(item) else { return };
        let next = match (value.clone(), func) {
            (Operand::Column(c) | Operand::Aggregate { of: Some(c), .. }, Some(func)) => {
                Operand::Aggregate { func, of: Some(c) }
            }
            (Operand::Aggregate { of: Some(c), .. }, None) => Operand::Column(c),
            _ => return,
        };
        // An aggregated column stops grouping, unless another item still picks it.
        if let Operand::Column(c) = std::mem::replace(value, next) {
            self.group_by.retain(|key| !matches!(key, Operand::Column(k) if k.same(&c)));
        }
        self.regroup(was);
    }

    pub fn remove_item(&mut self, ix: usize) {
        if ix < self.items.len() {
            let was = self.aggregated();
            self.items.remove(ix);
            self.prune_aliases();
            self.regroup(was);
        }
    }

    pub fn move_item(&mut self, from: usize, to: usize) {
        if shift(&mut self.items, from, to) {
            self.regroup(self.aggregated());
        }
    }

    pub fn add_item(&mut self, item: Item) {
        let was = self.aggregated();
        self.items.push(item);
        self.regroup(was);
    }

    // Sorts, keys and filters by the old name follow it, or read the value once the name goes.
    pub fn set_alias(&mut self, ix: usize, alias: String) {
        let Some(Item::Value { value, alias: slot }) = self.items.get_mut(ix) else { return };
        let alias = Some(alias).filter(|alias| !alias.trim().is_empty());
        let (old, value) = (std::mem::replace(slot, alias.clone()), value.clone());
        let Some(old) = old.filter(|old| alias.as_ref() != Some(old)) else { return };
        let to = alias.map_or(value, Operand::Alias);
        let named = |operand: &Operand| matches!(operand, Operand::Alias(name) if name.eq_ignore_ascii_case(&old));
        for operand in self.alias_refs() {
            if named(operand) {
                *operand = to.clone();
            }
        }
    }

    // Wherever a picked item can be named by its alias.
    fn alias_refs(&mut self) -> impl Iterator<Item = &mut Operand> {
        let conditions =
            self.filters.iter_mut().chain(self.having.iter_mut()).filter_map(|condition| match condition {
                Condition::Compare { left, .. } => Some(left),
                Condition::Raw(_) => None,
            });
        conditions.chain(self.group_by.iter_mut()).chain(self.order_by.iter_mut().map(|sort| &mut sort.by))
    }

    // Drops what names an alias no item has any more.
    fn prune_aliases(&mut self) {
        let names: Vec<String> = self
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Value { alias: Some(alias), .. } => Some(alias.to_lowercase()),
                _ => None,
            })
            .collect();
        let stale =
            |operand: &Operand| matches!(operand, Operand::Alias(name) if !names.contains(&name.to_lowercase()));
        for list in [&mut self.filters, &mut self.having] {
            list.retain(|condition| !condition.left().is_some_and(&stale));
        }
        self.group_by.retain(|key| !stale(key));
        self.order_by.retain(|sort| !stale(&sort.by));
    }

    // Whether anything aggregates: a picked value, a group filter or a sort.
    pub fn aggregated(&self) -> bool {
        let dialect = self.dialect;
        let having = self.having.iter().any(|condition| match condition {
            Condition::Compare { left, .. } => left.aggregates(dialect),
            Condition::Raw(text) => calls_aggregate(&select::code_tokens(text, LexRules::of(dialect))),
        });
        self.items.iter().filter_map(Item::value).any(|value| value.aggregates(dialect))
            || having
            || self.order_by.iter().any(|sort| sort.by.aggregates(dialect))
    }

    // Sorts by the column, the other way round, or not at all.
    pub fn sort_column(&mut self, column: ColumnRef, desc: Option<bool>) {
        let at = self.order_by.iter().position(|sort| matches!(&sort.by, Operand::Column(c) if c.same(&column)));
        match (at, desc) {
            (Some(at), Some(desc)) => self.order_by[at].desc = desc,
            (Some(at), None) => {
                self.order_by.remove(at);
            }
            (None, Some(desc)) => self.order_by.push(Sort { by: Operand::Column(column), desc, extra: String::new() }),
            (None, None) => {}
        }
    }

    // Picked values group while anything aggregates; keys no item picks stay.
    fn regroup(&mut self, was: bool) {
        let now = self.aggregated();
        if !was && !now {
            return;
        }
        let mut plain: Vec<Operand> = vec![];
        for value in self.items.iter().filter_map(Item::value) {
            if value.groups(self.dialect) && !plain.contains(value) {
                plain.push(value.clone());
            }
        }
        let extras: Vec<Operand> = self.group_by.iter().filter(|key| !plain.contains(key)).cloned().collect();
        self.group_by = if now { plain.into_iter().chain(extras).collect() } else { extras };
    }

    pub fn item_label(&self, item: &Item, driver: &DriverType) -> String {
        let render = Render::new(self, driver);
        match item {
            Item::Value { value, .. } => render.operand(value),
            all => render.item(all),
        }
    }
}

// Moves the entry at `from` into `to`'s place; false when nothing moves.
pub fn shift<T>(list: &mut Vec<T>, from: usize, to: usize) -> bool {
    if from >= list.len() || to >= list.len() || from == to {
        return false;
    }
    let moved = list.remove(from);
    list.insert(to, moved);
    true
}

// Items on one line up to here, else one a line.
const LINE: usize = 80;

pub fn render(design: &Design, driver: &DriverType) -> String {
    Render::new(design, driver).query()
}

struct Render<'a> {
    design: &'a Design,
    driver: &'a DriverType,
    dialect: SqlDialect,
}

impl<'a> Render<'a> {
    fn new(design: &'a Design, driver: &'a DriverType) -> Self {
        Self { design, driver, dialect: driver.dialect().unwrap_or(SqlDialect::Postgres) }
    }

    fn ident(&self, name: &str) -> String {
        format_sql_identifier(name, self.driver)
    }

    fn table_name(&self, table: &Table) -> String {
        table.qualifier.iter().chain([&table.name]).map(|part| self.ident(part)).collect::<Vec<_>>().join(".")
    }

    // What table `ix`'s columns are qualified with: its alias, or its name, with the schema if two share it.
    fn reference(&self, ix: usize) -> String {
        let Some(table) = self.design.tables.get(ix) else { return String::new() };
        if let Some(alias) = &table.alias {
            return self.ident(alias);
        }
        let twin = self
            .design
            .tables
            .iter()
            .enumerate()
            .any(|(other, t)| other != ix && t.alias.is_none() && t.name.eq_ignore_ascii_case(&table.name));
        if twin { self.table_name(table) } else { self.ident(&table.name) }
    }

    fn column(&self, column: &ColumnRef) -> String {
        let name = self.ident(&column.column);
        match self.design.tables.len() > 1 {
            true => format!("{}.{name}", self.reference(column.table)),
            false => name,
        }
    }

    fn operand(&self, operand: &Operand) -> String {
        match operand {
            Operand::Alias(name) => self.ident(name),
            operand => operand.format_with(|column| self.column(column)),
        }
    }

    fn item(&self, item: &Item) -> String {
        match item {
            Item::All(None) => "*".into(),
            Item::All(Some(table)) => format!("{}.*", self.reference(*table)),
            Item::Value { value, alias: Some(alias) } => format!("{} AS {}", self.operand(value), self.ident(alias)),
            Item::Value { value, alias: None } => self.operand(value),
        }
    }

    fn source(&self, table: &Table) -> String {
        match &table.alias {
            Some(alias) => format!("{} {}", self.table_name(table), self.ident(alias)),
            None => self.table_name(table),
        }
    }

    fn join(&self, table: &Table) -> String {
        let source = self.source(table);
        let Some(join) = table.join.as_ref().filter(|join| !join.is_empty()) else {
            return format!("CROSS JOIN {source}");
        };
        let head = format!("{} JOIN {source}", join.kind.keyword());
        if !join.using.is_empty() {
            let columns: Vec<String> = join.using.iter().map(|c| self.ident(c)).collect();
            return format!("{head} USING ({})", columns.join(", "));
        }
        let alone = join.on.len() + join.extra.len() == 1;
        let pairs = join.on.iter().map(|pair| format!("{} = {}", self.column(&pair.left), self.column(&pair.right)));
        let terms: Vec<String> = pairs.chain(join.extra.iter().map(|raw| self.raw(raw, alone))).collect();
        format!("{head} ON {}", terms.join(" AND "))
    }

    fn raw(&self, text: &str, alone: bool) -> String {
        if alone || !has_or(text, self.dialect) { text.trim().to_string() } else { format!("({})", text.trim()) }
    }

    fn condition(&self, condition: &Condition, alone: bool) -> String {
        match condition {
            Condition::Compare { left, op, value } => {
                let left = self.operand(left);
                let value = value.trim();
                match op {
                    Op::IsNull | Op::IsNotNull => format!("{left} {}", op.sql()),
                    Op::In | Op::NotIn if !(value.starts_with('(') && value.ends_with(')')) => {
                        format!("{left} {} ({value})", op.sql())
                    }
                    op => format!("{left} {} {value}", op.sql()),
                }
            }
            Condition::Raw(text) => self.raw(text, alone),
        }
    }

    fn conditions(&self, head: &str, list: &[Condition]) -> Option<String> {
        let shown: Vec<&Condition> = list.iter().filter(|c| c.complete()).collect();
        let alone = shown.len() == 1;
        let terms: Vec<String> = shown.into_iter().map(|c| self.condition(c, alone)).collect();
        (!terms.is_empty()).then(|| format!("{head} {}", terms.join("\n  AND ")))
    }

    fn sort(&self, sort: &Sort) -> String {
        let mut out = self.operand(&sort.by);
        if sort.desc {
            out.push_str(" DESC");
        }
        if !sort.extra.is_empty() {
            out.push(' ');
            out.push_str(&sort.extra);
        }
        out
    }

    fn query(&self) -> String {
        let design = self.design;
        let tsql = self.dialect == SqlDialect::TSql;
        let limit = design.limit.as_deref().map(str::trim).filter(|l| !l.is_empty());
        let offset = design.offset.as_deref().map(str::trim).filter(|o| !o.is_empty());
        let mut head = String::from("SELECT");
        if design.distinct {
            head.push_str(" DISTINCT");
        }
        if tsql
            && offset.is_none()
            && let Some(limit) = limit
        {
            match limit.chars().all(|c| c.is_ascii_digit()) {
                true => head.push_str(&format!(" TOP {limit}")),
                false => head.push_str(&format!(" TOP ({limit})")),
            }
        }
        // MySQL takes a bare `*` only first, so a later one names each table's.
        let every = || match design.tables.is_empty() {
            true => "*".to_string(),
            false => {
                (0..design.tables.len()).map(|ix| format!("{}.*", self.reference(ix))).collect::<Vec<_>>().join(", ")
            }
        };
        let items: Vec<String> = match design.items.is_empty() {
            true => vec!["*".into()],
            false => design
                .items
                .iter()
                .enumerate()
                .map(|(ix, item)| match item {
                    Item::All(None) if ix > 0 && self.dialect == SqlDialect::MySql => every(),
                    item => self.item(item),
                })
                .collect(),
        };
        let mut clauses = vec![list(&head, &items)];
        if let Some((first, rest)) = design.tables.split_first() {
            clauses.push(format!("FROM {}", self.source(first)));
            clauses.extend(rest.iter().map(|table| self.join(table)));
        }
        clauses.extend(self.conditions("WHERE", &design.filters));
        if !design.group_by.is_empty() {
            let keys: Vec<String> = design.group_by.iter().map(|key| self.operand(key)).collect();
            clauses.push(list("GROUP BY", &keys));
        }
        clauses.extend(self.conditions("HAVING", &design.having));
        let mut sorts: Vec<String> = design.order_by.iter().map(|sort| self.sort(sort)).collect();
        // OFFSET needs an ORDER BY, which DISTINCT keeps to the select list.
        if tsql && offset.is_some() && sorts.is_empty() {
            sorts.push(if design.distinct { "1" } else { "(SELECT NULL)" }.into());
        }
        if !sorts.is_empty() {
            clauses.push(list("ORDER BY", &sorts));
        }
        match (tsql, limit, offset) {
            (true, limit, Some(offset)) => {
                let fetch = limit.map(|limit| format!(" FETCH NEXT {limit} ROWS ONLY")).unwrap_or_default();
                clauses.push(format!("OFFSET {offset} ROWS{fetch}"));
            }
            (true, ..) => {}
            (false, Some(limit), Some(offset)) => clauses.push(format!("LIMIT {limit} OFFSET {offset}")),
            (false, Some(limit), None) => clauses.push(format!("LIMIT {limit}")),
            (false, None, Some(offset)) => clauses.push(match self.dialect {
                SqlDialect::MySql => format!("LIMIT 18446744073709551615 OFFSET {offset}"),
                SqlDialect::Sqlite => format!("LIMIT -1 OFFSET {offset}"),
                _ => format!("OFFSET {offset}"),
            }),
            (false, None, None) => {}
        }
        clauses.join("\n")
    }
}

fn list(head: &str, items: &[String]) -> String {
    let line = format!("{head} {}", items.join(", "));
    match line.len() <= LINE && !line.contains('\n') {
        true => line,
        false => format!("{head}\n  {}", items.join(",\n  ")),
    }
}

// An OR at the top, which needs parentheses beside an AND; MySQL's `||` is one too.
fn has_or(text: &str, dialect: SqlDialect) -> bool {
    let mut depth = 0usize;
    for token in tokenize_with(text, LexRules::of(dialect)) {
        if token.is_punct("(") {
            depth += 1;
        } else if token.is_punct(")") {
            depth = depth.saturating_sub(1);
        } else if depth == 0
            && (token.is_keyword("or")
                || token.is_keyword("xor")
                || (dialect == SqlDialect::MySql && token.kind == TokenKind::Op && token.text == "||"))
        {
            return true;
        }
    }
    false
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportError {
    // Not one SELECT.
    NotQuery,
    // Where the parser stopped.
    Syntax(usize),
    // The SQL that the builder has no way to show, like UNION or a subquery in FROM.
    Unsupported(String),
}

impl From<ParseError> for ImportError {
    fn from(error: ParseError) -> Self {
        match error {
            ParseError::NotQuery => Self::NotQuery,
            ParseError::Syntax { at, .. } => Self::Syntax(at),
        }
    }
}

fn unsupported<T>(what: &str) -> Result<T, ImportError> {
    Err(ImportError::Unsupported(what.into()))
}

// `columns` lists a table's columns once they're loaded, to tell which table an unqualified name belongs to.
pub fn import(
    sql: &str,
    driver: &DriverType,
    columns: &dyn Fn(&Table) -> Option<Vec<String>>,
) -> Result<Design, ImportError> {
    if sql.trim().is_empty() {
        return Ok(Design::default());
    }
    let dialect = driver.dialect().unwrap_or(SqlDialect::Postgres);
    let query = select::parse_query(sql, dialect)?;
    if let Some(clause) = query.skipped.first() {
        return unsupported(clause);
    }
    if !query.ctes.is_empty() {
        return unsupported("WITH");
    }
    if query.limit_by.is_some() {
        return unsupported("LIMIT … BY");
    }
    let select = match query.body {
        SetExpr::Select(select) => *select,
        SetExpr::SetOp { op, .. } => {
            return unsupported(match op {
                SetOp::Union => "UNION",
                SetOp::Intersect => "INTERSECT",
                SetOp::Except => "EXCEPT",
            });
        }
        SetExpr::Values { .. } => return unsupported("VALUES"),
        SetExpr::Query(_) => return unsupported("(SELECT …)"),
    };
    let mut reader = Import { sql, dialect, tables: vec![], columns: vec![], aliases: vec![] };
    // A comma binds looser than JOIN, except in SQLite, so `a, b RIGHT JOIN c` isn't one chain.
    let outer = |join: &select::Join| match join.kind {
        select::JoinKind::Right => Some("FROM …, … RIGHT JOIN"),
        select::JoinKind::Full => Some("FROM …, … FULL JOIN"),
        _ => None,
    };
    if dialect != SqlDialect::Sqlite
        && let Some(what) = select.from.iter().skip(1).find_map(|item| item.joins.iter().find_map(outer))
    {
        return unsupported(what);
    }
    let mut joins = vec![];
    for item in select.from {
        reader.table(item.factor)?;
        for join in item.joins {
            if join.natural {
                return unsupported("NATURAL JOIN");
            }
            if let Some(hint) = &join.hint {
                return unsupported(&if hint.ends_with("JOIN") { hint.clone() } else { format!("{hint} JOIN") });
            }
            let kind = match join.kind {
                select::JoinKind::Inner => Some(JoinKind::Inner),
                select::JoinKind::Left => Some(JoinKind::Left),
                select::JoinKind::Right => Some(JoinKind::Right),
                select::JoinKind::Full => Some(JoinKind::Full),
                // MySQL and SQLite take an ON or USING on a CROSS JOIN, which makes it an inner join.
                select::JoinKind::Cross if join.on.is_some() || !join.using.is_empty() => Some(JoinKind::Inner),
                select::JoinKind::Cross => None,
                select::JoinKind::Semi => return unsupported("SEMI JOIN"),
                select::JoinKind::Anti => return unsupported("ANTI JOIN"),
                select::JoinKind::CrossApply => return unsupported("CROSS APPLY"),
                select::JoinKind::OuterApply => return unsupported("OUTER APPLY"),
                select::JoinKind::Array | select::JoinKind::LeftArray => return unsupported("ARRAY JOIN"),
            };
            reader.table(join.factor)?;
            joins.push((reader.tables.len() - 1, kind, join.on, join.using));
        }
    }
    reader.columns = reader.tables.iter().map(columns).collect();
    for (at, kind, on, using) in joins {
        reader.tables[at].join = kind.and_then(|kind| reader.join(kind, on, &using));
    }
    let mut design = Design { dialect, ..Design::default() };
    if let Some(distinct) = select.distinct {
        if !distinct.on.is_empty() {
            return unsupported("DISTINCT ON");
        }
        design.distinct = true;
    }
    if select.prewhere.is_some() {
        return unsupported("PREWHERE");
    }
    if select.qualify.is_some() {
        return unsupported("QUALIFY");
    }
    if let Some(word) = select.items.iter().find_map(|item| star_modifier(&item.expr, dialect)) {
        return unsupported(&format!("* {word}"));
    }
    design.items = select.items.iter().map(|item| reader.item(item)).collect();
    // A lone `*` is no items.
    if design.items == [Item::All(None)] {
        design.items.clear();
    }
    reader.aliases = design
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Value { alias: Some(alias), .. } => Some(alias.clone()),
            _ => None,
        })
        .collect();
    // Positions in the select list become what they point at, unless a `*` before them stands for many.
    let ordinal = |operand: Operand| {
        let at = match &operand {
            Operand::Expr(text) => text.trim().parse::<usize>().ok().and_then(|n| n.checked_sub(1)),
            _ => None,
        };
        let star = |items: &[Item]| items.iter().any(|item| matches!(item, Item::All(_)));
        match at.filter(|&at| !star(&design.items[..at.min(design.items.len())])).and_then(|at| design.items.get(at)) {
            Some(Item::Value { value, .. }) => value.clone(),
            _ => operand,
        }
    };
    let filters = select.filter.map(|filter| reader.conditions(filter)).unwrap_or_default();
    let mut group_by = vec![];
    if let Some(keys) = select.group_by {
        if keys.all {
            return unsupported("GROUP BY ALL");
        }
        if let Some(modifier) = keys.modifiers.first() {
            return unsupported(&format!("WITH {modifier}"));
        }
        group_by = keys.keys.iter().map(|key| ordinal(reader.operand(key))).collect();
    }
    let having = select.having.map(|having| reader.conditions(having)).unwrap_or_default();
    let order_by: Vec<Sort> =
        query.order_by.iter().map(|key| reader.sort(key)).map(|sort| Sort { by: ordinal(sort.by), ..sort }).collect();
    (design.filters, design.group_by, design.having, design.order_by) = (filters, group_by, having, order_by);
    if let Some(top) = select.top {
        if top.percent {
            return unsupported("TOP … PERCENT");
        }
        if top.with_ties {
            return unsupported("WITH TIES");
        }
        design.limit = Some(top.count.text);
    }
    if let Some(limit) = query.limit {
        if limit.with_ties {
            return unsupported("WITH TIES");
        }
        design.limit = limit.count.map(|count| count.text).or(design.limit);
        design.offset = limit.offset.map(|offset| offset.text);
    }
    design.tables = reader.tables;
    Ok(design)
}

struct Import<'a> {
    sql: &'a str,
    dialect: SqlDialect,
    tables: Vec<Table>,
    // Each table's columns, where they're known.
    columns: Vec<Option<Vec<String>>>,
    // The picked items' names in the results.
    aliases: Vec<String>,
}

impl Import<'_> {
    // Postgres folds A-Z in a name without quotes, and nothing else.
    fn name(&self, ident: &Ident) -> String {
        match self.dialect == SqlDialect::Postgres && !ident.quoted {
            true => ident.value.to_ascii_lowercase(),
            false => ident.value.clone(),
        }
    }

    fn table(&mut self, factor: TableFactor) -> Result<(), ImportError> {
        let (mut name, alias, span) = match factor {
            TableFactor::Table { name, alias, span } => (name, alias, span),
            TableFactor::Derived { lateral: true, .. } => return unsupported("LATERAL"),
            TableFactor::Derived { .. } => return unsupported("FROM (SELECT …)"),
            TableFactor::Nested { .. } => return unsupported("FROM (… JOIN …)"),
            TableFactor::Function { .. } => return unsupported("FROM function(…)"),
            TableFactor::Arrays { .. } => return unsupported("ARRAY JOIN"),
        };
        if alias.as_ref().is_some_and(|alias| !alias.columns.is_empty()) {
            return unsupported("AS t (…)");
        }
        if let Some(hint) = self.hint(&span, &name, alias.as_ref()) {
            return unsupported(&hint);
        }
        let Some(last) = name.pop() else { return unsupported("FROM") };
        self.tables.push(Table {
            qualifier: name.iter().map(|part| self.name(part)).collect(),
            name: self.name(&last),
            alias: alias.map(|alias| self.name(&alias.name)),
            join: None,
        });
        Ok(())
    }

    // A word in the table's span besides its name and alias, like FINAL or WITH (NOLOCK), which would be lost.
    fn hint(&self, span: &Range<usize>, name: &[Ident], alias: Option<&select::Alias>) -> Option<String> {
        let (first, last) = (name.first()?.span.start, name.last()?.span.end);
        let alias_at = alias.map(|alias| alias.name.span.start);
        let tokens = select::code_tokens(&self.sql[span.clone()], LexRules::of(self.dialect));
        let extra = |token: &Token| {
            let at = span.start + token.start;
            !(first..last).contains(&at) && Some(at) != alias_at && !token.is_keyword("as")
        };
        let ix = tokens.iter().position(extra)?;
        let word = tokens[ix].text.to_uppercase();
        Some(match tokens.get(ix + 1) {
            Some(next) if next.is_punct("(") => format!("{word} (…)"),
            Some(next) if next.kind == TokenKind::Ident && extra(next) => {
                format!("{word} {}", next.text.to_uppercase())
            }
            _ => word,
        })
    }

    fn join(&self, kind: JoinKind, on: Option<Expr>, using: &[Ident]) -> Option<Join> {
        let mut join = Join { kind, on: vec![], using: using.iter().map(|c| self.name(c)).collect(), extra: vec![] };
        if let Some(on) = on.as_ref().filter(|on| self.dialect == SqlDialect::MySql && has_or(&on.text, self.dialect)) {
            join.extra.push(on.text.clone());
            return Some(join);
        }
        for term in on.map(terms).unwrap_or_default() {
            match self.pair(&term) {
                Some(pair) => join.on.push(pair),
                None => join.extra.push(term.text),
            }
        }
        (!join.is_empty()).then_some(join)
    }

    fn pair(&self, term: &Expr) -> Option<Pair> {
        let ExprKind::Compare { left, op, right } = &term.kind else { return None };
        if op != "=" && op != "==" {
            return None;
        }
        Some(Pair { left: self.column_of(left)?, right: self.column_of(right)? })
    }

    fn column_of(&self, expr: &Expr) -> Option<ColumnRef> {
        let ExprKind::Column { qualifier, name } = &expr.kind else { return None };
        self.resolve(qualifier, name)
    }

    fn resolve(&self, qualifier: &[Ident], name: &Ident) -> Option<ColumnRef> {
        let column = self.name(name);
        let table = match qualifier {
            [] if self.tables.len() == 1 => 0,
            [] => {
                let has = |columns: &Option<Vec<String>>| {
                    columns.as_ref().is_some_and(|list| list.iter().any(|c| c.eq_ignore_ascii_case(&column)))
                };
                only(self.columns.iter().enumerate().filter(|(_, columns)| has(columns)).map(|(ix, _)| ix))?
            }
            [.., schema, table] => {
                let (schema, table) = (self.name(schema), self.name(table));
                self.tables.iter().position(|t| {
                    t.alias.is_none()
                        && t.name.eq_ignore_ascii_case(&table)
                        && t.qualifier.last().is_some_and(|s| s.eq_ignore_ascii_case(&schema))
                })?
            }
            [_] => self.table_named(qualifier)?,
        };
        Some(ColumnRef { table, column })
    }

    fn table_named(&self, qualifier: &[Ident]) -> Option<usize> {
        let key = self.name(qualifier.last()?);
        only(self.tables.iter().enumerate().filter(|(_, t)| t.key().eq_ignore_ascii_case(&key)).map(|(ix, _)| ix))
    }

    fn item(&self, item: &select::SelectItem) -> Item {
        let alias = item.alias.as_ref().map(|alias| self.name(alias));
        if let (ExprKind::Wildcard(qualifier), None) = (&item.expr.kind, &alias) {
            match qualifier.as_slice() {
                [] => return Item::All(None),
                [_] => {
                    if let Some(table) = self.table_named(qualifier) {
                        return Item::All(Some(table));
                    }
                }
                _ => {}
            }
        }
        Item::Value { value: self.operand(&item.expr), alias }
    }

    fn operand(&self, expr: &Expr) -> Operand {
        self.alias(expr, false).unwrap_or_else(|| self.value(expr))
    }

    fn value(&self, expr: &Expr) -> Operand {
        let found = match &expr.kind {
            ExprKind::Column { qualifier, name } => self.resolve(qualifier, name).map(Operand::Column),
            ExprKind::Call { name, args } if name.len() == 1 && !name[0].quoted => self.aggregate(&name[0].value, args),
            _ => None,
        };
        found.unwrap_or_else(|| Operand::Expr(expr.text.clone()))
    }

    // The picked item a bare name stands for, ahead of a column only in ORDER BY.
    fn alias(&self, expr: &Expr, sorting: bool) -> Option<Operand> {
        let ExprKind::Column { qualifier, name } = &expr.kind else { return None };
        if !qualifier.is_empty() {
            return None;
        }
        let name = self.name(name);
        let alias = self.aliases.iter().find(|alias| alias.eq_ignore_ascii_case(&name))?;
        let column = self.columns.iter().flatten().any(|list| list.iter().any(|c| c.eq_ignore_ascii_case(&name)));
        (sorting || !column).then(|| Operand::Alias(alias.clone()))
    }

    fn aggregate(&self, name: &str, args: &[Expr]) -> Option<Operand> {
        let [arg] = args else { return None };
        let lower = name.to_ascii_lowercase();
        if lower == "count" && matches!(&arg.kind, ExprKind::Wildcard(q) if q.is_empty()) {
            return Some(Operand::Aggregate { func: Aggregate::Count, of: None });
        }
        let distinct = arg.text.get(..9).is_some_and(|head| head.eq_ignore_ascii_case("distinct "));
        let (func, arg) = match (lower.as_str(), distinct) {
            ("count", true) => (Aggregate::CountDistinct, select::parse_expr(&arg.text[9..], self.dialect).ok()?),
            (_, true) => return None,
            (name, false) => {
                (Aggregate::ALL.into_iter().find(|func| func.name().eq_ignore_ascii_case(name))?, arg.clone())
            }
        };
        Some(Operand::Aggregate { func, of: Some(self.column_of(&arg)?) })
    }

    fn conditions(&self, expr: Expr) -> Vec<Condition> {
        // MySQL's `||` is an OR that binds looser than AND, so such a filter stays whole.
        if self.dialect == SqlDialect::MySql && has_or(&expr.text, self.dialect) {
            return vec![Condition::Raw(expr.text)];
        }
        terms(expr).into_iter().map(|term| self.condition(term)).collect()
    }

    fn condition(&self, expr: Expr) -> Condition {
        if let ExprKind::Compare { left, op, right } = &expr.kind {
            let left = self.operand(left);
            // The builder brackets an IN list, which would change `IN tbl` or ClickHouse's `IN [1, 2]`.
            let bare_in =
                matches!(op.as_str(), "IN" | "NOT IN") && !(right.text.starts_with('(') && right.text.ends_with(')'));
            if !matches!(left, Operand::Expr(_))
                && !bare_in
                && let Some((op, value)) = compare(op, right)
            {
                return Condition::Compare { left, op, value };
            }
        }
        Condition::Raw(expr.text)
    }

    fn sort(&self, key: &OrderKey) -> Sort {
        let rest = key.text.strip_prefix(key.expr.text.as_str()).unwrap_or_default().trim();
        let rest = match rest.split_once(' ').map_or((rest, ""), |(word, more)| (word, more)) {
            (word, more) if word.eq_ignore_ascii_case("asc") || word.eq_ignore_ascii_case("desc") => more,
            _ => rest,
        };
        let by = self.alias(&key.expr, true).unwrap_or_else(|| self.value(&key.expr));
        Sort { by, desc: key.desc, extra: rest.trim().to_string() }
    }
}

// ClickHouse's `* EXCEPT (…)`, REPLACE or APPLY, which a bare `*` would lose.
fn star_modifier(expr: &Expr, dialect: SqlDialect) -> Option<String> {
    let ExprKind::Wildcard(_) = &expr.kind else { return None };
    let tokens = select::code_tokens(&expr.text, LexRules::of(dialect));
    let star = tokens.iter().position(|token| token.kind == TokenKind::Op && token.text == "*")?;
    tokens.get(star + 1).filter(|token| token.kind == TokenKind::Ident).map(|token| token.text.to_uppercase())
}

// The one index `matches` yields, unless it yields several.
fn only(mut matches: impl Iterator<Item = usize>) -> Option<usize> {
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

fn terms(expr: Expr) -> Vec<Expr> {
    match expr.kind {
        ExprKind::And(terms) => terms,
        _ => vec![expr],
    }
}

fn compare(op: &str, right: &Expr) -> Option<(Op, String)> {
    let null = right.text.eq_ignore_ascii_case("null");
    let op = match op {
        "=" | "==" => Op::Eq,
        "<>" | "!=" => Op::Ne,
        "<" => Op::Lt,
        "<=" => Op::Le,
        ">" => Op::Gt,
        ">=" => Op::Ge,
        "LIKE" => Op::Like,
        "NOT LIKE" => Op::NotLike,
        "ILIKE" => Op::ILike,
        "NOT ILIKE" => Op::NotILike,
        "IN" => Op::In,
        "NOT IN" => Op::NotIn,
        "IS" if null => return Some((Op::IsNull, String::new())),
        "IS NOT" if null => return Some((Op::IsNotNull, String::new())),
        _ => return None,
    };
    Some((op, right.text.clone()))
}
