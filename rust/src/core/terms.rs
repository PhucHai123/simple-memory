use std::collections::HashSet;

use crate::core::fold::fold;
use crate::py;

/// `re.search(r"(?<!\w)" + re.escape(key) + r"(?!\w)", text) is not None`.
pub fn search_word_literal(key: &str, text: &str) -> bool {
    let key: Vec<char> = key.chars().collect();
    let text: Vec<char> = text.chars().collect();
    if key.len() > text.len() {
        return false;
    }
    (0..=text.len() - key.len()).any(|i| {
        (i == 0 || !py::str::is_word(text[i - 1]))
            && key.iter().zip(&text[i..]).all(|(k, x)| k == x)
            && text
                .get(i + key.len())
                .is_none_or(|&n| !py::str::is_word(n))
    })
}

/// `re.search(rf"(?<!\w){re.escape(code)}(?!\w)", text)`.
pub(crate) fn stands_as_word(text: &str, code: &str) -> bool {
    let mut at = 0;
    loop {
        if text[at..].starts_with(code) {
            let before = text[..at].chars().next_back();
            let after = text[at + code.len()..].chars().next();
            if !before.is_some_and(py::str::is_word) && !after.is_some_and(py::str::is_word) {
                return true;
            }
        }
        match text[at..].chars().next() {
            Some(c) => at += c.len_utf8(),
            None => return false,
        }
    }
}

/// `quote_fts_term(word)`: an ASCII word of 4+ letters becomes a prefix term.
pub fn quote_fts_term(word: &str) -> String {
    let escaped = word.replace('"', "\"\"");
    if py::str::len(word) >= 4 && word.is_ascii() && py::str::all_chars(word, py::str::isalpha) {
        format!("\"{escaped}\"*")
    } else {
        format!("\"{escaped}\"")
    }
}

/// `re.findall(r"\w+", fold(text))` as owned words.
pub fn folded_words<C: FromIterator<String>>(text: &str) -> C {
    word_runs(&fold(Some(text)))
        .into_iter()
        .map(String::from)
        .collect()
}

/// `re.findall(r"\w+", text)`.
pub fn word_runs(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = None;
    for (i, c) in text.char_indices() {
        match (py::str::is_word(c), start) {
            (true, None) => start = Some(i),
            (false, Some(s)) => {
                out.push(&text[s..i]);
                start = None;
            }
            _ => {}
        }
    }
    if let Some(s) = start {
        out.push(&text[s..]);
    }
    out
}

/// Python's `str.upper()`: full mappings, no context, as Rust's `to_uppercase` (both Unicode 17).
fn upper(s: &str) -> String {
    s.chars().flat_map(char::to_uppercase).collect()
}

/// The quoted FTS terms of `text`, first occurrence kept: folded, or with `fold_terms` false
/// only the lowercased words that differ from their fold.
fn fts_terms(text: &str, fold_terms: bool) -> Vec<String> {
    let processed = if fold_terms {
        fold(Some(text))
    } else {
        py::str::lower(text)
    };
    let mut words = word_runs(&processed);
    if !fold_terms {
        words.retain(|w| *w != fold(Some(w)));
    }
    let mut quoted: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for w in words {
        let term = quote_fts_term(w);
        if seen.insert(term.clone()) {
            quoted.push(term);
        }
    }
    quoted
}

/// `build_fts_query(query, fold_terms=..., operator=...)`: the query's FTS terms joined by
/// `AND` when the stripped operator uppers to `AND`, else by `OR`.
pub fn build_fts_query(query: Option<&str>, fold_terms: bool, operator: &str) -> String {
    let Some(query) = query.filter(|q| !q.is_empty()) else {
        return String::new();
    };
    let joiner = if upper(py::str::strip(operator)) == "AND" {
        " AND "
    } else {
        " OR "
    };
    fts_terms(query, fold_terms).join(joiner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefix_terms_and_quoting() {
        assert_eq!(quote_fts_term("deploy"), "\"deploy\"*");
        assert_eq!(quote_fts_term("may"), "\"may\"");
        assert_eq!(quote_fts_term("R5"), "\"R5\"");
        assert_eq!(quote_fts_term("qu\"ote"), "\"qu\"\"ote\"");
        assert_eq!(quote_fts_term("wörd"), "\"wörd\"");
        assert_eq!(
            build_fts_query(Some("R5 queue lag café"), true, "OR"),
            "\"r5\" OR \"queue\"* OR \"lag\" OR \"cafe\"*"
        );
        assert_eq!(
            build_fts_query(Some("café deploy"), false, "OR"),
            "\"café\""
        );
        assert_eq!(build_fts_query(Some("plain deploy"), false, "OR"), "");
        assert_eq!(
            build_fts_query(Some("R5 lag queue"), true, "AND"),
            "\"r5\" AND \"lag\" AND \"queue\"*"
        );
        assert_eq!(build_fts_query(Some("café k8s"), false, "AND"), "\"café\"");
        assert_eq!(
            build_fts_query(
                Some("AND OR NOT NEAR \"unclosed (paren) * : ^ -"),
                true,
                "OR"
            ),
            "\"and\" OR \"or\" OR \"not\" OR \"near\"* OR \"unclosed\"* OR \"paren\"*"
        );
        assert_eq!(build_fts_query(Some(""), true, "OR"), "");
        assert_eq!(build_fts_query(None, true, "OR"), "");
        // " and " strips and uppers to AND; fullwidth letters upper to fullwidth, so OR
        assert_eq!(
            build_fts_query(Some("a b"), true, " and "),
            "\"a\" AND \"b\""
        );
        assert_eq!(
            build_fts_query(Some("a b"), true, "ａｎｄ"),
            "\"a\" OR \"b\""
        );
    }

    #[test]
    fn search_word_literal_needs_word_boundaries_and_exact_case() {
        // boundaries use Python's \w: a mark (U+0301) and Pc (U+203F) are not word chars, ² is
        assert!(!search_word_literal("ab", "xab") && !search_word_literal("ab", "ab_"));
        assert!(!search_word_literal("ab", "\u{b2}ab"));
        assert!(search_word_literal("ab", "ab\u{301}") && search_word_literal("ab", "ab\u{203f}x"));
        assert!(search_word_literal("c++", "use c++ now") && !search_word_literal("ab", "AB"));
        assert!(!search_word_literal("abc", "ab"));
    }
}
