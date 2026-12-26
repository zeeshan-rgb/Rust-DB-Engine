//! Words of a text, for full-text search (docs/phase13/ADVANCED_DESIGN.md §4).
//!
//! A word is a run of letters and digits (as Unicode defines them), in lower case. There
//! is no stemming ("run" does not find "running"; `run*` does), no list of words to
//! ignore, and no word splitting for languages written without spaces.

use std::collections::BTreeSet;

/// Longer words are cut to this many bytes, in texts and in queries alike.
pub const MAX_WORD: usize = 128;

fn cut(mut word: String) -> String {
    if word.len() > MAX_WORD {
        let end = (0..=MAX_WORD).rev().find(|&i| word.is_char_boundary(i));
        word.truncate(end.unwrap_or(0));
    }
    word
}

fn is_part(c: char) -> bool {
    c.is_alphanumeric()
}

/// Every word of `text`, in order, repeated as often as it appears.
pub fn words(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split(|c| !is_part(c))
        .filter(|w| !w.is_empty())
        .map(|w| cut(w.to_lowercase()))
}

/// The different words of `text`, in order of their bytes.
pub fn distinct_words(text: &str) -> BTreeSet<String> {
    words(text).collect()
}

/// A word to look for.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Term {
    pub word: String,
    /// Written `word*`: also finds words that only start with it.
    pub prefix: bool,
}

impl Term {
    pub fn finds(&self, word: &str) -> bool {
        match self.prefix {
            true => word.starts_with(&self.word),
            false => word == self.word,
        }
    }
}

/// The different words of a query. A `*` right after a word makes it a prefix.
pub fn terms(query: &str) -> Vec<Term> {
    let mut found = BTreeSet::new();
    let mut rest = query;
    while let Some(start) = rest.find(is_part) {
        rest = &rest[start..];
        let end = rest.find(|c| !is_part(c)).unwrap_or(rest.len());
        found.insert(Term {
            word: cut(rest[..end].to_lowercase()),
            prefix: rest[end..].starts_with('*'),
        });
        rest = &rest[end..];
    }
    found.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_word_is_a_run_of_letters_and_digits_in_lower_case() {
        let all: Vec<String> = words("Hello, WORLD! hello x2-y _z_ \u{c9}t\u{e9}").collect();
        assert_eq!(
            all,
            ["hello", "world", "hello", "x2", "y", "z", "\u{e9}t\u{e9}"]
        );
        assert_eq!(
            distinct_words("b a b").into_iter().collect::<Vec<_>>(),
            ["a", "b"]
        );
        assert_eq!(words(" .,- ").count(), 0);
    }

    #[test]
    fn long_words_are_cut_the_same_way_everywhere() {
        let long = "\u{e9}".repeat(100); // 200 bytes
        let cut = words(&long).next().unwrap();
        assert_eq!(cut.len(), MAX_WORD);
        assert!(terms(&long)[0].finds(&cut));
        let odd = format!("a{long}");
        assert_eq!(words(&odd).next().unwrap().len(), MAX_WORD - 1);
    }

    #[test]
    fn a_query_is_words_and_prefixes() {
        let t = terms("Data* base, data* *x");
        let shown: Vec<(&str, bool)> = t.iter().map(|t| (t.word.as_str(), t.prefix)).collect();
        assert_eq!(shown, [("base", false), ("data", true), ("x", false)]);
        assert!(t[1].finds("database") && t[1].finds("data") && !t[1].finds("dat"));
        assert!(!t[0].finds("bases"));
        assert!(terms("?! *").is_empty());
    }
}
