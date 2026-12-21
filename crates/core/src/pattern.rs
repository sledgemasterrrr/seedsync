//! Auto-queue patterns.
//!
//! A pattern matches a file name if, ignoring case, the pattern appears
//! anywhere in the name, or the name matches it as a shell-style wildcard
//! (`*`, `?`, `[abc]`, `[!abc]`). This is exactly how SeedSync v0.8.6 matched,
//! using Python's `fnmatch`.

use serde::{Deserialize, Serialize};
use std::fmt;

/// Why a pattern was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PatternError {
    /// Blank patterns would match everything, so they are not allowed.
    #[error("pattern must not be blank")]
    Blank,
}

/// One auto-queue pattern, as the user typed it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct AutoQueuePattern(String);

impl AutoQueuePattern {
    /// A pattern. Fails if it is empty or only whitespace.
    pub fn new(pattern: impl Into<String>) -> Result<Self, PatternError> {
        let pattern = pattern.into();
        if pattern.trim().is_empty() {
            return Err(PatternError::Blank);
        }
        Ok(Self(pattern))
    }

    /// The pattern text.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// True if the file name matches this pattern.
    pub fn matches(&self, file_name: &str) -> bool {
        let pattern = self.0.to_lowercase();
        let name = file_name.to_lowercase();
        name.contains(&pattern) || wildcard_match(&pattern, &name)
    }
}

impl TryFrom<String> for AutoQueuePattern {
    type Error = PatternError;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<AutoQueuePattern> for String {
    fn from(value: AutoQueuePattern) -> Self {
        value.0
    }
}

impl fmt::Display for AutoQueuePattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug)]
enum Token {
    Char(char),
    AnyChar,
    AnySeq,
    Class {
        negate: bool,
        ranges: Vec<(char, char)>,
    },
}

/// Compiles a pattern the way Python's `fnmatch.translate` does.
fn compile(pattern: &str) -> Vec<Token> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;
    while let Some(&c) = chars.get(i) {
        i += 1;
        match c {
            '*' => {
                // Collapse runs of `*`.
                if !matches!(tokens.last(), Some(Token::AnySeq)) {
                    tokens.push(Token::AnySeq);
                }
            }
            '?' => tokens.push(Token::AnyChar),
            '[' => {
                // Find the closing `]`. A `!` and then a `]` right after the
                // opening bracket are part of the set, as in Python.
                let mut j = i;
                if chars.get(j) == Some(&'!') {
                    j += 1;
                }
                if chars.get(j) == Some(&']') {
                    j += 1;
                }
                while chars.get(j).is_some_and(|&c| c != ']') {
                    j += 1;
                }
                if j >= chars.len() {
                    // No closing bracket: a literal `[`.
                    tokens.push(Token::Char('['));
                    continue;
                }
                let mut body = &chars[i..j];
                i = j + 1;
                let negate = body.first() == Some(&'!');
                if negate {
                    body = &body[1..];
                }
                let mut ranges = Vec::new();
                let mut k = 0;
                while let Some(&lo) = body.get(k) {
                    if body.get(k + 1) == Some(&'-')
                        && let Some(&hi) = body.get(k + 2)
                    {
                        if lo <= hi {
                            ranges.push((lo, hi));
                        }
                        k += 3;
                        continue;
                    }
                    ranges.push((lo, lo));
                    k += 1;
                }
                tokens.push(Token::Class { negate, ranges });
            }
            other => tokens.push(Token::Char(other)),
        }
    }
    tokens
}

fn token_matches(token: &Token, c: char) -> bool {
    match token {
        Token::Char(t) => *t == c,
        Token::AnyChar => true,
        Token::AnySeq => true,
        Token::Class { negate, ranges } => {
            let hit = ranges.iter().any(|&(lo, hi)| lo <= c && c <= hi);
            hit != *negate
        }
    }
}

/// Matches the whole name against a wildcard pattern. `*` also matches `/`,
/// as in Python's `fnmatch`. Runs in linear-ish time with no recursion.
fn wildcard_match(pattern: &str, name: &str) -> bool {
    let tokens = compile(pattern);
    let name: Vec<char> = name.chars().collect();
    let (mut t, mut n) = (0usize, 0usize);
    // Position of the last `*` seen, and the name position it was tried at.
    let mut star: Option<(usize, usize)> = None;
    while n < name.len() {
        match tokens.get(t) {
            Some(Token::AnySeq) => {
                star = Some((t, n));
                t += 1;
            }
            Some(tok) if token_matches(tok, name[n]) => {
                t += 1;
                n += 1;
            }
            _ => match star {
                Some((st, sn)) => {
                    t = st + 1;
                    n = sn + 1;
                    star = Some((st, sn + 1));
                }
                None => return false,
            },
        }
    }
    tokens[t..].iter().all(|tok| matches!(tok, Token::AnySeq))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(p: &str, name: &str) -> bool {
        AutoQueuePattern::new(p).unwrap().matches(name)
    }

    #[test]
    fn blank_patterns_rejected() {
        assert_eq!(AutoQueuePattern::new(""), Err(PatternError::Blank));
        assert_eq!(AutoQueuePattern::new("  \t"), Err(PatternError::Blank));
    }

    #[test]
    fn substring_match_ignores_case() {
        assert!(m("show", "My.Show.S01E01.mkv"));
        assert!(m("SHOW", "my.show.s01e01.mkv"));
        assert!(!m("movie", "My.Show.S01E01.mkv"));
    }

    #[test]
    fn wildcards() {
        assert!(m("*.mkv", "Show.S01E01.MKV"));
        assert!(m("show.s0?e01*", "Show.S01E01.mkv"));
        assert!(!m("show.s0?e02*", "Show.S01E01.mkv"));
        assert!(m("*s01e0[1-3]*", "Show.S01E02.mkv"));
        assert!(!m("*s01e0[!1-3]*", "Show.S01E02.mkv"));
        assert!(m("*s01e0[!1-3]*", "Show.S01E05.mkv"));
        assert!(m("a*b*c", "aXXbYYc"));
        assert!(!m("a*b*c", "aXXbYYd"));
        assert!(m("**x", "abcx"));
    }

    #[test]
    fn star_matches_slash_like_python() {
        assert!(wildcard_match("a*c", "a/b/c"));
    }

    #[test]
    fn brackets_follow_python_rules() {
        // Unclosed bracket is a literal.
        assert!(wildcard_match("a[b", "a[b"));
        // `]` first in a set is literal.
        assert!(wildcard_match("[]a]", "]"));
        assert!(wildcard_match("[!]a]", "b"));
        assert!(!wildcard_match("[!]a]", "]"));
        // `-` at the end is literal.
        assert!(wildcard_match("[a-]", "-"));
        // Reversed ranges match nothing.
        assert!(!wildcard_match("[z-a]", "m"));
    }

    #[test]
    fn whole_name_must_match_for_wildcards() {
        assert!(!wildcard_match("*.mkv", "file.mkv.part"));
        assert!(wildcard_match("", ""));
        assert!(!wildcard_match("", "a"));
    }

    #[test]
    fn serde_round_trip_and_rejects_blank() {
        let p = AutoQueuePattern::new("x*").unwrap();
        let json = serde_json::to_string(&p).unwrap();
        assert_eq!(json, "\"x*\"");
        let back: AutoQueuePattern = serde_json::from_str(&json).unwrap();
        assert_eq!(back, p);
        assert!(serde_json::from_str::<AutoQueuePattern>("\" \"").is_err());
    }
}

/// Property tests: the matcher never panics, never takes long, and agrees
/// with a plain recursive reference matcher written from Python's rules.
#[cfg(test)]
mod prop_tests {
    use super::*;
    use proptest::prelude::*;

    /// Slow but obviously right: tries every split for `*`.
    fn reference(tokens: &[Token], name: &[char]) -> bool {
        match tokens.split_first() {
            None => name.is_empty(),
            Some((Token::AnySeq, rest)) => {
                (0..=name.len()).any(|skip| reference(rest, &name[skip..]))
            }
            Some((tok, rest)) => name
                .split_first()
                .is_some_and(|(c, more)| token_matches(tok, *c) && reference(rest, more)),
        }
    }

    // Small alphabets so wildcards, classes and hits are common.
    const PATTERN: &str = "[ab*?!\\[\\]-]{0,10}";
    const NAME: &str = "[ab!\\[\\]-]{0,10}";

    proptest! {
        #[test]
        fn wildcard_agrees_with_reference(p in PATTERN, n in NAME) {
            let tokens = compile(&p);
            let chars: Vec<char> = n.chars().collect();
            prop_assert_eq!(wildcard_match(&p, &n), reference(&tokens, &chars));
        }

        #[test]
        fn any_text_never_panics(p in "\\PC{1,40}", n in "\\PC{0,80}") {
            if let Ok(pat) = AutoQueuePattern::new(p) {
                let _ = pat.matches(&n);
            }
        }

        #[test]
        fn plain_text_matches_itself_in_any_case(p in "[a-zA-Z0-9 ._-]{1,20}", pre in "[a-z]{0,5}", post in "[a-z]{0,5}") {
            prop_assume!(!p.trim().is_empty());
            let pat = AutoQueuePattern::new(p.clone()).unwrap();
            let upper = format!("{pre}{}{post}", p.to_uppercase());
            prop_assert!(pat.matches(&upper));
        }
    }

    /// Patterns full of `*` against a long name must stay fast: the
    /// matcher is never exponential.
    #[test]
    fn many_stars_stay_fast() {
        let pattern = AutoQueuePattern::new(format!("{}b", "*a".repeat(200))).unwrap();
        let name = "a".repeat(20_000);
        let start = std::time::Instant::now();
        assert!(!pattern.matches(&name));
        assert!(start.elapsed() < std::time::Duration::from_secs(5));
    }
}
