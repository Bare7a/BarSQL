use crate::lex::prim::skip_trivia;
use crate::lex::{HashComment, LexRules};

// Characters that uppercase to more than one char, like German sharp s, are left as is.
pub fn to_upper(s: &str) -> String {
    if s.is_ascii() {
        return s.to_ascii_uppercase();
    }
    s.chars()
        .map(|c| {
            let mut upper = c.to_uppercase();
            match (upper.next(), upper.next()) {
                (Some(u), None) => u,
                _ => c,
            }
        })
        .collect()
}

// Parentheses are skipped so `(SELECT 1) UNION (SELECT 2)` resolves to SELECT.
pub fn first_keyword(stmt: &str) -> String {
    let stmt = stmt.trim().trim_start_matches(|c: char| c == '(' || c.is_whitespace());
    let word = stmt.split(|c: char| !(c.is_alphanumeric() || c == '_')).next().unwrap_or_default();
    // A comment or symbol right after the word, as in DROP/**/TABLE, ends it.
    match word.is_empty() {
        true => stmt.split_whitespace().next().map(to_upper).unwrap_or_default(),
        false => to_upper(word),
    }
}

// Also strips leading whitespace, so the first keyword is visible for prefix dispatch.
pub fn strip_leading_comments(sql: &str) -> &str {
    &sql[skip_trivia(sql, 0, &LEADING)..]
}

// No statement starts with `#`, so it is always MySQL's line comment there.
const LEADING: LexRules = LexRules { hash_comments: HashComment::Always, exec_comments: false, ..LexRules::COMMON };

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upper_keeps_multi_char_uppercases() {
        assert_eq!(to_upper("select ß ünï"), "SELECT ß ÜNÏ");
    }

    #[test]
    fn first_keyword_skips_parens() {
        assert_eq!(first_keyword("  (( select 1"), "SELECT");
        assert_eq!(first_keyword("(SELECT 1) UNION (SELECT 2)"), "SELECT");
        assert_eq!(first_keyword("((("), "");
    }

    #[test]
    fn first_keyword_ends_at_a_comment_or_symbol() {
        assert_eq!(first_keyword("DROP/**/TABLE t"), "DROP");
        assert_eq!(first_keyword("drop-- x\nTABLE t"), "DROP");
        assert_eq!(first_keyword("SELECT*FROM t"), "SELECT");
        assert_eq!(first_keyword("@x"), "@X");
    }

    #[test]
    fn mysql_hash_comments_are_skipped() {
        assert_eq!(strip_leading_comments("# note\nDROP TABLE t"), "DROP TABLE t");
        assert_eq!(strip_leading_comments("#a\n -- b\n#c\nSELECT 1"), "SELECT 1");
        assert_eq!(first_keyword(strip_leading_comments("# note\nDROP/**/TABLE t")), "DROP");
    }

    #[test]
    fn unicode_spaces_before_a_comment_are_skipped() {
        assert_eq!(first_keyword(strip_leading_comments("\u{a0}-- c\nATTACH 'x' AS y")), "ATTACH");
        assert_eq!(strip_leading_comments("\u{feff}/* b */\u{2003}SELECT 1"), "SELECT 1");
    }

    #[test]
    fn strips_leading_comments() {
        let cases = [
            ("SELECT 1", "SELECT 1"),
            ("  SELECT 1", "SELECT 1"),
            ("-- comment\nSELECT 1", "SELECT 1"),
            ("-- line1\n-- line2\nSELECT 1", "SELECT 1"),
            ("/* block */SELECT 1", "SELECT 1"),
            ("/* block */ SELECT 1", "SELECT 1"),
            ("-- line\n/* block */\nSELECT 1", "SELECT 1"),
            (" \t\n -- c\n /* b */ \n SELECT 1", "SELECT 1"),
            ("INSERT INTO t VALUES (1)", "INSERT INTO t VALUES (1)"),
            ("", ""),
            ("-- only comment", ""),
            ("/* unterminated", ""),
        ];
        for (sql, want) in cases {
            assert_eq!(strip_leading_comments(sql), want, "{sql:?}");
        }
    }
}
