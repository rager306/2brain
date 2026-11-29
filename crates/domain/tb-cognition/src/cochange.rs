//! Pure-domain offline Git co-change graph extraction (`count / sqrt(freq_a * freq_b)`).
//!
//! Zero I/O, deterministic (`BTreeMap`/`BTreeSet` only), and Miri-clean. Adapters supply
//! bounded commit file lists; this module filters bulk refactor commits, deduplicates
//! within each commit, normalizes pair weights via cosine co-occurrence, and bounds
//! per-node degree deterministically.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use tb_contracts::Locator;

/// Parameters governing offline co-change edge construction.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CochangeConfig {
    /// Skip commits touching more than this many notes (avoids bulk formatting/reorg noise).
    pub max_files_per_commit: usize,
    /// Minimum shared commits required to emit a co-change edge.
    pub min_cochanges: u32,
    /// Maximum top-weighted neighbors retained per note.
    pub max_neighbors_per_node: usize,
    /// Minimum cosine co-change weight `count / sqrt(freq_a * freq_b)` in `(0, 1]`.
    pub min_weight: f64,
    /// Provenance scale factor when injected into PPR (`structural=1.0`, `wikilink=0.7`, `cochange=0.4`).
    pub provenance_scale: f64,
}

impl Default for CochangeConfig {
    fn default() -> Self {
        Self {
            max_files_per_commit: 25,
            min_cochanges: 2,
            max_neighbors_per_node: 16,
            min_weight: 0.05,
            provenance_scale: 0.4,
        }
    }
}

/// Undirected temporal co-change edge between two notes (`a < b`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CochangeEdge {
    pub a: Locator,
    pub b: Locator,
    pub cochange_count: u32,
    pub weight: f64,
}

/// Build deterministic, cosine-normalized co-change edges from bounded commit file lists.
#[must_use]
pub fn compute_cochange_edges(commits: &[Vec<Locator>], cfg: &CochangeConfig) -> Vec<CochangeEdge> {
    if cfg.max_files_per_commit < 2
        || cfg.min_cochanges == 0
        || cfg.max_neighbors_per_node == 0
        || !cfg.min_weight.is_finite()
        || cfg.min_weight < 0.0
    {
        return Vec::new();
    }

    let mut doc_freq: BTreeMap<Locator, u32> = BTreeMap::new();
    let mut pair_counts: BTreeMap<(Locator, Locator), u32> = BTreeMap::new();

    for commit in commits {
        let unique: BTreeSet<&Locator> = commit.iter().collect();
        if unique.len() < 2 || unique.len() > cfg.max_files_per_commit {
            continue;
        }
        let sorted: Vec<&Locator> = unique.into_iter().collect();
        for &loc in &sorted {
            *doc_freq.entry(loc.clone()).or_insert(0) =
                doc_freq.get(loc).copied().unwrap_or(0).saturating_add(1);
        }
        for i in 0..sorted.len() {
            for j in (i + 1)..sorted.len() {
                let key = (sorted[i].clone(), sorted[j].clone());
                let next = pair_counts
                    .get(&key)
                    .copied()
                    .unwrap_or(0)
                    .saturating_add(1);
                pair_counts.insert(key, next);
            }
        }
    }

    // Collect qualifying candidate edges and per-node adjacency for deterministic top-K capping.
    let mut candidates: BTreeMap<(Locator, Locator), (u32, f64)> = BTreeMap::new();
    let mut per_node: BTreeMap<Locator, Vec<(Locator, u32, f64)>> = BTreeMap::new();

    for ((a, b), count) in pair_counts {
        if count < cfg.min_cochanges {
            continue;
        }
        let fa = doc_freq.get(&a).copied().unwrap_or(0) as f64;
        let fb = doc_freq.get(&b).copied().unwrap_or(0) as f64;
        let denom = (fa * fb).sqrt();
        if !denom.is_finite() || denom <= 0.0 {
            continue;
        }
        let weight = ((count as f64) / denom).clamp(0.0, 1.0);
        if !weight.is_finite() || weight < cfg.min_weight {
            continue;
        }
        per_node
            .entry(a.clone())
            .or_default()
            .push((b.clone(), count, weight));
        per_node
            .entry(b.clone())
            .or_default()
            .push((a.clone(), count, weight));
        candidates.insert((a, b), (count, weight));
    }

    let mut retained_pairs: BTreeSet<(Locator, Locator)> = BTreeSet::new();
    for (node, mut neighbors) in per_node {
        neighbors.sort_by(|x, y| {
            y.2.total_cmp(&x.2)
                .then_with(|| y.1.cmp(&x.1))
                .then_with(|| x.0.cmp(&y.0))
        });
        for (other, _, _) in neighbors.into_iter().take(cfg.max_neighbors_per_node) {
            let pair = if node < other {
                (node.clone(), other)
            } else {
                (other, node.clone())
            };
            retained_pairs.insert(pair);
        }
    }

    let mut edges: Vec<CochangeEdge> = retained_pairs
        .into_iter()
        .filter_map(|(a, b)| {
            let &(cochange_count, weight) = candidates.get(&(a.clone(), b.clone()))?;
            Some(CochangeEdge {
                a,
                b,
                cochange_count,
                weight,
            })
        })
        .collect();
    edges.sort_by(|x, y| {
        y.weight
            .total_cmp(&x.weight)
            .then_with(|| y.cochange_count.cmp(&x.cochange_count))
            .then_with(|| x.a.cmp(&y.a))
            .then_with(|| x.b.cmp(&y.b))
    });
    edges
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loc(path: &str) -> Locator {
        Locator::new("vault", path).unwrap()
    }

    #[test]
    fn cochange_skips_bulk_commits_dedups_and_normalizes_cosine_weight() {
        let a = loc("a.md");
        let b = loc("b.md");
        let c = loc("c.md");
        let d = loc("d.md");
        let commits = vec![
            // Duplicate within commit counts once.
            vec![a.clone(), a.clone(), b.clone()],
            vec![a.clone(), b.clone()],
            // Bulk commit (> max_files_per_commit=3) must be skipped entirely.
            vec![a.clone(), b.clone(), c.clone(), d.clone()],
            // Single shared commit below min_cochanges=2 is excluded.
            vec![b.clone(), c.clone()],
        ];
        let cfg = CochangeConfig {
            max_files_per_commit: 3,
            min_cochanges: 2,
            max_neighbors_per_node: 8,
            min_weight: 0.05,
            provenance_scale: 0.4,
        };
        let edges = compute_cochange_edges(&commits, &cfg);
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].a, a);
        assert_eq!(edges[0].b, b);
        assert_eq!(edges[0].cochange_count, 2);
        // freq(a)=2, freq(b)=3 => 2 / sqrt(6) ~= 0.81649658
        let expected = 2.0 / 6.0f64.sqrt();
        assert!((edges[0].weight - expected).abs() < 1e-9);
    }

    #[test]
    fn cochange_caps_per_node_neighbors_deterministically_and_fails_closed_on_bad_cfg() {
        let hub = loc("hub.md");
        let n1 = loc("n1.md");
        let n2 = loc("n2.md");
        let n3 = loc("n3.md");
        let commits = vec![
            vec![hub.clone(), n1.clone()],
            vec![hub.clone(), n1.clone()],
            vec![hub.clone(), n1.clone()],
            vec![hub.clone(), n2.clone()],
            vec![hub.clone(), n2.clone()],
            vec![hub.clone(), n3.clone()],
            vec![hub.clone(), n3.clone()],
        ];
        let mut cfg = CochangeConfig {
            max_neighbors_per_node: 1,
            ..CochangeConfig::default()
        };
        let edges = compute_cochange_edges(&commits, &cfg);
        // Each leaf has hub as its top-1 neighbor, so all 3 survive symmetrically when leaf is kept.
        assert_eq!(edges.len(), 3);
        assert_eq!(edges[0].b, n1);

        cfg.min_weight = f64::NAN;
        assert!(compute_cochange_edges(&commits, &cfg).is_empty());
    }
}
