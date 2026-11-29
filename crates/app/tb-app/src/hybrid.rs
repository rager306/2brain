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
    StaticEmbeddingModel, rerank_hits,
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

    /// Rerank BM25 [`SearchHit`]s using the configured hybrid model, lazily rebuilding resident
    /// f16 document vectors if cold, expired by idle TTL, or invalidated by a snapshot swap.
    pub fn hybrid_rerank_hits(
        &self,
        query: &str,
        bm25_hits: &[SearchHit],
        limit: usize,
    ) -> Result<Vec<SearchHit>, AppError> {
        self.hybrid_rerank_hits_impl(query, bm25_hits, limit, None)
    }

    /// Rerank BM25 [`SearchHit`]s using an explicit monotonic second tick for idle-TTL accounting.
    pub fn hybrid_rerank_hits_at(
        &self,
        query: &str,
        bm25_hits: &[SearchHit],
        limit: usize,
        now_secs: u64,
    ) -> Result<Vec<SearchHit>, AppError> {
        self.hybrid_rerank_hits_impl(query, bm25_hits, limit, Some(now_secs))
    }

    fn hybrid_rerank_hits_impl(
        &self,
        query: &str,
        bm25_hits: &[SearchHit],
        limit: usize,
        explicit_now: Option<u64>,
    ) -> Result<Vec<SearchHit>, AppError> {
        let snap = self.snapshot();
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
            let now_secs = explicit_now.unwrap_or_else(|| rt.epoch.elapsed().as_secs());
            let cached = rt.cache.get_if_fresh(gen_before.0, now_secs);
            (
                rt.runtime_id,
                Arc::clone(&rt.model),
                rt.config.clone(),
                cached,
            )
        };
        if let Some(dv) = cached {
            return Ok(rerank_hits(query, bm25_hits, &model, &dv, &config, limit));
        }

        // Slow path: build packed f16 vectors outside the mutex so readers never block.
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

        let reranked = rerank_hits(query, bm25_hits, &model, &built, &config, limit);

        // Lock-inside Generation & runtime_id fence (Rule #9 / Rule #31): acquire mutex BEFORE
        // checking live generation, verify runtime_id matches (eliminating cross-epoch TTL
        // poisoning and NaN-alpha PartialEq misses), and sample install timestamp from the same epoch.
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
                IndexedFile {
                    locator: loc.clone(),
                    sha256: sha,
                    short_hash,
                    size_bytes: raw.len(),
                    raw_text: raw.to_owned(),
                    doc: parsed,
                    description: None,
                    declared_type: None,
                },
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
            members,
            files,
            registry: SchemaRegistry::new(),
            graph: TypedLinkGraph::build(locators, &[]),
            search: SearchIndex::build(search_inputs),
            diagnostics: Vec::new(),
            path_index,
            stem_index,
            indexed_symlinks: BTreeSet::new(),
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
}
