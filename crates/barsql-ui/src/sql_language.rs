use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use anyhow::Result;
use barsql_core::DriverType;
use barsql_sql::display_type;
use barsql_sql::lang::quoting::{column_cache_key, format_sql_identifier};
use barsql_sql::lang::suggestions::{filter_keywords, match_score, name_score, rank};
use barsql_sql::lang::{
    self, Catalog, ColumnMap, CompletionContext, Definition, HoverSubject, ItemKind, SqlDiagnostic, SqlLabels,
    TokenKind,
};
use gpui_kit::component::input::{CompletionProvider, DefinitionProvider};
use gpui_kit::component::{Rope, RopeExt};
use gpui_kit::{App, Task, Window};
use lsp_types::{
    CompletionContext as TriggerContext, CompletionItemKind, CompletionItemLabelDetails, CompletionResponse,
    CompletionTextEdit, InsertTextFormat, LocationLink, Range as LspRange, TextEdit, Uri,
};

use crate::i18n::I18n;
use crate::schema::{self, ColumnsLoad};

// VS Code's default word separators.
pub const WORD_SEPARATORS: &str = "`~!@#$%^&*()-=+[{]}\\|;:'\",.<>/?";

#[derive(Clone)]
pub struct SqlLanguage {
    // Swapped when the tab moves to another database of its connection.
    connection_id: RefCell<String>,
    driver: DriverType,
}

impl SqlLanguage {
    pub fn new(connection_id: String, driver: DriverType) -> Self {
        Self { connection_id: RefCell::new(connection_id), driver }
    }

    pub fn set_connection_id(&self, id: String) {
        *self.connection_id.borrow_mut() = id;
    }

    pub fn connection_id(&self) -> String {
        self.connection_id.borrow().clone()
    }

    fn catalog(&self, cx: &App) -> Arc<Catalog> {
        schema::catalog(cx, &self.connection_id())
            .unwrap_or_else(|| Arc::new(Catalog::new(self.driver.clone(), Vec::new(), Vec::new())))
    }

    pub fn columns(&self, schema: &str, table: &str, cx: &mut App) -> ColumnsLoad {
        schema::columns(&self.connection_id(), schema, table, cx)
    }

    // `offset` clamped to the text, and the range of the statement around it.
    fn statement_around(&self, text: &str, offset: usize) -> (usize, Range<usize>) {
        let offset = offset.min(text.len());
        (offset, lang::statement_spans(text, Some(&self.driver)).current_range(offset, text.len()))
    }

    // The span of the name at `offset` and where Go to Definition takes it. A declaration's span is absolute.
    pub fn definition(&self, text: &str, offset: usize, cx: &App) -> Option<(Range<usize>, Definition)> {
        let (offset, range) = self.statement_around(text, offset);
        let catalog = self.catalog(cx);
        let stmt = &text[range.clone()];
        let parsed = lang::parse_query(stmt, &catalog);
        let (span, definition) =
            lang::analyze_definition(stmt, offset - range.start, &parsed, &catalog, Some(&self.driver))?;
        let shift = |r: Range<usize>| range.start + r.start..range.start + r.end;
        let definition = match definition {
            Definition::Declared(declared) => Definition::Declared(shift(declared)),
            other => other,
        };
        Some((shift(span), definition))
    }

    // The span of the name at `offset`, and what it refers to.
    pub fn hover_subject(&self, text: &str, offset: usize, cx: &App) -> Option<(Range<usize>, HoverSubject)> {
        let (offset, range) = self.statement_around(text, offset);
        let catalog = self.catalog(cx);
        let stmt = &text[range.clone()];
        let query = lang::analyze_hover(stmt, offset - range.start, &lang::parse_query(stmt, &catalog), &catalog)?;
        Some((range.start + query.start..range.start + query.end, query.subject))
    }
}

// A declaration is a place in the same text. A table, or the table a column belongs to, is a `barsql://table/`
// link, which the query tab's document handler opens as a table view.
pub struct SqlDefinitions(pub Rc<SqlLanguage>);

const TABLE_LINK: &str = "barsql://table/";

fn hex(text: &str) -> String {
    text.bytes().map(|b| format!("{b:02x}")).collect()
}

fn unhex(text: &str) -> Option<String> {
    let bytes: Option<Vec<u8>> =
        (0..text.len()).step_by(2).map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok()).collect();
    String::from_utf8(bytes?).ok()
}

fn table_uri(schema: &str, table: &str) -> Option<Uri> {
    format!("{TABLE_LINK}{}/{}", hex(schema), hex(table)).parse().ok()
}

// The schema and table of a link from `SqlDefinitions`.
pub fn linked_table(uri: &Uri) -> Option<(String, String)> {
    let (schema, table) = uri.as_str().strip_prefix(TABLE_LINK)?.split_once('/')?;
    Some((unhex(schema)?, unhex(table)?))
}

impl DefinitionProvider for SqlDefinitions {
    fn definitions(&self, rope: &Rope, offset: usize, _: &mut Window, cx: &mut App) -> Task<Result<Vec<LocationLink>>> {
        let text = rope.to_string();
        let Some((span, definition)) = self.0.definition(&text, offset, cx) else { return Task::ready(Ok(Vec::new())) };
        let origin = lsp_range(rope, span);
        let link = move |uri: Option<Uri>, target: LspRange| {
            uri.map(|uri| LocationLink {
                origin_selection_range: Some(origin),
                target_uri: uri,
                target_range: target,
                target_selection_range: target,
            })
        };
        match definition {
            Definition::Declared(range) => {
                Task::ready(Ok(link("barsql://editor".parse().ok(), lsp_range(rope, range)).into_iter().collect()))
            }
            Definition::Table { schema, name } => {
                Task::ready(Ok(link(table_uri(&schema, &name), origin).into_iter().collect()))
            }
            // The first table that has the column, as the hover card finds it.
            Definition::Column(lookup) => {
                let language = self.0.clone();
                cx.spawn(async move |cx| {
                    for binding in lookup.bindings {
                        let load = cx.update(|cx| language.columns(&binding.schema, &binding.table, cx));
                        let columns = load.await.unwrap_or_default();
                        if columns.iter().any(|c| c.name.to_lowercase() == lookup.name) {
                            return Ok(link(table_uri(&binding.schema, &binding.table), origin).into_iter().collect());
                        }
                    }
                    Ok(Vec::new())
                })
            }
        }
    }
}

impl CompletionProvider for SqlLanguage {
    fn completions(
        &self,
        text: &Rope,
        offset: usize,
        trigger: TriggerContext,
        _: &mut Window,
        cx: &mut App,
    ) -> Task<Result<CompletionResponse>> {
        let sql = text.to_string();
        let (offset, range) = self.statement_around(&sql, offset);
        // Quick suggestions stay quiet inside strings and comments.
        if in_string_or_comment(&sql[range.clone()], offset - range.start, &self.driver) {
            return Task::ready(Ok(CompletionResponse::Array(Vec::new())));
        }
        // A space only brings up the foreign-key conditions right after a JOIN's ON.
        let joins_only = trigger.trigger_character.as_deref() == Some(" ");
        if joins_only && !lang::at_join_condition_start(&sql[range.start..offset], Some(&self.driver)) {
            return Task::ready(Ok(CompletionResponse::Array(Vec::new())));
        }
        // So `sales.` lists the tables of a schema that hasn't loaded yet.
        let named = lang::qualifiers(&sql[range.clone()], Some(&self.driver));
        let id = self.connection_id();
        let loading = schema::load_named_schemas(&id, &named, cx);
        if !loading.is_empty() {
            let loaded = schema::tables_loaded(&id, loading, cx);
            let (language, rope) = (self.clone(), text.clone());
            return cx.spawn(async move |cx| {
                loaded.await;
                cx.update(|cx| language.complete(&rope, sql, offset, range, joins_only, cx)).await
            });
        }
        self.complete(text, sql, offset, range, joins_only, cx)
    }

    fn is_completion_trigger(&self, _: usize, new_text: &str, _: &mut App) -> bool {
        let mut chars = new_text.chars();
        match (chars.next(), chars.next()) {
            (Some(c), None) => c.is_alphabetic() || matches!(c, '_' | '.' | ' '),
            _ => false,
        }
    }
}

impl SqlLanguage {
    fn complete(
        &self,
        text: &Rope,
        sql: String,
        offset: usize,
        range: Range<usize>,
        joins_only: bool,
        cx: &mut App,
    ) -> Task<Result<CompletionResponse>> {
        let catalog = self.catalog(cx);
        let parsed = lang::parse_query(&sql[range.clone()], &catalog);
        let loads: Vec<_> = lang::bindings_needing_columns(&sql[range.start..offset], &parsed, Some(&catalog))
            .into_iter()
            .map(|b| {
                let id = self.connection_id();
                (column_cache_key(&b.schema, &b.table), schema::columns(&id, &b.schema, &b.table, cx))
            })
            .collect();
        let labels = cx.global::<I18n>().sql_labels();
        let (rope, driver) = (text.clone(), self.driver.clone());
        cx.spawn(async move |_| {
            let mut columns = ColumnMap::new();
            for (key, load) in loads {
                columns.insert(key, load.await.unwrap_or_default());
            }
            let ctx =
                CompletionContext { catalog: &catalog, columns_by_table: &columns, columns: &[], labels: &labels };
            let mut items = match joins_only {
                true => lang::fk_join_items(&ctx, &parsed.query_tables),
                false => lang::build_completion_items(&ctx, &sql, offset, &parsed, range.start),
            };
            items.sort_by(|a, b| a.sort_text.cmp(&b.sort_text).then_with(|| a.label.cmp(&b.label)));
            let before = &sql[range.start..offset];
            let replace =
                lang::completion_replace_range(offset, before, word_start(&sql, offset)..offset, Some(&driver));
            let edit = lsp_range(&rope, replace);
            Ok(CompletionResponse::Array(items.into_iter().map(|item| lsp_completion(item, edit)).collect()))
        })
    }
}

// Completion for a table view's WHERE filter. Columns rank above the WHERE keywords.
pub struct FilterCompletion {
    pub columns: Vec<(String, String)>,
    pub driver: DriverType,
}

impl CompletionProvider for FilterCompletion {
    fn completions(
        &self,
        text: &Rope,
        offset: usize,
        _: TriggerContext,
        _: &mut Window,
        cx: &mut App,
    ) -> Task<Result<CompletionResponse>> {
        let condition = text.to_string();
        let offset = offset.min(condition.len());
        let start = word_start(&condition, offset);
        let prefix = condition[start..offset].to_lowercase();
        let range = lsp_range(text, start..offset);
        let labels = cx.global::<I18n>().sql_labels();
        let item =
            |label: &str, kind, detail: Option<String>, sort_text: String, insert: String| lsp_types::CompletionItem {
                label: label.to_string(),
                kind: Some(kind),
                detail,
                sort_text: Some(sort_text),
                text_edit: Some(CompletionTextEdit::Edit(TextEdit { range, new_text: insert })),
                ..Default::default()
            };
        let mut items: Vec<lsp_types::CompletionItem> = self
            .columns
            .iter()
            .filter_map(|(name, data_type)| {
                let score = name_score(name, &prefix)?;
                let detail = match data_type.is_empty() {
                    true => labels.column.clone(),
                    false => display_type(self.driver.dialect(), data_type),
                };
                let insert = format_sql_identifier(name, &self.driver);
                Some(item(name, CompletionItemKind::FIELD, Some(detail), rank(0, score, name), insert))
            })
            .collect();
        items.extend(filter_keywords(Some(&self.driver)).into_iter().filter_map(|keyword| {
            let score = match_score(keyword, &prefix)?;
            Some(item(keyword, CompletionItemKind::KEYWORD, None, rank(1, score, keyword), keyword.to_string()))
        }));
        items.sort_by(|a, b| a.sort_text.cmp(&b.sort_text));
        Task::ready(Ok(CompletionResponse::Array(items)))
    }

    fn is_completion_trigger(&self, _: usize, new_text: &str, _: &mut App) -> bool {
        let mut chars = new_text.chars();
        match (chars.next(), chars.next()) {
            (Some(c), None) => c.is_alphabetic() || c == '_',
            _ => false,
        }
    }
}

// Unknown-table warnings, minus the reference under the caret so typing doesn't flicker. Also the withheld span.
pub fn diagnostics(
    sql: &str,
    catalog: &Catalog,
    labels: &SqlLabels,
    cursor: usize,
) -> (Vec<SqlDiagnostic>, Option<Range<usize>>) {
    let (shown, withheld): (Vec<_>, Vec<_>) = lang::collect_schema_diagnostics(sql, catalog, labels)
        .into_iter()
        .partition(|d| cursor < d.start || cursor > d.end);
    let span = withheld.iter().map(|d| d.start).min().zip(withheld.iter().map(|d| d.end).max());
    (shown, span.map(|(start, end)| start..end))
}

pub fn lsp_range(rope: &Rope, range: Range<usize>) -> LspRange {
    LspRange::new(rope.offset_to_position(range.start), rope.offset_to_position(range.end))
}

fn lsp_completion(item: lang::CompletionItem, range: LspRange) -> lsp_types::CompletionItem {
    let kind = match item.kind {
        ItemKind::Keyword => CompletionItemKind::KEYWORD,
        ItemKind::Field => CompletionItemKind::FIELD,
        ItemKind::Class => CompletionItemKind::CLASS,
        ItemKind::Module => CompletionItemKind::MODULE,
        ItemKind::Function => CompletionItemKind::FUNCTION,
        // LSP has no procedure kind, and nothing else here sends METHOD.
        ItemKind::Procedure => CompletionItemKind::METHOD,
    };
    lsp_types::CompletionItem {
        kind: Some(kind),
        detail: item.detail,
        label_details: item
            .label_detail
            .map(|detail| CompletionItemLabelDetails { detail: Some(detail), description: None }),
        sort_text: Some(item.sort_text),
        insert_text_format: item.snippet.then_some(InsertTextFormat::SNIPPET),
        text_edit: Some(CompletionTextEdit::Edit(TextEdit { range, new_text: item.insert_text })),
        label: item.label,
        ..Default::default()
    }
}

pub fn word_start(text: &str, offset: usize) -> usize {
    text[..offset].char_indices().rev().take_while(|(_, c)| continues_word(*c)).last().map_or(offset, |(i, _)| i)
}

pub fn continues_word(c: char) -> bool {
    !c.is_whitespace() && !WORD_SEPARATORS.contains(c)
}

// A line comment runs to the end of its line, so a caret at that end is still inside it.
fn in_string_or_comment(stmt: &str, offset: usize, driver: &DriverType) -> bool {
    lang::tokenize(stmt, Some(driver)).iter().any(|t| {
        let line_comment = t.kind == TokenKind::Comment && !t.text.starts_with("/*");
        matches!(t.kind, TokenKind::String | TokenKind::Comment)
            && t.start < offset
            && (offset < t.end || (offset == t.end && (t.unterminated || line_comment)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_end_at_separators() {
        assert_eq!(word_start("SELECT us", 9), 7);
        assert_eq!(word_start("SELECT u.na", 11), 9);
        assert_eq!(word_start("SELECT naïve", 13), 7);
        assert_eq!(word_start("SELECT ", 7), 7);
    }

    #[test]
    fn strings_and_comments_are_detected_at_the_caret() {
        let pg = DriverType::Postgres;
        assert!(in_string_or_comment("SELECT 'ab", 9, &pg));
        assert!(!in_string_or_comment("SELECT 'ab'", 11, &pg));
        assert!(in_string_or_comment("SELECT 1 -- note", 16, &pg));
        assert!(!in_string_or_comment("SELECT 1 /* x */", 16, &pg));
        assert!(!in_string_or_comment("SELECT us", 9, &pg));
    }
}
