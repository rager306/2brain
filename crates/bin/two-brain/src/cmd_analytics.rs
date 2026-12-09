//! Read-only diagnostic and analytics CLI handlers (`wakeup`, `check`, `analyze`,
//! `audit-claims`, `fragility`, `health`, `surprising`, `mentions`, `duplicates`,
//! `blast-radius`, `diff`) preserving exact IPC-first + `--in-process` fallback semantics.

use std::time::Instant;

use tb_app::App;

use crate::ipc_cli;

pub(crate) fn reject_empty_repo_flag(flag: &str, value: Option<&str>) {
    if let Some(raw) = value
        && raw.trim().is_empty()
    {
        eprintln!("error: {flag} must not be empty");
        std::process::exit(2);
    }
}

#[derive(Clone, Debug, clap::Args)]
pub(crate) struct WakeupCliArgs {
    /// Path to the workspace directory.
    pub path: std::path::PathBuf,
    /// Optional repository slug to scope the wakeup digest (Rule #18 isolation).
    #[arg(long = "repo")]
    pub repo: Option<String>,
    /// Token budget ceiling (default: 500).
    #[arg(long = "max-tokens", default_value_t = 500)]
    pub max_tokens: usize,
    /// Optional repo-relative dirty source paths for fast FPA-filtered recall (repeatable or comma-separated).
    #[arg(long = "dirty-paths", value_delimiter = ',')]
    pub dirty_paths: Vec<String>,
    /// Maximum matched notes returned for `--dirty-paths` (default: 5, cap: 10).
    #[arg(long = "max-recall-items", default_value_t = 5)]
    pub max_recall_items: usize,
    /// Maximum serialized UTF-8 bytes for `--dirty-paths` matched notes (default: 1200, cap: 4096).
    #[arg(long = "max-recall-bytes", default_value_t = 1200)]
    pub max_recall_bytes: usize,
    /// Include historical/superseded/stale notes in `--dirty-paths` recall.
    #[arg(long = "include-historical")]
    pub include_historical: bool,
    /// Emit machine-readable JSON output.
    #[arg(long = "json")]
    pub json_out: bool,
    /// Bypass any running workspace daemon and load the workspace directly in-process.
    #[arg(long = "in-process")]
    pub in_process: bool,
}

pub(crate) fn run_wakeup(args: &WakeupCliArgs) {
    reject_empty_repo_flag("--repo", args.repo.as_deref());
    for raw in &args.dirty_paths {
        if let Err(err) = tb_app::validate_dirty_path(raw) {
            eprintln!("error: {err}");
            std::process::exit(2);
        }
    }
    let clamped_tokens = args.max_tokens.clamp(128, 4_000);
    let ipc_args = build_wakeup_ipc_args(args, clamped_tokens);
    let out = match ipc_cli::call_read_over_ipc(&args.path, args.in_process, "wakeup", &ipc_args) {
        ipc_cli::IpcReadOutcome::Ok(val)
            if val.get("wakeup").is_some_and(|w| {
                args.dirty_paths.is_empty() || w.get("matched_notes").is_some()
            }) =>
        {
            val
        }
        ipc_cli::IpcReadOutcome::ClientError(err) => {
            eprintln!("error: {err}");
            std::process::exit(2);
        }
        ipc_cli::IpcReadOutcome::Ok(_) | ipc_cli::IpcReadOutcome::Fallback => {
            run_wakeup_in_process(args, clamped_tokens)
        }
    };
    print_wakeup_output(args, &out);
}

fn build_wakeup_ipc_args(
    args: &WakeupCliArgs,
    clamped_tokens: usize,
) -> serde_json::Map<String, serde_json::Value> {
    let mut ipc_args = serde_json::Map::new();
    ipc_args.insert("max_tokens".into(), serde_json::json!(clamped_tokens));
    if let Some(ref r) = args.repo {
        ipc_args.insert("repo".into(), serde_json::json!(r));
    }
    if !args.dirty_paths.is_empty() {
        ipc_args.insert("dirty_paths".into(), serde_json::json!(args.dirty_paths));
        ipc_args.insert(
            "max_recall_items".into(),
            serde_json::json!(args.max_recall_items),
        );
        ipc_args.insert(
            "max_recall_bytes".into(),
            serde_json::json!(args.max_recall_bytes),
        );
        if args.include_historical {
            ipc_args.insert("include_historical".into(), serde_json::json!(true));
        }
    }
    ipc_args
}

fn run_wakeup_in_process(args: &WakeupCliArgs, clamped_tokens: usize) -> serde_json::Value {
    let (store, snapshot) = match tb_fs_git::load_snapshot(&args.path) {
        Ok(v) => v,
        Err(err) => {
            eprintln!("error loading workspace '{}': {err}", args.path.display());
            std::process::exit(1);
        }
    };
    let app = App::new(store, snapshot);
    match app.wakeup_with_options(tb_app::WakeupOptions {
        max_tokens: clamped_tokens,
        repo_filter: args.repo.as_deref(),
        dirty_paths: &args.dirty_paths,
        max_recall_items: args.max_recall_items,
        max_recall_bytes: args.max_recall_bytes,
        include_historical: args.include_historical,
    }) {
        Ok(v) => v,
        Err(err @ (tb_app::AppError::InvalidArguments(_) | tb_app::AppError::NotFound(_))) => {
            eprintln!("error: {err}");
            std::process::exit(2);
        }
        Err(err) => {
            eprintln!("error building wakeup digest: {err}");
            std::process::exit(1);
        }
    }
}

fn print_wakeup_output(args: &WakeupCliArgs, out: &serde_json::Value) {
    if args.json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(out).expect("json serialization")
        );
        return;
    }
    let Some(wakeup) = out.get("wakeup") else {
        return;
    };
    if let Some(md) = wakeup.get("digest").and_then(serde_json::Value::as_str) {
        print!("{md}");
    }
    let Some(matches) = wakeup
        .get("matched_notes")
        .and_then(serde_json::Value::as_array)
        .filter(|arr| !arr.is_empty())
    else {
        return;
    };
    println!("\n## Matched Notes (Dirty Paths)");
    for m in matches {
        let loc = m
            .get("locator")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let by = m
            .get("matched_by")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let tldr = m
            .get("tldr")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        println!("- [{by}] `{loc}` — {tldr}");
    }
}

pub(crate) fn run_analyze(
    path: &std::path::Path,
    peel_top_k: usize,
    limit: usize,
    json_out: bool,
    in_process: bool,
) {
    let started = Instant::now();
    let mut ipc_args = serde_json::Map::new();
    ipc_args.insert("peel_top_k".into(), serde_json::json!(peel_top_k));
    ipc_args.insert("limit".into(), serde_json::json!(limit));
    let (topo, gaps, elapsed_ms, timing_banner) =
        match ipc_cli::call_read_over_ipc(path, in_process, "cli_analyze", &ipc_args) {
            ipc_cli::IpcReadOutcome::ClientError(err) => {
                eprintln!("error: {err}");
                std::process::exit(2);
            }
            ipc_cli::IpcReadOutcome::Ok(mut val) => {
                let parsed = val
                    .as_object_mut()
                    .and_then(|obj| Some((obj.remove("topology")?, obj.remove("gaps")?)))
                    .and_then(|(t, g)| {
                        let topo: tb_cognition::TopologyReport = serde_json::from_value(t).ok()?;
                        let gaps: tb_cognition::GapReport = serde_json::from_value(g).ok()?;
                        Some((topo, gaps))
                    });
                if let Some((topo, gaps)) = parsed {
                    let elapsed = started.elapsed().as_secs_f64() * 1000.0;
                    (topo, gaps, elapsed, format!("ipc={elapsed:.1} ms"))
                } else {
                    load_and_run_analyze_in_process(path, peel_top_k, limit)
                }
            }
            ipc_cli::IpcReadOutcome::Fallback => {
                load_and_run_analyze_in_process(path, peel_top_k, limit)
            }
        };

    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "topology": topo,
                "gaps": gaps,
                "elapsed_ms": elapsed_ms,
            }))
            .expect("json serialization")
        );
        return;
    }

    println!("2brain analyze ({timing_banner})");
    println!(
        "  graph        nodes={} edges={} communities={} Q={:.4} (null={:.4}±{:.4}, Z={:.2}) NMI={:.3} (min={:.3})",
        topo.node_count,
        topo.edge_count,
        topo.communities.community_count,
        topo.communities.modularity,
        topo.communities.null_mean_modularity,
        topo.communities.null_std_modularity,
        topo.communities.modularity_z_score,
        topo.communities.mean_nmi,
        topo.communities.min_nmi,
    );
    println!("  top_communities:");
    for c in &topo.communities.communities {
        let reps: Vec<&str> = c.representatives.iter().map(|l| l.path.as_str()).collect();
        println!(
            "    #{} size={} ext={} dens={:.3} quadrant={:?} reps={}",
            c.id,
            c.size,
            c.external_edges,
            c.density,
            c.quadrant,
            reps.join(", ")
        );
    }
    println!("  top_gateways (bc/deg):");
    for g in &topo.top_gateways {
        println!(
            "    {} bc={:.4} deg={} ratio={:.4}",
            g.locator.path, g.betweenness, g.degree, g.gateway_ratio
        );
    }
    println!(
        "  peel_the_onion (masked={} residual_communities={}):",
        topo.peel.masked_hubs.len(),
        topo.peel.residual_community_count
    );
    for g in &topo.peel.residual_gateways {
        println!(
            "    {} bc={:.4} deg={} ratio={:.4}",
            g.locator.path, g.betweenness, g.degree, g.gateway_ratio
        );
    }
    println!(
        "  dual_layer_gaps (evaluated={} anti_tautology_filtered={} template_terms_filtered={}):",
        gaps.candidate_pairs_evaluated,
        gaps.filtered_by_anti_tautology,
        gaps.template_terms_filtered
    );
    for gap in &gaps.gaps {
        println!(
            "    [{}] {} <-> {} (sim={:.3}, dist={:?}, terms={})",
            gap.question_id,
            gap.from.path,
            gap.to.path,
            gap.lexical_similarity,
            gap.graph_distance,
            gap.shared_terms.join(",")
        );
    }
    println!("  fragile_hubs (articulation points):");
    for h in &topo.fragile_hubs {
        println!("    {} deg={}", h.locator.path, h.degree);
    }
}

fn load_and_run_analyze_in_process(
    path: &std::path::Path,
    peel_top_k: usize,
    limit: usize,
) -> (
    tb_cognition::TopologyReport,
    tb_cognition::GapReport,
    f64,
    String,
) {
    let load_start = Instant::now();
    let (_, snap) = match tb_fs_git::load_snapshot(path) {
        Ok(pair) => pair,
        Err(err) => {
            eprintln!("error loading workspace: {err}");
            std::process::exit(1);
        }
    };
    let load_ms = load_start.elapsed().as_secs_f64() * 1000.0;

    let topo_start = Instant::now();
    let topo = tb_cognition::analyze_topology(&snap.graph, peel_top_k, limit);
    let topo_ms = topo_start.elapsed().as_secs_f64() * 1000.0;

    let gap_start = Instant::now();
    let gaps = tb_cognition::detect_structural_gaps(
        &snap.graph,
        &snap.search,
        snap.files.iter().map(|(loc, f)| (loc, f.body())),
        &std::collections::HashSet::new(),
        limit,
    );
    let gap_ms = gap_start.elapsed().as_secs_f64() * 1000.0;
    let total_ms = load_ms + topo_ms + gap_ms;
    (
        topo,
        gaps,
        total_ms,
        format!("load={load_ms:.1} ms, topology={topo_ms:.1} ms, gaps={gap_ms:.1} ms"),
    )
}

pub(crate) fn run_audit_claims(
    path: &std::path::Path,
    as_of: Option<&str>,
    limit: usize,
    json_out: bool,
    in_process: bool,
) {
    let validated_as_of = match as_of {
        None => None,
        Some(raw) => match tb_cognition::parse_iso_date_prefix(raw) {
            Some(valid) => Some(valid),
            None => {
                eprintln!("error: invalid --as-of date '{raw}' (expected ISO-8601 YYYY-MM-DD)");
                std::process::exit(2);
            }
        },
    };
    let started = Instant::now();
    let mut ipc_args = serde_json::Map::new();
    ipc_args.insert("limit".into(), serde_json::json!(limit));
    if let Some(date) = validated_as_of {
        ipc_args.insert("as_of".into(), serde_json::json!(date));
    }
    let report: tb_cognition::ContradictionAuditReport =
        match ipc_cli::call_read_over_ipc(path, in_process, "audit_contradictions", &ipc_args) {
            ipc_cli::IpcReadOutcome::ClientError(err) => {
                eprintln!("error: {err}");
                std::process::exit(2);
            }
            ipc_cli::IpcReadOutcome::Ok(mut val) => val
                .as_object_mut()
                .and_then(|obj| obj.remove("audit_contradictions"))
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_else(|| {
                    let (_, snap) = match tb_fs_git::load_snapshot(path) {
                        Ok(pair) => pair,
                        Err(err) => {
                            eprintln!("error loading workspace: {err}");
                            std::process::exit(1);
                        }
                    };
                    let claims = tb_app::extract_claims(&snap);
                    tb_cognition::audit_contradictions(&claims, validated_as_of, limit)
                }),
            ipc_cli::IpcReadOutcome::Fallback => {
                let (_, snap) = match tb_fs_git::load_snapshot(path) {
                    Ok(pair) => pair,
                    Err(err) => {
                        eprintln!("error loading workspace: {err}");
                        std::process::exit(1);
                    }
                };
                let claims = tb_app::extract_claims(&snap);
                tb_cognition::audit_contradictions(&claims, validated_as_of, limit)
            }
        };
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "contradiction_audit": report,
                "elapsed_ms": elapsed_ms,
            }))
            .expect("json serialization")
        );
        return;
    }
    println!("2brain audit-claims ({elapsed_ms:.1} ms)");
    println!(
        "  claims       total={} active={} expired={} not_yet_valid={} not_yet_known={} superseded={} unknown_window={} as_of={}",
        report.temporal_summary.total_claims,
        report.temporal_summary.active,
        report.temporal_summary.expired,
        report.temporal_summary.not_yet_valid,
        report.temporal_summary.not_yet_known,
        report.temporal_summary.superseded,
        report.temporal_summary.unknown_window,
        report.temporal_summary.as_of.as_deref().unwrap_or("none"),
    );
    println!("  conflicts    total={}", report.total_conflicts);
    for c in &report.conflicts {
        println!(
            "    [{}] ({}/{:?}) {}",
            c.conflict_id, c.severity, c.kind, c.explanation
        );
    }
}

pub(crate) fn run_fragility(
    path: &std::path::Path,
    limit: usize,
    json_out: bool,
    in_process: bool,
) {
    let started = Instant::now();
    let mut ipc_args = serde_json::Map::new();
    ipc_args.insert("limit".into(), serde_json::json!(limit));
    let report: tb_cognition::FragilityReport =
        match ipc_cli::call_read_over_ipc(path, in_process, "fragility_report", &ipc_args) {
            ipc_cli::IpcReadOutcome::ClientError(err) => {
                eprintln!("error: {err}");
                std::process::exit(2);
            }
            ipc_cli::IpcReadOutcome::Ok(mut val) => val
                .as_object_mut()
                .and_then(|obj| obj.remove("fragility_report"))
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_else(|| {
                    let (_, snap) = match tb_fs_git::load_snapshot(path) {
                        Ok(pair) => pair,
                        Err(err) => {
                            eprintln!("error loading workspace: {err}");
                            std::process::exit(1);
                        }
                    };
                    let kinds: std::collections::BTreeMap<_, _> = snap
                        .files
                        .iter()
                        .map(|(loc, f)| (loc.clone(), f.declared_type.clone()))
                        .collect();
                    tb_cognition::analyze_fragility(&snap.graph, &kinds, limit)
                }),
            ipc_cli::IpcReadOutcome::Fallback => {
                let (_, snap) = match tb_fs_git::load_snapshot(path) {
                    Ok(pair) => pair,
                    Err(err) => {
                        eprintln!("error loading workspace: {err}");
                        std::process::exit(1);
                    }
                };
                let kinds: std::collections::BTreeMap<_, _> = snap
                    .files
                    .iter()
                    .map(|(loc, f)| (loc.clone(), f.declared_type.clone()))
                    .collect();
                tb_cognition::analyze_fragility(&snap.graph, &kinds, limit)
            }
        };
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "fragility": report,
                "elapsed_ms": elapsed_ms,
            }))
            .expect("json serialization")
        );
        return;
    }
    println!("2brain fragility ({elapsed_ms:.1} ms)");
    println!(
        "  summary      nodes={} edges={} articulation_points={} bridges={} overloaded_hubs={}",
        report.total_nodes,
        report.total_edges,
        report.articulation_point_count,
        report.bridge_edge_count,
        report.overloaded_hub_count
    );
    for h in &report.fragile_hubs {
        let hints: Vec<&str> = h.satellite_hints.iter().map(|l| l.path.as_str()).collect();
        println!(
            "    {} deg={} fragments={} components_created={} bridges_severed={} detached={} largest_island={} action={} hints=[{}]",
            h.locator.path,
            h.degree,
            h.fragmentation_components,
            h.components_created,
            h.inter_community_bridges_severed,
            h.detached_nodes,
            h.largest_detached_island,
            h.recommended_action,
            hints.join(", ")
        );
    }
}

pub(crate) fn run_health(
    path: &std::path::Path,
    repo: Option<&str>,
    json_out: bool,
    in_process: bool,
) {
    reject_empty_repo_flag("--repo", repo);
    let started = Instant::now();
    let mut ipc_args = serde_json::Map::new();
    if let Some(r) = repo {
        ipc_args.insert("repo".into(), serde_json::json!(r));
    }
    let report: tb_cognition::VaultHealthReport =
        match ipc_cli::call_read_over_ipc(path, in_process, "health_grade", &ipc_args) {
            ipc_cli::IpcReadOutcome::ClientError(err) => {
                eprintln!("error: {err}");
                std::process::exit(2);
            }
            ipc_cli::IpcReadOutcome::Ok(mut val) => val
                .as_object_mut()
                .and_then(|obj| obj.remove("health_grade"))
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_else(|| {
                    let (_, snap) = match tb_fs_git::load_snapshot(path) {
                        Ok(pair) => pair,
                        Err(err) => {
                            eprintln!("error loading workspace: {err}");
                            std::process::exit(1);
                        }
                    };
                    tb_app::compute_snapshot_health(&snap, repo)
                }),
            ipc_cli::IpcReadOutcome::Fallback => {
                let (_, snap) = match tb_fs_git::load_snapshot(path) {
                    Ok(pair) => pair,
                    Err(err) => {
                        eprintln!("error loading workspace: {err}");
                        std::process::exit(1);
                    }
                };
                tb_app::compute_snapshot_health(&snap, repo)
            }
        };
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "health_grade": report,
                "elapsed_ms": elapsed_ms,
            }))
            .expect("json serialization")
        );
        return;
    }
    println!(
        "2brain health: Grade {:?} ({:.1}/100) in {elapsed_ms:.1} ms",
        report.grade, report.score
    );
    println!(
        "  graph        nodes={} edges={} isolated={} broken_links={} ambiguous_links={} schema_errors={} gini={:.3} max_core={}",
        report.node_count,
        report.edge_count,
        report.isolated_count,
        report.broken_links,
        report.ambiguous_links,
        report.schema_errors,
        report.gini_degree,
        report.max_core,
    );
    for ax in &report.axes {
        println!(
            "  axis         {:<18} score={:.1}% weight={:.0}% ({})",
            ax.name,
            ax.score * 100.0,
            ax.effective_weight * 100.0,
            ax.detail
        );
    }
    if !report.omitted_axes.is_empty() {
        println!("  omitted      {}", report.omitted_axes.join(", "));
    }
    if !report.top_authorities.is_empty() {
        println!("  authorities  (HITS auth/(1+hub)):");
        for a in &report.top_authorities {
            println!(
                "    {}::{} ratio={:.3} auth={:.3} hub={:.3} in={} out={}",
                a.locator.repo,
                a.locator.path,
                a.authority_ratio,
                a.authority,
                a.hub,
                a.in_degree,
                a.out_degree
            );
        }
    }
}

pub(crate) fn run_surprising(
    path: &std::path::Path,
    repo: Option<&str>,
    limit: usize,
    json_out: bool,
    in_process: bool,
) {
    reject_empty_repo_flag("--repo", repo);
    let started = Instant::now();
    let clamped_limit = limit.clamp(1, 200);
    let mut ipc_args = serde_json::Map::new();
    ipc_args.insert("limit".into(), serde_json::json!(clamped_limit));
    if let Some(r) = repo {
        ipc_args.insert("repo".into(), serde_json::json!(r));
    }
    let report: tb_cognition::SurprisingConnectionsReport =
        match ipc_cli::call_read_over_ipc(path, in_process, "surprising_connections", &ipc_args) {
            ipc_cli::IpcReadOutcome::ClientError(err) => {
                eprintln!("error: {err}");
                std::process::exit(2);
            }
            ipc_cli::IpcReadOutcome::Ok(mut val) => val
                .as_object_mut()
                .and_then(|obj| obj.remove("surprising_connections"))
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_else(|| {
                    let (_, snap) = match tb_fs_git::load_snapshot(path) {
                        Ok(pair) => pair,
                        Err(err) => {
                            eprintln!("error loading workspace: {err}");
                            std::process::exit(1);
                        }
                    };
                    let comms = tb_cognition::fast_community_map_scoped(&snap.graph, repo);
                    tb_cognition::find_surprising_connections_scoped(
                        &snap.graph,
                        &comms,
                        repo,
                        clamped_limit,
                    )
                }),
            ipc_cli::IpcReadOutcome::Fallback => {
                let (_, snap) = match tb_fs_git::load_snapshot(path) {
                    Ok(pair) => pair,
                    Err(err) => {
                        eprintln!("error loading workspace: {err}");
                        std::process::exit(1);
                    }
                };
                let comms = tb_cognition::fast_community_map_scoped(&snap.graph, repo);
                tb_cognition::find_surprising_connections_scoped(
                    &snap.graph,
                    &comms,
                    repo,
                    clamped_limit,
                )
            }
        };
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "surprising_connections": report,
                "elapsed_ms": elapsed_ms,
            }))
            .expect("json serialization")
        );
        return;
    }
    println!(
        "2brain surprising: {} connection(s) across {} communities ({} cross-community edges, {:.1} ms)",
        report.connections.len(),
        report.community_count,
        report.cross_community_edge_count,
        elapsed_ms
    );
    for (idx, conn) in report.connections.iter().enumerate() {
        match &conn.bridge {
            Some(bridge) => println!(
                "  {:>2}. [{:.3}] {}::{} --({}::{})--> {}::{}  ({})",
                idx + 1,
                conn.surprise_score,
                conn.from.repo,
                conn.from.path,
                bridge.repo,
                bridge.path,
                conn.to.repo,
                conn.to.path,
                conn.explanation,
            ),
            None => println!(
                "  {:>2}. [{:.3}] {}::{} <--> {}::{}  ({})",
                idx + 1,
                conn.surprise_score,
                conn.from.repo,
                conn.from.path,
                conn.to.repo,
                conn.to.path,
                conn.explanation,
            ),
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "CLI handler mirrors 2brain mentions flags directly"
)]
pub(crate) fn run_mentions(
    path: &std::path::Path,
    repo: Option<&str>,
    max_df: usize,
    min_distance: usize,
    exclude_prefix: &[String],
    include_defaults: bool,
    limit: usize,
    json_out: bool,
    in_process: bool,
) {
    reject_empty_repo_flag("--repo", repo);
    if max_df < 1 {
        eprintln!("error: --max-df must be >= 1");
        std::process::exit(2);
    }
    if min_distance < 1 {
        eprintln!("error: --min-distance must be >= 1");
        std::process::exit(2);
    }
    if limit < 1 {
        eprintln!("error: --limit must be >= 1");
        std::process::exit(2);
    }
    let mut excludes = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    if !include_defaults {
        for &def in tb_cognition::DEFAULT_MENTION_EXCLUDE_PREFIXES {
            if let Some(norm) = tb_cognition::normalize_mention_exclude_prefix(def)
                && seen.insert(norm.clone())
            {
                excludes.push(norm);
            }
        }
    }
    for raw in exclude_prefix {
        let Some(norm) = tb_cognition::normalize_mention_exclude_prefix(raw) else {
            eprintln!(
                "error: invalid --exclude-prefix '{raw}': must contain at least one path segment"
            );
            std::process::exit(2);
        };
        if seen.insert(norm.clone()) {
            excludes.push(norm);
        }
    }

    let started = Instant::now();
    let clamped_limit = limit.clamp(1, 500);
    let mut ipc_args = serde_json::Map::new();
    if let Some(r) = repo {
        ipc_args.insert("repo".into(), serde_json::json!(r));
    }
    ipc_args.insert("max_df".into(), serde_json::json!(max_df));
    ipc_args.insert("min_distance".into(), serde_json::json!(min_distance));
    ipc_args.insert("exclude_prefixes".into(), serde_json::json!(&excludes));
    ipc_args.insert("limit".into(), serde_json::json!(clamped_limit));

    let load_in_process = || {
        let (store, snap) = match tb_fs_git::load_snapshot(path) {
            Ok(pair) => pair,
            Err(err) => {
                eprintln!("error loading workspace: {err}");
                std::process::exit(1);
            }
        };
        if let Some(r) = repo
            && !snap.members.contains_key(r)
        {
            eprintln!("error: unknown --repo '{r}'");
            std::process::exit(2);
        }
        let app = App::new(store, snap);
        let cfg = tb_cognition::UnlinkedMentionConfig {
            repo_filter: repo.map(str::to_owned),
            max_df,
            min_graph_distance: min_distance,
            limit: clamped_limit,
            exclude_prefixes: excludes.clone(),
        };
        match app.detect_unlinked_mentions_report(&cfg, &std::collections::HashSet::new()) {
            Ok((rep, _)) => rep,
            Err(err) => {
                eprintln!("error detecting unlinked mentions: {err}");
                std::process::exit(1);
            }
        }
    };

    let report: tb_cognition::UnlinkedMentionReport =
        match ipc_cli::call_read_over_ipc(path, in_process, "unlinked_mentions", &ipc_args) {
            ipc_cli::IpcReadOutcome::ClientError(err) => {
                eprintln!("error: {err}");
                std::process::exit(2);
            }
            ipc_cli::IpcReadOutcome::Ok(mut val) => val
                .as_object_mut()
                .and_then(|obj| obj.remove("unlinked_mentions"))
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_else(load_in_process),
            ipc_cli::IpcReadOutcome::Fallback => load_in_process(),
        };
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "unlinked_mentions": report,
                "elapsed_ms": elapsed_ms,
            }))
            .expect("json serialization")
        );
        return;
    }
    println!(
        "2brain mentions: {} hypothesis mention(s) (scanned={} excluded={} phrases={} trie_nodes={} filtered_df={} filtered_dist={} suppressed={} reopened={} {:.1} ms)",
        report.mentions.len(),
        report.notes_scanned,
        report.notes_excluded,
        report.dictionary_phrases,
        report.trie_nodes,
        report.filtered_by_max_df,
        report.filtered_by_graph_distance,
        report.suppressed_by_negative_memory,
        report.reopened_questions,
        elapsed_ms
    );
    for (idx, m) in report.mentions.iter().enumerate() {
        let dist_label = m
            .graph_distance
            .map_or_else(|| "disconnected".to_owned(), |d| format!("d={d}"));
        let reopened_tag = if m.reopened { " [reopened]" } else { "" };
        println!(
            "  {:>2}. [{:.3}] {}::{} -> {}::{}  phrase='{}' (occ={} df={} {} q={}){}",
            idx + 1,
            m.score,
            m.from.repo,
            m.from.path,
            m.to.repo,
            m.to.path,
            m.matched_phrase,
            m.occurrence_count,
            m.phrase_df,
            dist_label,
            m.question_id,
            reopened_tag,
        );
    }
}

pub(crate) fn run_duplicates(
    path: &std::path::Path,
    repo: Option<&str>,
    min_jaccard: f64,
    limit: usize,
    json_out: bool,
    in_process: bool,
) {
    reject_empty_repo_flag("--repo", repo);
    if !min_jaccard.is_finite() || !(0.05..=1.0).contains(&min_jaccard) {
        eprintln!(
            "error: --min-jaccard must be a finite number in [0.05, 1.0] (got {min_jaccard})"
        );
        std::process::exit(2);
    }
    if limit == 0 || limit > tb_cognition::MAX_DUPLICATE_PAIRS_LIMIT {
        eprintln!(
            "error: --limit must be in 1..={} (got {limit})",
            tb_cognition::MAX_DUPLICATE_PAIRS_LIMIT
        );
        std::process::exit(2);
    }

    let started = Instant::now();
    let mut ipc_args = serde_json::Map::new();
    if let Some(r) = repo {
        ipc_args.insert("repo".into(), serde_json::json!(r));
    }
    ipc_args.insert("min_jaccard".into(), serde_json::json!(min_jaccard));
    ipc_args.insert("limit".into(), serde_json::json!(limit));

    let load_in_process = || {
        let (store, snap) = match tb_fs_git::load_snapshot(path) {
            Ok(pair) => pair,
            Err(err) => {
                eprintln!("error loading workspace: {err}");
                std::process::exit(1);
            }
        };
        if let Some(r) = repo
            && !snap.members.contains_key(r)
        {
            eprintln!("error: unknown --repo '{r}'");
            std::process::exit(2);
        }
        let app = App::new(store, snap);
        match app.find_duplicates(repo, min_jaccard, limit) {
            Ok((rep, _)) => rep,
            Err(err) => {
                eprintln!("error finding duplicates: {err}");
                std::process::exit(1);
            }
        }
    };

    let report: tb_cognition::DuplicateAuditReport =
        match ipc_cli::call_read_over_ipc(path, in_process, "find_duplicates", &ipc_args) {
            ipc_cli::IpcReadOutcome::ClientError(err) => {
                eprintln!("error: {err}");
                std::process::exit(2);
            }
            ipc_cli::IpcReadOutcome::Ok(mut val) => val
                .as_object_mut()
                .and_then(|obj| obj.remove("duplicates"))
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_else(load_in_process),
            ipc_cli::IpcReadOutcome::Fallback => load_in_process(),
        };
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "duplicates": report,
                "elapsed_ms": elapsed_ms,
            }))
            .expect("json serialization")
        );
        return;
    }
    println!(
        "2brain duplicates: {} pair(s) shown (total_above_threshold={} truncated={} notes_indexed={} min_jaccard={:.2} {:.1} ms)",
        report.pairs.len(),
        report.total_pairs_above_threshold,
        report.truncated,
        report.notes_indexed,
        report.min_jaccard,
        elapsed_ms
    );
    for (idx, p) in report.pairs.iter().enumerate() {
        println!(
            "  {:>2}. [{:.3}] {}::{} <-> {}::{}  (shingles={}/{})",
            idx + 1,
            p.jaccard,
            p.a.repo,
            p.a.path,
            p.b.repo,
            p.b.path,
            p.a_shingles,
            p.b_shingles,
        );
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "CLI handler mirrors 2brain blast-radius flags directly"
)]
pub(crate) fn run_blast_radius(
    path: &std::path::Path,
    target_path: &str,
    repo: Option<&str>,
    scope_repo: Option<&str>,
    max_hops: usize,
    limit: usize,
    json_out: bool,
    in_process: bool,
) {
    reject_empty_repo_flag("--repo", repo);
    reject_empty_repo_flag("--scope-repo", scope_repo);
    let started = Instant::now();
    let clamped_limit = limit.clamp(1, 200);
    let mut ipc_args = serde_json::Map::new();
    ipc_args.insert("path".into(), serde_json::json!(target_path));
    if let Some(r) = repo {
        ipc_args.insert("repo".into(), serde_json::json!(r));
    }
    if let Some(sr) = scope_repo {
        ipc_args.insert("scope_repo".into(), serde_json::json!(sr));
    }
    ipc_args.insert("max_hops".into(), serde_json::json!(max_hops));
    ipc_args.insert("limit".into(), serde_json::json!(clamped_limit));

    let load_in_process = || {
        let (_, snap) = match tb_fs_git::load_snapshot(path) {
            Ok(pair) => pair,
            Err(err) => {
                eprintln!("error loading workspace: {err}");
                std::process::exit(1);
            }
        };
        let resolved_repo = match repo {
            Some(r) => r.to_owned(),
            None => match snap.members.keys().next() {
                Some(r) => r.clone(),
                None => {
                    eprintln!("error: workspace has no members");
                    std::process::exit(1);
                }
            },
        };
        let target = match tb_contracts::Locator::new(&resolved_repo, target_path) {
            Ok(loc) => loc,
            Err(err) => {
                eprintln!("error: invalid target locator: {err}");
                std::process::exit(2);
            }
        };
        let (broken_refs, ambiguous_stems, _) =
            tb_app::snapshot_link_health_counts(&snap, scope_repo);
        tb_cognition::compute_blast_radius(
            &snap.graph,
            &target,
            max_hops,
            broken_refs,
            ambiguous_stems,
            scope_repo,
            clamped_limit,
        )
    };

    let report: tb_cognition::BlastRadiusReport =
        match ipc_cli::call_read_over_ipc(path, in_process, "blast_radius", &ipc_args) {
            ipc_cli::IpcReadOutcome::ClientError(err) => {
                eprintln!("error: {err}");
                std::process::exit(2);
            }
            ipc_cli::IpcReadOutcome::Ok(mut val) => val
                .as_object_mut()
                .and_then(|obj| obj.remove("blast_radius"))
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_else(load_in_process),
            ipc_cli::IpcReadOutcome::Fallback => load_in_process(),
        };
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "blast_radius": report,
                "elapsed_ms": elapsed_ms,
            }))
            .expect("json serialization")
        );
        return;
    }
    let presence_note = if report.target_present {
        ""
    } else {
        " (target not found)"
    };
    println!(
        "2brain blast-radius {}::{}{} ({elapsed_ms:.1} ms)",
        report.target.repo, report.target.path, presence_note
    );
    println!(
        "  risk         {:?} (lower_bound={}, requires_risk_ack={}, fan_in={}, transitive={}, total={})",
        report.risk_level,
        report.lower_bound,
        report.requires_risk_ack,
        report.fan_in,
        report.transitive_dependents,
        report.total_affected,
    );
    if !report.epistemic_caveats.is_empty() {
        println!("  caveats      {}", report.epistemic_caveats.join(", "));
    }
    for d in &report.dependents {
        println!(
            "    hop={} {:?} {}::{}",
            d.hop, d.edge_kind, d.locator.repo, d.locator.path
        );
    }
}

pub(crate) fn run_diff(
    path: &std::path::Path,
    from_ref: &str,
    to_ref: Option<&str>,
    limit: usize,
    json_out: bool,
) {
    let started = Instant::now();
    let before = match tb_fs_git::load_snapshot_at_git_ref(path, from_ref) {
        Ok(snap) => snap,
        Err(err) => {
            eprintln!("error loading baseline git ref '{from_ref}': {err}");
            std::process::exit(1);
        }
    };
    let after = match to_ref {
        Some(r) => match tb_fs_git::load_snapshot_at_git_ref(path, r) {
            Ok(snap) => snap,
            Err(err) => {
                eprintln!("error loading target git ref '{r}': {err}");
                std::process::exit(1);
            }
        },
        None => match tb_fs_git::load_snapshot(path) {
            Ok((_, snap)) => snap,
            Err(err) => {
                eprintln!("error loading working workspace: {err}");
                std::process::exit(1);
            }
        },
    };
    let before_meta = tb_app::snapshot_node_meta(&before);
    let after_meta = tb_app::snapshot_node_meta(&after);
    let diff = tb_cognition::diff_snapshots(
        &before.graph,
        &before_meta,
        &after.graph,
        &after_meta,
        limit,
    );
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "diff": diff,
                "from_ref": from_ref,
                "to_ref": to_ref.unwrap_or("WORKTREE"),
                "elapsed_ms": elapsed_ms,
            }))
            .expect("json serialization")
        );
        return;
    }
    println!(
        "2brain diff {} -> {} ({elapsed_ms:.1} ms)",
        from_ref,
        to_ref.unwrap_or("WORKING_TREE")
    );
    println!(
        "  nodes        +{} -{} ~{} (total {} -> {})",
        diff.added_nodes_count,
        diff.removed_nodes_count,
        diff.modified_nodes_count,
        diff.topology_delta.nodes_before,
        diff.topology_delta.nodes_after,
    );
    println!(
        "  edges        +{} -{} (total {} -> {}, delta_Q={:+.4}, delta_bridges={:+})",
        diff.added_edges_count,
        diff.removed_edges_count,
        diff.topology_delta.edges_before,
        diff.topology_delta.edges_after,
        diff.topology_delta.delta_modularity,
        diff.topology_delta.delta_bridges,
    );
    println!(
        "  decay        candidates={} durable_protected={}",
        diff.decay_candidates.len(),
        diff.durable_protected_count
    );
    for d in &diff.decay_candidates {
        println!(
            "    {} (durable={}): {}",
            d.locator.path, d.durable_kind, d.reason
        );
    }
    println!("  top_movers (betweenness):");
    for m in &diff.top_movers {
        println!(
            "    {} [{}] bc {:.4} -> {:.4} ({:+.4})",
            m.locator.path, m.role, m.bc_before, m.bc_after, m.delta_bc
        );
    }
}

pub(crate) fn run_check(
    path: &std::path::Path,
    audit_descriptions: bool,
    limit: usize,
    as_json: bool,
) {
    let started = Instant::now();
    let report_limit = if audit_descriptions { limit } else { 0 };
    let (summary, desc_report) =
        match tb_fs_git::check_workspace_with_descriptions(path, report_limit) {
            Ok(pair) => pair,
            Err(err) => {
                eprintln!("error: {err}");
                std::process::exit(1);
            }
        };
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;

    if as_json {
        let payload = serde_json::json!({
            "repo": summary.repo_name,
            "elapsed_ms": elapsed_ms,
            "corpus": {
                "markdown_files": summary.markdown_files,
                "types_loaded": summary.types_loaded,
            },
            "diagnostics": {
                "schema": summary.schema_diagnostics,
                "broken_links": summary.broken_links,
                "ambiguous_links": summary.ambiguous_links,
                "unresolved_qualified_links": summary.unresolved_qualified_links,
                "utf8_errors": summary.utf8_errors,
                "symlink_refusals": summary.symlink_refusals,
            },
            "graph_shape": summary.shape,
            "graph_health": summary.health,
            "descriptions": desc_report,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).expect("json serialization")
        );
        return;
    }

    println!(
        "2brain check '{}' ({:.1} ms)",
        summary.repo_name, elapsed_ms
    );
    println!(
        "  corpus       {} markdown files, {} types loaded",
        summary.markdown_files, summary.types_loaded
    );
    println!(
        "  diagnostics  {} schema, {} unresolved local links, {} ambiguous links, {} unresolved qualified links, {} utf8 errors, {} symlink refusals",
        summary.schema_diagnostics,
        summary.broken_links,
        summary.ambiguous_links,
        summary.unresolved_qualified_links,
        summary.utf8_errors,
        summary.symlink_refusals
    );
    println!(
        "  graph_shape  nodes={} edges={} (structural={} navigational={}) components={} largest={} isolated={} density={:.2}",
        summary.shape.node_count,
        summary.shape.edge_count,
        summary.shape.edges_structural,
        summary.shape.edges_navigational,
        summary.shape.components,
        summary.shape.largest_component,
        summary.shape.isolated,
        summary.shape.density
    );
    println!(
        "  graph_health cycles={} dead_ends={} sources={} bridges={} articulation_points={} triangles={} transitivity={:.4}",
        summary.health.directed_cycles,
        summary.health.dead_ends,
        summary.health.sources,
        summary.health.bridges.len(),
        summary.health.articulation_points.len(),
        summary.health.triangles,
        summary.health.transitivity
    );
    println!(
        "  descriptions total={} ok={} missing={} weak={} stale={}",
        desc_report.summary.total,
        desc_report.summary.ok,
        desc_report.summary.missing,
        desc_report.summary.weak,
        desc_report.summary.stale
    );
    if audit_descriptions {
        for finding in &desc_report.findings {
            let kind = match finding.kind {
                tb_app::ingest::DescriptionIssueKind::Missing => "missing",
                tb_app::ingest::DescriptionIssueKind::Weak => "weak",
                tb_app::ingest::DescriptionIssueKind::Stale => "stale",
            };
            match &finding.description {
                Some(d) => println!("    [{kind}] {} ({d})", finding.locator.path),
                None => println!("    [{kind}] {}", finding.locator.path),
            }
        }
    }
}

pub(crate) struct ActualizeCliArgs<'a> {
    pub(crate) path: &'a std::path::Path,
    pub(crate) repo: Option<&'a str>,
    pub(crate) as_of: Option<&'a str>,
    pub(crate) from_ref: Option<&'a str>,
    pub(crate) limit: usize,
    pub(crate) max_cascade_hops: usize,
    pub(crate) json_out: bool,
    pub(crate) in_process: bool,
}

pub(crate) fn run_actualize(args: ActualizeCliArgs<'_>) {
    reject_empty_repo_flag("--repo", args.repo);
    if !(1..=200).contains(&args.limit) {
        eprintln!(
            "error: invalid '--limit' ({}): expected 1..=200",
            args.limit
        );
        std::process::exit(2);
    }
    if args.max_cascade_hops > 4 {
        eprintln!(
            "error: invalid '--max-cascade-hops' ({}): expected 0..=4",
            args.max_cascade_hops
        );
        std::process::exit(2);
    }
    let started = Instant::now();
    let clamped_limit = args.limit;
    let clamped_hops = args.max_cascade_hops;
    let mut ipc_args = serde_json::Map::new();
    if let Some(r) = args.repo {
        ipc_args.insert("repo".into(), serde_json::json!(r));
    }
    if let Some(d) = args.as_of {
        ipc_args.insert("as_of".into(), serde_json::json!(d));
    }
    if let Some(fr) = args.from_ref {
        ipc_args.insert("from_ref".into(), serde_json::json!(fr));
    }
    ipc_args.insert("limit".into(), serde_json::json!(clamped_limit));
    ipc_args.insert("max_cascade_hops".into(), serde_json::json!(clamped_hops));

    let report: tb_cognition::ActualizationQueueReport = match ipc_cli::call_read_over_ipc(
        args.path,
        args.in_process,
        "actualization_queue",
        &ipc_args,
    ) {
        ipc_cli::IpcReadOutcome::ClientError(err) => {
            eprintln!("error: {err}");
            std::process::exit(2);
        }
        ipc_cli::IpcReadOutcome::Ok(mut val) => val
            .as_object_mut()
            .and_then(|obj| obj.remove("actualization"))
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_else(|| run_actualize_in_process(&args, clamped_limit, clamped_hops)),
        ipc_cli::IpcReadOutcome::Fallback => {
            run_actualize_in_process(&args, clamped_limit, clamped_hops)
        }
    };
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    if args.json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "actualization": report,
                "elapsed_ms": elapsed_ms,
            }))
            .expect("json serialization")
        );
        return;
    }
    print_actualize_human(&report, elapsed_ms);
}

fn run_actualize_in_process(
    args: &ActualizeCliArgs<'_>,
    limit: usize,
    max_cascade_hops: usize,
) -> tb_cognition::ActualizationQueueReport {
    let (store, snap) = match tb_fs_git::load_snapshot(args.path) {
        Ok(pair) => pair,
        Err(err) => {
            eprintln!("error loading workspace '{}': {err}", args.path.display());
            std::process::exit(1);
        }
    };
    let fb_store = std::sync::Arc::new(tb_journal::FileFeedbackStore::for_workspace(args.path));
    let app = App::new(store, snap)
        .with_feedback_store(fb_store)
        .unwrap_or_else(|err| {
            eprintln!("error loading feedback store: {err}");
            std::process::exit(1);
        });
    match app.actualization_queue(tb_app::ActualizationOptions {
        repo_filter: args.repo,
        as_of: args.as_of,
        from_ref: args.from_ref,
        limit,
        max_cascade_hops,
    }) {
        Ok((rep, _)) => rep,
        Err(err @ (tb_app::AppError::InvalidArguments(_) | tb_app::AppError::NotFound(_))) => {
            eprintln!("error: {err}");
            std::process::exit(2);
        }
        Err(err) => {
            eprintln!("error building actualization queue: {err}");
            std::process::exit(1);
        }
    }
}

fn print_actualize_human(report: &tb_cognition::ActualizationQueueReport, elapsed_ms: f64) {
    let s = &report.summary;
    println!(
        "2brain actualize items={} safe_auto={} quarantined={} cascades={} durable_protected={} ({elapsed_ms:.1} ms)",
        s.total_items, s.safe_auto_apply, s.quarantined, s.cascade_invalidated, s.durable_protected
    );
    for item in &report.items {
        println!(
            "  [p={}] {}::{} action={:?} safe={} reasons={}",
            item.priority,
            item.locator.repo,
            item.locator.path,
            item.recommended_action,
            item.safe_for_auto_apply,
            item.reasons.len()
        );
    }
}
