//! Subcommands `2brain garden dlp` and `2brain garden hygiene`.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::{Value, json};
use tb_app::{
    VaultSnapshot, compute_snapshot_health, detect_unlinked_mentions_in_snapshot,
    extract_claims_scoped, search_doc,
};
use tb_cognition::{
    MinHashDedupIndex, UnlinkedMentionConfig, analyze_fragility_scoped, analyze_topology,
    audit_contradictions, fast_community_map_scoped, find_surprising_connections_scoped,
};
use tb_contracts::Locator;
use tb_gardener::{
    ClassifiedNote, DecayRecommendation, DlpMatch, DlpRoute, HygienePolicy, assess_decay,
    classify_cognitive_state,
};
use tb_graph::TypedLinkGraph;
use tb_syntax::FrontmatterValue;

use super::{
    compile_dlp_or_exit, load_gardener_policy_or_exit, load_snapshot_or_exit, normalize_dir_filter,
    path_matches_dir, validate_repo_filter_or_exit,
};
use crate::cmd_analytics::reject_empty_repo_flag;

#[derive(Serialize)]
struct DlpNoteEntry {
    repo: String,
    path: String,
    route: DlpRoute,
    redact_count: usize,
    matches: Vec<DlpMatch>,
}

struct DlpSummary {
    hard_blocked: usize,
    local_only: usize,
    cloud_eligible: usize,
    redacted_notes: usize,
    notes: Vec<DlpNoteEntry>,
}

pub(super) fn run_dlp(
    workspace: &Path,
    policy_path: Option<&Path>,
    dir: Option<&str>,
    repo: Option<&str>,
    as_json: bool,
) {
    let started = Instant::now();
    reject_empty_repo_flag("--repo", repo);
    let dir_filter = normalize_dir_filter(dir).unwrap_or_else(|err| {
        eprintln!("error: {err}");
        std::process::exit(2);
    });
    let policy = load_gardener_policy_or_exit(policy_path);
    let engine = compile_dlp_or_exit(&policy);
    let (_, snap) = load_snapshot_or_exit(workspace);
    validate_repo_filter_or_exit(&snap, repo);

    let summary = classify_workspace_notes(&snap, &engine, repo, dir_filter.as_deref());
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    if as_json {
        emit_dlp_json(workspace, repo, dir_filter.as_deref(), &summary, elapsed_ms);
    } else {
        emit_dlp_human(&summary, elapsed_ms);
    }
}

fn classify_workspace_notes(
    snap: &VaultSnapshot,
    engine: &tb_gardener::DlpEngine,
    repo: Option<&str>,
    dir_filter: Option<&str>,
) -> DlpSummary {
    let mut out = DlpSummary {
        hard_blocked: 0,
        local_only: 0,
        cloud_eligible: 0,
        redacted_notes: 0,
        notes: Vec::new(),
    };
    for (loc, file) in &snap.files {
        if repo.is_some_and(|r| loc.repo != r) || !path_matches_dir(&loc.path, dir_filter) {
            continue;
        }
        let classified = engine.classify(&loc.path, &file.raw_text);
        let route = classified.route();
        let (redact_count, matches) = record_dlp_route(classified, &mut out);
        out.notes.push(DlpNoteEntry {
            repo: loc.repo.clone(),
            path: loc.path.clone(),
            route,
            redact_count,
            matches,
        });
    }
    out
}

fn record_dlp_route(classified: ClassifiedNote, out: &mut DlpSummary) -> (usize, Vec<DlpMatch>) {
    match classified {
        ClassifiedNote::HardBlocked { reasons, .. } => {
            out.hard_blocked += 1;
            (0, reasons)
        }
        ClassifiedNote::LocalOnly(payload) => {
            out.local_only += 1;
            (0, payload.reasons().to_vec())
        }
        ClassifiedNote::CloudEligible(payload) => {
            out.cloud_eligible += 1;
            let rc = payload.redact_count();
            if rc > 0 {
                out.redacted_notes += 1;
            }
            (rc, Vec::new())
        }
    }
}

fn emit_dlp_json(
    workspace: &Path,
    repo: Option<&str>,
    dir_filter: Option<&str>,
    summary: &DlpSummary,
    elapsed_ms: f64,
) {
    let payload = json!({
        "schema_version": "2brain.garden-dlp/v1",
        "workspace": workspace.display().to_string(),
        "repo_filter": repo,
        "dir_filter": dir_filter,
        "total": summary.notes.len(),
        "hard_blocked": summary.hard_blocked,
        "local_only": summary.local_only,
        "cloud_eligible": summary.cloud_eligible,
        "redacted_notes": summary.redacted_notes,
        "notes": summary.notes,
        "elapsed_ms": elapsed_ms,
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&payload).expect("json serialization")
    );
}

fn emit_dlp_human(summary: &DlpSummary, elapsed_ms: f64) {
    println!(
        "2brain garden dlp total={} hard_blocked={} local_only={}",
        summary.notes.len(),
        summary.hard_blocked,
        summary.local_only
    );
    println!(
        "  cloud_eligible={} redacted_notes={} ({elapsed_ms:.1} ms)",
        summary.cloud_eligible, summary.redacted_notes
    );
    for entry in &summary.notes {
        if entry.route != DlpRoute::CloudEligible || entry.redact_count > 0 {
            let rules: Vec<&str> = entry.matches.iter().map(|m| m.rule_id.as_str()).collect();
            println!(
                "  [{:?}] {}::{} redact={} rules=[{}]",
                entry.route,
                entry.repo,
                entry.path,
                entry.redact_count,
                rules.join(", ")
            );
        }
    }
}

#[derive(Serialize)]
struct DecayEntry {
    repo: String,
    path: String,
    freshness_class: String,
    age_days: f64,
    half_life_days: f64,
    retention: f64,
    recommendation: DecayRecommendation,
}

struct DecaySummary {
    entries: Vec<DecayEntry>,
    current: usize,
    aging: usize,
    stale: usize,
}

pub(super) fn run_hygiene(
    workspace: &Path,
    policy_path: Option<&Path>,
    repo: Option<&str>,
    as_json: bool,
) {
    let started = Instant::now();
    reject_empty_repo_flag("--repo", repo);
    let policy = load_gardener_policy_or_exit(policy_path);
    let (_, snap) = load_snapshot_or_exit(workspace);
    validate_repo_filter_or_exit(&snap, repo);

    let health = compute_snapshot_health(&snap, repo);
    let scoped_graph = build_scoped_graph(&snap, repo);
    let topology = analyze_topology(&scoped_graph, 5, 10);
    let cognitive_state = classify_cognitive_state(&topology, &policy.hygiene.cognitive);
    let decay = evaluate_decay_entries(&snap, repo, &policy.hygiene);
    let payload = build_hygiene_payload(
        workspace,
        repo,
        &snap,
        (&health, &cognitive_state, &decay),
        started.elapsed().as_secs_f64() * 1000.0,
    );
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).expect("json serialization")
        );
        return;
    }
    print_hygiene_summary(
        (&health, &cognitive_state, &topology, &decay),
        started.elapsed().as_secs_f64() * 1000.0,
    );
}

fn build_hygiene_payload(
    workspace: &Path,
    repo: Option<&str>,
    snap: &VaultSnapshot,
    (health, cognitive_state, decay): (
        &tb_cognition::VaultHealthReport,
        &tb_gardener::CognitiveStateReport,
        &DecaySummary,
    ),
    elapsed_ms: f64,
) -> Value {
    let kinds: BTreeMap<Locator, Option<String>> = snap
        .files
        .iter()
        .filter(|(loc, _)| repo.is_none_or(|r| loc.repo == r))
        .map(|(loc, f)| (loc.clone(), f.declared_type.clone()))
        .collect();
    let fragility = analyze_fragility_scoped(&snap.graph, &kinds, repo, 15);
    let claims = extract_claims_scoped(snap, repo);
    let contradictions = audit_contradictions(&claims, None, 25);
    let near_duplicates = evaluate_near_duplicates(snap, repo, 0.70, 25);
    let mention_cfg = UnlinkedMentionConfig {
        repo_filter: repo.map(str::to_owned),
        limit: 25,
        ..UnlinkedMentionConfig::default()
    };
    let unlinked_mentions =
        detect_unlinked_mentions_in_snapshot(snap, &mention_cfg, &HashSet::new(), &BTreeMap::new())
            .unwrap_or_else(|e| {
                eprintln!("error detecting unlinked mentions: {e}");
                std::process::exit(1);
            });
    let fast_comms = fast_community_map_scoped(&snap.graph, repo);
    let surprising_connections =
        find_surprising_connections_scoped(&snap.graph, &fast_comms, repo, 25);
    let recommendations = build_hygiene_recommendations(
        &cognitive_state.recommendations,
        &decay.entries,
        &fragility.fragile_hubs,
        &contradictions.conflicts,
    );
    json!({
        "schema_version": "2brain.garden-hygiene/v1",
        "workspace": workspace.display().to_string(),
        "repo_filter": repo,
        "health": health,
        "cognitive_state": cognitive_state,
        "fragility": fragility,
        "contradictions": contradictions,
        "decay_summary": {
            "assessed": decay.entries.len(),
            "current": decay.current,
            "aging": decay.aging,
            "stale": decay.stale,
        },
        "decay": decay.entries,
        "near_duplicates": near_duplicates,
        "unlinked_mentions": {
            "notes_scanned": unlinked_mentions.notes_scanned,
            "total_mentions": unlinked_mentions.mentions.len(),
            "mentions": unlinked_mentions.mentions,
        },
        "surprising_connections": surprising_connections,
        "recommendations": recommendations,
        "elapsed_ms": elapsed_ms,
    })
}

fn print_hygiene_summary(
    (health, cognitive_state, topology, decay): (
        &tb_cognition::VaultHealthReport,
        &tb_gardener::CognitiveStateReport,
        &tb_cognition::TopologyReport,
        &DecaySummary,
    ),
    elapsed_ms: f64,
) {
    println!(
        "2brain garden hygiene grade={:?} ({:.1}/100) state={:?} nodes={} Q={:.3} decay(assessed={}, aging={}, stale={}) ({elapsed_ms:.1} ms)",
        health.grade,
        health.score,
        cognitive_state.state,
        topology.node_count,
        cognitive_state.modularity,
        decay.entries.len(),
        decay.aging,
        decay.stale,
    );
    for rec in &cognitive_state.recommendations {
        println!("  [rank {}] {:?}: {}", rec.rank, rec.action, rec.rationale);
    }
}

fn evaluate_decay_entries(
    snap: &VaultSnapshot,
    repo: Option<&str>,
    hygiene: &HygienePolicy,
) -> DecaySummary {
    let today_days = today_utc_epoch_days();
    let mut out = DecaySummary {
        entries: Vec::new(),
        current: 0,
        aging: 0,
        stale: 0,
    };
    for (loc, file) in &snap.files {
        if repo.is_some_and(|r| loc.repo != r) {
            continue;
        }
        let Some(entry) = assess_single_note_decay(loc, file, today_days, hygiene) else {
            continue;
        };
        match entry.recommendation {
            DecayRecommendation::Current => out.current += 1,
            DecayRecommendation::Aging => out.aging += 1,
            DecayRecommendation::Stale => out.stale += 1,
        }
        out.entries.push(entry);
    }
    out
}

fn assess_single_note_decay(
    loc: &Locator,
    file: &tb_app::IndexedFile,
    today_days: i64,
    hygiene: &HygienePolicy,
) -> Option<DecayEntry> {
    let fm = file.doc.frontmatter.as_ref();
    let explicit = fm
        .and_then(|m| search_doc::frontmatter_str(m, &["freshness"]))
        .map(str::to_ascii_lowercase);
    let meta = search_doc::extract_freshness_meta(file);
    let class_name = match explicit {
        Some(c) => c,
        None if meta.is_transient => "transient".to_owned(),
        None => return None,
    };
    let age_days = meta
        .doc_epoch_days
        .map_or(0.0, |doc_d| today_days.saturating_sub(doc_d).max(0) as f64);
    let assessment = assess_decay(&class_name, age_days, note_reinforcements(fm), hygiene)?;
    Some(DecayEntry {
        repo: loc.repo.clone(),
        path: loc.path.clone(),
        freshness_class: assessment.freshness_class,
        age_days,
        half_life_days: assessment.half_life_days,
        retention: assessment.retention,
        recommendation: assessment.recommendation,
    })
}

fn build_hygiene_recommendations(
    cognitive: &[tb_gardener::CognitiveRecommendation],
    decay: &[DecayEntry],
    fragile: &[tb_cognition::HubFragilityEntry],
    contradictions: &[tb_cognition::ContradictionItem],
) -> BTreeMap<String, Vec<Value>> {
    BTreeMap::from([
        (
            "cognitive".to_owned(),
            cognitive
                .iter()
                .map(|r| serde_json::to_value(r).expect("json"))
                .collect(),
        ),
        (
            "decay".to_owned(),
            decay
                .iter()
                .filter(|d| d.recommendation != DecayRecommendation::Current)
                .map(|d| serde_json::to_value(d).expect("json"))
                .collect(),
        ),
        (
            "fragility".to_owned(),
            fragile
                .iter()
                .map(|h| serde_json::to_value(h).expect("json"))
                .collect(),
        ),
        (
            "contradictions".to_owned(),
            contradictions
                .iter()
                .map(|c| serde_json::to_value(c).expect("json"))
                .collect(),
        ),
    ])
}

fn today_utc_epoch_days() -> i64 {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    (secs / 86_400) as i64
}

fn build_scoped_graph(snap: &VaultSnapshot, repo_filter: Option<&str>) -> TypedLinkGraph {
    let Some(allowed) = repo_filter else {
        return (*snap.graph).clone();
    };
    let mut nodes = Vec::new();
    let mut edges = Vec::new();
    for i in 0..snap.graph.node_count() {
        #[expect(clippy::cast_possible_truncation, reason = "node index fits u32")]
        let id = tb_contracts::NodeId(i as u32);
        let Some(from_loc) = snap.graph.locator(id) else {
            continue;
        };
        if from_loc.repo != allowed {
            continue;
        }
        nodes.push(from_loc.clone());
        let (targets, kinds) = snap.graph.out_neighbors(id);
        for (&t, &k) in targets.iter().zip(kinds.iter()) {
            if let Some(to_loc) = snap.graph.locator(t)
                && to_loc.repo == allowed
            {
                edges.push((from_loc.clone(), to_loc.clone(), k));
            }
        }
    }
    TypedLinkGraph::build(nodes, &edges)
}

fn evaluate_near_duplicates(
    snap: &VaultSnapshot,
    repo: Option<&str>,
    min_jaccard: f64,
    limit: usize,
) -> Value {
    let idx = MinHashDedupIndex::build(
        snap.files
            .iter()
            .filter(|(loc, _)| repo.is_none_or(|r| loc.repo == r))
            .map(|(loc, file)| (loc.clone(), file.body())),
    );
    let (pairs, total) = idx.find_all_pairs_with_total(min_jaccard, limit);
    json!({
        "notes_indexed": idx.len(),
        "min_jaccard": min_jaccard,
        "total_pairs": total,
        "pairs": pairs,
    })
}

fn note_reinforcements(fm: Option<&BTreeMap<String, FrontmatterValue>>) -> u32 {
    match fm.and_then(|m| m.get("reinforcements")) {
        Some(FrontmatterValue::Int(i)) if *i > 0 => u32::try_from(*i).unwrap_or(u32::MAX),
        _ => 0,
    }
}
