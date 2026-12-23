//! Canonical EN/RU stopword reference lists shared across `tb-search` and `tb-app`
//! (`0` I/O, Miri-clean, `O(log N)` binary search).

/// Core EN/RU function words used by query intent classification (`tb-search::query_class`)
/// and scoped retrieval feedback (`tb-search::feedback`).
///
/// Strictly sorted in UTF-8 byte order for `slice::binary_search`.
pub const CORE_STOPWORDS: &[&str] = &[
    "about",
    "and",
    "are",
    "can",
    "does",
    "for",
    "from",
    "how",
    "into",
    "not",
    "that",
    "the",
    "this",
    "use",
    "was",
    "were",
    "what",
    "when",
    "where",
    "which",
    "who",
    "why",
    "with",
    "without",
    "без",
    "все",
    "где",
    "для",
    "его",
    "если",
    "или",
    "как",
    "когда",
    "над",
    "она",
    "они",
    "под",
    "почему",
    "при",
    "через",
    "что",
    "чтобы",
    "это",
];

/// Extended EN/RU prose, web, and markup boilerplate words filtered during offline keyword
/// enrichment (`tb-app::enrich::heuristic_enrich`) in addition to [`CORE_STOPWORDS`].
///
/// Strictly sorted and disjoint from [`CORE_STOPWORDS`].
pub const ENRICH_EXTRA_STOPWORDS: &[&str] = &[
    "all",
    "also",
    "any",
    "arxiv",
    "but",
    "com",
    "could",
    "each",
    "false",
    "file",
    "files",
    "github",
    "had",
    "has",
    "have",
    "here",
    "html",
    "http",
    "https",
    "json",
    "just",
    "may",
    "might",
    "more",
    "most",
    "must",
    "none",
    "note",
    "notes",
    "null",
    "only",
    "org",
    "over",
    "pdf",
    "per",
    "see",
    "should",
    "some",
    "such",
    "than",
    "their",
    "them",
    "then",
    "there",
    "they",
    "true",
    "under",
    "used",
    "using",
    "very",
    "via",
    "will",
    "would",
    "www",
    "yaml",
    "you",
    "your",
    "более",
    "будет",
    "было",
    "быть",
    "есть",
    "здесь",
    "которая",
    "которые",
    "который",
    "между",
    "менее",
    "может",
    "можно",
    "надо",
    "нет",
    "нужно",
    "очень",
    "перед",
    "после",
    "поэтому",
    "про",
    "просто",
    "так",
    "также",
    "только",
    "уже",
    "этих",
    "этого",
    "этой",
    "этот",
];

/// Return `true` if `term` (already lowercased) is in [`CORE_STOPWORDS`].
#[must_use]
pub fn is_core_stopword(term: &str) -> bool {
    CORE_STOPWORDS.binary_search(&term).is_ok()
}

/// Return `true` if `term` (already lowercased) is in [`CORE_STOPWORDS`] or
/// [`ENRICH_EXTRA_STOPWORDS`].
#[must_use]
pub fn is_enrich_stopword(term: &str) -> bool {
    is_core_stopword(term) || ENRICH_EXTRA_STOPWORDS.binary_search(&term).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wave52c_stopword_tables_are_sorted_lowercase_and_disjoint() {
        assert!(CORE_STOPWORDS.windows(2).all(|w| w[0] < w[1]));
        assert!(ENRICH_EXTRA_STOPWORDS.windows(2).all(|w| w[0] < w[1]));
        for &w in CORE_STOPWORDS.iter().chain(ENRICH_EXTRA_STOPWORDS.iter()) {
            assert_eq!(w, w.to_lowercase(), "stopword '{w}' must be lowercase");
        }
        for &w in ENRICH_EXTRA_STOPWORDS {
            assert!(
                !is_core_stopword(w),
                "ENRICH_EXTRA_STOPWORDS overlaps CORE_STOPWORDS on '{w}'"
            );
        }
        assert!(is_core_stopword("without"));
        assert!(is_core_stopword("через"));
        assert!(!is_core_stopword("https"));
        assert!(is_enrich_stopword("https"));
        assert!(is_enrich_stopword("который"));
        assert!(!is_enrich_stopword("consensus"));
    }
}
