//! Literal substring search over document text (`SEM-09`: strictly separate from BM25).
//!
//! Zero-allocation fast paths for ASCII needles on any UTF-8 line and for Unicode/Cyrillic
//! needles, while preserving exact byte-offset parity with `line.to_lowercase().find(...)`.

use serde::{Deserialize, Serialize};

use crate::scoring::EXCERPT_CHARS;

/// Literal substring match inside a single document (SEM-09: strictly separate from BM25).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct GrepLineMatch {
    pub line: usize,
    pub column: usize,
    pub snippet: String,
}

struct CaseFoldNeedle {
    lower: String,
    is_ascii: bool,
    has_i_or_k: bool,
    has_final_sigma: bool,
    first_char: char,
    first_cyrillic_upper: Option<char>,
}

fn cyrillic_uppercase_of(ch: char) -> Option<char> {
    match ch {
        'а'..='я' => char::from_u32(u32::from(ch) - 0x20),
        'ё' => Some('Ё'),
        _ => None,
    }
}

impl CaseFoldNeedle {
    fn new(needle: &str) -> Self {
        let lower = needle.to_lowercase();
        let is_ascii = lower.is_ascii();
        let has_i_or_k = lower.as_bytes().iter().any(|&b| b == b'i' || b == b'k');
        let has_final_sigma = lower.contains('\u{03C2}');
        let first_char = lower.chars().next().unwrap_or('\0');
        let first_cyrillic_upper = cyrillic_uppercase_of(first_char);
        Self {
            lower,
            is_ascii,
            has_i_or_k,
            has_final_sigma,
            first_char,
            first_cyrillic_upper,
        }
    }
}

fn find_ascii_case_insensitive(haystack: &[u8], needle_lower: &[u8]) -> Option<usize> {
    let n = needle_lower.len();
    if n == 0 || haystack.len() < n {
        return None;
    }
    let first_lo = needle_lower[0];
    let first_hi = first_lo.to_ascii_uppercase();
    let rest = &needle_lower[1..];
    let last_start = haystack.len() - n;
    for i in 0..=last_start {
        let b = haystack[i];
        if b != first_lo && b != first_hi {
            continue;
        }
        if haystack[i + 1..i + n].eq_ignore_ascii_case(rest) {
            return Some(i);
        }
    }
    None
}

struct LineScan<'a> {
    line: &'a str,
    needle: &'a CaseFoldNeedle,
}

impl LineScan<'_> {
    fn find_folded_exact(&self) -> Option<usize> {
        self.line.to_lowercase().find(&self.needle.lower)
    }

    fn has_ascii_fold_special(&self) -> bool {
        self.line.contains('\u{0130}') || self.line.contains('\u{212A}')
    }

    fn has_final_sigma_candidate(&self) -> bool {
        self.needle.has_final_sigma && self.line.contains('\u{03A3}')
    }

    fn find_column(&self) -> Option<usize> {
        if self.needle.is_ascii {
            return self.find_ascii_needle();
        }
        self.find_unicode_needle()
    }

    fn find_ascii_needle(&self) -> Option<usize> {
        let bytes = self.line.as_bytes();
        let needle_bytes = self.needle.lower.as_bytes();
        if let Some(pos) = find_ascii_case_insensitive(bytes, needle_bytes) {
            return if self.line.is_ascii() {
                Some(pos)
            } else {
                self.find_folded_exact()
            };
        }
        if !self.needle.has_i_or_k || self.line.is_ascii() {
            return None;
        }
        self.has_ascii_fold_special()
            .then(|| self.find_folded_exact())
            .flatten()
    }

    fn find_unicode_needle(&self) -> Option<usize> {
        if self.line.is_ascii() {
            return None;
        }
        if self.has_final_sigma_candidate() || self.may_contain_unicode_folded() {
            return self.find_folded_exact();
        }
        None
    }

    fn may_contain_unicode_folded(&self) -> bool {
        let skip_ascii = !self.needle.first_char.is_ascii();
        for (idx, ch) in self.line.char_indices() {
            if skip_ascii && ch.is_ascii() {
                continue;
            }
            if self.char_starts_folded_match(idx, ch) {
                return true;
            }
        }
        false
    }

    fn matches_cyrillic_char(&self, byte_idx: usize, ch: char, upper: char) -> bool {
        (ch == self.needle.first_char || ch == upper) && self.matches_folded_prefix_at(byte_idx)
    }

    fn char_starts_folded_match(&self, byte_idx: usize, ch: char) -> bool {
        if let Some(upper) = self.needle.first_cyrillic_upper {
            return self.matches_cyrillic_char(byte_idx, ch, upper);
        }
        let first = self.needle.first_char;
        let mut lc = ch.to_lowercase();
        let first_lc = lc.next();
        if lc.next().is_some() {
            return ch.to_lowercase().any(|c| c == first);
        }
        first_lc == Some(first) && self.matches_folded_prefix_at(byte_idx)
    }

    fn matches_folded_prefix_at(&self, byte_idx: usize) -> bool {
        let mut hay = self.line[byte_idx..].chars().flat_map(char::to_lowercase);
        self.needle.lower.chars().all(|nc| hay.next() == Some(nc))
    }
}

/// Literal substring search over a document's text (case-insensitive by default unless `case_sensitive`).
#[must_use]
pub fn grep_text(text: &str, needle: &str, case_sensitive: bool) -> Vec<GrepLineMatch> {
    if needle.is_empty() {
        return Vec::new();
    }
    let folded = (!case_sensitive).then(|| CaseFoldNeedle::new(needle));
    let mut out = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        let col = match folded.as_ref() {
            Some(info) => LineScan { line, needle: info }.find_column(),
            None => line.find(needle),
        };
        if let Some(column) = col {
            out.push(GrepLineMatch {
                line: idx + 1,
                column: column + 1,
                snippet: line.chars().take(EXCERPT_CHARS).collect(),
            });
        }
    }
    out
}
