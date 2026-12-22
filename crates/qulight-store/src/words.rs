//! Words of stored content, as the word search and the word index see them.
//!
//! A word is a run of ASCII letters and digits and bytes of non-ASCII characters; ASCII
//! letters match in any case. Content items are stored as JSON, so an escape (`\n`, `\"`,
//! `\\`, `\u000a`) ends a word like a space does: `line\nnext` holds `line` and `next`.
//!
//! A word search matches an item that holds the words of the search text in the same
//! order, next to each other (anything that is not a word may sit between them): `failed
//! with` matches `Failed with`, `failed, with` and `failed\nwith`, not `failed without`
//! or `with failed`. Unlike a contains search, `error` does not match `errors` or
//! `TypeError`.

/// Whether `b` is part of a word.
#[must_use]
pub fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b >= 0x80
}

/// Calls `f` with each word of `text` (JSON-escaped content), in order.
pub fn for_each_word(text: &[u8], mut f: impl FnMut(&[u8])) {
    let n = text.len();
    let mut i = 0;
    while i < n {
        let b = text[i];
        if b == b'\\' {
            i += 1;
            if text.get(i) == Some(&b'u') {
                i += 1;
                let end = (i + 4).min(n);
                while i < end && text[i].is_ascii_hexdigit() {
                    i += 1;
                }
            } else {
                i += 1;
            }
        } else if is_word_byte(b) {
            let start = i;
            while i < n && is_word_byte(text[i]) {
                i += 1;
            }
            f(&text[start..i]);
        } else {
            i += 1;
        }
    }
}

/// The words of a search text as stored content spells it (JSON-escaped), ASCII letters
/// lowercased. Empty when it has none (then a word search cannot be done).
#[must_use]
pub fn query_words(text: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    for_each_word(text, |w| out.push(w.to_ascii_lowercase()));
    out
}

/// Whether `item` (JSON-escaped content) holds `words` (from [`query_words`]) in this
/// order, next to each other. False for no words.
#[must_use]
pub fn has_words(item: &[u8], words: &[Vec<u8>]) -> bool {
    if words.is_empty() {
        return false;
    }
    // The count of words matched so far, ending at the last word read.
    let mut matched = 0usize;
    let mut done = false;
    for_each_word(item, |w| {
        if done {
            return;
        }
        if w.eq_ignore_ascii_case(&words[matched]) {
            matched += 1;
        } else {
            // A shorter run may still end here ("a a b" holds "a b").
            matched = restart(words, matched, w);
        }
        if matched == words.len() {
            done = true;
        }
    });
    done
}

/// After `matched` words of `words` matched and the next word `w` did not, how many words
/// match ending at `w`: the longest proper suffix of the matched run, plus `w`, that is a
/// prefix of `words`.
fn restart(words: &[Vec<u8>], matched: usize, w: &[u8]) -> usize {
    // Runs are short (the words of a search text): try each shorter start.
    for start in 1..=matched {
        let len = matched - start;
        if (0..len).all(|i| words[i] == words[start + i]) && w.eq_ignore_ascii_case(&words[len]) {
            return len + 1;
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(text: &str) -> Vec<String> {
        let mut out = Vec::new();
        for_each_word(text.as_bytes(), |w| {
            out.push(String::from_utf8(w.to_vec()).unwrap_or_default());
        });
        out
    }

    fn q(s: &str) -> Vec<Vec<u8>> {
        query_words(s.as_bytes())
    }

    #[test]
    fn words_end_at_escapes_and_punctuation() {
        assert_eq!(
            all(r#"{"text":"Line one\nline_two \"x\" caf\u00e9 C:\\Users ü-ß"}"#),
            [
                "text", "Line", "one", "line", "two", "x", "caf", "C", "Users", "ü", "ß"
            ]
        );
        assert_eq!(all(r"\u00zz \"), ["zz"]);
        assert_eq!(all(""), Vec::<String>::new());
    }

    #[test]
    fn a_word_search_matches_whole_words_in_order() {
        let item = br#"{"text":"The build FAILED with an error: TypeError\nerrors: 2"}"#;
        assert!(has_words(item, &q("error")));
        assert!(has_words(item, &q("ERROR")));
        assert!(has_words(item, &q("failed with")));
        assert!(has_words(item, &q("failed, with")));
        assert!(has_words(item, &q("typeerror errors")));
        assert!(!has_words(item, &q("err")));
        assert!(!has_words(item, &q("with failed")));
        assert!(!has_words(item, &q("build with")));
        assert!(!has_words(item, &q("zqxjvkw")));
        assert!(!has_words(item, &q("")));
        // Repeated words restart a run at the right place.
        assert!(has_words(b"a a b", &q("a b")));
        assert!(has_words(b"a b a b c", &q("a b c")));
        assert!(has_words(b"x x x y", &q("x x y")));
        assert!(!has_words(b"x y x y", &q("x x y")));
    }
}
