use std::ops::Range;

use gpui_kit::base::input::{AddCursorAbove, AddCursorBelow};
use gpui_kit::component::RopeExt as _;
use gpui_kit::component::input::{
    Backspace, Copy, Cut, DeleteToNextWordEnd, DeleteToPreviousWordStart, EditorState, Escape, GoToDefinition, Paste,
    Undo,
};
use gpui_kit::*;
use lsp_types::Position;

use crate::actions::os_binding;
use crate::dialogs::{self, Prompt};
use crate::i18n::t;
use crate::occurrences::{self, Query, Session, find_all, find_next, overlaps, word_at};
use crate::sql_language::WORD_SEPARATORS;

// Line and multi-cursor commands from VS Code and Zed that GPUI Kit's editor lacks. The line commands act on the main
// selection.
actions!(
    editor_commands,
    [
        CutLine,
        CopyLine,
        PasteLine,
        SelectNextOccurrence,
        SelectAllOccurrences,
        SkipOccurrence,
        UnselectLastOccurrence,
        SelectLine,
        MoveLineUp,
        MoveLineDown,
        DuplicateLineUp,
        DuplicateLineDown,
        DeleteLine,
        ToggleComment,
        GoToLine,
    ]
);

pub const CONTEXT: &str = "CodeEditor";
// Clipboard metadata for a line copied or cut with no selection, so it pastes as a whole line.
const WHOLE_LINE: &str = "barsql-whole-line";

pub fn init(cx: &mut App) {
    // The editor's own input. GPUI Kit's find box is an Input inside it too.
    let context = Some("CodeEditor > Input && mode == editor");
    // Ahead of Ctrl+X, C and V, as menus show the key bound last.
    if !cfg!(target_os = "macos") {
        cx.bind_keys([
            KeyBinding::new("shift-delete", CutLine, context),
            KeyBinding::new("ctrl-insert", CopyLine, context),
            KeyBinding::new("shift-insert", PasteLine, context),
        ]);
    }
    cx.bind_keys([
        os_binding("secondary-x", CutLine, context, cx),
        os_binding("secondary-c", CopyLine, context, cx),
        os_binding("secondary-v", PasteLine, context, cx),
        os_binding("secondary-d", SelectNextOccurrence, context, cx),
        os_binding("secondary-shift-l", SelectAllOccurrences, context, cx),
        os_binding("secondary-k secondary-d", SkipOccurrence, context, cx),
        os_binding("secondary-u", UnselectLastOccurrence, context, cx),
        os_binding("secondary-l", SelectLine, context, cx),
        KeyBinding::new("alt-up", MoveLineUp, context),
        KeyBinding::new("alt-down", MoveLineDown, context),
        KeyBinding::new("shift-alt-up", DuplicateLineUp, context),
        KeyBinding::new("shift-alt-down", DuplicateLineDown, context),
        os_binding("secondary-shift-d", DuplicateLineDown, context, cx),
        os_binding("secondary-shift-k", DeleteLine, context, cx),
        os_binding("secondary-/", ToggleComment, context, cx),
        KeyBinding::new("f12", GoToDefinition, context),
        // Control on macOS too, as in VS Code, since Cmd+G finds the next match there.
        KeyBinding::new("ctrl-g", GoToLine, context),
    ]);
    // Alt+Shift+Up/Down duplicate lines here, so Linux gets VS Code's add-cursor keys instead of GPUI Kit's.
    if !cfg!(any(target_os = "macos", target_os = "windows")) {
        cx.bind_keys([
            KeyBinding::new("ctrl-shift-up", AddCursorAbove, context),
            KeyBinding::new("ctrl-shift-down", AddCursorBelow, context),
        ]);
    }
}

// `comment` is the language's line comment prefix. None disables Toggle Comment.
pub fn handlers<E: InteractiveElement>(el: E, editor: &Entity<EditorState>, comment: Option<&'static str>) -> E {
    let on = || editor.clone();
    el.on_action({
        let editor = on();
        move |_: &CutLine, window, cx| cut_line(&editor, window, cx)
    })
    .on_action({
        let editor = on();
        move |_: &GoToLine, window, cx| go_to_line(&editor, window, cx)
    })
    .on_action({
        let editor = on();
        move |_: &CopyLine, window, cx| copy_line(&editor, window, cx)
    })
    .on_action({
        let editor = on();
        move |_: &PasteLine, window, cx| paste_line(&editor, window, cx)
    })
    .on_action({
        let editor = on();
        move |_: &SelectNextOccurrence, _, cx| select_next_occurrence(&editor, cx)
    })
    .on_action({
        let editor = on();
        move |_: &SelectAllOccurrences, _, cx| select_all_occurrences(&editor, cx)
    })
    .on_action({
        let editor = on();
        move |_: &SkipOccurrence, _, cx| skip_occurrence(&editor, cx)
    })
    .on_action({
        let editor = on();
        move |_: &UnselectLastOccurrence, _, cx| unselect_last_occurrence(&editor, cx)
    })
    // Escape drops the extra cursors but keeps the main selection, so Select Next Occurrence starts over from it.
    .capture_action(|_: &Escape, _, cx| occurrences::end_session(cx))
    .capture_action({
        let editor = on();
        move |_: &DeleteToPreviousWordStart, window, cx| delete_word(&editor, true, window, cx)
    })
    .capture_action({
        let editor = on();
        move |_: &DeleteToNextWordEnd, window, cx| delete_word(&editor, false, window, cx)
    })
    .capture_action({
        let editor = on();
        move |_: &Undo, _, cx| restore_carets(&editor, cx)
    })
    .on_action({
        let editor = on();
        move |_: &SelectLine, _, cx| select(&editor, cx, select_line)
    })
    .on_action({
        let editor = on();
        move |_: &MoveLineUp, window, cx| edit(&editor, window, cx, |text, sel| move_lines(text, sel, true))
    })
    .on_action({
        let editor = on();
        move |_: &MoveLineDown, window, cx| edit(&editor, window, cx, |text, sel| move_lines(text, sel, false))
    })
    .on_action({
        let editor = on();
        move |_: &DuplicateLineUp, window, cx| {
            edit(&editor, window, cx, |text, sel| Some(duplicate_lines(text, sel, false)))
        }
    })
    .on_action({
        let editor = on();
        move |_: &DuplicateLineDown, window, cx| {
            edit(&editor, window, cx, |text, sel| Some(duplicate_lines(text, sel, true)))
        }
    })
    .on_action({
        let editor = on();
        move |_: &DeleteLine, window, cx| edit(&editor, window, cx, |text, sel| Some(delete_lines(text, sel)))
    })
    .on_action({
        let editor = on();
        move |_: &ToggleComment, window, cx| {
            if let Some(prefix) = comment {
                edit(&editor, window, cx, |text, sel| Some(toggle_comment(text, sel, prefix)))
            }
        }
    })
}

// Range to replace, replacement text, selection afterwards.
type Change = (Range<usize>, String, Range<usize>);

fn read(editor: &Entity<EditorState>, cx: &App) -> (String, Range<usize>, bool) {
    let state = editor.read(cx);
    (state.value().to_string(), state.selected_range(), state.is_editable())
}

fn edit(
    editor: &Entity<EditorState>,
    window: &mut Window,
    cx: &mut App,
    change: impl FnOnce(&str, Range<usize>) -> Option<Change>,
) {
    let (text, sel, editable) = read(editor, cx);
    let Some((range, new, select)) = change(&text, sel).filter(|_| editable) else { return };
    editor.update(cx, |state, cx| {
        replace_range(state, range, new, window, cx);
        state.set_selected_range(select, cx);
    });
}

// Unlike selecting the range and calling `replace`, this leaves the caret where it was for undo to put back.
pub(crate) fn replace_range(
    state: &mut EditorState,
    range: Range<usize>,
    new: String,
    window: &mut Window,
    cx: &mut Context<EditorState>,
) {
    let text = state.text();
    let range = lsp_types::Range::new(text.offset_to_position(range.start), text.offset_to_position(range.end));
    state.apply_lsp_edits(&vec![lsp_types::TextEdit::new(range, new)], window, cx);
}

fn select(editor: &Entity<EditorState>, cx: &mut App, pick: impl FnOnce(&str, Range<usize>) -> Option<Range<usize>>) {
    let (text, sel, _) = read(editor, cx);
    if let Some(range) = pick(&text, sel) {
        editor.update(cx, |state, cx| state.set_selected_range(range, cx));
    }
}

// Asks for a line, or line:column, and puts the caret there. A line past the end goes to the last one.
pub fn go_to_line(editor: &Entity<EditorState>, window: &mut Window, cx: &mut App) {
    let at = editor.read(cx).cursor_position();
    let prompt = Prompt {
        title: t(cx, "goToLine.title"),
        description: None,
        label: t(cx, "goToLine.label"),
        placeholder: format!("{}:{}", at.line + 1, at.character + 1).into(),
        initial: String::new(),
        confirm: t(cx, "goToLine.go"),
    };
    let editor = editor.clone();
    dialogs::prompt(prompt, window, cx, move |input, window, cx| {
        let Some((line, column)) = parse_line(&input) else { return };
        editor.update(cx, |state, cx| {
            let last = state.text().lines_len().saturating_sub(1) as u32;
            state.set_cursor_position(Position::new((line - 1).min(last), column - 1), window, cx);
        });
    });
}

// "12" or "12:5", counted from 1.
fn parse_line(input: &str) -> Option<(u32, u32)> {
    let (line, column) = input.trim().split_once(':').unwrap_or((input.trim(), ""));
    let line = line.parse::<u32>().ok().filter(|&line| line > 0)?;
    let column = match column {
        "" => 1,
        column => column.parse::<u32>().ok().filter(|&column| column > 0)?,
    };
    Some((line, column))
}

// With no selection, cuts the whole line including its newline.
fn cut_line(editor: &Entity<EditorState>, window: &mut Window, cx: &mut App) {
    let (text, sel, editable) = read(editor, cx);
    if !sel.is_empty() {
        window.dispatch_action(Box::new(Cut), cx);
    } else if editable {
        cx.write_to_clipboard(ClipboardItem::new_string_with_metadata(line_text(&text, sel.start), WHOLE_LINE.into()));
        let (range, _, select) = delete_lines(&text, sel);
        editor.update(cx, |state, cx| {
            replace_range(state, range, String::new(), window, cx);
            state.set_selected_range(select, cx);
        });
    }
}

fn copy_line(editor: &Entity<EditorState>, window: &mut Window, cx: &mut App) {
    let (text, sel, _) = read(editor, cx);
    if sel.is_empty() {
        cx.write_to_clipboard(ClipboardItem::new_string_with_metadata(line_text(&text, sel.start), WHOLE_LINE.into()));
    } else {
        window.dispatch_action(Box::new(Copy), cx);
    }
}

// Like VS Code, a whole-line copy pastes above the caret's line and the caret keeps its place. Anything else, or a
// paste over a selection, is a normal paste.
fn paste_line(editor: &Entity<EditorState>, window: &mut Window, cx: &mut App) {
    let (text, sel, editable) = read(editor, cx);
    let line = cx
        .read_from_clipboard()
        .filter(|item| editable && sel.is_empty() && item.metadata().is_some_and(|meta| meta == WHOLE_LINE))
        .and_then(|item| item.text());
    let Some(line) = line else {
        window.dispatch_action(Box::new(Paste), cx);
        return;
    };
    let (start, caret) = (line_start(&text, sel.start), sel.start + line.len());
    editor.update(cx, |state, cx| {
        replace_range(state, start..start, line, window, cx);
        state.set_selected_range(caret..caret, cx);
    });
}

fn line_start(text: &str, at: usize) -> usize {
    text[..at].rfind('\n').map_or(0, |ix| ix + 1)
}

// Before the line's \r\n or \n.
fn line_end(text: &str, at: usize) -> usize {
    let end = text[at..].find('\n').map_or(text.len(), |ix| at + ix);
    if end < text.len() && text[..end].ends_with('\r') { end - 1 } else { end }
}

// Length of the line break at `at`, 0 at the end.
fn break_after(text: &str, at: usize) -> usize {
    if text[at..].starts_with("\r\n") { 2 } else { usize::from(text[at..].starts_with('\n')) }
}

fn break_before(text: &str, at: usize) -> usize {
    if text[..at].ends_with("\r\n") { 2 } else { usize::from(text[..at].ends_with('\n')) }
}

// The break that ends or precedes the block, so lines it moves or copies keep the document's endings.
fn line_break(text: &str, block: &Range<usize>) -> &'static str {
    let crlf = match break_after(text, block.end) {
        0 => break_before(text, block.start) == 2,
        len => len == 2,
    };
    if crlf { "\r\n" } else { "\n" }
}

// Whole lines the selection touches, minus the last newline. Like VS Code, a selection ending at a line start
// leaves that line out.
fn line_block(text: &str, sel: Range<usize>) -> Range<usize> {
    let start = line_start(text, sel.start);
    let last = if sel.end > sel.start && text[..sel.end].ends_with('\n') { sel.end - 1 } else { sel.end };
    start..line_end(text, last.max(start))
}

fn line_text(text: &str, at: usize) -> String {
    let block = line_block(text, at..at);
    format!("{}{}", &text[block.clone()], line_break(text, &block))
}

fn shift(range: &Range<usize>, by: isize) -> Range<usize> {
    let move_by = |at: usize| at.saturating_add_signed(by);
    move_by(range.start)..move_by(range.end)
}

fn move_lines(text: &str, sel: Range<usize>, up: bool) -> Option<Change> {
    let block = line_block(text, sel.clone());
    let lines = &text[block.clone()];
    if up {
        let gap = block.start.checked_sub(break_before(text, block.start)).filter(|&end| end < block.start)?;
        let above = line_start(text, gap)..gap;
        let new = format!("{lines}{}{}", &text[gap..block.start], &text[above.clone()]);
        Some((above.start..block.end, new, shift(&sel, -((block.start - above.start) as isize))))
    } else {
        let gap = block.end + break_after(text, block.end);
        let below = (gap > block.end).then(|| gap..line_end(text, gap))?;
        let new = format!("{}{}{lines}", &text[below.clone()], &text[block.end..gap]);
        Some((block.start..below.end, new, shift(&sel, (below.end - block.end) as isize)))
    }
}

// Both give two copies. `down` moves the selection to the lower one, otherwise it stays on the upper one.
fn duplicate_lines(text: &str, sel: Range<usize>, down: bool) -> Change {
    let block = line_block(text, sel.clone());
    let lines = &text[block.clone()];
    let eol = line_break(text, &block);
    let select = if down { shift(&sel, (lines.len() + eol.len()) as isize) } else { sel };
    (block, format!("{lines}{eol}{lines}"), select)
}

fn delete_lines(text: &str, sel: Range<usize>) -> Change {
    let block = line_block(text, sel);
    let range = match (break_after(text, block.end), break_before(text, block.start)) {
        (0, 0) => block.clone(),
        (0, before) => block.start - before..block.end,
        (after, _) => block.start..block.end + after,
    };
    let caret = if range.start < block.start { line_start(text, range.start) } else { range.start };
    (range, String::new(), caret..caret)
}

fn toggle_comment(text: &str, sel: Range<usize>, prefix: &str) -> Change {
    let block = line_block(text, sel.clone());
    let marker = prefix.trim_end();
    let lines: Vec<&str> = text[block.clone()].split('\n').collect();
    let filled = || lines.iter().copied().filter(|line| !line.trim().is_empty());
    let indent = |line: &str| line.len() - line.trim_start().len();
    let commented = filled().all(|line| line.trim_start().starts_with(marker));
    let chars = |line: &str| line[..indent(line)].chars().count();
    let shallowest = filled().map(chars).min().unwrap_or(0);
    let column = |line: &str| line.char_indices().nth(shallowest).map_or(line.len(), |(at, _)| at);
    let new = lines
        .iter()
        .copied()
        .map(|line| match line.trim().is_empty() {
            true => line.to_string(),
            false if commented => {
                let rest = &line[indent(line) + marker.len()..];
                format!("{}{}", &line[..indent(line)], rest.strip_prefix(' ').unwrap_or(rest))
            }
            false => format!("{}{prefix}{}", &line[..column(line)], &line[column(line)..]),
        })
        .collect::<Vec<_>>()
        .join("\n");
    let grown = new.len() as isize - block.len() as isize;
    let select = if sel.is_empty() {
        let caret = sel.start.saturating_add_signed(grown).max(block.start);
        caret..caret
    } else {
        block.start..block.end.saturating_add_signed(grown)
    };
    (block, new, select)
}

// A caret looks for its word, a selection for the selected text. Returns what to find and the main selection.
fn query_at(text: &str, main: Range<usize>) -> Option<(Query, Range<usize>)> {
    if !main.is_empty() {
        return Some((Query::selection(&text[main.clone()]), main));
    }
    let word = word_at(text, main.start);
    (!word.is_empty()).then(|| (Query::word(&text[word.clone()]), word))
}

// The session the last occurrence command left for this main selection, while its ranges still hold and are still
// the editor's selections, so a cursor added or removed by hand ends it.
fn current(editor: &Entity<EditorState>, text: &str, main: &Range<usize>, cx: &App) -> Option<Session> {
    let mut selected = other_selections(editor, cx);
    selected.push(main.clone());
    selected.sort_by_key(|range| (range.start, range.end));
    occurrences::session(editor.entity_id(), main, cx).filter(|session| {
        let mut ranges = session.ranges.clone();
        ranges.sort_by_key(|range| (range.start, range.end));
        ranges == selected && session.holds(text)
    })
}

// A new session keeps the editor's other cursors after the main selection, in text order.
fn current_or_new(editor: &Entity<EditorState>, text: &str, main: Range<usize>, cx: &App) -> Option<Session> {
    current(editor, text, &main, cx).or_else(|| {
        let (query, main) = query_at(text, main)?;
        let mut ranges = vec![main.clone()];
        ranges.extend(other_selections(editor, cx).into_iter().filter(|range| !overlaps(range, &main)));
        Some(Session { editor: editor.entity_id(), query, ranges })
    })
}

fn other_selections(editor: &Entity<EditorState>, cx: &App) -> Vec<Range<usize>> {
    editor.read(cx).selections().into_iter().skip(1).map(|(range, _)| range).collect()
}

// Makes `ranges` the editor's selections, the first one the main. Setting the main one can scroll, so `keep_scroll`
// puts the view back afterwards.
fn show(editor: &Entity<EditorState>, ranges: &[Range<usize>], keep_scroll: bool, cx: &mut App) {
    editor.update(cx, |state, cx| {
        let scroll = state.scroll_offset();
        state.set_selections(ranges.iter().map(|range| (range.clone(), false)).collect(), cx);
        if keep_scroll {
            state.set_scroll_offset(scroll, cx);
        }
    });
}

// VS Code's Add Selection to Next Find Match. A caret first selects its word, then each press adds a cursor on
// the next occurrence after the last one added, wrapping round to the top.
fn select_next_occurrence(editor: &Entity<EditorState>, cx: &mut App) {
    let (text, main, _) = read(editor, cx);
    let caret = main.is_empty();
    let Some(mut session) = current_or_new(editor, &text, main, cx) else { return };
    if caret {
        show(editor, &session.ranges, false, cx);
        occurrences::set_session(session, cx);
        return;
    }
    let after = session.ranges.last().map_or(0, |last| last.end);
    // The search wraps round to a selected match once every match is selected.
    let next = find_next(&text, &session.query, after).filter(|next| !session.ranges.iter().any(|r| overlaps(r, next)));
    if let Some(next) = next {
        editor.update(cx, |state, cx| state.add_selection(next.clone(), cx));
        session.ranges.push(next);
    }
    occurrences::set_session(session, cx);
}

// VS Code's Select All Occurrences of Find Match. The main selection and the view stay where they are.
fn select_all_occurrences(editor: &Entity<EditorState>, cx: &mut App) {
    let (text, main, _) = read(editor, cx);
    let Some(mut session) = current_or_new(editor, &text, main, cx) else { return };
    session.ranges = all_occurrences(&text, &session.query, session.ranges[0].clone());
    show(editor, &session.ranges, true, cx);
    occurrences::set_session(session, cx);
}

// VS Code's cap.
const MAX_SELECTIONS: usize = 10_000;

// `main` first, then the other matches in order.
fn all_occurrences(text: &str, query: &Query, main: Range<usize>) -> Vec<Range<usize>> {
    let others = find_all(text, query).into_iter().filter(|found| !overlaps(found, &main));
    std::iter::once(main.clone()).chain(others).take(MAX_SELECTIONS).collect()
}

// VS Code's Move Last Selection to Next Find Match: the last occurrence added is swapped for the one after it.
fn skip_occurrence(editor: &Entity<EditorState>, cx: &mut App) {
    let (text, main, _) = read(editor, cx);
    if main.is_empty() {
        return select_next_occurrence(editor, cx);
    }
    let Some(mut session) = current_or_new(editor, &text, main, cx) else { return };
    let Some(last) = session.ranges.pop() else { return };
    let next = find_next(&text, &session.query, last.end)
        .filter(|next| *next != last && !session.ranges.iter().any(|r| overlaps(r, next)));
    match next {
        Some(next) => {
            session.ranges.push(next);
            show(editor, &session.ranges, false, cx);
        }
        None => session.ranges.push(last),
    }
    occurrences::set_session(session, cx);
}

// Takes back the last occurrence Select Next Occurrence added, as VS Code's Cursor Undo does after it.
fn unselect_last_occurrence(editor: &Entity<EditorState>, cx: &mut App) {
    let (text, main, _) = read(editor, cx);
    let Some(mut session) = current(editor, &text, &main, cx).filter(|session| session.ranges.len() > 1) else {
        return;
    };
    session.ranges.pop();
    show(editor, &session.ranges, false, cx);
    occurrences::set_session(session, cx);
}

// Selects the line with its newline. Repeating extends to the next line.
fn select_line(text: &str, sel: Range<usize>) -> Option<Range<usize>> {
    let block = line_block(text, sel.clone());
    let whole = block.start..block.end + break_after(text, block.end);
    if sel == whole && whole.end < text.len() {
        let end = line_end(text, whole.end);
        return Some(whole.start..end + break_after(text, end));
    }
    Some(whole)
}

// VS Code's Ctrl+Backspace and Ctrl+Delete at every caret, as GPUI Kit's skip blank lines to the word past them. A
// selection, or the find box, is left to GPUI Kit.
fn delete_word(editor: &Entity<EditorState>, left: bool, window: &mut Window, cx: &mut App) {
    let state = editor.read(cx);
    let selections = state.selections();
    let selected = selections.iter().any(|(range, _)| !range.is_empty());
    if selected || !state.is_editable() || !state.focus_handle(cx).is_focused(window) {
        return;
    }
    let text = state.text();
    // What a press deletes at `at`, and whether that's an empty pair, which Backspace takes whole.
    let delete_at = |at: usize| {
        let row = text.offset_to_point(at).row;
        if left {
            let from = text.line_start_offset(row.saturating_sub(1));
            let head = text.slice(from..at).to_string();
            match head.chars().next_back().zip(text.char_at(at)) {
                Some((open, close)) if PAIRS.contains(&[open, close]) => {
                    (at - open.len_utf8()..at + close.len_utf8(), true)
                }
                _ => (from + word_left(&head)..at, false),
            }
        } else {
            let to = text.line_end_offset(row + 1);
            (at..at + word_right(&text.slice(at..to).to_string()), false)
        }
    };
    if let [(caret, _)] = selections.as_slice() {
        let (range, in_pair) = delete_at(caret.start);
        cx.stop_propagation();
        if in_pair {
            window.dispatch_action(Box::new(Backspace), cx);
        } else if !range.is_empty() {
            editor.update(cx, |state, cx| replace_range(state, range, String::new(), window, cx));
        }
        return;
    }
    let ranges: Vec<Range<usize>> = selections.iter().map(|(caret, _)| delete_at(caret.start).0).collect();
    let carets: Vec<(Range<usize>, bool)> = selections.into_iter().map(|(caret, _)| (caret, false)).collect();
    delete_ranges(editor, ranges, carets, window, cx);
    cx.stop_propagation();
}

// Deletes one range per caret in one undo step, by selecting them all for GPUI Kit's Backspace.
fn delete_ranges(
    editor: &Entity<EditorState>,
    ranges: Vec<Range<usize>>,
    carets: Vec<(Range<usize>, bool)>,
    window: &mut Window,
    cx: &mut App,
) {
    let mut merged: Vec<Range<usize>> = Vec::new();
    let mut sorted: Vec<&Range<usize>> = ranges.iter().filter(|range| !range.is_empty()).collect();
    sorted.sort_by_key(|range| range.start);
    for range in sorted {
        match merged.last_mut() {
            Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
            _ => merged.push(range.clone()),
        }
    }
    if merged.is_empty() {
        return;
    }
    let main = &ranges[0];
    let lead = merged.iter().position(|range| range.start <= main.start && main.end <= range.end).unwrap_or(0);
    let lead = merged.remove(lead);
    let selected = std::iter::once(lead).chain(merged.iter().cloned()).map(|range| (range, false));
    editor.update(cx, |state, cx| state.set_selections(selected.collect(), cx));
    let (selected, focus) = editor.read_with(cx, |state, cx| (state.selections(), state.focus_handle(cx)));
    focus.dispatch_action(&Backspace, window, cx);
    let after = |at: usize| {
        let gone: usize = selected.iter().map(|(range, _)| range.end.min(at).saturating_sub(range.start)).sum();
        at - gone
    };
    let left = ranges.iter().map(|range| {
        let at = after(range.start);
        (at..at, false)
    });
    editor.update(cx, |state, cx| state.set_selections(left.collect(), cx));
    cx.set_global(LastWordDelete { editor: editor.entity_id(), selected, carets });
}

// The last multi-caret word delete, which GPUI Kit's Undo brings back as selections rather than carets.
struct LastWordDelete {
    editor: EntityId,
    selected: Vec<(Range<usize>, bool)>,
    carets: Vec<(Range<usize>, bool)>,
}

impl Global for LastWordDelete {}

// Runs before GPUI Kit's Undo, so checks once it's done.
fn restore_carets(editor: &Entity<EditorState>, cx: &mut App) {
    let Some(last) = cx.try_global::<LastWordDelete>().filter(|last| last.editor == editor.entity_id()) else {
        return;
    };
    let mut selected: Vec<Range<usize>> = last.selected.iter().map(|(range, _)| range.clone()).collect();
    selected.sort_by_key(|range| range.start);
    let (carets, editor) = (last.carets.clone(), editor.clone());
    cx.defer(move |cx| {
        editor.update(cx, |state, cx| {
            let mut now: Vec<Range<usize>> = state.selections().into_iter().map(|(range, _)| range).collect();
            now.sort_by_key(|range| range.start);
            if now == selected {
                state.set_selections(carets, cx);
            }
        });
    });
}

// GPUI Kit's default pairs, which SQL uses. Its Backspace deletes an empty one whole, as VS Code's word delete does.
const PAIRS: [[char; 2]; 5] = [['(', ')'], ['[', ']'], ['{', '}'], ['"', '"'], ['\'', '\'']];

#[derive(Clone, Copy, PartialEq)]
enum CharClass {
    Blank,
    Separator,
    Word,
}

// Anything else but a space or tab is part of a word.
fn char_class(c: char) -> CharClass {
    match c {
        ' ' | '\t' => CharClass::Blank,
        _ if WORD_SEPARATORS.contains(c) => CharClass::Separator,
        _ => CharClass::Word,
    }
}

const BLANKS: [char; 2] = [' ', '\t'];

fn word_left(head: &str) -> usize {
    let line = &head[head.rfind('\n').map_or(0, |ix| ix + 1)..];
    if line.is_empty() {
        return head.strip_suffix('\n').map_or(0, |head| head.strip_suffix('\r').unwrap_or(head).len());
    }
    let start = head.len() - line.len();
    let word = line.trim_end_matches(BLANKS);
    if line.len() - word.len() > 1 {
        return start + word.len();
    }
    let class = word.chars().next_back().map(char_class);
    start + word.trim_end_matches(|c| Some(char_class(c)) == class).len()
}

fn word_right(rest: &str) -> usize {
    let newline = rest.find('\n');
    let line = &rest[..newline.unwrap_or(rest.len())];
    let line = if newline.is_some() { line.strip_suffix('\r').unwrap_or(line) } else { line };
    if line.is_empty() {
        return newline.map_or(0, |newline| {
            let next = &rest[newline + 1..];
            newline + 1 + next.len() - next.trim_start_matches(BLANKS).len()
        });
    }
    let blanks = line.len() - line.trim_start_matches(BLANKS).len();
    if blanks > 0 {
        return blanks;
    }
    let class = line.chars().next().map(char_class);
    line.len() - line.trim_start_matches(|c| Some(char_class(c)) == class).len()
}

#[cfg(test)]
mod tests {
    use super::{
        Change, MAX_SELECTIONS, all_occurrences, delete_lines, duplicate_lines, line_block, line_text, move_lines,
        parse_line, query_at, select_line, toggle_comment, word_left, word_right,
    };
    use crate::occurrences::Query;

    // Go to Line takes a line, or a line and a column, both counted from 1.
    #[test]
    fn go_to_line_reads_a_line_and_maybe_a_column() {
        assert_eq!(parse_line("12"), Some((12, 1)));
        assert_eq!(parse_line(" 12:5 "), Some((12, 5)));
        assert_eq!(parse_line("3:"), Some((3, 1)));
        assert_eq!(parse_line("0"), None);
        assert_eq!(parse_line("2:0"), None);
        assert_eq!(parse_line("x"), None);
        assert_eq!(parse_line(""), None);
    }

    fn apply(text: &str, (range, new, _): Change) -> String {
        format!("{}{new}{}", &text[..range.start], &text[range.end..])
    }

    #[test]
    fn a_selection_ending_at_a_line_start_leaves_that_line_out() {
        let text = "one\ntwo\nthree";
        assert_eq!(&text[line_block(text, 5..5)], "two");
        assert_eq!(&text[line_block(text, 1..8)], "one\ntwo");
        assert_eq!(&text[line_block(text, 1..9)], "one\ntwo\nthree");
    }

    #[test]
    fn lines_move_past_their_neighbours_and_keep_the_selection() {
        let text = "one\ntwo\nthree";
        let up = move_lines(text, 5..6, true).unwrap();
        assert_eq!(up.2, 1..2);
        assert_eq!(apply(text, up), "two\none\nthree");
        let down = move_lines(text, 5..6, false).unwrap();
        assert_eq!(down.2, 11..12);
        assert_eq!(apply(text, down), "one\nthree\ntwo");
        assert!(move_lines(text, 0..0, true).is_none());
        assert!(move_lines(text, 9..9, false).is_none());
    }

    #[test]
    fn duplicates_and_deletes_take_whole_lines() {
        let text = "one\ntwo\nthree";
        let copy = duplicate_lines(text, 4..4, true);
        assert_eq!(copy.2, 8..8);
        assert_eq!(apply(text, copy), "one\ntwo\ntwo\nthree");
        assert_eq!(apply(text, delete_lines(text, 5..5)), "one\nthree");
        assert_eq!(apply(text, delete_lines(text, 10..10)), "one\ntwo");
        assert_eq!(delete_lines(text, 10..10).2, 4..4);
        assert_eq!(line_text(text, 10), "three\n");
    }

    #[test]
    fn line_commands_keep_crlf_endings() {
        let text = "one\r\ntwo\r\nthree";
        assert_eq!(apply(text, move_lines(text, 12..12, true).unwrap()), "one\r\nthree\r\ntwo");
        assert_eq!(move_lines(text, 12..12, true).unwrap().2, 7..7);
        assert_eq!(apply(text, move_lines(text, 6..6, false).unwrap()), "one\r\nthree\r\ntwo");
        assert_eq!(move_lines(text, 6..6, false).unwrap().2, 13..13);
        assert!(move_lines(text, 0..0, true).is_none());
        assert!(move_lines(text, 12..12, false).is_none());
        let copy = duplicate_lines(text, 12..12, true);
        assert_eq!(copy.2, 19..19);
        assert_eq!(apply(text, copy), "one\r\ntwo\r\nthree\r\nthree");
        assert_eq!(apply(text, duplicate_lines(text, 6..6, false)), "one\r\ntwo\r\ntwo\r\nthree");
        assert_eq!(apply(text, delete_lines(text, 12..12)), "one\r\ntwo");
        assert_eq!(delete_lines(text, 12..12).2, 5..5);
        assert_eq!(apply(text, delete_lines(text, 6..6)), "one\r\nthree");
        assert_eq!(line_text(text, 12), "three\r\n");
        assert_eq!(line_text(text, 0), "one\r\n");
        assert_eq!(select_line(text, 6..6), Some(5..10));
        assert_eq!(select_line(text, 5..10), Some(5..15));
        assert_eq!(apply(text, toggle_comment(text, 0..text.len(), "-- ")), "-- one\r\n-- two\r\n-- three");
    }

    #[test]
    fn select_all_occurrences_stops_at_vs_codes_cap() {
        let text = "a ".repeat(MAX_SELECTIONS + 50);
        let found = all_occurrences(&text, &Query::word("a"), 4..5);
        assert_eq!(found.len(), MAX_SELECTIONS);
        assert_eq!(found[..3], [4..5, 0..1, 2..3]);
        assert_eq!(all_occurrences("a b a", &Query::word("a"), 4..5), [4..5, 0..1]);
    }

    #[test]
    fn comments_toggle_at_the_shallowest_indent() {
        let text = "SELECT 1\n  FROM t\n\nWHERE x";
        let on = apply(text, toggle_comment(text, 0..text.len(), "-- "));
        assert_eq!(on, "-- SELECT 1\n--   FROM t\n\n-- WHERE x");
        assert_eq!(apply(&on, toggle_comment(&on, 0..on.len(), "-- ")), text);
        let indented = "  a\n    b";
        assert_eq!(apply(indented, toggle_comment(indented, 0..9, "-- ")), "  -- a\n  --   b");
        assert_eq!(toggle_comment("abc", 1..1, "-- ").2, 4..4);
    }

    #[test]
    fn comments_toggle_beside_multi_byte_indents() {
        for text in [" a\n\u{a0}\u{a0}b", " a\n\u{3000}b", "\u{3000}a\n  b"] {
            let on = apply(text, toggle_comment(text, 0..text.len(), "-- "));
            assert_eq!(on.lines().filter(|line| line.trim_start().starts_with("--")).count(), 2, "{on:?}");
            assert_eq!(apply(&on, toggle_comment(&on, 0..on.len(), "-- ")), text);
        }
        let text = " a\n\u{a0}\u{a0}b";
        assert_eq!(apply(text, toggle_comment(text, 0..text.len(), "-- ")), " -- a\n\u{a0}-- \u{a0}b");
    }

    #[test]
    fn a_caret_looks_for_its_word_and_a_selection_for_its_text() {
        let text = "SELECT id FROM t WHERE id > 1 AND ids";
        assert_eq!(query_at(text, 8..8), Some((Query::word("id"), 7..9)));
        assert_eq!(query_at(text, 6..6), Some((Query::word("SELECT"), 0..6)));
        assert_eq!(query_at(text, 34..36), Some((Query::selection("id"), 34..36)));
        assert_eq!(query_at("a  b", 2..2), None);
    }

    // Each `|` is where a press leaves the caret: Ctrl+Backspace from the end, or Ctrl+Delete from `at`.
    fn backspaces(text: &str) -> String {
        let mut stops = vec![];
        let mut head = text;
        while !head.is_empty() {
            let start = word_left(head);
            assert!(start < head.len(), "nothing deleted before {}", head.len());
            head = &head[..start];
            stops.push(start);
        }
        piped(text, stops)
    }

    fn deletes(text: &str, at: usize) -> String {
        let mut stops = vec![];
        let mut rest = &text[at..];
        while !rest.is_empty() {
            let end = word_right(rest);
            assert!(end > 0, "nothing deleted at {}", text.len() - rest.len());
            rest = &rest[end..];
            stops.push(text.len() - rest.len());
        }
        piped(text, stops)
    }

    fn piped(text: &str, mut stops: Vec<usize>) -> String {
        stops.sort_unstable();
        let mut out = text.to_string();
        for stop in stops.into_iter().rev() {
            out.insert(stop, '|');
        }
        out
    }

    fn back(head: &str, rest: &str) -> String {
        format!("{}{rest}", &head[..word_left(head)])
    }

    fn forward(head: &str, rest: &str) -> String {
        format!("{head}{}", &rest[word_right(rest)..])
    }

    // VS Code's own cases, from its wordOperations tests.
    #[test]
    fn word_deletes_stop_where_vs_codes_do() {
        assert_eq!(backspaces("   /* Just some text a+= 3 +5 */  "), "|   |/* |Just |some |text |a|+= |3 |+|5 |*/|  ");
        assert_eq!(
            deletes("   /* Just some text a+= 3 +5-3 */  ", 0),
            "   |/*| |Just| |some| |text| |a|+=| |3| |+|5|-|3| |*/|  |"
        );
        assert_eq!(forward("public void Add( int x,", "\n                 int y )"), "public void Add( int x,int y )");
        assert_eq!(forward("A line with text.", "\n   And another one"), "A line with text.And another one");
        assert_eq!(back("A line with text.\n", "   And another one"), "A line with text.   And another one");
        assert_eq!(back("{\n", "}"), "{}");
    }

    #[test]
    fn ctrl_backspace_takes_blank_lines_one_line_break_at_a_time() {
        assert_eq!(backspaces("SELECT 1;\n  \n\t\n"), "|SELECT |1|;|\n|  |\n|\t|\n");
        assert_eq!(backspaces("a\r\n  \r\n"), "|a|\r\n|  |\r\n");
        assert_eq!(back("", "x"), "x");
    }

    #[test]
    fn ctrl_delete_at_a_line_end_takes_the_next_lines_indent() {
        assert_eq!(deletes("SELECT 1\n\n    FROM t", 8), "SELECT 1\n|\n    |FROM| |t|");
        assert_eq!(forward("a", "\r\n  b"), "ab");
        assert_eq!(forward("a", ""), "a");
    }

    #[test]
    fn dots_and_quotes_split_words_but_underscores_and_letters_dont() {
        assert_eq!(backspaces("users.user_id"), "|users|.|user_id");
        assert_eq!(backspaces("ça va😀"), "|ça |va😀");
        assert_eq!(deletes("'ça' va😀", 0), "'|ça|'| |va😀|");
    }

    #[test]
    fn select_line_grows_a_line_at_a_time() {
        let text = "one\ntwo\nthree";
        assert_eq!(select_line(text, 1..1), Some(0..4));
        assert_eq!(select_line(text, 0..4), Some(0..8));
        assert_eq!(select_line(text, 9..9), Some(8..13));
    }
}
