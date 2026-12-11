mod clickhouse;
pub mod create_sql;
mod mysql;
mod postgres;
mod sqlite;
mod tsql;

use std::collections::{HashMap, HashSet};

use barsql_core::capabilities::{IdentityStyle, StructureEditing};
use barsql_core::{
    Check, DriverType, ForeignKey, Identity, PrimaryKey, RefAction, SqlDialect, StructColumn, StructIndex,
    TableStructure,
};

use crate::ddl::{DdlColumn, terminate_statement};
use crate::lang::tokens::{TokenKind, tokenize};
use crate::quote::{quote_ident, quote_ident_list, table_ref};

// The structure editor's model: the edited draft, how it differs from the loaded table, and the SQL for that.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row<T> {
    // Index into the original's list. None for a row the draft added.
    pub origin: Option<usize>,
    pub dropped: bool,
    pub value: T,
}

impl<T> Row<T> {
    pub fn added(value: T) -> Self {
        Self { origin: None, dropped: false, value }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnRow {
    pub origin: Option<usize>,
    pub dropped: bool,
    pub column: StructColumn,
    pub primary: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Draft {
    pub schema: String,
    pub name: String,
    pub columns: Vec<ColumnRow>,
    pub indexes: Vec<Row<StructIndex>>,
    pub foreign_keys: Vec<Row<ForeignKey>>,
    pub checks: Vec<Row<Check>>,
    links: Links,
}

// The column row each index and foreign-key column belongs to, by row identity.
#[derive(Debug, Clone, Default)]
struct Links {
    columns: Vec<u64>,
    next: u64,
    indexes: Vec<Vec<Option<u64>>>,
    foreign_keys: Vec<Vec<Option<u64>>>,
}

// Bookkeeping only: two drafts with the same rows are the same draft.
impl PartialEq for Links {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for Links {}

// A name keeps its row while that row has it, else takes the first live row of that name, else a dropped one.
fn relink<'a>(
    columns: &[ColumnRow],
    ids: &[u64],
    lists: impl Iterator<Item = &'a Vec<String>>,
    links: &mut Vec<Vec<Option<u64>>>,
) {
    let named = |id: u64| ids.iter().position(|&own| own == id).map(|row| columns[row].column.name.as_str());
    let find = |name: &str| {
        let rows = || columns.iter().zip(ids).filter(|(row, _)| row.column.name == name);
        rows().find(|(row, _)| !row.dropped).or_else(|| rows().next()).map(|(_, &id)| id)
    };
    let lists: Vec<&Vec<String>> = lists.collect();
    links.truncate(lists.len());
    links.resize(lists.len(), Vec::new());
    for (names, links) in lists.into_iter().zip(links.iter_mut()) {
        links.truncate(names.len());
        links.resize(names.len(), None);
        for (name, link) in names.iter().zip(links.iter_mut()) {
            if link.and_then(named) != Some(name.as_str()) {
                *link = find(name);
            }
        }
    }
}

fn kept<T: Clone>(items: &[T]) -> Vec<Row<T>> {
    items.iter().enumerate().map(|(ix, value)| Row { origin: Some(ix), dropped: false, value: value.clone() }).collect()
}

impl Draft {
    pub fn from_structure(original: &TableStructure) -> Self {
        let keys = original.primary_key.as_ref().map_or(&[][..], |key| key.columns.as_slice());
        let columns = original
            .columns
            .iter()
            .enumerate()
            .map(|(ix, column)| ColumnRow {
                origin: Some(ix),
                dropped: false,
                primary: keys.contains(&column.name),
                column: column.clone(),
            })
            .collect();
        let mut draft = Self {
            schema: original.schema.clone(),
            name: original.name.clone(),
            columns,
            indexes: kept(&original.indexes),
            foreign_keys: kept(&original.foreign_keys),
            checks: kept(&original.checks),
            links: Links::default(),
        };
        draft.link();
        draft
    }

    pub fn new_table(driver: &DriverType, schema: &str) -> Self {
        let (data_type, identity) = match driver.dialect() {
            Some(SqlDialect::MySql) => ("BIGINT", Identity::AutoIncrement),
            Some(SqlDialect::Sqlite) => ("INTEGER", Identity::None),
            Some(SqlDialect::TSql) => ("bigint", Identity::Seeded { seed: 1, increment: 1 }),
            Some(SqlDialect::ClickHouse) => ("UInt64", Identity::None),
            Some(SqlDialect::Postgres) | None => ("bigint", Identity::ByDefault),
        };
        let id = StructColumn { name: "id".into(), data_type: data_type.into(), identity, ..Default::default() };
        let row = ColumnRow { origin: None, dropped: false, column: id, primary: true };
        Self { schema: schema.into(), columns: vec![row], ..Default::default() }
    }

    pub fn primary_columns(&self) -> Vec<String> {
        self.columns.iter().filter(|row| row.primary && !row.dropped).map(|row| row.column.name.clone()).collect()
    }

    // Indexes and foreign keys name columns as the draft does, so the ones on this row follow a rename.
    pub fn rename_column(&mut self, row: usize, name: String) {
        if row >= self.columns.len() {
            return;
        }
        self.link();
        let id = Some(self.links.columns[row]);
        let follow = |columns: &mut [String], links: &[Option<u64>]| {
            let linked = columns.iter_mut().zip(links).filter(|(_, link)| **link == id);
            linked.for_each(|(column, _)| *column = name.clone())
        };
        let indexes = self.indexes.iter_mut().zip(&self.links.indexes);
        indexes.for_each(|(index, links)| follow(&mut index.value.columns, links));
        let keys = self.foreign_keys.iter_mut().zip(&self.links.foreign_keys);
        keys.for_each(|(key, links)| follow(&mut key.value.columns, links));
        self.columns[row].column.name = name;
    }

    pub fn remove_row(&mut self, section: Section, row: usize) {
        self.link();
        let links = &mut self.links;
        match section {
            Section::Columns | Section::Table if row < self.columns.len() => {
                self.columns.remove(row);
                links.columns.remove(row);
            }
            Section::Indexes if row < self.indexes.len() => {
                self.indexes.remove(row);
                links.indexes.remove(row);
            }
            Section::ForeignKeys if row < self.foreign_keys.len() => {
                self.foreign_keys.remove(row);
                links.foreign_keys.remove(row);
            }
            Section::Checks if row < self.checks.len() => {
                self.checks.remove(row);
            }
            _ => {}
        }
    }

    fn link(&mut self) {
        let Draft { columns, indexes, foreign_keys, links, .. } = self;
        links.columns.truncate(columns.len());
        while links.columns.len() < columns.len() {
            links.columns.push(links.next);
            links.next += 1;
        }
        let ids = &links.columns;
        relink(columns, ids, indexes.iter().map(|row| &row.value.columns), &mut links.indexes);
        relink(columns, ids, foreign_keys.iter().map(|row| &row.value.columns), &mut links.foreign_keys);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    pub sql: String,
    // SQLite's foreign_key_check: any row it returns fails the plan.
    pub expect_no_rows: bool,
}

impl Step {
    pub fn sql(sql: impl Into<String>) -> Self {
        Self { sql: sql.into(), expect_no_rows: false }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Warning {
    Rebuild,
    NotAtomic,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChangePlan {
    pub steps: Vec<Step>,
    pub warnings: Vec<Warning>,
}

impl ChangePlan {
    // What the Apply dialog and the history show.
    pub fn script(&self, driver: &DriverType) -> String {
        formatted(driver, &self.steps).join("\n\n")
    }

    // The steps inside the transaction this module put around them, or all of them when there's none.
    pub fn body(&self) -> &[Step] {
        let (open, close) = self.wrapper();
        &self.steps[open..self.steps.len() - close]
    }

    pub fn in_transaction(&self) -> bool {
        self.wrapper() != (0, 0)
    }

    pub fn preview(&self, driver: &DriverType) -> String {
        formatted(driver, self.body()).join("\n")
    }

    fn wrapper(&self) -> (usize, usize) {
        let sql: Vec<&str> = self.steps.iter().map(|step| step.sql.as_str()).collect();
        let wraps = |(open, close): &&(&[&str], &str)| {
            sql.len() > open.len() && sql.starts_with(open) && sql.last() == Some(close)
        };
        WRAPPERS.iter().find(wraps).map_or((0, 0), |(open, _)| (open.len(), 1))
    }

    pub fn is_empty(&self) -> bool {
        self.steps.is_empty()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Section {
    Table,
    Columns,
    Indexes,
    ForeignKeys,
    Checks,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProblemKind {
    EmptyTableName,
    EmptyName,
    DuplicateName,
    EmptyType,
    NoColumns,
    NoIndexColumns,
    UsesDroppedColumn(String),
    ForeignKeyColumnCount,
    NoReferencedTable,
    EmptyExpression,
    Unsupported,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    pub section: Section,
    pub row: usize,
    pub kind: ProblemKind,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Changes {
    // (old, new) names.
    pub renamed: Vec<(String, String)>,
    // (old, new) columns whose fields besides the name differ. The new one carries the final name.
    pub modified: Vec<(StructColumn, StructColumn)>,
    pub dropped: Vec<StructColumn>,
    pub added: Vec<StructColumn>,
    // (old, new), set only when the key's columns differ.
    pub primary_key: Option<(Option<PrimaryKey>, Option<PrimaryKey>)>,
    pub dropped_indexes: Vec<StructIndex>,
    pub added_indexes: Vec<StructIndex>,
    pub dropped_foreign_keys: Vec<ForeignKey>,
    pub added_foreign_keys: Vec<ForeignKey>,
    pub dropped_checks: Vec<Check>,
    pub added_checks: Vec<Check>,
}

impl Changes {
    pub fn is_empty(&self) -> bool {
        self.renamed.is_empty()
            && self.modified.is_empty()
            && self.dropped.is_empty()
            && self.added.is_empty()
            && self.primary_key.is_none()
            && self.dropped_indexes.is_empty()
            && self.added_indexes.is_empty()
            && self.dropped_foreign_keys.is_empty()
            && self.added_foreign_keys.is_empty()
            && self.dropped_checks.is_empty()
            && self.added_checks.is_empty()
    }
}

fn same_column(a: &StructColumn, b: &StructColumn) -> bool {
    let unnamed = |c: &StructColumn| StructColumn { name: String::new(), ..c.clone() };
    unnamed(a) == unnamed(b)
}

// Rows that differ from the original: added, dropped, or changed once renames are followed.
fn row_changes<'a, T: PartialEq>(
    original: &'a [T],
    rows: &[Row<T>],
    follow: impl Fn(&T) -> T,
) -> Vec<(usize, Option<&'a T>)> {
    rows.iter()
        .enumerate()
        .filter_map(|(ix, row)| match row.origin.and_then(|origin| original.get(origin)) {
            None => (!row.dropped).then_some((ix, None)),
            Some(old) if row.dropped || follow(old) != row.value => Some((ix, Some(old))),
            Some(_) => None,
        })
        .collect()
}

fn diff_rows<T: Clone + PartialEq>(
    rows: &[Row<T>],
    changed: &[(usize, Option<&T>)],
    dropped: &mut Vec<T>,
    added: &mut Vec<T>,
) {
    for &(ix, old) in changed {
        dropped.extend(old.cloned());
        if !rows[ix].dropped {
            added.push(rows[ix].value.clone());
        }
    }
}

// Each section's rows that differ from the original, with the original row (None for an added one).
struct Diff<'a> {
    columns: Vec<(usize, Option<&'a StructColumn>)>,
    indexes: Vec<(usize, Option<&'a StructIndex>)>,
    foreign_keys: Vec<(usize, Option<&'a ForeignKey>)>,
    checks: Vec<(usize, Option<&'a Check>)>,
}

// Indexes and keys take a renamed column's new name, which alone changes only the column.
fn diff<'a>(original: &'a TableStructure, draft: &Draft) -> Diff<'a> {
    let keys = original.primary_key.as_ref().map_or(&[][..], |key| key.columns.as_slice());
    let columns = draft
        .columns
        .iter()
        .enumerate()
        .filter_map(|(ix, row)| match row.origin.and_then(|origin| original.columns.get(origin)) {
            None => (!row.dropped).then_some((ix, None)),
            Some(old) if row.dropped || *old != row.column || keys.contains(&old.name) != row.primary => {
                Some((ix, Some(old)))
            }
            Some(_) => None,
        })
        .collect();
    let renamed = renames(original, draft);
    let index = |old: &StructIndex| StructIndex { columns: follow_names(&renamed, &old.columns), ..old.clone() };
    let key = |old: &ForeignKey| ForeignKey { columns: follow_names(&renamed, &old.columns), ..old.clone() };
    Diff {
        columns,
        indexes: row_changes(&original.indexes, &draft.indexes, index),
        foreign_keys: row_changes(&original.foreign_keys, &draft.foreign_keys, key),
        checks: row_changes(&original.checks, &draft.checks, Check::clone),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowChange {
    Added,
    Changed,
    Dropped,
}

// The rows the draft adds, changes and drops, by section. A column whose key membership changed counts as changed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChangedRows {
    pub columns: Vec<(usize, RowChange)>,
    pub indexes: Vec<(usize, RowChange)>,
    pub foreign_keys: Vec<(usize, RowChange)>,
    pub checks: Vec<(usize, RowChange)>,
}

impl ChangedRows {
    pub fn section(&self, section: Section) -> &[(usize, RowChange)] {
        match section {
            Section::Columns | Section::Table => &self.columns,
            Section::Indexes => &self.indexes,
            Section::ForeignKeys => &self.foreign_keys,
            Section::Checks => &self.checks,
        }
    }
}

pub fn changed_rows(original: &TableStructure, draft: &Draft) -> ChangedRows {
    fn kinds<T>(changed: &[(usize, Option<&T>)], dropped: impl Fn(usize) -> bool) -> Vec<(usize, RowChange)> {
        let kind = |ix: usize, old: Option<&T>| match old {
            None => RowChange::Added,
            Some(_) if dropped(ix) => RowChange::Dropped,
            Some(_) => RowChange::Changed,
        };
        changed.iter().map(|&(ix, old)| (ix, kind(ix, old))).collect()
    }
    let found = diff(original, draft);
    ChangedRows {
        columns: kinds(&found.columns, |ix| draft.columns[ix].dropped),
        indexes: kinds(&found.indexes, |ix| draft.indexes[ix].dropped),
        foreign_keys: kinds(&found.foreign_keys, |ix| draft.foreign_keys[ix].dropped),
        checks: kinds(&found.checks, |ix| draft.checks[ix].dropped),
    }
}

fn renames(original: &TableStructure, draft: &Draft) -> HashMap<String, String> {
    draft
        .columns
        .iter()
        .filter_map(|row| row.origin.and_then(|origin| original.columns.get(origin)).map(|old| (old, row)))
        .filter(|(old, row)| old.name != row.column.name)
        .map(|(old, row)| (old.name.clone(), row.column.name.clone()))
        .collect()
}

fn follow_names(renamed: &HashMap<String, String>, names: &[String]) -> Vec<String> {
    names.iter().map(|name| renamed.get(name).cloned().unwrap_or_else(|| name.clone())).collect()
}

pub fn changes(original: &TableStructure, draft: &Draft) -> Changes {
    let mut out = Changes::default();
    let found = diff(original, draft);
    for &(ix, old) in &found.columns {
        let row = &draft.columns[ix];
        match old {
            None => out.added.push(row.column.clone()),
            Some(old) if row.dropped => out.dropped.push(old.clone()),
            Some(old) => {
                if old.name != row.column.name {
                    out.renamed.push((old.name.clone(), row.column.name.clone()));
                }
                if !same_column(old, &row.column) {
                    out.modified.push((old.clone(), row.column.clone()));
                }
            }
        }
    }
    let renamed = renames(original, draft);
    let old_key = original.primary_key.clone().filter(|key| !key.columns.is_empty());
    let keyed = draft.primary_columns();
    let old_columns = old_key.as_ref().map(|key| follow_names(&renamed, &key.columns)).unwrap_or_default();
    // The draft lists the key in table order, so columns that stay keep the key's order and new ones go after.
    let mut new_columns: Vec<String> = old_columns.iter().filter(|c| keyed.contains(c)).cloned().collect();
    new_columns.extend(keyed.into_iter().filter(|c| !old_columns.contains(c)));
    if new_columns.len() != old_columns.len() || new_columns.iter().any(|c| !old_columns.contains(c)) {
        let name = old_key.as_ref().map(|key| key.name.clone()).unwrap_or_default();
        let new_key = (!new_columns.is_empty()).then_some(PrimaryKey { name, columns: new_columns });
        out.primary_key = Some((old_key, new_key));
    }
    diff_rows(&draft.indexes, &found.indexes, &mut out.dropped_indexes, &mut out.added_indexes);
    diff_rows(&draft.foreign_keys, &found.foreign_keys, &mut out.dropped_foreign_keys, &mut out.added_foreign_keys);
    diff_rows(&draft.checks, &found.checks, &mut out.dropped_checks, &mut out.added_checks);
    out
}

fn identity_allowed(editing: &StructureEditing, identity: Identity) -> bool {
    matches!(
        (editing.identity, identity),
        (_, Identity::None)
            | (IdentityStyle::Generated, Identity::ByDefault | Identity::Always)
            | (IdentityStyle::AutoIncrement, Identity::AutoIncrement)
            | (IdentityStyle::Seeded, Identity::Seeded { .. })
    )
}

// PostgreSQL and ClickHouse names keep their case; the other engines match names case-blind.
fn name_key(driver: &DriverType, name: &str) -> String {
    match driver.dialect() {
        Some(SqlDialect::Postgres | SqlDialect::ClickHouse) => name.to_string(),
        _ => name.to_lowercase(),
    }
}

// The renames one at a time after the drops: each waits until its new name is free, a cycle goes through a spare name.
fn ordered_renames(driver: &DriverType, original: &TableStructure, changes: &Changes) -> Vec<(String, String)> {
    let key = |name: &str| name_key(driver, name);
    let dropped: HashSet<&str> = changes.dropped.iter().map(|c| c.name.as_str()).collect();
    let mut names: Vec<String> =
        original.columns.iter().filter(|c| !dropped.contains(c.name.as_str())).map(|c| key(&c.name)).collect();
    let mut pending = changes.renamed.clone();
    let mut out = Vec::new();
    while !pending.is_empty() {
        let taken = |(old, new): &(String, String)| key(new) != key(old) && names.contains(&key(new));
        let (old, new) = match pending.iter().position(|rename| !taken(rename)) {
            Some(ix) => pending.remove(ix),
            None => {
                let old = pending[0].0.clone();
                let used =
                    |name: &String| names.contains(&key(name)) || pending.iter().any(|(_, new)| key(new) == key(name));
                let spare = (0..)
                    .map(|n| if n == 0 { format!("barsql_tmp_{old}") } else { format!("barsql_tmp{n}_{old}") })
                    .find(|name| !used(name))
                    .unwrap_or_default();
                pending[0].0 = spare.clone();
                (old, spare)
            }
        };
        if let Some(at) = names.iter().position(|name| *name == key(&old)) {
            names[at] = key(&new);
        }
        out.push((old, new));
    }
    out
}

// Empty names are left to `required`.
fn name_problems<'a>(
    driver: &DriverType,
    section: Section,
    names: impl Iterator<Item = (usize, &'a str)>,
    required: bool,
    out: &mut Vec<Problem>,
) {
    let mut seen = HashSet::new();
    for (row, name) in names {
        let name = name.trim();
        if name.is_empty() {
            if required {
                out.push(Problem { section, row, kind: ProblemKind::EmptyName });
            }
        } else if !seen.insert(name_key(driver, name)) {
            out.push(Problem { section, row, kind: ProblemKind::DuplicateName });
        }
    }
}

pub fn validate(driver: &DriverType, original: Option<&TableStructure>, draft: &Draft) -> Vec<Problem> {
    let editing = &driver.capabilities().structure;
    let empty = TableStructure::default();
    let base = original.unwrap_or(&empty);
    let mut out = Vec::new();
    let problem = |section, row, kind| Problem { section, row, kind };
    if original.is_none() && draft.name.trim().is_empty() {
        out.push(problem(Section::Table, 0, ProblemKind::EmptyTableName));
    }

    let columns: Vec<(usize, &ColumnRow)> = draft.columns.iter().enumerate().filter(|(_, row)| !row.dropped).collect();
    if columns.is_empty() {
        out.push(problem(Section::Columns, 0, ProblemKind::NoColumns));
    }
    let mut column_problems = Vec::new();
    name_problems(
        driver,
        Section::Columns,
        columns.iter().map(|(ix, row)| (*ix, row.column.name.as_str())),
        true,
        &mut column_problems,
    );
    for (ix, row) in &columns {
        if row.column.data_type.trim().is_empty() && row.column.generated.is_empty() {
            column_problems.push(problem(Section::Columns, *ix, ProblemKind::EmptyType));
        }
        let old = row.origin.and_then(|origin| base.columns.get(origin));
        let identity_ok = match old {
            None => identity_allowed(editing, row.column.identity),
            Some(old) if old.identity == row.column.identity => true,
            Some(_) => editing.identity_on_existing && identity_allowed(editing, row.column.identity),
        };
        let comment_ok =
            editing.comments || old.map_or(row.column.comment.is_empty(), |c| c.comment == row.column.comment);
        if !identity_ok || !comment_ok {
            column_problems.push(problem(Section::Columns, *ix, ProblemKind::Unsupported));
        }
    }
    let found = changes(base, draft);
    if !editing.primary_key && original.is_some() && found.primary_key.is_some() {
        let first = draft.columns.iter().position(|row| row.primary).unwrap_or(0);
        column_problems.push(problem(Section::Columns, first, ProblemKind::Unsupported));
    }
    if driver.dialect() == Some(SqlDialect::ClickHouse) && !base.sorting_key.is_empty() {
        let keyed = clickhouse::sorting_columns(&base.sorting_key);
        for (ix, row) in draft.columns.iter().enumerate() {
            let Some(old) = row.origin.and_then(|origin| base.columns.get(origin)) else { continue };
            let reshaped = StructColumn { comment: old.comment.clone(), ..row.column.clone() };
            if keyed.contains(&old.name) && (row.dropped || reshaped != *old) {
                column_problems.push(problem(Section::Columns, ix, ProblemKind::Unsupported));
            }
        }
    }
    column_problems.sort_by_key(|p| p.row);
    out.extend(column_problems);

    let dropped: HashSet<&str> =
        draft.columns.iter().filter(|row| row.dropped).map(|row| row.column.name.as_str()).collect();
    let uses_dropped = |columns: &[String]| columns.iter().find(|column| dropped.contains(column.as_str())).cloned();
    let changed = changed_rows(base, draft);
    let at = |rows: &[(usize, RowChange)]| rows.iter().map(|&(ix, _)| ix).collect::<HashSet<usize>>();

    let changed_indexes = at(&changed.indexes);
    let live_indexes = draft.indexes.iter().enumerate().filter(|(_, row)| !row.dropped);
    name_problems(
        driver,
        Section::Indexes,
        live_indexes.clone().map(|(ix, row)| (ix, row.value.name.as_str())),
        true,
        &mut out,
    );
    for (ix, row) in draft.indexes.iter().enumerate() {
        let kind = if !editing.indexes && changed_indexes.contains(&ix) {
            Some(ProblemKind::Unsupported)
        } else if row.dropped || !row.value.definition.is_empty() {
            None
        } else if row.value.columns.is_empty() {
            Some(ProblemKind::NoIndexColumns)
        } else {
            uses_dropped(&row.value.columns).map(ProblemKind::UsesDroppedColumn)
        };
        out.extend(kind.map(|kind| problem(Section::Indexes, ix, kind)));
    }

    let changed_keys = at(&changed.foreign_keys);
    let live_keys = draft.foreign_keys.iter().enumerate().filter(|(_, row)| !row.dropped);
    name_problems(
        driver,
        Section::ForeignKeys,
        live_keys.map(|(ix, row)| (ix, row.value.name.as_str())),
        false,
        &mut out,
    );
    for (ix, row) in draft.foreign_keys.iter().enumerate() {
        let fk = &row.value;
        let kind = if !editing.foreign_keys && changed_keys.contains(&ix) {
            Some(ProblemKind::Unsupported)
        } else if row.dropped {
            None
        } else if fk.ref_table.trim().is_empty() {
            Some(ProblemKind::NoReferencedTable)
        } else if fk.columns.is_empty() || (!fk.ref_columns.is_empty() && fk.ref_columns.len() != fk.columns.len()) {
            Some(ProblemKind::ForeignKeyColumnCount)
        } else {
            uses_dropped(&fk.columns).map(ProblemKind::UsesDroppedColumn)
        };
        out.extend(kind.map(|kind| problem(Section::ForeignKeys, ix, kind)));
    }

    let changed_checks = at(&changed.checks);
    let live_checks = draft.checks.iter().enumerate().filter(|(_, row)| !row.dropped);
    name_problems(driver, Section::Checks, live_checks.map(|(ix, row)| (ix, row.value.name.as_str())), false, &mut out);
    for (ix, row) in draft.checks.iter().enumerate() {
        if !editing.checks && changed_checks.contains(&ix) {
            out.push(problem(Section::Checks, ix, ProblemKind::Unsupported));
        } else if !row.dropped && row.value.expression.trim().is_empty() {
            out.push(problem(Section::Checks, ix, ProblemKind::EmptyExpression));
        }
    }
    out
}

pub fn plan_changes(driver: &DriverType, original: &TableStructure, draft: &Draft) -> Result<ChangePlan, Vec<Problem>> {
    let problems = validate(driver, Some(original), draft);
    if !problems.is_empty() {
        return Err(problems);
    }
    let found = changes(original, draft);
    if found.is_empty() {
        return Ok(ChangePlan::default());
    }
    Ok(match driver.dialect() {
        Some(SqlDialect::Postgres) => transaction(postgres::alter(driver, original, &found)),
        Some(SqlDialect::TSql) => tsql_transaction(tsql::alter(driver, original, &found)),
        Some(SqlDialect::MySql) => statements(mysql::alter(driver, original, &found)),
        Some(SqlDialect::ClickHouse) => statements(clickhouse::alter(driver, original, &found)),
        Some(SqlDialect::Sqlite) => match sqlite::alter(driver, original, &found, draft) {
            Some((steps, warnings)) => ChangePlan { steps, warnings },
            None => return Err(vec![Problem { section: Section::Table, row: 0, kind: ProblemKind::Unsupported }]),
        },
        _ => ChangePlan::default(),
    })
}

pub fn plan_create(driver: &DriverType, draft: &Draft) -> Result<ChangePlan, Vec<Problem>> {
    let problems = validate(driver, None, draft);
    if !problems.is_empty() {
        return Err(problems);
    }
    Ok(match driver.dialect() {
        Some(SqlDialect::Postgres) => transaction(postgres::create(driver, draft)),
        Some(SqlDialect::TSql) => tsql_transaction(tsql::create(driver, draft)),
        Some(SqlDialect::MySql) => statements(mysql::create(driver, draft)),
        Some(SqlDialect::ClickHouse) => statements(clickhouse::create(driver, draft)),
        // A table with indexes takes more than one statement, so they go in together.
        Some(SqlDialect::Sqlite) => match sqlite::create(driver, draft) {
            statements if statements.len() > 1 => transaction(statements),
            statements => ChangePlan { steps: statements.into_iter().map(Step::sql).collect(), warnings: Vec::new() },
        },
        _ => ChangePlan::default(),
    })
}

// What `transaction`, `tsql_transaction` and SQLite's in-place alter open and close a plan with.
const WRAPPERS: [(&[&str], &str); 2] =
    [(&["BEGIN"], "COMMIT"), (&["SET XACT_ABORT ON", "BEGIN TRANSACTION"], "COMMIT TRANSACTION")];

// SQL Server runs each step as a batch of its own.
fn formatted(driver: &DriverType, steps: &[Step]) -> Vec<String> {
    match driver.dialect() {
        Some(SqlDialect::TSql) => steps.iter().map(|step| format!("{};\nGO", step.sql)).collect(),
        _ => steps.iter().map(|step| terminate_statement(&step.sql)).collect(),
    }
}

fn transaction(statements: Vec<String>) -> ChangePlan {
    let steps = std::iter::once("BEGIN".to_string()).chain(statements).chain(std::iter::once("COMMIT".to_string()));
    ChangePlan { steps: steps.map(Step::sql).collect(), warnings: Vec::new() }
}

// For the engines that can't roll DDL back. More than one statement can stop halfway.
fn statements(statements: Vec<String>) -> ChangePlan {
    let warnings = if statements.len() > 1 { vec![Warning::NotAtomic] } else { Vec::new() };
    ChangePlan { steps: statements.into_iter().map(Step::sql).collect(), warnings }
}

// XACT_ABORT rolls the whole transaction back on the first error, which a batch-by-batch run needs.
fn tsql_transaction(statements: Vec<String>) -> ChangePlan {
    let open = ["SET XACT_ABORT ON", "BEGIN TRANSACTION"].map(String::from);
    let steps = open.into_iter().chain(statements).chain(std::iter::once("COMMIT TRANSACTION".to_string()));
    ChangePlan { steps: steps.map(Step::sql).collect(), warnings: Vec::new() }
}

// What ADD takes for a check. Without a name, the engine names it.
fn check_clause(driver: &DriverType, check: &Check) -> String {
    match check.name.as_str() {
        "" => format!("CHECK ({})", check.expression),
        name => format!("CONSTRAINT {} CHECK ({})", quote_ident(driver, name), check.expression),
    }
}

// FOREIGN KEY … REFERENCES …, named when the key has a name. NO ACTION is the default, so it's left out.
fn foreign_key_clause(driver: &DriverType, key: &ForeignKey, schema: &str) -> String {
    let ref_schema = if key.ref_schema.is_empty() { schema } else { &key.ref_schema };
    let target = table_ref(driver, ref_schema, &key.ref_table);
    let mut out = format!("FOREIGN KEY ({}) REFERENCES {target}", quote_ident_list(driver, &key.columns));
    if !key.ref_columns.is_empty() {
        out.push_str(&format!(" ({})", quote_ident_list(driver, &key.ref_columns)));
    }
    for (event, action) in [("UPDATE", key.on_update), ("DELETE", key.on_delete)] {
        if action != RefAction::NoAction {
            out.push_str(&format!(" ON {event} {}", action.sql()));
        }
    }
    match key.name.as_str() {
        "" => out,
        name => format!("CONSTRAINT {} {out}", quote_ident(driver, name)),
    }
}

// A new table's checks and foreign keys, as items of its CREATE TABLE.
fn created_constraints(driver: &DriverType, draft: &Draft) -> Vec<String> {
    let checks = draft.checks.iter().filter(|row| !row.dropped).map(|row| check_clause(driver, &row.value));
    let keys = draft.foreign_keys.iter().filter(|row| !row.dropped);
    checks.chain(keys.map(|row| foreign_key_clause(driver, &row.value, &draft.schema))).collect()
}

fn created_indexes(draft: &Draft) -> impl Iterator<Item = &StructIndex> {
    draft.indexes.iter().filter(|row| !row.dropped).map(|row| &row.value)
}

// The ddl.rs form of a column, for the dialects that render through it.
fn ddl_column(column: &StructColumn) -> DdlColumn {
    let identity = match column.identity {
        Identity::ByDefault => "BY DEFAULT".to_string(),
        Identity::Always => "ALWAYS".to_string(),
        Identity::Seeded { seed, increment } => format!("{seed}, {increment}"),
        Identity::None | Identity::AutoIncrement => String::new(),
    };
    DdlColumn {
        name: column.name.clone(),
        data_type: column.data_type.clone(),
        not_null: !column.nullable,
        default: column.default.clone(),
        collation: column.collation.clone(),
        identity,
        generated: column.generated.clone(),
        generated_virtual: column.generated_virtual,
    }
}

// "CHECK ((age > 0))" -> "(age > 0)": the keyword and one pair of parentheses around the whole expression.
pub fn check_body(definition: &str) -> String {
    let mut text = definition.trim();
    let keyword = text.get(..5).is_some_and(|head| head.eq_ignore_ascii_case("check"));
    if keyword && !text[5..].starts_with(|c: char| c.is_alphanumeric() || c == '_') {
        text = text[5..].trim_start();
    }
    let tokens = tokenize(text, None);
    let wrapped =
        tokens.first().is_some_and(|t| t.is_punct("(")) && tokens.last().is_some_and(|t| t.is_punct(")")) && {
            let mut depth = 0i32;
            let parens = tokens.iter().filter(|t| t.kind == TokenKind::Punct && (t.text == "(" || t.text == ")"));
            let closes: Vec<usize> = parens
                .filter_map(|t| {
                    depth += if t.text == "(" { 1 } else { -1 };
                    (depth == 0).then_some(t.start)
                })
                .collect();
            closes == [tokens.last().map_or(0, |t| t.start)]
        };
    if wrapped { text[1..text.len() - 1].trim().to_string() } else { text.to_string() }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameKind {
    Index,
    ForeignKey,
    Default,
    PrimaryKey,
}

// What a new object is called until the user names it. Empty where the engine names it itself.
pub fn suggested_name(driver: &DriverType, kind: NameKind, table: &str, columns: &[String], target: &str) -> String {
    let cols = columns.join("_");
    let dialect = driver.dialect();
    let (pg, tsql) = (dialect == Some(SqlDialect::Postgres), dialect == Some(SqlDialect::TSql));
    match kind {
        NameKind::Index if pg => format!("{table}_{cols}_idx"),
        NameKind::Index if tsql => format!("IX_{table}_{cols}"),
        NameKind::Index => format!("idx_{table}_{cols}"),
        NameKind::ForeignKey if pg => format!("{table}_{cols}_fkey"),
        NameKind::ForeignKey if tsql => format!("FK_{table}_{target}"),
        NameKind::ForeignKey => format!("fk_{table}_{target}"),
        NameKind::Default if tsql => format!("DF_{table}_{cols}"),
        NameKind::PrimaryKey if tsql => format!("PK_{table}"),
        NameKind::Default | NameKind::PrimaryKey => String::new(),
    }
}

pub fn type_suggestions(driver: &DriverType) -> &'static [&'static str] {
    match driver.dialect() {
        Some(SqlDialect::Postgres) => &[
            "bigint",
            "integer",
            "smallint",
            "numeric(12,2)",
            "real",
            "double precision",
            "boolean",
            "text",
            "varchar(255)",
            "uuid",
            "date",
            "timestamp",
            "timestamptz",
            "jsonb",
            "bytea",
        ],
        Some(SqlDialect::MySql) => &[
            "INT",
            "BIGINT",
            "TINYINT(1)",
            "DECIMAL(12,2)",
            "DOUBLE",
            "VARCHAR(255)",
            "TEXT",
            "DATE",
            "DATETIME",
            "TIMESTAMP",
            "JSON",
            "BLOB",
        ],
        Some(SqlDialect::Sqlite) => &["INTEGER", "REAL", "TEXT", "BLOB", "NUMERIC"],
        Some(SqlDialect::TSql) => &[
            "int",
            "bigint",
            "bit",
            "decimal(18,2)",
            "float",
            "nvarchar(255)",
            "nvarchar(max)",
            "date",
            "datetime2",
            "uniqueidentifier",
            "varbinary(max)",
        ],
        Some(SqlDialect::ClickHouse) => &[
            "UInt64",
            "Int64",
            "Int32",
            "Float64",
            "Decimal(18,2)",
            "String",
            "LowCardinality(String)",
            "Date",
            "DateTime",
            "DateTime64(3)",
            "UUID",
            "Bool",
        ],
        None => &[],
    }
}

#[cfg(test)]
mod fixtures;

#[cfg(test)]
mod tests {
    use barsql_core::{Check, ForeignKey, Identity, StructColumn, StructIndex, TableStructure};

    use super::fixtures::*;
    use super::*;

    #[test]
    fn an_unchanged_draft_plans_nothing() {
        let plan = plan_changes(&PG, &users(), &Draft::from_structure(&users())).expect("valid");
        assert!(plan.is_empty());
    }

    #[test]
    fn renames_are_told_from_drop_and_add() {
        let mut draft = Draft::from_structure(&users());
        draft.rename_column(1, "full_name".into());
        let renamed = changes(&users(), &draft);
        assert_eq!(renamed.renamed, [("name".to_string(), "full_name".to_string())]);
        assert!(renamed.dropped.is_empty() && renamed.added.is_empty() && renamed.modified.is_empty());

        let mut draft = Draft::from_structure(&users());
        draft.columns[1].dropped = true;
        draft.columns.push(added(column("name", "text")));
        let replaced = changes(&users(), &draft);
        assert_eq!((replaced.dropped.len(), replaced.added.len()), (1, 1));
        assert!(replaced.renamed.is_empty());
    }

    #[test]
    fn a_renamed_column_keeps_its_index() {
        let mut original = users();
        original.indexes =
            vec![StructIndex { name: "users_name_idx".into(), columns: vec!["name".into()], ..Default::default() }];
        let mut draft = Draft::from_structure(&original);
        draft.rename_column(1, "full_name".into());
        assert_eq!(draft.indexes[0].value.columns, ["full_name"]);
        let found = changes(&original, &draft);
        assert!(found.dropped_indexes.is_empty() && found.added_indexes.is_empty());
    }

    #[test]
    fn changed_rows_follow_renames_and_count_the_key_on_the_column() {
        let original = linked();
        let mut draft = Draft::from_structure(&original);
        draft.rename_column(1, "full_name".into());
        draft.columns[2].primary = true;
        draft.columns[4].dropped = true;
        draft.columns.push(added(column("slug", "text")));
        draft.indexes[2].dropped = true;
        draft.foreign_keys[1].value.ref_table = "states".into();
        draft.checks.push(Row::added(check("", "id > 0")));
        let rows = changed_rows(&original, &draft);
        let (added, changed, dropped) = (RowChange::Added, RowChange::Changed, RowChange::Dropped);
        assert_eq!(rows.columns, [(1, changed), (2, changed), (4, dropped), (5, added)]);
        assert_eq!(rows.indexes, [(2, dropped)]);
        assert_eq!(rows.foreign_keys, [(1, changed)]);
        assert_eq!(rows.checks, [(0, added)]);
        let found = changes(&original, &draft);
        assert_eq!(found.renamed, [("name".to_string(), "full_name".to_string())]);
        assert!(found.modified.is_empty() && found.primary_key.is_some());
    }

    fn linked() -> TableStructure {
        let mut original = users();
        original.indexes = vec![
            index("users_name_idx", &["name"], false),
            index("users_email_idx", &["email"], true),
            index("users_status_idx", &["status"], false),
        ];
        original.foreign_keys = vec![
            foreign_key("users_name_fkey", &["name"], "names", &["name"]),
            foreign_key("users_status_fkey", &["status"], "statuses", &["code"]),
        ];
        original
    }

    fn only_renames(found: &Changes) {
        assert!(found.dropped_indexes.is_empty() && found.added_indexes.is_empty(), "{found:?}");
        assert!(found.dropped_foreign_keys.is_empty() && found.added_foreign_keys.is_empty(), "{found:?}");
        assert!(found.primary_key.is_none() && found.dropped.is_empty() && found.added.is_empty(), "{found:?}");
    }

    fn indexed(draft: &Draft) -> Vec<Vec<String>> {
        draft.indexes.iter().map(|row| row.value.columns.clone()).collect()
    }

    fn keyed(draft: &Draft) -> Vec<Vec<String>> {
        draft.foreign_keys.iter().map(|row| row.value.columns.clone()).collect()
    }

    #[test]
    fn a_rename_through_a_duplicate_name_keeps_the_other_rows_references() {
        let original = linked();
        let mut draft = Draft::from_structure(&original);
        draft.rename_column(3, "name".into());
        assert_eq!(indexed(&draft), [["name"], ["email"], ["name"]]);
        draft.rename_column(3, "headline".into());
        assert_eq!(indexed(&draft), [["name"], ["email"], ["headline"]]);
        assert_eq!(keyed(&draft), [["name"], ["headline"]]);
        let found = changes(&original, &draft);
        assert_eq!(found.renamed, [("status".to_string(), "headline".to_string())]);
        only_renames(&found);
    }

    #[test]
    fn swapped_names_keep_each_columns_references() {
        let original = linked();
        let mut draft = Draft::from_structure(&original);
        draft.rename_column(1, "email".into());
        draft.rename_column(2, "name".into());
        assert_eq!(indexed(&draft), [["email"], ["name"], ["status"]]);
        assert_eq!(keyed(&draft), [["email"], ["status"]]);
        let found = changes(&original, &draft);
        assert_eq!(found.renamed.len(), 2);
        only_renames(&found);
    }

    #[test]
    fn a_plain_rename_follows_into_the_key_indexes_and_foreign_keys() {
        let original = linked();
        let mut draft = Draft::from_structure(&original);
        draft.rename_column(0, "user_id".into());
        draft.rename_column(1, "full_name".into());
        assert_eq!(draft.primary_columns(), ["user_id"]);
        assert_eq!(indexed(&draft)[0], ["full_name"]);
        assert_eq!(keyed(&draft)[0], ["full_name"]);
        let found = changes(&original, &draft);
        only_renames(&found);
        let plan = plan_changes(&PG, &original, &draft).expect("valid");
        let steps = sql(&plan);
        assert_eq!(steps.len(), 4, "{steps:?}");
        assert!(steps[1..3].iter().all(|step| step.contains("RENAME COLUMN")), "{steps:?}");
    }

    #[test]
    fn a_removed_row_leaves_the_others_their_references() {
        let mut draft = Draft::from_structure(&users());
        for name in ["a", "p", "q"] {
            draft.columns.push(added(column(name, "text")));
        }
        draft.indexes.push(Row::added(index("q_idx", &["q"], false)));
        draft.rename_column(6, "q".into());
        draft.remove_row(Section::Columns, 5);
        draft.rename_column(6, "r".into());
        assert_eq!(indexed(&draft), [["r"]]);
    }

    #[test]
    fn an_index_named_by_hand_takes_the_live_column_listed_first() {
        let mut draft = Draft::from_structure(&users());
        draft.rename_column(4, "name".into());
        draft.columns[1].dropped = true;
        draft.columns.push(added(column("name", "text")));
        draft.indexes.push(Row::added(index("name_idx", &["name"], false)));
        draft.rename_column(5, "nick".into());
        assert_eq!(indexed(&draft), [["name"]]);
        draft.rename_column(4, "alias".into());
        assert_eq!(indexed(&draft), [["alias"]]);
    }

    #[test]
    fn primary_key_changes_keep_the_old_name() {
        let mut original = users();
        original.columns.push(StructColumn { nullable: false, ..column("num", "integer") });
        let mut draft = Draft::from_structure(&original);
        draft.columns[5].primary = true;
        assert_eq!(draft.primary_columns(), ["id", "num"]);
        assert_eq!(
            changes(&original, &draft).primary_key,
            Some((Some(pk("users_pkey", &["id"])), Some(pk("users_pkey", &["id", "num"]))))
        );
    }

    fn tenants() -> TableStructure {
        TableStructure {
            schema: "public".into(),
            name: "accounts".into(),
            columns: vec![
                StructColumn { nullable: false, ..column("id", "integer") },
                StructColumn { nullable: false, ..column("tenant_id", "integer") },
                StructColumn { nullable: false, ..column("code", "text") },
                StructColumn { nullable: false, ..column("region", "text") },
            ],
            primary_key: Some(pk("accounts_pkey", &["tenant_id", "id"])),
            ..Default::default()
        }
    }

    #[test]
    fn a_key_in_another_order_than_the_columns_is_unchanged() {
        let original = tenants();
        let draft = Draft::from_structure(&original);
        assert_eq!(changes(&original, &draft).primary_key, None);
        assert!(plan_changes(&PG, &original, &draft).expect("valid").is_empty());

        let mut draft = Draft::from_structure(&original);
        draft.rename_column(0, "account_id".into());
        assert_eq!(changes(&original, &draft).primary_key, None);
    }

    #[test]
    fn a_changed_key_keeps_the_order_of_the_columns_that_stay() {
        let original = tenants();
        let new_key = |draft: &Draft| changes(&original, draft).primary_key.and_then(|(_, new)| new).map(|k| k.columns);
        let mut draft = Draft::from_structure(&original);
        draft.columns[3].primary = true;
        draft.columns[2].primary = true;
        assert_eq!(new_key(&draft), Some(vec!["tenant_id".into(), "id".into(), "code".into(), "region".into()]));

        let mut draft = Draft::from_structure(&original);
        draft.columns[2].primary = true;
        draft.columns[0].primary = false;
        assert_eq!(new_key(&draft), Some(vec!["tenant_id".into(), "code".into()]));

        let mut draft = Draft::from_structure(&original);
        draft.columns[3].primary = true;
        draft.rename_column(0, "account_id".into());
        assert_eq!(new_key(&draft), Some(vec!["tenant_id".into(), "account_id".into(), "region".into()]));
        let plan = plan_changes(&PG, &original, &draft).expect("valid");
        assert!(
            plan.steps.iter().any(|s| s.sql.contains(r#"PRIMARY KEY ("tenant_id", "account_id", "region")"#)),
            "{plan:?}"
        );
    }

    #[test]
    fn validation_reports_each_problem() {
        let problem = |section, row, kind| Problem { section, row, kind };
        let found =
            |driver: &DriverType, original: Option<&TableStructure>, draft: &Draft| validate(driver, original, draft);
        let original = users();
        let base = || Draft::from_structure(&original);

        let mut draft = Draft::new_table(&PG, "public");
        assert_eq!(found(&PG, None, &draft), [problem(Section::Table, 0, ProblemKind::EmptyTableName)]);
        draft.name = "people".into();
        assert!(found(&PG, None, &draft).is_empty());

        let mut draft = base();
        draft.columns[2].column.name = String::new();
        assert_eq!(found(&PG, Some(&original), &draft), [problem(Section::Columns, 2, ProblemKind::EmptyName)]);

        let mut draft = base();
        draft.columns.push(added(column("EMAIL", "text")));
        assert!(found(&PG, Some(&original), &draft).is_empty(), "PostgreSQL names keep their case");
        let duplicate = [problem(Section::Columns, 5, ProblemKind::DuplicateName)];
        assert_eq!(found(&DriverType::MySql, Some(&original), &draft), duplicate);
        draft.columns[5].column.name = "email".into();
        assert_eq!(found(&PG, Some(&original), &draft), duplicate);

        let mut draft = base();
        draft.columns[3].column.data_type = " ".into();
        assert_eq!(found(&PG, Some(&original), &draft), [problem(Section::Columns, 3, ProblemKind::EmptyType)]);

        let mut draft = base();
        draft.columns.iter_mut().for_each(|row| row.dropped = true);
        assert_eq!(found(&PG, Some(&original), &draft), [problem(Section::Columns, 0, ProblemKind::NoColumns)]);

        let mut draft = base();
        draft.indexes.push(Row::added(StructIndex { name: "empty_idx".into(), ..Default::default() }));
        assert_eq!(found(&PG, Some(&original), &draft), [problem(Section::Indexes, 0, ProblemKind::NoIndexColumns)]);

        let mut draft = base();
        draft.columns[4].dropped = true;
        let index = StructIndex { name: "legacy_idx".into(), columns: vec!["legacy".into()], ..Default::default() };
        draft.indexes.push(Row::added(index));
        let uses = ProblemKind::UsesDroppedColumn("legacy".into());
        assert_eq!(found(&PG, Some(&original), &draft), [problem(Section::Indexes, 0, uses)]);

        let fk = |columns: &[&str], ref_table: &str, ref_columns: &[&str]| ForeignKey {
            name: "users_org_fkey".into(),
            columns: columns.iter().map(|c| c.to_string()).collect(),
            ref_table: ref_table.into(),
            ref_columns: ref_columns.iter().map(|c| c.to_string()).collect(),
            ..Default::default()
        };
        let mut draft = base();
        draft.foreign_keys.push(Row::added(fk(&["email"], "orgs", &["id", "code"])));
        let count = ProblemKind::ForeignKeyColumnCount;
        assert_eq!(found(&PG, Some(&original), &draft), [problem(Section::ForeignKeys, 0, count)]);

        let mut draft = base();
        draft.foreign_keys.push(Row::added(fk(&["email"], "", &["id"])));
        let missing = ProblemKind::NoReferencedTable;
        assert_eq!(found(&PG, Some(&original), &draft), [problem(Section::ForeignKeys, 0, missing)]);

        let mut draft = base();
        draft.checks.push(Row::added(Check { name: "ck".into(), expression: "  ".into() }));
        assert_eq!(found(&PG, Some(&original), &draft), [problem(Section::Checks, 0, ProblemKind::EmptyExpression)]);

        let mut draft = base();
        draft.foreign_keys.push(Row::added(fk(&["email"], "orgs", &["id"])));
        let unsupported = ProblemKind::Unsupported;
        assert_eq!(
            found(&DriverType::ClickHouse, Some(&original), &draft),
            [problem(Section::ForeignKeys, 0, unsupported.clone())]
        );

        let mut draft = base();
        draft.columns[0].column.identity = Identity::None;
        assert_eq!(found(&MS, Some(&original), &draft), [problem(Section::Columns, 0, unsupported)]);
    }

    #[test]
    fn script_terminates_statements_and_separates_tsql_batches() {
        let plan = ChangePlan { steps: vec![Step::sql("A"), Step::sql("B")], warnings: Vec::new() };
        assert_eq!(plan.script(&PG), "A;\n\nB;");
        assert_eq!(plan.script(&MS), "A;\nGO\n\nB;\nGO");
    }

    #[test]
    fn the_preview_leaves_out_the_transaction_around_the_changes() {
        let wrapped = transaction(vec!["A".into(), "B".into()]);
        assert_eq!((wrapped.body().len(), wrapped.in_transaction()), (2, true));
        assert_eq!(wrapped.preview(&PG), "A;\nB;");
        let batches = tsql_transaction(vec!["A".into()]);
        assert_eq!((batches.preview(&MS), batches.in_transaction()), ("A;\nGO".to_string(), true));
        let steps = ["PRAGMA foreign_keys = OFF", "BEGIN", "A", "COMMIT", "PRAGMA foreign_keys = ON"];
        let rebuild = ChangePlan { steps: steps.map(Step::sql).to_vec(), warnings: Vec::new() };
        assert_eq!((rebuild.body().len(), rebuild.in_transaction()), (5, false), "a rebuild shows whole");
        let single = ChangePlan { steps: vec![Step::sql("A")], warnings: Vec::new() };
        assert_eq!((single.preview(&PG), single.in_transaction()), ("A;".to_string(), false));
    }

    #[test]
    fn check_bodies_lose_their_wrapper() {
        assert_eq!(check_body("CHECK ((age > 0))"), "(age > 0)");
        assert_eq!(check_body("([a]>(0))"), "[a]>(0)");
        assert_eq!(check_body("age > 0"), "age > 0");
        assert_eq!(check_body("(a > 0) AND (b > 0)"), "(a > 0) AND (b > 0)");
    }

    #[test]
    fn new_tables_start_with_an_id_key() {
        let id = |driver: &DriverType| {
            let draft = Draft::new_table(driver, "s");
            assert_eq!((draft.name.as_str(), draft.columns.len()), ("", 1));
            let row = &draft.columns[0];
            assert!(row.primary && !row.column.nullable && row.origin.is_none());
            (row.column.name.clone(), row.column.data_type.clone(), row.column.identity)
        };
        assert_eq!(id(&PG), ("id".into(), "bigint".into(), Identity::ByDefault));
        assert_eq!(id(&DriverType::MySql), ("id".into(), "BIGINT".into(), Identity::AutoIncrement));
        assert_eq!(id(&DriverType::Sqlite), ("id".into(), "INTEGER".into(), Identity::None));
        assert_eq!(id(&DriverType::Turso), ("id".into(), "INTEGER".into(), Identity::None));
        assert_eq!(id(&MS), ("id".into(), "bigint".into(), Identity::Seeded { seed: 1, increment: 1 }));
        assert_eq!(id(&DriverType::ClickHouse), ("id".into(), "UInt64".into(), Identity::None));
    }

    #[test]
    fn names_follow_engine_conventions() {
        let email = ["email".to_string()];
        assert_eq!(suggested_name(&MS, NameKind::Index, "users", &email, ""), "IX_users_email");
        assert_eq!(suggested_name(&PG, NameKind::Index, "users", &email, ""), "users_email_idx");
        assert_eq!(suggested_name(&DriverType::MySql, NameKind::Index, "users", &email, ""), "idx_users_email");
        let org = ["org_id".to_string()];
        assert_eq!(suggested_name(&PG, NameKind::ForeignKey, "users", &org, "orgs"), "users_org_id_fkey");
        assert_eq!(suggested_name(&MS, NameKind::ForeignKey, "users", &org, "orgs"), "FK_users_orgs");
        assert_eq!(suggested_name(&MS, NameKind::Default, "users", &["status".into()], ""), "DF_users_status");
        assert_eq!(suggested_name(&MS, NameKind::PrimaryKey, "users", &[], ""), "PK_users");
        assert_eq!(suggested_name(&PG, NameKind::PrimaryKey, "users", &[], ""), "");
        assert!(type_suggestions(&DriverType::Turso).contains(&"BLOB"));
    }
}
