//! Pure-domain BM25 lexical search + literal grep over in-memory documents (0 I/O, Miri-clean).
//!
//! Architecture:
//! - Delta-varint `PostingBlock` with per-field frequencies and positions
//! - Zero-alloc `PositionCursor` merge walk for body proximity scoring
//! - Configurable 5-field BM25 (`k1 = 1.2`, `b = 0.75`; default weights: `body 1.0`,
//!   `description 3.0`, `keywords/aliases 2.2`, `search_questions 1.4`, `title 0.0`) with
//!   sparse-field non-empty-doc length normalization so partially populated fields are never penalized
//! - Configurable type-aware [`FreshnessPolicy`] (durable types do not decay; transient types
//!   decay with a configurable half-life)
//! - Coverage bonus (`0.6`), body adjacency proximity (`0.3`, window `5`),
//!   rare-IDF escape (`2.0`), post-ranking rare-term title multiplier (`1.0`),
//!   exact-miss plural/singular `word_forms` fallback, and 240-char word-snapped excerpts
//! - Separated literal `grep_text` (SEM-09: never conflated with conjunctive BM25 search)

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tb_contracts::Locator;
use tb_syntax::tokenize;

pub mod feedback;
mod grep;
#[cfg(feature = "hybrid-rerank")]
pub mod hybrid;
pub mod negation;
mod posting;
pub mod query_class;
mod scoring;
pub mod stem;
pub mod synonyms;
pub mod tbvec;
#[cfg(test)]
#[path = "search_tests.rs"]
mod tests;

pub use feedback::{
    FeedbackLedger, FeedbackStats, MAX_COMBO_BOOST, MAX_FORCE_INJECT, MAX_KEYWORD_BOOST,
};
pub use grep::{GrepLineMatch, grep_text};
pub use negation::{NEGATION_TOKENS, contains_negation_cue, is_negation_token};
pub use query_class::{
    QueryChannelProfile, QueryClass, classify_query, query_channel_profile, split_keyword_soup,
};
pub use scoring::{
    Bm25Index, DocMask, EXCERPT_CHARS, Hit, RARE_IDF, STEM_WEIGHT, default_min_should_match,
    distinct_terms, excerpt,
};
pub use stem::{stem_key, stem_token};
pub use synonyms::{
    DEFAULT_SYNONYM_WEIGHT, ExpandedSynonym, MAX_EXPANDED_SYNONYMS_PER_QUERY,
    MAX_SYNONYM_GROUP_TERMS, MAX_SYNONYM_GROUPS, MAX_SYNONYM_PHRASE_TOKENS, SynonymError,
    SynonymTable,
};

use scoring::{file_stem, title_coverage, title_multiplier};

/// Default weight of field 0 (body).
const BODY_WEIGHT: f64 = 1.0;

/// Default weight of field 1 (frontmatter description).
const DESCRIPTION_WEIGHT: f64 = 3.0;

/// Default weight of field 2 (frontmatter keywords & aliases).
const KEYWORDS_WEIGHT: f64 = 2.2;

/// Default weight of field 3 (frontmatter search_questions).
const SEARCH_QUESTIONS_WEIGHT: f64 = 1.4;

/// Default weight of field 4 (filename stem / title; opt-in `0.0` by default to preserve
/// bit-identical baseline scoring when unconfigured).
pub const DEFAULT_TITLE_WEIGHT: f64 = 0.0;

fn default_title_weight() -> f64 {
    DEFAULT_TITLE_WEIGHT
}

/// Configurable per-field BM25 weights (zero hardcoded ranking lock-in).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct SearchWeights {
    pub body: f64,
    pub description: f64,
    pub keywords: f64,
    pub search_questions: f64,
    #[serde(default = "default_title_weight")]
    pub title: f64,
}

impl Default for SearchWeights {
    fn default() -> Self {
        Self {
            body: BODY_WEIGHT,
            description: DESCRIPTION_WEIGHT,
            keywords: KEYWORDS_WEIGHT,
            search_questions: SEARCH_QUESTIONS_WEIGHT,
            title: DEFAULT_TITLE_WEIGHT,
        }
    }
}

impl SearchWeights {
    #[must_use]
    pub fn sanitized(self) -> Self {
        let clamp_w = |w: f64| if w.is_finite() && w >= 0.0 { w } else { 0.0 };
        Self {
            body: clamp_w(self.body),
            description: clamp_w(self.description),
            keywords: clamp_w(self.keywords),
            search_questions: clamp_w(self.search_questions),
            title: clamp_w(self.title),
        }
    }

    #[must_use]
    pub fn as_array(self) -> [f64; 5] {
        let clean = self.sanitized();
        [
            clean.body,
            clean.description,
            clean.keywords,
            clean.search_questions,
            clean.title,
        ]
    }
}

/// Half-life in days for transient notes (inbox, sessions, daily logs).
const TRANSIENT_HALF_LIFE_DAYS: f64 = 120.0;

/// Lower floor for transient time decay so old unique notes remain discoverable.
const MIN_TRANSIENT_TIME_FACTOR: f64 = 0.15;

/// Type-aware freshness metadata per indexed document (Backlog P1-5, 0 I/O, Miri-clean).
///
/// Status multipliers: `current=1.0`, `aging=0.7`, `stale=0.3`, `superseded=0.05`.
/// Durable notes (patterns, ADRs, references, or explicit `freshness: durable`) never decay with age;
/// transient notes (`freshness: transient`, `inbox/`, sessions) decay with a 120-day half-life.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FreshnessMeta {
    pub status_mult: f64,
    pub is_transient: bool,
    pub doc_epoch_days: Option<i64>,
}

impl Default for FreshnessMeta {
    fn default() -> Self {
        Self {
            status_mult: 1.0,
            is_transient: false,
            doc_epoch_days: None,
        }
    }
}

/// Configurable policy controlling transient half-life and floor for [`FreshnessMeta`].
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct FreshnessPolicy {
    pub transient_half_life_days: f64,
    pub min_transient_time_factor: f64,
}

impl FreshnessPolicy {
    /// Return a sanitized copy with finite positive half-life and `[0.01, 1.0]` floor.
    #[must_use]
    pub fn sanitized(self) -> Self {
        Self {
            transient_half_life_days: if self.transient_half_life_days.is_finite()
                && self.transient_half_life_days > 0.0
            {
                self.transient_half_life_days
            } else {
                TRANSIENT_HALF_LIFE_DAYS
            },
            min_transient_time_factor: if self.min_transient_time_factor.is_finite() {
                self.min_transient_time_factor.clamp(0.01, 1.0)
            } else {
                MIN_TRANSIENT_TIME_FACTOR
            },
        }
    }
}

impl Default for FreshnessPolicy {
    fn default() -> Self {
        Self {
            transient_half_life_days: TRANSIENT_HALF_LIFE_DAYS,
            min_transient_time_factor: MIN_TRANSIENT_TIME_FACTOR,
        }
    }
}

/// Rich document input for [`SearchIndex::build_rich`] and [`SearchIndex::upsert_rich_document`].
#[derive(Clone, Debug)]
pub struct SearchDocInput<'a> {
    pub locator: Locator,
    pub body: &'a str,
    pub description: &'a str,
    pub keywords: &'a str,
    pub search_questions: &'a str,
    pub freshness: FreshnessMeta,
}

/// Unified search configuration carried by [`SearchIndex`] and workspace/repo manifests.
#[derive(Clone, Debug, PartialEq)]
pub struct SearchConfig {
    pub weights: SearchWeights,
    pub freshness: FreshnessPolicy,
    pub stemming: bool,
    pub synonym_weight: f64,
    pub synonyms: SynonymTable,
}

impl Default for SearchConfig {
    fn default() -> Self {
        Self {
            weights: SearchWeights::default(),
            freshness: FreshnessPolicy::default(),
            stemming: true,
            synonym_weight: DEFAULT_SYNONYM_WEIGHT,
            synonyms: SynonymTable::empty(),
        }
    }
}

impl SearchConfig {
    /// Return a sanitized copy with valid non-negative weights, bounded freshness policy,
    /// and a valid finite `(0.0, 1.0]` `synonym_weight` synchronized with `synonyms`.
    #[must_use]
    pub fn sanitized(&self) -> Self {
        let syn_weight = if self.synonym_weight.is_finite()
            && self.synonym_weight > 0.0
            && self.synonym_weight <= 1.0
        {
            self.synonym_weight
        } else {
            DEFAULT_SYNONYM_WEIGHT
        };
        Self {
            weights: self.weights.sanitized(),
            freshness: self.freshness.sanitized(),
            stemming: self.stemming,
            synonym_weight: syn_weight,
            synonyms: self.synonyms.clone().with_sanitized_weight(syn_weight),
        }
    }
}

/// Servable five-field (`body`, `description`, `keywords`, `search_questions`, `title`) BM25
/// index with type-aware freshness, conservative EN+RU stemming, and declarative synonyms bound to
/// canonical [`Locator`]s.
#[derive(Debug, Clone)]
pub struct SearchIndex {
    pub(crate) index: Bm25Index<5>,
    weights: SearchWeights,
    freshness_policy: FreshnessPolicy,
    stemming: bool,
    synonyms: SynonymTable,
    locators: Arc<[Locator]>,
    body_hashes: Vec<u64>,
    freshness: Vec<FreshnessMeta>,
    locator_to_doc: Arc<HashMap<Locator, usize>>,
    default_reference_days: Option<i64>,
}

/// Parse an exact ISO-8601 `YYYY-MM-DD` string into Unix epoch days (1970-01-01 = 0).
/// Rejects trailing garbage, signs (`+`/`-` in digits), and invalid calendar dates.
#[must_use]
pub fn parse_iso_date_exact(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if trimmed.len() != 10 {
        return None;
    }
    parse_iso_ymd_checked(trimmed.as_bytes())
}

/// Parse an ISO-8601 `YYYY-MM-DD` date or `YYYY-MM-DD[T ]...` timestamp into Unix epoch days.
/// Strictly validates ASCII digits and calendar bounds including leap years.
#[must_use]
pub fn parse_iso_epoch_days(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    let bytes = trimmed.as_bytes();
    if bytes.len() < 10 {
        return None;
    }
    if bytes.len() > 10 && !matches!(bytes[10], b'T' | b't' | b' ') {
        return None;
    }
    parse_iso_ymd_checked(&bytes[..10])
}

fn days_in_month(year: i64, month: u32) -> Option<u32> {
    let is_leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => Some(31),
        4 | 6 | 9 | 11 => Some(30),
        2 if is_leap => Some(29),
        2 => Some(28),
        _ => None,
    }
}

fn civil_to_epoch_days(year: i64, month: u32, day: u32) -> i64 {
    // Howard Hinnant's civil-to-days algorithm (exact over Gregorian proleptic calendar).
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = (y - era * 400).cast_unsigned();
    let m = u64::from(month);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + u64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + (doe as i64) - 719_468
}

fn parse_iso_ymd_checked(bytes: &[u8]) -> Option<i64> {
    let [y0, y1, y2, y3, b'-', m0, m1, b'-', d0, d1] = *bytes else {
        return None;
    };
    let digits = [y0, y1, y2, y3, m0, m1, d0, d1];
    if !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let s = std::str::from_utf8(bytes).ok()?;
    let year: i64 = s[0..4].parse().ok()?;
    let month: u32 = s[5..7].parse().ok()?;
    let day: u32 = s[8..10].parse().ok()?;
    let max_day = days_in_month(year, month)?;
    (1..=max_day)
        .contains(&day)
        .then(|| civil_to_epoch_days(year, month, day))
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SearchHit {
    pub locator: Locator,
    pub score: f64,
    pub matched_terms: usize,
    pub weak: bool,
    pub freshness_multiplier: f64,
}

impl SearchIndex {
    /// Build from an iterator of `(Locator, body, description)` sorted by `Locator`
    /// (backwards-compatible shorthand with empty enrichment and neutral freshness).
    pub fn build<'a>(docs: impl IntoIterator<Item = (Locator, &'a str, &'a str)>) -> Self {
        Self::build_rich(
            docs.into_iter()
                .map(|(locator, body, description)| SearchDocInput {
                    locator,
                    body,
                    description,
                    keywords: "",
                    search_questions: "",
                    freshness: FreshnessMeta::default(),
                }),
            None,
        )
    }

    /// Build from rich documents carrying separate `keywords` and `search_questions` fields plus
    /// type-aware [`FreshnessMeta`], sorted deterministically by `Locator`.
    pub fn build_rich<'a>(
        docs: impl IntoIterator<Item = SearchDocInput<'a>>,
        default_reference_days: Option<i64>,
    ) -> Self {
        Self::build_rich_with_weights(docs, default_reference_days, SearchWeights::default())
    }

    /// Build from rich documents with explicit per-field [`SearchWeights`].
    pub fn build_rich_with_weights<'a>(
        docs: impl IntoIterator<Item = SearchDocInput<'a>>,
        default_reference_days: Option<i64>,
        weights: SearchWeights,
    ) -> Self {
        Self::build_rich_with_config(
            docs,
            default_reference_days,
            SearchConfig {
                weights,
                ..SearchConfig::default()
            },
        )
    }

    /// Build from rich documents with a complete [`SearchConfig`] (`weights`, `freshness`,
    /// `stemming`, `synonym_weight`, `synonyms`).
    pub fn build_rich_with_config<'a>(
        docs: impl IntoIterator<Item = SearchDocInput<'a>>,
        default_reference_days: Option<i64>,
        config: SearchConfig,
    ) -> Self {
        let clean = config.sanitized();
        let mut collected: Vec<SearchDocInput<'a>> = docs.into_iter().collect();
        collected.sort_by(|a, b| a.locator.cmp(&b.locator));

        let mut locators = Vec::with_capacity(collected.len());
        let mut body_hashes = Vec::with_capacity(collected.len());
        let mut freshness = Vec::with_capacity(collected.len());
        let mut locator_to_doc = HashMap::with_capacity(collected.len());
        let mut index = Bm25Index::new(clean.weights.as_array());
        for doc in collected {
            if doc.body.is_empty()
                && doc.description.is_empty()
                && doc.keywords.is_empty()
                && doc.search_questions.is_empty()
            {
                continue;
            }
            let doc_id = locators.len();
            let title = if clean.weights.title > 0.0 {
                file_stem(&doc.locator.path)
            } else {
                ""
            };
            index.add(
                doc_id,
                [
                    doc.body,
                    doc.description,
                    doc.keywords,
                    doc.search_questions,
                    title,
                ],
            );
            locator_to_doc.insert(doc.locator.clone(), doc_id);
            locators.push(doc.locator);
            body_hashes.push(fnv1a64(doc.body.as_bytes()));
            freshness.push(doc.freshness);
        }
        Self {
            index,
            weights: clean.weights,
            freshness_policy: clean.freshness,
            stemming: clean.stemming,
            synonyms: clean.synonyms,
            locators: Arc::from(locators),
            body_hashes,
            freshness,
            locator_to_doc: Arc::new(locator_to_doc),
            default_reference_days,
        }
    }

    /// Return the complete active [`SearchConfig`].
    #[must_use]
    pub fn config(&self) -> SearchConfig {
        SearchConfig {
            weights: self.weights,
            freshness: self.freshness_policy,
            stemming: self.stemming,
            synonym_weight: self.synonyms.weight(),
            synonyms: self.synonyms.clone(),
        }
    }

    /// Return whether conservative EN+RU stemming is enabled on non-exact conceptual queries.
    #[must_use]
    pub fn stemming(&self) -> bool {
        self.stemming
    }

    /// Enable or disable conservative EN+RU stemming on non-exact conceptual queries.
    pub fn set_stemming(&mut self, enabled: bool) {
        self.stemming = enabled;
    }

    /// Return the active declarative [`SynonymTable`].
    #[must_use]
    pub fn synonyms(&self) -> &SynonymTable {
        &self.synonyms
    }

    /// Replace the active declarative [`SynonymTable`].
    pub fn set_synonyms(&mut self, table: SynonymTable) {
        self.synonyms = table;
    }

    /// Compute excerpt-centering terms for `query`, appending expanded declarative synonym tokens
    /// when `!exact` and `class` allows expansion.
    #[must_use]
    pub fn excerpt_terms_for(&self, query: &str, exact: bool, class: QueryClass) -> Vec<String> {
        let mut terms = distinct_terms(query);
        if exact || matches!(class, QueryClass::Locator | QueryClass::Symbol) {
            return terms;
        }
        if !self.synonyms.is_empty() {
            let raw_tokens: Vec<String> = tokenize(query).into_iter().map(|t| t.term).collect();
            for exp in self.synonyms.expand_query(&raw_tokens, self.stemming) {
                for tok in exp.exact_tokens {
                    if !terms.contains(&tok) {
                        terms.push(tok);
                    }
                }
            }
        }
        terms
    }

    /// Return the default reference day configured for transient freshness decay.
    #[must_use]
    pub fn default_reference_days(&self) -> Option<i64> {
        self.default_reference_days
    }

    /// Return the active per-field BM25 weights.
    #[must_use]
    pub fn weights(&self) -> SearchWeights {
        self.weights
    }

    /// Return the active [`FreshnessPolicy`] used for transient age decay.
    #[must_use]
    pub fn freshness_policy(&self) -> FreshnessPolicy {
        self.freshness_policy
    }

    /// Configure the [`FreshnessPolicy`] used by [`SearchIndex::query`] and [`SearchIndex::query_with_options`].
    pub fn set_freshness_policy(&mut self, policy: FreshnessPolicy) {
        self.freshness_policy = policy.sanitized();
    }

    /// Update the default reference day used by [`SearchIndex::query`] for transient decay.
    pub fn set_default_reference_days(&mut self, days: Option<i64>) {
        self.default_reference_days = days;
    }

    /// Incrementally insert or replace a single document (empty enrichment, neutral freshness).
    pub fn upsert_document(&mut self, locator: Locator, body: &str, description: &str) {
        self.upsert_rich_document(SearchDocInput {
            locator,
            body,
            description,
            keywords: "",
            search_questions: "",
            freshness: FreshnessMeta::default(),
        });
    }

    /// Incrementally insert or replace a single rich document without re-tokenizing the corpus.
    pub fn upsert_rich_document(&mut self, doc: SearchDocInput<'_>) {
        if doc.body.is_empty()
            && doc.description.is_empty()
            && doc.keywords.is_empty()
            && doc.search_questions.is_empty()
        {
            self.remove_document(&doc.locator);
            return;
        }
        let hash = fnv1a64(doc.body.as_bytes());
        let title = if self.weights.title > 0.0 {
            file_stem(&doc.locator.path)
        } else {
            ""
        };
        let fields = [
            doc.body,
            doc.description,
            doc.keywords,
            doc.search_questions,
            title,
        ];
        if let Some(&doc_id) = self.locator_to_doc.get(&doc.locator) {
            self.index.add(doc_id, fields);
            self.body_hashes[doc_id] = hash;
            self.freshness[doc_id] = doc.freshness;
        } else {
            let doc_id = self.locators.len();
            self.index.add(doc_id, fields);
            Arc::make_mut(&mut self.locator_to_doc).insert(doc.locator.clone(), doc_id);
            let mut next_locators = self.locators.to_vec();
            next_locators.push(doc.locator);
            self.locators = Arc::from(next_locators);
            self.body_hashes.push(hash);
            self.freshness.push(doc.freshness);
        }
    }

    /// Incrementally remove a single document from the live index.
    pub fn remove_document(&mut self, locator: &Locator) {
        if let Some(&doc_id) = self.locator_to_doc.get(locator) {
            self.index.remove(doc_id);
            self.body_hashes[doc_id] = 0;
            self.freshness[doc_id] = FreshnessMeta::default();
        }
    }

    /// Returns true when deleted tombstones exceed compaction thresholds and callers should rebuild
    /// from live documents to reclaim dead slots and orphaned vocabulary.
    #[must_use]
    pub fn needs_compaction(&self) -> bool {
        let total = self.locators.len();
        let live = self.index.len();
        let dead = total.saturating_sub(live);
        dead >= 64 && dead.saturating_mul(4) >= total
    }

    /// Returns true if `locator` is currently live in this search index.
    #[must_use]
    pub fn contains_locator(&self, locator: &Locator) -> bool {
        self.locator_to_doc
            .get(locator)
            .is_some_and(|&doc_id| self.index.is_doc_alive(doc_id))
    }

    /// Return the type-aware freshness multiplier for a live indexed `locator`, matching
    /// [`SearchIndex::query_with_options`] bit-for-bit. Returns `1.0` when `!apply_freshness`
    /// or when `locator` is absent/dead.
    #[must_use]
    pub fn freshness_multiplier_for(
        &self,
        locator: &Locator,
        reference_days: Option<i64>,
        apply_freshness: bool,
    ) -> f64 {
        if !apply_freshness {
            return 1.0;
        }
        let Some(&doc_id) = self.locator_to_doc.get(locator) else {
            return 1.0;
        };
        if !self.index.is_doc_alive(doc_id) {
            return 1.0;
        }
        self.freshness
            .get(doc_id)
            .copied()
            .unwrap_or_default()
            .multiplier_as_of_with_policy(reference_days, self.freshness_policy)
    }

    /// Returns true iff this index's stored body postings for `locator` match `body` byte-for-byte
    /// (by FNV-1a64 digest; empty bodies match when absent or indexed with an empty body).
    #[must_use]
    pub fn body_matches(&self, locator: &Locator, body: &str) -> bool {
        let hash = fnv1a64(body.as_bytes());
        match self.locator_to_doc.get(locator) {
            Some(&doc_id) if self.index.is_doc_alive(doc_id) => {
                self.body_hashes.get(doc_id) == Some(&hash)
            }
            _ => body.is_empty(),
        }
    }

    /// Visit every indexed term with at least one live body-field (`field 0`) posting.
    /// Reuses an internal scratch buffer to avoid per-term heap allocations.
    pub fn for_each_body_term<'a>(&'a self, visit: impl FnMut(&'a str, &[(&'a Locator, u16)])) {
        self.index
            .for_each_live_field0_term(|doc_idx, tf| (&self.locators[doc_idx], tf), visit);
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.index.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.index.is_empty()
    }

    #[must_use]
    pub fn query(
        &self,
        query: &str,
        exact: bool,
        min_should_match: Option<usize>,
        repo_filter: Option<&str>,
        limit: usize,
    ) -> Vec<SearchHit> {
        self.query_with_options(
            query,
            exact,
            min_should_match,
            repo_filter,
            self.default_reference_days,
            true,
            limit,
        )
    }

    /// Query BM25 with explicit type-aware freshness controls (`reference_days` and `apply_freshness`),
    /// adaptive `QueryClass::KeywordSoup` disjunctive branch fusion, and `QueryClass::Locator` exact-path lift.
    ///
    /// Strict SEM-09 guarantee: when `exact == true` or `min_should_match` is explicitly supplied,
    /// `KeywordSoup` splitting is bypassed and exact/conjunctive semantics are preserved.
    #[must_use]
    #[expect(
        clippy::too_many_arguments,
        reason = "public domain search API taking explicit SEM-09, scope, freshness, and pagination controls"
    )]
    pub fn query_with_options(
        &self,
        query: &str,
        exact: bool,
        min_should_match: Option<usize>,
        repo_filter: Option<&str>,
        reference_days: Option<i64>,
        apply_freshness: bool,
        limit: usize,
    ) -> Vec<SearchHit> {
        if limit == 0 {
            return Vec::new();
        }
        let query_class = classify_query(query);
        if !exact && min_should_match.is_none() {
            match query_class {
                QueryClass::KeywordSoup => {
                    let branches: Vec<String> =
                        split_keyword_soup(query).into_iter().take(16).collect();
                    if branches.len() >= 2 {
                        return self.query_keyword_soup(
                            &branches,
                            repo_filter,
                            reference_days,
                            apply_freshness,
                            limit,
                        );
                    }
                }
                QueryClass::Locator => {
                    return self.query_locator_lifted(
                        query,
                        repo_filter,
                        reference_days,
                        apply_freshness,
                        limit,
                    );
                }
                QueryClass::Symbol | QueryClass::Concept => {}
            }
        }
        let allow_expansion =
            !exact && !matches!(query_class, QueryClass::Locator | QueryClass::Symbol);
        self.query_single_with_options(
            query,
            exact,
            min_should_match,
            repo_filter,
            reference_days,
            apply_freshness,
            allow_expansion,
            limit,
        )
    }

    fn query_keyword_soup(
        &self,
        branches: &[String],
        repo_filter: Option<&str>,
        reference_days: Option<i64>,
        apply_freshness: bool,
        limit: usize,
    ) -> Vec<SearchHit> {
        // Track (best_score, matched_branches, max_matched_terms, any_strong, freshness_mult).
        let mut fused: HashMap<Locator, (f64, usize, usize, bool, f64)> = HashMap::new();
        for branch in branches {
            let allow_expansion = !matches!(
                classify_query(branch),
                QueryClass::Locator | QueryClass::Symbol
            );
            let hits = self.query_single_with_options(
                branch,
                false,
                None,
                repo_filter,
                reference_days,
                apply_freshness,
                allow_expansion,
                usize::MAX,
            );
            for hit in hits {
                fused
                    .entry(hit.locator)
                    .and_modify(|(best_score, count, terms, any_strong, fmult)| {
                        if hit.score > *best_score {
                            *best_score = hit.score;
                            *fmult = hit.freshness_multiplier;
                        }
                        *count += 1;
                        *terms = (*terms).max(hit.matched_terms);
                        *any_strong |= !hit.weak;
                    })
                    .or_insert((
                        hit.score,
                        1,
                        hit.matched_terms,
                        !hit.weak,
                        hit.freshness_multiplier,
                    ));
            }
        }
        let mut out: Vec<SearchHit> = fused
            .into_iter()
            .map(
                |(locator, (best_score, count, matched_terms, any_strong, fmult))| {
                    let multi_branch_bonus = 1.0 + 0.15 * (count.saturating_sub(1) as f64);
                    SearchHit {
                        locator,
                        score: best_score * multi_branch_bonus,
                        matched_terms,
                        weak: !any_strong,
                        freshness_multiplier: fmult,
                    }
                },
            )
            .collect();
        out.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| a.locator.cmp(&b.locator))
        });
        out.truncate(limit);
        out
    }

    fn query_locator_lifted(
        &self,
        query: &str,
        repo_filter: Option<&str>,
        reference_days: Option<i64>,
        apply_freshness: bool,
        limit: usize,
    ) -> Vec<SearchHit> {
        let mut hits = self.query_single_with_options(
            query,
            false,
            None,
            repo_filter,
            reference_days,
            apply_freshness,
            false,
            usize::MAX,
        );
        let cleaned = query
            .trim()
            .trim_matches(|c: char| matches!(c, '[' | ']' | '"' | '\''));
        let (want_repo, raw_path) = match cleaned.split_once("::") {
            Some((r, p)) => (Some(r), p),
            None => (None, cleaned),
        };
        let want_path = raw_path.trim_start_matches('/');
        let want_path_lower = want_path.to_ascii_lowercase();
        let want_path_md = if want_path_lower.ends_with(".md") {
            want_path_lower.clone()
        } else {
            format!("{want_path_lower}.md")
        };
        let suffix_exact = format!("/{want_path_lower}");
        let suffix_md = format!("/{want_path_md}");
        let top_score = hits.first().map_or(10.0, |h| h.score.max(10.0));

        let classify_path_match = |path_lower: &str| -> u8 {
            if path_lower == want_path_lower || path_lower == want_path_md {
                2 // exact full relative path match (highest priority)
            } else if path_lower.ends_with(&suffix_exact) || path_lower.ends_with(&suffix_md) {
                1 // directory-boundary suffix match
            } else {
                0
            }
        };

        let mut hit_by_loc: HashMap<Locator, usize> = HashMap::with_capacity(hits.len());
        for (idx, hit) in hits.iter_mut().enumerate() {
            hit_by_loc.insert(hit.locator.clone(), idx);
            let repo_ok = want_repo.is_none_or(|r| hit.locator.repo == r);
            if !repo_ok {
                continue;
            }
            let tier = classify_path_match(&hit.locator.path.to_ascii_lowercase());
            let fmult = if apply_freshness {
                hit.freshness_multiplier
            } else {
                1.0
            };
            if tier == 2 {
                hit.score = (hit.score * 2.5).max(top_score * 2.5 * fmult);
                hit.weak = false;
            } else if tier == 1 {
                hit.score = (hit.score * 1.5).max(top_score * 1.5 * fmult);
                hit.weak = false;
            }
        }

        // Always scan live indexed locators so a suffix match already in BM25 hits can never
        // suppress a true exact-path note whose body missed BM25 (Rule #15).
        for (doc_id, loc) in self.locators.iter().enumerate() {
            if !self.index.is_doc_alive(doc_id) {
                continue;
            }
            if repo_filter.is_some_and(|r| loc.repo != r) {
                continue;
            }
            if want_repo.is_some_and(|r| loc.repo != r) {
                continue;
            }
            if hit_by_loc.contains_key(loc) {
                continue;
            }
            let tier = classify_path_match(&loc.path.to_ascii_lowercase());
            if tier == 0 {
                continue;
            }
            let fmult = if apply_freshness {
                self.freshness
                    .get(doc_id)
                    .copied()
                    .unwrap_or_default()
                    .multiplier_as_of_with_policy(reference_days, self.freshness_policy)
            } else {
                1.0
            };
            let mult = if tier == 2 { 2.5 } else { 1.5 };
            hits.push(SearchHit {
                locator: loc.clone(),
                score: top_score * mult * fmult,
                matched_terms: 1,
                weak: false,
                freshness_multiplier: fmult,
            });
        }

        hits.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| a.locator.cmp(&b.locator))
        });
        hits.truncate(limit);
        hits
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal domain search helper taking explicit SEM-09, scope, freshness, and expansion flags"
    )]
    fn query_single_with_options(
        &self,
        query: &str,
        exact: bool,
        min_should_match: Option<usize>,
        repo_filter: Option<&str>,
        reference_days: Option<i64>,
        apply_freshness: bool,
        allow_expansion: bool,
        limit: usize,
    ) -> Vec<SearchHit> {
        let admitted_buf: Option<Vec<bool>> =
            repo_filter.map(|repo| self.locators.iter().map(|loc| loc.repo == repo).collect());
        let mask = match &admitted_buf {
            Some(buf) => DocMask::new(buf),
            None => DocMask::all(),
        };

        let mut hits = if exact {
            self.index.exact(query, usize::MAX, mask)
        } else {
            let floor = min_should_match.unwrap_or_else(|| default_min_should_match(query));
            self.index.search_with_config(
                query,
                floor,
                usize::MAX,
                mask,
                self.stemming,
                &self.synonyms,
                allow_expansion,
            )
        };

        let rare: Vec<String> = distinct_terms(query)
            .into_iter()
            .filter(|term| {
                let idf = if exact || !allow_expansion {
                    self.index.exact_term_idf(term)
                } else {
                    self.index.term_idf(term)
                };
                idf.is_some_and(|idf| idf >= RARE_IDF)
            })
            .collect();
        let mut mults: Vec<f64> = Vec::with_capacity(hits.len());
        for hit in &mut hits {
            if !rare.is_empty() {
                let stem = file_stem(&self.locators[hit.doc_id].path);
                hit.score *= title_multiplier(title_coverage(&rare, stem));
            }
            let fmult = if apply_freshness {
                self.freshness
                    .get(hit.doc_id)
                    .copied()
                    .unwrap_or_default()
                    .multiplier_as_of_with_policy(reference_days, self.freshness_policy)
            } else {
                1.0
            };
            hit.score *= fmult;
            mults.push(fmult);
        }

        let mut paired: Vec<(Hit, f64)> = hits.into_iter().zip(mults).collect();
        // Always break score ties deterministically by canonical Locator (independent of incremental doc_id order).
        paired.sort_by(|(a, _), (b, _)| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| self.locators[a.doc_id].cmp(&self.locators[b.doc_id]))
        });

        paired
            .into_iter()
            .take(limit)
            .map(|(hit, freshness_multiplier)| SearchHit {
                locator: self.locators[hit.doc_id].clone(),
                score: hit.score,
                matched_terms: hit.matched_terms,
                weak: hit.weak(),
                freshness_multiplier,
            })
            .collect()
    }
}
