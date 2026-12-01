//! Pure-domain declarative `SynonymTable` (0 I/O, zero domain hardcoding, Miri-clean).
//!
//! Synonyms are supplied declaratively via workspace/repo config (`search.synonyms`) or CLI
//! evaluation flags (`--synonyms`), never hardcoded in product code.
//!
//! Safety invariants:
//! - Hard DoS caps: `<= 512` groups, `<= 16` terms per group, `<= 6` tokens per phrase,
//!   `<= 24` expanded synonyms per query.
//! - `SEM-48`: any group containing a negation/prohibition cue in ANY entry is rejected fail-closed.
//! - Symmetric stem-aware matching: entries are indexed by both exact and canonical stem token
//!   sequences so RU/EN inflected queries expand seamlessly in both directions when stemming is on.

use std::collections::{HashMap, HashSet};
use std::fmt;

use tb_syntax::tokenize;

use crate::negation::{contains_negation_cue, is_negation_token};
use crate::stem::stem_key;

/// Default weight applied to declarative synonym matches (strictly below exact `1.0` and stem `0.85`).
pub const DEFAULT_SYNONYM_WEIGHT: f64 = 0.45;
/// Hard cap on the number of declarative synonym groups.
pub const MAX_SYNONYM_GROUPS: usize = 512;
/// Hard cap on the number of entries inside a single synonym group.
pub const MAX_SYNONYM_GROUP_TERMS: usize = 16;
/// Hard cap on the number of tokens inside a single synonym phrase entry.
pub const MAX_SYNONYM_PHRASE_TOKENS: usize = 6;
/// Hard cap on the number of expanded peer phrases returned for a single query.
pub const MAX_EXPANDED_SYNONYMS_PER_QUERY: usize = 24;

/// Validation error returned by [`SynonymTable::from_groups`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SynonymError {
    InvalidWeight(String),
    TooManyGroups {
        count: usize,
        max: usize,
    },
    TooFewTerms {
        group_index: usize,
        count: usize,
    },
    TooManyTerms {
        group_index: usize,
        count: usize,
        max: usize,
    },
    EmptyEntry {
        group_index: usize,
    },
    PhraseTooLong {
        group_index: usize,
        entry: String,
        tokens: usize,
        max: usize,
    },
    NegationCueInGroup {
        group_index: usize,
        entry: String,
    },
}

impl fmt::Display for SynonymError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidWeight(detail) => write!(f, "invalid synonym_weight: {detail}"),
            Self::TooManyGroups { count, max } => {
                write!(f, "too many synonym groups ({count} > max {max})")
            }
            Self::TooFewTerms { group_index, count } => write!(
                f,
                "synonym group #{group_index} has {count} unique term(s) (must have >= 2)"
            ),
            Self::TooManyTerms {
                group_index,
                count,
                max,
            } => write!(
                f,
                "synonym group #{group_index} has {count} terms (max {max})"
            ),
            Self::EmptyEntry { group_index } => {
                write!(f, "synonym group #{group_index} contains an empty entry")
            }
            Self::PhraseTooLong {
                group_index,
                entry,
                tokens,
                max,
            } => write!(
                f,
                "synonym group #{group_index} entry '{entry}' has {tokens} tokens (max {max})"
            ),
            Self::NegationCueInGroup { group_index, entry } => write!(
                f,
                "synonym group #{group_index} rejected by SEM-48: entry '{entry}' contains a negation cue"
            ),
        }
    }
}

impl std::error::Error for SynonymError {}

#[derive(Clone, Debug, Eq, PartialEq)]
struct SynonymEntry {
    raw: String,
    exact_tokens: Vec<String>,
    stemmed_tokens: Vec<String>,
}

/// Single peer phrase emitted by [`SynonymTable::expand_query`], bound to the query token span it
/// replaces (`slot_start..slot_end`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExpandedSynonym {
    pub exact_tokens: Vec<String>,
    pub stemmed_tokens: Vec<String>,
    pub slot_start: usize,
    pub slot_end: usize,
}

/// Compiled declarative synonym table supporting single-token and multi-word phrase expansion.
#[derive(Clone, Debug)]
pub struct SynonymTable {
    weight: f64,
    raw_groups: Vec<Vec<String>>,
    groups: Vec<Vec<SynonymEntry>>,
    exact_index: HashMap<Vec<String>, Vec<(usize, usize)>>,
    stemmed_index: HashMap<Vec<String>, Vec<(usize, usize)>>,
    max_phrase_len: usize,
}

impl Default for SynonymTable {
    fn default() -> Self {
        Self::empty()
    }
}

impl PartialEq for SynonymTable {
    fn eq(&self, other: &Self) -> bool {
        (self.weight - other.weight).abs() <= 1e-12 && self.raw_groups == other.raw_groups
    }
}

fn token_stem_or_self(tok: &str) -> String {
    stem_key(tok).unwrap_or_else(|| tok.to_owned())
}

fn validate_group(
    group_index: usize,
    raw_terms: Vec<String>,
) -> Result<(Vec<String>, Vec<SynonymEntry>), SynonymError> {
    if raw_terms.len() > MAX_SYNONYM_GROUP_TERMS {
        return Err(SynonymError::TooManyTerms {
            group_index,
            count: raw_terms.len(),
            max: MAX_SYNONYM_GROUP_TERMS,
        });
    }
    let mut cleaned_raw = Vec::with_capacity(raw_terms.len());
    let mut entries = Vec::with_capacity(raw_terms.len());
    let mut seen_exact: HashSet<Vec<String>> = HashSet::with_capacity(raw_terms.len());

    for raw in raw_terms {
        let trimmed = raw.trim().to_owned();
        if trimmed.is_empty() {
            return Err(SynonymError::EmptyEntry { group_index });
        }
        if contains_negation_cue(&trimmed) {
            return Err(SynonymError::NegationCueInGroup {
                group_index,
                entry: trimmed,
            });
        }
        let exact_tokens: Vec<String> = tokenize(&trimmed).into_iter().map(|t| t.term).collect();
        if exact_tokens.is_empty() {
            return Err(SynonymError::EmptyEntry { group_index });
        }
        if exact_tokens.len() > MAX_SYNONYM_PHRASE_TOKENS {
            return Err(SynonymError::PhraseTooLong {
                group_index,
                entry: trimmed,
                tokens: exact_tokens.len(),
                max: MAX_SYNONYM_PHRASE_TOKENS,
            });
        }
        if seen_exact.insert(exact_tokens.clone()) {
            let stemmed_tokens: Vec<String> =
                exact_tokens.iter().map(|t| token_stem_or_self(t)).collect();
            cleaned_raw.push(trimmed.clone());
            entries.push(SynonymEntry {
                raw: trimmed,
                exact_tokens,
                stemmed_tokens,
            });
        }
    }

    if entries.len() < 2 {
        return Err(SynonymError::TooFewTerms {
            group_index,
            count: entries.len(),
        });
    }

    Ok((cleaned_raw, entries))
}

fn contains_subslice(haystack: &[String], needle: &[String]) -> bool {
    if needle.is_empty() || needle.len() > haystack.len() {
        return false;
    }
    haystack.windows(needle.len()).any(|win| win == needle)
}

impl SynonymTable {
    /// Construct an empty synonym table with [`DEFAULT_SYNONYM_WEIGHT`].
    #[must_use]
    pub fn empty() -> Self {
        Self {
            weight: DEFAULT_SYNONYM_WEIGHT,
            raw_groups: Vec::new(),
            groups: Vec::new(),
            exact_index: HashMap::new(),
            stemmed_index: HashMap::new(),
            max_phrase_len: 0,
        }
    }

    /// Strict constructor failing closed on any invalid weight, bound violation, or `SEM-48`
    /// negation cue inside a group.
    pub fn from_groups(groups: Vec<Vec<String>>, weight: f64) -> Result<Self, SynonymError> {
        if !weight.is_finite() || weight <= 0.0 || weight > 1.0 {
            return Err(SynonymError::InvalidWeight(format!(
                "'{weight}' must be finite in (0.0, 1.0]"
            )));
        }
        if groups.len() > MAX_SYNONYM_GROUPS {
            return Err(SynonymError::TooManyGroups {
                count: groups.len(),
                max: MAX_SYNONYM_GROUPS,
            });
        }

        let mut compiled_raw = Vec::with_capacity(groups.len());
        let mut compiled_groups = Vec::with_capacity(groups.len());
        for (idx, raw_terms) in groups.into_iter().enumerate() {
            let (clean_raw, entries) = validate_group(idx, raw_terms)?;
            compiled_raw.push(clean_raw);
            compiled_groups.push(entries);
        }
        Ok(Self::build_indexed(weight, compiled_raw, compiled_groups))
    }

    /// Rule #24 diagnostic loader for workspace/repo config files: validates every group and
    /// weight, emits human-readable diagnostic messages for every rejected item (never silent
    /// drops), and compiles all valid groups.
    #[must_use]
    pub fn from_groups_with_diagnostics(
        groups: Vec<Vec<String>>,
        weight: f64,
    ) -> (Self, Vec<String>) {
        let mut diags = Vec::new();
        let clean_weight = if weight.is_finite() && weight > 0.0 && weight <= 1.0 {
            weight
        } else {
            diags.push(format!(
                "search.synonym_weight ({weight}) must be finite in (0.0, 1.0]; keeping default {DEFAULT_SYNONYM_WEIGHT}"
            ));
            DEFAULT_SYNONYM_WEIGHT
        };

        let mut raw_iter = groups.into_iter().enumerate();
        let mut compiled_raw = Vec::new();
        let mut compiled_groups = Vec::new();

        for (idx, raw_terms) in &mut raw_iter {
            if compiled_groups.len() >= MAX_SYNONYM_GROUPS {
                diags.push(format!(
                    "search.synonyms exceeds maximum of {MAX_SYNONYM_GROUPS} groups; ignoring group #{idx} and subsequent groups"
                ));
                break;
            }
            match validate_group(idx, raw_terms) {
                Ok((clean_raw, entries)) => {
                    compiled_raw.push(clean_raw);
                    compiled_groups.push(entries);
                }
                Err(err) => diags.push(format!("search.synonyms: {err}")),
            }
        }

        (
            Self::build_indexed(clean_weight, compiled_raw, compiled_groups),
            diags,
        )
    }

    fn build_indexed(
        weight: f64,
        raw_groups: Vec<Vec<String>>,
        groups: Vec<Vec<SynonymEntry>>,
    ) -> Self {
        let mut exact_index: HashMap<Vec<String>, Vec<(usize, usize)>> = HashMap::new();
        let mut stemmed_index: HashMap<Vec<String>, Vec<(usize, usize)>> = HashMap::new();
        let mut max_phrase_len = 0usize;

        for (g_idx, entries) in groups.iter().enumerate() {
            for (e_idx, entry) in entries.iter().enumerate() {
                max_phrase_len = max_phrase_len.max(entry.exact_tokens.len());
                exact_index
                    .entry(entry.exact_tokens.clone())
                    .or_default()
                    .push((g_idx, e_idx));
                stemmed_index
                    .entry(entry.stemmed_tokens.clone())
                    .or_default()
                    .push((g_idx, e_idx));
            }
        }

        Self {
            weight,
            raw_groups,
            groups,
            exact_index,
            stemmed_index,
            max_phrase_len,
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.groups.is_empty()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.groups.len()
    }

    #[must_use]
    pub fn weight(&self) -> f64 {
        self.weight
    }

    /// Return a sanitized copy with `weight` overridden if valid (`(0.0, 1.0]`), else default.
    #[must_use]
    pub fn with_sanitized_weight(mut self, weight: f64) -> Self {
        self.weight = if weight.is_finite() && weight > 0.0 && weight <= 1.0 {
            weight
        } else {
            DEFAULT_SYNONYM_WEIGHT
        };
        self
    }

    #[must_use]
    pub fn raw_groups(&self) -> &[Vec<String>] {
        &self.raw_groups
    }

    /// Expand a tokenized query into up to [`MAX_EXPANDED_SYNONYMS_PER_QUERY`] unique peer phrases
    /// not already present in the query, carrying their covered query slot span `start..end`.
    ///
    /// Never matches spans containing any `SEM-48` negation token.
    #[must_use]
    pub fn expand_query(&self, q_tokens: &[String], stemming: bool) -> Vec<ExpandedSynonym> {
        if self.groups.is_empty() || q_tokens.is_empty() || self.max_phrase_len == 0 {
            return Vec::new();
        }
        let q_is_neg: Vec<bool> = q_tokens.iter().map(|t| is_negation_token(t)).collect();
        let q_stemmed: Vec<String> = if stemming {
            q_tokens.iter().map(|t| token_stem_or_self(t)).collect()
        } else {
            Vec::new()
        };

        let mut out: Vec<ExpandedSynonym> = Vec::new();
        let mut seen_peers: HashSet<Vec<String>> = HashSet::new();
        let mut covered = vec![false; q_tokens.len()];
        let max_len = self.max_phrase_len.min(q_tokens.len());

        // Match longest phrase spans first and mark matched spans covered so single-word
        // sub-triggers cannot fire alongside a matched multi-word phrase or exhaust
        // `MAX_EXPANDED_SYNONYMS_PER_QUERY` (ADR-0011).
        'outer: for span_len in (1..=max_len).rev() {
            for start in 0..=(q_tokens.len() - span_len) {
                let end = start + span_len;
                if covered[start..end].iter().any(|&c| c) {
                    continue;
                }
                if q_is_neg[start..end].iter().any(|&neg| neg) {
                    continue;
                }

                let mut matched_pairs: Vec<(usize, usize)> = Vec::new();
                if let Some(hits) = self.exact_index.get(&q_tokens[start..end]) {
                    matched_pairs.extend_from_slice(hits);
                }
                if stemming && let Some(hits) = self.stemmed_index.get(&q_stemmed[start..end]) {
                    for &pair in hits {
                        if !matched_pairs.contains(&pair) {
                            matched_pairs.push(pair);
                        }
                    }
                }
                if matched_pairs.is_empty() {
                    continue;
                }

                // Claim this span as soon as a dictionary entry matches (even if all peer
                // phrases are already in `q_tokens`) so sub-spans cannot spuriously expand.
                covered[start..end].fill(true);

                for (g_idx, matched_e_idx) in matched_pairs {
                    for (peer_idx, peer) in self.groups[g_idx].iter().enumerate() {
                        if peer_idx == matched_e_idx {
                            continue;
                        }
                        if contains_subslice(q_tokens, &peer.exact_tokens)
                            || (stemming && contains_subslice(&q_stemmed, &peer.stemmed_tokens))
                        {
                            continue;
                        }
                        if !seen_peers.insert(peer.exact_tokens.clone()) {
                            continue;
                        }
                        out.push(ExpandedSynonym {
                            exact_tokens: peer.exact_tokens.clone(),
                            stemmed_tokens: peer.stemmed_tokens.clone(),
                            slot_start: start,
                            slot_end: end,
                        });
                        if out.len() >= MAX_EXPANDED_SYNONYMS_PER_QUERY {
                            break 'outer;
                        }
                    }
                }
            }
        }

        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn t5_synonym_validation_bounds_negation_and_bilingual_phrase_expansion() {
        // Invalid weights fail closed.
        for bad_w in [0.0, -0.1, 1.01, f64::NAN, f64::INFINITY] {
            assert!(matches!(
                SynonymTable::from_groups(vec![vec!["alpha".into(), "beta".into()]], bad_w),
                Err(SynonymError::InvalidWeight(_))
            ));
        }

        // SEM-48 negation cue in any entry (including inflected EN/RU paradigms, B2) rejects the group.
        for bad_group in [
            vec!["allow".to_owned(), "not allow".to_owned()],
            vec!["enable".to_owned(), "don't enable".to_owned()],
            vec!["enable".to_owned(), "disable".to_owned()],
            vec!["accept".to_owned(), "rejected".to_owned()],
            vec!["allow".to_owned(), "forbids".to_owned()],
            vec!["разрешено".to_owned(), "запрещено".to_owned()],
            vec!["разрешено".to_owned(), "запрещённого".to_owned()],
            vec!["включено".to_owned(), "отключено".to_owned()],
            vec!["включено".to_owned(), "отключённого".to_owned()],
            vec!["согласие".to_owned(), "отказа".to_owned()],
        ] {
            assert!(
                matches!(
                    SynonymTable::from_groups(vec![bad_group.clone()], DEFAULT_SYNONYM_WEIGHT),
                    Err(SynonymError::NegationCueInGroup { .. })
                ),
                "expected SEM-48 rejection for {bad_group:?}"
            );
        }

        // Hard bounds: > 512 groups, > 16 terms, > 6 phrase tokens, < 2 unique terms.
        let too_many_groups: Vec<Vec<String>> = (0..=MAX_SYNONYM_GROUPS)
            .map(|i| vec![format!("term{i}a"), format!("term{i}b")])
            .collect();
        assert!(matches!(
            SynonymTable::from_groups(too_many_groups, DEFAULT_SYNONYM_WEIGHT),
            Err(SynonymError::TooManyGroups { .. })
        ));

        let too_many_terms: Vec<String> = (0..=MAX_SYNONYM_GROUP_TERMS)
            .map(|i| format!("word{i}"))
            .collect();
        assert!(matches!(
            SynonymTable::from_groups(vec![too_many_terms], DEFAULT_SYNONYM_WEIGHT),
            Err(SynonymError::TooManyTerms { .. })
        ));

        let too_long_phrase = vec![
            "one two three four five six seven".to_owned(),
            "short".to_owned(),
        ];
        assert!(matches!(
            SynonymTable::from_groups(vec![too_long_phrase], DEFAULT_SYNONYM_WEIGHT),
            Err(SynonymError::PhraseTooLong { .. })
        ));

        assert!(matches!(
            SynonymTable::from_groups(
                vec![vec!["dup".into(), "DUP".into()]],
                DEFAULT_SYNONYM_WEIGHT
            ),
            Err(SynonymError::TooFewTerms { .. })
        ));

        // Bilingual multi-word phrase expansion with RU inflection via stemming!
        let table = SynonymTable::from_groups(
            vec![
                vec!["quantum walk".into(), "квантовое блуждание".into()],
                vec!["забывание".into(), "forgetting".into()],
            ],
            DEFAULT_SYNONYM_WEIGHT,
        )
        .unwrap();

        let q_ru: Vec<String> = tokenize("квантового блуждания")
            .into_iter()
            .map(|t| t.term)
            .collect();
        let exp = table.expand_query(&q_ru, true);
        assert_eq!(exp.len(), 1);
        assert_eq!(exp[0].exact_tokens, vec!["quantum", "walk"]);
        assert_eq!(exp[0].slot_start, 0);
        assert_eq!(exp[0].slot_end, 2);

        // Stemming off does not trigger inflected RU phrase.
        assert!(table.expand_query(&q_ru, false).is_empty());

        // Symmetric RU<->EN stem-normalized expansion.
        let q_forget_ru = vec!["забыванием".to_owned()];
        let exp_en = table.expand_query(&q_forget_ru, true);
        assert_eq!(exp_en.len(), 1);
        assert_eq!(exp_en[0].exact_tokens, vec!["forgetting"]);

        let q_forget_en = vec!["forget".to_owned()];
        let exp_ru = table.expand_query(&q_forget_en, true);
        assert_eq!(exp_ru.len(), 1);
        assert_eq!(exp_ru[0].exact_tokens, vec!["забывание"]);

        // 24-expansion DoS cap.
        let mut big_groups = Vec::new();
        for g in 0..4 {
            let mut terms = vec!["trigger".to_owned()];
            for j in 0..10 {
                terms.push(format!("peer{g}x{j}"));
            }
            big_groups.push(terms);
        }
        let capped = SynonymTable::from_groups(big_groups, DEFAULT_SYNONYM_WEIGHT).unwrap();
        let expanded = capped.expand_query(&["trigger".to_owned()], true);
        assert_eq!(expanded.len(), MAX_EXPANDED_SYNONYMS_PER_QUERY);
    }

    #[test]
    fn t6_longest_match_covered_suppresses_sub_triggers_and_preserves_budget() {
        // Multi-word phrase "quantum walk" + noisy single-word sub-triggers "quantum" (14 peers)
        // and "walk" (14 peers) + independent trailing trigger "cache".
        let mut groups = vec![
            vec!["quantum walk".into(), "квантовое блуждание".into()],
            vec!["cache".into(), "кэш".into(), "memoization".into()],
        ];
        let mut q_group = vec!["quantum".to_owned()];
        let mut w_group = vec!["walk".to_owned()];
        for i in 0..14 {
            q_group.push(format!("qnoise{i}"));
            w_group.push(format!("wnoise{i}"));
        }
        groups.push(q_group);
        groups.push(w_group);

        let table = SynonymTable::from_groups(groups, DEFAULT_SYNONYM_WEIGHT).unwrap();

        // 1. "quantum walk cache": "quantum walk" covers 0..2, suppressing all 28 sub-trigger
        //    peers so MAX_EXPANDED_SYNONYMS_PER_QUERY (24) is NOT exhausted and "cache" expands.
        let q: Vec<String> = ["quantum", "walk", "cache"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        let expanded = table.expand_query(&q, true);
        let peer_lists: Vec<Vec<String>> =
            expanded.iter().map(|e| e.exact_tokens.clone()).collect();
        assert_eq!(expanded.len(), 3, "unexpected expansions: {peer_lists:?}");
        assert!(peer_lists.contains(&vec!["квантовое".to_owned(), "блуждание".to_owned()]));
        assert!(peer_lists.contains(&vec!["кэш".to_owned()]));
        assert!(peer_lists.contains(&vec!["memoization".to_owned()]));
        assert!(
            !peer_lists
                .iter()
                .any(|p| p[0].starts_with("qnoise") || p[0].starts_with("wnoise")),
            "sub-triggers must be suppressed once longer phrase covers their span: {peer_lists:?}"
        );

        // 2. When all peers of the matched multi-word phrase are ALREADY present in the query,
        //    the matched phrase still marks its span covered so sub-words do not fire spuriously.
        let q_both: Vec<String> = ["quantum", "walk", "квантовое", "блуждание"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        let exp_both = table.expand_query(&q_both, true);
        assert!(
            exp_both.is_empty(),
            "covered phrase whose peers are already in query must not leak sub-triggers: {exp_both:?}"
        );

        // 3. Unmatched 2-token span ("quantum cache") does NOT mark covered -> both single-word
        //    triggers expand normally.
        let q_unmatched: Vec<String> = ["quantum", "cache"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        let exp_unmatched = table.expand_query(&q_unmatched, true);
        assert!(
            exp_unmatched
                .iter()
                .any(|e| e.exact_tokens == vec!["qnoise0".to_owned()])
        );
        assert!(
            exp_unmatched
                .iter()
                .any(|e| e.exact_tokens == vec!["кэш".to_owned()])
        );

        // 4. Overlapping 2-word spans ("alpha beta" and "beta gamma") resolve left-to-right greedy
        //    and leave uncovered tail token ("gamma") eligible.
        let overlap_table = SynonymTable::from_groups(
            vec![
                vec!["alpha beta".into(), "abpeer".into()],
                vec!["beta gamma".into(), "bgpeer".into()],
                vec!["gamma".into(), "gpeer".into()],
            ],
            DEFAULT_SYNONYM_WEIGHT,
        )
        .unwrap();
        let q_ov: Vec<String> = ["alpha", "beta", "gamma"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        let exp_ov = overlap_table.expand_query(&q_ov, true);
        let ov_peers: Vec<Vec<String>> = exp_ov.iter().map(|e| e.exact_tokens.clone()).collect();
        assert_eq!(
            ov_peers,
            vec![vec!["abpeer".to_owned()], vec!["gpeer".to_owned()]]
        );
    }
}
