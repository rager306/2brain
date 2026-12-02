//! Pure-domain BM25 lexical search + literal grep over in-memory documents (0 I/O, Miri-clean).
//!
//! Architecture:
//! - Delta-varint [`PostingBlock`] with per-field frequencies and positions
//! - Zero-alloc [`PositionCursor`] merge walk for body proximity scoring
//! - Configurable 5-field BM25 (`k1 = 1.2`, `b = 0.75`; default weights: `body 1.0`,
//!   `description 3.0`, `keywords/aliases 2.2`, `search_questions 1.4`, `title 0.0`) with
//!   sparse-field non-empty-doc length normalization so partially populated fields are never penalized
//! - Configurable type-aware [`FreshnessPolicy`] (durable types do not decay; transient types
//!   decay with a configurable half-life)
//! - Coverage bonus (`0.6`), body adjacency proximity (`0.3`, window `5`),
//!   rare-IDF escape (`2.0`), post-ranking rare-term title multiplier (`1.0`),
//!   exact-miss plural/singular `word_forms` fallback, and 240-char word-snapped excerpts
//! - Separated literal `grep_text` (SEM-09: never conflated with conjunctive BM25 search)

use std::collections::HashMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tb_contracts::{FxHashMap, Locator, fx_hash_map, fx_hash_map_with_capacity};
use tb_syntax::tokenize;

pub mod feedback;
#[cfg(feature = "hybrid-rerank")]
pub mod hybrid;
pub mod negation;
pub mod query_class;
pub mod stem;
pub mod synonyms;
pub mod tbvec;

pub use feedback::{
    FeedbackLedger, FeedbackStats, MAX_COMBO_BOOST, MAX_FORCE_INJECT, MAX_KEYWORD_BOOST,
};
pub use negation::{NEGATION_TOKENS, contains_negation_cue, is_negation_token};
pub use query_class::{
    QueryChannelProfile, QueryClass, classify_query, query_channel_profile, split_keyword_soup,
};
pub use stem::{stem_key, stem_token};
pub use synonyms::{
    DEFAULT_SYNONYM_WEIGHT, ExpandedSynonym, MAX_EXPANDED_SYNONYMS_PER_QUERY,
    MAX_SYNONYM_GROUP_TERMS, MAX_SYNONYM_GROUPS, MAX_SYNONYM_PHRASE_TOKENS, SynonymError,
    SynonymTable,
};

/// Weight multiplier for conservative stem-sibling matches (strictly below exact `1.0`).
pub const STEM_WEIGHT: f64 = 0.85;

/// Cap on live stem-sibling vocabulary terms scanned per query slot.
const MAX_STEM_SIBLINGS: usize = 32;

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

#[derive(Clone, Copy, Debug)]
struct Posting<const N: usize> {
    doc: u32,
    tf: [u16; N],
}

#[derive(Clone, Debug)]
struct PostingBlock<const N: usize> {
    bytes: Vec<u8>,
}

impl<const N: usize> PostingBlock<N> {
    fn new() -> Self {
        Self { bytes: Vec::new() }
    }

    fn posting_count(&self) -> usize {
        self.header().0
    }

    fn header(&self) -> (usize, u32) {
        if self.bytes.is_empty() {
            return (0, 0);
        }
        let mut at = 0;
        let count = read_varint(&self.bytes, &mut at) as usize;
        let last = read_varint(&self.bytes, &mut at);
        (count, last)
    }

    fn header_len(&self) -> usize {
        if self.bytes.is_empty() {
            return 0;
        }
        let mut at = 0;
        read_varint(&self.bytes, &mut at);
        read_varint(&self.bytes, &mut at);
        at
    }

    fn postings(&self) -> Postings<'_, N> {
        Postings {
            walk: PostingWalk::new(&self.bytes),
        }
    }

    fn for_each_shared(
        &self,
        other: &Self,
        mut visit: impl FnMut(u32, [u16; N], PositionCursor<'_>, [u16; N], PositionCursor<'_>),
    ) {
        let mut left = PostingWalk::<N>::new(&self.bytes);
        let mut right = PostingWalk::<N>::new(&other.bytes);
        let mut left_entry = left.next_entry();
        let mut right_entry = right.next_entry();
        while let (Some((left_doc, left_tf, left_at)), Some((right_doc, right_tf, right_at))) =
            (left_entry, right_entry)
        {
            match left_doc.cmp(&right_doc) {
                std::cmp::Ordering::Less => left_entry = left.next_entry(),
                std::cmp::Ordering::Greater => right_entry = right.next_entry(),
                std::cmp::Ordering::Equal => {
                    visit(
                        left_doc,
                        left_tf,
                        PositionCursor::new(&self.bytes, left_at),
                        right_tf,
                        PositionCursor::new(&other.bytes, right_at),
                    );
                    left_entry = left.next_entry();
                    right_entry = right.next_entry();
                }
            }
        }
    }

    fn insert(&mut self, doc: u32, tf: [u16; N], positions: &[Vec<u32>; N]) {
        let (count, last) = self.header();
        if count == 0 || doc > last {
            self.append(doc, tf, positions);
        } else {
            self.rebuild_insert(doc, tf, positions);
        }
    }

    fn append(&mut self, doc: u32, tf: [u16; N], positions: &[Vec<u32>; N]) {
        let (count, last) = self.header();
        let header_len = self.header_len();
        let mut header = Vec::with_capacity(8);
        put_varint(&mut header, count as u32 + 1);
        put_varint(&mut header, doc);
        if header.len() == header_len {
            self.bytes[..header_len].copy_from_slice(&header);
        } else {
            let mut bytes = Vec::with_capacity(header.len() + self.bytes.len() - header_len);
            bytes.extend_from_slice(&header);
            bytes.extend_from_slice(&self.bytes[header_len..]);
            self.bytes = bytes;
        }
        self.bytes
            .reserve_exact(posting_len(last, doc, &tf, positions));
        write_posting(&mut self.bytes, last, doc, &tf, positions);
    }

    fn rebuild_insert(&mut self, doc: u32, tf: [u16; N], positions: &[Vec<u32>; N]) {
        let (count, last) = self.header();
        let mut bytes = Vec::with_capacity(self.bytes.len() + 8);
        put_varint(&mut bytes, count as u32 + 1);
        put_varint(&mut bytes, last.max(doc));
        let mut prev = 0;
        let mut placed = false;
        let mut decoded: [Vec<u32>; N] = std::array::from_fn(|_| Vec::new());
        let mut walk: PostingWalk<'_, N> = PostingWalk::new(&self.bytes);
        while let Some(posting) = walk.next_posting(Some(&mut decoded)) {
            debug_assert!(
                posting.doc != doc,
                "a document is removed before it is added"
            );
            if !placed && posting.doc > doc {
                write_posting(&mut bytes, prev, doc, &tf, positions);
                prev = doc;
                placed = true;
            }
            write_posting(&mut bytes, prev, posting.doc, &posting.tf, &decoded);
            prev = posting.doc;
        }
        if !placed {
            write_posting(&mut bytes, prev, doc, &tf, positions);
        }
        bytes.shrink_to_fit();
        self.bytes = bytes;
    }

    fn remove(&mut self, doc: u32) {
        let (count, _) = self.header();
        if count == 0 {
            return;
        }
        let mut body = Vec::new();
        let mut prev = 0;
        let mut last = 0;
        let mut kept = 0u32;
        let mut decoded: [Vec<u32>; N] = std::array::from_fn(|_| Vec::new());
        let mut walk: PostingWalk<'_, N> = PostingWalk::new(&self.bytes);
        while let Some(posting) = walk.next_posting(Some(&mut decoded)) {
            if posting.doc == doc {
                continue;
            }
            write_posting(&mut body, prev, posting.doc, &posting.tf, &decoded);
            prev = posting.doc;
            last = posting.doc;
            kept += 1;
        }
        if kept == 0 {
            self.bytes = Vec::new();
            return;
        }
        let mut bytes = Vec::with_capacity(body.len() + 8);
        put_varint(&mut bytes, kept);
        put_varint(&mut bytes, last);
        bytes.extend_from_slice(&body);
        bytes.shrink_to_fit();
        self.bytes = bytes;
    }
}

struct Postings<'a, const N: usize> {
    walk: PostingWalk<'a, N>,
}

impl<const N: usize> Iterator for Postings<'_, N> {
    type Item = Posting<N>;

    fn next(&mut self) -> Option<Posting<N>> {
        self.walk.next_posting(None)
    }
}

struct PostingWalk<'a, const N: usize> {
    bytes: &'a [u8],
    at: usize,
    remaining: usize,
    doc: u32,
}

impl<'a, const N: usize> PostingWalk<'a, N> {
    fn new(bytes: &'a [u8]) -> Self {
        if bytes.is_empty() {
            return Self {
                bytes,
                at: 0,
                remaining: 0,
                doc: 0,
            };
        }
        let mut at = 0;
        let count = read_varint(bytes, &mut at) as usize;
        let _last = read_varint(bytes, &mut at);
        Self {
            bytes,
            at,
            remaining: count,
            doc: 0,
        }
    }

    fn next_posting(&mut self, positions: Option<&mut [Vec<u32>; N]>) -> Option<Posting<N>> {
        let (doc, tf, position_at) = self.next_entry()?;
        if let Some(decoded) = positions {
            let mut at = position_at;
            for (field, &frequency) in tf.iter().enumerate() {
                decoded[field].clear();
                let mut position = 0;
                for _ in 0..frequency {
                    position += read_varint(self.bytes, &mut at);
                    decoded[field].push(position);
                }
            }
        }
        Some(Posting { doc, tf })
    }

    fn next_entry(&mut self) -> Option<(u32, [u16; N], usize)> {
        if self.remaining == 0 {
            return None;
        }
        self.remaining -= 1;
        self.doc += read_varint(self.bytes, &mut self.at);
        let tf: [u16; N] = std::array::from_fn(|_| read_varint(self.bytes, &mut self.at) as u16);
        let position_at = self.at;
        for _ in 0..position_count(&tf) {
            skip_varint(self.bytes, &mut self.at);
        }
        Some((self.doc, tf, position_at))
    }
}

struct PositionCursor<'a> {
    bytes: &'a [u8],
    at: usize,
    remaining: u32,
    position: u32,
}

impl<'a> PositionCursor<'a> {
    fn new(bytes: &'a [u8], at: usize) -> Self {
        Self {
            bytes,
            at,
            remaining: 0,
            position: 0,
        }
    }

    fn begin(&mut self, occurrences: u32) {
        self.remaining = occurrences;
        self.position = 0;
    }

    fn next(&mut self) -> Option<u32> {
        if self.remaining == 0 {
            return None;
        }
        self.remaining -= 1;
        self.position += read_varint(self.bytes, &mut self.at);
        Some(self.position)
    }

    fn skip_run(&mut self) {
        while self.next().is_some() {}
    }
}

fn min_gap(left: &mut PositionCursor<'_>, right: &mut PositionCursor<'_>) -> Option<u32> {
    let mut left_at = left.next()?;
    let mut right_at = right.next()?;
    let mut best = u32::MAX;
    loop {
        best = best.min(left_at.abs_diff(right_at));
        if best <= 1 {
            break;
        }
        if left_at <= right_at {
            match left.next() {
                Some(position) => left_at = position,
                None => break,
            }
        } else {
            match right.next() {
                Some(position) => right_at = position,
                None => break,
            }
        }
    }
    left.skip_run();
    right.skip_run();
    Some(best)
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

fn position_count<const N: usize>(tf: &[u16; N]) -> u32 {
    tf.iter().map(|&frequency| u32::from(frequency)).sum()
}

fn put_varint(out: &mut Vec<u8>, mut value: u32) {
    while value >= 0x80 {
        out.push((value as u8) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn skip_varint(bytes: &[u8], at: &mut usize) {
    while bytes[*at] & 0x80 != 0 {
        *at += 1;
    }
    *at += 1;
}

fn read_varint(bytes: &[u8], at: &mut usize) -> u32 {
    let mut value = 0u32;
    let mut shift = 0;
    loop {
        let byte = bytes[*at];
        *at += 1;
        value |= u32::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return value;
        }
        shift += 7;
    }
}

fn varint_len(mut value: u32) -> usize {
    let mut len = 1;
    while value >= 0x80 {
        value >>= 7;
        len += 1;
    }
    len
}

fn write_posting<const N: usize>(
    out: &mut Vec<u8>,
    prev_doc: u32,
    doc: u32,
    tf: &[u16; N],
    positions: &[Vec<u32>; N],
) {
    put_varint(out, doc - prev_doc);
    for &frequency in tf {
        put_varint(out, u32::from(frequency));
    }
    for (field, &frequency) in tf.iter().enumerate() {
        let mut prev_position = 0;
        for &position in positions[field].iter().take(frequency as usize) {
            put_varint(out, position - prev_position);
            prev_position = position;
        }
    }
}

fn posting_len<const N: usize>(
    prev_doc: u32,
    doc: u32,
    tf: &[u16; N],
    positions: &[Vec<u32>; N],
) -> usize {
    let mut len = varint_len(doc - prev_doc);
    for &frequency in tf {
        len += varint_len(u32::from(frequency));
    }
    for (field, &frequency) in tf.iter().enumerate() {
        let mut prev_position = 0;
        for &position in positions[field].iter().take(frequency as usize) {
            len += varint_len(position - prev_position);
            prev_position = position;
        }
    }
    len
}

#[derive(Clone, Copy, Debug)]
struct DocSlot<const N: usize> {
    lens: [u32; N],
    alive: bool,
}

impl<const N: usize> DocSlot<N> {
    fn empty() -> Self {
        Self {
            lens: [0; N],
            alive: false,
        }
    }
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

#[derive(Debug, Clone)]
pub struct Bm25Index<const N: usize> {
    weights: [f64; N],
    term_ids: HashMap<Arc<str>, u32>,
    /// Canonical-term-sorted `(term, term_id)` buckets per stem so sibling selection is
    /// strictly independent of document/incremental arrival order (Rule #15 / Rule #40).
    /// Each `Arc<str>` term is shared with `term_ids` to avoid duplicate vocabulary allocations.
    stem_to_terms: HashMap<Arc<str>, Vec<(Arc<str>, u32)>>,
    postings: Vec<Arc<PostingBlock<N>>>,
    docs: Vec<DocSlot<N>>,
    doc_terms: Vec<Arc<[u32]>>,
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
            term_ids: HashMap::new(),
            stem_to_terms: HashMap::new(),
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
                    .push(at as u32);
            }
        }

        let doc = doc_id as u32;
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

        let doc = doc_id as u32;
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
    #[allow(clippy::too_many_arguments)]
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
                        for &(_, sib_id) in siblings {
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
                        for &(_, sib_id) in siblings {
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
        self.term_ids.insert(Arc::clone(&term_arc), term_id);
        self.postings.push(Arc::new(PostingBlock::new()));
        if let Some(sk) = stem::stem_key(term) {
            let bucket = if let Some(existing) = self.stem_to_terms.get_mut(sk.as_str()) {
                existing
            } else {
                let stem_arc: Arc<str> = if sk.as_str() == term {
                    Arc::clone(&term_arc)
                } else {
                    Arc::from(sk)
                };
                self.stem_to_terms.entry(stem_arc).or_default()
            };
            if let Err(pos) = bucket.binary_search_by(|(existing, _)| existing.as_ref().cmp(term)) {
                bucket.insert(pos, (term_arc, term_id));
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

impl FreshnessMeta {
    #[must_use]
    pub fn from_fields(
        status: Option<&str>,
        freshness: Option<&str>,
        doc_type: Option<&str>,
        rel_path: &str,
        date_str: Option<&str>,
    ) -> Self {
        let status_mult = match status.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("aging" | "draft" | "review") => 0.7,
            Some("stale" | "deprecated") => 0.3,
            Some("superseded" | "archived" | "rejected") => 0.05,
            _ => 1.0,
        };

        let explicit_freshness = freshness.map(|s| s.trim().to_ascii_lowercase());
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

fn parse_iso_ymd_checked(bytes: &[u8]) -> Option<i64> {
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    for &idx in &[0usize, 1, 2, 3, 5, 6, 8, 9] {
        if !bytes[idx].is_ascii_digit() {
            return None;
        }
    }
    let s = std::str::from_utf8(bytes).ok()?;
    let year: i64 = s.get(0..4)?.parse().ok()?;
    let month: u32 = s.get(5..7)?.parse().ok()?;
    let day: u32 = s.get(8..10)?.parse().ok()?;
    if !(1..=12).contains(&month) || day == 0 {
        return None;
    }
    let is_leap = (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0);
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap => 29,
        2 => 28,
        _ => return None,
    };
    if day > max_day {
        return None;
    }
    // Howard Hinnant's civil-to-days algorithm (exact over Gregorian proleptic calendar).
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = (y - era * 400) as u64;
    let m = u64::from(month);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + u64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + (doe as i64) - 719_468)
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
    index: Bm25Index<5>,
    weights: SearchWeights,
    freshness_policy: FreshnessPolicy,
    stemming: bool,
    synonyms: SynonymTable,
    locators: Vec<Locator>,
    body_hashes: Vec<u64>,
    freshness: Vec<FreshnessMeta>,
    locator_to_doc: HashMap<Locator, usize>,
    default_reference_days: Option<i64>,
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
            locators,
            body_hashes,
            freshness,
            locator_to_doc,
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
            self.locator_to_doc.insert(doc.locator.clone(), doc_id);
            self.locators.push(doc.locator);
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
            .is_some_and(|&doc_id| self.index.docs.get(doc_id).is_some_and(|slot| slot.alive))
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
        if !self.index.docs.get(doc_id).is_some_and(|slot| slot.alive) {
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
            Some(&doc_id) if self.index.docs.get(doc_id).is_some_and(|slot| slot.alive) => {
                self.body_hashes.get(doc_id) == Some(&hash)
            }
            _ => body.is_empty(),
        }
    }

    /// Visit every indexed term with at least one live body-field (`field 0`) posting.
    /// Reuses an internal scratch buffer to avoid per-term heap allocations.
    pub fn for_each_body_term<'a>(&'a self, mut visit: impl FnMut(&'a str, &[(&'a Locator, u16)])) {
        let mut buf: Vec<(&'a Locator, u16)> = Vec::new();
        for (term, &term_id) in &self.index.term_ids {
            buf.clear();
            let block = &self.index.postings[term_id as usize];
            if block.posting_count() == 0 {
                continue;
            }
            for posting in block.postings() {
                if posting.tf[0] > 0 {
                    let doc_idx = posting.doc as usize;
                    if self.index.docs.get(doc_idx).is_some_and(|slot| slot.alive) {
                        buf.push((&self.locators[doc_idx], posting.tf[0]));
                    }
                }
            }
            if !buf.is_empty() {
                visit(term.as_ref(), &buf);
            }
        }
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
    #[allow(clippy::too_many_arguments)]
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
            if !self.index.docs.get(doc_id).is_some_and(|s| s.alive) {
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

    #[allow(clippy::too_many_arguments)]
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

/// Literal substring match inside a single document (SEM-09: strictly separate from BM25).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct GrepLineMatch {
    pub line: usize,
    pub column: usize,
    pub snippet: String,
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
        let col = if case_sensitive {
            line.find(needle)
        } else {
            line.to_lowercase().find(&needle_lower)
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

fn file_stem(rel_path: &str) -> &str {
    let file = rel_path.rsplit('/').next().unwrap_or(rel_path);
    file.strip_suffix(".md").unwrap_or(file)
}

fn title_coverage(rare: &[String], title: &str) -> f64 {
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

fn title_multiplier(coverage: f64) -> f64 {
    1.0 + TITLE_COVERAGE * coverage * coverage
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sem09_bm25_finds_split_and_phrase_while_grep_finds_literal_only() {
        let split_body =
            "zqvalpha appears in paragraph one.\n\nParagraph two mentions zqvomega separately.\n";
        let phrase_body = "Exact phrase zqvalpha zqvomega appears together here.\n";

        let l_split = Locator::new("vault", "ops/tck-sem09-split.md").unwrap();
        let l_phrase = Locator::new("vault", "ops/tck-sem09-phrase.md").unwrap();

        let index = SearchIndex::build([
            (l_split.clone(), split_body, ""),
            (l_phrase.clone(), phrase_body, ""),
        ]);

        let hits = index.query("zqvalpha zqvomega", false, None, Some("vault"), 10);
        assert_eq!(hits.len(), 2);
        // Proximity bonus ranks the adjacent phrase above the split note.
        assert_eq!(hits[0].locator, l_phrase);
        assert_eq!(hits[1].locator, l_split);

        assert!(grep_text(split_body, "zqvalpha zqvomega", false).is_empty());
        let g = grep_text(phrase_body, "zqvalpha zqvomega", false);
        assert_eq!(g.len(), 1);
        assert_eq!(g[0].line, 1);
    }

    #[test]
    fn word_forms_and_description_weighting_work() {
        let a = Locator::new("vault", "a.md").unwrap();
        let b = Locator::new("vault", "b.md").unwrap();
        let index = SearchIndex::build([
            (
                a.clone(),
                "Long prose mentioning capsule once among many other filler words here.",
                "",
            ),
            (b.clone(), "Short body.", "Authoritative capsule note"),
        ]);
        let hits = index.query("capsules", false, None, None, 10);
        assert_eq!(hits.len(), 2);
        assert_eq!(
            hits[0].locator, b,
            "description weight 3.0 should outrank body mention"
        );
    }

    #[test]
    fn excerpt_windows_around_first_query_term() {
        let body = "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu nu xi omicron pi rho sigma tau upsilon phi chi psi omega";
        let terms = distinct_terms("lambda");
        let snip = excerpt(body, &terms, 36);
        assert!(snip.contains("lambda"), "excerpt was: {snip}");
        assert!(snip.starts_with('…'));
        assert!(snip.ends_with('…'));
    }

    #[test]
    fn excerpt_never_panics_on_long_punctuation_separated_text() {
        let prefix = "a".repeat(120);
        let suffix = "b".repeat(120);
        let body = format!("{prefix}-needle-{suffix}");
        let terms = distinct_terms("needle");
        let snip = excerpt(&body, &terms, 40);
        assert!(snip.contains("needle"), "excerpt was: {snip}");
    }

    #[test]
    fn incremental_upsert_and_remove_match_full_rebuild() {
        let a = Locator::new("vault", "a.md").unwrap();
        let b = Locator::new("vault", "b.md").unwrap();
        let c = Locator::new("vault", "c.md").unwrap();

        // Insert `b` first and `a` later with identical score to verify Locator tie-breaking parity.
        let mut inc = SearchIndex::build([
            (b.clone(), "graph modularity bridge", "topology"),
            (c.clone(), "old content", "old"),
        ]);
        inc.upsert_document(a.clone(), "quantum lattice mechanics", "notes");
        inc.upsert_document(c.clone(), "quantum lattice mechanics", "notes");
        inc.remove_document(&b);

        let rebuilt = SearchIndex::build([
            (a.clone(), "quantum lattice mechanics", "notes"),
            (c.clone(), "quantum lattice mechanics", "notes"),
        ]);

        assert_eq!(inc.len(), 2);
        assert_eq!(rebuilt.len(), 2);
        assert!(!inc.contains_locator(&b));
        assert!(inc.body_matches(&a, "quantum lattice mechanics"));
        assert!(!inc.body_matches(&a, "mutated body text"));
        assert!(inc.body_matches(&b, ""));
        assert!(!inc.body_matches(&b, "non-empty"));

        for q in ["quantum", "lattice", "modularity", "bridge"] {
            let lhs = inc.query(q, false, None, None, 10);
            let rhs = rebuilt.query(q, false, None, None, 10);
            assert_eq!(lhs.len(), rhs.len(), "query '{q}' len mismatch");
            for (l, r) in lhs.iter().zip(rhs.iter()) {
                assert_eq!(l.locator, r.locator, "query '{q}' locator order mismatch");
                assert_eq!(l.matched_terms, r.matched_terms);
                assert_eq!(l.weak, r.weak);
                assert!(
                    (l.score - r.score).abs() < 1e-12,
                    "query '{q}' score drift: {} vs {}",
                    l.score,
                    r.score
                );
            }
        }
    }

    #[test]
    fn type_aware_freshness_and_enrichment_fields_rank_correctly() {
        assert_eq!(parse_iso_epoch_days("1970-01-01"), Some(0));
        assert_eq!(parse_iso_date_exact("1970-01-01"), Some(0));
        assert_eq!(parse_iso_date_exact("2026-11-28garbage"), None);
        assert_eq!(parse_iso_date_exact("2026-+1-01"), None);
        assert_eq!(
            parse_iso_epoch_days("2026-11-28T12:00:00Z"),
            parse_iso_date_exact("2026-11-28")
        );
        assert_eq!(parse_iso_epoch_days("2026-11-28garbage"), None);
        assert_eq!(parse_iso_epoch_days("2026-02-30"), None);
        assert_eq!(parse_iso_epoch_days("2026-13-01"), None);

        let ref_day = parse_iso_epoch_days("2026-11-28").unwrap();
        let current_durable = Locator::new("vault", "patterns/retry.md").unwrap();
        let superseded_durable = Locator::new("vault", "patterns/retry-old.md").unwrap();
        let aged_transient = Locator::new("vault", "inbox/retry-log.md").unwrap();
        let explicit_durable_inbox = Locator::new("vault", "inbox/backlog.md").unwrap();

        let idx = SearchIndex::build_rich(
            [
                SearchDocInput {
                    locator: current_durable.clone(),
                    body: "Backoff jitter prevents thundering herds.",
                    description: "Retry pattern",
                    keywords: "exponential backoff circuit breaker",
                    search_questions: "how to stop retry storms",
                    freshness: FreshnessMeta::from_fields(
                        Some("current"),
                        None,
                        Some("pattern"),
                        "patterns/retry.md",
                        Some("2025-01-01"),
                    ),
                },
                SearchDocInput {
                    locator: superseded_durable.clone(),
                    body: "Backoff jitter prevents thundering herds.",
                    description: "Retry pattern",
                    keywords: "",
                    search_questions: "",
                    freshness: FreshnessMeta::from_fields(
                        Some("superseded"),
                        None,
                        Some("pattern"),
                        "patterns/retry-old.md",
                        Some("2026-11-27"),
                    ),
                },
                SearchDocInput {
                    locator: aged_transient.clone(),
                    body: "Backoff jitter prevents thundering herds.",
                    description: "Retry pattern",
                    keywords: "",
                    search_questions: "",
                    freshness: FreshnessMeta::from_fields(
                        Some("current"),
                        None,
                        Some("inbox"),
                        "inbox/retry-log.md",
                        Some("2026-03-31"), // ~242 days old (~2 half-lives -> ~0.25)
                    ),
                },
                SearchDocInput {
                    locator: explicit_durable_inbox.clone(),
                    body: "Backoff jitter prevents thundering herds.",
                    description: "Retry pattern",
                    keywords: "",
                    search_questions: "",
                    freshness: FreshnessMeta::from_fields(
                        Some("current"),
                        Some("durable"),
                        Some("extract"),
                        "inbox/backlog.md",
                        Some("2025-01-01"),
                    ),
                },
            ],
            Some(ref_day),
        );

        let hits = idx.query("thundering herds", false, None, None, 10);
        assert_eq!(hits.len(), 4);
        // Durable notes keep 1.0 despite being from 2025; aged transient decays (~0.25); superseded is 0.05.
        let by_loc: HashMap<&Locator, &SearchHit> = hits.iter().map(|h| (&h.locator, h)).collect();
        assert!((by_loc[&current_durable].freshness_multiplier - 1.0).abs() < 1e-12);
        assert!((by_loc[&explicit_durable_inbox].freshness_multiplier - 1.0).abs() < 1e-12);
        assert!(by_loc[&aged_transient].freshness_multiplier < 0.30);
        assert!(by_loc[&aged_transient].freshness_multiplier > 0.20);
        assert!((by_loc[&superseded_durable].freshness_multiplier - 0.05).abs() < 1e-12);
        assert_eq!(hits.last().unwrap().locator, superseded_durable);

        // Enrichment field (field 2) matches paraphrase terms absent from body & description!
        let enrich_hits = idx.query("circuit breaker storms", false, None, None, 5);
        assert_eq!(enrich_hits.len(), 1);
        assert_eq!(enrich_hits[0].locator, current_durable);

        // ignore_freshness=true (apply_freshness=false) restores 1.0 multiplier across all docs.
        let raw_hits = idx.query_with_options(
            "thundering herds",
            false,
            None,
            None,
            Some(ref_day),
            false,
            10,
        );
        assert!(
            raw_hits
                .iter()
                .all(|h| (h.freshness_multiplier - 1.0).abs() < 1e-12)
        );
    }

    #[test]
    fn sparse_optional_enrichment_field_is_not_penalized_by_empty_corpus_docs() {
        let target = Locator::new("vault", "patterns/target.md").unwrap();
        let mut sparse_docs: Vec<(Locator, String, String, String)> = Vec::new();
        sparse_docs.push((
            target.clone(),
            "Generic architecture note body.".to_owned(),
            "Architecture note".to_owned(),
            "anti-accretion governance gate".to_owned(),
        ));
        let filler_count = if cfg!(miri) { 16 } else { 200 };
        for i in 0..filler_count {
            sparse_docs.push((
                Locator::new("vault", format!("filler/doc-{i:03}.md")).unwrap(),
                format!("Unrelated note number {i} discussing ordinary workflows."),
                "Filler note".to_owned(),
                String::new(),
            ));
        }

        let sparse_idx = SearchIndex::build_rich(
            sparse_docs
                .iter()
                .map(|(loc, body, desc, kw)| SearchDocInput {
                    locator: loc.clone(),
                    body: body.as_str(),
                    description: desc.as_str(),
                    keywords: kw.as_str(),
                    search_questions: if loc == &target {
                        "How do you prevent governance accretion in agent repos?"
                    } else {
                        ""
                    },
                    freshness: FreshnessMeta::default(),
                }),
            None,
        );

        let hits = sparse_idx.query("anti-accretion governance", false, None, None, 5);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].locator, target);
        // With sparse-field non-empty-doc avg length, field_len == avg_len (normalisation = 1.0),
        // so the BM25 score stays strong instead of collapsing under an empty-doc penalty.
        assert!(
            hits[0].score > 8.0,
            "sparse enrichment score collapsed to {}",
            hits[0].score
        );

        // Verify separate keywords vs search_questions weights: keywords (2.2) outranks questions (1.4).
        let kw_doc = Locator::new("vault", "kw.md").unwrap();
        let sq_doc = Locator::new("vault", "sq.md").unwrap();
        let field_idx = SearchIndex::build_rich(
            [
                SearchDocInput {
                    locator: kw_doc.clone(),
                    body: "neutral prose",
                    description: "note",
                    keywords: "quorum consensus",
                    search_questions: "",
                    freshness: FreshnessMeta::default(),
                },
                SearchDocInput {
                    locator: sq_doc.clone(),
                    body: "neutral prose",
                    description: "note",
                    keywords: "",
                    search_questions: "quorum consensus",
                    freshness: FreshnessMeta::default(),
                },
            ],
            None,
        );
        let ranked = field_idx.query("quorum consensus", false, None, None, 2);
        assert_eq!(ranked.len(), 2);
        assert_eq!(ranked[0].locator, kw_doc);
        assert!(ranked[0].score > ranked[1].score);

        // Regression: NaN/Inf SearchWeights & FreshnessMeta::status_mult never poison scores,
        // and SearchIndex::set_freshness_policy adjusts transient age decay dynamically.
        let bad_w = SearchWeights {
            body: f64::NAN,
            description: f64::INFINITY,
            keywords: -5.0,
            search_questions: 1.5,
            title: -1.0,
        };
        let mut safe_idx = SearchIndex::build_rich_with_weights(
            [SearchDocInput {
                locator: kw_doc.clone(),
                body: "quorum",
                description: "quorum",
                keywords: "quorum",
                search_questions: "quorum",
                freshness: FreshnessMeta {
                    status_mult: f64::NAN,
                    is_transient: true,
                    doc_epoch_days: Some(100),
                },
            }],
            Some(160),
            bad_w,
        );
        assert_eq!(safe_idx.weights().body, 0.0);
        assert_eq!(safe_idx.weights().description, 0.0);
        assert_eq!(safe_idx.weights().keywords, 0.0);
        assert_eq!(safe_idx.weights().search_questions, 1.5);
        assert_eq!(safe_idx.weights().title, 0.0);
        let h_default = safe_idx.query("quorum", false, None, None, 1);
        assert_eq!(h_default.len(), 1);
        assert!(h_default[0].score.is_finite());
        assert!(h_default[0].freshness_multiplier.is_finite());
        // Shorten half-life from 120d to 30d -> age 60d decays from ~0.707 to 0.25.
        safe_idx.set_freshness_policy(FreshnessPolicy {
            transient_half_life_days: 30.0,
            min_transient_time_factor: 0.1,
        });
        let h_fast = safe_idx.query("quorum", false, None, None, 1);
        assert!((h_fast[0].freshness_multiplier - 0.25).abs() < 1e-6);

        // Regression: incremental sparse-enrichment toggle matches full rebuild bit-for-bit.
        let mut inc_sparse = SearchIndex::build_rich(
            [
                SearchDocInput {
                    locator: kw_doc.clone(),
                    body: "alpha",
                    description: "note",
                    keywords: "",
                    search_questions: "",
                    freshness: FreshnessMeta::default(),
                },
                SearchDocInput {
                    locator: sq_doc.clone(),
                    body: "beta",
                    description: "note",
                    keywords: "",
                    search_questions: "",
                    freshness: FreshnessMeta::default(),
                },
            ],
            None,
        );
        inc_sparse.upsert_rich_document(SearchDocInput {
            locator: kw_doc.clone(),
            body: "alpha",
            description: "note",
            keywords: "quorum consensus",
            search_questions: "how does quorum work",
            freshness: FreshnessMeta::default(),
        });
        let full_sparse = SearchIndex::build_rich(
            [
                SearchDocInput {
                    locator: kw_doc.clone(),
                    body: "alpha",
                    description: "note",
                    keywords: "quorum consensus",
                    search_questions: "how does quorum work",
                    freshness: FreshnessMeta::default(),
                },
                SearchDocInput {
                    locator: sq_doc,
                    body: "beta",
                    description: "note",
                    keywords: "",
                    search_questions: "",
                    freshness: FreshnessMeta::default(),
                },
            ],
            None,
        );
        let inc_h = inc_sparse.query("quorum consensus", false, None, None, 5);
        let full_h = full_sparse.query("quorum consensus", false, None, None, 5);
        assert_eq!(inc_h.len(), 1);
        assert!((inc_h[0].score - full_h[0].score).abs() < 1e-12);
    }

    #[test]
    fn adaptive_keyword_soup_splits_disjuncts_while_exact_stays_conjunctive_and_locator_lifts_exact_path()
     {
        let a = Locator::new("vault", "ops/runbook.md").unwrap();
        let b = Locator::new("vault", "patterns/backoff.md").unwrap();
        let c = Locator::new("vault", "notes/unrelated-runbook-mentions.md").unwrap();
        let idx = SearchIndex::build([
            (a.clone(), "Operational checklist for releases.", "Runbook"),
            (b.clone(), "Exponential backoff with jitter.", "Retry"),
            (
                c.clone(),
                "runbook runbook runbook runbook runbook overview.",
                "Runbook mentions",
            ),
        ]);

        // KeywordSoup OR query returns hits from BOTH branches (conjunctive BM25 would miss).
        let soup = idx.query(
            "checklist OR jitter OR nonexistent_term",
            false,
            None,
            None,
            5,
        );
        let locs: Vec<&Locator> = soup.iter().map(|h| &h.locator).collect();
        assert!(locs.contains(&&a), "must find branch 1");
        assert!(locs.contains(&&b), "must find branch 2");

        // SEM-09 exact mode never splits KeywordSoup.
        let exact = idx.query("checklist OR jitter", true, None, None, 5);
        assert!(exact.is_empty());

        // Locator query lifts exact matching path to #1 even when another doc repeats 'runbook'.
        let loc_hits = idx.query("ops/runbook.md", false, None, None, 5);
        assert!(!loc_hits.is_empty());
        assert_eq!(loc_hits[0].locator, a);

        // Repo-qualified locator query respects repo scoping.
        let repo_loc = idx.query("vault::ops/runbook.md", false, None, Some("vault"), 5);
        assert_eq!(repo_loc[0].locator, a);
        let other_repo = idx.query("other::ops/runbook.md", false, None, Some("vault"), 5);
        assert!(other_repo.iter().all(|h| h.locator.repo == "vault"));

        // Regression (Blocking #5): suffix match in BM25 hits must NEVER suppress exact full path.
        let exact_path = Locator::new("vault", "ops/runbook.md").unwrap();
        let suffix_path = Locator::new("vault", "archive/ops/runbook.md").unwrap();
        let idx2 = SearchIndex::build([
            (
                exact_path.clone(),
                "Minimal checklist without filename token.",
                "Checklist",
            ),
            (
                suffix_path.clone(),
                "runbook ops runbook archive runbook.",
                "Archived copy",
            ),
        ]);
        let res = idx2.query("ops/runbook.md", false, None, None, 5);
        assert_eq!(
            res[0].locator, exact_path,
            "exact path must always outrank suffix match even when body missed BM25"
        );
    }

    #[test]
    fn t3_exact_beats_stem_beats_synonym_and_slot_dedups_inflections() {
        let l_exact = Locator::new("vault", "a-exact.md").unwrap();
        let l_stem = Locator::new("vault", "b-stem.md").unwrap();
        let l_syn = Locator::new("vault", "c-syn.md").unwrap();
        let l_multi = Locator::new("vault", "d-multi-inflect.md").unwrap();

        let synonyms = SynonymTable::from_groups(
            vec![vec!["песочница".into(), "sandbox".into()]],
            DEFAULT_SYNONYM_WEIGHT,
        )
        .unwrap();

        let cfg = SearchConfig {
            synonyms,
            ..SearchConfig::default()
        };
        let idx = SearchIndex::build_rich_with_config(
            [
                SearchDocInput {
                    locator: l_exact.clone(),
                    body: "песочница обеспечивает безопасность выполнения задач",
                    description: "",
                    keywords: "",
                    search_questions: "",
                    freshness: FreshnessMeta::default(),
                },
                SearchDocInput {
                    locator: l_stem.clone(),
                    body: "песочницей обеспечивает безопасность выполнения задач",
                    description: "",
                    keywords: "",
                    search_questions: "",
                    freshness: FreshnessMeta::default(),
                },
                SearchDocInput {
                    locator: l_syn.clone(),
                    body: "sandbox обеспечивает безопасность выполнения задач",
                    description: "",
                    keywords: "",
                    search_questions: "",
                    freshness: FreshnessMeta::default(),
                },
                SearchDocInput {
                    locator: l_multi.clone(),
                    body: "песочнице песочницей песочницы песочницу песочницах",
                    description: "",
                    keywords: "",
                    search_questions: "",
                    freshness: FreshnessMeta::default(),
                },
            ],
            None,
            cfg,
        );

        let hits = idx.query("песочница", false, None, None, 10);
        let by_loc: HashMap<&Locator, &SearchHit> = hits.iter().map(|h| (&h.locator, h)).collect();
        assert_eq!(hits.len(), 4);
        // Exact > Stem > Synonym strictly preserved (no exact-shadowing!).
        assert!(
            by_loc[&l_exact].score > by_loc[&l_stem].score,
            "exact ({}) must beat stem ({})",
            by_loc[&l_exact].score,
            by_loc[&l_stem].score
        );
        assert!(
            by_loc[&l_stem].score > by_loc[&l_syn].score,
            "stem ({}) must beat synonym ({})",
            by_loc[&l_stem].score,
            by_loc[&l_syn].score
        );
        // 5 inflections in l_multi count as matched_terms == 1 (never inflates COVERAGE).
        assert_eq!(by_loc[&l_multi].matched_terms, 1);
        assert_eq!(by_loc[&l_exact].matched_terms, 1);
    }

    #[test]
    fn t4_sem09_exact_locator_symbol_and_stemming_false_bypass_expansion() {
        let l_plural = Locator::new("vault", "plural.md").unwrap();
        let l_stem = Locator::new("vault", "stem.md").unwrap();
        let l_syn = Locator::new("vault", "syn.md").unwrap();
        let l_sym = Locator::new("vault", "sym.md").unwrap();
        let l_sym_stem = Locator::new("vault", "sym-stem.md").unwrap();

        let synonyms = SynonymTable::from_groups(
            vec![
                vec!["capsule".into(), "pod".into()],
                vec!["SearchWeights".into(), "FieldBias".into()],
            ],
            DEFAULT_SYNONYM_WEIGHT,
        )
        .unwrap();

        let mut idx = SearchIndex::build_rich_with_config(
            [
                SearchDocInput {
                    locator: l_plural.clone(),
                    body: "capsule design note",
                    description: "",
                    keywords: "",
                    search_questions: "",
                    freshness: FreshnessMeta::default(),
                },
                SearchDocInput {
                    locator: l_stem.clone(),
                    body: "encapsulating caching behavior",
                    description: "",
                    keywords: "",
                    search_questions: "",
                    freshness: FreshnessMeta::default(),
                },
                SearchDocInput {
                    locator: l_syn.clone(),
                    body: "pod isolation note",
                    description: "",
                    keywords: "",
                    search_questions: "",
                    freshness: FreshnessMeta::default(),
                },
                SearchDocInput {
                    locator: l_sym.clone(),
                    body: "struct SearchWeights fields",
                    description: "",
                    keywords: "",
                    search_questions: "",
                    freshness: FreshnessMeta::default(),
                },
                SearchDocInput {
                    locator: l_sym_stem.clone(),
                    body: "FieldBias weights configuration",
                    description: "",
                    keywords: "",
                    search_questions: "",
                    freshness: FreshnessMeta::default(),
                },
            ],
            None,
            SearchConfig {
                synonyms,
                ..SearchConfig::default()
            },
        );

        // SEM-09: exact == true rejects plurals, stems, AND synonyms!
        assert!(idx.query("capsules", true, None, None, 10).is_empty());
        assert!(idx.query("cache", true, None, None, 10).is_empty());
        assert!(idx.query("pod", true, None, None, 10).len() == 1);
        assert_eq!(idx.query("pod", true, None, None, 10)[0].locator, l_syn);

        // QueryClass::Symbol (`SearchWeights`) bypasses synonyms & stemming.
        let sym_hits = idx.query("SearchWeights", false, None, None, 10);
        assert_eq!(sym_hits.len(), 1);
        assert_eq!(sym_hits[0].locator, l_sym);

        // QueryClass::Locator bypasses synonyms & stemming.
        let loc_hits = idx.query("ops/capsules.md", false, None, None, 10);
        assert!(
            !loc_hits.iter().any(|h| h.locator == l_syn),
            "locator query must never expand synonyms"
        );

        // `stemming: false` matches v0.6.6 behavior (exact-miss word_forms only, no derivational stem).
        idx.set_stemming(false);
        assert!(idx.query("cache", false, None, None, 10).is_empty());
        let plural_hits = idx.query("capsules", false, None, None, 10);
        assert!(plural_hits.iter().any(|h| h.locator == l_plural));
    }

    #[test]
    fn t5_multiword_synonym_requires_all_peer_tokens_and_credits_covered_slots() {
        let l_en = Locator::new("vault", "quantum-walk.md").unwrap();
        let l_partial = Locator::new("vault", "walk-only.md").unwrap();
        let synonyms = SynonymTable::from_groups(
            vec![vec!["quantum walk".into(), "квантовое блуждание".into()]],
            DEFAULT_SYNONYM_WEIGHT,
        )
        .unwrap();

        let idx = SearchIndex::build_rich_with_config(
            [
                SearchDocInput {
                    locator: l_en.clone(),
                    body: "Discrete quantum walk on graphs converges quadratically.",
                    description: "",
                    keywords: "",
                    search_questions: "",
                    freshness: FreshnessMeta::default(),
                },
                SearchDocInput {
                    locator: l_partial.clone(),
                    body: "A simple random walk on trees.",
                    description: "",
                    keywords: "",
                    search_questions: "",
                    freshness: FreshnessMeta::default(),
                },
            ],
            None,
            SearchConfig {
                synonyms,
                ..SearchConfig::default()
            },
        );

        // Inflected RU query fires multi-word EN peer and credits both query slots (matched_terms == 2).
        let hits = idx.query("квантового блуждания", false, None, None, 10);
        assert_eq!(hits.len(), 1, "partial single-word doc must NOT match");
        assert_eq!(hits[0].locator, l_en);
        assert_eq!(hits[0].matched_terms, 2);
    }

    #[test]
    fn t6_incremental_upsert_remove_compaction_parity_and_docmask_isolation() {
        let pub_a = Locator::new("public", "a.md").unwrap();
        let pub_b = Locator::new("public", "b.md").unwrap();
        let pub_old = Locator::new("public", "old.md").unwrap();
        let secret = Locator::new("secret", "hidden.md").unwrap();

        let synonyms = SynonymTable::from_groups(
            vec![vec!["песочница".into(), "sandbox".into()]],
            DEFAULT_SYNONYM_WEIGHT,
        )
        .unwrap();
        let cfg = SearchConfig {
            synonyms,
            ..SearchConfig::default()
        };

        let mut inc = SearchIndex::build_rich_with_config(
            [
                SearchDocInput {
                    locator: pub_old.clone(),
                    body: "старая песочницей заметка",
                    description: "",
                    keywords: "",
                    search_questions: "",
                    freshness: FreshnessMeta::default(),
                },
                SearchDocInput {
                    locator: secret.clone(),
                    body: "sandboxed песочницей secret note",
                    description: "",
                    keywords: "",
                    search_questions: "",
                    freshness: FreshnessMeta::default(),
                },
            ],
            None,
            cfg.clone(),
        );
        inc.upsert_rich_document(SearchDocInput {
            locator: pub_a.clone(),
            body: "изоляция в песочнице для агентов",
            description: "",
            keywords: "",
            search_questions: "",
            freshness: FreshnessMeta::default(),
        });
        inc.upsert_rich_document(SearchDocInput {
            locator: pub_b.clone(),
            body: "agent sandboxing isolation guide",
            description: "",
            keywords: "",
            search_questions: "",
            freshness: FreshnessMeta::default(),
        });
        inc.remove_document(&pub_old);

        let rebuilt = SearchIndex::build_rich_with_config(
            [
                SearchDocInput {
                    locator: pub_a.clone(),
                    body: "изоляция в песочнице для агентов",
                    description: "",
                    keywords: "",
                    search_questions: "",
                    freshness: FreshnessMeta::default(),
                },
                SearchDocInput {
                    locator: pub_b.clone(),
                    body: "agent sandboxing isolation guide",
                    description: "",
                    keywords: "",
                    search_questions: "",
                    freshness: FreshnessMeta::default(),
                },
                SearchDocInput {
                    locator: secret.clone(),
                    body: "sandboxed песочницей secret note",
                    description: "",
                    keywords: "",
                    search_questions: "",
                    freshness: FreshnessMeta::default(),
                },
            ],
            None,
            cfg,
        );

        for q in ["песочница", "sandbox", "изоляция"] {
            let lhs = inc.query(q, false, None, Some("public"), 10);
            let rhs = rebuilt.query(q, false, None, Some("public"), 10);
            assert_eq!(lhs.len(), rhs.len(), "query '{q}' len mismatch");
            assert!(
                lhs.iter().all(|h| h.locator.repo == "public"),
                "Rule #18 DocMask must strictly isolate stemmed & synonym hits"
            );
            for (l, r) in lhs.iter().zip(rhs.iter()) {
                assert_eq!(l.locator, r.locator);
                assert_eq!(l.matched_terms, r.matched_terms);
                assert!(
                    (l.score - r.score).abs() < 1e-12,
                    "query '{q}' incremental drift: {} vs {}",
                    l.score,
                    r.score
                );
            }
        }
    }

    #[test]
    fn b1_max_stem_siblings_enforces_docmask_before_cap_and_canonical_term_order() {
        // 40 distinct RU surface forms all collapsing to stem `квантов` inside revoked repo
        // `"aaa_secret"` (which sorts alphabetically before `"public"`).
        const REVOKED_FORMS: &[&str] = &[
            "квантова",
            "квантову",
            "квантовы",
            "квантови",
            "квантово",
            "квантове",
            "квантовя",
            "квантовю",
            "квантовь",
            "квантовой",
            "квантовей",
            "квантовую",
            "квантовюю",
            "квантовою",
            "квантовею",
            "квантовая",
            "квантовяя",
            "квантовее",
            "квантовые",
            "квантовие",
            "квантовый",
            "квантовий",
            "квантовем",
            "квантовим",
            "квантовым",
            "квантовом",
            "квантових",
            "квантовых",
            "квантовему",
            "квантовому",
            "квантовего",
            "квантовими",
            "квантовыми",
            "квантовами",
            "квантовями",
            "квантовиями",
            "квантовах",
            "квантовях",
            "квантовам",
            "квантовов",
        ];
        assert!(REVOKED_FORMS.len() > MAX_STEM_SIBLINGS);
        for &f in REVOKED_FORMS {
            assert_eq!(stem::stem_key(f).as_deref(), Some("квантов"), "form {f}");
        }
        let secret_body = REVOKED_FORMS.join(" ");
        let secret_loc = Locator::new("aaa_secret", "flood.md").unwrap();
        let pub_loc = Locator::new("public", "note.md").unwrap();
        let synonyms = SynonymTable::from_groups(
            vec![vec!["quantum".into(), "квантовое".into()]],
            DEFAULT_SYNONYM_WEIGHT,
        )
        .unwrap();
        let cfg = SearchConfig {
            synonyms,
            ..SearchConfig::default()
        };

        let with_secret = SearchIndex::build_rich_with_config(
            [
                SearchDocInput {
                    locator: secret_loc.clone(),
                    body: secret_body.as_str(),
                    description: "",
                    keywords: "",
                    search_questions: "",
                    freshness: FreshnessMeta::default(),
                },
                SearchDocInput {
                    locator: pub_loc.clone(),
                    body: "квантового ускорения алгоритмов",
                    description: "",
                    keywords: "",
                    search_questions: "",
                    freshness: FreshnessMeta::default(),
                },
            ],
            None,
            cfg.clone(),
        );
        // Incremental insertion in opposite order (public first, then secret) must produce
        // identical results to sorted full rebuild.
        let mut inc = SearchIndex::build_rich_with_config(
            [SearchDocInput {
                locator: pub_loc.clone(),
                body: "квантового ускорения алгоритмов",
                description: "",
                keywords: "",
                search_questions: "",
                freshness: FreshnessMeta::default(),
            }],
            None,
            cfg,
        );
        inc.upsert_rich_document(SearchDocInput {
            locator: secret_loc,
            body: secret_body.as_str(),
            description: "",
            keywords: "",
            search_questions: "",
            freshness: FreshnessMeta::default(),
        });

        // Both Pass A (stem query `квантовое`) and Pass B (synonym peer stem `quantum`) MUST
        // deliver `"public"`'s hit without starvation from `"aaa_secret"`'s 40 masked siblings.
        for q in ["квантовое", "quantum"] {
            let h_full = with_secret.query(q, false, None, Some("public"), 5);
            let h_inc = inc.query(q, false, None, Some("public"), 5);
            assert_eq!(h_full.len(), 1, "Pass A/B starved under DocMask for '{q}'");
            assert_eq!(h_full[0].locator, pub_loc);
            assert_eq!(h_inc.len(), 1);
            assert_eq!(h_inc[0].locator, pub_loc);
            assert!(
                (h_full[0].score - h_inc[0].score).abs() < 1e-12,
                "arrival-order drift for '{q}': {} vs {}",
                h_full[0].score,
                h_inc[0].score
            );
        }
    }

    #[test]
    fn nb1_legacy_word_forms_never_rewrites_affirmative_to_negation_when_stemming_false() {
        let neg_doc = Locator::new("vault", "neg.md").unwrap();
        let cap_doc = Locator::new("vault", "cap.md").unwrap();
        let idx = SearchIndex::build_rich_with_config(
            [
                SearchDocInput {
                    locator: neg_doc,
                    body: "do not enable insecure mode",
                    description: "",
                    keywords: "",
                    search_questions: "",
                    freshness: FreshnessMeta::default(),
                },
                SearchDocInput {
                    locator: cap_doc.clone(),
                    body: "capsule isolation overview",
                    description: "",
                    keywords: "",
                    search_questions: "",
                    freshness: FreshnessMeta::default(),
                },
            ],
            None,
            SearchConfig {
                stemming: false,
                ..SearchConfig::default()
            },
        );
        // `word_forms("notes")` must NEVER rewrite `"notes"` -> `"not"`.
        assert!(
            idx.query("notes", false, None, None, 5).is_empty(),
            "legacy word_forms must never rewrite 'notes' to negation token 'not'"
        );
        // Legitimate plural folding still works when stemming is disabled.
        let cap_hits = idx.query("capsules", false, None, None, 5);
        assert_eq!(cap_hits.len(), 1);
        assert_eq!(cap_hits[0].locator, cap_doc);
    }

    #[test]
    fn t1_default_title_weight_zero_preserves_bit_identity_and_zero_weight_gate() {
        // 1. Default `title` weight is `0.0` (backward-compatible JSON serde default tested in `tb-app`).
        assert_eq!(SearchWeights::default().title, 0.0);
        assert_eq!(SearchWeights::default().as_array()[4], 0.0);

        // 2. With default `weights.title == 0.0`, filename-only EN slug terms do NOT match and
        //    do NOT pollute corpus DF/IDF.
        let ru_slug = Locator::new("vault", "rust-memory-kernel.md").unwrap();
        let other_a = Locator::new("vault", "other-alpha.md").unwrap();
        let other_b = Locator::new("vault", "other-beta.md").unwrap();
        let idx_with_slug = SearchIndex::build_rich(
            [
                SearchDocInput {
                    locator: ru_slug.clone(),
                    body: "Архитектурная заметка про управление памятью без английских терминов.",
                    description: "Заметка о памяти",
                    keywords: "",
                    search_questions: "",
                    freshness: FreshnessMeta::default(),
                },
                SearchDocInput {
                    locator: other_a.clone(),
                    body: "kernel scheduler overview",
                    description: "scheduler",
                    keywords: "",
                    search_questions: "",
                    freshness: FreshnessMeta::default(),
                },
                SearchDocInput {
                    locator: other_b.clone(),
                    body: "unrelated operational checklist",
                    description: "ops",
                    keywords: "",
                    search_questions: "",
                    freshness: FreshnessMeta::default(),
                },
            ],
            None,
        );
        // Same corpus with a neutral filename for doc 0: DF/IDF and scores must be bit-identical.
        let neutral_loc = Locator::new("vault", "neutral-doc.md").unwrap();
        let idx_neutral = SearchIndex::build_rich(
            [
                SearchDocInput {
                    locator: neutral_loc,
                    body: "Архитектурная заметка про управление памятью без английских терминов.",
                    description: "Заметка о памяти",
                    keywords: "",
                    search_questions: "",
                    freshness: FreshnessMeta::default(),
                },
                SearchDocInput {
                    locator: other_a.clone(),
                    body: "kernel scheduler overview",
                    description: "scheduler",
                    keywords: "",
                    search_questions: "",
                    freshness: FreshnessMeta::default(),
                },
                SearchDocInput {
                    locator: other_b,
                    body: "unrelated operational checklist",
                    description: "ops",
                    keywords: "",
                    search_questions: "",
                    freshness: FreshnessMeta::default(),
                },
            ],
            None,
        );

        let hits_slug = idx_with_slug.query("kernel", false, None, None, 10);
        let hits_neutral = idx_neutral.query("kernel", false, None, None, 10);
        assert_eq!(hits_slug.len(), 1);
        assert_eq!(hits_slug[0].locator, other_a);
        assert_eq!(hits_neutral.len(), 1);
        // Exact DF and vocabulary isolation (integer-exact under both native and Miri).
        assert!(!idx_with_slug.index.term_ids.contains_key("memory"));
        let df_slug = idx_with_slug.index.postings[idx_with_slug.index.term_ids["kernel"] as usize]
            .posting_count();
        let df_neutral = idx_neutral.index.postings[idx_neutral.index.term_ids["kernel"] as usize]
            .posting_count();
        assert_eq!(df_slug, df_neutral, "title=0.0 must not pollute term DF");
        assert!(
            (hits_slug[0].score - hits_neutral[0].score).abs() < 1e-12,
            "title=0.0 must preserve identical scores: {} vs {}",
            hits_slug[0].score,
            hits_neutral[0].score
        );
        // Native libm is deterministic bit-for-bit (Miri injects bounded ULP noise into `f64::ln`).
        #[cfg(not(miri))]
        assert_eq!(
            hits_slug[0].score.to_bits(),
            hits_neutral[0].score.to_bits(),
            "title=0.0 must keep DF/IDF and scores bit-identical"
        );
        assert!(
            idx_with_slug
                .query("memory", false, None, None, 10)
                .is_empty(),
            "slug-only token 'memory' must return 0 hits when title=0.0"
        );
        assert!(
            idx_with_slug
                .query("memory", true, None, None, 10)
                .is_empty(),
            "exact query for slug-only token must return 0 hits when title=0.0"
        );

        // 3. Zero-weight posting gate (defense-in-depth): `weights.keywords = 0.0` must emit
        //    zero phantom `score == 0.0` hits in BOTH `search` and `exact` (single & multi-term).
        let kw_only = Locator::new("vault", "kw-only.md").unwrap();
        let zero_kw_idx = SearchIndex::build_rich_with_weights(
            [SearchDocInput {
                locator: kw_only,
                body: "ordinary runtime alpha",
                description: "note",
                keywords: "zephyrmarker",
                search_questions: "",
                freshness: FreshnessMeta::default(),
            }],
            None,
            SearchWeights {
                keywords: 0.0,
                ..SearchWeights::default()
            },
        );
        assert!(
            zero_kw_idx
                .query("zephyrmarker", false, None, None, 5)
                .is_empty(),
            "zero-weighted keywords must never produce phantom search hits"
        );
        assert!(
            zero_kw_idx
                .query("zephyrmarker", true, None, None, 5)
                .is_empty(),
            "zero-weighted keywords must never produce phantom exact hits"
        );
        assert!(
            zero_kw_idx
                .query("alpha zephyrmarker", true, None, None, 5)
                .is_empty(),
            "conjunctive exact query must not match when one term only lives in a zero-weighted field"
        );
    }

    #[test]
    fn t2_title_field_enables_slug_recall_stemming_synonyms_and_sparse_normalization() {
        let target = Locator::new("vault", "notes/a-22k-line-memory-kernel-in-rust.md").unwrap();
        let filler = Locator::new("vault", "notes/ordinary-ops.md").unwrap();
        let synonyms = SynonymTable::from_groups(
            vec![vec!["ядро памяти".into(), "memory kernel".into()]],
            0.45,
        )
        .unwrap();
        let cfg = SearchConfig {
            weights: SearchWeights {
                title: 1.5,
                ..SearchWeights::default()
            },
            stemming: true,
            synonym_weight: 0.45,
            synonyms,
            ..SearchConfig::default()
        };
        let idx = SearchIndex::build_rich_with_config(
            [
                SearchDocInput {
                    locator: target.clone(),
                    body: "Разбор архитектуры подсистемы на языке Rust без английских слов из заголовка.",
                    description: "Заметка о подсистеме",
                    keywords: "",
                    search_questions: "",
                    freshness: FreshnessMeta::default(),
                },
                SearchDocInput {
                    locator: filler,
                    body: "Обычный чеклист деплоя и мониторинга.",
                    description: "Операции",
                    keywords: "",
                    search_questions: "",
                    freshness: FreshnessMeta::default(),
                },
            ],
            None,
            cfg,
        );

        // 1. Direct EN slug recall on RU-only body.
        let direct = idx.query("memory kernel", false, None, None, 5);
        assert_eq!(direct.len(), 1);
        assert_eq!(direct[0].locator, target);
        assert!(direct[0].score.is_finite() && direct[0].score > 0.0);

        // 2. Conservative stem sibling recall (`kernels` -> `kernel`).
        let stemmed = idx.query("kernels", false, None, None, 5);
        assert_eq!(stemmed.len(), 1);
        assert_eq!(stemmed[0].locator, target);
        assert!(stemmed[0].score.is_finite() && stemmed[0].score > 0.0);

        // 3. Declarative bilingual synonym peer (`ядро памяти` -> `memory kernel`).
        let syn = idx.query("ядро памяти", false, None, None, 5);
        assert_eq!(syn.len(), 1);
        assert_eq!(syn[0].locator, target);
        assert!(syn[0].score.is_finite() && syn[0].score > 0.0);
    }

    #[test]
    fn t3_title_field_sem09_exact_docmask_incremental_parity_and_empty_doc_exclusion() {
        let pub_kernel = Locator::new("public", "kernel.md").unwrap();
        let pub_empty = Locator::new("public", "empty-ghost-slug.md").unwrap();
        let sec_kernel = Locator::new("secret", "kernels-vault.md").unwrap();
        let pub_extra = Locator::new("public", "scheduler-engine.md").unwrap();

        let cfg = SearchConfig {
            weights: SearchWeights {
                title: 1.5,
                ..SearchWeights::default()
            },
            ..SearchConfig::default()
        };

        let docs_all = vec![
            SearchDocInput {
                locator: pub_kernel.clone(),
                body: "Заметка без английских слов.",
                description: "",
                keywords: "",
                search_questions: "",
                freshness: FreshnessMeta::default(),
            },
            SearchDocInput {
                locator: pub_empty.clone(),
                body: "",
                description: "",
                keywords: "",
                search_questions: "",
                freshness: FreshnessMeta::default(),
            },
            SearchDocInput {
                locator: sec_kernel.clone(),
                body: "Секретная заметка.",
                description: "",
                keywords: "",
                search_questions: "",
                freshness: FreshnessMeta::default(),
            },
            SearchDocInput {
                locator: pub_extra.clone(),
                body: "Планировщик задач.",
                description: "",
                keywords: "",
                search_questions: "",
                freshness: FreshnessMeta::default(),
            },
        ];

        let full = SearchIndex::build_rich_with_config(docs_all.clone(), None, cfg.clone());

        // (a) Empty 0-byte stub note stays excluded even with `weights.title > 0.0`.
        assert!(!full.contains_locator(&pub_empty));
        assert!(full.query("ghost", false, None, None, 5).is_empty());

        // (b) SEM-09 exact: `exact("kernels")` does NOT fold to `kernel.md`, while `exact("kernel")` does.
        let exact_plural = full.query("kernels", true, None, Some("public"), 5);
        assert!(
            exact_plural.is_empty(),
            "SEM-09: exact('kernels') must not fold to title stem 'kernel'"
        );
        let exact_sing = full.query("kernel", true, None, Some("public"), 5);
        assert_eq!(exact_sing.len(), 1);
        assert_eq!(exact_sing[0].locator, pub_kernel);

        // (c) Rule #18 DocMask isolates title hits and stem siblings from revoked repo `secret`.
        let scoped = full.query("kernels", false, None, Some("public"), 10);
        assert_eq!(scoped.len(), 1);
        assert_eq!(scoped[0].locator, pub_kernel);
        assert!(
            full.query("vault", false, None, Some("public"), 10)
                .is_empty()
        );

        // (d) Incremental `upsert_rich_document` + `remove_document` matches full rebuild bit-for-bit.
        let mut inc = SearchIndex::build_rich_with_config(
            [docs_all[0].clone(), docs_all[2].clone()],
            None,
            cfg.clone(),
        );
        inc.upsert_rich_document(docs_all[3].clone());
        inc.upsert_rich_document(docs_all[1].clone());
        inc.remove_document(&sec_kernel);

        let full_after_rm = SearchIndex::build_rich_with_config(
            [docs_all[0].clone(), docs_all[3].clone()],
            None,
            cfg,
        );
        for q in ["kernel", "kernels", "scheduler"] {
            let h_inc = inc.query(q, false, None, None, 10);
            let h_full = full_after_rm.query(q, false, None, None, 10);
            assert_eq!(h_inc.len(), h_full.len(), "length mismatch for '{q}'");
            for (a, b) in h_inc.iter().zip(h_full.iter()) {
                assert_eq!(a.locator, b.locator);
                assert!(
                    (a.score - b.score).abs() < 1e-12,
                    "incremental vs full drift for '{q}': {} vs {}",
                    a.score,
                    b.score
                );
            }
        }
    }

    #[test]
    fn b1_zero_weight_and_docmask_do_not_shadow_word_forms_or_apply_body_proximity() {
        // (a1) Zero-weighted field (`keywords: 0.0`) holding exact plural `"capsules"` must NOT
        //      suppress legacy `word_forms` fallback (`stemming: false`) to `"capsule"` in body.
        let pub_cap = Locator::new("public", "capsule.md").unwrap();
        let pub_kw = Locator::new("public", "kw-only-plural.md").unwrap();
        let idx_zero_kw = SearchIndex::build_rich_with_config(
            [
                SearchDocInput {
                    locator: pub_cap.clone(),
                    body: "capsule isolation guide",
                    description: "",
                    keywords: "",
                    search_questions: "",
                    freshness: FreshnessMeta::default(),
                },
                SearchDocInput {
                    locator: pub_kw,
                    body: "unrelated ops",
                    description: "",
                    keywords: "capsules",
                    search_questions: "",
                    freshness: FreshnessMeta::default(),
                },
            ],
            None,
            SearchConfig {
                weights: SearchWeights {
                    keywords: 0.0,
                    ..SearchWeights::default()
                },
                stemming: false,
                ..SearchConfig::default()
            },
        );
        let kw_fallback = idx_zero_kw.query("capsules", false, None, Some("public"), 5);
        assert_eq!(kw_fallback.len(), 1);
        assert_eq!(kw_fallback[0].locator, pub_cap);

        // (a2) Revoked repository (`secret`) holding exact plural `"capsules"` must NOT shadow
        //      `"public"`'s `word_forms` fallback under Rule #18 `DocMask`.
        let sec_plural = Locator::new("secret", "secret-capsules.md").unwrap();
        let idx_masked = SearchIndex::build_rich_with_config(
            [
                SearchDocInput {
                    locator: pub_cap.clone(),
                    body: "capsule isolation guide",
                    description: "",
                    keywords: "",
                    search_questions: "",
                    freshness: FreshnessMeta::default(),
                },
                SearchDocInput {
                    locator: sec_plural,
                    body: "capsules secret vault",
                    description: "",
                    keywords: "",
                    search_questions: "",
                    freshness: FreshnessMeta::default(),
                },
            ],
            None,
            SearchConfig {
                stemming: false,
                ..SearchConfig::default()
            },
        );
        let masked_fallback = idx_masked.query("capsules", false, None, Some("public"), 5);
        assert_eq!(masked_fallback.len(), 1);
        assert_eq!(masked_fallback[0].locator, pub_cap);

        // (b) When `weights.body == 0.0`, Pass D body-position proximity must NOT boost a doc
        //     whose body places query terms adjacent over one whose body separates them.
        let near_doc = Locator::new("vault", "a-near.md").unwrap();
        let far_doc = Locator::new("vault", "b-far.md").unwrap();
        let idx_no_body = SearchIndex::build_rich_with_config(
            [
                SearchDocInput {
                    locator: near_doc.clone(),
                    body: "alpha beta filler filler filler filler filler filler",
                    description: "alpha beta policy",
                    keywords: "",
                    search_questions: "",
                    freshness: FreshnessMeta::default(),
                },
                SearchDocInput {
                    locator: far_doc.clone(),
                    body: "alpha filler filler filler filler filler filler beta",
                    description: "alpha beta policy",
                    keywords: "",
                    search_questions: "",
                    freshness: FreshnessMeta::default(),
                },
            ],
            None,
            SearchConfig {
                weights: SearchWeights {
                    body: 0.0,
                    ..SearchWeights::default()
                },
                ..SearchConfig::default()
            },
        );
        let hits = idx_no_body.query("alpha beta", false, None, None, 5);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].locator, near_doc);
        assert_eq!(hits[1].locator, far_doc);
        assert!(
            (hits[0].score - hits[1].score).abs() < 1e-12,
            "weights.body == 0.0 must not apply body proximity boost: {} vs {}",
            hits[0].score,
            hits[1].score
        );
    }

    #[test]
    fn w38_t3_cow_posting_blocks_and_shared_arc_str_vocab() {
        let loc_a = Locator::new("vault", "a.md").unwrap();
        let loc_b = Locator::new("vault", "b.md").unwrap();
        let loc_c = Locator::new("vault", "c.md").unwrap();
        let idx1 = SearchIndex::build_rich(
            [
                SearchDocInput {
                    locator: loc_a.clone(),
                    body: "quorum consensus replication protocol",
                    description: "consensus architecture",
                    keywords: "raft",
                    search_questions: "",
                    freshness: FreshnessMeta::default(),
                },
                SearchDocInput {
                    locator: loc_b.clone(),
                    body: "snapshot isolation transactions",
                    description: "mvcc transactions",
                    keywords: "",
                    search_questions: "",
                    freshness: FreshnessMeta::default(),
                },
                SearchDocInput {
                    locator: loc_c.clone(),
                    body: "compaction bloom filter storage",
                    description: "lsm engine",
                    keywords: "",
                    search_questions: "",
                    freshness: FreshnessMeta::default(),
                },
            ],
            None,
        );

        // 1. Vocabulary Arc<str> terms are shared identically between `term_ids` and `stem_to_terms`.
        let (rep_term_arc, &rep_term_id) = idx1
            .index
            .term_ids
            .get_key_value("replication")
            .expect("replication interned");
        let rep_stem = stem::stem_key("replication").expect("replication stems");
        let bucket = idx1
            .index
            .stem_to_terms
            .get(rep_stem.as_str())
            .expect("stem bucket exists");
        let (bucket_arc, bucket_id) = bucket
            .iter()
            .find(|(t, _)| t.as_ref() == "replication")
            .expect("term in stem bucket");
        assert_eq!(*bucket_id, rep_term_id);
        assert!(
            Arc::ptr_eq(rep_term_arc, bucket_arc),
            "term_ids and stem_to_terms must share the exact same Arc<str> allocation"
        );

        // 2. Capture baseline query results on idx1 before cloning and mutating idx2.
        let baseline_quorum = idx1.query("quorum", false, None, None, 5);
        let baseline_iso = idx1.query("isolation", false, None, None, 5);
        let baseline_bloom = idx1.query("bloom", false, None, None, 5);

        let mut idx2 = idx1.clone();
        idx2.upsert_rich_document(SearchDocInput {
            locator: loc_b.clone(),
            body: "ephemeral journal checkpointing",
            description: "wal recovery",
            keywords: "",
            search_questions: "",
            freshness: FreshnessMeta::default(),
        });

        // 3. Untouched posting blocks & doc_terms share exact Arc pointers across clones.
        let quorum_id = idx1.index.term_ids["quorum"] as usize;
        let bloom_id = idx1.index.term_ids["bloom"] as usize;
        let iso_id = idx1.index.term_ids["isolation"] as usize;
        assert!(
            Arc::ptr_eq(
                &idx1.index.postings[quorum_id],
                &idx2.index.postings[quorum_id]
            ),
            "untouched term posting block must be CoW-shared"
        );
        assert!(
            Arc::ptr_eq(
                &idx1.index.postings[bloom_id],
                &idx2.index.postings[bloom_id]
            ),
            "untouched term posting block must be CoW-shared"
        );
        assert!(
            !Arc::ptr_eq(&idx1.index.postings[iso_id], &idx2.index.postings[iso_id]),
            "mutated term posting block must CoW-diverge"
        );
        let doc_a = idx1.locator_to_doc[&loc_a];
        let doc_c = idx1.locator_to_doc[&loc_c];
        assert!(Arc::ptr_eq(
            &idx1.index.doc_terms[doc_a],
            &idx2.index.doc_terms[doc_a]
        ));
        assert!(Arc::ptr_eq(
            &idx1.index.doc_terms[doc_c],
            &idx2.index.doc_terms[doc_c]
        ));

        // 4. Original snapshot idx1 is completely untouched while idx2 reflects the edit.
        // Compare scores within 1e-12 (Miri injects ±1 ULP noise into transcendental `f64::ln()`).
        let assert_hits_close = |actual: &[SearchHit], expected: &[SearchHit]| {
            assert_eq!(actual.len(), expected.len());
            for (a, b) in actual.iter().zip(expected.iter()) {
                assert_eq!(a.locator, b.locator);
                assert_eq!(a.matched_terms, b.matched_terms);
                assert_eq!(a.weak, b.weak);
                assert!(
                    (a.score - b.score).abs() < 1e-12,
                    "score drifted: {} vs {}",
                    a.score,
                    b.score
                );
            }
        };
        assert_hits_close(
            &idx1.query("quorum", false, None, None, 5),
            &baseline_quorum,
        );
        assert_hits_close(
            &idx1.query("isolation", false, None, None, 5),
            &baseline_iso,
        );
        assert_hits_close(&idx1.query("bloom", false, None, None, 5), &baseline_bloom);
        assert!(idx1.query("checkpointing", false, None, None, 5).is_empty());

        assert!(idx2.query("isolation", false, None, None, 5).is_empty());
        let new_hits = idx2.query("checkpointing", false, None, None, 5);
        assert_eq!(new_hits.len(), 1);
        assert_eq!(new_hits[0].locator, loc_b);
    }
}
