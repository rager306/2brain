//! Pure-domain `Surprising Connections` detector (0 I/O, Miri-clean, Rule #18 repo-isolated).
//!
//! Surfaces high-value, unexpected cross-community bridges:
//! 1. `CrossCommunityBridge`: rare direct edges linking two distinct non-trivial Leiden
//!    communities whose endpoints share minimal local neighborhood overlap (low Jaccard).
//! 2. `UnexpectedTwoHopBridge`: non-adjacent cross-community note pairs linked exclusively through
//!    a low-degree mediator node bridging two otherwise disconnected communities.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use tb_contracts::{FxHashMap, Locator, NodeId, fx_hash_map};
use tb_graph::TypedLinkGraph;
use tb_syntax::EdgeKind;

/// Versioned schema identifier for `tb_surprising_connections` / `2brain surprising --json`.
pub const SURPRISING_SCHEMA_VERSION: &str = "2brain.surprising/v1";

/// Maximum undirected degree of a mediator node eligible for `UnexpectedTwoHopBridge`
/// (prevents high-degree star hubs from generating noisy Cartesian pairs).
const MAX_TWO_HOP_MEDIATOR_DEGREE: usize = 12;

/// Minimum size of both endpoint communities to filter out isolated 1-node noise.
const MIN_COMMUNITY_SIZE: usize = 2;

/// Kind of surprising structural connection.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SurprisingConnectionKind {
    CrossCommunityBridge,
    UnexpectedTwoHopBridge,
}

/// One ranked surprising connection between two notes in distinct communities.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SurprisingConnection {
    pub kind: SurprisingConnectionKind,
    pub from: Locator,
    pub to: Locator,
    pub bridge: Option<Locator>,
    pub from_community: usize,
    pub to_community: usize,
    pub from_community_size: usize,
    pub to_community_size: usize,
    pub inter_community_edges: usize,
    pub neighbor_jaccard: f64,
    pub edge_kind: Option<EdgeKind>,
    pub surprise_score: f64,
    pub explanation: String,
}

/// Complete `2brain.surprising/v1` report.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SurprisingConnectionsReport {
    pub schema_version: String,
    pub scope_repo: Option<String>,
    pub node_count: usize,
    pub community_count: usize,
    pub cross_community_edge_count: usize,
    pub connections: Vec<SurprisingConnection>,
    #[serde(default)]
    pub connections_total: usize,
    #[serde(default)]
    pub connections_truncated: bool,
}

fn edge_kind_strength(kind: EdgeKind) -> f64 {
    match kind {
        EdgeKind::Field | EdgeKind::Supersedes | EdgeKind::ConflictsWith => 1.0,
        EdgeKind::Contributing => 0.92,
        EdgeKind::Navigational => 0.78,
    }
}

fn canonical_comm_pair(a: usize, b: usize) -> (usize, usize) {
    if a <= b { (a, b) } else { (b, a) }
}

/// Discover surprising cross-community connections strictly scoped to `repo_filter` (Rule #18).
///
/// Nodes outside `repo_filter` are completely masked BEFORE computing community sizes,
/// inter-community edge rarity, neighbor Jaccard overlap, and 2-hop mediators.
#[must_use]
pub fn find_surprising_connections_scoped(
    graph: &TypedLinkGraph,
    communities: &BTreeMap<Locator, usize>,
    repo_filter: Option<&str>,
    limit: usize,
) -> SurprisingConnectionsReport {
    let cap = limit.clamp(1, 200);
    let n = graph.node_count();

    // 1. Mask unauthorized repositories and collect per-node community IDs + unmasked adjacency.
    let mut node_comm: Vec<Option<usize>> = vec![None; n];
    let mut comm_sizes: FxHashMap<usize, usize> = fx_hash_map();
    let mut active_nodes = 0usize;

    for (u, slot) in node_comm.iter_mut().enumerate() {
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
        if let Some(&cid) = communities.get(loc) {
            *slot = Some(cid);
            *comm_sizes.entry(cid).or_insert(0) += 1;
        }
    }

    if active_nodes < 2 || comm_sizes.len() < 2 {
        return empty_surprising_report(repo_filter, active_nodes, comm_sizes.len());
    }

    // Build sorted unmasked undirected neighbor sets and strongest directed EdgeKind per undirected pair.
    let mut unmasked_adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut pair_edge_kind: FxHashMap<(usize, usize), EdgeKind> = fx_hash_map();
    let mut inter_comm_counts: FxHashMap<(usize, usize), usize> = fx_hash_map();
    let mut cross_edges: Vec<(usize, usize, EdgeKind)> = Vec::new();

    for u in 0..n {
        if node_comm[u].is_none() {
            continue;
        }
        #[expect(clippy::cast_possible_truncation, reason = "node index fits u32")]
        let uid = NodeId(u as u32);
        let (out_nbs, out_kinds) = graph.out_neighbors(uid);
        for (&dst, &kind) in out_nbs.iter().zip(out_kinds.iter()) {
            let v = dst.0 as usize;
            if v == u || node_comm.get(v).copied().flatten().is_none() {
                continue;
            }
            let key = if u < v { (u, v) } else { (v, u) };
            pair_edge_kind
                .entry(key)
                .and_modify(|existing| {
                    if edge_kind_strength(kind) > edge_kind_strength(*existing) {
                        *existing = kind;
                    }
                })
                .or_insert(kind);
        }
        let mut nbs: Vec<usize> = graph
            .undirected_neighbors(uid)
            .iter()
            .map(|x| x.0 as usize)
            .filter(|&v| v != u && node_comm.get(v).copied().flatten().is_some())
            .collect();
        nbs.sort_unstable();
        nbs.dedup();
        unmasked_adj[u] = nbs;
    }

    for (u, nbs) in unmasked_adj.iter().enumerate() {
        let Some(cu) = node_comm[u] else {
            continue;
        };
        for &v in nbs {
            if u >= v {
                continue;
            }
            let Some(cv) = node_comm[v] else {
                continue;
            };
            if cu != cv {
                let kind = pair_edge_kind
                    .get(&(u, v))
                    .copied()
                    .unwrap_or(EdgeKind::Navigational);
                *inter_comm_counts
                    .entry(canonical_comm_pair(cu, cv))
                    .or_insert(0) += 1;
                cross_edges.push((u, v, kind));
            }
        }
    }

    let cross_community_edge_count = cross_edges.len();
    let log_n = ((active_nodes as f64) + 1.0).ln().max(1.0);
    let mut results: Vec<SurprisingConnection> = Vec::new();

    // 2. Score rare direct cross-community bridges.
    for &(u, v, kind) in &cross_edges {
        let cu = node_comm[u].expect("active u");
        let cv = node_comm[v].expect("active v");
        let size_u = comm_sizes.get(&cu).copied().unwrap_or(0);
        let size_v = comm_sizes.get(&cv).copied().unwrap_or(0);
        if size_u < MIN_COMMUNITY_SIZE || size_v < MIN_COMMUNITY_SIZE {
            continue;
        }
        let inter = inter_comm_counts
            .get(&canonical_comm_pair(cu, cv))
            .copied()
            .unwrap_or(1);
        let jaccard = sorted_jaccard(&unmasked_adj[u], &unmasked_adj[v]);
        let rarity = 1.0 / (1.0 + (inter as f64).ln());
        let scale = (((size_u.min(size_v) as f64) + 1.0).ln() / log_n).clamp(0.15, 1.0);
        let surprise_score = (rarity
            * (0.55 + 0.45 * (1.0 - jaccard))
            * (0.65 + 0.35 * scale)
            * edge_kind_strength(kind))
        .clamp(0.0, 1.0);

        #[expect(clippy::cast_possible_truncation, reason = "node index fits u32")]
        let Some(lu) = graph.locator(NodeId(u as u32)) else {
            continue;
        };
        #[expect(clippy::cast_possible_truncation, reason = "node index fits u32")]
        let Some(lv) = graph.locator(NodeId(v as u32)) else {
            continue;
        };
        let (from, to, fc, tc, fs, ts) = if lu <= lv {
            (lu.clone(), lv.clone(), cu, cv, size_u, size_v)
        } else {
            (lv.clone(), lu.clone(), cv, cu, size_v, size_u)
        };
        let explanation = format!(
            "rare direct {:?} bridge between community #{fc} (size={fs}) and #{tc} (size={ts}) with only {inter} inter-community edge(s) and {:.0}% neighbor overlap",
            kind,
            jaccard * 100.0
        );
        results.push(SurprisingConnection {
            kind: SurprisingConnectionKind::CrossCommunityBridge,
            from,
            to,
            bridge: None,
            from_community: fc,
            to_community: tc,
            from_community_size: fs,
            to_community_size: ts,
            inter_community_edges: inter,
            neighbor_jaccard: jaccard,
            edge_kind: Some(kind),
            surprise_score,
            explanation,
        });
    }

    // 3. Score unexpected 2-hop bridges through low-degree mediators when two non-trivial
    //    communities have <= 2 direct edges between them.
    // B5: keep the highest-scoring mediator per `(a, b)` pair (tie-breaking by bridge locator)
    // instead of letting the first lexicographical NodeId shadow a dedicated low-degree bridge.
    let mut best_two_hop: BTreeMap<(usize, usize), SurprisingConnection> = BTreeMap::new();
    for m in 0..n {
        if node_comm[m].is_none() {
            continue;
        }
        let nbs = &unmasked_adj[m];
        if nbs.len() < 2 || nbs.len() > MAX_TWO_HOP_MEDIATOR_DEGREE {
            continue;
        }
        #[expect(clippy::cast_possible_truncation, reason = "node index fits u32")]
        let Some(bridge_loc) = graph.locator(NodeId(m as u32)) else {
            continue;
        };
        for i in 0..nbs.len() {
            let a = nbs[i];
            let Some(ca) = node_comm[a] else {
                continue;
            };
            let size_a = comm_sizes.get(&ca).copied().unwrap_or(0);
            if size_a < MIN_COMMUNITY_SIZE {
                continue;
            }
            for &b in &nbs[i + 1..] {
                let Some(cb) = node_comm[b] else {
                    continue;
                };
                if ca == cb {
                    continue;
                }
                let size_b = comm_sizes.get(&cb).copied().unwrap_or(0);
                if size_b < MIN_COMMUNITY_SIZE {
                    continue;
                }
                // Skip if directly linked already.
                if unmasked_adj[a].binary_search(&b).is_ok() {
                    continue;
                }
                let inter = inter_comm_counts
                    .get(&canonical_comm_pair(ca, cb))
                    .copied()
                    .unwrap_or(0);
                if inter > 2 {
                    continue;
                }
                let jaccard = sorted_jaccard(&unmasked_adj[a], &unmasked_adj[b]);
                let rarity = 1.0 / (1.0 + ((inter + 1) as f64).ln());
                let mediator_focus = 1.0 / (1.0 + ((nbs.len() - 1) as f64).ln());
                let scale = (((size_a.min(size_b) as f64) + 1.0).ln() / log_n).clamp(0.15, 1.0);
                let surprise_score = (0.85
                    * rarity
                    * mediator_focus
                    * (0.55 + 0.45 * (1.0 - jaccard))
                    * (0.65 + 0.35 * scale))
                    .clamp(0.0, 1.0);

                #[expect(clippy::cast_possible_truncation, reason = "node index fits u32")]
                let Some(la) = graph.locator(NodeId(a as u32)) else {
                    continue;
                };
                #[expect(clippy::cast_possible_truncation, reason = "node index fits u32")]
                let Some(lb) = graph.locator(NodeId(b as u32)) else {
                    continue;
                };
                let (from, to, fc, tc, fs, ts) = if la <= lb {
                    (la.clone(), lb.clone(), ca, cb, size_a, size_b)
                } else {
                    (lb.clone(), la.clone(), cb, ca, size_b, size_a)
                };
                let explanation = format!(
                    "unexpected 2-hop bridge via '{}::{}' (deg={}) linking community #{fc} (size={fs}) and #{tc} (size={ts}) ({inter} direct inter-community edge(s))",
                    bridge_loc.repo,
                    bridge_loc.path,
                    nbs.len()
                );
                let candidate = SurprisingConnection {
                    kind: SurprisingConnectionKind::UnexpectedTwoHopBridge,
                    from,
                    to,
                    bridge: Some(bridge_loc.clone()),
                    from_community: fc,
                    to_community: tc,
                    from_community_size: fs,
                    to_community_size: ts,
                    inter_community_edges: inter,
                    neighbor_jaccard: jaccard,
                    edge_kind: None,
                    surprise_score,
                    explanation,
                };
                let pair = if a < b { (a, b) } else { (b, a) };
                match best_two_hop.get(&pair) {
                    Some(prev)
                        if prev
                            .surprise_score
                            .total_cmp(&candidate.surprise_score)
                            .is_gt()
                            || (prev
                                .surprise_score
                                .total_cmp(&candidate.surprise_score)
                                .is_eq()
                                && prev.bridge <= candidate.bridge) => {}
                    _ => {
                        best_two_hop.insert(pair, candidate);
                    }
                }
            }
        }
    }
    results.extend(best_two_hop.into_values());

    results.sort_by(|a, b| {
        b.surprise_score
            .total_cmp(&a.surprise_score)
            .then_with(|| a.kind.cmp(&b.kind))
            .then_with(|| a.from.cmp(&b.from))
            .then_with(|| a.to.cmp(&b.to))
            .then_with(|| a.bridge.cmp(&b.bridge))
    });
    let connections_total = results.len();
    results.truncate(cap);
    let connections_truncated = connections_total > results.len();

    SurprisingConnectionsReport {
        schema_version: SURPRISING_SCHEMA_VERSION.to_owned(),
        scope_repo: repo_filter.map(str::to_owned),
        node_count: active_nodes,
        community_count: comm_sizes.len(),
        cross_community_edge_count,
        connections: results,
        connections_total,
        connections_truncated,
    }
}

fn empty_surprising_report(
    repo_filter: Option<&str>,
    node_count: usize,
    community_count: usize,
) -> SurprisingConnectionsReport {
    SurprisingConnectionsReport {
        schema_version: SURPRISING_SCHEMA_VERSION.to_owned(),
        scope_repo: repo_filter.map(str::to_owned),
        node_count,
        community_count,
        cross_community_edge_count: 0,
        connections: Vec::new(),
        connections_total: 0,
        connections_truncated: false,
    }
}

/// Exact Jaccard similarity of two sorted `usize` slices in $O(|a| + |b|)$.
fn sorted_jaccard(a: &[usize], b: &[usize]) -> f64 {
    if a.is_empty() && b.is_empty() {
        return 0.0;
    }
    let mut i = 0usize;
    let mut j = 0usize;
    let mut inter = 0usize;
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Equal => {
                inter += 1;
                i += 1;
                j += 1;
            }
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
        }
    }
    let union = a.len() + b.len() - inter;
    if union == 0 {
        0.0
    } else {
        inter as f64 / union as f64
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fast_community_map_scoped;

    fn loc(repo: &str, path: &str) -> Locator {
        Locator::new(repo, path).expect("valid locator")
    }

    #[test]
    fn finds_rare_cross_community_and_two_hop_bridges_with_repo_isolation() {
        // Cluster A (public): a0-a1-a2-a3 clique
        // Cluster B (public): b0-b1-b2-b3 clique
        // Single structural bridge a0 -> b0
        // Secret repo node s0 linked to a0 and b1 (must be completely masked under repo_filter="public").
        let mut nodes = Vec::new();
        let mut edges = Vec::new();
        for i in 0..4 {
            nodes.push(loc("public", &format!("a/a{i}.md")));
            nodes.push(loc("public", &format!("b/b{i}.md")));
        }
        let s0 = loc("secret", "s/s0.md");
        let s1 = loc("secret", "s/s1.md");
        nodes.push(s0.clone());
        nodes.push(s1.clone());

        for i in 0..4 {
            for j in (i + 1)..4 {
                edges.push((
                    loc("public", &format!("a/a{i}.md")),
                    loc("public", &format!("a/a{j}.md")),
                    EdgeKind::Navigational,
                ));
                edges.push((
                    loc("public", &format!("b/b{i}.md")),
                    loc("public", &format!("b/b{j}.md")),
                    EdgeKind::Navigational,
                ));
            }
        }
        // Single rare structural wormhole a0 -> b0
        edges.push((
            loc("public", "a/a0.md"),
            loc("public", "b/b0.md"),
            EdgeKind::Field,
        ));
        // Secret cross-repo edges that must not leak under repo_filter="public"
        edges.push((s0.clone(), s1, EdgeKind::Field));
        edges.push((s0.clone(), loc("public", "a/a0.md"), EdgeKind::Field));
        edges.push((s0, loc("public", "b/b1.md"), EdgeKind::Field));

        let graph = TypedLinkGraph::build(nodes, &edges);
        let comms = fast_community_map_scoped(&graph, Some("public"));
        let report = find_surprising_connections_scoped(&graph, &comms, Some("public"), 10);

        assert_eq!(report.schema_version, SURPRISING_SCHEMA_VERSION);
        assert_eq!(report.scope_repo.as_deref(), Some("public"));
        assert_eq!(report.node_count, 8);
        assert_eq!(report.cross_community_edge_count, 1);
        assert!(!report.connections.is_empty());

        // Top hit must be the rare direct structural wormhole a0 <-> b0.
        let top = &report.connections[0];
        assert_eq!(top.kind, SurprisingConnectionKind::CrossCommunityBridge);
        assert_eq!(top.from, loc("public", "a/a0.md"));
        assert_eq!(top.to, loc("public", "b/b0.md"));
        assert_eq!(top.inter_community_edges, 1);
        assert!(top.surprise_score > 0.5);

        // Secret nodes must never appear anywhere in scoped connections.
        assert!(report.connections.iter().all(|c| c.from.repo == "public"
            && c.to.repo == "public"
            && c.bridge.as_ref().is_none_or(|b| b.repo == "public")));
    }
}
