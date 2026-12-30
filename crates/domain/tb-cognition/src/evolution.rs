//! Pure-domain Difference Graph (`G(T1) -> G(T2)`), Change-Driven Decay,
//! and Hub Fragility / Overloaded MOC Split Analysis (`0` I/O, Miri-clean).

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

use serde::{Deserialize, Serialize};
use tb_contracts::{Locator, NodeId};
use tb_graph::TypedLinkGraph;

use crate::{analyze_topology, brandes_betweenness};

/// Per-node metadata + content digest needed for snapshot comparison and decay analysis.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SnapshotNodeMeta {
    pub locator: Locator,
    pub sha256: String,
    pub kind: Option<String>,
    pub status: Option<String>,
}

/// Quantitative topological shift between two graph snapshots.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TopologyDelta {
    pub nodes_before: usize,
    pub nodes_after: usize,
    pub delta_nodes: isize,
    pub edges_before: usize,
    pub edges_after: usize,
    pub delta_edges: isize,
    pub density_before: f64,
    pub density_after: f64,
    pub delta_density: f64,
    pub bridges_before: usize,
    pub bridges_after: usize,
    pub delta_bridges: isize,
    pub articulations_before: usize,
    pub articulations_after: usize,
    pub delta_articulations: isize,
    pub modularity_before: f64,
    pub modularity_after: f64,
    pub delta_modularity: f64,
}

/// Note whose Brandes betweenness shifted meaningfully between snapshots.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BetweennessMover {
    pub locator: Locator,
    pub kind: Option<String>,
    pub bc_before: f64,
    pub bc_after: f64,
    pub delta_bc: f64,
    pub role: String,
}

/// Note flagged for review by Change-Driven Decay (never triggered by age alone).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DecayCandidate {
    pub locator: Locator,
    pub kind: Option<String>,
    pub durable_kind: bool,
    pub reason: String,
    pub changed_sources: Vec<Locator>,
    pub removed_sources: Vec<Locator>,
}

/// Edge diff sample pair.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct EdgeDiffEntry {
    pub from: Locator,
    pub to: Locator,
}

/// Full structural & topological diff between two snapshots `G(T1) -> G(T2)`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SnapshotDiffReport {
    pub added_nodes_count: usize,
    pub removed_nodes_count: usize,
    pub modified_nodes_count: usize,
    pub added_nodes: Vec<Locator>,
    pub removed_nodes: Vec<Locator>,
    pub modified_nodes: Vec<Locator>,
    pub added_edges_count: usize,
    pub removed_edges_count: usize,
    pub sample_added_edges: Vec<EdgeDiffEntry>,
    pub sample_removed_edges: Vec<EdgeDiffEntry>,
    pub topology_delta: TopologyDelta,
    pub top_movers: Vec<BetweennessMover>,
    #[serde(default)]
    pub top_movers_total: usize,
    #[serde(default)]
    pub top_movers_truncated: bool,
    pub decay_candidates: Vec<DecayCandidate>,
    #[serde(default)]
    pub decay_candidates_total: usize,
    #[serde(default)]
    pub decay_candidates_truncated: bool,
    pub durable_protected_count: usize,
}

/// Durable knowledge types that must NEVER decay on calendar age alone.
#[must_use]
pub fn is_durable_kind(kind: Option<&str>) -> bool {
    kind.is_some_and(|k| {
        matches!(
            k.to_ascii_lowercase().as_str(),
            "principle" | "pattern" | "moc" | "guide" | "rule" | "mental-model" | "invariant"
        )
    })
}

/// Compute a pure-domain structural + topological diff between two graph snapshots,
/// including emerging/fading gateways and change-driven decay candidates.
#[must_use]
pub fn diff_snapshots(
    before_graph: &TypedLinkGraph,
    before_meta: &[SnapshotNodeMeta],
    after_graph: &TypedLinkGraph,
    after_meta: &[SnapshotNodeMeta],
    limit: usize,
) -> SnapshotDiffReport {
    let limit = limit.clamp(1, 200);

    let before_map: BTreeMap<&Locator, &SnapshotNodeMeta> =
        before_meta.iter().map(|m| (&m.locator, m)).collect();
    let after_map: BTreeMap<&Locator, &SnapshotNodeMeta> =
        after_meta.iter().map(|m| (&m.locator, m)).collect();

    let mut added_nodes = Vec::new();
    let mut removed_nodes = Vec::new();
    let mut modified_nodes = Vec::new();
    let mut modified_set: BTreeSet<Locator> = BTreeSet::new();
    let mut removed_set: BTreeSet<Locator> = BTreeSet::new();

    for (&loc, meta) in &after_map {
        match before_map.get(loc) {
            None => added_nodes.push(loc.clone()),
            Some(prev) => {
                if prev.sha256 != meta.sha256 {
                    modified_nodes.push(loc.clone());
                    modified_set.insert(loc.clone());
                }
            }
        }
    }
    for &loc in before_map.keys() {
        if !after_map.contains_key(loc) {
            removed_nodes.push(loc.clone());
            removed_set.insert(loc.clone());
        }
    }

    // Collect canonical directed edge sets `(from_locator, to_locator)`.
    let before_edges = collect_edges(before_graph);
    let after_edges = collect_edges(after_graph);

    let mut added_edges: Vec<EdgeDiffEntry> = after_edges
        .difference(&before_edges)
        .map(|(f, t)| EdgeDiffEntry {
            from: f.clone(),
            to: t.clone(),
        })
        .collect();
    let mut removed_edges: Vec<EdgeDiffEntry> = before_edges
        .difference(&after_edges)
        .map(|(f, t)| EdgeDiffEntry {
            from: f.clone(),
            to: t.clone(),
        })
        .collect();
    let added_edges_count = added_edges.len();
    let removed_edges_count = removed_edges.len();
    added_edges.truncate(limit);
    removed_edges.truncate(limit);

    // Topology metrics + modularity delta (lightweight: peel_top_k=0).
    let before_shape = before_graph.shape();
    let after_shape = after_graph.shape();
    let before_health = before_graph.health();
    let after_health = after_graph.health();
    let before_topo = analyze_topology(before_graph, 0, 5);
    let after_topo = analyze_topology(after_graph, 0, 5);

    let topology_delta = TopologyDelta {
        nodes_before: before_shape.node_count,
        nodes_after: after_shape.node_count,
        delta_nodes: after_shape.node_count as isize - before_shape.node_count as isize,
        edges_before: before_shape.edge_count,
        edges_after: after_shape.edge_count,
        delta_edges: after_shape.edge_count as isize - before_shape.edge_count as isize,
        density_before: before_shape.density,
        density_after: after_shape.density,
        delta_density: after_shape.density - before_shape.density,
        bridges_before: before_health.bridges.len(),
        bridges_after: after_health.bridges.len(),
        delta_bridges: after_health.bridges.len() as isize - before_health.bridges.len() as isize,
        articulations_before: before_health.articulation_points.len(),
        articulations_after: after_health.articulation_points.len(),
        delta_articulations: after_health.articulation_points.len() as isize
            - before_health.articulation_points.len() as isize,
        modularity_before: before_topo.communities.modularity,
        modularity_after: after_topo.communities.modularity,
        delta_modularity: after_topo.communities.modularity - before_topo.communities.modularity,
    };

    // Betweenness movers across shared nodes.
    let bc_before = brandes_betweenness(before_graph, None);
    let bc_after = brandes_betweenness(after_graph, None);
    let mut bc_before_by_loc: HashMap<&Locator, f64> = HashMap::new();
    for (i, &val) in bc_before.iter().enumerate() {
        #[expect(clippy::cast_possible_truncation, reason = "node index fits u32")]
        if let Some(loc) = before_graph.locator(NodeId(i as u32)) {
            bc_before_by_loc.insert(loc, val);
        }
    }
    let mut movers: Vec<BetweennessMover> = Vec::new();
    for (i, &cur) in bc_after.iter().enumerate() {
        #[expect(clippy::cast_possible_truncation, reason = "node index fits u32")]
        let Some(loc) = after_graph.locator(NodeId(i as u32)) else {
            continue;
        };
        let prev = bc_before_by_loc.get(loc).copied().unwrap_or(0.0);
        let delta = cur - prev;
        if delta.abs() > 1e-6 {
            let role = if delta > 0.0 {
                "emerging_gateway"
            } else {
                "fading_hub"
            };
            movers.push(BetweennessMover {
                locator: loc.clone(),
                kind: after_map.get(loc).and_then(|m| m.kind.clone()),
                bc_before: prev,
                bc_after: cur,
                delta_bc: delta,
                role: role.to_owned(),
            });
        }
    }
    movers.sort_by(|a, b| {
        b.delta_bc
            .abs()
            .total_cmp(&a.delta_bc.abs())
            .then_with(|| a.locator.cmp(&b.locator))
    });
    let (top_movers_total, top_movers_truncated) = truncate_with_total(&mut movers, limit);

    // Change-Driven Decay: inspect unchanged notes in `after` whose outbound sources
    // (links present in `before` or `after`) were modified or removed.
    let mut decay_candidates: Vec<DecayCandidate> = Vec::new();
    let mut durable_protected_count = 0usize;

    for (loc, meta) in &after_map {
        let durable = is_durable_kind(meta.kind.as_deref());
        // Skip notes that were themselves just updated or newly created.
        if modified_set.contains(*loc) || !before_map.contains_key(*loc) {
            continue;
        }
        let mut changed_sources = BTreeSet::new();
        let mut removed_sources = BTreeSet::new();

        // Check outbound links in `after` that point to modified targets.
        if let Some(id) = after_graph.node_id(loc) {
            for &dst in after_graph.out_neighbors(id).0 {
                if let Some(dst_loc) = after_graph.locator(dst)
                    && modified_set.contains(dst_loc)
                {
                    changed_sources.insert(dst_loc.clone());
                }
            }
        }
        // Check outbound links that existed in `before` and pointed to now-removed targets.
        if let Some(prev_id) = before_graph.node_id(loc) {
            for &dst in before_graph.out_neighbors(prev_id).0 {
                if let Some(dst_loc) = before_graph.locator(dst)
                    && removed_set.contains(dst_loc)
                {
                    removed_sources.insert(dst_loc.clone());
                }
            }
        }

        if changed_sources.is_empty() && removed_sources.is_empty() {
            if durable {
                durable_protected_count += 1;
            }
            continue;
        }

        let reason = match (changed_sources.len(), removed_sources.len()) {
            (c, 0) => format!("{c} referenced source note(s) changed since baseline"),
            (0, r) => format!("{r} referenced source note(s) were removed since baseline"),
            (c, r) => {
                format!("{c} referenced source(s) changed and {r} were removed since baseline")
            }
        };
        decay_candidates.push(DecayCandidate {
            locator: (*loc).clone(),
            kind: meta.kind.clone(),
            durable_kind: durable,
            reason,
            changed_sources: changed_sources.into_iter().collect(),
            removed_sources: removed_sources.into_iter().collect(),
        });
    }
    decay_candidates.sort_by(|a, b| {
        let score_a = a.removed_sources.len() * 2 + a.changed_sources.len();
        let score_b = b.removed_sources.len() * 2 + b.changed_sources.len();
        score_b
            .cmp(&score_a)
            .then_with(|| a.locator.cmp(&b.locator))
    });
    let (decay_candidates_total, decay_candidates_truncated) =
        truncate_with_total(&mut decay_candidates, limit);

    let (added_nodes_count, _) = truncate_with_total(&mut added_nodes, limit);
    let (removed_nodes_count, _) = truncate_with_total(&mut removed_nodes, limit);
    let (modified_nodes_count, _) = truncate_with_total(&mut modified_nodes, limit);

    SnapshotDiffReport {
        added_nodes_count,
        removed_nodes_count,
        modified_nodes_count,
        added_nodes,
        removed_nodes,
        modified_nodes,
        added_edges_count,
        removed_edges_count,
        sample_added_edges: added_edges,
        sample_removed_edges: removed_edges,
        topology_delta,
        top_movers: movers,
        top_movers_total,
        top_movers_truncated,
        decay_candidates,
        decay_candidates_total,
        decay_candidates_truncated,
        durable_protected_count,
    }
}

fn truncate_with_total<T>(items: &mut Vec<T>, limit: usize) -> (usize, bool) {
    let total = items.len();
    items.truncate(limit);
    (total, total > items.len())
}

fn collect_edges(graph: &TypedLinkGraph) -> BTreeSet<(Locator, Locator)> {
    let mut set = BTreeSet::new();
    for i in 0..graph.node_count() {
        #[expect(clippy::cast_possible_truncation, reason = "node index fits u32")]
        let src_id = NodeId(i as u32);
        let Some(src_loc) = graph.locator(src_id) else {
            continue;
        };
        for &dst_id in graph.out_neighbors(src_id).0 {
            if let Some(dst_loc) = graph.locator(dst_id) {
                set.insert((src_loc.clone(), dst_loc.clone()));
            }
        }
    }
    set
}

// === Hub Fragility & Overloaded MOC Split Analysis ===

/// Minimum undirected degree for a fragile articulation hub to be classified as overloaded
/// (`split_into_map_and_satellites`), shared across [`analyze_fragility_scoped`],
/// `2brain doctor`, and post-write hub-overload diagnostics.
pub const OVERLOADED_HUB_DEGREE: usize = 6;

/// Minimum detached node count for a fragile articulation hub to be classified as overloaded
/// (`split_into_map_and_satellites`).
pub const OVERLOADED_HUB_DETACHED: usize = 2;

/// One fragile articulation hub and its exact disconnection impact.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HubFragilityEntry {
    pub locator: Locator,
    pub kind: Option<String>,
    pub degree: usize,
    pub betweenness: f64,
    /// Number of connected sub-fragments created within this hub's component if removed.
    pub fragmentation_components: usize,
    /// Exact additional connected components created upon removing this hub
    /// (`components(G \ {u}) - components(G) = fragmentation_components.saturating_sub(1)`).
    #[serde(default)]
    pub components_created: usize,
    /// Number of unordered Leiden community pairs among this hub's unmasked neighbors whose
    /// post-removal neighbor sets fall into completely disjoint fragments in `G \ {u}`.
    #[serde(default)]
    pub inter_community_bridges_severed: usize,
    /// Total nodes separated from the main branch if this hub is removed.
    pub detached_nodes: usize,
    /// Size of the largest detached island (excluding the largest remaining main branch).
    pub largest_detached_island: usize,
    pub recommended_action: String,
    /// Representative anchor notes from detached islands (candidate satellites).
    pub satellite_hints: Vec<Locator>,
}

/// Check whether a single node `locator` is an overloaded fragile hub under `repo_filter`
/// (exact parity with [`analyze_fragility_scoped`] and `2brain doctor`'s `overloaded-hub` check).
///
/// Returns `Some((degree, detached_nodes))` strictly when:
/// - `locator` exists in `graph` and belongs to `repo_filter` (when `Some`),
/// - its unmasked undirected `degree >= OVERLOADED_HUB_DEGREE`, and
/// - removing it splits its unmasked neighborhood into `>= 2` fragments with
///   `detached_nodes >= OVERLOADED_HUB_DETACHED`.
///
/// Performs an O(1) fast-skip whenever `degree < OVERLOADED_HUB_DEGREE` without allocating.
#[must_use]
pub fn check_hub_overloaded_scoped(
    graph: &TypedLinkGraph,
    locator: &Locator,
    repo_filter: Option<&str>,
) -> Option<(usize, usize)> {
    if let Some(allowed) = repo_filter
        && locator.repo != allowed
    {
        return None;
    }
    let nid = graph.node_id(locator)?;
    let u = nid.0 as usize;
    let in_scope = |id: NodeId| match repo_filter {
        Some(allowed) => graph.locator(id).is_some_and(|loc| loc.repo == allowed),
        None => true,
    };
    let neighbors = graph.undirected_neighbors(nid);
    let degree = neighbors
        .iter()
        .filter(|&&nb| nb != nid && in_scope(nb))
        .count();
    if degree < OVERLOADED_HUB_DEGREE {
        return None;
    }

    let n = graph.node_count();
    let mut visited = vec![false; n];
    visited[u] = true;
    let mut queue = VecDeque::new();
    let mut total_reach = 0usize;
    let mut max_fragment = 0usize;
    let mut fragment_count = 0usize;

    for &nb in neighbors {
        let nb_i = nb.0 as usize;
        if visited[nb_i] || !in_scope(nb) {
            continue;
        }
        visited[nb_i] = true;
        queue.clear();
        queue.push_back(nb_i);
        let mut size = 0usize;
        while let Some(cur) = queue.pop_front() {
            size += 1;
            #[expect(clippy::cast_possible_truncation, reason = "node index fits u32")]
            let cur_id = NodeId(cur as u32);
            for &nxt in graph.undirected_neighbors(cur_id) {
                let nxt_i = nxt.0 as usize;
                if !visited[nxt_i] && in_scope(nxt) {
                    visited[nxt_i] = true;
                    queue.push_back(nxt_i);
                }
            }
        }
        fragment_count += 1;
        total_reach += size;
        if size > max_fragment {
            max_fragment = size;
        }
    }

    if fragment_count < 2 {
        return None;
    }
    let detached_nodes = total_reach.saturating_sub(max_fragment);
    if detached_nodes >= OVERLOADED_HUB_DETACHED {
        Some((degree, detached_nodes))
    } else {
        None
    }
}

/// Complete Hub Fragility report over articulation points and bridge edges.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FragilityReport {
    pub total_nodes: usize,
    pub total_edges: usize,
    pub articulation_point_count: usize,
    pub bridge_edge_count: usize,
    pub overloaded_hub_count: usize,
    pub fragile_hubs: Vec<HubFragilityEntry>,
}

/// Analyze structural hub fragility: find articulation points, measure exact
/// fragmentation impact upon removal, and recommend `map + satellite` splits
/// for overloaded MOCs/hubs.
#[must_use]
pub fn analyze_fragility(
    graph: &TypedLinkGraph,
    kind_by_locator: &BTreeMap<Locator, Option<String>>,
    limit: usize,
) -> FragilityReport {
    analyze_fragility_scoped(graph, kind_by_locator, None, limit)
}

/// Repo-scoped variant of [`analyze_fragility`] enforcing Rule #18 isolation: when
/// `repo_filter` is `Some(allowed)`, nodes outside `allowed` are completely masked out before
/// articulation-point discovery, Brandes betweenness, degree, and fragmentation BFS so revoked
/// repositories can never influence degrees, counts, or top-`limit` hub selection.
#[must_use]
pub fn analyze_fragility_scoped(
    graph: &TypedLinkGraph,
    kind_by_locator: &BTreeMap<Locator, Option<String>>,
    repo_filter: Option<&str>,
    limit: usize,
) -> FragilityReport {
    let limit = limit.clamp(1, 200);
    let n = graph.node_count();
    let masked: Vec<bool> = match repo_filter {
        Some(allowed) => (0..n)
            .map(|u| {
                #[expect(clippy::cast_possible_truncation, reason = "node index fits u32")]
                let id = NodeId(u as u32);
                !graph.locator(id).is_some_and(|loc| loc.repo == allowed)
            })
            .collect(),
        None => vec![false; n],
    };

    let (total_nodes, total_edges, art_nodes, bridge_edge_count) = if repo_filter.is_some() {
        let mut active_nodes = 0usize;
        let mut directed_edges = 0usize;
        for (u, &is_m) in masked.iter().enumerate() {
            if is_m {
                continue;
            }
            active_nodes += 1;
            #[expect(clippy::cast_possible_truncation, reason = "node index fits u32")]
            let uid = NodeId(u as u32);
            for &dst in graph.out_neighbors(uid).0 {
                if !masked[dst.0 as usize] {
                    directed_edges += 1;
                }
            }
        }
        let (arts, bridges) = find_scoped_articulations_and_bridges(graph, &masked);
        (active_nodes, directed_edges, arts, bridges)
    } else {
        let shape = graph.shape();
        let health = graph.health();
        let arts: Vec<usize> = health
            .articulation_points
            .iter()
            .filter_map(|loc| graph.node_id(loc).map(|id| id.0 as usize))
            .collect();
        (
            shape.node_count,
            shape.edge_count,
            arts,
            health.bridges.len(),
        )
    };

    let bc = brandes_betweenness(graph, repo_filter.map(|_| masked.as_slice()));

    let mut hubs: Vec<HubFragilityEntry> = Vec::new();
    let mut visited = vec![0u32; n];
    let mut epoch = 0u32;
    let mut queue = VecDeque::new();

    for &u in &art_nodes {
        if masked[u] {
            continue;
        }
        #[expect(clippy::cast_possible_truncation, reason = "node index fits u32")]
        let art_id = NodeId(u as u32);
        let Some(art_loc) = graph.locator(art_id) else {
            continue;
        };
        let neighbors = graph.undirected_neighbors(art_id);
        let degree = neighbors.iter().filter(|nb| !masked[nb.0 as usize]).count();
        if degree < 2 {
            continue;
        }

        epoch = epoch.wrapping_add(1);
        if epoch == 0 {
            visited.fill(0);
            epoch = 1;
        }
        visited[u] = epoch;

        // Explore connected components reachable from u's unmasked neighbors without passing through u.
        let mut fragments: Vec<(usize, usize)> = Vec::new(); // (size, representative_node)
        for &nb in neighbors {
            let nb_i = nb.0 as usize;
            if masked[nb_i] || visited[nb_i] == epoch {
                continue;
            }
            visited[nb_i] = epoch;
            queue.clear();
            queue.push_back(nb_i);
            let mut size = 0usize;
            let mut best_rep = nb_i;
            let mut best_deg = graph
                .undirected_neighbors(nb)
                .iter()
                .filter(|x| !masked[x.0 as usize])
                .count();
            while let Some(cur) = queue.pop_front() {
                size += 1;
                #[expect(clippy::cast_possible_truncation, reason = "node index fits u32")]
                let cur_id = NodeId(cur as u32);
                let cur_deg = graph
                    .undirected_neighbors(cur_id)
                    .iter()
                    .filter(|x| !masked[x.0 as usize])
                    .count();
                if cur_deg > best_deg || (cur_deg == best_deg && cur < best_rep) {
                    best_deg = cur_deg;
                    best_rep = cur;
                }
                for &nxt in graph.undirected_neighbors(cur_id) {
                    let nxt_i = nxt.0 as usize;
                    if !masked[nxt_i] && visited[nxt_i] != epoch {
                        visited[nxt_i] = epoch;
                        queue.push_back(nxt_i);
                    }
                }
            }
            fragments.push((size, best_rep));
        }

        if fragments.len() < 2 {
            continue;
        }
        fragments.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let detached_fragments = &fragments[1..];
        let detached_nodes: usize = detached_fragments.iter().map(|(s, _)| *s).sum();
        let largest_detached_island = detached_fragments.first().map_or(0, |(s, _)| *s);
        let satellite_hints: Vec<Locator> = detached_fragments
            .iter()
            .take(4)
            .filter_map(|&(_, rep)| {
                #[expect(clippy::cast_possible_truncation, reason = "node index fits u32")]
                graph.locator(NodeId(rep as u32)).cloned()
            })
            .collect();

        let recommended_action =
            if degree >= OVERLOADED_HUB_DEGREE && detached_nodes >= OVERLOADED_HUB_DETACHED {
                "split_into_map_and_satellites"
            } else if detached_nodes >= OVERLOADED_HUB_DETACHED {
                "add_redundant_cross_links"
            } else {
                "monitor_single_point_of_failure"
            };

        hubs.push(HubFragilityEntry {
            locator: art_loc.clone(),
            kind: kind_by_locator.get(art_loc).cloned().flatten(),
            degree,
            betweenness: bc.get(u).copied().unwrap_or(0.0),
            fragmentation_components: fragments.len(),
            components_created: fragments.len().saturating_sub(1),
            inter_community_bridges_severed: 0,
            detached_nodes,
            largest_detached_island,
            recommended_action: recommended_action.to_owned(),
            satellite_hints,
        });
    }

    hubs.sort_by(|a, b| {
        b.detached_nodes
            .cmp(&a.detached_nodes)
            .then_with(|| b.fragmentation_components.cmp(&a.fragmentation_components))
            .then_with(|| b.betweenness.total_cmp(&a.betweenness))
            .then_with(|| a.locator.cmp(&b.locator))
    });

    let overloaded_hub_count = hubs
        .iter()
        .filter(|h| h.recommended_action == "split_into_map_and_satellites")
        .count();
    hubs.truncate(limit);

    // F18 Counterfactual Hub-Impact: run ONE compacted single-seed Leiden pass (Rule #18) and
    // measure inter-community bridges completely severed in `G \ {u}` for the top-`limit` hubs.
    if !hubs.is_empty() {
        let (adj, orig_nodes) = crate::build_compacted_adj(graph, repo_filter);
        let (labels, _) = crate::detect_connected_communities(&adj, 0x51a7_c0de);
        let mut orig_comm: Vec<Option<usize>> = vec![None; n];
        for (cu, &orig_u) in orig_nodes.iter().enumerate() {
            if let Some(&cid) = labels.get(cu) {
                orig_comm[orig_u] = Some(cid);
            }
        }
        let mut frag_id = vec![0usize; n];
        for hub in &mut hubs {
            let Some(art_id) = graph.node_id(&hub.locator) else {
                continue;
            };
            let u = art_id.0 as usize;
            epoch = epoch.wrapping_add(1);
            if epoch == 0 {
                visited.fill(0);
                epoch = 1;
            }
            visited[u] = epoch;
            let mut next_frag = 0usize;
            for &nb in graph.undirected_neighbors(art_id) {
                let nb_i = nb.0 as usize;
                if nb_i == u || masked[nb_i] || visited[nb_i] == epoch {
                    continue;
                }
                visited[nb_i] = epoch;
                frag_id[nb_i] = next_frag;
                queue.clear();
                queue.push_back(nb_i);
                while let Some(cur) = queue.pop_front() {
                    #[expect(clippy::cast_possible_truncation, reason = "node index fits u32")]
                    let cur_id = NodeId(cur as u32);
                    for &nxt in graph.undirected_neighbors(cur_id) {
                        let nxt_i = nxt.0 as usize;
                        if !masked[nxt_i] && visited[nxt_i] != epoch {
                            visited[nxt_i] = epoch;
                            frag_id[nxt_i] = next_frag;
                            queue.push_back(nxt_i);
                        }
                    }
                }
                next_frag += 1;
            }

            let mut comm_frags: BTreeMap<usize, BTreeSet<usize>> = BTreeMap::new();
            for &nb in graph.undirected_neighbors(art_id) {
                let nb_i = nb.0 as usize;
                if nb_i == u || masked[nb_i] {
                    continue;
                }
                if let Some(cid) = orig_comm[nb_i] {
                    comm_frags.entry(cid).or_default().insert(frag_id[nb_i]);
                }
            }
            let sets: Vec<&BTreeSet<usize>> = comm_frags.values().collect();
            let mut severed = 0usize;
            for i in 0..sets.len() {
                for j in (i + 1)..sets.len() {
                    if sets[i].is_disjoint(sets[j]) {
                        severed += 1;
                    }
                }
            }
            hub.inter_community_bridges_severed = severed;
        }
    }

    FragilityReport {
        total_nodes,
        total_edges,
        articulation_point_count: art_nodes.len(),
        bridge_edge_count,
        overloaded_hub_count,
        fragile_hubs: hubs,
    }
}

/// Iterative Tarjan articulation points & bridge counter over the unmasked undirected subgraph.
fn find_scoped_articulations_and_bridges(
    graph: &TypedLinkGraph,
    masked: &[bool],
) -> (Vec<usize>, usize) {
    let n = graph.node_count();
    let mut disc = vec![0u32; n];
    let mut low = vec![0u32; n];
    let mut parent = vec![usize::MAX; n];
    let mut is_art = vec![false; n];
    let mut root_children = vec![0usize; n];
    let mut timer = 0u32;
    let mut bridges = 0usize;

    for start in 0..n {
        if masked[start] || disc[start] != 0 {
            continue;
        }
        // Iterative DFS stack: (node, next_neighbor_idx)
        let mut stack: Vec<(usize, usize)> = vec![(start, 0)];
        timer += 1;
        disc[start] = timer;
        low[start] = timer;

        while let Some((u, idx)) = stack.last_mut() {
            let u_val = *u;
            #[expect(clippy::cast_possible_truncation, reason = "node index fits u32")]
            let nbs = graph.undirected_neighbors(NodeId(u_val as u32));
            if *idx < nbs.len() {
                let v = nbs[*idx].0 as usize;
                *idx += 1;
                if masked[v] || v == u_val {
                    continue;
                }
                if disc[v] == 0 {
                    parent[v] = u_val;
                    if u_val == start {
                        root_children[start] += 1;
                    }
                    timer += 1;
                    disc[v] = timer;
                    low[v] = timer;
                    stack.push((v, 0));
                } else if v != parent[u_val] {
                    low[u_val] = low[u_val].min(disc[v]);
                }
            } else {
                let finished = u_val;
                stack.pop();
                let p = parent[finished];
                if p != usize::MAX {
                    low[p] = low[p].min(low[finished]);
                    if p != start && low[finished] >= disc[p] {
                        is_art[p] = true;
                    }
                    if low[finished] > disc[p] {
                        bridges += 1;
                    }
                }
            }
        }
        if root_children[start] > 1 {
            is_art[start] = true;
        }
    }

    let arts = (0..n).filter(|&i| is_art[i]).collect();
    (arts, bridges)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tb_syntax::EdgeKind;

    fn loc(path: &str) -> Locator {
        Locator::new("vault", path).unwrap()
    }

    #[test]
    fn diff_snapshots_detects_change_driven_decay_and_protects_unchanged_durable_notes() {
        let g1 = TypedLinkGraph::build(
            vec![loc("source.md"), loc("derived.md"), loc("principle.md")],
            &[(loc("derived.md"), loc("source.md"), EdgeKind::Navigational)],
        );
        let m1 = vec![
            SnapshotNodeMeta {
                locator: loc("source.md"),
                sha256: "v1".into(),
                kind: Some("note".into()),
                status: None,
            },
            SnapshotNodeMeta {
                locator: loc("derived.md"),
                sha256: "d1".into(),
                kind: Some("note".into()),
                status: None,
            },
            SnapshotNodeMeta {
                locator: loc("principle.md"),
                sha256: "p1".into(),
                kind: Some("principle".into()),
                status: None,
            },
        ];

        // Now source.md changes from v1 -> v2; derived.md and principle.md are unchanged.
        let g2 = TypedLinkGraph::build(
            vec![
                loc("source.md"),
                loc("derived.md"),
                loc("principle.md"),
                loc("new.md"),
            ],
            &[
                (loc("derived.md"), loc("source.md"), EdgeKind::Navigational),
                (loc("new.md"), loc("source.md"), EdgeKind::Navigational),
            ],
        );
        let m2 = vec![
            SnapshotNodeMeta {
                locator: loc("source.md"),
                sha256: "v2".into(),
                kind: Some("note".into()),
                status: None,
            },
            SnapshotNodeMeta {
                locator: loc("derived.md"),
                sha256: "d1".into(),
                kind: Some("note".into()),
                status: None,
            },
            SnapshotNodeMeta {
                locator: loc("principle.md"),
                sha256: "p1".into(),
                kind: Some("principle".into()),
                status: None,
            },
            SnapshotNodeMeta {
                locator: loc("new.md"),
                sha256: "n1".into(),
                kind: Some("note".into()),
                status: None,
            },
        ];

        let diff = diff_snapshots(&g1, &m1, &g2, &m2, 20);
        assert_eq!(diff.added_nodes_count, 1);
        assert_eq!(diff.modified_nodes_count, 1);
        assert_eq!(diff.durable_protected_count, 1);
        assert_eq!(diff.decay_candidates.len(), 1);
        assert_eq!(diff.decay_candidates[0].locator.path, "derived.md");
        assert_eq!(diff.decay_candidates[0].changed_sources.len(), 1);
    }

    #[test]
    fn fragility_flags_overloaded_star_hub_for_map_and_satellite_split() {
        let hub = loc("moc/hub.md");
        let mut nodes = vec![hub.clone()];
        let mut edges = Vec::new();
        // 3 separate triangles joined only at `hub` -> degree 6, 3 fragments, 4 detached nodes!
        for cluster in 0..3 {
            let a = loc(&format!("c{cluster}/a.md"));
            let c = loc(&format!("c{cluster}/b.md"));
            nodes.push(a.clone());
            nodes.push(c.clone());
            edges.push((hub.clone(), a.clone(), EdgeKind::Navigational));
            edges.push((hub.clone(), c.clone(), EdgeKind::Navigational));
            edges.push((a, c, EdgeKind::Navigational));
        }
        let g = TypedLinkGraph::build(nodes, &edges);
        let mut kinds = BTreeMap::new();
        kinds.insert(hub, Some("moc".to_owned()));

        let rep = analyze_fragility(&g, &kinds, 10);
        assert_eq!(rep.overloaded_hub_count, 1);
        assert_eq!(rep.fragile_hubs[0].locator.path, "moc/hub.md");
        assert_eq!(rep.fragile_hubs[0].fragmentation_components, 3);
        assert_eq!(rep.fragile_hubs[0].components_created, 2);
        assert_eq!(rep.fragile_hubs[0].inter_community_bridges_severed, 3);
        assert_eq!(rep.fragile_hubs[0].detached_nodes, 4);
        assert_eq!(
            rep.fragile_hubs[0].recommended_action,
            "split_into_map_and_satellites"
        );
        assert_eq!(rep.fragile_hubs[0].satellite_hints.len(), 2);
    }

    #[test]
    fn w40_t2_f18_counterfactual_hub_impact_backup_bridge_repo_isolation_and_overload_parity() {
        // 1. 3-triangle star + Semantic edge weights (T1 cognition weights).
        assert!((crate::edge_provenance_weight(EdgeKind::Supersedes) - 1.0).abs() < 1e-12);
        assert!((crate::edge_provenance_weight(EdgeKind::ConflictsWith) - 1.0).abs() < 1e-12);

        let hub = loc("moc/hub.md");
        let mut nodes = vec![hub.clone()];
        let mut edges = Vec::new();
        for cluster in 0..3 {
            let a = loc(&format!("c{cluster}/a.md"));
            let b = loc(&format!("c{cluster}/b.md"));
            nodes.push(a.clone());
            nodes.push(b.clone());
            edges.push((hub.clone(), a.clone(), EdgeKind::Supersedes));
            edges.push((hub.clone(), b.clone(), EdgeKind::ConflictsWith));
            edges.push((a, b, EdgeKind::Navigational));
        }
        let g_star = TypedLinkGraph::build(nodes.clone(), &edges);
        let kinds = BTreeMap::new();
        let rep_star = analyze_fragility_scoped(&g_star, &kinds, Some("vault"), 10);
        assert_eq!(rep_star.fragile_hubs.len(), 1);
        assert_eq!(rep_star.fragile_hubs[0].components_created, 2);
        assert_eq!(rep_star.fragile_hubs[0].inter_community_bridges_severed, 3);
        assert_eq!(
            check_hub_overloaded_scoped(&g_star, &hub, Some("vault")),
            Some((6, 4))
        );

        // 2. Rule #18 repo_filter isolation: adding an earlier-alphabetical revoked repo
        //    connected to `hub` must NOT alter `components_created`, `inter_community_bridges_severed`,
        //    or `check_hub_overloaded_scoped` under `repo_filter = Some("vault")`.
        let mut nodes_with_revoked = nodes;
        let mut edges_with_revoked = edges;
        for i in 0..4 {
            let sec = Locator::new("aaa_secret", format!("s{i}.md")).unwrap();
            nodes_with_revoked.push(sec.clone());
            edges_with_revoked.push((hub.clone(), sec, EdgeKind::Navigational));
        }
        let g_rev = TypedLinkGraph::build(nodes_with_revoked, &edges_with_revoked);
        let rep_scoped = analyze_fragility_scoped(&g_rev, &kinds, Some("vault"), 10);
        assert_eq!(rep_scoped.fragile_hubs[0].degree, 6);
        assert_eq!(rep_scoped.fragile_hubs[0].components_created, 2);
        assert_eq!(
            rep_scoped.fragile_hubs[0].inter_community_bridges_severed,
            3
        );
        assert_eq!(
            check_hub_overloaded_scoped(&g_rev, &hub, Some("vault")),
            Some((6, 4))
        );

        // 3. Backup-bridge non-severance: two K4 cliques joined by `hub` AND a backup edge
        //    `(c0/n1, c1/n1)` + one dangling leaf off `hub` (which Leiden folds into one clique's
        //    community or if `hub` connects only to the two cliques via a backup bridge and a
        //    single leaf attached to `hub` only, verify backup-bridged communities are NOT severed).
        let bhub = loc("bridge/hub.md");
        let leaf0 = loc("bridge/leaf0.md");
        let mut bnodes = vec![bhub.clone(), leaf0.clone()];
        let mut clique_nodes: [Vec<Locator>; 2] = [Vec::new(), Vec::new()];
        let mut base_edges = Vec::new();
        for (ci, slot) in clique_nodes.iter_mut().enumerate() {
            for k in 0..5 {
                let n = loc(&format!("k{ci}/n{k}.md"));
                bnodes.push(n.clone());
                slot.push(n);
            }
            for i in 0..5 {
                for j in (i + 1)..5 {
                    base_edges.push((slot[i].clone(), slot[j].clone(), EdgeKind::Navigational));
                }
            }
        }
        for target in clique_nodes[0].iter().take(4) {
            base_edges.push((bhub.clone(), target.clone(), EdgeKind::Navigational));
        }
        base_edges.push((
            bhub.clone(),
            clique_nodes[1][0].clone(),
            EdgeKind::Navigational,
        ));
        base_edges.push((bhub.clone(), leaf0, EdgeKind::Navigational));

        // WITH a backup bridge `(k0/n4, k1/n4)`, both K5 cliques stay in the same post-removal
        // fragment while `leaf0` sits in `bhub`'s own community (`C0`) -> `inter_community_bridges_severed == 0`.
        let mut edges_with_backup = base_edges.clone();
        edges_with_backup.push((
            clique_nodes[0][4].clone(),
            clique_nodes[1][4].clone(),
            EdgeKind::Navigational,
        ));
        let g_with_backup = TypedLinkGraph::build(bnodes.clone(), &edges_with_backup);
        let rep_with_backup = analyze_fragility(&g_with_backup, &kinds, 10);
        let e_backup = rep_with_backup
            .fragile_hubs
            .iter()
            .find(|h| h.locator == bhub)
            .expect("bhub is articulation point");
        assert_eq!(e_backup.components_created, 1);
        assert_eq!(e_backup.inter_community_bridges_severed, 0);

        // WITHOUT the backup bridge, removing `bhub` completely separates `C0` and `C1`.
        let g_no_backup = TypedLinkGraph::build(bnodes, &base_edges);
        let rep_no_backup = analyze_fragility(&g_no_backup, &kinds, 10);
        let e_no_backup = rep_no_backup
            .fragile_hubs
            .iter()
            .find(|h| h.locator == bhub)
            .expect("bhub is articulation point without backup");
        assert_eq!(e_no_backup.components_created, 2);
        assert_eq!(e_no_backup.inter_community_bridges_severed, 1);

        // 4. Non-fragile well-connected MOC (degree = 6, ring of 6 neighbors -> 0 detached):
        //    `check_hub_overloaded_scoped` MUST return `None` (exact parity with `2brain doctor`!).
        let moc = loc("moc/well-connected.md");
        let mut mnodes = vec![moc.clone()];
        let mut medges = Vec::new();
        let ring_n: Vec<Locator> = (0..6).map(|i| loc(&format!("r/n{i}.md"))).collect();
        for i in 0..6 {
            mnodes.push(ring_n[i].clone());
            medges.push((moc.clone(), ring_n[i].clone(), EdgeKind::Navigational));
            medges.push((
                ring_n[i].clone(),
                ring_n[(i + 1) % 6].clone(),
                EdgeKind::Navigational,
            ));
        }
        let g_moc = TypedLinkGraph::build(mnodes, &medges);
        assert_eq!(check_hub_overloaded_scoped(&g_moc, &moc, None), None);
        assert_eq!(
            analyze_fragility(&g_moc, &kinds, 10).overloaded_hub_count,
            0
        );
    }
}
