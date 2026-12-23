//! Ephemeral InfraNodus 4-token sliding-window reasoning & cross-layer diff
//! (`optimize_reasoning`, `compare_with` parity without polluting `TypedLinkGraph` CSR).
//!
//! `0` I/O, Miri-clean, deterministic.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde::{Deserialize, Serialize};
use tb_contracts::Locator;
use tb_syntax::tokenize;

use crate::discourse::DiscourseState;
use crate::{SimpleAdj, detect_connected_communities, is_template_token};

pub const REASONING_SCHEMA_VERSION: &str = "2brain.reasoning-steering/v1";
const MAX_EPHEMERAL_TERMS: usize = 96;
const WINDOW_SIZE: usize = 4;

/// Recommended cognitive steering action for an agent reasoning trace or draft.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningSteeringMode {
    Diversify,
    Consolidate,
    BridgeBlindSpots,
    Balanced,
}

/// Cross-layer comparison between source vault signatures and the ephemeral draft trace graph.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct CrossLayerDiff {
    pub shared_concepts: Vec<String>,
    #[serde(default)]
    pub shared_concepts_total: usize,
    pub vault_only_blind_spots: Vec<String>,
    #[serde(default)]
    pub vault_only_blind_spots_total: usize,
    pub trace_only_novel_concepts: Vec<String>,
    #[serde(default)]
    pub trace_only_novel_concepts_total: usize,
    #[serde(default)]
    pub truncated: bool,
}

/// Diagnostic report returned by [`optimize_reasoning`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReasoningSteeringReport {
    pub schema_version: String,
    pub state: DiscourseState,
    pub steering_mode: ReasoningSteeringMode,
    pub modularity: f64,
    pub dominant_share: f64,
    pub top4_bc_entropy: f64,
    pub term_count: usize,
    pub cross_layer: CrossLayerDiff,
    pub steering_prompts: Vec<String>,
}

/// Analyze an agent reasoning trace / draft via an ephemeral 4-token sliding-window term graph
/// and diff it against provided source note signatures (`compare_with` + `optimize_reasoning`).
///
/// Never mutates or adds edges to `TypedLinkGraph`.
fn is_significant_term(term: &str) -> bool {
    term.chars().count() >= 4 && !is_template_token(term)
}

#[must_use]
pub fn optimize_reasoning<'a>(
    sources: impl IntoIterator<Item = (&'a Locator, &'a str)>,
    draft_text: &str,
) -> ReasoningSteeringReport {
    let draft_tokens: Vec<String> = tokenize(draft_text)
        .into_iter()
        .map(|t| t.term)
        .filter(|t| is_significant_term(t))
        .collect();

    let (vocab, adj) = build_ephemeral_cooccurrence_graph(&draft_tokens);
    let term_count = vocab.len();
    let (labels, modularity) = if term_count >= 2 && adj.total_edges > 0 {
        detect_connected_communities(&adj, 0x51a7_4242)
    } else {
        ((0..term_count).collect(), 0.0)
    };
    let (dominant_share, top4_bc_entropy, state) =
        classify_ephemeral_graph(&adj, &labels, modularity);

    let cross_layer = compute_cross_layer_diff(sources, &draft_tokens);
    let steering_mode = pick_steering_mode(state, modularity, &cross_layer);
    let steering_prompts = build_steering_prompts(steering_mode, &vocab, &cross_layer);

    ReasoningSteeringReport {
        schema_version: REASONING_SCHEMA_VERSION.to_owned(),
        state,
        steering_mode,
        modularity,
        dominant_share,
        top4_bc_entropy,
        term_count,
        cross_layer,
        steering_prompts,
    }
}

fn index_ranked_vocab(tokens: &[String]) -> (Vec<String>, HashMap<&str, usize>) {
    let mut freq: BTreeMap<&str, usize> = BTreeMap::new();
    for t in tokens {
        *freq.entry(t.as_str()).or_insert(0) += 1;
    }
    let mut ranked: Vec<(&str, usize)> = freq.into_iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    ranked.truncate(MAX_EPHEMERAL_TERMS);
    ranked.sort_by(|a, b| a.0.cmp(b.0));

    let vocab: Vec<String> = ranked.iter().map(|(t, _)| (*t).to_owned()).collect();
    let index: HashMap<&str, usize> = ranked
        .iter()
        .enumerate()
        .map(|(i, (t, _))| (*t, i))
        .collect();
    (vocab, index)
}

fn add_window_edges(
    tokens: &[String],
    index: &HashMap<&str, usize>,
    adj_sets: &mut [BTreeSet<usize>],
) {
    for (start, head) in tokens.iter().enumerate() {
        let Some(&u) = index.get(head.as_str()) else {
            continue;
        };
        let end = (start + WINDOW_SIZE).min(tokens.len());
        for other in &tokens[start + 1..end] {
            if let Some(&v) = index.get(other.as_str())
                && u != v
            {
                adj_sets[u].insert(v);
                adj_sets[v].insert(u);
            }
        }
    }
}

fn sets_to_simple_adj(adj_sets: Vec<BTreeSet<usize>>) -> SimpleAdj {
    let mut total_edges = 0usize;
    let neighbors: Vec<Vec<usize>> = adj_sets
        .into_iter()
        .map(|s| {
            total_edges += s.len();
            s.into_iter().collect()
        })
        .collect();
    SimpleAdj {
        neighbors,
        total_edges: total_edges / 2,
    }
}

fn build_ephemeral_cooccurrence_graph(tokens: &[String]) -> (Vec<String>, SimpleAdj) {
    let (vocab, index) = index_ranked_vocab(tokens);
    let mut adj_sets: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); vocab.len()];
    add_window_edges(tokens, &index, &mut adj_sets);
    (vocab, sets_to_simple_adj(adj_sets))
}

#[expect(
    clippy::cast_precision_loss,
    reason = "ephemeral vocab is capped at 96 terms"
)]
fn classify_ephemeral_graph(
    adj: &SimpleAdj,
    labels: &[usize],
    modularity: f64,
) -> (f64, f64, DiscourseState) {
    let n = adj.neighbors.len();
    if n < 6 || adj.total_edges == 0 {
        return (0.0, 0.0, DiscourseState::Focused);
    }
    let mut sizes: BTreeMap<usize, usize> = BTreeMap::new();
    for &lbl in labels {
        *sizes.entry(lbl).or_insert(0) += 1;
    }
    let largest = sizes.values().copied().max().unwrap_or(0);
    let dominant_share = (largest as f64 / n as f64).clamp(0.0, 1.0);
    let entropy = ephemeral_top4_degree_entropy(adj, labels);
    let low_entropy_hubs = sizes.len() >= 2 && entropy <= 0.85 && modularity < 0.65;
    let biased = dominant_share >= 0.6 || low_entropy_hubs;
    let state = classify_modularity_state(biased, modularity);
    (dominant_share, entropy, state)
}

fn classify_modularity_state(biased: bool, modularity: f64) -> DiscourseState {
    if biased {
        DiscourseState::Biased
    } else if modularity >= 0.65 {
        DiscourseState::Dispersed
    } else if modularity >= 0.4 {
        DiscourseState::Diversified
    } else {
        DiscourseState::Focused
    }
}

#[expect(clippy::cast_precision_loss, reason = "count is <= 4")]
fn ephemeral_top4_degree_entropy(adj: &SimpleAdj, labels: &[usize]) -> f64 {
    let mut ranked: Vec<(usize, usize)> = adj
        .neighbors
        .iter()
        .enumerate()
        .filter(|(_, nbs)| !nbs.is_empty())
        .map(|(u, nbs)| (nbs.len(), u))
        .collect();
    ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    ranked.truncate(4);
    if ranked.is_empty() {
        return 0.0;
    }
    let mut counts: BTreeMap<usize, usize> = BTreeMap::new();
    for &(_, u) in &ranked {
        *counts.entry(labels[u]).or_insert(0) += 1;
    }
    let total = ranked.len() as f64;
    let mut e = 0.0f64;
    for cnt in counts.into_values() {
        let p = cnt as f64 / total;
        if p > 0.0 {
            e -= p * p.log2();
        }
    }
    e.clamp(0.0, 2.0)
}

fn collect_significant_source_terms<'a>(
    sources: impl IntoIterator<Item = (&'a Locator, &'a str)>,
) -> BTreeSet<String> {
    let mut source_terms: BTreeSet<String> = BTreeSet::new();
    for (_, body) in sources {
        for tok in tokenize(body) {
            if is_significant_term(&tok.term) {
                source_terms.insert(tok.term);
            }
        }
    }
    source_terms
}

fn compute_cross_layer_diff<'a>(
    sources: impl IntoIterator<Item = (&'a Locator, &'a str)>,
    draft_tokens: &[String],
) -> CrossLayerDiff {
    let source_terms = collect_significant_source_terms(sources);
    let draft_set: HashSet<&str> = draft_tokens.iter().map(String::as_str).collect();
    let shared_all: Vec<&String> = source_terms
        .iter()
        .filter(|t| draft_set.contains(t.as_str()))
        .collect();
    let shared_concepts_total = shared_all.len();
    let shared_concepts: Vec<String> = shared_all.into_iter().take(12).cloned().collect();

    let blind_all: Vec<&String> = source_terms
        .iter()
        .filter(|t| !draft_set.contains(t.as_str()))
        .collect();
    let vault_only_blind_spots_total = blind_all.len();
    let vault_only_blind_spots: Vec<String> = blind_all.into_iter().take(12).cloned().collect();

    let novel_set: BTreeSet<String> = draft_tokens
        .iter()
        .filter(|tok| !source_terms.contains(tok.as_str()))
        .cloned()
        .collect();
    let trace_only_novel_concepts_total = novel_set.len();
    let trace_only_novel_concepts: Vec<String> = novel_set.into_iter().take(12).collect();

    let truncated = shared_concepts_total > shared_concepts.len()
        || vault_only_blind_spots_total > vault_only_blind_spots.len()
        || trace_only_novel_concepts_total > trace_only_novel_concepts.len();

    CrossLayerDiff {
        shared_concepts,
        shared_concepts_total,
        vault_only_blind_spots,
        vault_only_blind_spots_total,
        trace_only_novel_concepts,
        trace_only_novel_concepts_total,
        truncated,
    }
}

fn pick_steering_mode(
    state: DiscourseState,
    modularity: f64,
    diff: &CrossLayerDiff,
) -> ReasoningSteeringMode {
    if diff.vault_only_blind_spots.len() >= 3
        && diff.shared_concepts.len() <= diff.vault_only_blind_spots.len()
    {
        return ReasoningSteeringMode::BridgeBlindSpots;
    }
    match state {
        DiscourseState::Biased => ReasoningSteeringMode::Diversify,
        DiscourseState::Focused if modularity < 0.2 => ReasoningSteeringMode::Diversify,
        DiscourseState::Dispersed => ReasoningSteeringMode::Consolidate,
        _ => ReasoningSteeringMode::Balanced,
    }
}

fn build_steering_prompts(
    mode: ReasoningSteeringMode,
    vocab: &[String],
    diff: &CrossLayerDiff,
) -> Vec<String> {
    let mut prompts = Vec::new();
    match mode {
        ReasoningSteeringMode::BridgeBlindSpots => {
            let preview: Vec<&str> = diff
                .vault_only_blind_spots
                .iter()
                .take(4)
                .map(String::as_str)
                .collect();
            prompts.push(format!(
                "Draft omits key source concepts [{}]; integrate them before finalizing.",
                preview.join(", ")
            ));
        }
        ReasoningSteeringMode::Diversify => {
            prompts.push(
                "Reasoning graph is narrow or single-hub biased; introduce counterfactuals or alternative perspectives."
                    .to_owned(),
            );
        }
        ReasoningSteeringMode::Consolidate => {
            let anchor = vocab.first().map_or("core topic", String::as_str);
            prompts.push(format!(
                "Reasoning trace is fragmented across disconnected clusters; synthesize shared causal links around '{anchor}'."
            ));
        }
        ReasoningSteeringMode::Balanced => {
            prompts.push("Reasoning diversity and source coverage are balanced.".to_owned());
        }
    }
    prompts
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loc(path: &str) -> Locator {
        Locator::new("vault", path).unwrap()
    }

    #[test]
    fn optimize_reasoning_surfaces_vault_blind_spots_without_touching_graph() {
        let s1 = loc("evidence/crdt.md");
        let s2 = loc("evidence/byzantine.md");
        let sources = [
            (
                &s1,
                "CRDT eventual convergence partition tolerance vector clocks.",
            ),
            (
                &s2,
                "Byzantine equivocation cryptographic signatures quorum threshold.",
            ),
        ];
        let narrow_draft =
            "CRDT eventual convergence partition tolerance guarantees replication stability.";
        let rep = optimize_reasoning(sources, narrow_draft);
        assert_eq!(rep.schema_version, REASONING_SCHEMA_VERSION);
        assert_eq!(rep.steering_mode, ReasoningSteeringMode::BridgeBlindSpots);
        assert!(
            rep.cross_layer
                .vault_only_blind_spots
                .contains(&"byzantine".to_owned())
        );
        assert!(!rep.steering_prompts.is_empty());
        assert!(!rep.cross_layer.truncated);
        assert_eq!(
            rep.cross_layer.vault_only_blind_spots_total,
            rep.cross_layer.vault_only_blind_spots.len()
        );
    }

    #[test]
    fn wave52b_cross_layer_diff_reports_totals_and_truncated() {
        let s1 = loc("evidence/wide.md");
        let shared: Vec<String> = (0..14).map(|i| format!("sharedterm{i:02}")).collect();
        let blind: Vec<String> = (0..15).map(|i| format!("blindterm{i:02}")).collect();
        let novel: Vec<String> = (0..16).map(|i| format!("novelterm{i:02}")).collect();
        let source_body = format!("{} {}", shared.join(" "), blind.join(" "));
        let draft_body = format!("{} {}", shared.join(" "), novel.join(" "));

        let rep = optimize_reasoning([(&s1, source_body.as_str())], &draft_body);
        assert_eq!(rep.cross_layer.shared_concepts.len(), 12);
        assert_eq!(rep.cross_layer.shared_concepts_total, 14);
        assert_eq!(rep.cross_layer.vault_only_blind_spots.len(), 12);
        assert_eq!(rep.cross_layer.vault_only_blind_spots_total, 15);
        assert_eq!(rep.cross_layer.trace_only_novel_concepts.len(), 12);
        assert_eq!(rep.cross_layer.trace_only_novel_concepts_total, 16);
        assert!(rep.cross_layer.truncated);
    }
}
