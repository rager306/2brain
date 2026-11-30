//! Optional pure-domain hybrid reranker (`--features hybrid-rerank`, U14, 0 I/O, Miri-clean).
//!
//! Model2Vec-compatible static token-embedding reranker:
//! - Lookup static token vectors (`vocab: token -> [f32; dim]`), plus optional deterministic
//!   character n-gram projection for OOV morphological / paraphrase resilience.
//! - Mean-pool + L2-normalize into dense unit vectors (`[f32; dim]`).
//! - Bounded RAM accounting (`estimated_ram_bytes`, fail-closed `max_ram_bytes`).
//! - Negation & qualifier polarity guard (`SEM-48` protection): dampens semantic boost when
//!   query and candidate disagree on negation polarity so embeddings cannot invert negative
//!   control assertions.
//! - Preserves freshness multipliers and deterministic canonical `Locator` tie-breaking.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Write};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tb_contracts::Locator;
use tb_syntax::tokenize;

use crate::SearchHit;
pub use crate::tbvec::{
    MAX_EMBEDDING_DIM, TBVEC_FLAG_HAS_TRIGRAM_TABLE, TBVEC_FLAG_USE_CHAR_NGRAM_FALLBACK,
    TBVEC_MAGIC_V1, f16_to_f32, f32_to_f16, validate_tbvec_header_and_stream,
};

const DEFAULT_MAX_RAM_BYTES: usize = 32 * 1024 * 1024; // 32 MiB default hard ceiling
/// Default idle eviction TTL for resident packed f16 document vectors (`30m` = `1800s`).
pub const DEFAULT_HYBRID_IDLE_TTL_SECS: u64 = 30 * 60;
/// Default number of first-stage semantic recall candidates retrieved via dense scan.
pub const DEFAULT_RECALL_TOP_K: usize = 25;
/// Default minimum cosine similarity threshold for first-stage semantic recall admission.
pub const DEFAULT_RECALL_MIN_COS: f64 = 0.25;
/// Default Reciprocal Rank Fusion smoothing constant `k`.
pub const DEFAULT_RRF_K: f64 = 60.0;

fn default_idle_ttl_secs() -> u64 {
    DEFAULT_HYBRID_IDLE_TTL_SECS
}

fn default_recall_top_k() -> usize {
    DEFAULT_RECALL_TOP_K
}

fn default_recall_min_cos() -> f64 {
    DEFAULT_RECALL_MIN_COS
}

fn default_rrf_k() -> f64 {
    DEFAULT_RRF_K
}

/// Configuration for optional first-stage dense semantic recall + Reciprocal Rank Fusion (RRF).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SemanticRecallConfig {
    /// Enable first-stage semantic recall + RRF fusion alongside BM25 (default: `false`).
    #[serde(default)]
    pub enabled: bool,
    /// Maximum semantic candidates admitted per query (`>= 1`, default: `25`).
    #[serde(default = "default_recall_top_k")]
    pub top_k: usize,
    /// Minimum cosine similarity in `[0.0, 1.0]` for semantic recall admission (default: `0.25`).
    #[serde(default = "default_recall_min_cos")]
    pub min_cosine: f64,
    /// Reciprocal Rank Fusion smoothing constant `k > 0` (default: `60.0`).
    #[serde(default = "default_rrf_k")]
    pub rrf_k: f64,
}

impl Default for SemanticRecallConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            top_k: DEFAULT_RECALL_TOP_K,
            min_cosine: DEFAULT_RECALL_MIN_COS,
            rrf_k: DEFAULT_RRF_K,
        }
    }
}

impl SemanticRecallConfig {
    /// Validate bounds and finiteness fail-closed.
    pub fn validate(&self) -> Result<(), String> {
        if self.top_k == 0 {
            return Err("invalid --recall-top-k '0' (must be >= 1)".to_owned());
        }
        if !self.min_cosine.is_finite() || !(0.0..=1.0).contains(&self.min_cosine) {
            return Err(format!(
                "invalid --recall-min-cos '{}' (must be finite in [0.0, 1.0])",
                self.min_cosine
            ));
        }
        if !self.rrf_k.is_finite() || self.rrf_k <= 0.0 {
            return Err(format!(
                "invalid --rrf-k '{}' (must be finite and > 0.0)",
                self.rrf_k
            ));
        }
        Ok(())
    }
}

const NEGATION_TOKENS: &[&str] = &[
    "not",
    "no",
    "never",
    "without",
    "cannot",
    "cant",
    "dont",
    "doesnt",
    "didnt",
    "wont",
    "isnt",
    "arent",
    "disabled",
    "deprecated",
    "forbidden",
    "forbid",
    "refuse",
    "refuses",
    "reject",
    "rejects",
    "prohibit",
    "prohibited",
    "avoid",
    "except",
    "unless",
    "не",
    "нет",
    "без",
    "никогда",
    "запрещено",
    "отключено",
];

/// Configuration for the optional hybrid static-embedding reranker (U14).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HybridRerankConfig {
    /// Blend weight `alpha` in `[0.0, 1.0]` for semantic cosine similarity vs normalized BM25.
    /// Effective score: `((1.0 - alpha) * norm_bm25 + alpha * pos_cosine) * freshness_multiplier`.
    pub alpha: f64,
    /// Maximum BM25 candidate pool size to rerank.
    pub candidate_pool: usize,
    /// Enable `SEM-48` negation/polarity guard (dampens semantic lift on polarity mismatch).
    pub negation_guard: bool,
    /// Derive continuous `alpha` in `[0.15, 0.50]` from `QueryClass` (`query_channel_profile`)
    /// instead of a fixed static `alpha`. Defaults to `false` to preserve exact alpha ablations.
    #[serde(default)]
    pub auto_alpha: bool,
    /// Hard RAM ceiling for model + cached document vectors (bytes).
    pub max_ram_bytes: usize,
    /// Idle TTL in seconds before resident f16 document vectors are evicted (`0` disables eviction; default `1800` = 30m).
    #[serde(default = "default_idle_ttl_secs")]
    pub idle_ttl_secs: u64,
    /// Optional first-stage dense semantic recall + Reciprocal Rank Fusion (off by default).
    #[serde(default)]
    pub semantic_recall: SemanticRecallConfig,
}

impl Default for HybridRerankConfig {
    fn default() -> Self {
        Self {
            alpha: 0.25,
            candidate_pool: 32,
            negation_guard: true,
            auto_alpha: false,
            max_ram_bytes: DEFAULT_MAX_RAM_BYTES,
            idle_ttl_secs: DEFAULT_HYBRID_IDLE_TTL_SECS,
            semantic_recall: SemanticRecallConfig::default(),
        }
    }
}

/// Pure-domain Model2Vec-compatible static embedding table stored in a single contiguous packed
/// IEEE-754 binary16 slab (`data: Vec<u16>`, `vocab: token -> row_idx`) to eliminate per-token
/// heap fragmentation and halve resident RAM with on-the-fly `f16 -> f32` decoding.
#[derive(Clone, Debug)]
pub struct StaticEmbeddingModel {
    dim: usize,
    vocab: HashMap<String, u32>,
    data: Vec<u16>,
    trigrams: Option<(HashMap<String, u32>, Vec<u16>)>,
    use_char_ngram_fallback: bool,
}

impl StaticEmbeddingModel {
    /// Load a validated static embedding vocabulary (e.g., exported from Model2Vec `potion-*`).
    ///
    /// Fails closed on zero dimension, mismatched vector lengths, non-finite weights, or
    /// exceeding `max_ram_bytes`. Vectors are L2-normalized and stored in a flat packed f16 slab.
    pub fn from_vectors(
        dim: usize,
        vectors: BTreeMap<String, Vec<f32>>,
        use_char_ngram_fallback: bool,
        max_ram_bytes: usize,
    ) -> Result<Self, String> {
        if dim == 0 || dim > MAX_EMBEDDING_DIM {
            return Err(format!(
                "invalid embedding dim {dim} (expected 1..={MAX_EMBEDDING_DIM})"
            ));
        }
        let per_row = dim
            .checked_mul(std::mem::size_of::<u16>())
            .and_then(|v| v.checked_add(48))
            .ok_or_else(|| "static embedding row size calculation overflow".to_owned())?;
        let est_bytes = vectors
            .len()
            .checked_mul(per_row)
            .ok_or_else(|| "static embedding table RAM estimate overflow".to_owned())?;
        if est_bytes > max_ram_bytes {
            return Err(format!(
                "static embedding table ({est_bytes} bytes) exceeds RAM budget ({max_ram_bytes} bytes)"
            ));
        }
        let slab_elems = vectors
            .len()
            .checked_mul(dim)
            .ok_or_else(|| "static embedding slab element count overflow".to_owned())?;
        let mut vocab: HashMap<String, u32> = HashMap::with_capacity(vectors.len());
        let mut data: Vec<u16> = Vec::with_capacity(slab_elems);
        for (tok, vec) in vectors {
            if vec.len() != dim {
                return Err(format!(
                    "token '{tok}' has dimension {}, expected {dim}",
                    vec.len()
                ));
            }
            if vec.iter().any(|v| !v.is_finite()) {
                return Err(format!(
                    "token '{tok}' contains non-finite embedding weight"
                ));
            }
            let norm_sq: f64 = vec.iter().map(|&x| f64::from(x) * f64::from(x)).sum();
            if !norm_sq.is_finite() || norm_sq <= 1e-12 {
                return Err(format!("token '{tok}' has zero or non-finite norm"));
            }
            let norm = l2_normalize(&vec);
            let packed = pack_f16_slice(&norm);
            let lower = tok.to_ascii_lowercase();
            if let Some(&existing_idx) = vocab.get(&lower) {
                let start = (existing_idx as usize) * dim;
                data[start..start + dim].copy_from_slice(&packed);
            } else {
                let row_idx = u32::try_from(vocab.len())
                    .map_err(|_| "vocabulary size exceeds u32::MAX".to_owned())?;
                vocab.insert(lower, row_idx);
                data.extend_from_slice(&packed);
            }
        }
        Ok(Self {
            dim,
            vocab,
            data,
            trigrams: None,
            use_char_ngram_fallback,
        })
    }

    /// Stream-decode a binary `TBVEC\x00\x01` static embedding table directly into a single flat
    /// packed f16 slab under strict pre-allocation `checked_mul` + `max_ram_bytes` guards.
    pub fn from_tbvec_reader<R: Read>(reader: R, max_ram_bytes: usize) -> Result<Self, String> {
        let parsed = crate::tbvec::parse_tbvec_reader(reader, max_ram_bytes)?;
        Ok(Self {
            dim: parsed.dim,
            vocab: parsed.vocab,
            data: parsed.data,
            trigrams: parsed.trigrams,
            use_char_ngram_fallback: parsed.use_char_ngram_fallback,
        })
    }

    /// Decode a binary `TBVEC\x00\x01` byte slice into a flat packed f16 static embedding table.
    pub fn from_tbvec_bytes(bytes: &[u8], max_ram_bytes: usize) -> Result<Self, String> {
        Self::from_tbvec_reader(bytes, max_ram_bytes)
    }

    /// Serialize this static embedding table (and optional explicit char-trigram table) into the
    /// deterministic little-endian `TBVEC\x00\x01` binary wire format.
    pub fn write_tbvec<W: Write>(&self, writer: W) -> Result<(), String> {
        crate::tbvec::write_tbvec_impl(
            self.dim,
            self.use_char_ngram_fallback,
            &self.vocab,
            &self.data,
            self.trigrams.as_ref(),
            writer,
        )
    }

    /// Attach a validated explicit 3-character trigram embedding table (serialized when
    /// `TBVEC_FLAG_HAS_TRIGRAM_TABLE` is set), enforcing the combined `max_ram_bytes` ceiling.
    pub fn with_trigrams(
        mut self,
        trigrams: BTreeMap<String, Vec<f32>>,
        max_ram_bytes: usize,
    ) -> Result<Self, String> {
        if trigrams.is_empty() {
            return Err("explicit trigram table must be non-empty".to_owned());
        }
        let per_row = self
            .dim
            .checked_mul(std::mem::size_of::<u16>())
            .and_then(|v| v.checked_add(48))
            .ok_or_else(|| "trigram row size calculation overflow".to_owned())?;
        let total_rows = self
            .vocab
            .len()
            .checked_add(trigrams.len())
            .ok_or_else(|| "combined vocab + trigram row count overflow".to_owned())?;
        let total_est = total_rows
            .checked_mul(per_row)
            .ok_or_else(|| "combined vocab + trigram RAM estimate overflow".to_owned())?;
        if total_est > max_ram_bytes {
            return Err(format!(
                "static embedding table with trigrams ({total_est} bytes) exceeds RAM budget ({max_ram_bytes} bytes)"
            ));
        }
        let slab_elems = trigrams
            .len()
            .checked_mul(self.dim)
            .ok_or_else(|| "trigram slab element count overflow".to_owned())?;
        let mut tri_map: HashMap<String, u32> = HashMap::with_capacity(trigrams.len());
        let mut tri_data: Vec<u16> = Vec::with_capacity(slab_elems);
        for (tri, vec) in trigrams {
            let lower = tri.to_ascii_lowercase();
            if lower.len() > 12 || lower.chars().count() != 3 {
                return Err(format!(
                    "invalid trigram '{tri}': expected 3 characters within 12 UTF-8 bytes"
                ));
            }
            if vec.len() != self.dim {
                return Err(format!(
                    "trigram '{tri}' has dimension {}, expected {}",
                    vec.len(),
                    self.dim
                ));
            }
            if vec.iter().any(|v| !v.is_finite()) {
                return Err(format!("trigram '{tri}' contains non-finite weight"));
            }
            let norm = l2_normalize(&vec);
            if norm.iter().all(|&v| v == 0.0) {
                return Err(format!("trigram '{tri}' has zero norm"));
            }
            let packed = pack_f16_slice(&norm);
            if let Some(&existing_idx) = tri_map.get(&lower) {
                let start = (existing_idx as usize) * self.dim;
                tri_data[start..start + self.dim].copy_from_slice(&packed);
            } else {
                let row_idx = u32::try_from(tri_map.len())
                    .map_err(|_| "trigram table size exceeds u32::MAX".to_owned())?;
                tri_map.insert(lower, row_idx);
                tri_data.extend_from_slice(&packed);
            }
        }
        self.trigrams = Some((tri_map, tri_data));
        Ok(self)
    }

    /// Construct a deterministic zero-weight hashed subword/char-trigram projection model
    /// (plus optional synonym clusters mapped to shared directions) for offline U14 experiments,
    /// CI benchmarks, and Miri tests without external model downloads.
    #[must_use]
    pub fn deterministic_subword(dim: usize, synonym_clusters: &[&[&str]]) -> Self {
        let d = dim.clamp(16, MAX_EMBEDDING_DIM);
        let mut vocab: HashMap<String, u32> = HashMap::new();
        let mut data: Vec<u16> = Vec::new();
        for (cluster_idx, cluster) in synonym_clusters.iter().enumerate() {
            let mut proto = vec![0.0f32; d];
            // Deterministic orthogonal-like cluster basis vector via splitmix64 PRNG.
            let mut state = 0x9e37_79b9_7f4a_7c15u64
                .wrapping_mul((cluster_idx as u64).wrapping_add(1))
                ^ 0xbf58_476d_1ce4_e5b9u64;
            for slot in &mut proto {
                state = splitmix64(state);
                let signed = ((state >> 40) as f32 / ((1u32 << 24) as f32)) * 2.0 - 1.0;
                *slot = signed;
            }
            let packed = pack_f16_slice(&l2_normalize(&proto));
            for &word in *cluster {
                let lower = word.to_ascii_lowercase();
                if let Some(&existing_idx) = vocab.get(&lower) {
                    let start = (existing_idx as usize) * d;
                    data[start..start + d].copy_from_slice(&packed);
                } else {
                    let row_idx = vocab.len() as u32;
                    vocab.insert(lower, row_idx);
                    data.extend_from_slice(&packed);
                }
            }
        }
        Self {
            dim: d,
            vocab,
            data,
            trigrams: None,
            use_char_ngram_fallback: true,
        }
    }

    #[must_use]
    pub fn dim(&self) -> usize {
        self.dim
    }

    #[must_use]
    pub fn vocab_len(&self) -> usize {
        self.vocab.len()
    }

    #[must_use]
    pub fn trigram_len(&self) -> usize {
        self.trigrams.as_ref().map_or(0, |(m, _)| m.len())
    }

    #[must_use]
    pub fn use_char_ngram_fallback(&self) -> bool {
        self.use_char_ngram_fallback
    }

    /// Estimated heap footprint of the packed f16 static vocabulary table (plus optional trigram
    /// table) in bytes.
    #[must_use]
    pub fn estimated_ram_bytes(&self) -> usize {
        let per_row = self
            .dim
            .saturating_mul(std::mem::size_of::<u16>())
            .saturating_add(48);
        self.vocab
            .len()
            .saturating_add(self.trigram_len())
            .saturating_mul(per_row)
    }

    /// Encode arbitrary text via Model2Vec static mean-pooling + L2 normalization.
    #[must_use]
    pub fn encode(&self, text: &str) -> Vec<f32> {
        let mut acc = vec![0.0f32; self.dim];
        let mut count = 0usize;

        for tok in tokenize(text) {
            if let Some(&row_idx) = self.vocab.get(&tok.term) {
                let start = (row_idx as usize) * self.dim;
                let row = &self.data[start..start + self.dim];
                for (a, &bits) in acc.iter_mut().zip(row.iter()) {
                    *a += f16_to_f32(bits);
                }
                count += 1;
            } else {
                let mut matched_explicit_trigram = false;
                if let Some((tri_map, tri_data)) = &self.trigrams {
                    let chars: Vec<char> = tok.term.chars().collect();
                    if chars.len() >= 3 {
                        let mut oov = vec![0.0f32; self.dim];
                        let mut tri_hits = 0usize;
                        let mut tri_buf = String::with_capacity(12);
                        for win in chars.windows(3) {
                            tri_buf.clear();
                            tri_buf.push(win[0]);
                            tri_buf.push(win[1]);
                            tri_buf.push(win[2]);
                            if let Some(&tri_idx) = tri_map.get(&tri_buf) {
                                let start = (tri_idx as usize) * self.dim;
                                let row = &tri_data[start..start + self.dim];
                                for (o, &bits) in oov.iter_mut().zip(row.iter()) {
                                    *o += f16_to_f32(bits);
                                }
                                tri_hits += 1;
                            }
                        }
                        if tri_hits > 0 {
                            let norm_oov = l2_normalize(&oov);
                            for (a, &v) in acc.iter_mut().zip(norm_oov.iter()) {
                                *a += 0.25 * v;
                            }
                            count += 1;
                            matched_explicit_trigram = true;
                        }
                    }
                }
                if !matched_explicit_trigram
                    && self.use_char_ngram_fallback
                    && tok.term.chars().count() >= 3
                {
                    let mut oov = vec![0.0f32; self.dim];
                    project_char_trigrams(&tok.term, &mut oov);
                    let norm_oov = l2_normalize(&oov);
                    // Weight OOV character-trigram fallback below exact static vocab vectors
                    // so domain synonym vectors are not drowned out by long OOV prose tokens.
                    for (a, &v) in acc.iter_mut().zip(norm_oov.iter()) {
                        *a += 0.25 * v;
                    }
                    count += 1;
                }
            }
        }

        if count == 0 {
            return acc;
        }
        let inv = 1.0 / (count as f32);
        for v in &mut acc {
            *v *= inv;
        }
        l2_normalize(&acc)
    }
}

/// One candidate returned by first-stage dense semantic recall over [`HybridDocVectors`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SemanticCandidate {
    pub locator: Locator,
    pub cosine: f64,
}

/// Precomputed per-document dense embedding cache stored in packed IEEE-754 f16 (`[]u16`)
/// for fast low-RAM hybrid reranking.
#[derive(Clone, Debug)]
pub struct HybridDocVectors {
    dim: usize,
    vectors: HashMap<Locator, Vec<u16>>,
    negation_flags: HashMap<Locator, bool>,
}

impl HybridDocVectors {
    /// Exact O(1) RAM estimate (`model + doc_count * per_doc_bytes`) used by callers to check
    /// `max_ram_bytes` before allocating corpus texts or building full-vault vector caches.
    #[must_use]
    pub fn estimated_total_bytes(model: &StaticEmbeddingModel, doc_count: usize) -> usize {
        let per_doc_bytes = model
            .dim()
            .saturating_mul(std::mem::size_of::<u16>())
            .saturating_add(64);
        model
            .estimated_ram_bytes()
            .saturating_add(doc_count.saturating_mul(per_doc_bytes))
    }

    /// Build per-document static vectors for a corpus under the configured RAM cap.
    pub fn build<'a>(
        model: &StaticEmbeddingModel,
        docs: impl IntoIterator<Item = (Locator, &'a str)>,
        max_ram_bytes: usize,
    ) -> Result<Self, String> {
        let mut vectors = HashMap::new();
        let mut negation_flags = HashMap::new();
        let per_doc_bytes = model
            .dim()
            .saturating_mul(std::mem::size_of::<u16>())
            .saturating_add(64);
        let mut total_bytes = model.estimated_ram_bytes();
        if total_bytes > max_ram_bytes {
            return Err(format!(
                "hybrid doc vector index ({total_bytes} bytes) exceeds RAM budget ({max_ram_bytes} bytes)"
            ));
        }

        for (loc, text) in docs {
            total_bytes = total_bytes.saturating_add(per_doc_bytes);
            if total_bytes > max_ram_bytes {
                return Err(format!(
                    "hybrid doc vector index ({total_bytes} bytes) exceeds RAM budget ({max_ram_bytes} bytes)"
                ));
            }
            let vec = pack_f16_slice(&model.encode(text));
            let has_neg = contains_negation_cue(text);
            vectors.insert(loc.clone(), vec);
            negation_flags.insert(loc, has_neg);
        }

        Ok(Self {
            dim: model.dim(),
            vectors,
            negation_flags,
        })
    }

    /// First-stage dense semantic recall over resident packed f16 document vectors.
    ///
    /// Strictly enforces:
    /// 1. Rule #18 `repo_filter` BEFORE scoring, counting, or top-K slot admission.
    /// 2. Strict `SEM-48` negation polarity guard (`q_has_neg == doc_has_neg`) BEFORE top-K admission.
    /// 3. Finite cosine threshold `cos >= min_cosine`.
    /// 4. Rule #25 deterministic ordering (`cosine DESC, locator ASC`).
    #[must_use]
    pub fn semantic_top_k_scoped(
        &self,
        q_vec: &[f32],
        q_has_neg: bool,
        repo_filter: Option<&str>,
        negation_guard: bool,
        min_cosine: f64,
        top_k: usize,
    ) -> Vec<SemanticCandidate> {
        if top_k == 0
            || q_vec.len() != self.dim
            || q_vec.iter().all(|&v| v == 0.0)
            || !min_cosine.is_finite()
        {
            return Vec::new();
        }
        let mut candidates: Vec<SemanticCandidate> = Vec::new();
        for (loc, dv) in &self.vectors {
            // Rule #18: filter unauthorized repositories before scoring or slot admission.
            if let Some(allowed) = repo_filter
                && loc.repo != allowed
            {
                continue;
            }
            // Strict SEM-48 negation polarity guard before top-K admission.
            let doc_has_neg = self.negation_flags.get(loc).copied().unwrap_or(false);
            if negation_guard && q_has_neg != doc_has_neg {
                continue;
            }
            let cos = dot_f32_f16(q_vec, dv);
            if !cos.is_finite() || cos < min_cosine {
                continue;
            }
            candidates.push(SemanticCandidate {
                locator: loc.clone(),
                cosine: cos,
            });
        }
        candidates.sort_by(|a, b| {
            b.cosine
                .total_cmp(&a.cosine)
                .then_with(|| a.locator.cmp(&b.locator))
        });
        candidates.truncate(top_k);
        candidates
    }

    #[must_use]
    pub fn estimated_ram_bytes(&self) -> usize {
        self.vectors
            .len()
            .saturating_mul(self.dim.saturating_mul(std::mem::size_of::<u16>()) + 64)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.vectors.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.vectors.is_empty()
    }
}

/// Telemetry for [`ResidentHybridVectors`] idle-TTL lifecycle.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HybridCacheStats {
    pub resident: bool,
    pub generation: Option<u64>,
    pub doc_count: usize,
    pub estimated_ram_bytes: usize,
    pub idle_ttl_secs: Option<u64>,
    pub idle_for_secs: u64,
    pub hits: u64,
    pub reloads: u64,
    pub evictions: u64,
}

/// Pure-domain idle-TTL controller for resident f16 [`HybridDocVectors`] (0 I/O, Miri-clean).
///
/// Uses caller-injected monotonic `now_secs` ticks so the domain crate never touches system clocks.
/// After `idle_ttl_secs` of semantic inactivity (default `1800s` = `30m`), resident `Vec<u16>`
/// matrices are dropped to reclaim RAM and lazily rebuilt on the next semantic query.
#[derive(Clone, Debug)]
pub struct ResidentHybridVectors {
    vectors: Option<Arc<HybridDocVectors>>,
    generation: u64,
    last_access_secs: u64,
    idle_ttl_secs: Option<u64>,
    hits: u64,
    reloads: u64,
    evictions: u64,
}

impl Default for ResidentHybridVectors {
    fn default() -> Self {
        Self::with_default_ttl()
    }
}

impl ResidentHybridVectors {
    /// Create a controller with the default `30m` (`1800s`) idle TTL.
    #[must_use]
    pub fn with_default_ttl() -> Self {
        Self::new(Some(DEFAULT_HYBRID_IDLE_TTL_SECS))
    }

    /// Create a controller from a config value where `0` disables idle eviction.
    #[must_use]
    pub fn from_config_ttl(idle_ttl_secs: u64) -> Self {
        Self::new((idle_ttl_secs > 0).then_some(idle_ttl_secs))
    }

    /// Create a controller with an explicit optional idle TTL (`None` disables idle eviction).
    #[must_use]
    pub fn new(idle_ttl_secs: Option<u64>) -> Self {
        Self {
            vectors: None,
            generation: 0,
            last_access_secs: 0,
            idle_ttl_secs,
            hits: 0,
            reloads: 0,
            evictions: 0,
        }
    }

    #[must_use]
    pub fn is_resident(&self) -> bool {
        self.vectors.is_some()
    }

    #[must_use]
    pub fn idle_ttl_secs(&self) -> Option<u64> {
        self.idle_ttl_secs
    }

    /// Evict resident f16 matrices if idle duration reached or exceeded `idle_ttl_secs`.
    /// Returns `true` iff a resident table was dropped.
    pub fn evict_if_idle(&mut self, now_secs: u64) -> bool {
        let Some(ttl) = self.idle_ttl_secs else {
            return false;
        };
        if self.vectors.is_some() && now_secs.saturating_sub(self.last_access_secs) >= ttl {
            self.vectors = None;
            self.evictions = self.evictions.saturating_add(1);
            return true;
        }
        false
    }

    /// Return a cloned `Arc` handle to the resident vector table if still within idle TTL and
    /// matching `generation`, allowing callers to drop locks before running cosine reranking.
    pub fn get_if_fresh(
        &mut self,
        generation: u64,
        now_secs: u64,
    ) -> Option<Arc<HybridDocVectors>> {
        let _ = self.evict_if_idle(now_secs);
        if self.generation == generation
            && let Some(ref v) = self.vectors
        {
            self.last_access_secs = self.last_access_secs.max(now_secs);
            self.hits = self.hits.saturating_add(1);
            return Some(Arc::clone(v));
        }
        None
    }

    /// Install a freshly built vector table for `generation`.
    /// Refuses to regress below the high-water `self.generation` even when currently evicted
    /// or cleared (Rule #31 monotonic generation watermark).
    pub fn install(
        &mut self,
        generation: u64,
        now_secs: u64,
        vectors: Arc<HybridDocVectors>,
    ) -> bool {
        if generation < self.generation {
            return false;
        }
        self.vectors = Some(vectors);
        self.generation = generation;
        self.last_access_secs = self.last_access_secs.max(now_secs);
        self.reloads = self.reloads.saturating_add(1);
        true
    }

    /// Return cached vectors for `generation` or lazily rebuild them via `build` after cold start,
    /// generation change, or idle TTL eviction. Fails closed if `generation < self.generation`.
    pub fn get_or_build<F>(
        &mut self,
        generation: u64,
        now_secs: u64,
        build: F,
    ) -> Result<&HybridDocVectors, String>
    where
        F: FnOnce() -> Result<HybridDocVectors, String>,
    {
        if generation < self.generation {
            return Err(format!(
                "stale generation {generation} < resident watermark {}",
                self.generation
            ));
        }
        let _ = self.evict_if_idle(now_secs);
        if self.generation == generation && self.vectors.is_some() {
            self.last_access_secs = self.last_access_secs.max(now_secs);
            self.hits = self.hits.saturating_add(1);
            if let Some(ref v) = self.vectors {
                return Ok(v.as_ref());
            }
        }
        let built = Arc::new(build()?);
        self.generation = generation;
        self.last_access_secs = self.last_access_secs.max(now_secs);
        self.reloads = self.reloads.saturating_add(1);
        let slot = self.vectors.insert(built);
        Ok(&**slot)
    }

    /// Immediately drop resident f16 matrices (e.g. on snapshot swap) without incrementing idle
    /// evictions, while preserving the current generation watermark.
    pub fn clear(&mut self) {
        self.vectors = None;
    }

    /// Immediately drop resident f16 matrices and advance the monotonic generation watermark to
    /// `next_gen` so in-flight older builds cannot repopulate the cache after a swap (Rule #31).
    pub fn clear_for_generation(&mut self, next_gen: u64) {
        self.vectors = None;
        self.generation = self.generation.max(next_gen);
    }

    #[must_use]
    pub fn stats(&self, now_secs: u64) -> HybridCacheStats {
        let (doc_count, estimated_ram_bytes, generation, idle_for_secs) = match &self.vectors {
            Some(v) => (
                v.len(),
                v.estimated_ram_bytes(),
                Some(self.generation),
                now_secs.saturating_sub(self.last_access_secs),
            ),
            None => (0, 0, None, 0),
        };
        HybridCacheStats {
            resident: self.vectors.is_some(),
            generation,
            doc_count,
            estimated_ram_bytes,
            idle_ttl_secs: self.idle_ttl_secs,
            idle_for_secs,
            hits: self.hits,
            reloads: self.reloads,
            evictions: self.evictions,
        }
    }
}

/// Rerank BM25 [`SearchHit`]s using static-embedding cosine similarity with `SEM-48` negation
/// polarity guard, freshness preservation, and deterministic `Locator` tie-breaking.
#[must_use]
pub fn rerank_hits(
    query: &str,
    bm25_hits: &[SearchHit],
    model: &StaticEmbeddingModel,
    doc_vectors: &HybridDocVectors,
    cfg: &HybridRerankConfig,
    limit: usize,
) -> Vec<SearchHit> {
    if bm25_hits.is_empty() || limit == 0 {
        return Vec::new();
    }
    let alpha = if cfg.auto_alpha {
        crate::query_channel_profile(query, true)
            .alpha
            .clamp(0.0, 1.0)
    } else if cfg.alpha.is_finite() {
        cfg.alpha.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let pool_len = cfg.candidate_pool.max(limit).min(bm25_hits.len());
    let pool = &bm25_hits[..pool_len];

    let q_vec = model.encode(query);
    let q_has_neg = contains_negation_cue(query);
    let safe_fmult = |f: f64| {
        if f.is_finite() {
            f.clamp(0.01, 1.0)
        } else {
            1.0
        }
    };
    let max_raw_bm25 = pool
        .iter()
        .filter_map(|h| {
            if !h.score.is_finite() || h.score <= 0.0 {
                return None;
            }
            let f = safe_fmult(h.freshness_multiplier);
            let raw = h.score / f;
            raw.is_finite().then_some(raw)
        })
        .fold(0.0f64, f64::max)
        .max(1e-9);

    let mut reranked: Vec<SearchHit> = Vec::with_capacity(pool.len());
    for hit in pool {
        let fmult = safe_fmult(hit.freshness_multiplier);
        let norm_bm25 = if hit.score.is_finite() && hit.score > 0.0 {
            ((hit.score / fmult) / max_raw_bm25).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let raw_cos = doc_vectors.vectors.get(&hit.locator).map_or(0.0, |dv| {
            let c = dot_f32_f16(&q_vec, dv);
            if c.is_finite() {
                c.clamp(0.0, 1.0)
            } else {
                0.0
            }
        });

        // SEM-48 negation & qualifier guard: keep the lexical term fixed at `(1 - alpha) * norm_bm25`
        // and zero ONLY the semantic boost when query and candidate disagree on negation polarity.
        // That way an opposite-polarity doc never receives an unintended lexical jump (`1.0 > 1 - alpha`).
        let doc_has_neg = doc_vectors
            .negation_flags
            .get(&hit.locator)
            .copied()
            .unwrap_or(false);
        let semantic_weight = if cfg.negation_guard && q_has_neg != doc_has_neg {
            0.0
        } else {
            alpha
        };

        let blended = ((1.0 - alpha) * norm_bm25 + semantic_weight * raw_cos) * fmult;
        let mut next = hit.clone();
        next.score = if blended.is_finite() { blended } else { 0.0 };
        reranked.push(next);
    }

    reranked.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.locator.cmp(&b.locator))
    });
    reranked.truncate(limit);
    reranked
}

/// Rerank the top `candidate_pool` prefix of `bm25_hits` and project any remaining tail hits
/// (`bm25_hits[pool_len..]`) onto the exact same normalized lexical scale
/// `(1.0 - effective_alpha) * (hit.score / max_raw_bm25)` so scores remain in `[0.0, 1.0]`
/// and monotonically non-increasing across pagination boundaries.
#[must_use]
pub fn rerank_hits_preserving_tail(
    query: &str,
    bm25_hits: &[SearchHit],
    model: &StaticEmbeddingModel,
    doc_vectors: &HybridDocVectors,
    cfg: &HybridRerankConfig,
) -> Vec<SearchHit> {
    if bm25_hits.is_empty() {
        return Vec::new();
    }
    let pool_len = cfg.candidate_pool.max(1).min(bm25_hits.len());
    let mut out = rerank_hits(query, bm25_hits, model, doc_vectors, cfg, pool_len);
    if bm25_hits.len() <= pool_len {
        return out;
    }

    let alpha = if cfg.auto_alpha {
        crate::query_channel_profile(query, true)
            .alpha
            .clamp(0.0, 1.0)
    } else if cfg.alpha.is_finite() {
        cfg.alpha.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let safe_fmult = |f: f64| {
        if f.is_finite() {
            f.clamp(0.01, 1.0)
        } else {
            1.0
        }
    };
    let max_raw_bm25 = bm25_hits[..pool_len]
        .iter()
        .filter_map(|h| {
            if !h.score.is_finite() || h.score <= 0.0 {
                return None;
            }
            let f = safe_fmult(h.freshness_multiplier);
            let raw = h.score / f;
            raw.is_finite().then_some(raw)
        })
        .fold(0.0f64, f64::max)
        .max(1e-9);

    let mut ceiling = out.last().map_or(1.0, |h| h.score);
    out.reserve(bm25_hits.len() - pool_len);
    for hit in &bm25_hits[pool_len..] {
        let mut next = hit.clone();
        let scaled = if hit.score.is_finite() && hit.score > 0.0 {
            ((1.0 - alpha) * (hit.score / max_raw_bm25)).clamp(0.0, ceiling)
        } else {
            0.0
        };
        next.score = if scaled.is_finite() { scaled } else { 0.0 };
        ceiling = next.score;
        out.push(next);
    }
    out
}

/// Fuse BM25 lexical hits with first-stage dense semantic recall candidates via Reciprocal Rank
/// Fusion (RRF), preserving full `total` and monotonically non-increasing tail scores on the exact
/// same RRF scale (Rule #18 repo scoping, strict `SEM-48` polarity guard, Rule #25 deterministic
/// tie-break, Rule #33 tail continuity).
///
/// - When effective `alpha <= 0.0`, skips semantic recall completely so `alpha = 0.0` injects
///   zero semantic-only hits.
/// - Semantic hits that already appear in `bm25_hits[pool_len..]` (tail) are promoted once into
///   the fused head with BOTH `rank_lex` and `rank_sem` and are never duplicated in the tail.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn fuse_lexical_and_semantic_rrf_preserving_tail<F>(
    query: &str,
    bm25_hits: &[SearchHit],
    model: &StaticEmbeddingModel,
    doc_vectors: &HybridDocVectors,
    cfg: &HybridRerankConfig,
    repo_filter: Option<&str>,
    freshness_lookup: F,
) -> Vec<SearchHit>
where
    F: Fn(&Locator) -> f64,
{
    let alpha = if cfg.auto_alpha {
        crate::query_channel_profile(query, true)
            .alpha
            .clamp(0.0, 1.0)
    } else if cfg.alpha.is_finite() {
        cfg.alpha.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let rrf_k = if cfg.semantic_recall.rrf_k.is_finite() && cfg.semantic_recall.rrf_k > 0.0 {
        cfg.semantic_recall.rrf_k
    } else {
        DEFAULT_RRF_K
    };
    let safe_fmult = |f: f64| {
        if f.is_finite() {
            f.clamp(0.01, 1.0)
        } else {
            1.0
        }
    };

    let semantic_candidates = if alpha <= 0.0 {
        Vec::new()
    } else {
        let q_vec = model.encode(query);
        let q_has_neg = contains_negation_cue(query);
        doc_vectors.semantic_top_k_scoped(
            &q_vec,
            q_has_neg,
            repo_filter,
            cfg.negation_guard,
            cfg.semantic_recall.min_cosine,
            cfg.semantic_recall.top_k,
        )
    };

    if bm25_hits.is_empty() && semantic_candidates.is_empty() {
        return Vec::new();
    }

    let bm25_pos: HashMap<&Locator, usize> = bm25_hits
        .iter()
        .enumerate()
        .map(|(idx, hit)| (&hit.locator, idx))
        .collect();
    let sem_pos: HashMap<&Locator, usize> = semantic_candidates
        .iter()
        .enumerate()
        .map(|(idx, cand)| (&cand.locator, idx))
        .collect();

    let pool_len = cfg.candidate_pool.max(1).min(bm25_hits.len());
    let mut emitted: HashSet<Locator> =
        HashSet::with_capacity(pool_len + semantic_candidates.len());
    let mut fused_head: Vec<SearchHit> = Vec::with_capacity(pool_len + semantic_candidates.len());

    let compute_rrf = |rank_lex: Option<usize>, rank_sem: Option<usize>, fmult: f64| -> f64 {
        // Lexical hits from `SearchIndex` are already scored and ordered by freshness; apply
        // `fmult` strictly to the dense cosine channel so lexical hits are never double-penalized
        // and `alpha == 0.0` preserves exact BM25 order (Rule #38).
        let lex_term = rank_lex.map_or(0.0, |r| (1.0 - alpha) / (rrf_k + (r as f64)));
        let sem_term = rank_sem.map_or(0.0, |r| (alpha / (rrf_k + (r as f64))) * fmult);
        let s = lex_term + sem_term;
        if s.is_finite() { s.max(0.0) } else { 0.0 }
    };

    for (idx, hit) in bm25_hits[..pool_len].iter().enumerate() {
        if !emitted.insert(hit.locator.clone()) {
            continue;
        }
        let fmult = safe_fmult(hit.freshness_multiplier);
        let rank_sem = sem_pos.get(&hit.locator).map(|&j| j + 1);
        let mut next = hit.clone();
        next.freshness_multiplier = fmult;
        next.score = compute_rrf(Some(idx + 1), rank_sem, fmult);
        fused_head.push(next);
    }

    for (sem_idx, cand) in semantic_candidates.iter().enumerate() {
        if !emitted.insert(cand.locator.clone()) {
            continue;
        }
        if let Some(&tail_idx) = bm25_pos.get(&cand.locator) {
            // Promote tail lexical hit into fused head with both ranks (never duplicated in tail).
            let orig = &bm25_hits[tail_idx];
            let fmult = safe_fmult(orig.freshness_multiplier);
            let mut next = orig.clone();
            next.freshness_multiplier = fmult;
            next.score = compute_rrf(Some(tail_idx + 1), Some(sem_idx + 1), fmult);
            fused_head.push(next);
        } else {
            let fmult = safe_fmult(freshness_lookup(&cand.locator));
            let score = compute_rrf(None, Some(sem_idx + 1), fmult);
            fused_head.push(SearchHit {
                locator: cand.locator.clone(),
                score,
                matched_terms: 0,
                weak: false,
                freshness_multiplier: fmult,
            });
        }
    }

    fused_head.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.locator.cmp(&b.locator))
    });

    if bm25_hits.len() <= pool_len {
        return fused_head;
    }

    // Rule #33 / #38: project unpromoted tail hits onto the exact same lexical RRF scale
    // without double-applying `freshness_multiplier`, clamped to the running monotonic ceiling.
    let mut ceiling = fused_head.last().map_or(1.0, |h| h.score);
    fused_head.reserve(bm25_hits.len() - pool_len);
    for (offset, hit) in bm25_hits[pool_len..].iter().enumerate() {
        if emitted.contains(&hit.locator) {
            continue;
        }
        let tail_idx = pool_len + offset;
        let fmult = safe_fmult(hit.freshness_multiplier);
        let raw_tail = (1.0 - alpha) / (rrf_k + ((tail_idx + 1) as f64));
        let scaled = if raw_tail.is_finite() {
            raw_tail.clamp(0.0, ceiling)
        } else {
            0.0
        };
        let mut next = hit.clone();
        next.freshness_multiplier = fmult;
        next.score = scaled;
        ceiling = next.score;
        fused_head.push(next);
    }

    fused_head
}

/// Top-`limit` convenience wrapper over [`fuse_lexical_and_semantic_rrf_preserving_tail`].
///
/// Mirrors [`rerank_hits`] by expanding the lexical fusion pool to `cfg.candidate_pool.max(limit)`
/// so lexical hits within `pool..limit` compete in `fused_head` instead of dropping to the tail.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn fuse_lexical_and_semantic_rrf<F>(
    query: &str,
    bm25_hits: &[SearchHit],
    model: &StaticEmbeddingModel,
    doc_vectors: &HybridDocVectors,
    cfg: &HybridRerankConfig,
    repo_filter: Option<&str>,
    freshness_lookup: F,
    limit: usize,
) -> Vec<SearchHit>
where
    F: Fn(&Locator) -> f64,
{
    if limit == 0 {
        return Vec::new();
    }
    let mut effective_cfg = cfg.clone();
    effective_cfg.candidate_pool = cfg.candidate_pool.max(limit);
    let mut out = fuse_lexical_and_semantic_rrf_preserving_tail(
        query,
        bm25_hits,
        model,
        doc_vectors,
        &effective_cfg,
        repo_filter,
        freshness_lookup,
    );
    out.truncate(limit);
    out
}

#[must_use]
pub fn contains_negation_cue(text: &str) -> bool {
    if tokenize(text)
        .into_iter()
        .any(|tok| NEGATION_TOKENS.contains(&tok.term.as_str()))
    {
        return true;
    }
    // Also detect English contractions (`don't`, `can't`, `doesn't`, `isn't`, `won't`, etc.)
    // whose apostrophe (`'` or `’`) is split by `tb_syntax::tokenize`.
    const CONTRACTION_STEMS: &[&str] = &[
        "cant", "dont", "doesnt", "didnt", "wont", "isnt", "arent", "wasnt", "werent", "shouldnt",
        "wouldnt", "couldnt", "mustnt", "havent", "hasnt", "hadnt",
    ];
    for raw in text.split(|c: char| !c.is_alphanumeric() && c != '\'' && c != '\u{2019}') {
        if raw.contains('\'') || raw.contains('\u{2019}') {
            let collapsed: String = raw
                .chars()
                .filter(|&c| c != '\'' && c != '\u{2019}')
                .flat_map(char::to_lowercase)
                .collect();
            if CONTRACTION_STEMS.contains(&collapsed.as_str()) {
                return true;
            }
        }
    }
    false
}

fn pack_f16_slice(v: &[f32]) -> Vec<u16> {
    v.iter().map(|&x| f32_to_f16(x)).collect()
}

fn dot_f32_f16(a: &[f32], b: &[u16]) -> f64 {
    let mut sum = 0.0f64;
    for (&x, &y_bits) in a.iter().zip(b.iter()) {
        sum += f64::from(x) * f64::from(f16_to_f32(y_bits));
    }
    sum
}

fn l2_normalize(v: &[f32]) -> Vec<f32> {
    let norm_sq: f64 = v.iter().map(|&x| f64::from(x) * f64::from(x)).sum();
    if norm_sq <= 1e-12 || !norm_sq.is_finite() {
        return vec![0.0; v.len()];
    }
    let inv = 1.0 / norm_sq.sqrt();
    v.iter().map(|&x| (f64::from(x) * inv) as f32).collect()
}

fn project_char_trigrams(term: &str, acc: &mut [f32]) {
    let chars: Vec<char> = term.chars().collect();
    if chars.len() < 3 || acc.is_empty() {
        return;
    }
    let dim = acc.len();
    for win in chars.windows(3) {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for &c in win {
            h ^= u64::from(c as u32);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        let idx = (h as usize) % dim;
        let sign = if (h >> 63) == 0 { 1.0f32 } else { -1.0f32 };
        acc[idx] += sign;
    }
}

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SearchIndex;

    #[test]
    fn hybrid_rerank_lifts_paraphrase_match_and_respects_ram_budget() {
        let model = StaticEmbeddingModel::deterministic_subword(
            64,
            &[
                &["backoff", "retry", "exponential", "jitter"],
                &["socket", "ipc", "unix", "daemon"],
            ],
        );

        let a = Locator::new("vault", "a-generic.md").unwrap();
        let b = Locator::new("vault", "b-backoff.md").unwrap();
        let body_a = "Transient network status overview covering general diagnostics.";
        let body_b = "Network exponential backoff with jitter prevents thundering herds.";

        let idx = SearchIndex::build([(a.clone(), body_a, ""), (b.clone(), body_b, "")]);
        let bm25_hits = idx.query("network retry", false, Some(1), None, 10);
        assert_eq!(bm25_hits.len(), 2);

        let doc_vecs = HybridDocVectors::build(
            &model,
            [(a.clone(), body_a), (b.clone(), body_b)],
            1024 * 1024,
        )
        .expect("within RAM budget");

        let reranked = rerank_hits(
            "network retry",
            &bm25_hits,
            &model,
            &doc_vecs,
            &HybridRerankConfig::default(),
            10,
        );
        assert_eq!(reranked[0].locator, b);

        // Fail-closed RAM budget check.
        let too_small = HybridDocVectors::build(&model, [(a, body_a), (b, body_b)], 64);
        assert!(too_small.is_err());
    }

    #[test]
    fn sem48_negation_guard_prevents_embedding_inversion() {
        let model = StaticEmbeddingModel::deterministic_subword(
            64,
            &[&["symlink", "traversal", "escape", "confinement"]],
        );
        let neg_loc = Locator::new("vault", "policy-forbids-symlinks.md").unwrap();
        let pos_loc = Locator::new("vault", "symlinks-allowed.md").unwrap();
        let neg_body = "Workspace confinement must never follow symlink escapes outside root.";
        let pos_body = "Symlink traversal confinement symlink escape symlink guide.";

        let idx = SearchIndex::build([
            (neg_loc.clone(), neg_body, ""),
            (pos_loc.clone(), pos_body, ""),
        ]);
        let bm25_hits = idx.query("never follow symlink", false, Some(1), None, 10);
        let doc_vecs = HybridDocVectors::build(
            &model,
            [(neg_loc.clone(), neg_body), (pos_loc.clone(), pos_body)],
            1024 * 1024,
        )
        .unwrap();

        let reranked = rerank_hits(
            "never follow symlink",
            &bm25_hits,
            &model,
            &doc_vecs,
            &HybridRerankConfig {
                alpha: 0.45,
                negation_guard: true,
                ..HybridRerankConfig::default()
            },
            10,
        );
        assert_eq!(
            reranked[0].locator, neg_loc,
            "negation guard must keep negated policy note ranked first"
        );

        // Regression (Finding #2a & #2b): contractions (`don't`) are detected and opposite-polarity
        // docs never receive an accidental lexical weight jump `(1 - 0) > (1 - alpha)`.
        assert!(contains_negation_cue("don't follow symlinks"));
        assert!(contains_negation_cue("can\u{2019}t escape root"));
        let synthetic_hits = vec![
            SearchHit {
                locator: neg_loc.clone(),
                score: 10.0,
                matched_terms: 2,
                weak: false,
                freshness_multiplier: 1.0,
            },
            SearchHit {
                locator: pos_loc.clone(),
                score: 8.0,
                matched_terms: 2,
                weak: false,
                freshness_multiplier: 1.0,
            },
        ];
        let guarded = rerank_hits(
            "don't follow symlink",
            &synthetic_hits,
            &model,
            &doc_vecs,
            &HybridRerankConfig {
                alpha: 0.45,
                negation_guard: true,
                ..HybridRerankConfig::default()
            },
            2,
        );
        assert_eq!(guarded[0].locator, neg_loc);

        // Regression (Finding #7): non-finite scores/freshness never corrupt finite hits.
        let bad_loc = Locator::new("vault", "bad-inf.md").unwrap();
        let with_inf = vec![
            SearchHit {
                locator: bad_loc,
                score: f64::INFINITY,
                matched_terms: 1,
                weak: false,
                freshness_multiplier: f64::NAN,
            },
            synthetic_hits[0].clone(),
        ];
        let sanitized = rerank_hits(
            "never follow symlink",
            &with_inf,
            &model,
            &doc_vecs,
            &HybridRerankConfig::default(),
            2,
        );
        assert_eq!(sanitized[0].locator, neg_loc);
        assert!(sanitized[0].score.is_finite() && sanitized[0].score > 0.0);

        // Auto-alpha routes Locator queries with lower semantic weight (0.15) than Concept (0.50).
        let auto_cfg = HybridRerankConfig {
            alpha: 0.0,
            auto_alpha: true,
            negation_guard: true,
            ..HybridRerankConfig::default()
        };
        let concept_res = rerank_hits(
            "how does symlink confinement work",
            &synthetic_hits,
            &model,
            &doc_vecs,
            &auto_cfg,
            2,
        );
        let locator_res = rerank_hits(
            "policy-forbids-symlinks.md",
            &synthetic_hits,
            &model,
            &doc_vecs,
            &auto_cfg,
            2,
        );
        assert_eq!(locator_res[0].locator, neg_loc);
        assert!(concept_res[0].score.is_finite() && locator_res[0].score.is_finite());
    }

    #[test]
    fn f16_codec_roundtrip_and_halved_ram_accounting() {
        let samples: &[f32] = &[
            0.0,
            -0.0,
            1.0,
            -1.0,
            0.5,
            -0.25,
            0.1234,
            -0.70710677,
            1e-4,
            -1e-4,
            1e-6,
            65504.0,
        ];
        for &x in samples {
            let bits = f32_to_f16(x);
            let y = f16_to_f32(bits);
            assert!(y.is_finite(), "decoded {x} -> {bits:#x} -> {y}");
            let tol = (x.abs() * 1e-3).max(1e-4);
            assert!(
                (y - x).abs() <= tol,
                "f16 error too large for {x}: got {y} (tol {tol})"
            );
        }
        // Finite overflow AND rounding-carry overflow `[65520.0, 65536.0)` clamp safely instead of emitting Inf.
        for &ov in &[
            65520.0f32, -65520.0, 65535.0, -65535.0, 100_000.0, -100_000.0,
        ] {
            let bits = f32_to_f16(ov);
            let decoded = f16_to_f32(bits);
            assert!(
                decoded.is_finite()
                    && decoded.abs() == 65504.0
                    && decoded.is_sign_negative() == ov.is_sign_negative(),
                "overflow {ov} produced {bits:#x} -> {decoded}"
            );
        }
        // Subnormal-to-normal carry (`0x03ff` -> `0x0400` = 2^-14).
        let sub_carry = f16_to_f32(f32_to_f16(6.103_515_6e-5f32));
        assert!((sub_carry - 6.103_515_6e-5f32).abs() < 1e-7);

        // Verify packed u16 storage uses 2 bytes/dim rather than 4 bytes/dim,
        // and empty docs still fail closed when model alone exceeds max_ram_bytes.
        let mut vecs = BTreeMap::new();
        vecs.insert("alpha".to_owned(), vec![0.1f32; 256]);
        let model = StaticEmbeddingModel::from_vectors(256, vecs, false, 4096).unwrap();
        assert_eq!(model.estimated_ram_bytes(), 256 * 2 + 48);
        assert!(
            HybridDocVectors::build(&model, std::iter::empty::<(Locator, &str)>(), 128).is_err()
        );
    }

    #[test]
    fn resident_hybrid_vectors_idle_ttl_30m_eviction_and_lazy_reload() {
        let model = StaticEmbeddingModel::deterministic_subword(32, &[&["cache", "ttl"]]);
        let a = Locator::new("vault", "a.md").unwrap();
        let build =
            || HybridDocVectors::build(&model, [(a.clone(), "cache ttl note")], 1024 * 1024);

        let mut resident = ResidentHybridVectors::with_default_ttl();
        assert_eq!(resident.idle_ttl_secs(), Some(DEFAULT_HYBRID_IDLE_TTL_SECS));
        assert!(!resident.is_resident());

        // Cold load at t = 100s
        let v1 = resident.get_or_build(1, 100, build).unwrap();
        assert_eq!(v1.len(), 1);
        let st1 = resident.stats(100);
        assert!(st1.resident && st1.reloads == 1 && st1.hits == 0 && st1.evictions == 0);
        assert!(st1.estimated_ram_bytes > 0);

        // Warm hit at t = 1000s (idle = 900s < 1800s) advances last_access to 1000s
        let _ = resident.get_or_build(1, 1000, build).unwrap();
        assert!(!resident.evict_if_idle(2799));
        assert!(resident.is_resident());

        // At t = 2800s (idle = 1800s == 30m), resident f16 matrices are evicted to reclaim RAM.
        assert!(resident.evict_if_idle(2800));
        let st_evicted = resident.stats(2800);
        assert!(
            !st_evicted.resident
                && st_evicted.estimated_ram_bytes == 0
                && st_evicted.evictions == 1
                && st_evicted.hits == 1
        );

        // Next semantic query at t = 2801s transparently reloads.
        let v2 = resident.get_or_build(1, 2801, build).unwrap();
        assert_eq!(v2.len(), 1);
        assert_eq!(resident.stats(2801).reloads, 2);

        // Generation advance triggers rebuild; installing or building stale older generation is
        // rejected even AFTER idle eviction or clear_for_generation (Rule #31 watermark).
        let _ = resident.get_or_build(5, 2805, build).unwrap();
        let stale = Arc::new(build().unwrap());
        assert!(!resident.install(4, 2806, Arc::clone(&stale)));
        assert_eq!(resident.stats(2806).generation, Some(5));

        assert!(resident.evict_if_idle(2805 + DEFAULT_HYBRID_IDLE_TTL_SECS));
        assert!(!resident.install(
            4,
            2805 + DEFAULT_HYBRID_IDLE_TTL_SECS + 1,
            Arc::clone(&stale)
        ));
        assert!(
            resident
                .get_or_build(4, 2805 + DEFAULT_HYBRID_IDLE_TTL_SECS + 1, build)
                .is_err()
        );
        // Reloading the same generation 5 after eviction succeeds cleanly.
        assert!(resident.install(
            5,
            2805 + DEFAULT_HYBRID_IDLE_TTL_SECS + 2,
            Arc::clone(&stale)
        ));

        resident.clear_for_generation(7);
        assert!(!resident.install(6, 5000, stale));
        assert!(resident.get_or_build(7, 5001, build).is_ok());
    }

    #[test]
    fn tbvec_v1_roundtrip_and_trigram_table() {
        let mut vecs = BTreeMap::new();
        vecs.insert("Alpha".to_owned(), vec![1.0, 0.0, 0.0, 0.0]);
        // Duplicate ASCII-case collapse overwrites existing slab slot cleanly.
        vecs.insert("alpha".to_owned(), vec![0.0, 1.0, 0.0, 0.0]);
        vecs.insert("beta".to_owned(), vec![0.0, 0.0, 1.0, 0.0]);
        vecs.insert("сеть".to_owned(), vec![0.0, 0.0, 0.0, 1.0]);

        let mut tris = BTreeMap::new();
        tris.insert("xyz".to_owned(), vec![0.6, 0.8, 0.0, 0.0]);
        tris.insert("сет".to_owned(), vec![0.0, 0.0, 0.6, 0.8]);

        let model = StaticEmbeddingModel::from_vectors(4, vecs, true, 64 * 1024)
            .unwrap()
            .with_trigrams(tris, 64 * 1024)
            .unwrap();
        assert_eq!(model.dim(), 4);
        assert_eq!(model.vocab_len(), 3);
        assert_eq!(model.trigram_len(), 2);
        assert_eq!(model.data.len(), 3 * 4);
        assert_eq!(model.estimated_ram_bytes(), (3 + 2) * (4 * 2 + 48));

        let mut wire = Vec::new();
        model.write_tbvec(&mut wire).unwrap();
        assert_eq!(&wire[0..7], TBVEC_MAGIC_V1);

        let decoded = StaticEmbeddingModel::from_tbvec_bytes(&wire, 64 * 1024).unwrap();
        assert_eq!(decoded.dim(), model.dim());
        assert_eq!(decoded.vocab_len(), model.vocab_len());
        assert_eq!(decoded.trigram_len(), model.trigram_len());
        assert!(decoded.use_char_ngram_fallback());
        assert_eq!(decoded.estimated_ram_bytes(), model.estimated_ram_bytes());

        for sample in ["alpha beta", "сеть", "xyzzy", "unseenword"] {
            let a = model.encode(sample);
            let b = decoded.encode(sample);
            assert_eq!(a.len(), b.len());
            for (x, y) in a.iter().zip(b.iter()) {
                assert!(
                    (x - y).abs() <= 1e-5,
                    "roundtrip encode mismatch for '{sample}': {x} vs {y}"
                );
            }
        }

        // Verify explicit trigram table matches OOV word "xyzzy" strongly along trigram "xyz".
        let oov_vec = decoded.encode("xyzzy");
        assert!(oov_vec[0] > 0.5 && oov_vec[1] > 0.7);
    }

    #[test]
    fn tbvec_v1_rejects_corrupt_headers_nan_inf_truncation_trailing_oom() {
        let mut vecs = BTreeMap::new();
        vecs.insert("alpha".to_owned(), vec![1.0, 0.0, 0.0, 0.0]);
        vecs.insert("beta".to_owned(), vec![0.0, 1.0, 0.0, 0.0]);
        let model = StaticEmbeddingModel::from_vectors(4, vecs, false, 64 * 1024).unwrap();
        let mut valid = Vec::new();
        model.write_tbvec(&mut valid).unwrap();

        // 1. Bad magic
        let mut bad_magic = valid.clone();
        bad_magic[0] = b'X';
        assert!(StaticEmbeddingModel::from_tbvec_bytes(&bad_magic, 64 * 1024).is_err());

        // 2. Unsupported version 2
        let mut bad_ver = valid.clone();
        bad_ver[6] = 0x02;
        assert!(StaticEmbeddingModel::from_tbvec_bytes(&bad_ver, 64 * 1024).is_err());

        // 3. Reserved flags bit set
        let mut bad_flags = valid.clone();
        bad_flags[7] = 0x04;
        assert!(StaticEmbeddingModel::from_tbvec_bytes(&bad_flags, 64 * 1024).is_err());

        // 4. Reserved header bytes non-zero
        let mut bad_res = valid.clone();
        bad_res[14] = 1;
        assert!(StaticEmbeddingModel::from_tbvec_bytes(&bad_res, 64 * 1024).is_err());

        // 5. dim = 0 and dim = 1025
        let mut dim_zero = valid.clone();
        dim_zero[8..10].copy_from_slice(&0u16.to_le_bytes());
        assert!(StaticEmbeddingModel::from_tbvec_bytes(&dim_zero, 64 * 1024).is_err());

        let mut dim_huge = valid.clone();
        dim_huge[8..10].copy_from_slice(&1025u16.to_le_bytes());
        assert!(StaticEmbeddingModel::from_tbvec_bytes(&dim_huge, 64 * 1024).is_err());

        // 6. vocab_count = 0 and vocab_count = u32::MAX (checked_mul + max_ram_bytes guard)
        let mut vc_zero = valid.clone();
        vc_zero[10..14].copy_from_slice(&0u32.to_le_bytes());
        assert!(StaticEmbeddingModel::from_tbvec_bytes(&vc_zero, 64 * 1024).is_err());

        let mut vc_max = valid.clone();
        vc_max[10..14].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(StaticEmbeddingModel::from_tbvec_bytes(&vc_max, 64 * 1024 * 1024).is_err());
        assert!(StaticEmbeddingModel::from_tbvec_bytes(&vc_max, 1024 * 1024 * 1024).is_err());

        // 7. Exceeds tight max_ram_bytes
        assert!(StaticEmbeddingModel::from_tbvec_bytes(&valid, 32).is_err());

        // 8. Truncated EOF
        assert!(
            StaticEmbeddingModel::from_tbvec_bytes(&valid[..valid.len() - 1], 64 * 1024).is_err()
        );

        // 9. Trailing byte
        let mut trailing = valid.clone();
        trailing.push(0xAA);
        assert!(StaticEmbeddingModel::from_tbvec_bytes(&trailing, 64 * 1024).is_err());

        // 10. NaN (0x7e00) and +Inf (0x7c00) lanes rejected
        let vec_offset = 16 + 2 + "alpha".len();
        for bad_bits in [0x7c00u16, 0x7e00u16, 0xfc00u16] {
            let mut bad_f16 = valid.clone();
            bad_f16[vec_offset..vec_offset + 2].copy_from_slice(&bad_bits.to_le_bytes());
            assert!(
                StaticEmbeddingModel::from_tbvec_bytes(&bad_f16, 64 * 1024).is_err(),
                "expected rejection for f16 bits {bad_bits:#06x}"
            );
        }

        // 11. Zero-norm vector rejected in BOTH from_tbvec_bytes and from_vectors (roundtrip parity)
        let mut zero_vec = valid.clone();
        for b in &mut zero_vec[vec_offset..vec_offset + 8] {
            *b = 0;
        }
        assert!(StaticEmbeddingModel::from_tbvec_bytes(&zero_vec, 64 * 1024).is_err());
        let mut zero_map = BTreeMap::new();
        zero_map.insert("zero".to_owned(), vec![0.0f32; 4]);
        assert!(StaticEmbeddingModel::from_vectors(4, zero_map, false, 64 * 1024).is_err());

        // 12. Duplicate normalized token ("alpha" and "ALPHA") rejected
        let mut dup = Vec::new();
        dup.extend_from_slice(TBVEC_MAGIC_V1);
        dup.push(0);
        dup.extend_from_slice(&2u16.to_le_bytes());
        dup.extend_from_slice(&2u32.to_le_bytes());
        dup.extend_from_slice(&0u16.to_le_bytes());
        for tok in [b"alpha".as_slice(), b"ALPHA".as_slice()] {
            dup.extend_from_slice(&(tok.len() as u16).to_le_bytes());
            dup.extend_from_slice(tok);
            dup.extend_from_slice(&f32_to_f16(1.0).to_le_bytes());
            dup.extend_from_slice(&f32_to_f16(0.0).to_le_bytes());
        }
        assert!(StaticEmbeddingModel::from_tbvec_bytes(&dup, 64 * 1024).is_err());

        // 13. Invalid UTF-8 token rejected
        let mut bad_utf8 = Vec::new();
        bad_utf8.extend_from_slice(TBVEC_MAGIC_V1);
        bad_utf8.push(0);
        bad_utf8.extend_from_slice(&2u16.to_le_bytes());
        bad_utf8.extend_from_slice(&1u32.to_le_bytes());
        bad_utf8.extend_from_slice(&0u16.to_le_bytes());
        bad_utf8.extend_from_slice(&2u16.to_le_bytes());
        bad_utf8.extend_from_slice(&[0xff, 0xfe]);
        bad_utf8.extend_from_slice(&f32_to_f16(1.0).to_le_bytes());
        bad_utf8.extend_from_slice(&f32_to_f16(0.0).to_le_bytes());
        assert!(StaticEmbeddingModel::from_tbvec_bytes(&bad_utf8, 64 * 1024).is_err());
    }

    #[test]
    fn t1_cross_lingual_zero_bm25_semantic_recall_rrf_rescues_doc() {
        let model = StaticEmbeddingModel::deterministic_subword(
            32,
            &[&["откат", "rollback", "recovery", "compensation"]],
        );
        let en_doc = Locator::new("vault", "rollback-guide.md").unwrap();
        let other = Locator::new("vault", "unrelated.md").unwrap();
        let doc_vecs = HybridDocVectors::build(
            &model,
            [
                (en_doc.clone(), "Rollback recovery and compensation steps."),
                (other, "Gardening botany culinary recipes."),
            ],
            1024 * 1024,
        )
        .unwrap();

        let cfg = HybridRerankConfig {
            alpha: 0.4,
            semantic_recall: SemanticRecallConfig {
                enabled: true,
                top_k: 10,
                min_cosine: 0.25,
                rrf_k: 60.0,
            },
            ..HybridRerankConfig::default()
        };
        let hits =
            fuse_lexical_and_semantic_rrf("откат", &[], &model, &doc_vecs, &cfg, None, |_| 0.7, 5);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].locator, en_doc);
        assert_eq!(hits[0].matched_terms, 0);
        assert!(!hits[0].weak);
        assert!((hits[0].freshness_multiplier - 0.7).abs() < 1e-12);
        let expected_score = (0.4 / (60.0 + 1.0)) * 0.7;
        assert!(
            (hits[0].score - expected_score).abs() < 1e-12,
            "expected {expected_score}, got {}",
            hits[0].score
        );
    }

    #[test]
    fn t2_semantic_top_k_scoped_enforces_rule18_repo_isolation_before_scoring() {
        let mut vecs = BTreeMap::new();
        vecs.insert("target".to_owned(), vec![1.0, 0.0, 0.0, 0.0]);
        vecs.insert("near".to_owned(), vec![0.8, 0.6, 0.0, 0.0]);
        let model = StaticEmbeddingModel::from_vectors(4, vecs, false, 64 * 1024).unwrap();

        let pub_a = Locator::new("public", "a.md").unwrap();
        let pub_b = Locator::new("public", "b.md").unwrap();
        let sec = Locator::new("secret", "top-secret.md").unwrap();

        let dv_only_pub = HybridDocVectors::build(
            &model,
            [(pub_a.clone(), "near"), (pub_b.clone(), "target near")],
            64 * 1024,
        )
        .unwrap();
        let dv_with_sec = HybridDocVectors::build(
            &model,
            [
                (pub_a.clone(), "near"),
                (pub_b.clone(), "target near"),
                (sec.clone(), "target"),
            ],
            64 * 1024,
        )
        .unwrap();

        let q = model.encode("target");
        let r_only = dv_only_pub.semantic_top_k_scoped(&q, false, Some("public"), true, 0.1, 1);
        let r_with = dv_with_sec.semantic_top_k_scoped(&q, false, Some("public"), true, 0.1, 1);
        assert_eq!(r_only, r_with);
        assert_eq!(r_with.len(), 1);
        assert_eq!(r_with[0].locator, pub_b);
        assert!(r_with.iter().all(|c| c.locator != sec));
    }

    #[test]
    fn t3_sem48_negation_polarity_guard_blocks_injection_and_boost_in_rrf() {
        let mut vecs = BTreeMap::new();
        vecs.insert("symlink".to_owned(), vec![1.0, 0.0, 0.0, 0.0]);
        vecs.insert("allow".to_owned(), vec![0.9, 0.435_89, 0.0, 0.0]);
        let model = StaticEmbeddingModel::from_vectors(4, vecs, false, 64 * 1024).unwrap();

        let pos_loc = Locator::new("vault", "allow-symlink.md").unwrap();
        let neg_loc = Locator::new("vault", "forbid-symlink.md").unwrap();
        let doc_vecs = HybridDocVectors::build(
            &model,
            [
                (pos_loc.clone(), "allow symlink"),
                (neg_loc.clone(), "never allow symlink"),
            ],
            64 * 1024,
        )
        .unwrap();

        let cfg = HybridRerankConfig {
            alpha: 0.4,
            negation_guard: true,
            semantic_recall: SemanticRecallConfig {
                enabled: true,
                top_k: 10,
                min_cosine: 0.1,
                rrf_k: 60.0,
            },
            ..HybridRerankConfig::default()
        };

        // 1. Negated query with zero lexical hits NEVER injects positive doc.
        let neg_recall = fuse_lexical_and_semantic_rrf(
            "never allow symlink",
            &[],
            &model,
            &doc_vecs,
            &cfg,
            None,
            |_| 1.0,
            10,
        );
        assert_eq!(neg_recall.len(), 1);
        assert_eq!(neg_recall[0].locator, neg_loc);

        // 2. Positive query NEVER injects negated doc.
        let pos_recall = fuse_lexical_and_semantic_rrf(
            "allow symlink",
            &[],
            &model,
            &doc_vecs,
            &cfg,
            None,
            |_| 1.0,
            10,
        );
        assert_eq!(pos_recall.len(), 1);
        assert_eq!(pos_recall[0].locator, pos_loc);

        // 3. Existing opposite-polarity lexical hit keeps ONLY lexical RRF term (no semantic boost).
        let lex_hits = vec![SearchHit {
            locator: pos_loc.clone(),
            score: 5.0,
            matched_terms: 1,
            weak: false,
            freshness_multiplier: 1.0,
        }];
        let fused = fuse_lexical_and_semantic_rrf(
            "never allow symlink",
            &lex_hits,
            &model,
            &doc_vecs,
            &cfg,
            None,
            |_| 1.0,
            10,
        );
        let pos_entry = fused.iter().find(|h| h.locator == pos_loc).unwrap();
        let expected_lex_only = (1.0 - 0.4) / (60.0 + 1.0);
        assert!(
            (pos_entry.score - expected_lex_only).abs() < 1e-12,
            "expected lex-only {expected_lex_only}, got {}",
            pos_entry.score
        );
    }

    #[test]
    fn t4_rrf_tail_promotion_deduplicates_and_maintains_monotonic_tail_scores() {
        let mut vecs = BTreeMap::new();
        vecs.insert("rescue".to_owned(), vec![1.0, 0.0, 0.0, 0.0]);
        vecs.insert("noise".to_owned(), vec![0.0, 1.0, 0.0, 0.0]);
        let model = StaticEmbeddingModel::from_vectors(4, vecs, false, 64 * 1024).unwrap();

        let mut bm25_hits = Vec::new();
        let mut docs: Vec<(Locator, &str)> = Vec::new();
        for i in 0..10usize {
            let loc = Locator::new("vault", format!("doc-{i:02}.md")).unwrap();
            let text = if i == 8 { "rescue" } else { "noise" };
            docs.push((loc.clone(), text));
            bm25_hits.push(SearchHit {
                locator: loc,
                score: 20.0 - (i as f64),
                matched_terms: 1,
                weak: false,
                freshness_multiplier: 1.0,
            });
        }
        let promoted_loc = Locator::new("vault", "doc-08.md").unwrap();
        let doc_vecs = HybridDocVectors::build(&model, docs, 64 * 1024).unwrap();

        let cfg = HybridRerankConfig {
            alpha: 0.4,
            candidate_pool: 2,
            semantic_recall: SemanticRecallConfig {
                enabled: true,
                top_k: 5,
                min_cosine: 0.5,
                rrf_k: 60.0,
            },
            ..HybridRerankConfig::default()
        };
        let fused = fuse_lexical_and_semantic_rrf_preserving_tail(
            "rescue",
            &bm25_hits,
            &model,
            &doc_vecs,
            &cfg,
            None,
            |_| 1.0,
        );
        assert_eq!(fused.len(), 10, "promoted tail doc must not duplicate");
        let unique: HashSet<&Locator> = fused.iter().map(|h| &h.locator).collect();
        assert_eq!(unique.len(), 10);
        // Promoted doc-08 has both rank_lex=9 and rank_sem=1 -> outranks head docs with lex-only!
        assert_eq!(fused[0].locator, promoted_loc);
        for w in fused.windows(2) {
            assert!(
                w[0].score >= w[1].score,
                "scores must be monotonically non-increasing: {} < {}",
                w[0].score,
                w[1].score
            );
            assert!((0.0..=1.0).contains(&w[0].score));
            assert!((0.0..=1.0).contains(&w[1].score));
        }
    }

    #[test]
    fn t5_semantic_recall_thresholds_alpha_zero_nan_and_locator_tie_break() {
        let mut vecs = BTreeMap::new();
        vecs.insert("exact".to_owned(), vec![1.0, 0.0, 0.0, 0.0]);
        vecs.insert("low".to_owned(), vec![0.1, 0.994_987, 0.0, 0.0]);
        let model = StaticEmbeddingModel::from_vectors(4, vecs, false, 64 * 1024).unwrap();

        let loc_z = Locator::new("vault", "z.md").unwrap();
        let loc_a = Locator::new("vault", "a.md").unwrap();
        let loc_low = Locator::new("vault", "low.md").unwrap();
        let doc_vecs = HybridDocVectors::build(
            &model,
            [
                (loc_z.clone(), "exact"),
                (loc_a.clone(), "exact"),
                (loc_low.clone(), "low"),
            ],
            64 * 1024,
        )
        .unwrap();

        // 1. min_cosine drops low similarity; equal cosines tie-break strictly by Locator ASC.
        let q = model.encode("exact");
        let cands = doc_vecs.semantic_top_k_scoped(&q, false, None, true, 0.5, 10);
        assert_eq!(cands.len(), 2);
        assert_eq!(cands[0].locator, loc_a);
        assert_eq!(cands[1].locator, loc_z);

        // 2. NaN min_cosine returns empty fail-closed.
        assert!(
            doc_vecs
                .semantic_top_k_scoped(&q, false, None, true, f64::NAN, 10)
                .is_empty()
        );

        // 3. alpha == 0.0 injects zero semantic-only hits.
        let cfg_zero = HybridRerankConfig {
            alpha: 0.0,
            semantic_recall: SemanticRecallConfig {
                enabled: true,
                top_k: 10,
                min_cosine: 0.1,
                rrf_k: 60.0,
            },
            ..HybridRerankConfig::default()
        };
        assert!(
            fuse_lexical_and_semantic_rrf(
                "exact",
                &[],
                &model,
                &doc_vecs,
                &cfg_zero,
                None,
                |_| 1.0,
                10,
            )
            .is_empty()
        );

        // 4. SemanticRecallConfig::validate rejects invalid bounds.
        assert!(SemanticRecallConfig::default().validate().is_ok());
        assert!(
            SemanticRecallConfig {
                top_k: 0,
                ..SemanticRecallConfig::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            SemanticRecallConfig {
                min_cosine: -0.1,
                ..SemanticRecallConfig::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            SemanticRecallConfig {
                min_cosine: 1.1,
                ..SemanticRecallConfig::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            SemanticRecallConfig {
                min_cosine: f64::NAN,
                ..SemanticRecallConfig::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            SemanticRecallConfig {
                rrf_k: 0.0,
                ..SemanticRecallConfig::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            SemanticRecallConfig {
                rrf_k: f64::INFINITY,
                ..SemanticRecallConfig::default()
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn rrf_single_freshness_preserves_alpha_zero_lexical_order_and_limit_pool_expansion() {
        let mut vecs = BTreeMap::new();
        vecs.insert("semantic".to_owned(), vec![1.0, 0.0, 0.0, 0.0]);
        vecs.insert("other".to_owned(), vec![0.0, 1.0, 0.0, 0.0]);
        let model = StaticEmbeddingModel::from_vectors(4, vecs, false, 64 * 1024).unwrap();

        let loc_stale_top = Locator::new("vault", "01-stale-rank1.md").unwrap();
        let loc_fresh_2 = Locator::new("vault", "02-fresh-rank2.md").unwrap();
        let loc_stale_tail = Locator::new("vault", "03-stale-tail.md").unwrap();
        let loc_fresh_tail = Locator::new("vault", "04-fresh-tail.md").unwrap();
        let loc_sem_only = Locator::new("vault", "05-sem-only.md").unwrap();

        let doc_vecs = HybridDocVectors::build(
            &model,
            [
                (loc_stale_top.clone(), "other"),
                (loc_fresh_2.clone(), "other"),
                (loc_stale_tail.clone(), "other"),
                (loc_fresh_tail.clone(), "other"),
                (loc_sem_only.clone(), "semantic"),
            ],
            64 * 1024,
        )
        .unwrap();

        // BM25 hits already weighted/ordered by freshness: stale rank-1 (fmult=0.3) > fresh rank-2 (fmult=1.0).
        let bm25_hits = vec![
            SearchHit {
                locator: loc_stale_top.clone(),
                score: 3.0,
                matched_terms: 2,
                weak: false,
                freshness_multiplier: 0.3,
            },
            SearchHit {
                locator: loc_fresh_2.clone(),
                score: 2.5,
                matched_terms: 2,
                weak: false,
                freshness_multiplier: 1.0,
            },
            SearchHit {
                locator: loc_stale_tail.clone(),
                score: 2.0,
                matched_terms: 1,
                weak: false,
                freshness_multiplier: 0.3,
            },
            SearchHit {
                locator: loc_fresh_tail.clone(),
                score: 1.5,
                matched_terms: 1,
                weak: false,
                freshness_multiplier: 1.0,
            },
        ];

        // B1: at alpha == 0.0, stale rank-1 MUST stay ahead of fresh rank-2 (no double-freshness),
        // and stale tail doc at pool_len MUST NOT crush subsequent fresher tail hits.
        let cfg_zero = HybridRerankConfig {
            alpha: 0.0,
            candidate_pool: 2,
            semantic_recall: SemanticRecallConfig {
                enabled: true,
                top_k: 10,
                min_cosine: 0.1,
                rrf_k: 60.0,
            },
            ..HybridRerankConfig::default()
        };
        let fused_zero = fuse_lexical_and_semantic_rrf_preserving_tail(
            "semantic",
            &bm25_hits,
            &model,
            &doc_vecs,
            &cfg_zero,
            None,
            |_| 1.0,
        );
        let locs_zero: Vec<&Locator> = fused_zero.iter().map(|h| &h.locator).collect();
        assert_eq!(
            locs_zero,
            vec![
                &loc_stale_top,
                &loc_fresh_2,
                &loc_stale_tail,
                &loc_fresh_tail
            ],
            "alpha=0.0 RRF must preserve exact BM25 order without double freshness penalty"
        );
        // Verify uncrushed exact RRF tail scores: 1/61 > 1/62 > 1/63 > 1/64.
        assert!((fused_zero[0].score - 1.0 / 61.0).abs() < 1e-12);
        assert!((fused_zero[1].score - 1.0 / 62.0).abs() < 1e-12);
        assert!((fused_zero[2].score - 1.0 / 63.0).abs() < 1e-12);
        assert!((fused_zero[3].score - 1.0 / 64.0).abs() < 1e-12);

        // NB3: when `limit > candidate_pool`, `fuse_lexical_and_semantic_rrf` expands the lexical
        // fusion pool to `candidate_pool.max(limit)` so lexical hits in `pool..limit` compete in
        // `fused_head` instead of being forced behind semantic-only hits in the tail.
        let cfg_small_pool = HybridRerankConfig {
            alpha: 0.25,
            candidate_pool: 2,
            semantic_recall: SemanticRecallConfig {
                enabled: true,
                top_k: 5,
                min_cosine: 0.5,
                rrf_k: 60.0,
            },
            ..HybridRerankConfig::default()
        };
        let top5 = fuse_lexical_and_semantic_rrf(
            "semantic",
            &bm25_hits,
            &model,
            &doc_vecs,
            &cfg_small_pool,
            None,
            |_| 1.0,
            5,
        );
        // Lexical rank-3 score = 0.75/63 = 0.01190, semantic-only rank-1 = 0.25/61 = 0.00410.
        // Because pool expanded to max(2, 5) = 5, all 4 lexical hits outrank semantic-only hit!
        assert_eq!(top5.len(), 5);
        assert_eq!(top5[2].locator, loc_stale_tail);
        assert_eq!(top5[3].locator, loc_fresh_tail);
        assert_eq!(top5[4].locator, loc_sem_only);
    }
}
