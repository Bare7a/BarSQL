// SQL language service for the editor. All offsets are byte offsets into the text passed in, and the
// editor maps them to its own positions.
mod cache;
pub mod catalog;
pub mod completion;
pub mod context;
pub mod definition;
pub mod diagnostics;
pub mod functions;
pub mod hover;
pub mod labels;
pub mod query;
pub mod quoting;
pub mod statements;
pub mod suggestions;
pub mod text;
pub mod tokens;
pub mod transaction;
pub mod unknown;

pub use catalog::{Catalog, ColumnMap, OrderedMap, TableBinding};
pub use completion::{
    at_join_condition_start, bindings_needing_columns, build_completion_items, completion_replace_range, fk_join_items,
};
pub use context::{Clause, CursorSlot, SqlCursor, StatementShape, analyze_cursor};
pub use definition::{Definition, analyze_definition};
pub use diagnostics::{SqlDiagnostic, collect_schema_diagnostics};
pub use functions::{CallForm, FunctionCatalog, FunctionDoc, KindMask};
pub use hover::{ColumnLookup, HoverQuery, HoverSubject, analyze_hover};
pub use labels::SqlLabels;
pub use query::{
    ParsedQuery, QueryTableRef, parse_query, qualifiers, resolve_dot_completion, resolve_qualifier_to_table,
};
pub use statements::{
    EditorStatement, StatementSpans, current_statement_range, current_statement_start, parse_statements,
    statement_at_offset, statement_at_run_line, statement_spans,
};
pub use suggestions::{CompletionContext, CompletionItem, ItemKind};
pub use tokens::{Token, TokenKind, tokenize};
pub use transaction::{TxnControl, detect_transaction_control};
pub use unknown::{UnknownKind, closest, find_name, unknown_name};
