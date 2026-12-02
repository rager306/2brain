//! Pure-domain Merkle PPR Walk Cache (`LazyCull`) and Incremental Leiden community maintenance
//! (0 I/O, Miri-clean, Rule #18 repo-isolated, length-prefixed SHA-256 digests).

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tb_contracts::{FxHashMap, Generation, Locator, NodeId, fx_hash_map};
use tb_graph::TypedLinkGraph;
use tb_syntax::EdgeKind;

use crate::{
    CochangeEdge, PprConfig, PprSolverReport, SimpleAdj, build_compacted_adj,
    detect_connected_communities, refine_connected,
};

/// Default maximum number of cached Merkle PPR walks kept per `App` instance.
pub const DEFAULT_PPR_CACHE_CAPACITY: usize = 64;

/// Default maximum generation age before a stale Merkle PPR entry is lazily culled.
pub const DEFAULT_PPR_LAZY_CULL_MAX_AGE: u64 = 16;

/// Maximum reachable component size hashed locally before falling back to a full scoped SHA-256 digest.
const MAX_LOCAL_COMPONENT_NODES: usize = 4_096;

/// Fraction threshold (`<= 25%` dirty+boundary nodes) below which Incremental Leiden runs
/// local frozen-boundary refinement instead of a full community rebuild.
const INCREMENTAL_DIRTY_MAX_NUMERATOR: usize = 1;
const INCREMENTAL_DIRTY_MAX_DENOMINATOR: usize = 4;

fn edge_kind_tag(kind: EdgeKind) -> u8 {
    match kind {
        EdgeKind::Field => 1,
        EdgeKind::Contributing => 2,
        EdgeKind::Navigational => 3,
        EdgeKind::Supersedes => 4,
        EdgeKind::ConflictsWith => 5,
    }
}

fn update_len_prefixed(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

fn update_locator(hasher: &mut Sha256, loc: &Locator) {
    update_len_prefixed(hasher, loc.repo.as_bytes());
    update_len_prefixed(hasher, loc.path.as_bytes());
}

/// Canonicalize `-0.0` to `+0.0` before bit-encoding so equivalent zero floats hash identically.
fn canonical_f64_bits(v: f64) -> u64 {
    if v == 0.0 {
        0.0f64.to_bits()
    } else {
        v.to_bits()
    }
}

/// Compute a collision-resistant, length-prefixed 256-bit SHA-256 neighborhood digest for node `nid`,
/// strictly confined to `repo_filter` (Rule #9 & Rule #18).
#[must_use]
pub fn node_local_fingerprint(
    graph: &TypedLinkGraph,
    nid: NodeId,
    repo_filter: Option<&str>,
) -> [u8; 32] {
    let Some(loc) = graph.locator(nid) else {
        return [0u8; 32];
    };
    if let Some(allowed) = repo_filter
        && loc.repo != allowed
    {
        return [0u8; 32];
    }

    let mut hasher = Sha256::new();
    hasher.update(b"2brain.node-fp/v1\0");
    update_locator(&mut hasher, loc);

    let (out_nbs, out_kinds) = graph.out_neighbors(nid);
    let mut out_entries: Vec<(&str, &str, u8)> = Vec::with_capacity(out_nbs.len());
    for (&dst, &k) in out_nbs.iter().zip(out_kinds.iter()) {
        if let Some(dloc) = graph.locator(dst)
            && repo_filter.is_none_or(|allowed| dloc.repo == allowed)
        {
            out_entries.push((dloc.repo.as_str(), dloc.path.as_str(), edge_kind_tag(k)));
        }
    }
    out_entries.sort_unstable();
    hasher.update(b"out");
    hasher.update((out_entries.len() as u64).to_le_bytes());
    for (r, p, tag) in out_entries {
        update_len_prefixed(&mut hasher, r.as_bytes());
        update_len_prefixed(&mut hasher, p.as_bytes());
        hasher.update([tag]);
    }

    let (in_nbs, in_kinds) = graph.in_neighbors(nid);
    let mut in_entries: Vec<(&str, &str, u8)> = Vec::with_capacity(in_nbs.len());
    for (&src, &k) in in_nbs.iter().zip(in_kinds.iter()) {
        if let Some(sloc) = graph.locator(src)
            && repo_filter.is_none_or(|allowed| sloc.repo == allowed)
        {
            in_entries.push((sloc.repo.as_str(), sloc.path.as_str(), edge_kind_tag(k)));
        }
    }
    in_entries.sort_unstable();
    hasher.update(b"in");
    hasher.update((in_entries.len() as u64).to_le_bytes());
    for (r, p, tag) in in_entries {
        update_len_prefixed(&mut hasher, r.as_bytes());
        update_len_prefixed(&mut hasher, p.as_bytes());
        hasher.update([tag]);
    }

    hasher.finalize().into()
}

/// Compute a sound 256-bit Merkle walk cache key covering:
/// 1. `repo_filter`, empty-graph marker, `PprConfig` parameters, and canonicalized `(seed, weight)` pairs,
/// 2. Either the exact reachable unmasked component around seeds (when `visited.len() >= config.top_k`,
///    `visited.len() <= MAX_LOCAL_COMPONENT_NODES`, and `cochange_scale` cannot overflow disconnected
///    `out_weight_sum`), OR the full scoped graph + all in-scope `cochange_edges` SHA-256 digest.
///
/// Guarantees zero stale cache hits across `Generation` boundaries (B1 & B2).
#[must_use]
pub fn compute_ppr_merkle_key(
    graph: &TypedLinkGraph,
    seeds: &[(Locator, f64)],
    cochange_edges: &[CochangeEdge],
    cochange_scale: f64,
    repo_filter: Option<&str>,
    config: &PprConfig,
) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"2brain.ppr-merkle/v2\0");
    // B2: distinguish empty graph from non-empty graph when seeds are unresolved.
    hasher.update([u8::from(graph.node_count() == 0)]);
    match repo_filter {
        Some(r) => {
            hasher.update([1u8]);
            update_len_prefixed(&mut hasher, r.as_bytes());
        }
        None => hasher.update([0u8]),
    }
    hasher.update(canonical_f64_bits(config.damping).to_le_bytes());
    hasher.update((config.max_iterations as u64).to_le_bytes());
    hasher.update(canonical_f64_bits(config.tolerance).to_le_bytes());
    hasher.update([u8::from(config.deduplicate_origins)]);
    hasher.update((config.top_k as u64).to_le_bytes());
    hasher.update(canonical_f64_bits(cochange_scale).to_le_bytes());

    let mut sorted_seeds: Vec<(&Locator, u64)> = seeds
        .iter()
        .map(|(loc, w)| (loc, canonical_f64_bits(*w)))
        .collect();
    sorted_seeds.sort_by(|a, b| a.0.cmp(b.0).then_with(|| a.1.cmp(&b.1)));
    hasher.update((sorted_seeds.len() as u64).to_le_bytes());
    for &(loc, bits) in &sorted_seeds {
        update_locator(&mut hasher, loc);
        hasher.update(bits.to_le_bytes());
    }

    // Build deterministically sorted in-scope cochange adjacency.
    let mut co_adj: BTreeMap<u32, Vec<NodeId>> = BTreeMap::new();
    let mut all_scoped_cochange: Vec<(&Locator, &Locator, u64)> = Vec::new();
    let cochange_active = !cochange_edges.is_empty() && cochange_scale != 0.0;
    if cochange_active {
        for edge in cochange_edges {
            if let Some(allowed) = repo_filter
                && (edge.a.repo != allowed || edge.b.repo != allowed)
            {
                continue;
            }
            if let (Some(ida), Some(idb)) = (graph.node_id(&edge.a), graph.node_id(&edge.b)) {
                co_adj.entry(ida.0).or_default().push(idb);
                co_adj.entry(idb.0).or_default().push(ida);
                let (lo, hi) = if edge.a <= edge.b {
                    (&edge.a, &edge.b)
                } else {
                    (&edge.b, &edge.a)
                };
                all_scoped_cochange.push((lo, hi, canonical_f64_bits(edge.weight)));
            }
        }
        for nbs in co_adj.values_mut() {
            nbs.sort_unstable();
            nbs.dedup();
        }
        all_scoped_cochange.sort_by(|x, y| {
            x.0.cmp(y.0)
                .then_with(|| x.1.cmp(y.1))
                .then_with(|| x.2.cmp(&y.2))
        });
    }

    // Collect the exact reachable unmasked component around seeds.
    let n = graph.node_count();
    let mut visited: BTreeSet<u32> = BTreeSet::new();
    let mut queue: VecDeque<NodeId> = VecDeque::new();
    let mut overflowed = false;

    for &(loc, _) in &sorted_seeds {
        if let Some(allowed) = repo_filter
            && loc.repo != allowed
        {
            continue;
        }
        if let Some(nid) = graph.node_id(loc)
            && visited.insert(nid.0)
        {
            queue.push_back(nid);
        }
    }

    while let Some(u) = queue.pop_front() {
        if visited.len() >= MAX_LOCAL_COMPONENT_NODES {
            overflowed = true;
            break;
        }
        for &nb in graph.undirected_neighbors(u) {
            if (nb.0 as usize) >= n {
                continue;
            }
            if let Some(allowed) = repo_filter
                && !graph.locator(nb).is_some_and(|l| l.repo == allowed)
            {
                continue;
            }
            if visited.insert(nb.0) {
                if visited.len() >= MAX_LOCAL_COMPONENT_NODES {
                    overflowed = true;
                    break;
                }
                queue.push_back(nb);
            }
        }
        if overflowed {
            break;
        }
        if let Some(co_nbs) = co_adj.get(&u.0) {
            for &nb in co_nbs {
                if visited.insert(nb.0) {
                    if visited.len() >= MAX_LOCAL_COMPONENT_NODES {
                        overflowed = true;
                        break;
                    }
                    queue.push_back(nb);
                }
            }
        }
    }

    // B1 & B2: fall back to full scoped SHA-256 (all unmasked nodes + all in-scope cochange edges)
    // whenever:
    //  - component exceeded MAX_LOCAL_COMPONENT_NODES, OR
    //  - visited.len() < config.top_k (so disconnected 0-score nodes could appear in `ranked`), OR
    //  - cochange_scale is non-finite or huge (so a disconnected node could trigger NonFiniteDetected).
    let extreme_cochange =
        cochange_active && (!cochange_scale.is_finite() || cochange_scale.abs() > 1e12);
    let need_full_scoped_hash = overflowed || visited.len() < config.top_k || extreme_cochange;

    if need_full_scoped_hash {
        hasher.update(b"full_scoped\0");
        let mut all_nodes: Vec<(&Locator, [u8; 32])> = Vec::new();
        for u in 0..n {
            #[expect(clippy::cast_possible_truncation, reason = "node index fits u32")]
            let nid = NodeId(u as u32);
            let Some(loc) = graph.locator(nid) else {
                continue;
            };
            if let Some(allowed) = repo_filter
                && loc.repo != allowed
            {
                continue;
            }
            all_nodes.push((loc, node_local_fingerprint(graph, nid, repo_filter)));
        }
        all_nodes.sort_by(|a, b| a.0.cmp(b.0));
        hasher.update((all_nodes.len() as u64).to_le_bytes());
        for (loc, fp) in all_nodes {
            update_locator(&mut hasher, loc);
            hasher.update(fp);
        }
        hasher.update(b"co_all\0");
        hasher.update((all_scoped_cochange.len() as u64).to_le_bytes());
        for (lo, hi, wbits) in all_scoped_cochange {
            update_locator(&mut hasher, lo);
            update_locator(&mut hasher, hi);
            hasher.update(wbits.to_le_bytes());
        }
    } else {
        hasher.update(b"local_comp\0");
        let mut sub_hashes: Vec<(&Locator, [u8; 32])> = visited
            .iter()
            .filter_map(|&raw_id| {
                let nid = NodeId(raw_id);
                let loc = graph.locator(nid)?;
                Some((loc, node_local_fingerprint(graph, nid, repo_filter)))
            })
            .collect();
        sub_hashes.sort_by(|a, b| a.0.cmp(b.0));
        hasher.update((sub_hashes.len() as u64).to_le_bytes());
        for (loc, fp) in sub_hashes {
            update_locator(&mut hasher, loc);
            hasher.update(fp);
        }
        let relevant_co: Vec<(&Locator, &Locator, u64)> = all_scoped_cochange
            .into_iter()
            .filter(|(lo, hi, _)| {
                graph.node_id(lo).is_some_and(|id| visited.contains(&id.0))
                    || graph.node_id(hi).is_some_and(|id| visited.contains(&id.0))
            })
            .collect();
        hasher.update(b"co_local\0");
        hasher.update((relevant_co.len() as u64).to_le_bytes());
        for (lo, hi, wbits) in relevant_co {
            update_locator(&mut hasher, lo);
            update_locator(&mut hasher, hi);
            hasher.update(wbits.to_le_bytes());
        }
    }

    hasher.finalize().into()
}

/// Telemetry counters for [`PprWalkCache`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct PprCacheStats {
    pub entries: usize,
    pub capacity: usize,
    pub hits: u64,
    pub misses: u64,
    pub lazy_evictions: u64,
    pub capacity_evictions: u64,
}

#[derive(Clone, Debug)]
struct CachedPprWalk {
    report: PprSolverReport,
    tau_iqr: f64,
    last_touch_tick: u64,
    last_seen_gen: u64,
}

/// Bounded Merkle-keyed PPR walk cache with STITCH++-style `LazyCull` staleness pruning.
///
/// Entries survive unrelated `Generation` increments as long as their Merkle walk key matches;
/// `last_seen_gen` advances monotonically (`max`) so out-of-order threads never regress age (B6).
#[derive(Clone, Debug)]
pub struct PprWalkCache {
    capacity: usize,
    max_stale_generations: u64,
    tick: u64,
    hits: u64,
    misses: u64,
    lazy_evictions: u64,
    capacity_evictions: u64,
    entries: FxHashMap<[u8; 32], CachedPprWalk>,
}

impl Default for PprWalkCache {
    fn default() -> Self {
        Self::new(DEFAULT_PPR_CACHE_CAPACITY, DEFAULT_PPR_LAZY_CULL_MAX_AGE)
    }
}

impl PprWalkCache {
    #[must_use]
    pub fn new(capacity: usize, max_stale_generations: u64) -> Self {
        Self {
            capacity: capacity.clamp(1, 512),
            max_stale_generations: max_stale_generations.max(1),
            tick: 0,
            hits: 0,
            misses: 0,
            lazy_evictions: 0,
            capacity_evictions: 0,
            entries: fx_hash_map(),
        }
    }

    /// Look up a cached `(PprSolverReport, tau_iqr)` by its 256-bit Merkle key and monotonically
    /// advance its `last_seen_gen` touch.
    pub fn get(
        &mut self,
        key: &[u8; 32],
        current_gen: Generation,
    ) -> Option<(PprSolverReport, f64)> {
        if let Some(entry) = self.entries.get_mut(key) {
            self.tick = self.tick.saturating_add(1);
            entry.last_touch_tick = self.tick;
            entry.last_seen_gen = entry.last_seen_gen.max(current_gen.0);
            self.hits = self.hits.saturating_add(1);
            return Some((entry.report.clone(), entry.tau_iqr));
        }
        self.misses = self.misses.saturating_add(1);
        None
    }

    /// Insert a newly computed `(PprSolverReport, tau_iqr)`, lazily culling stale entries older
    /// than `max_stale_generations` and deterministically evicting the LRU entry if at capacity.
    pub fn insert(
        &mut self,
        key: [u8; 32],
        report: PprSolverReport,
        tau_iqr: f64,
        current_gen: Generation,
    ) {
        self.lazy_cull(current_gen);
        if !self.entries.contains_key(&key)
            && self.entries.len() >= self.capacity
            && let Some(lru_key) = self
                .entries
                .iter()
                .min_by(|(ka, va), (kb, vb)| {
                    va.last_touch_tick
                        .cmp(&vb.last_touch_tick)
                        .then_with(|| ka.cmp(kb))
                })
                .map(|(k, _)| *k)
        {
            self.entries.remove(&lru_key);
            self.capacity_evictions = self.capacity_evictions.saturating_add(1);
        }
        self.tick = self.tick.saturating_add(1);
        let prev_gen = self.entries.get(&key).map_or(0, |e| e.last_seen_gen);
        self.entries.insert(
            key,
            CachedPprWalk {
                report,
                tau_iqr,
                last_touch_tick: self.tick,
                last_seen_gen: prev_gen.max(current_gen.0),
            },
        );
    }

    /// Lazily drop entries whose `last_seen_gen` lags `current_gen` by more than `max_stale_generations`.
    pub fn lazy_cull(&mut self, current_gen: Generation) {
        let before = self.entries.len();
        let max_age = self.max_stale_generations;
        self.entries
            .retain(|_, v| current_gen.0.saturating_sub(v.last_seen_gen) <= max_age);
        let removed = before.saturating_sub(self.entries.len());
        self.lazy_evictions = self.lazy_evictions.saturating_add(removed as u64);
    }

    #[must_use]
    pub fn stats(&self) -> PprCacheStats {
        PprCacheStats {
            entries: self.entries.len(),
            capacity: self.capacity,
            hits: self.hits,
            misses: self.misses,
            lazy_evictions: self.lazy_evictions,
            capacity_evictions: self.capacity_evictions,
        }
    }
}

// === Incremental Leiden (Per-Folder SHA-256 Fingerprints + Compacted Frozen Boundary Anchors) ===

/// Execution mode taken by [`update_communities_incremental`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommunityUpdateMode {
    /// Graph Merkle fingerprint matched previous state exactly; zero Leiden passes needed.
    CacheHit,
    /// `<= 25%` of active nodes changed (or isolated-only deletion); warm-started with frozen anchors.
    Incremental,
    /// First run or `> 25%` graph churn; full Leiden community detection executed.
    FullRebuild,
}

/// Canonical `(repo, relative_dir)` key for per-folder Merkle digests.
pub type FolderKey = (String, String);

/// Map of `(repo, relative_dir)` to its collision-resistant 256-bit SHA-256 digest.
pub type FolderDigestMap = BTreeMap<FolderKey, [u8; 32]>;

/// Result of computing scoped per-folder SHA-256 fingerprints for a graph.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FolderFingerprints {
    pub folders: FolderDigestMap,
    pub full_merkle: [u8; 32],
    pub active_nodes: usize,
}

/// Persistent pure-domain state carried across `Generation`s for Incremental Leiden.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IncrementalCommunityState {
    pub repo_filter: Option<String>,
    pub full_merkle: [u8; 32],
    pub folder_fingerprints: FolderDigestMap,
    pub labels: BTreeMap<Locator, usize>,
}

/// Result of one incremental community update pass.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IncrementalCommunityUpdate {
    pub state: IncrementalCommunityState,
    pub mode: CommunityUpdateMode,
    pub dirty_folders: usize,
    pub dirty_nodes: usize,
    pub total_nodes: usize,
}

fn folder_bucket(loc: &Locator) -> FolderKey {
    let dir = loc.path.rsplit_once('/').map_or(".", |(d, _)| d);
    (loc.repo.clone(), dir.to_owned())
}

/// Compute collision-resistant per-folder SHA-256 digests (`(repo, dir) -> [u8; 32]`) and a
/// combined `full_merkle` digest strictly confined to `repo_filter` (NB1 / Rule #9).
#[must_use]
pub fn folder_merkle_fingerprints(
    graph: &TypedLinkGraph,
    repo_filter: Option<&str>,
) -> FolderFingerprints {
    let mut by_folder: BTreeMap<FolderKey, Vec<(&Locator, [u8; 32])>> = BTreeMap::new();
    let mut active_nodes = 0usize;
    let n = graph.node_count();
    for u in 0..n {
        #[expect(clippy::cast_possible_truncation, reason = "node index fits u32")]
        let nid = NodeId(u as u32);
        let Some(loc) = graph.locator(nid) else {
            continue;
        };
        if let Some(allowed) = repo_filter
            && loc.repo != allowed
        {
            continue;
        }
        active_nodes += 1;
        let fp = node_local_fingerprint(graph, nid, repo_filter);
        by_folder
            .entry(folder_bucket(loc))
            .or_default()
            .push((loc, fp));
    }

    let mut folders: FolderDigestMap = BTreeMap::new();
    let mut full = Sha256::new();
    full.update(b"2brain.folders-merkle/v1\0");
    full.update((active_nodes as u64).to_le_bytes());

    for (bucket, mut items) in by_folder {
        items.sort_by(|a, b| a.0.cmp(b.0));
        let mut fh = Sha256::new();
        fh.update(b"2brain.folder/v1\0");
        update_len_prefixed(&mut fh, bucket.0.as_bytes());
        update_len_prefixed(&mut fh, bucket.1.as_bytes());
        fh.update((items.len() as u64).to_le_bytes());
        for (loc, fp) in items {
            update_locator(&mut fh, loc);
            fh.update(fp);
        }
        let digest: [u8; 32] = fh.finalize().into();
        update_len_prefixed(&mut full, bucket.0.as_bytes());
        update_len_prefixed(&mut full, bucket.1.as_bytes());
        full.update(digest);
        folders.insert(bucket, digest);
    }

    FolderFingerprints {
        folders,
        full_merkle: full.finalize().into(),
        active_nodes,
    }
}

/// Incrementally update connected communities using per-folder SHA-256 fingerprints and compacted
/// frozen boundary anchors when `<= 25%` of active nodes are affected, falling back to full Leiden.
///
/// Operates strictly on a compacted unmasked subgraph (B3 / Rule #18) so revoked repositories can
/// never influence node count, Fisher-Yates shuffle order, partition, or emitted IDs `0..C-1`.
#[must_use]
pub fn update_communities_incremental(
    graph: &TypedLinkGraph,
    prev: Option<&IncrementalCommunityState>,
    repo_filter: Option<&str>,
) -> IncrementalCommunityUpdate {
    let FolderFingerprints {
        folders: folder_fps,
        full_merkle,
        active_nodes,
    } = folder_merkle_fingerprints(graph, repo_filter);

    if active_nodes == 0 {
        return IncrementalCommunityUpdate {
            state: IncrementalCommunityState {
                repo_filter: repo_filter.map(str::to_owned),
                full_merkle,
                folder_fingerprints: folder_fps,
                labels: BTreeMap::new(),
            },
            mode: if prev
                .is_some_and(|p| p.repo_filter.as_deref() == repo_filter && p.labels.is_empty())
            {
                CommunityUpdateMode::CacheHit
            } else {
                CommunityUpdateMode::FullRebuild
            },
            dirty_folders: 0,
            dirty_nodes: 0,
            total_nodes: 0,
        };
    }

    // Fast path 0: exact Merkle & folder fingerprint match -> reuse previous labels verbatim.
    if let Some(p) = prev
        && p.repo_filter.as_deref() == repo_filter
        && p.full_merkle == full_merkle
        && p.folder_fingerprints == folder_fps
        && p.labels.len() == active_nodes
    {
        return IncrementalCommunityUpdate {
            state: p.clone(),
            mode: CommunityUpdateMode::CacheHit,
            dirty_folders: 0,
            dirty_nodes: 0,
            total_nodes: active_nodes,
        };
    }

    // B3: compact unmasked nodes so revoked repos never affect RNG shuffle or community IDs.
    let (adj, orig_nodes) = build_compacted_adj(graph, repo_filter);
    let m = orig_nodes.len();

    if let Some(p) = prev
        && p.repo_filter.as_deref() == repo_filter
        && !p.labels.is_empty()
        && adj.total_edges > 0
    {
        let mut dirty_folder_set: BTreeSet<(String, String)> = BTreeSet::new();
        for (folder, fp) in &folder_fps {
            if p.folder_fingerprints.get(folder) != Some(fp) {
                dirty_folder_set.insert(folder.clone());
            }
        }
        for folder in p.folder_fingerprints.keys() {
            if !folder_fps.contains_key(folder) {
                dirty_folder_set.insert(folder.clone());
            }
        }

        let mut unfrozen = vec![false; m];
        for (cu, &orig_u) in orig_nodes.iter().enumerate() {
            #[expect(clippy::cast_possible_truncation, reason = "node index fits u32")]
            let Some(loc) = graph.locator(NodeId(orig_u as u32)) else {
                continue;
            };
            if dirty_folder_set.contains(&folder_bucket(loc)) || !p.labels.contains_key(loc) {
                unfrozen[cu] = true;
                for &cv in &adj.neighbors[cu] {
                    unfrozen[cv] = true;
                }
            }
        }

        let dirty_nodes = unfrozen.iter().filter(|&&b| b).count();
        // NB2: also handle isolated-only deletion (dirty_nodes == 0) incrementally without FullRebuild.
        if dirty_nodes * INCREMENTAL_DIRTY_MAX_DENOMINATOR
            <= active_nodes * INCREMENTAL_DIRTY_MAX_NUMERATOR
        {
            let labels_vec =
                run_incremental_frozen_leiden(graph, &adj, &orig_nodes, &p.labels, &unfrozen);
            let out_map = collect_compacted_labels(graph, &labels_vec, &orig_nodes);
            return IncrementalCommunityUpdate {
                state: IncrementalCommunityState {
                    repo_filter: repo_filter.map(str::to_owned),
                    full_merkle,
                    folder_fingerprints: folder_fps,
                    labels: out_map,
                },
                mode: CommunityUpdateMode::Incremental,
                dirty_folders: dirty_folder_set.len(),
                dirty_nodes,
                total_nodes: active_nodes,
            };
        }
    }

    let (labels_vec, _) = detect_connected_communities(&adj, 0x51a7_c0de);
    let out_map = collect_compacted_labels(graph, &labels_vec, &orig_nodes);
    let dirty_folders = folder_fps.len();
    IncrementalCommunityUpdate {
        state: IncrementalCommunityState {
            repo_filter: repo_filter.map(str::to_owned),
            full_merkle,
            folder_fingerprints: folder_fps,
            labels: out_map,
        },
        mode: CommunityUpdateMode::FullRebuild,
        dirty_folders,
        dirty_nodes: active_nodes,
        total_nodes: active_nodes,
    }
}

fn collect_compacted_labels(
    graph: &TypedLinkGraph,
    labels: &[usize],
    orig_nodes: &[usize],
) -> BTreeMap<Locator, usize> {
    let mut out = BTreeMap::new();
    for (cu, &cid) in labels.iter().enumerate() {
        let orig_u = orig_nodes[cu];
        #[expect(clippy::cast_possible_truncation, reason = "node index fits u32")]
        if let Some(loc) = graph.locator(NodeId(orig_u as u32)) {
            out.insert(loc.clone(), cid);
        }
    }
    out
}

fn run_incremental_frozen_leiden(
    graph: &TypedLinkGraph,
    adj: &SimpleAdj,
    orig_nodes: &[usize],
    prev_labels: &BTreeMap<Locator, usize>,
    unfrozen: &[bool],
) -> Vec<usize> {
    let m = adj.neighbors.len();
    let deg: Vec<usize> = adj.neighbors.iter().map(Vec::len).collect();

    let mut prev_remap: FxHashMap<usize, usize> = fx_hash_map();
    let mut next_comm = 0usize;
    let mut labels = vec![0usize; m];
    for (cu, &orig_u) in orig_nodes.iter().enumerate() {
        #[expect(clippy::cast_possible_truncation, reason = "node index fits u32")]
        let assigned = graph
            .locator(NodeId(orig_u as u32))
            .and_then(|loc| prev_labels.get(loc))
            .map(|&old_c| {
                *prev_remap.entry(old_c).or_insert_with(|| {
                    let id = next_comm;
                    next_comm += 1;
                    id
                })
            });
        labels[cu] = match assigned {
            Some(c) => c,
            None => {
                let id = next_comm;
                next_comm += 1;
                id
            }
        };
    }

    let mut comm_vol = vec![0usize; next_comm];
    for cu in 0..m {
        comm_vol[labels[cu]] += deg[cu];
    }

    let two_m = (2 * adj.total_edges) as f64;
    let active_order: Vec<usize> = (0..m).filter(|&u| unfrozen[u] && deg[u] > 0).collect();
    // B4 / Rule #25: BTreeMap ensures deterministic ascending community evaluation order.
    let mut neighbor_comm_edges: BTreeMap<usize, usize> = BTreeMap::new();

    for _pass in 0..8 {
        let mut moved = false;
        for &u in &active_order {
            let k_u = deg[u];
            let cur = labels[u];
            neighbor_comm_edges.clear();
            for &v in &adj.neighbors[u] {
                *neighbor_comm_edges.entry(labels[v]).or_insert(0) += 1;
            }
            comm_vol[cur] = comm_vol[cur].saturating_sub(k_u);
            let k_u_in_cur = neighbor_comm_edges.get(&cur).copied().unwrap_or(0);
            let base_gain = (k_u_in_cur as f64) - (k_u as f64 * comm_vol[cur] as f64) / two_m;

            let mut best_comm = cur;
            let mut best_gain = base_gain;
            for (&c, &k_u_in_c) in &neighbor_comm_edges {
                let gain = (k_u_in_c as f64) - (k_u as f64 * comm_vol[c] as f64) / two_m;
                if gain > best_gain + 1e-12 || ((gain - best_gain).abs() <= 1e-12 && c < best_comm)
                {
                    best_gain = gain;
                    best_comm = c;
                }
            }
            labels[u] = best_comm;
            comm_vol[best_comm] += k_u;
            if best_comm != cur {
                moved = true;
            }
        }
        if !moved {
            break;
        }
    }

    // Leiden connectivity guarantee on the compacted unmasked graph (IDs strictly 0..C-1).
    refine_connected(adj, &labels)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{fast_community_map_scoped, run_kernel_seeded_ppr_scoped};

    fn loc(path: &str) -> Locator {
        Locator::new("vault", path).expect("valid locator")
    }

    fn rloc(repo: &str, path: &str) -> Locator {
        Locator::new(repo, path).expect("valid locator")
    }

    #[test]
    fn merkle_ppr_cache_is_exact_across_generations_and_distinguishes_empty_and_small_top_k() {
        let a = loc("cluster_a/a.md");
        let b = loc("cluster_a/b.md");
        let c = loc("cluster_a/c.md");
        let far1 = loc("cluster_far/x.md");
        let far2 = loc("cluster_far/y.md");
        let far3 = loc("cluster_far/z.md");

        let g1 = TypedLinkGraph::build(
            vec![a.clone(), b.clone(), c.clone(), far1.clone(), far2.clone()],
            &[
                (a.clone(), b.clone(), EdgeKind::Navigational),
                (b.clone(), c.clone(), EdgeKind::Navigational),
                (far1.clone(), far2.clone(), EdgeKind::Navigational),
            ],
        );
        let g2 = TypedLinkGraph::build(
            vec![
                a.clone(),
                b.clone(),
                c.clone(),
                far1.clone(),
                far2.clone(),
                far3.clone(),
            ],
            &[
                (a.clone(), b.clone(), EdgeKind::Navigational),
                (b.clone(), c.clone(), EdgeKind::Navigational),
                (far1.clone(), far2.clone(), EdgeKind::Navigational),
                (far2.clone(), far3.clone(), EdgeKind::Navigational),
            ],
        );
        let g3 = TypedLinkGraph::build(
            vec![a.clone(), b.clone(), c.clone(), far1.clone(), far2.clone()],
            &[
                (a.clone(), b.clone(), EdgeKind::Navigational),
                (b.clone(), c.clone(), EdgeKind::Contributing),
                (far1.clone(), far2.clone(), EdgeKind::Navigational),
            ],
        );

        let seeds = vec![(a.clone(), 1.0)];
        // top_k = 3 matches visited.len() = 3 -> cross-gen local component hit is 100% exact!
        let cfg = PprConfig {
            top_k: 3,
            ..PprConfig::default()
        };
        let k1 = compute_ppr_merkle_key(&g1, &seeds, &[], 0.0, Some("vault"), &cfg);
        let k2 = compute_ppr_merkle_key(&g2, &seeds, &[], 0.0, Some("vault"), &cfg);
        let k3 = compute_ppr_merkle_key(&g3, &seeds, &[], 0.0, Some("vault"), &cfg);

        assert_eq!(
            k1, k2,
            "unrelated edit outside component must preserve Merkle key"
        );
        assert_ne!(
            k1, k3,
            "edge-kind change inside component must invalidate Merkle key"
        );

        let (rep1, tau1) = run_kernel_seeded_ppr_scoped(&g1, &seeds, Some("vault"), &cfg);
        let (rep2, tau2) = run_kernel_seeded_ppr_scoped(&g2, &seeds, Some("vault"), &cfg);
        assert_eq!(
            rep1, rep2,
            "cached report must match recomputed g2 report bit-for-bit"
        );
        assert!((tau1 - tau2).abs() < 1e-12);

        // B2: when top_k > visited.len(), disconnected edits change zero-score `ranked` -> key MUST differ!
        let cfg_wide = PprConfig {
            top_k: 20,
            ..PprConfig::default()
        };
        assert_ne!(
            compute_ppr_merkle_key(&g1, &seeds, &[], 0.0, Some("vault"), &cfg_wide),
            compute_ppr_merkle_key(&g2, &seeds, &[], 0.0, Some("vault"), &cfg_wide),
        );

        // B2: empty graph vs non-empty graph with unresolved seed must NEVER collide.
        let empty = TypedLinkGraph::build(Vec::new(), &[]);
        let single = TypedLinkGraph::build(vec![far1.clone()], &[]);
        assert_ne!(
            compute_ppr_merkle_key(&empty, &seeds, &[], 0.0, Some("vault"), &cfg),
            compute_ppr_merkle_key(&single, &seeds, &[], 0.0, Some("vault"), &cfg),
        );

        // B6: PprWalkCache preserves cross-gen hit and never regresses last_seen_gen on older thread.
        let mut cache = PprWalkCache::new(4, 3);
        assert!(cache.get(&k1, Generation(1)).is_none());
        cache.insert(k1, rep1.clone(), tau1, Generation(5));
        // Out-of-order older generation touch must NOT regress last_seen_gen back to 1.
        assert!(cache.get(&k2, Generation(1)).is_some());
        cache.lazy_cull(Generation(8)); // 8 - 5 == 3 <= max_age(3) -> survives!
        assert_eq!(cache.stats().entries, 1);
        cache.lazy_cull(Generation(9)); // 9 - 5 == 4 > max_age(3) -> lazily culled!
        assert_eq!(cache.stats().entries, 0);
        assert_eq!(cache.stats().lazy_evictions, 1);
    }

    #[test]
    fn incremental_leiden_compacts_revoked_repos_and_handles_isolated_deletion() {
        // B3: Revoked repo sorting BEFORE `public` (`aaa_secret` < `public`) must NOT shift
        // `public` community IDs or change its partition!
        let mut pub_nodes = Vec::new();
        let mut pub_edges = Vec::new();
        for f in 0..5 {
            for i in 0..4 {
                pub_nodes.push(rloc("public", &format!("dir{f}/n{i}.md")));
            }
            for i in 0..4 {
                pub_edges.push((
                    rloc("public", &format!("dir{f}/n{i}.md")),
                    rloc("public", &format!("dir{f}/n{}.md", (i + 1) % 4)),
                    EdgeKind::Navigational,
                ));
            }
        }
        let g_only_pub = TypedLinkGraph::build(pub_nodes.clone(), &pub_edges);
        let mut with_secret_nodes = pub_nodes.clone();
        for i in 0..7 {
            with_secret_nodes.push(rloc("aaa_secret", &format!("s{i}.md")));
        }
        let g_with_secret = TypedLinkGraph::build(with_secret_nodes, &pub_edges);

        let c_clean = fast_community_map_scoped(&g_only_pub, Some("public"));
        let c_secret = fast_community_map_scoped(&g_with_secret, Some("public"));
        assert_eq!(
            c_clean, c_secret,
            "B3: revoked repo sorting before allowed repo must have zero effect on community IDs"
        );
        assert_eq!(c_secret.values().copied().min(), Some(0));

        // Incremental warm-start + NB2 isolated deletion.
        let u1 = update_communities_incremental(&g_with_secret, None, Some("public"));
        assert_eq!(u1.mode, CommunityUpdateMode::FullRebuild);
        assert_eq!(u1.state.labels, c_clean);

        let u2 = update_communities_incremental(&g_with_secret, Some(&u1.state), Some("public"));
        assert_eq!(u2.mode, CommunityUpdateMode::CacheHit);

        // Add an isolated note in a fresh folder, then delete it -> both Incremental.
        let mut nodes_iso = pub_nodes.clone();
        let iso = rloc("public", "solo/orphan.md");
        nodes_iso.push(iso.clone());
        let g_with_iso = TypedLinkGraph::build(nodes_iso, &pub_edges);
        let u3 = update_communities_incremental(&g_with_iso, Some(&u1.state), Some("public"));
        assert_eq!(u3.mode, CommunityUpdateMode::Incremental);
        let u4 = update_communities_incremental(&g_only_pub, Some(&u3.state), Some("public"));
        assert_eq!(u4.mode, CommunityUpdateMode::Incremental);
        assert!(!u4.state.labels.contains_key(&iso));
    }
}
