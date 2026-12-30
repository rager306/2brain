//! Pure-domain Epistemic Blast Radius, Vault Health Grade (A–F with Gini & missing-axis
//! re-normalization), HITS (`authority / (1 + hub)`), and linear-time K-Core decomposition
//! over `TypedLinkGraph` (0 I/O, Miri-clean, repo-isolated).

use std::collections::{BTreeMap, VecDeque};

use serde::{Deserialize, Serialize};
use tb_contracts::{Locator, NodeId};
use tb_graph::TypedLinkGraph;
use tb_syntax::EdgeKind;

/// Default fan-in threshold at or above which a mutation requires explicit risk acknowledgement.
pub const RISK_ACK_FAN_IN_THRESHOLD: usize = 8;

/// Discrete mutation/impact risk level with epistemic lower-bound enforcement.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskLevel {
    Low,
    Medium,
    High,
    Critical,
}

/// One node's HITS authority/hub decomposition separating canonical authorities from MOC hubs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HitsRow {
    pub locator: Locator,
    pub authority: f64,
    pub hub: f64,
    /// `authority / (1.0 + hub)`: elevates canonical targets over pure index/MOC hubs.
    pub authority_ratio: f64,
    pub in_degree: usize,
    pub out_degree: usize,
}

/// One node's K-Core shell assignment.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct KCoreNode {
    pub locator: Locator,
    pub core_number: usize,
    pub degree: usize,
}

/// Summary of undirected K-Core decomposition on the active graph slice.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct KCoreReport {
    pub max_core: usize,
    /// Map of `core_number -> node_count`.
    pub core_counts: BTreeMap<usize, usize>,
    pub core_nodes: Vec<KCoreNode>,
    #[serde(default)]
    pub core_nodes_total: usize,
    #[serde(default)]
    pub core_nodes_truncated: bool,
}

/// One impacted dependent node in a reverse-reachability blast radius.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BlastRadiusEntry {
    pub locator: Locator,
    pub hop: usize,
    pub edge_kind: EdgeKind,
}

/// Epistemic blast-radius report for mutating, renaming, or deleting a target note.
///
/// Invariant: whenever `lower_bound == true` (broken workspace links, ambiguous stems, or
/// depth-truncated traversal), `risk_level` is NEVER `RiskLevel::Low` (clamped to at least
/// `RiskLevel::Medium`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BlastRadiusReport {
    pub target: Locator,
    pub target_present: bool,
    pub max_hops: usize,
    pub fan_in: usize,
    pub transitive_dependents: usize,
    pub total_affected: usize,
    pub max_hop_reached: usize,
    pub truncated_by_depth: bool,
    pub truncated_by_limit: bool,
    /// True when unresolved/ambiguous links or depth truncation mean true blast radius may be larger.
    pub lower_bound: bool,
    pub epistemic_caveats: Vec<String>,
    pub risk_level: RiskLevel,
    pub requires_risk_ack: bool,
    pub dependents: Vec<BlastRadiusEntry>,
}

/// Transparent letter grade for vault structural health.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
pub enum HealthGrade {
    A,
    B,
    C,
    D,
    F,
}

/// One scored axis contributing to [`VaultHealthReport`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HealthAxis {
    pub name: String,
    /// Normalized score in `[0.0, 1.0]`.
    pub score: f64,
    /// Nominal weight prior to missing-axis re-normalization.
    pub weight: f64,
    /// Effective normalized weight after omitting inapplicable axes.
    pub effective_weight: f64,
    pub detail: String,
}

/// Observed workspace counters supplied to [`compute_health_grade`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct VaultHealthInput {
    pub broken_links: usize,
    pub ambiguous_links: usize,
    pub total_resolved_links: usize,
    pub schema_errors: usize,
    pub notes_with_freshness: usize,
    pub stale_or_superseded_notes: usize,
}

/// Multi-axis vault health report with Gini degree inequality, K-Core depth, HITS authorities,
/// and transparent missing-axis re-normalization.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VaultHealthReport {
    pub grade: HealthGrade,
    /// Weighted score in `[0.0, 100.0]`.
    pub score: f64,
    pub node_count: usize,
    pub edge_count: usize,
    pub isolated_count: usize,
    pub broken_links: usize,
    pub ambiguous_links: usize,
    pub schema_errors: usize,
    pub gini_degree: f64,
    pub max_core: usize,
    pub axes: Vec<HealthAxis>,
    pub omitted_axes: Vec<String>,
    pub top_authorities: Vec<HitsRow>,
    #[serde(default)]
    pub top_authorities_total: usize,
    #[serde(default)]
    pub top_authorities_truncated: bool,
}

fn node_allowed(graph: &TypedLinkGraph, id: NodeId, repo_filter: Option<&str>) -> bool {
    match repo_filter {
        None => true,
        Some(allowed) => graph.locator(id).is_some_and(|loc| loc.repo == allowed),
    }
}

/// Compute directed HITS authority/hub scores (`authority / (1 + hub)`) over the repo-scoped graph.
#[must_use]
pub fn compute_hits(
    graph: &TypedLinkGraph,
    repo_filter: Option<&str>,
    iterations: usize,
    limit: usize,
) -> Vec<HitsRow> {
    compute_hits_with_total(graph, repo_filter, iterations, limit).0
}

fn compute_hits_with_total(
    graph: &TypedLinkGraph,
    repo_filter: Option<&str>,
    iterations: usize,
    limit: usize,
) -> (Vec<HitsRow>, usize) {
    let n = graph.node_count();
    if n == 0 {
        return (Vec::new(), 0);
    }
    let allowed: Vec<bool> = (0..n)
        .map(|u| node_allowed(graph, crate::node_id(u), repo_filter))
        .collect();
    let active_count = allowed.iter().filter(|&&ok| ok).count();
    if active_count == 0 {
        return (Vec::new(), 0);
    }

    let init = 1.0 / (active_count as f64).sqrt();
    let mut auth = vec![0.0f64; n];
    let mut hub = vec![0.0f64; n];
    let mut next_auth = vec![0.0f64; n];
    let mut next_hub = vec![0.0f64; n];
    let mut in_deg = vec![0usize; n];
    let mut out_deg = vec![0usize; n];

    for u in 0..n {
        if !allowed[u] {
            continue;
        }
        auth[u] = init;
        hub[u] = init;
        let id = crate::node_id(u);
        in_deg[u] = graph
            .in_neighbors(id)
            .0
            .iter()
            .filter(|&&src| allowed.get(src.0 as usize).copied().unwrap_or(false))
            .count();
        out_deg[u] = graph
            .out_neighbors(id)
            .0
            .iter()
            .filter(|&&dst| allowed.get(dst.0 as usize).copied().unwrap_or(false))
            .count();
    }

    let iters = iterations.clamp(1, 50);
    for _ in 0..iters {
        next_auth.fill(0.0);
        next_hub.fill(0.0);

        for u in 0..n {
            if !allowed[u] {
                continue;
            }
            let h_u = hub[u];
            if h_u == 0.0 {
                continue;
            }
            for &v in graph.out_neighbors(crate::node_id(u)).0 {
                let vi = v.0 as usize;
                if allowed.get(vi).copied().unwrap_or(false) {
                    next_auth[vi] += h_u;
                }
            }
        }
        normalize_l2(&mut next_auth);

        for u in 0..n {
            if !allowed[u] {
                continue;
            }
            let mut sum = 0.0f64;
            for &v in graph.out_neighbors(crate::node_id(u)).0 {
                let vi = v.0 as usize;
                if allowed.get(vi).copied().unwrap_or(false) {
                    sum += next_auth[vi];
                }
            }
            next_hub[u] = sum;
        }
        normalize_l2(&mut next_hub);

        std::mem::swap(&mut auth, &mut next_auth);
        std::mem::swap(&mut hub, &mut next_hub);
    }

    let mut rows: Vec<HitsRow> = (0..n)
        .filter(|&u| allowed[u] && (in_deg[u] > 0 || out_deg[u] > 0))
        .filter_map(|u| {
            let loc = graph.locator(crate::node_id(u))?.clone();
            let a = if auth[u].is_finite() { auth[u] } else { 0.0 };
            let h = if hub[u].is_finite() { hub[u] } else { 0.0 };
            let ratio = a / (1.0 + h);
            Some(HitsRow {
                locator: loc,
                authority: a,
                hub: h,
                authority_ratio: if ratio.is_finite() { ratio } else { 0.0 },
                in_degree: in_deg[u],
                out_degree: out_deg[u],
            })
        })
        .collect();

    rows.sort_by(|a, b| {
        b.authority_ratio
            .total_cmp(&a.authority_ratio)
            .then_with(|| b.authority.total_cmp(&a.authority))
            .then_with(|| b.in_degree.cmp(&a.in_degree))
            .then_with(|| a.locator.cmp(&b.locator))
    });
    let total = rows.len();
    rows.truncate(limit);
    (rows, total)
}

fn normalize_l2(v: &mut [f64]) {
    let norm_sq: f64 = v.iter().map(|&x| x * x).sum();
    if norm_sq <= 1e-18 || !norm_sq.is_finite() {
        return;
    }
    let inv = 1.0 / norm_sq.sqrt();
    for x in v {
        *x *= inv;
    }
}

/// Linear-time $O(V + E)$ undirected K-Core decomposition (Batagelj-Zaveršnik peeling)
/// over the repo-scoped graph.
#[must_use]
pub fn compute_k_core(
    graph: &TypedLinkGraph,
    repo_filter: Option<&str>,
    limit: usize,
) -> KCoreReport {
    let n = graph.node_count();
    if n == 0 {
        return KCoreReport {
            max_core: 0,
            core_counts: BTreeMap::new(),
            core_nodes: Vec::new(),
            core_nodes_total: 0,
            core_nodes_truncated: false,
        };
    }

    let allowed: Vec<bool> = (0..n)
        .map(|u| node_allowed(graph, crate::node_id(u), repo_filter))
        .collect();
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut deg = vec![0usize; n];
    let mut max_deg = 0usize;
    let mut active_nodes = Vec::new();

    for u in 0..n {
        if !allowed[u] {
            continue;
        }
        active_nodes.push(u);
        for &v in graph.undirected_neighbors(crate::node_id(u)) {
            let vi = v.0 as usize;
            if vi != u && allowed.get(vi).copied().unwrap_or(false) {
                adj[u].push(vi);
            }
        }
        deg[u] = adj[u].len();
        max_deg = max_deg.max(deg[u]);
    }

    if active_nodes.is_empty() {
        return KCoreReport {
            max_core: 0,
            core_counts: BTreeMap::new(),
            core_nodes: Vec::new(),
            core_nodes_total: 0,
            core_nodes_truncated: false,
        };
    }

    let mut bins: Vec<Vec<usize>> = vec![Vec::new(); max_deg + 1];
    for &u in &active_nodes {
        bins[deg[u]].push(u);
    }

    let mut core = vec![0usize; n];
    let mut removed = vec![false; n];
    let mut cur_deg = deg.clone();
    let mut max_core = 0usize;

    let mut d = 0usize;
    while d <= max_deg {
        while let Some(u) = bins[d].pop() {
            if removed[u] || cur_deg[u] != d {
                continue;
            }
            removed[u] = true;
            core[u] = d;
            max_core = max_core.max(d);
            for &v in &adj[u] {
                if !removed[v] && cur_deg[v] > d {
                    cur_deg[v] -= 1;
                    bins[cur_deg[v]].push(v);
                }
            }
        }
        d += 1;
    }

    finish_k_core_report(graph, &active_nodes, &core, &deg, max_core, limit)
}

fn finish_k_core_report(
    graph: &TypedLinkGraph,
    active_nodes: &[usize],
    core: &[usize],
    deg: &[usize],
    max_core: usize,
    limit: usize,
) -> KCoreReport {
    let mut core_counts: BTreeMap<usize, usize> = BTreeMap::new();
    let mut nodes: Vec<KCoreNode> = Vec::with_capacity(active_nodes.len());
    for &u in active_nodes {
        *core_counts.entry(core[u]).or_insert(0) += 1;
        if let Some(loc) = graph.locator(crate::node_id(u)) {
            nodes.push(KCoreNode {
                locator: loc.clone(),
                core_number: core[u],
                degree: deg[u],
            });
        }
    }
    nodes.sort_by(|a, b| {
        b.core_number
            .cmp(&a.core_number)
            .then_with(|| b.degree.cmp(&a.degree))
            .then_with(|| a.locator.cmp(&b.locator))
    });
    let core_nodes_total = nodes.len();
    nodes.truncate(limit);
    let core_nodes_truncated = core_nodes_total > nodes.len();
    KCoreReport {
        max_core,
        core_counts,
        core_nodes: nodes,
        core_nodes_total,
        core_nodes_truncated,
    }
}

/// Compute reverse-reachability Epistemic Blast Radius for `target`.
///
/// Enforces the epistemic lower-bound invariant: if `broken_refs > 0`, `ambiguous_stems > 0`,
/// or the reverse BFS hits `max_hops` with an unexpanded frontier, `lower_bound` is `true`
/// and `risk_level` is clamped to at least `RiskLevel::Medium`.
#[must_use]
pub fn compute_blast_radius(
    graph: &TypedLinkGraph,
    target: &Locator,
    max_hops: usize,
    broken_refs: usize,
    ambiguous_stems: usize,
    repo_filter: Option<&str>,
    limit: usize,
) -> BlastRadiusReport {
    let hops = max_hops.clamp(1, 6);
    let mut caveats = Vec::new();
    if broken_refs > 0 {
        caveats.push(format!("broken_workspace_links({broken_refs})"));
    }
    if ambiguous_stems > 0 {
        caveats.push(format!("ambiguous_workspace_stems({ambiguous_stems})"));
    }

    let Some(target_id) = graph.node_id(target) else {
        let lower_bound = !caveats.is_empty();
        let risk_level = if lower_bound {
            RiskLevel::Medium
        } else {
            RiskLevel::Low
        };
        return BlastRadiusReport {
            target: target.clone(),
            target_present: false,
            max_hops: hops,
            fan_in: 0,
            transitive_dependents: 0,
            total_affected: 0,
            max_hop_reached: 0,
            truncated_by_depth: false,
            truncated_by_limit: false,
            lower_bound,
            epistemic_caveats: caveats,
            risk_level,
            requires_risk_ack: false,
            dependents: Vec::new(),
        };
    };

    if !node_allowed(graph, target_id, repo_filter) {
        let lower_bound = !caveats.is_empty();
        return BlastRadiusReport {
            target: target.clone(),
            target_present: false,
            max_hops: hops,
            fan_in: 0,
            transitive_dependents: 0,
            total_affected: 0,
            max_hop_reached: 0,
            truncated_by_depth: false,
            truncated_by_limit: false,
            lower_bound,
            epistemic_caveats: caveats,
            risk_level: if lower_bound {
                RiskLevel::Medium
            } else {
                RiskLevel::Low
            },
            requires_risk_ack: false,
            dependents: Vec::new(),
        };
    }

    let n = graph.node_count();
    let mut visited = vec![false; n];
    visited[target_id.0 as usize] = true;

    let mut queue: VecDeque<(NodeId, usize)> = VecDeque::new();
    queue.push_back((target_id, 0));

    let mut entries: Vec<BlastRadiusEntry> = Vec::new();
    let mut fan_in = 0usize;
    let mut max_hop_reached = 0usize;
    let mut truncated_by_depth = false;

    while let Some((curr, dist)) = queue.pop_front() {
        let (in_nodes, in_kinds) = graph.in_neighbors(curr);
        for (&src, &kind) in in_nodes.iter().zip(in_kinds.iter()) {
            let si = src.0 as usize;
            if visited[si] || !node_allowed(graph, src, repo_filter) {
                continue;
            }
            let next_hop = dist + 1;
            if next_hop > hops {
                truncated_by_depth = true;
                continue;
            }
            visited[si] = true;
            if next_hop == 1 {
                fan_in += 1;
            }
            max_hop_reached = max_hop_reached.max(next_hop);
            if let Some(loc) = graph.locator(src) {
                entries.push(BlastRadiusEntry {
                    locator: loc.clone(),
                    hop: next_hop,
                    edge_kind: kind,
                });
            }
            queue.push_back((src, next_hop));
        }
    }

    if truncated_by_depth {
        caveats.push(format!("truncated_by_depth(max_hops={hops})"));
    }

    entries.sort_by(|a, b| {
        a.hop
            .cmp(&b.hop)
            .then_with(|| {
                b.edge_kind
                    .is_structural()
                    .cmp(&a.edge_kind.is_structural())
            })
            .then_with(|| a.locator.cmp(&b.locator))
    });

    let total_affected = entries.len();
    let transitive_dependents = total_affected.saturating_sub(fan_in);
    let truncated_by_limit = total_affected > limit;
    entries.truncate(limit);

    let lower_bound = !caveats.is_empty();
    let mut risk_level = if fan_in >= 20 || total_affected >= 50 {
        RiskLevel::Critical
    } else if fan_in >= RISK_ACK_FAN_IN_THRESHOLD || total_affected >= 20 {
        RiskLevel::High
    } else if fan_in >= 3 || total_affected >= 6 {
        RiskLevel::Medium
    } else {
        RiskLevel::Low
    };
    if lower_bound && risk_level == RiskLevel::Low {
        risk_level = RiskLevel::Medium;
    }
    let requires_risk_ack = fan_in >= RISK_ACK_FAN_IN_THRESHOLD
        || matches!(risk_level, RiskLevel::High | RiskLevel::Critical);

    BlastRadiusReport {
        target: target.clone(),
        target_present: true,
        max_hops: hops,
        fan_in,
        transitive_dependents,
        total_affected,
        max_hop_reached,
        truncated_by_depth,
        truncated_by_limit,
        lower_bound,
        epistemic_caveats: caveats,
        risk_level,
        requires_risk_ack,
        dependents: entries,
    }
}

/// Compute Gini inequality coefficient in `[0.0, 1.0]` over non-negative integer degrees.
#[must_use]
pub fn gini_coefficient(values: &[usize]) -> f64 {
    let n = values.len();
    if n == 0 {
        return 0.0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let total: u128 = sorted.iter().map(|&v| u128::from(v as u64)).sum();
    if total == 0 {
        return 0.0;
    }
    let mut weighted_sum: f64 = 0.0;
    for (idx, &v) in sorted.iter().enumerate() {
        // 1-indexed rank: (2*i - n - 1) * x_i
        let rank_factor = (2.0 * ((idx + 1) as f64)) - (n as f64) - 1.0;
        weighted_sum += rank_factor * (v as f64);
    }
    let denom = (n as f64) * (total as f64);
    if denom <= 0.0 || !denom.is_finite() {
        return 0.0;
    }
    (weighted_sum / denom).clamp(0.0, 1.0)
}

/// Compute multi-axis Vault Health Grade (`A`–`F`) with Gini degree balance, K-Core depth,
/// HITS canonical authorities, and missing-axis re-normalization.
#[must_use]
pub fn compute_health_grade(
    graph: &TypedLinkGraph,
    input: &VaultHealthInput,
    repo_filter: Option<&str>,
) -> VaultHealthReport {
    let n = graph.node_count();
    let allowed: Vec<bool> = (0..n)
        .map(|u| node_allowed(graph, crate::node_id(u), repo_filter))
        .collect();

    let mut degrees: Vec<usize> = Vec::new();
    let mut isolated_count = 0usize;
    let mut directed_edges = 0usize;

    for u in 0..n {
        if !allowed[u] {
            continue;
        }
        let id = crate::node_id(u);
        let deg = graph
            .undirected_neighbors(id)
            .iter()
            .filter(|&&v| v.0 as usize != u && allowed.get(v.0 as usize).copied().unwrap_or(false))
            .count();
        if deg == 0 {
            isolated_count += 1;
        }
        degrees.push(deg);
        directed_edges += graph
            .out_neighbors(id)
            .0
            .iter()
            .filter(|&&v| allowed.get(v.0 as usize).copied().unwrap_or(false))
            .count();
    }

    let node_count = degrees.len();
    let gini_degree = gini_coefficient(&degrees);
    let k_core = compute_k_core(graph, repo_filter, 0);
    let (top_authorities, top_authorities_total) =
        compute_hits_with_total(graph, repo_filter, 20, 5);
    let top_authorities_truncated = top_authorities_total > top_authorities.len();

    let mut raw_axes: Vec<(String, f64, f64, String)> = Vec::new();
    let mut omitted_axes: Vec<String> = Vec::new();

    // Axis 1: Link integrity (weight 0.30) — both broken and ambiguous links degrade link integrity.
    let defective_links = input.broken_links.saturating_add(input.ambiguous_links);
    let total_links = input.total_resolved_links.saturating_add(defective_links);
    if total_links > 0 {
        let score = (1.0 - (defective_links as f64 / total_links as f64)).clamp(0.0, 1.0);
        raw_axes.push((
            "link_integrity".to_owned(),
            score,
            0.30,
            format!(
                "{} resolved / {} broken / {} ambiguous links",
                input.total_resolved_links, input.broken_links, input.ambiguous_links
            ),
        ));
    } else {
        omitted_axes.push("link_integrity (no links in scope)".to_owned());
    }

    // Axis 2: Schema compliance (weight 0.25) — also fails closed when node_count == 0 but schema_errors > 0.
    if node_count > 0 || input.schema_errors > 0 {
        let score = if node_count == 0 {
            0.0
        } else {
            let err_rate = (input.schema_errors as f64 / node_count as f64).min(1.0);
            (1.0 - err_rate).clamp(0.0, 1.0)
        };
        raw_axes.push((
            "schema_compliance".to_owned(),
            score,
            0.25,
            format!(
                "{} schema errors across {} notes",
                input.schema_errors, node_count
            ),
        ));
    } else {
        omitted_axes.push("schema_compliance (0 notes)".to_owned());
    }

    // Axis 3: Connectivity (weight 0.20)
    if node_count > 1 {
        let score = (1.0 - (isolated_count as f64 / node_count as f64)).clamp(0.0, 1.0);
        raw_axes.push((
            "connectivity".to_owned(),
            score,
            0.20,
            format!("{isolated_count}/{node_count} isolated notes"),
        ));
    } else {
        omitted_axes.push("connectivity (<=1 note)".to_owned());
    }

    // Axis 4: Hub balance via degree Gini (weight 0.15)
    if directed_edges > 0 {
        let score = (1.0 - gini_degree).clamp(0.0, 1.0);
        raw_axes.push((
            "hub_balance".to_owned(),
            score,
            0.15,
            format!("degree Gini={gini_degree:.3}, max_core={}", k_core.max_core),
        ));
    } else {
        omitted_axes.push("hub_balance (0 edges)".to_owned());
    }

    // Axis 5: Freshness hygiene (weight 0.10) — omitted cleanly when no notes carry freshness metadata
    if input.notes_with_freshness > 0 {
        let stale = input
            .stale_or_superseded_notes
            .min(input.notes_with_freshness);
        let score = (1.0 - (stale as f64 / input.notes_with_freshness as f64)).clamp(0.0, 1.0);
        raw_axes.push((
            "freshness_hygiene".to_owned(),
            score,
            0.10,
            format!("{stale}/{} stale or superseded", input.notes_with_freshness),
        ));
    } else {
        omitted_axes.push("freshness_hygiene (no freshness metadata)".to_owned());
    }

    let present_weight: f64 = raw_axes.iter().map(|(_, _, w, _)| *w).sum();
    let (score, axes) = if present_weight <= 0.0 {
        (100.0, Vec::new())
    } else {
        let mut weighted_total = 0.0f64;
        let mut out_axes = Vec::with_capacity(raw_axes.len());
        for (name, ax_score, w, detail) in raw_axes {
            let eff_w = w / present_weight;
            weighted_total += ax_score * eff_w;
            out_axes.push(HealthAxis {
                name,
                score: ax_score,
                weight: w,
                effective_weight: eff_w,
                detail,
            });
        }
        ((weighted_total * 100.0).clamp(0.0, 100.0), out_axes)
    };

    let grade = grade_from_score(score);

    VaultHealthReport {
        grade,
        score,
        node_count,
        edge_count: directed_edges,
        isolated_count,
        broken_links: input.broken_links,
        ambiguous_links: input.ambiguous_links,
        schema_errors: input.schema_errors,
        gini_degree,
        max_core: k_core.max_core,
        axes,
        omitted_axes,
        top_authorities,
        top_authorities_total,
        top_authorities_truncated,
    }
}

fn grade_from_score(score: f64) -> HealthGrade {
    if score >= 90.0 {
        HealthGrade::A
    } else if score >= 80.0 {
        HealthGrade::B
    } else if score >= 70.0 {
        HealthGrade::C
    } else if score >= 55.0 {
        HealthGrade::D
    } else {
        HealthGrade::F
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loc(repo: &str, path: &str) -> Locator {
        Locator::new(repo, path).unwrap()
    }

    #[test]
    fn hits_separates_canonical_authority_from_moc_hub() {
        let moc = loc("v", "moc.md");
        let auth = loc("v", "canonical-spec.md");
        let a = loc("v", "a.md");
        let b = loc("v", "b.md");
        let c = loc("v", "c.md");
        let graph = TypedLinkGraph::build(
            vec![moc.clone(), auth.clone(), a.clone(), b.clone(), c.clone()],
            &[
                (moc.clone(), auth.clone(), EdgeKind::Navigational),
                (moc.clone(), a.clone(), EdgeKind::Navigational),
                (moc.clone(), b.clone(), EdgeKind::Navigational),
                (moc.clone(), c.clone(), EdgeKind::Navigational),
                (a, auth.clone(), EdgeKind::Navigational),
                (b, auth.clone(), EdgeKind::Navigational),
                (c, auth.clone(), EdgeKind::Navigational),
            ],
        );

        let rows = compute_hits(&graph, None, 20, 5);
        assert_eq!(rows[0].locator, auth);
        assert!(
            rows[0].authority_ratio
                > rows
                    .iter()
                    .find(|r| r.locator == moc)
                    .unwrap()
                    .authority_ratio
        );
    }

    #[test]
    fn k_core_identifies_dense_clique_above_leaf_tail() {
        let k0 = loc("v", "k0.md");
        let k1 = loc("v", "k1.md");
        let k2 = loc("v", "k2.md");
        let k3 = loc("v", "k3.md");
        let leaf = loc("v", "leaf.md");
        // K4 clique + 1 leaf attached to k0
        let graph = TypedLinkGraph::build(
            vec![k0.clone(), k1.clone(), k2.clone(), k3.clone(), leaf.clone()],
            &[
                (k0.clone(), k1.clone(), EdgeKind::Navigational),
                (k0.clone(), k2.clone(), EdgeKind::Navigational),
                (k0.clone(), k3.clone(), EdgeKind::Navigational),
                (k1.clone(), k2.clone(), EdgeKind::Navigational),
                (k1, k3.clone(), EdgeKind::Navigational),
                (k2, k3, EdgeKind::Navigational),
                (leaf.clone(), k0, EdgeKind::Navigational),
            ],
        );
        let rep = compute_k_core(&graph, None, 10);
        assert_eq!(rep.max_core, 3);
        assert_eq!(rep.core_counts.get(&3), Some(&4));
        assert_eq!(rep.core_counts.get(&1), Some(&1));
        assert_eq!(
            rep.core_nodes
                .iter()
                .find(|n| n.locator == leaf)
                .unwrap()
                .core_number,
            1
        );
    }

    #[test]
    fn blast_radius_enforces_epistemic_lower_bound_and_repo_isolation() {
        let target = loc("own", "core.md");
        let d1 = loc("own", "hop1.md");
        let d2 = loc("own", "hop2.md");
        let d3 = loc("own", "hop3.md");
        let other = loc("secret", "ext.md");
        let graph = TypedLinkGraph::build(
            vec![
                target.clone(),
                d1.clone(),
                d2.clone(),
                d3.clone(),
                other.clone(),
            ],
            &[
                (d1.clone(), target.clone(), EdgeKind::Navigational),
                (d2.clone(), d1, EdgeKind::Navigational),
                (d3, d2, EdgeKind::Navigational),
                (other, target.clone(), EdgeKind::Navigational),
            ],
        );

        // With max_hops=1 and repo_filter=Some("own"): secret repo excluded, depth truncated -> lower_bound=true!
        let br = compute_blast_radius(&graph, &target, 1, 0, 0, Some("own"), 20);
        assert!(br.target_present);
        assert_eq!(br.fan_in, 1);
        assert!(br.truncated_by_depth);
        assert!(br.lower_bound);
        // Epistemic invariant: lower_bound=true forbids RiskLevel::Low!
        assert_eq!(br.risk_level, RiskLevel::Medium);
        assert!(br.dependents.iter().all(|e| e.locator.repo == "own"));

        // With broken_refs=0, ambiguous=0, full depth (max_hops=4): exact Low risk.
        let exact = compute_blast_radius(&graph, &target, 4, 0, 0, Some("own"), 20);
        assert!(!exact.lower_bound);
        assert_eq!(exact.fan_in, 1);
        assert_eq!(exact.transitive_dependents, 2);
        assert_eq!(exact.total_affected, 3);
        assert_eq!(exact.risk_level, RiskLevel::Low);

        // Broken workspace links alone also enforce lower_bound -> Medium minimum.
        let with_broken = compute_blast_radius(&graph, &target, 4, 2, 0, Some("own"), 20);
        assert!(with_broken.lower_bound);
        assert_eq!(with_broken.risk_level, RiskLevel::Medium);
    }

    #[test]
    fn health_grade_renormalizes_missing_axes_and_computes_gini() {
        let a = loc("v", "a.md");
        let b = loc("v", "b.md");
        let c = loc("v", "c.md");
        let graph = TypedLinkGraph::build(
            vec![a.clone(), b.clone(), c.clone()],
            &[
                (a.clone(), b.clone(), EdgeKind::Navigational),
                (b, c.clone(), EdgeKind::Navigational),
                (c, a, EdgeKind::Navigational),
            ],
        );
        // Regular cycle: every node has degree 2 -> Gini == 0.0; no freshness metadata -> omitted cleanly.
        let report = compute_health_grade(
            &graph,
            &VaultHealthInput {
                broken_links: 0,
                ambiguous_links: 0,
                total_resolved_links: 3,
                schema_errors: 0,
                notes_with_freshness: 0,
                stale_or_superseded_notes: 0,
            },
            None,
        );
        assert_eq!(report.grade, HealthGrade::A);
        assert!((report.score - 100.0).abs() < 1e-6);
        assert!((report.gini_degree - 0.0).abs() < 1e-9);
        assert_eq!(report.max_core, 2);
        assert!(
            report
                .omitted_axes
                .iter()
                .any(|s| s.starts_with("freshness_hygiene"))
        );
        let eff_sum: f64 = report.axes.iter().map(|ax| ax.effective_weight).sum();
        assert!((eff_sum - 1.0).abs() < 1e-9);

        // Regression (Blocking #4): 0 indexed notes with schema_errors > 0 must grade F (0.0), never A (100.0).
        let empty = TypedLinkGraph::build(Vec::new(), &[]);
        let broken_empty = compute_health_grade(
            &empty,
            &VaultHealthInput {
                schema_errors: 3,
                ..VaultHealthInput::default()
            },
            None,
        );
        assert_eq!(broken_empty.grade, HealthGrade::F);
        assert!((broken_empty.score - 0.0).abs() < 1e-9);

        // Regression (Blocking #2): ambiguous links penalize link_integrity instead of being ignored.
        let amb = compute_health_grade(
            &graph,
            &VaultHealthInput {
                broken_links: 0,
                ambiguous_links: 3,
                total_resolved_links: 3,
                schema_errors: 0,
                notes_with_freshness: 0,
                stale_or_superseded_notes: 0,
            },
            None,
        );
        assert_eq!(amb.ambiguous_links, 3);
        assert!(
            amb.score < 90.0,
            "ambiguous links must degrade health score"
        );
    }

    #[test]
    fn wave53_residual_report_truncation_totals_across_cognition_reports() {
        let nodes: Vec<Locator> = (0..8).map(|i| loc("v", &format!("n{i}.md"))).collect();
        let edges = vec![
            (nodes[0].clone(), nodes[1].clone(), EdgeKind::Navigational),
            (nodes[1].clone(), nodes[2].clone(), EdgeKind::Navigational),
            (nodes[2].clone(), nodes[3].clone(), EdgeKind::Navigational),
            (nodes[3].clone(), nodes[4].clone(), EdgeKind::Navigational),
            (nodes[4].clone(), nodes[5].clone(), EdgeKind::Navigational),
            (nodes[5].clone(), nodes[6].clone(), EdgeKind::Navigational),
            (nodes[6].clone(), nodes[7].clone(), EdgeKind::Navigational),
            (nodes[0].clone(), nodes[2].clone(), EdgeKind::Navigational),
            (nodes[5].clone(), nodes[7].clone(), EdgeKind::Navigational),
        ];
        let g = TypedLinkGraph::build(nodes.clone(), &edges);

        let topo = crate::analyze_topology(&g, 1, 2);
        assert_eq!(topo.top_betweenness.len(), 2);
        assert_eq!(topo.top_betweenness_total, 8);
        assert!(topo.top_betweenness_truncated);

        let kcore = compute_k_core(&g, None, 2);
        assert_eq!(kcore.core_nodes.len(), 2);
        assert_eq!(kcore.core_nodes_total, 8);
        assert!(kcore.core_nodes_truncated);

        let health = compute_health_grade(&g, &VaultHealthInput::default(), None);
        assert_eq!(health.top_authorities.len(), 5);
        assert_eq!(health.top_authorities_total, 8);
        assert!(health.top_authorities_truncated);

        let mut comms = BTreeMap::new();
        for (i, n) in nodes.iter().enumerate() {
            comms.insert(n.clone(), i / 2);
        }
        let surp = crate::find_surprising_connections_scoped(&g, &comms, None, 1);
        assert_eq!(surp.connections.len(), 1);
        assert!(surp.connections_total >= 2);
        assert!(surp.connections_truncated);

        let cgap = crate::detect_cluster_gaps(&g, None, 1);
        assert!(cgap.gaps_total >= cgap.gaps.len());
        assert_eq!(cgap.gaps_truncated, cgap.gaps_total > cgap.gaps.len());

        let before_meta: Vec<crate::SnapshotNodeMeta> = nodes
            .iter()
            .map(|l| crate::SnapshotNodeMeta {
                locator: l.clone(),
                sha256: "aaa".to_owned(),
                kind: None,
                status: None,
            })
            .collect();
        let after_meta: Vec<crate::SnapshotNodeMeta> = nodes
            .iter()
            .enumerate()
            .map(|(i, l)| crate::SnapshotNodeMeta {
                locator: l.clone(),
                sha256: if i == 1 || i == 5 { "bbb" } else { "aaa" }.to_owned(),
                kind: None,
                status: None,
            })
            .collect();
        let empty_g = TypedLinkGraph::build(nodes, &[]);
        let diff = crate::diff_snapshots(&empty_g, &before_meta, &g, &after_meta, 1);
        assert_eq!(diff.top_movers.len(), 1);
        assert!(diff.top_movers_total >= 2);
        assert!(diff.top_movers_truncated);
        assert!(diff.decay_candidates_total >= diff.decay_candidates.len());
        assert_eq!(
            diff.decay_candidates_truncated,
            diff.decay_candidates_total > diff.decay_candidates.len()
        );
    }
}
