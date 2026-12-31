//! 5-field BM25F scoring, sparse-field normalization, body proximity,
//! type-aware freshness decay, literal `grep_text`, and slice-safe excerpt windows
//! (0 I/O, 0 `unsafe`, Miri-clean).

use std::collections::HashMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tb_contracts::{FxHashMap, fx_hash_map, fx_hash_map_with_capacity};
use tb_syntax::tokenize;

use crate::posting::{DocSlot, PositionCursor, Posting, PostingBlock, min_gap};
use crate::{FreshnessMeta, FreshnessPolicy, SynonymTable, negation, parse_iso_epoch_days, stem};

/// Weight multiplier for conservative stem-sibling matches (strictly below exact `1.0`).
pub const STEM_WEIGHT: f64 = 0.85;

/// Cap on live stem-sibling vocabulary terms scanned per query slot.
pub(crate) const MAX_STEM_SIBLINGS: usize = 32;

/// BM25 term-frequency saturation.
const K1: f64 = 1.2;

/// BM25 length-normalisation strength.
const B: f64 = 0.75;

/// How much a document's term coverage lifts its BM25 sum.
const COVERAGE: f64 = 0.6;

/// How much a note's title lifts it after ranking when it states the query's rare terms.
const TITLE_COVERAGE: f64 = 1.0;

/// How much two query terms stated near each other in the body lift a document's score.
const PROXIMITY: f64 = 0.3;

/// Maximum token distance between two query terms in the body that counts as near.
const PROXIMITY_WINDOW: u32 = 5;

/// Body field index whose positions the adjacency pass reads.
const PROXIMITY_FIELD: usize = 0;

/// IDF threshold at which a matched term counts as rare rather than common.
pub const RARE_IDF: f64 = 2.0;

/// Default character width for a search match excerpt.
pub const EXCERPT_CHARS: usize = 240;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Hit {
    pub doc_id: usize,
    pub score: f64,
    pub matched_terms: usize,
    pub best_idf: f64,
}

impl Hit {
    #[must_use]
    pub fn weak(&self) -> bool {
        self.best_idf < RARE_IDF
    }
}

fn closeness<const N: usize>(
    left_tf: &[u16; N],
    mut left: PositionCursor<'_>,
    right_tf: &[u16; N],
    mut right: PositionCursor<'_>,
) -> f64 {
    let left_count = u32::from(left_tf.get(PROXIMITY_FIELD).copied().unwrap_or(0));
    let right_count = u32::from(right_tf.get(PROXIMITY_FIELD).copied().unwrap_or(0));
    if left_count == 0 || right_count == 0 {
        return 0.0;
    }
    debug_assert_eq!(PROXIMITY_FIELD, 0, "the cursor starts at field 0");
    left.begin(left_count);
    right.begin(right_count);
    min_gap(&mut left, &mut right)
        .filter(|gap| *gap <= PROXIMITY_WINDOW)
        .map_or(0.0, |gap| {
            1.0 - f64::from(gap.saturating_sub(1)) / f64::from(PROXIMITY_WINDOW)
        })
}

#[derive(Default)]
struct Accumulator {
    score: f64,
    matched: usize,
    closeness: f64,
    best_idf: f64,
}

#[derive(Clone, Copy)]
pub struct DocMask<'a> {
    admitted: Option<&'a [bool]>,
}

impl<'a> DocMask<'a> {
    #[must_use]
    pub const fn all() -> Self {
        Self { admitted: None }
    }

    #[must_use]
    pub const fn new(admitted: &'a [bool]) -> Self {
        Self {
            admitted: Some(admitted),
        }
    }

    fn admits(&self, doc: u32) -> bool {
        match self.admitted {
            None => true,
            Some(admitted) => admitted.get(doc as usize).copied().unwrap_or(false),
        }
    }
}

type StemBucket = Arc<[(Arc<str>, u32)]>;
type StemIndex = Arc<HashMap<Arc<str>, StemBucket>>;

#[derive(Debug, Clone)]
pub struct Bm25Index<const N: usize> {
    weights: [f64; N],
    term_ids: Arc<HashMap<Arc<str>, u32>>,
    /// Canonical-term-sorted `(term, term_id)` buckets per stem so sibling selection is
    /// strictly independent of document/incremental arrival order (Rule #15 / Rule #40).
    /// Both the outer map and each stem bucket are `Arc`-shared for copy-on-write incremental
    /// snapshot clones without per-stem heap allocations.
    stem_to_terms: StemIndex,
    postings: Vec<Arc<PostingBlock<N>>>,
    docs: Vec<DocSlot<N>>,
    pub(crate) doc_terms: Vec<Arc<[u32]>>,
    total_len: [u64; N],
    non_empty_docs: [usize; N],
    live_docs: usize,
}

impl<const N: usize> Bm25Index<N> {
    #[must_use]
    pub fn new(weights: [f64; N]) -> Self {
        let sanitized = std::array::from_fn(|i| {
            if weights[i].is_finite() && weights[i] >= 0.0 {
                weights[i]
            } else {
                0.0
            }
        });
        Self {
            weights: sanitized,
            term_ids: Arc::new(HashMap::new()),
            stem_to_terms: Arc::new(HashMap::new()),
            postings: Vec::new(),
            docs: Vec::new(),
            doc_terms: Vec::new(),
            total_len: [0; N],
            non_empty_docs: [0; N],
            live_docs: 0,
        }
    }

    pub fn from_docs_with<'a>(
        weights: [f64; N],
        docs: impl IntoIterator<Item = (usize, [&'a str; N])>,
    ) -> Self {
        let mut index = Self::new(weights);
        for (doc_id, fields) in docs {
            index.add(doc_id, fields);
        }
        index
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.live_docs
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.live_docs == 0
    }

    pub(crate) fn is_doc_alive(&self, doc_id: usize) -> bool {
        self.docs.get(doc_id).is_some_and(|slot| slot.alive)
    }

    pub(crate) fn for_each_live_field0_term<'a, T>(
        &'a self,
        mut map_doc: impl FnMut(usize, u16) -> T,
        mut visit: impl FnMut(&'a str, &[T]),
    ) {
        let mut buf: Vec<T> = Vec::new();
        for (term, &term_id) in self.term_ids.iter() {
            buf.clear();
            let block = &self.postings[term_id as usize];
            buf.extend(
                block
                    .postings()
                    .filter(|p| p.tf[0] > 0 && self.is_doc_alive(p.doc as usize))
                    .map(|p| map_doc(p.doc as usize, p.tf[0])),
            );
            if !buf.is_empty() {
                visit(term.as_ref(), &buf);
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn term_posting_count(&self, term: &str) -> Option<usize> {
        self.term_ids
            .get(term)
            .map(|&id| self.postings[id as usize].posting_count())
    }

    #[cfg(test)]
    pub(crate) fn stem_shares_term_arc(&self, term: &str, stem: &str) -> bool {
        self.term_ids
            .get_key_value(term)
            .zip(self.stem_to_terms.get(stem))
            .is_some_and(|((ta, &tid), b)| {
                b.iter().any(|(ba, id)| *id == tid && Arc::ptr_eq(ta, ba))
            })
    }

    #[cfg(test)]
    pub(crate) fn posting_block_ptr_eq(&self, other: &Self, term: &str) -> bool {
        self.term_ids
            .get(term)
            .zip(other.term_ids.get(term))
            .is_some_and(|(&a, &b)| {
                Arc::ptr_eq(&self.postings[a as usize], &other.postings[b as usize])
            })
    }

    #[cfg(test)]
    pub(crate) fn vocab_arcs_shared(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.term_ids, &other.term_ids)
            && Arc::ptr_eq(&self.stem_to_terms, &other.stem_to_terms)
    }

    pub fn add(&mut self, doc_id: usize, fields: [&str; N]) {
        assert!(
            doc_id <= u32::MAX as usize,
            "document id {doc_id} does not fit u32"
        );
        self.remove(doc_id);
        if doc_id >= self.docs.len() {
            self.docs.resize(doc_id + 1, DocSlot::empty());
            let empty_terms: Arc<[u32]> = Arc::from([]);
            self.doc_terms.resize(doc_id + 1, empty_terms);
        }

        let mut counts: FxHashMap<u32, [u32; N]> = fx_hash_map();
        let mut positions: FxHashMap<u32, [Vec<u32>; N]> = fx_hash_map();
        let mut lens = [0u32; N];
        for (field, text) in fields.iter().enumerate() {
            for (at, tok) in tokenize(text).into_iter().enumerate() {
                let term_id = self.intern(&tok.term);
                lens[field] = lens[field].saturating_add(1);
                counts.entry(term_id).or_insert([0; N])[field] += 1;
                positions
                    .entry(term_id)
                    .or_insert_with(|| std::array::from_fn(|_| Vec::new()))[field]
                    .push(u32::try_from(at).unwrap_or(u32::MAX));
            }
        }

        let doc = u32::try_from(doc_id).unwrap_or(u32::MAX);
        for (term_id, tf) in &counts {
            let tf = std::array::from_fn(|field| u16::try_from(tf[field]).unwrap_or(u16::MAX));
            if let Some(term_positions) = positions.get(term_id) {
                Arc::make_mut(&mut self.postings[*term_id as usize]).insert(
                    doc,
                    tf,
                    term_positions,
                );
            }
        }
        self.doc_terms[doc_id] = counts.into_keys().collect();
        self.docs[doc_id] = DocSlot { lens, alive: true };
        for (field, length) in lens.iter().enumerate() {
            self.total_len[field] += u64::from(*length);
            if *length > 0 {
                self.non_empty_docs[field] += 1;
            }
        }
        self.live_docs += 1;
    }

    pub fn remove(&mut self, doc_id: usize) {
        let Some(slot) = self.docs.get(doc_id) else {
            return;
        };
        if !slot.alive {
            return;
        }
        let lens = slot.lens;
        self.docs[doc_id].alive = false;
        self.docs[doc_id].lens = [0; N];

        let doc = u32::try_from(doc_id).unwrap_or(u32::MAX);
        let prev_terms = std::mem::replace(&mut self.doc_terms[doc_id], Arc::from([]));
        for &term_id in prev_terms.iter() {
            Arc::make_mut(&mut self.postings[term_id as usize]).remove(doc);
        }
        for (field, length) in lens.iter().enumerate() {
            self.total_len[field] -= u64::from(*length);
            if *length > 0 {
                self.non_empty_docs[field] -= 1;
            }
        }
        self.live_docs -= 1;
    }

    #[must_use]
    pub fn search(
        &self,
        query: &str,
        min_should_match: usize,
        limit: usize,
        mask: DocMask<'_>,
    ) -> Vec<Hit> {
        self.search_with_config(
            query,
            min_should_match,
            limit,
            mask,
            true,
            &SynonymTable::empty(),
            true,
        )
    }

    /// Dual-lookup BM25 search with exact (`1.0`) > stem (`0.85`) > declarative synonym
    /// (`synonym_weight`, default `0.45`) per-slot max-scoring and strict `DocMask` isolation.
    #[must_use]
    #[expect(
        clippy::too_many_arguments,
        reason = "pure-domain BM25 scorer receiving explicit query, mask, stemming, synonym table, and expansion controls"
    )]
    pub fn search_with_config(
        &self,
        query: &str,
        min_should_match: usize,
        limit: usize,
        mask: DocMask<'_>,
        stemming: bool,
        synonyms: &SynonymTable,
        allow_expansion: bool,
    ) -> Vec<Hit> {
        if limit == 0 {
            return Vec::new();
        }
        let raw_tokens: Vec<String> = tokenize(query).into_iter().map(|t| t.term).collect();
        if raw_tokens.is_empty() {
            return Vec::new();
        }
        let mut distinct: Vec<String> = Vec::with_capacity(raw_tokens.len());
        let mut raw_to_slot: Vec<usize> = Vec::with_capacity(raw_tokens.len());
        for tok in &raw_tokens {
            if let Some(pos) = distinct.iter().position(|existing| existing == tok) {
                raw_to_slot.push(pos);
            } else {
                let idx = distinct.len();
                distinct.push(tok.clone());
                raw_to_slot.push(idx);
            }
        }
        let distinct_terms = distinct.len();
        let required = min_should_match.min(distinct_terms);
        let average = self.average_lengths();

        let mut slot_best: Vec<FxHashMap<u32, (f64, f64)>> =
            (0..distinct_terms).map(|_| fx_hash_map()).collect();
        let mut primary_term_ids: Vec<u32> = Vec::with_capacity(distinct_terms);

        let score_term_into =
            |term_id: u32, match_weight: f64, target: &mut FxHashMap<u32, (f64, f64)>| {
                let postings = &self.postings[term_id as usize];
                let count = postings.posting_count();
                if count == 0 {
                    return;
                }
                let idf = self.idf(count);
                let eff_idf = idf * match_weight;
                let weight: [f64; N] =
                    std::array::from_fn(|field| self.weights[field] * idf * match_weight);
                for posting in postings.postings() {
                    if !mask.admits(posting.doc) {
                        continue;
                    }
                    let slot = &self.docs[posting.doc as usize];
                    let mut score = 0.0;
                    for (field, &tf) in posting.tf.iter().enumerate() {
                        if tf == 0 || weight[field] == 0.0 {
                            continue;
                        }
                        score += weight[field]
                            * tf_component(u32::from(tf), slot.lens[field], average[field]);
                    }
                    if score <= 0.0 {
                        continue;
                    }
                    target
                        .entry(posting.doc)
                        .and_modify(|(best_score, best_idf)| {
                            if score > *best_score {
                                *best_score = score;
                            }
                            if eff_idf > *best_idf {
                                *best_idf = eff_idf;
                            }
                        })
                        .or_insert((score, eff_idf));
                }
            };

        // Pass A: Exact (1.0) + stem siblings (0.85, no exact-shadowing) or legacy word_forms when
        // stemming is disabled.
        for (slot_idx, term) in distinct.iter().enumerate() {
            let exact_id = self
                .term_ids
                .get(term.as_str())
                .copied()
                .filter(|&id| self.posting_block_admits_any(id, mask));
            if let Some(id) = exact_id {
                if !primary_term_ids.contains(&id) {
                    primary_term_ids.push(id);
                }
                score_term_into(id, 1.0, &mut slot_best[slot_idx]);
            }

            if allow_expansion {
                if stemming {
                    if let Some(sk) = stem::stem_key(term)
                        && let Some(siblings) = self.stem_to_terms.get(sk.as_str())
                    {
                        let mut taken = 0usize;
                        for &(_, sib_id) in siblings.iter() {
                            if Some(sib_id) == exact_id
                                || !self.posting_block_admits_any(sib_id, mask)
                            {
                                continue;
                            }
                            score_term_into(sib_id, STEM_WEIGHT, &mut slot_best[slot_idx]);
                            taken += 1;
                            if taken >= MAX_STEM_SIBLINGS {
                                break;
                            }
                        }
                    }
                } else if exact_id.is_none()
                    && !negation::is_negation_token(term)
                    && let Some(fallback_id) = word_forms(term)
                        .iter()
                        .filter(|form| !negation::is_negation_token(form))
                        .find_map(|form| {
                            self.term_ids
                                .get(form.as_str())
                                .copied()
                                .filter(|&id| self.posting_block_admits_any(id, mask))
                        })
                {
                    if !primary_term_ids.contains(&fallback_id) {
                        primary_term_ids.push(fallback_id);
                    }
                    score_term_into(fallback_id, 1.0, &mut slot_best[slot_idx]);
                }
            }
        }

        // Pass B: Declarative synonym expansion (strictly bypassed when !allow_expansion).
        if allow_expansion && !synonyms.is_empty() {
            let syn_weight = synonyms.weight();
            let expanded = synonyms.expand_query(&raw_tokens, stemming);
            for exp in expanded {
                let mut covered_slots: Vec<usize> = Vec::new();
                for &slot_idx in &raw_to_slot[exp.slot_start..exp.slot_end] {
                    if !covered_slots.contains(&slot_idx) {
                        covered_slots.push(slot_idx);
                    }
                }
                if covered_slots.is_empty() {
                    continue;
                }

                // Deduplicate peer tokens while pairing exact + stemmed forms.
                let mut peer_tokens: Vec<(&str, &str)> = Vec::with_capacity(exp.exact_tokens.len());
                for (exact_t, stem_t) in exp.exact_tokens.iter().zip(exp.stemmed_tokens.iter()) {
                    if !peer_tokens.iter().any(|(e, _)| *e == exact_t.as_str()) {
                        peer_tokens.push((exact_t.as_str(), stem_t.as_str()));
                    }
                }
                if peer_tokens.is_empty() {
                    continue;
                }

                // Multi-word peer phrases require ALL distinct peer tokens to match in the doc.
                let mut per_peer_maps: Vec<FxHashMap<u32, (f64, f64)>> =
                    Vec::with_capacity(peer_tokens.len());
                let mut phrase_possible = true;
                for (peer_exact, peer_stem) in &peer_tokens {
                    let mut map: FxHashMap<u32, (f64, f64)> = fx_hash_map();
                    let exact_id = self
                        .term_ids
                        .get(*peer_exact)
                        .copied()
                        .filter(|&id| self.postings[id as usize].posting_count() > 0);
                    if let Some(id) = exact_id {
                        score_term_into(id, syn_weight, &mut map);
                    }
                    if stemming && let Some(siblings) = self.stem_to_terms.get(*peer_stem) {
                        let stem_syn_weight = STEM_WEIGHT * syn_weight;
                        let mut taken = 0usize;
                        for &(_, sib_id) in siblings.iter() {
                            if Some(sib_id) == exact_id
                                || !self.posting_block_admits_any(sib_id, mask)
                            {
                                continue;
                            }
                            score_term_into(sib_id, stem_syn_weight, &mut map);
                            taken += 1;
                            if taken >= MAX_STEM_SIBLINGS {
                                break;
                            }
                        }
                    }
                    if map.is_empty() {
                        phrase_possible = false;
                        break;
                    }
                    per_peer_maps.push(map);
                }
                if !phrase_possible {
                    continue;
                }

                // Intersect starting from the smallest peer posting map.
                let smallest_idx = per_peer_maps
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, m)| m.len())
                    .map(|(i, _)| i)
                    .unwrap_or(0);
                let peer_count = per_peer_maps.len() as f64;
                for (&doc, &(seed_score, seed_idf)) in &per_peer_maps[smallest_idx] {
                    let mut total_score = seed_score;
                    let mut max_idf = seed_idf;
                    let mut all_present = true;
                    for (idx, other_map) in per_peer_maps.iter().enumerate() {
                        if idx == smallest_idx {
                            continue;
                        }
                        if let Some(&(s, idf)) = other_map.get(&doc) {
                            total_score += s;
                            if idf > max_idf {
                                max_idf = idf;
                            }
                        } else {
                            all_present = false;
                            break;
                        }
                    }
                    if !all_present {
                        continue;
                    }
                    // Normalize by peer token count so a multi-word synonym never inflates past
                    // `syn_weight` per covered query slot.
                    let per_slot_score = total_score / peer_count;
                    for &slot_idx in &covered_slots {
                        slot_best[slot_idx]
                            .entry(doc)
                            .and_modify(|(best_score, best_idf)| {
                                if per_slot_score > *best_score {
                                    *best_score = per_slot_score;
                                }
                                if max_idf > *best_idf {
                                    *best_idf = max_idf;
                                }
                            })
                            .or_insert((per_slot_score, max_idf));
                    }
                }
            }
        }

        // Pass C: Fold per-slot maxima into document accumulators (`matched <= distinct_terms`).
        let bound: usize = slot_best.iter().map(HashMap::len).max().unwrap_or(0);
        let mut accumulator: FxHashMap<u32, Accumulator> = fx_hash_map_with_capacity(bound);
        for slot_map in slot_best {
            for (doc, (score, best_idf)) in slot_map {
                let entry = accumulator.entry(doc).or_default();
                entry.score += score;
                entry.matched += 1;
                entry.best_idf = entry.best_idf.max(best_idf);
            }
        }
        if accumulator.is_empty() {
            return Vec::new();
        }

        // Pass D: Body proximity strictly on primary exact query terms when body weight > 0.
        if PROXIMITY > 0.0 && self.weights[PROXIMITY_FIELD] > 0.0 && primary_term_ids.len() > 1 {
            for (at, &left) in primary_term_ids.iter().enumerate() {
                for &right in &primary_term_ids[at + 1..] {
                    self.postings[left as usize].for_each_shared(
                        &self.postings[right as usize],
                        |doc, left_tf, left_positions, right_tf, right_positions| {
                            if !mask.admits(doc) {
                                return;
                            }
                            let near =
                                closeness(&left_tf, left_positions, &right_tf, right_positions);
                            if near > 0.0
                                && let Some(entry) = accumulator.get_mut(&doc)
                            {
                                entry.closeness = entry.closeness.max(near);
                            }
                        },
                    );
                }
            }
        }

        let mut hits: Vec<Hit> = accumulator
            .into_iter()
            .filter(|(_, acc)| acc.matched >= required || acc.best_idf >= RARE_IDF)
            .map(|(doc, acc)| Hit {
                doc_id: doc as usize,
                score: acc.score
                    * (1.0 + COVERAGE * (acc.matched as f64) / (distinct_terms.max(1) as f64))
                    * (1.0 + PROXIMITY * acc.closeness),
                matched_terms: acc.matched,
                best_idf: acc.best_idf,
            })
            .collect();
        sort_hits(&mut hits);
        hits.truncate(limit);
        hits
    }

    #[must_use]
    pub fn exact(&self, needle: &str, limit: usize, mask: DocMask<'_>) -> Vec<Hit> {
        if limit == 0 {
            return Vec::new();
        }
        // SEM-09 strictness: exact mode NEVER folds plurals (`word_forms`), stems, or synonyms.
        let (distinct_terms, term_ids) = self.exact_query_terms(needle);
        if term_ids.is_empty() || term_ids.len() != distinct_terms {
            return Vec::new();
        }

        let terms: Vec<(Vec<Posting<N>>, f64)> = term_ids
            .iter()
            .map(|&term_id| {
                let postings = &self.postings[term_id as usize];
                let decoded: Vec<Posting<N>> = postings
                    .postings()
                    .filter(|posting| mask.admits(posting.doc))
                    .collect();
                (decoded, self.idf(postings.posting_count()))
            })
            .collect();

        let Some((probe, _)) = terms
            .iter()
            .enumerate()
            .min_by_key(|(_, (postings, _))| postings.len())
        else {
            return Vec::new();
        };

        let mut candidates: Vec<u32> = terms[probe].0.iter().map(|posting| posting.doc).collect();
        for (at, (postings, _)) in terms.iter().enumerate() {
            if at == probe {
                continue;
            }
            candidates.retain(|doc| {
                postings
                    .binary_search_by_key(doc, |posting| posting.doc)
                    .is_ok()
            });
            if candidates.is_empty() {
                return Vec::new();
            }
        }

        let average = self.average_lengths();
        let mut hits = Vec::with_capacity(candidates.len());
        for doc in candidates {
            let slot = &self.docs[doc as usize];
            let mut score = 0.0;
            let mut all_terms_positive = true;
            for (postings, idf) in &terms {
                if let Ok(at) = postings.binary_search_by_key(&doc, |posting| posting.doc) {
                    let posting = postings[at];
                    let mut term_score = 0.0;
                    for (field, &tf) in posting.tf.iter().enumerate() {
                        if tf == 0 || self.weights[field] == 0.0 {
                            continue;
                        }
                        term_score += self.weights[field]
                            * idf
                            * tf_component(u32::from(tf), slot.lens[field], average[field]);
                    }
                    if term_score <= 0.0 {
                        all_terms_positive = false;
                        break;
                    }
                    score += term_score;
                }
            }
            if !all_terms_positive || score <= 0.0 {
                continue;
            }
            hits.push(Hit {
                doc_id: doc as usize,
                score,
                matched_terms: terms.len(),
                best_idf: terms.iter().map(|(_, idf)| *idf).fold(0.0, f64::max),
            });
        }
        sort_hits(&mut hits);
        hits.truncate(limit);
        hits
    }

    #[must_use]
    pub fn term_idf(&self, term: &str) -> Option<f64> {
        let id = self.resolve_term(term)?;
        Some(self.idf(self.postings[id as usize].posting_count()))
    }

    #[must_use]
    pub fn exact_term_idf(&self, term: &str) -> Option<f64> {
        let id = self.resolve_exact_term(term)?;
        Some(self.idf(self.postings[id as usize].posting_count()))
    }

    fn posting_block_admits_any(&self, term_id: u32, mask: DocMask<'_>) -> bool {
        let block = &self.postings[term_id as usize];
        if block.posting_count() == 0 {
            return false;
        }
        if mask.admitted.is_none() && self.weights.iter().all(|&w| w > 0.0) {
            return true;
        }
        block.postings().any(|p| {
            mask.admits(p.doc)
                && p.tf
                    .iter()
                    .enumerate()
                    .any(|(field, &tf)| tf > 0 && self.weights[field] > 0.0)
        })
    }

    fn intern(&mut self, term: &str) -> u32 {
        if let Some(&term_id) = self.term_ids.get(term) {
            return term_id;
        }
        let term_id = u32::try_from(self.postings.len()).expect("term id space exhausted");
        let term_arc: Arc<str> = Arc::from(term);
        Arc::make_mut(&mut self.term_ids).insert(Arc::clone(&term_arc), term_id);
        self.postings.push(Arc::new(PostingBlock::new()));
        if let Some(sk) = stem::stem_key(term) {
            let stems = Arc::make_mut(&mut self.stem_to_terms);
            let bucket_arc = if let Some(existing) = stems.get_mut(sk.as_str()) {
                existing
            } else {
                let stem_arc: Arc<str> = if sk.as_str() == term {
                    Arc::clone(&term_arc)
                } else {
                    Arc::from(sk)
                };
                stems.entry(stem_arc).or_insert_with(|| Arc::from([]))
            };
            if let Err(pos) =
                bucket_arc.binary_search_by(|(existing, _)| existing.as_ref().cmp(term))
            {
                let mut next = Vec::with_capacity(bucket_arc.len() + 1);
                next.extend_from_slice(&bucket_arc[..pos]);
                next.push((term_arc, term_id));
                next.extend_from_slice(&bucket_arc[pos..]);
                *bucket_arc = Arc::from(next);
            }
        }
        term_id
    }

    fn exact_query_terms(&self, query: &str) -> (usize, Vec<u32>) {
        let distinct = distinct_terms(query);
        let mut ids: Vec<u32> = Vec::with_capacity(distinct.len());
        for term in &distinct {
            let Some(id) = self.resolve_exact_term(term) else {
                continue;
            };
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        (distinct.len(), ids)
    }

    fn resolve_exact_term(&self, term: &str) -> Option<u32> {
        self.term_ids
            .get(term)
            .copied()
            .filter(|&id| self.postings[id as usize].posting_count() > 0)
    }

    fn resolve_term(&self, term: &str) -> Option<u32> {
        let live = |id: u32| self.postings[id as usize].posting_count() > 0;
        if let Some(&id) = self.term_ids.get(term)
            && live(id)
        {
            return Some(id);
        }
        if negation::is_negation_token(term) {
            return None;
        }
        word_forms(term)
            .iter()
            .filter(|form| !negation::is_negation_token(form))
            .find_map(|form| {
                self.term_ids
                    .get(form.as_str())
                    .filter(|&id| live(*id))
                    .copied()
            })
    }

    fn average_lengths(&self) -> [f64; N] {
        // Normalize each field against the count of documents that actually populate it so
        // sparse optional fields (e.g. partial enrichment on 1% of notes) are not penalized
        // by a near-zero corpus-wide average length.
        std::array::from_fn(|field| {
            let docs = self.non_empty_docs[field].max(1) as f64;
            self.total_len[field] as f64 / docs
        })
    }

    fn idf(&self, document_frequency: usize) -> f64 {
        let documents = self.live_docs as f64;
        let frequency = document_frequency as f64;
        (1.0 + (documents - frequency + 0.5) / (frequency + 0.5)).ln()
    }
}

impl FreshnessMeta {
    #[must_use]
    pub fn from_fields(
        status: Option<&str>,
        freshness: Option<&str>,
        doc_type: Option<&str>,
        rel_path: &str,
        date_str: Option<&str>,
    ) -> Self {
        let explicit_freshness = freshness.map(|s| s.trim().to_ascii_lowercase());
        let freshness_state_mult = match explicit_freshness.as_deref() {
            Some("stale") => 0.3,
            Some("aging") => 0.7,
            _ => 1.0,
        };
        let status_mult = match status.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("aging" | "draft" | "review") => 0.7_f64,
            Some("stale" | "deprecated") => 0.3_f64,
            Some("superseded" | "archived" | "rejected") => 0.05_f64,
            _ => 1.0_f64,
        }
        .min(freshness_state_mult);

        let is_transient = match explicit_freshness.as_deref() {
            Some("durable" | "evergreen" | "permanent") => false,
            Some("transient" | "ephemeral" | "daily") => true,
            _ => {
                let dtype = doc_type.map(|s| s.trim().to_ascii_lowercase());
                match dtype.as_deref() {
                    Some(
                        "pattern" | "adr" | "decision" | "reference" | "rule" | "architecture"
                        | "concept" | "guide" | "standard" | "skill" | "mcp.skill" | "mcp.tool"
                        | "error-fix",
                    ) => false,
                    Some("inbox" | "session" | "daily" | "log" | "meeting" | "scratch") => true,
                    _ => {
                        let lower_path = rel_path.to_ascii_lowercase();
                        lower_path.starts_with("inbox/")
                            || lower_path.starts_with("sessions/")
                            || lower_path.starts_with("daily/")
                            || lower_path.starts_with("journal/")
                    }
                }
            }
        };

        let doc_epoch_days = date_str.and_then(parse_iso_epoch_days);
        Self {
            status_mult,
            is_transient,
            doc_epoch_days,
        }
    }

    #[must_use]
    pub fn multiplier_as_of(&self, reference_epoch_days: Option<i64>) -> f64 {
        self.multiplier_as_of_with_policy(reference_epoch_days, FreshnessPolicy::default())
    }

    #[must_use]
    pub fn multiplier_as_of_with_policy(
        &self,
        reference_epoch_days: Option<i64>,
        policy: FreshnessPolicy,
    ) -> f64 {
        let policy = policy.sanitized();
        let half_life = policy.transient_half_life_days;
        let floor = policy.min_transient_time_factor;
        let time_factor = if self.is_transient {
            match (reference_epoch_days, self.doc_epoch_days) {
                (Some(ref_d), Some(doc_d)) => {
                    let age = ref_d.saturating_sub(doc_d);
                    if age <= 0 {
                        1.0
                    } else {
                        0.5_f64.powf((age as f64) / half_life).max(floor)
                    }
                }
                _ => 1.0,
            }
        } else {
            1.0
        };
        let status_mult = if self.status_mult.is_finite() {
            self.status_mult
        } else {
            1.0
        };
        (status_mult * time_factor).clamp(0.01, 1.0)
    }
}

/// Literal substring match inside a single document (SEM-09: strictly separate from BM25).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct GrepLineMatch {
    pub line: usize,
    pub column: usize,
    pub snippet: String,
}

fn find_ascii_case_insensitive(haystack: &[u8], needle_lower: &[u8]) -> Option<usize> {
    if needle_lower.is_empty() {
        return None;
    }
    haystack
        .windows(needle_lower.len())
        .position(|w| w.eq_ignore_ascii_case(needle_lower))
}

fn find_line_match_column(
    line: &str,
    needle: &str,
    needle_lower: &str,
    case_sensitive: bool,
) -> Option<usize> {
    if case_sensitive {
        return line.find(needle);
    }
    if needle_lower.is_ascii() && line.is_ascii() {
        return find_ascii_case_insensitive(line.as_bytes(), needle_lower.as_bytes());
    }
    line.to_lowercase().find(needle_lower)
}

/// Literal substring search over a document's text (case-insensitive by default unless `case_sensitive`).
#[must_use]
pub fn grep_text(text: &str, needle: &str, case_sensitive: bool) -> Vec<GrepLineMatch> {
    if needle.is_empty() {
        return Vec::new();
    }
    let needle_lower = if case_sensitive {
        String::new()
    } else {
        needle.to_lowercase()
    };
    let mut out = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        if let Some(column) = find_line_match_column(line, needle, &needle_lower, case_sensitive) {
            out.push(GrepLineMatch {
                line: idx + 1,
                column: column + 1,
                snippet: line.chars().take(EXCERPT_CHARS).collect(),
            });
        }
    }
    out
}

/// Distinct lowercase query terms in first-appearance order.
#[must_use]
pub fn distinct_terms(query: &str) -> Vec<String> {
    let mut terms = Vec::new();
    for tok in tokenize(query) {
        if !terms.contains(&tok.term) {
            terms.push(tok.term);
        }
    }
    terms
}

/// Default minimum-should-match floor: 1..=2 terms require all, 3+ require 2 (with rare-IDF escape).
#[must_use]
pub fn default_min_should_match(query: &str) -> usize {
    let distinct = distinct_terms(query);
    match distinct.len() {
        count if count <= 2 => count,
        _ => 2,
    }
}

/// Word-snapped excerpt window around the first query term in `body`.
#[must_use]
pub fn excerpt(body: &str, terms: &[String], width: usize) -> String {
    if width == 0 || body.is_empty() {
        return String::new();
    }
    let start = window_start(body, terms, width);
    let mut end = start;
    for (taken, (at, ch)) in body[start..].char_indices().enumerate() {
        if taken == width {
            break;
        }
        end = start + at + ch.len_utf8();
    }

    let mut from = start;
    if from > 0
        && !body[..from]
            .chars()
            .next_back()
            .is_some_and(char::is_whitespace)
        && let Some((at, _)) = body[from..end]
            .char_indices()
            .find(|(_, ch)| ch.is_whitespace())
    {
        from += at;
    }
    let mut to = end;
    if to < body.len() && !body[to..].chars().next().is_some_and(char::is_whitespace) {
        match body[from..to]
            .char_indices()
            .rev()
            .find(|(_, ch)| ch.is_whitespace())
        {
            Some((at, _)) => to = from + at,
            None => {
                if let Some((at, _)) = body[to..]
                    .char_indices()
                    .take(width)
                    .find(|(_, ch)| ch.is_whitespace())
                {
                    to += at;
                }
            }
        }
    }
    if to < from {
        to = from;
    }

    let text = body[from..to]
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let mut out = String::with_capacity(text.len() + 8);
    if from > 0 {
        out.push('…');
    }
    out.push_str(&text);
    if to < body.len() {
        out.push('…');
    }
    out
}

fn window_start(body: &str, terms: &[String], width: usize) -> usize {
    let Some(at) = first_term(body, terms) else {
        return 0;
    };
    body[..at]
        .char_indices()
        .rev()
        .nth(width / 3)
        .map_or(0, |(index, _)| index)
}

fn first_term(body: &str, terms: &[String]) -> Option<usize> {
    if terms.is_empty() {
        return None;
    }
    let forms: Vec<String> = terms
        .iter()
        .filter(|term| !negation::is_negation_token(term))
        .flat_map(|term| word_forms(term))
        .filter(|form| !negation::is_negation_token(form))
        .collect();
    let term_stems: Vec<String> = terms
        .iter()
        .filter_map(|term| stem::stem_key(term))
        .collect();
    let stated = |token: &str| {
        if terms.iter().any(|term| term_matches(token, term))
            || forms.iter().any(|form| term_matches(token, form))
        {
            return true;
        }
        if !term_stems.is_empty()
            && let Some(tok_stem) = stem::stem_key(token)
        {
            return term_stems.iter().any(|st| st == &tok_stem);
        }
        false
    };
    let mut start: Option<usize> = None;
    for (at, ch) in body.char_indices() {
        if ch.is_alphanumeric() {
            start.get_or_insert(at);
        } else if let Some(from) = start.take()
            && stated(&body[from..at])
        {
            return Some(from);
        }
    }
    start.filter(|from| stated(&body[*from..]))
}

fn term_matches(token: &str, term: &str) -> bool {
    if token.is_ascii() {
        token.eq_ignore_ascii_case(term)
    } else {
        token.to_lowercase() == term
    }
}

fn word_forms(term: &str) -> Vec<String> {
    let mut forms = Vec::new();
    if term.chars().count() < 4 {
        return forms;
    }
    if let Some(stem) = term.strip_suffix("ies").filter(|stem| stem.len() >= 2) {
        forms.push(format!("{stem}y"));
    }
    if let Some(stem) = term.strip_suffix("es").filter(|stem| stem.len() >= 3) {
        forms.push(stem.to_owned());
    }
    if let Some(stem) = term.strip_suffix('s').filter(|stem| stem.len() >= 3)
        && !stem.ends_with('s')
    {
        forms.push(stem.to_owned());
    }
    if let Some(stem) = term.strip_suffix('y') {
        forms.push(format!("{stem}ies"));
    }
    forms.push(format!("{term}s"));
    forms.push(format!("{term}es"));
    forms
}

fn tf_component(tf: u32, field_length: u32, average_length: f64) -> f64 {
    let tf = f64::from(tf);
    let average = if average_length > 0.0 {
        average_length
    } else {
        1.0
    };
    let normalisation = 1.0 - B + B * f64::from(field_length) / average;
    tf * (K1 + 1.0) / (tf + K1 * normalisation)
}

fn sort_hits(hits: &mut [Hit]) {
    hits.sort_unstable_by(|left, right| {
        right
            .score
            .total_cmp(&left.score)
            .then(left.doc_id.cmp(&right.doc_id))
    });
}

pub(crate) fn file_stem(rel_path: &str) -> &str {
    let file = rel_path.rsplit('/').next().unwrap_or(rel_path);
    file.strip_suffix(".md").unwrap_or(file)
}

pub(crate) fn title_coverage(rare: &[String], title: &str) -> f64 {
    if rare.is_empty() {
        return 0.0;
    }
    let terms = tokenize(title);
    let matched = rare
        .iter()
        .filter(|term| terms.iter().any(|tok| tok.term == **term))
        .count();
    matched as f64 / rare.len() as f64
}

pub(crate) fn title_multiplier(coverage: f64) -> f64 {
    1.0 + TITLE_COVERAGE * coverage * coverage
}
