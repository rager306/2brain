//! Application-layer runtime controller for optional F16 resident hybrid embeddings
//! (`--features hybrid-rerank`, idle TTL `30m` eviction + transparent lazy reload).
//!
//! Keeps `tb-search::hybrid` pure-domain (`0` I/O, `0` system clocks, Miri-clean) by owning the
//! monotonic [`Instant`] epoch here and enforcing lock-inside Generation fences (Rule #9 / #31).

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use tb_search::SearchHit;
use tb_search::hybrid::{
    HybridCacheStats, HybridDocVectors, HybridRerankConfig, ResidentHybridVectors,
    StaticEmbeddingModel, fuse_lexical_and_semantic_rrf,
    fuse_lexical_and_semantic_rrf_preserving_tail, rerank_hits, rerank_hits_preserving_tail,
};

use crate::{App, AppError, WorkspaceStore, search_doc};

static NEXT_HYBRID_RUNTIME_ID: AtomicU64 = AtomicU64::new(1);

pub(crate) struct HybridRerankRuntime {
    runtime_id: u64,
    model: Arc<StaticEmbeddingModel>,
    config: HybridRerankConfig,
    epoch: Instant,
    cache: ResidentHybridVectors,
}

impl HybridRerankRuntime {
    pub(crate) fn new(model: Arc<StaticEmbeddingModel>, config: HybridRerankConfig) -> Self {
        let cache = ResidentHybridVectors::from_config_ttl(config.idle_ttl_secs);
        let runtime_id = NEXT_HYBRID_RUNTIME_ID.fetch_add(1, Ordering::Relaxed);
        Self {
            runtime_id,
            model,
            config,
            epoch: Instant::now(),
            cache,
        }
    }

    pub(crate) fn clear_for_generation(&mut self, next_gen: u64) {
        self.cache.clear_for_generation(next_gen);
    }
}

impl<W: WorkspaceStore> App<W> {
    /// Configure an optional in-process static-embedding hybrid reranker whose resident packed
    /// f16 document vectors are evicted after `config.idle_ttl_secs` (`1800s` = `30m` default)
    /// of inactivity and lazily rebuilt on the next semantic query.
    pub fn configure_hybrid_reranker(
        &self,
        model: Arc<StaticEmbeddingModel>,
        config: HybridRerankConfig,
    ) {
        if let Ok(mut guard) = self.hybrid_runtime.lock() {
            *guard = Some(HybridRerankRuntime::new(model, config));
        }
    }

    /// Disable the optional hybrid reranker and immediately drop any resident f16 matrices.
    pub fn disable_hybrid_reranker(&self) {
        if let Ok(mut guard) = self.hybrid_runtime.lock() {
            *guard = None;
        }
    }

    /// Evict resident f16 vectors if they have been idle for at least `idle_ttl_secs`.
    #[must_use]
    pub fn evict_idle_hybrid_vectors(&self) -> bool {
        let Ok(mut guard) = self.hybrid_runtime.lock() else {
            return false;
        };
        let Some(rt) = guard.as_mut() else {
            return false;
        };
        let now_secs = rt.epoch.elapsed().as_secs();
        rt.cache.evict_if_idle(now_secs)
    }

    /// Evict resident f16 vectors using an explicit monotonic second tick (deterministic tests &
    /// external schedulers).
    #[must_use]
    pub fn evict_idle_hybrid_vectors_at(&self, now_secs: u64) -> bool {
        let Ok(mut guard) = self.hybrid_runtime.lock() else {
            return false;
        };
        let Some(rt) = guard.as_mut() else {
            return false;
        };
        rt.cache.evict_if_idle(now_secs)
    }

    /// Return current telemetry for the resident f16 vector cache, or `None` when unconfigured.
    #[must_use]
    pub fn hybrid_cache_stats(&self) -> Option<HybridCacheStats> {
        let guard = self.hybrid_runtime.lock().ok()?;
        let rt = guard.as_ref()?;
        Some(rt.cache.stats(rt.epoch.elapsed().as_secs()))
    }

    /// Return resident f16 cache telemetry at an explicit monotonic second tick.
    #[must_use]
    pub fn hybrid_cache_stats_at(&self, now_secs: u64) -> Option<HybridCacheStats> {
        let guard = self.hybrid_runtime.lock().ok()?;
        let rt = guard.as_ref()?;
        Some(rt.cache.stats(now_secs))
    }

    /// Return `true` when an optional hybrid reranker is currently configured.
    #[must_use]
    pub fn hybrid_rerank_configured(&self) -> bool {
        self.hybrid_runtime
            .lock()
            .ok()
            .is_some_and(|guard| guard.is_some())
    }

    /// Single-lock fast-exit helper for `App::search_with_options`: returns `None` immediately
    /// when no hybrid reranker is configured (preserving bit-exact BM25 wire parity), or
    /// `Some(hits)` using the exact same `snap`, preserving normalized monotonic tail scores
    /// across `candidate_pool` boundaries, supporting optional first-stage semantic recall + RRF
    /// fusion, and falling back to O(pool) on-the-fly rerank if runtime vault growth exceeds
    /// `max_ram_bytes` (eliminating Rule #18 cross-repo RAM oracles and per-query O(N) rebuilds).
    pub(crate) fn try_hybrid_rerank_hits_on_snapshot(
        &self,
        snap: &crate::VaultSnapshot,
        query: &str,
        bm25_hits: &[SearchHit],
        repo: Option<&str>,
        reference_days: Option<i64>,
        apply_freshness: bool,
    ) -> Option<Vec<SearchHit>> {
        match self.hybrid_rerank_hits_on_snapshot_impl(
            snap,
            query,
            bm25_hits,
            repo,
            reference_days,
            apply_freshness,
            None,
            None,
        ) {
            Ok(reranked) => Some(reranked),
            Err(AppError::Unsupported(_)) => None,
            Err(_) => None,
        }
    }

    /// Rerank BM25 [`SearchHit`]s computed from a specific `snap` (avoiding snapshot TOCTOU
    /// between lexical search and vector lookup), preserving normalized monotonic tail scores
    /// beyond `candidate_pool` so `total` and pagination remain intact.
    pub fn hybrid_rerank_hits_on_snapshot(
        &self,
        snap: &crate::VaultSnapshot,
        query: &str,
        bm25_hits: &[SearchHit],
    ) -> Result<Vec<SearchHit>, AppError> {
        self.hybrid_rerank_hits_on_snapshot_impl(
            snap,
            query,
            bm25_hits,
            None,
            snap.search.default_reference_days(),
            true,
            None,
            None,
        )
    }

    /// Rerank BM25 [`SearchHit`]s using the configured hybrid model, lazily rebuilding resident
    /// f16 document vectors if cold, expired by idle TTL, or invalidated by a snapshot swap.
    pub fn hybrid_rerank_hits(
        &self,
        query: &str,
        bm25_hits: &[SearchHit],
        limit: usize,
    ) -> Result<Vec<SearchHit>, AppError> {
        let snap = self.snapshot();
        self.hybrid_rerank_hits_on_snapshot_impl(
            &snap,
            query,
            bm25_hits,
            None,
            snap.search.default_reference_days(),
            true,
            Some(limit),
            None,
        )
    }

    /// Rerank BM25 [`SearchHit`]s using an explicit monotonic second tick for idle-TTL accounting.
    pub fn hybrid_rerank_hits_at(
        &self,
        query: &str,
        bm25_hits: &[SearchHit],
        limit: usize,
        now_secs: u64,
    ) -> Result<Vec<SearchHit>, AppError> {
        let snap = self.snapshot();
        self.hybrid_rerank_hits_on_snapshot_impl(
            &snap,
            query,
            bm25_hits,
            None,
            snap.search.default_reference_days(),
            true,
            Some(limit),
            Some(now_secs),
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal helper carries snapshot, query, hits, scope, freshness, limit, and test clock explicitly"
    )]
    fn hybrid_rerank_hits_on_snapshot_impl(
        &self,
        snap: &crate::VaultSnapshot,
        query: &str,
        bm25_hits: &[SearchHit],
        repo: Option<&str>,
        reference_days: Option<i64>,
        apply_freshness: bool,
        limit: Option<usize>,
        explicit_now: Option<u64>,
    ) -> Result<Vec<SearchHit>, AppError> {
        let gen_before = snap.generation;

        // Fast path: read runtime_id + epoch-consistent timestamp inside the lock, clone Arc
        // handles, and release the mutex BEFORE running cosine reranking so readers never serialize.
        let (runtime_id, model, config, cached) = {
            let mut guard = self
                .hybrid_runtime
                .lock()
                .map_err(|_| AppError::Io("hybrid runtime lock poisoned".into()))?;
            let Some(rt) = guard.as_mut() else {
                return Err(AppError::Unsupported(
                    "hybrid reranker is not configured".into(),
                ));
            };
            // Zero-hit fast exit when first-stage semantic recall is disabled (zero cache touch/build).
            if bm25_hits.is_empty() && !rt.config.semantic_recall.enabled {
                return Ok(Vec::new());
            }
            let now_secs = explicit_now.unwrap_or_else(|| rt.epoch.elapsed().as_secs());
            let cached = rt.cache.get_if_fresh(gen_before.0, now_secs);
            (
                rt.runtime_id,
                Arc::clone(&rt.model),
                rt.config.clone(),
                cached,
            )
        };

        let apply_hybrid = |dv: &HybridDocVectors| -> Vec<SearchHit> {
            if config.semantic_recall.enabled {
                let freshness_lookup = |loc: &tb_contracts::Locator| {
                    snap.search
                        .freshness_multiplier_for(loc, reference_days, apply_freshness)
                };
                match limit {
                    Some(lim) => fuse_lexical_and_semantic_rrf(
                        query,
                        bm25_hits,
                        &model,
                        dv,
                        &config,
                        repo,
                        freshness_lookup,
                        lim,
                    ),
                    None => fuse_lexical_and_semantic_rrf_preserving_tail(
                        query,
                        bm25_hits,
                        &model,
                        dv,
                        &config,
                        repo,
                        freshness_lookup,
                    ),
                }
            } else {
                match limit {
                    Some(lim) => rerank_hits(query, bm25_hits, &model, dv, &config, lim),
                    None => rerank_hits_preserving_tail(query, bm25_hits, &model, dv, &config),
                }
            }
        };

        if let Some(dv) = cached {
            return Ok(apply_hybrid(&dv));
        }

        // O(1) RAM budget pre-check BEFORE copying all snapshot texts: if runtime vault growth
        // (including in any revoked repository, Rule #18) exceeds `max_ram_bytes`, gracefully skip
        // full-corpus semantic recall and encode ONLY the already-scoped top `candidate_pool` hits
        // on the fly (bounded O(pool), zero OOM, zero cache install).
        if HybridDocVectors::estimated_total_bytes(&model, snap.files.len()) > config.max_ram_bytes
        {
            if bm25_hits.is_empty() {
                return Ok(Vec::new());
            }
            let pool_len = match limit {
                Some(lim) => config.candidate_pool.max(lim).min(bm25_hits.len()),
                None => config.candidate_pool.max(1).min(bm25_hits.len()),
            };
            let pool_docs: Vec<(tb_contracts::Locator, String)> = bm25_hits[..pool_len]
                .iter()
                .filter_map(|h| {
                    snap.files
                        .get(&h.locator)
                        .map(|f| (h.locator.clone(), search_doc::render_hybrid_doc_text(f)))
                })
                .collect();
            let on_the_fly = HybridDocVectors::build(
                &model,
                pool_docs
                    .iter()
                    .map(|(loc, text)| (loc.clone(), text.as_str())),
                usize::MAX,
            )
            .map_err(AppError::InvalidArguments)?;
            let reranked = match limit {
                Some(lim) => rerank_hits(query, bm25_hits, &model, &on_the_fly, &config, lim),
                None => rerank_hits_preserving_tail(query, bm25_hits, &model, &on_the_fly, &config),
            };
            return Ok(reranked);
        }

        // Slow path: build full resident packed f16 vectors outside the mutex so readers never block.
        let rich_docs: Vec<(tb_contracts::Locator, String)> = snap
            .files
            .iter()
            .map(|(loc, f)| (loc.clone(), search_doc::render_hybrid_doc_text(f)))
            .collect();
        let built = Arc::new(
            HybridDocVectors::build(
                &model,
                rich_docs
                    .iter()
                    .map(|(loc, text)| (loc.clone(), text.as_str())),
                config.max_ram_bytes,
            )
            .map_err(AppError::InvalidArguments)?,
        );

        let reranked = apply_hybrid(&built);

        // Lock-inside Generation & runtime_id fence (Rule #9 / Rule #31 / Rule #32): acquire mutex
        // BEFORE checking live generation, verify runtime_id matches, and sample timestamp from the same epoch.
        if let Ok(mut guard) = self.hybrid_runtime.lock()
            && self.snapshot.load().generation == gen_before
            && let Some(rt) = guard.as_mut()
            && rt.runtime_id == runtime_id
        {
            let install_now = explicit_now.unwrap_or_else(|| rt.epoch.elapsed().as_secs());
            let _ = rt.cache.install(gen_before.0, install_now, built);
        }

        Ok(reranked)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use tb_contracts::{
        CasVerified, EvidenceReceipt, Generation, Locator, RevisionDigest, WriteIntent,
    };
    use tb_graph::TypedLinkGraph;
    use tb_schema::SchemaRegistry;
    use tb_search::SearchIndex;
    use tb_search::hybrid::{
        DEFAULT_HYBRID_IDLE_TTL_SECS, HybridRerankConfig, StaticEmbeddingModel,
    };
    use tb_syntax::parse_document;

    use super::*;
    use crate::{IndexedFile, MemberMeta, StoreError, VaultSnapshot};

    struct DummyStore;
    impl WorkspaceStore for DummyStore {
        fn read_exact(&self, _locator: &Locator) -> Result<(Vec<u8>, EvidenceReceipt), StoreError> {
            Err(StoreError::Unsupported("dummy".into()))
        }
        fn commit_verified(&self, _intent: WriteIntent<CasVerified>) -> Result<String, StoreError> {
            Err(StoreError::Unsupported("dummy".into()))
        }
    }

    fn make_snapshot(gen_num: u64, docs: &[(&str, &str)]) -> VaultSnapshot {
        let mut files = BTreeMap::new();
        let mut search_inputs = Vec::new();
        let mut path_index = BTreeMap::new();
        let mut stem_index: BTreeMap<(String, String), Vec<Locator>> = BTreeMap::new();
        for &(path, raw) in docs {
            let loc = Locator::new("vault", path).unwrap();
            let parsed = parse_document(raw.as_bytes()).unwrap();
            let sha = RevisionDigest::of_bytes(raw.as_bytes());
            let short_hash = sha.to_hex()[..12].to_owned();
            files.insert(
                loc.clone(),
                Arc::new(IndexedFile {
                    locator: loc.clone(),
                    sha256: sha,
                    short_hash,
                    size_bytes: raw.len(),
                    raw_text: raw.into(),
                    doc: parsed,
                    description: None,
                    declared_type: None,
                }),
            );
            path_index.insert(("vault".to_owned(), path.to_owned()), loc.clone());
            stem_index
                .entry(("vault".to_owned(), path.trim_end_matches(".md").to_owned()))
                .or_default()
                .push(loc.clone());
            search_inputs.push((loc, raw, ""));
        }
        let locators: Vec<Locator> = files.keys().cloned().collect();
        let mut members = BTreeMap::new();
        members.insert(
            "vault".to_owned(),
            MemberMeta {
                repo: "vault".to_owned(),
                root: ".".to_owned(),
                role: "primary".to_owned(),
                deps: Vec::new(),
            },
        );
        VaultSnapshot {
            generation: Generation(gen_num),
            members: Arc::new(members),
            files,
            registry: Arc::new(SchemaRegistry::new()),
            graph: Arc::new(TypedLinkGraph::build(locators, &[])),
            search: Arc::new(SearchIndex::build(search_inputs)),
            diagnostics: Arc::new(Vec::new()),
            path_index,
            stem_index,
            indexed_symlinks: BTreeSet::new(),
            member_paths: Arc::new(BTreeMap::new()),
            recall_index: Arc::new(BTreeMap::new()),
        }
    }

    #[test]
    fn app_hybrid_runtime_evicts_after_30m_idle_and_lazily_reloads_with_identical_ranking() {
        let snap1 = make_snapshot(
            1,
            &[
                (
                    "a-generic.md",
                    "Transient network status overview covering general diagnostics.",
                ),
                (
                    "b-backoff.md",
                    "Network exponential backoff with jitter prevents thundering herds.",
                ),
            ],
        );
        let bm25_hits = snap1
            .search
            .query("network retry", false, Some(1), None, 10);
        let app = App::new(DummyStore, snap1);

        let model = Arc::new(StaticEmbeddingModel::deterministic_subword(
            64,
            &[&["backoff", "retry", "exponential", "jitter"]],
        ));
        app.configure_hybrid_reranker(model, HybridRerankConfig::default());

        // Cold build at t = 10s
        let r1 = app
            .hybrid_rerank_hits_at("network retry", &bm25_hits, 10, 10)
            .unwrap();
        assert_eq!(r1[0].locator.path, "b-backoff.md");
        let st1 = app.hybrid_cache_stats_at(10).unwrap();
        assert!(st1.resident && st1.reloads == 1 && st1.hits == 0 && st1.evictions == 0);

        // Warm hit at t = 500s (idle = 490s < 1800s)
        let r2 = app
            .hybrid_rerank_hits_at("network retry", &bm25_hits, 10, 500)
            .unwrap();
        assert_eq!(r1, r2);
        let st2 = app.hybrid_cache_stats_at(500).unwrap();
        assert!(st2.resident && st2.reloads == 1 && st2.hits == 1);

        // Still resident at 500 + 1799s
        assert!(!app.evict_idle_hybrid_vectors_at(500 + DEFAULT_HYBRID_IDLE_TTL_SECS - 1));
        assert!(
            app.hybrid_cache_stats_at(500 + DEFAULT_HYBRID_IDLE_TTL_SECS - 1)
                .unwrap()
                .resident
        );

        // Evicted at 500 + 1800s (30m idle)
        assert!(app.evict_idle_hybrid_vectors_at(500 + DEFAULT_HYBRID_IDLE_TTL_SECS));
        let st_evicted = app
            .hybrid_cache_stats_at(500 + DEFAULT_HYBRID_IDLE_TTL_SECS)
            .unwrap();
        assert!(
            !st_evicted.resident
                && st_evicted.estimated_ram_bytes == 0
                && st_evicted.evictions == 1
        );

        // Transparent lazy reload on next semantic query produces identical ranking
        let r3 = app
            .hybrid_rerank_hits_at(
                "network retry",
                &bm25_hits,
                10,
                500 + DEFAULT_HYBRID_IDLE_TTL_SECS + 5,
            )
            .unwrap();
        assert_eq!(r1, r3);
        let st_reloaded = app
            .hybrid_cache_stats_at(500 + DEFAULT_HYBRID_IDLE_TTL_SECS + 5)
            .unwrap();
        assert!(st_reloaded.resident && st_reloaded.reloads == 2 && st_reloaded.evictions == 1);

        // Snapshot swap immediately clears stale resident matrices
        let snap2 = make_snapshot(
            2,
            &[
                ("a-generic.md", "Transient network status overview."),
                ("b-backoff.md", "Network exponential backoff with jitter."),
            ],
        );
        app.swap_snapshot(snap2);
        assert!(!app.hybrid_cache_stats_at(3000).unwrap().resident);

        // Regression (B1): NaN alpha in config must NOT disable caching via `config == config`
        // PartialEq failure, because cache installation is guarded by monotonic `runtime_id`.
        let model2 = Arc::new(StaticEmbeddingModel::deterministic_subword(
            32,
            &[&["backoff", "retry"]],
        ));
        app.configure_hybrid_reranker(
            model2,
            HybridRerankConfig {
                alpha: f64::NAN,
                ..HybridRerankConfig::default()
            },
        );
        let _ = app
            .hybrid_rerank_hits_at("network retry", &bm25_hits, 10, 10)
            .unwrap();
        let _ = app
            .hybrid_rerank_hits_at("network retry", &bm25_hits, 10, 15)
            .unwrap();
        let nan_stats = app.hybrid_cache_stats_at(15).unwrap();
        assert_eq!(nan_stats.reloads, 1);
        assert_eq!(nan_stats.hits, 1);
    }

    #[test]
    fn app_search_with_options_applies_hybrid_rerank_preserves_monotonic_tail_and_guards() {
        // Corpus has 15+ unrelated filler docs so IDF("network") > 1.0 and raw BM25 scores > 1.0,
        // exercising score-scale continuity across `candidate_pool = 2` and pagination boundaries.
        let mut docs: Vec<(&str, &str)> = vec![
            (
                "a-generic.md",
                "Network status overview covering network general diagnostics.",
            ),
            (
                "b-backoff.md",
                "Network exponential backoff with jitter prevents thundering herds.",
            ),
            (
                "c-tail.md",
                "Network logging archive for unrelated verbose legacy diagnostics tracing output and metrics collection.",
            ),
            (
                "d-negated.md",
                "Network policy: never follow symlink escapes outside root directory.",
            ),
        ];
        let fillers: Vec<(String, String)> = (0..18)
            .map(|i| {
                (
                    format!("filler-{i:02}.md"),
                    format!("Unrelated culinary botany astronomy topic number {i}."),
                )
            })
            .collect();
        for (p, b) in &fillers {
            docs.push((p.as_str(), b.as_str()));
        }
        let snap = make_snapshot(1, &docs);
        // Verify raw BM25 exceeds 1.0 on this corpus so scale-discontinuity bug would trigger.
        let raw_bm25 = snap.search.query("network retry", false, Some(1), None, 10);
        assert!(raw_bm25[0].score > 1.0, "expected raw BM25 > 1.0");
        assert_eq!(raw_bm25[0].locator.path, "a-generic.md");

        let app = App::new(DummyStore, snap);
        let model = Arc::new(StaticEmbeddingModel::deterministic_subword(
            64,
            &[
                &["backoff", "retry", "exponential", "jitter"],
                &["symlink", "escape", "root"],
            ],
        ));
        app.configure_hybrid_reranker(
            Arc::clone(&model),
            HybridRerankConfig {
                alpha: 0.45,
                candidate_pool: 2,
                negation_guard: true,
                auto_alpha: false,
                ..HybridRerankConfig::default()
            },
        );

        // 1. Hybrid lifts paraphrase `b-backoff.md` to rank 1, preserves all 4 matching docs,
        //    and keeps scores strictly in [0, 1] and monotonically non-increasing across pool=2.
        let res = app
            .search_with_options("network retry", None, false, Some(1), None, false, 10, 0)
            .unwrap();
        let matches = res["search"]["matches"].as_array().unwrap();
        assert_eq!(res["total"].as_u64(), Some(4));
        assert_eq!(matches.len(), 4);
        assert_eq!(matches[0]["path"].as_str(), Some("b-backoff.md"));
        let scores: Vec<f64> = matches
            .iter()
            .map(|m| m["score"].as_f64().unwrap())
            .collect();
        for &s in &scores {
            assert!((0.0..=1.0).contains(&s), "score out of [0,1]: {scores:?}");
        }
        for w in scores.windows(2) {
            assert!(
                w[0] >= w[1],
                "scores must be monotonically non-increasing across candidate_pool boundary: {scores:?}"
            );
        }

        // 2. Pagination across candidate_pool boundary matches full slice identically.
        let page2 = app
            .search_with_options("network retry", None, false, Some(1), None, false, 2, 1)
            .unwrap();
        assert_eq!(page2["next_offset"].as_u64(), Some(3));
        let p2_paths: Vec<&str> = page2["search"]["matches"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["path"].as_str().unwrap())
            .collect();
        assert_eq!(
            p2_paths,
            vec![
                matches[1]["path"].as_str().unwrap(),
                matches[2]["path"].as_str().unwrap()
            ]
        );

        // 3. SEM-09: `exact = true` bypasses hybrid reranker.
        let before_hits = app.hybrid_cache_stats().unwrap().hits;
        let exact_res = app
            .search_with_options("network retry", None, true, None, None, false, 10, 0)
            .unwrap();
        assert_eq!(exact_res["total"].as_u64(), Some(0));
        assert_eq!(app.hybrid_cache_stats().unwrap().hits, before_hits);

        // 4. QueryClass::Locator exact-path queries bypass hybrid reranker (Rule #26).
        let before_loc_hits = app.hybrid_cache_stats().unwrap().hits;
        let loc_res = app
            .search_with_options("d-negated.md", None, false, None, None, false, 5, 0)
            .unwrap();
        assert_eq!(
            loc_res["search"]["matches"][0]["path"].as_str(),
            Some("d-negated.md")
        );
        assert_eq!(app.hybrid_cache_stats().unwrap().hits, before_loc_hits);

        // 5. Runtime vault growth past max_ram_bytes falls back to bounded O(pool) on-the-fly
        //    encoding (never falling back to raw BM25 > 1.0 or crashing).
        app.configure_hybrid_reranker(
            model,
            HybridRerankConfig {
                alpha: 0.45,
                candidate_pool: 2,
                negation_guard: true,
                auto_alpha: false,
                max_ram_bytes: 512, // smaller than full 22-doc vault, larger than 0
                idle_ttl_secs: DEFAULT_HYBRID_IDLE_TTL_SECS,
                semantic_recall: tb_search::hybrid::SemanticRecallConfig::default(),
            },
        );
        let otf_res = app
            .search_with_options("network retry", None, false, Some(1), None, false, 10, 0)
            .unwrap();
        let otf_matches = otf_res["search"]["matches"].as_array().unwrap();
        assert_eq!(otf_matches[0]["path"].as_str(), Some("b-backoff.md"));
        assert!(otf_matches[0]["score"].as_f64().unwrap() <= 1.0);
        assert!(
            !app.hybrid_cache_stats().unwrap().resident,
            "on-the-fly fallback must not cache partial pool vectors as full-vault cache"
        );
    }

    #[test]
    fn t6_app_search_semantic_recall_zero_bm25_guards_repo_scoping_and_ram_fallback() {
        use tb_search::hybrid::SemanticRecallConfig;

        // Multi-repo snapshot: `public` has an EN note + frontmatter-only note; `secret` has an exact synonym match.
        let mut files = BTreeMap::new();
        let mut search_inputs = Vec::new();
        let mut path_index = BTreeMap::new();
        let mut stem_index: BTreeMap<(String, String), Vec<Locator>> = BTreeMap::new();

        let entries = [
            (
                "public",
                "en-rollback.md",
                "---\ndescription: Rollback compensation procedure\n---\n\nRollback recovery and compensation protocol.\n",
                Some("Rollback compensation procedure"),
                tb_search::FreshnessMeta {
                    status_mult: 0.7,
                    is_transient: false,
                    doc_epoch_days: None,
                },
            ),
            (
                "public",
                "desc-only.md",
                "---\ndescription: Jitter backoff summary\n---\n",
                Some("Jitter backoff summary"),
                tb_search::FreshnessMeta::default(),
            ),
            (
                "secret",
                "secret-rollback.md",
                "---\ndescription: Secret rollback\n---\n\nRollback recovery secret.\n",
                Some("Secret rollback"),
                tb_search::FreshnessMeta::default(),
            ),
        ];

        for (repo, path, raw, desc, freshness) in entries {
            let loc = Locator::new(repo, path).unwrap();
            let parsed = parse_document(raw.as_bytes()).unwrap();
            let sha = RevisionDigest::of_bytes(raw.as_bytes());
            let short_hash = sha.to_hex()[..12].to_owned();
            let indexed = Arc::new(IndexedFile {
                locator: loc.clone(),
                sha256: sha,
                short_hash,
                size_bytes: raw.len(),
                raw_text: raw.into(),
                doc: parsed,
                description: desc.map(str::to_owned),
                declared_type: None,
            });
            let body_owned = indexed.body().to_owned();
            files.insert(loc.clone(), indexed);
            path_index.insert((repo.to_owned(), path.to_owned()), loc.clone());
            stem_index
                .entry((repo.to_owned(), path.trim_end_matches(".md").to_owned()))
                .or_default()
                .push(loc.clone());
            search_inputs.push((loc, body_owned, desc.unwrap_or("").to_owned(), freshness));
        }

        let locators: Vec<Locator> = files.keys().cloned().collect();
        let mut members = BTreeMap::new();
        for r in ["public", "secret"] {
            members.insert(
                r.to_owned(),
                MemberMeta {
                    repo: r.to_owned(),
                    root: r.to_owned(),
                    role: "own".to_owned(),
                    deps: Vec::new(),
                },
            );
        }
        let search = SearchIndex::build_rich(
            search_inputs
                .iter()
                .map(|(loc, body, desc, freshness)| tb_search::SearchDocInput {
                    locator: loc.clone(),
                    body: body.as_str(),
                    description: desc.as_str(),
                    keywords: "",
                    search_questions: "",
                    freshness: *freshness,
                }),
            None,
        );
        let snap = VaultSnapshot {
            generation: Generation(1),
            members: Arc::new(members),
            files,
            registry: Arc::new(SchemaRegistry::new()),
            graph: Arc::new(TypedLinkGraph::build(locators, &[])),
            search: Arc::new(search),
            diagnostics: Arc::new(Vec::new()),
            path_index,
            stem_index,
            indexed_symlinks: BTreeSet::new(),
            member_paths: Arc::new(BTreeMap::new()),
            recall_index: Arc::new(BTreeMap::new()),
        };
        let app = App::new(DummyStore, snap);

        let model = Arc::new(StaticEmbeddingModel::deterministic_subword(
            64,
            &[
                &["откат", "rollback", "recovery", "compensation"],
                &["повтор", "jitter", "backoff"],
            ],
        ));
        app.configure_hybrid_reranker(
            Arc::clone(&model),
            HybridRerankConfig {
                alpha: 0.4,
                candidate_pool: 16,
                negation_guard: true,
                auto_alpha: false,
                max_ram_bytes: 1024 * 1024,
                idle_ttl_secs: DEFAULT_HYBRID_IDLE_TTL_SECS,
                semantic_recall: SemanticRecallConfig {
                    enabled: true,
                    top_k: 10,
                    min_cosine: 0.25,
                    rrf_k: 60.0,
                },
            },
        );

        // (a) + (c): Zero-BM25 RU query scoped to `public` rescues EN doc with honest freshness (0.7)
        // and hides `secret/secret-rollback.md`.
        let res = app
            .search_with_options("откат", Some("public"), false, None, None, false, 10, 0)
            .unwrap();
        let matches = res["search"]["matches"].as_array().unwrap();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0]["repo"].as_str(), Some("public"));
        assert_eq!(matches[0]["path"].as_str(), Some("en-rollback.md"));
        assert_eq!(matches[0]["matched_terms"].as_u64(), Some(0));
        assert!(
            (matches[0]["freshness_multiplier"].as_f64().unwrap() - 0.7).abs() < 1e-12,
            "semantic-only hit must inherit exact SearchIndex freshness multiplier"
        );
        assert!(
            !matches[0]["excerpt"].as_str().unwrap_or("").is_empty(),
            "semantic-only hit must provide a leading excerpt"
        );

        // Frontmatter-only note falls back to description excerpt when body is empty.
        let desc_res = app
            .search_with_options("повтор", Some("public"), false, None, None, false, 10, 0)
            .unwrap();
        let desc_matches = desc_res["search"]["matches"].as_array().unwrap();
        assert_eq!(desc_matches[0]["path"].as_str(), Some("desc-only.md"));
        assert!(
            desc_matches[0]["excerpt"]
                .as_str()
                .unwrap_or("")
                .contains("Jitter backoff summary")
        );

        // (b) exact=true (SEM-09) and QueryClass::Locator (Rule #33) bypass recall with 0 cache hits.
        let hits_before_exact = app.hybrid_cache_stats().unwrap().hits;
        let exact_res = app
            .search_with_options("откат", Some("public"), true, None, None, false, 10, 0)
            .unwrap();
        assert_eq!(exact_res["total"].as_u64(), Some(0));
        assert_eq!(app.hybrid_cache_stats().unwrap().hits, hits_before_exact);

        let loc_res = app
            .search_with_options(
                "en-rollback.md",
                Some("public"),
                false,
                None,
                None,
                false,
                10,
                0,
            )
            .unwrap();
        assert_eq!(
            loc_res["search"]["matches"][0]["path"].as_str(),
            Some("en-rollback.md")
        );
        assert_eq!(app.hybrid_cache_stats().unwrap().hits, hits_before_exact);

        // (d) max_ram_bytes overflow gracefully skips full-corpus recall without OOM or caching.
        app.configure_hybrid_reranker(
            model,
            HybridRerankConfig {
                alpha: 0.4,
                candidate_pool: 16,
                negation_guard: true,
                auto_alpha: false,
                max_ram_bytes: 64,
                idle_ttl_secs: DEFAULT_HYBRID_IDLE_TTL_SECS,
                semantic_recall: SemanticRecallConfig {
                    enabled: true,
                    top_k: 10,
                    min_cosine: 0.25,
                    rrf_k: 60.0,
                },
            },
        );
        let overflow_zero = app
            .search_with_options("откат", Some("public"), false, None, None, false, 10, 0)
            .unwrap();
        assert_eq!(overflow_zero["total"].as_u64(), Some(0));
        assert!(!app.hybrid_cache_stats().unwrap().resident);

        let overflow_lex = app
            .search_with_options("rollback", Some("public"), false, None, None, false, 10, 0)
            .unwrap();
        assert_eq!(overflow_lex["total"].as_u64(), Some(1));
        assert!(!app.hybrid_cache_stats().unwrap().resident);
    }
}
