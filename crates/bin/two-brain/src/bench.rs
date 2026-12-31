//! Read-only workspace benchmark & performance profiling subcommand (`2brain bench`).
//!
//! Measures cold load, single-file incremental refresh (both real modified-note rebuild and
//! unchanged watcher fast-path without mutating disk), BM25 search, bilingual literal grep,
//! cognitive topology/gaps/contradictions/fragility, Git diff graph, and resident memory
//! footprint (`VmRSS`/`VmHWM` on Linux).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use serde_json::{Value, json};
use tb_app::{App, VaultSnapshot};
use tb_contracts::{Locator, RevisionDigest};

#[derive(Debug, Clone)]
struct TimingStats {
    median_ms: f64,
    min_ms: f64,
    max_ms: f64,
}

struct IncrementalBenchStats {
    modified: TimingStats,
    noop: TimingStats,
}

struct BenchReport {
    workspace: String,
    iterations: usize,
    file_count: usize,
    node_count: usize,
    edge_count: usize,
    type_count: usize,
    diag_count: usize,
    sample_query: String,
    sample_non_ascii_query: Option<String>,
    cold_load_ms: f64,
    incremental: Option<IncrementalBenchStats>,
    search: TimingStats,
    grep_ascii: TimingStats,
    grep_non_ascii: Option<TimingStats>,
    orient_cold_ms: f64,
    orient_cached: TimingStats,
    topology_ms: f64,
    gaps_ms: f64,
    contradictions_ms: f64,
    fragility_ms: f64,
    diff_ms: Option<(&'static str, f64)>,
    rss_kib: Option<u64>,
    hwm_kib: Option<u64>,
}

fn measure_n<F: FnMut()>(iterations: usize, mut f: F) -> TimingStats {
    let n = iterations.max(1);
    let mut samples = Vec::with_capacity(n);
    for _ in 0..n {
        let t0 = Instant::now();
        f();
        samples.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    samples.sort_by(|a, b| a.total_cmp(b));
    TimingStats {
        median_ms: samples[samples.len() / 2],
        min_ms: samples[0],
        max_ms: samples[samples.len() - 1],
    }
}

fn pick_sample_queries(snap: &VaultSnapshot) -> (String, Option<String>) {
    let ascii = snap
        .files
        .values()
        .find_map(|f| {
            f.body()
                .split(|c: char| !c.is_alphanumeric())
                .find(|w| w.len() >= 5 && w.is_ascii())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "index".to_owned());
    let non_ascii = snap.files.values().find_map(|f| {
        f.body()
            .split(|c: char| !c.is_alphanumeric())
            .find(|w| !w.is_ascii() && w.chars().count() >= 5)
            .map(str::to_owned)
    });
    (ascii, non_ascii)
}

/// Clone `base` and perturb `probe_loc`'s digest in memory so `refresh_snapshot_incremental`
/// executes a genuine single-file parse + BM25 + graph + recall rebuild without mutating disk.
fn build_modified_probe_snapshot(base: &VaultSnapshot, probe_loc: &Locator) -> VaultSnapshot {
    let mut modified = base.clone();
    if let Some(existing) = modified.files.get(probe_loc) {
        let mut stale = (**existing).clone();
        stale.sha256 = RevisionDigest::of_bytes(b"__2brain_bench_stale_probe__");
        modified.files.insert(probe_loc.clone(), Arc::new(stale));
    }
    modified
}

fn find_probe_file(
    store: &tb_fs_git::FsWorkspaceStore,
    base_snap: &VaultSnapshot,
) -> Option<(Locator, PathBuf)> {
    base_snap.files.keys().next().and_then(|loc| {
        let member_rel = base_snap
            .member_paths_for(&loc.repo)
            .note_rel_to_member_rel(&loc.path);
        store
            .member_root(&loc.repo)
            .map(|root| (loc.clone(), root.join(member_rel)))
    })
}

fn measure_incremental_probes(
    canonical: &Path,
    app: &App<tb_fs_git::FsWorkspaceStore>,
    base_snap: &VaultSnapshot,
    iters: usize,
) -> Option<IncrementalBenchStats> {
    let (probe_loc, probe_abs) = find_probe_file(app.store(), base_snap)?;
    let stale_snap = build_modified_probe_snapshot(base_snap, &probe_loc);
    let mut gen_cursor = base_snap.generation;
    let modified = measure_n(iters, || {
        gen_cursor = gen_cursor.next();
        let _ = tb_fs_git::refresh_snapshot_incremental(
            canonical,
            &stale_snap,
            std::slice::from_ref(&probe_abs),
            gen_cursor,
        );
    });
    let noop = measure_n(iters, || {
        gen_cursor = gen_cursor.next();
        let _ = app.store().refresh_for_watcher_detailed(
            base_snap,
            std::slice::from_ref(&probe_abs),
            false,
            gen_cursor,
        );
    });
    Some(IncrementalBenchStats { modified, noop })
}

fn measure_diff_graph(canonical: &Path, base_snap: &VaultSnapshot) -> Option<(&'static str, f64)> {
    let after_meta = tb_app::snapshot_node_meta(base_snap);
    ["HEAD~5", "HEAD~1"].into_iter().find_map(|git_ref| {
        let t0 = Instant::now();
        let old = tb_fs_git::load_snapshot_at_git_ref(canonical, git_ref).ok()?;
        let before_meta = tb_app::snapshot_node_meta(&old);
        let _ = tb_cognition::diff_snapshots(
            &old.graph,
            &before_meta,
            &base_snap.graph,
            &after_meta,
            10,
        );
        Some((git_ref, t0.elapsed().as_secs_f64() * 1000.0))
    })
}

#[cfg(target_os = "linux")]
fn read_proc_memory_kib() -> (Option<u64>, Option<u64>) {
    let Ok(status) = std::fs::read_to_string("/proc/self/status") else {
        return (None, None);
    };
    let mut rss = None;
    let mut hwm = None;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            rss = rest.split_whitespace().next().and_then(|s| s.parse().ok());
        } else if let Some(rest) = line.strip_prefix("VmHWM:") {
            hwm = rest.split_whitespace().next().and_then(|s| s.parse().ok());
        }
    }
    (rss, hwm)
}

#[cfg(not(target_os = "linux"))]
fn read_proc_memory_kib() -> (Option<u64>, Option<u64>) {
    (None, None)
}

fn build_bench_json(r: &BenchReport) -> Value {
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "workspace": r.workspace,
        "iterations": r.iterations,
        "counts": {
            "files": r.file_count,
            "nodes": r.node_count,
            "edges": r.edge_count,
            "types": r.type_count,
            "diagnostics": r.diag_count,
        },
        "timings_ms": {
            "cold_load": r.cold_load_ms,
            "incremental_reload_median": r.incremental.as_ref().map(|s| s.modified.median_ms),
            "incremental_reload_min": r.incremental.as_ref().map(|s| s.modified.min_ms),
            "incremental_reload_max": r.incremental.as_ref().map(|s| s.modified.max_ms),
            "incremental_noop_median": r.incremental.as_ref().map(|s| s.noop.median_ms),
            "search_median": r.search.median_ms,
            "grep_ascii_median": r.grep_ascii.median_ms,
            "grep_non_ascii_median": r.grep_non_ascii.as_ref().map(|s| s.median_ms),
            "orient_cold": r.orient_cold_ms,
            "orient_cached_median": r.orient_cached.median_ms,
            "analyze_topology": r.topology_ms,
            "detect_gaps": r.gaps_ms,
            "audit_contradictions": r.contradictions_ms,
            "fragility_report": r.fragility_ms,
            "diff_graph": r.diff_ms.map(|(from_ref, ms)| json!({ "from_ref": from_ref, "ms": ms })),
        },
        "memory_kib": {
            "vm_rss": r.rss_kib,
            "vm_hwm": r.hwm_kib,
        }
    })
}

fn print_bench_text(r: &BenchReport) {
    println!(
        "2brain bench {} (files={}, nodes={}, edges={}, types={}, diagnostics={})",
        env!("CARGO_PKG_VERSION"),
        r.file_count,
        r.node_count,
        r.edge_count,
        r.type_count,
        r.diag_count
    );
    println!("  cold_load            {:>8.2} ms", r.cold_load_ms);
    if let Some(inc) = &r.incremental {
        let speedup = if inc.modified.median_ms > 0.0 {
            r.cold_load_ms / inc.modified.median_ms
        } else {
            0.0
        };
        println!(
            "  incremental_reload   {:>8.2} ms  (min={:.2}, max={:.2}, {:.1}x vs cold; noop={:.2} ms)",
            inc.modified.median_ms,
            inc.modified.min_ms,
            inc.modified.max_ms,
            speedup,
            inc.noop.median_ms
        );
    }
    println!(
        "  bm25_search          {:>8.2} ms  (query='{}', min={:.2}, max={:.2})",
        r.search.median_ms, r.sample_query, r.search.min_ms, r.search.max_ms
    );
    println!(
        "  grep_ascii           {:>8.2} ms  (query='{}', min={:.2}, max={:.2})",
        r.grep_ascii.median_ms, r.sample_query, r.grep_ascii.min_ms, r.grep_ascii.max_ms
    );
    if let (Some(q), Some(stats)) = (
        r.sample_non_ascii_query.as_deref(),
        r.grep_non_ascii.as_ref(),
    ) {
        println!(
            "  grep_non_ascii       {:>8.2} ms  (query='{}', min={:.2}, max={:.2})",
            stats.median_ms, q, stats.min_ms, stats.max_ms
        );
    }
    println!(
        "  orient (cold/cached) {:>8.2} ms / {:.3} ms",
        r.orient_cold_ms, r.orient_cached.median_ms
    );
    println!("  analyze_topology     {:>8.2} ms", r.topology_ms);
    println!("  detect_gaps          {:>8.2} ms", r.gaps_ms);
    println!("  audit_contradictions {:>8.2} ms", r.contradictions_ms);
    println!("  fragility_report     {:>8.2} ms", r.fragility_ms);
    if let Some((git_ref, ms)) = r.diff_ms {
        println!("  diff_graph ({git_ref})  {:>8.2} ms", ms);
    }
    if let (Some(rss), Some(hwm)) = (r.rss_kib, r.hwm_kib) {
        println!(
            "  memory               VmRSS={:.1} MiB, VmHWM={:.1} MiB",
            rss as f64 / 1024.0,
            hwm as f64 / 1024.0
        );
    }
}

pub fn run_bench(path: &Path, iterations: usize, as_json: bool) {
    let iters = iterations.clamp(1, 50);
    let canonical = match std::fs::canonicalize(path) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("error resolving workspace '{}': {err}", path.display());
            std::process::exit(1);
        }
    };

    let cold_t0 = Instant::now();
    let (store, snap) = match tb_fs_git::load_snapshot(&canonical) {
        Ok(pair) => pair,
        Err(err) => {
            eprintln!("error loading workspace '{}': {err}", canonical.display());
            std::process::exit(1);
        }
    };
    let cold_load_ms = cold_t0.elapsed().as_secs_f64() * 1000.0;
    let (file_count, node_count, edge_count, diag_count) = (
        snap.files.len(),
        snap.graph.node_count(),
        snap.graph.edge_count(),
        snap.diagnostics.len(),
    );
    let (sample_query, sample_non_ascii_query) = pick_sample_queries(&snap);

    let app = Arc::new(App::new(store, snap));
    let type_count = app
        .types(None)
        .get("types")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let base_snap = app.snapshot();

    let incremental = measure_incremental_probes(&canonical, &app, &base_snap, iters);
    let search = measure_n(iters.saturating_mul(4).min(40), || {
        let _ = app.search(&sample_query, None, false, None, 0, 10);
    });
    let grep_ascii = measure_n(iters, || {
        let _ = app.grep(&sample_query, None, false, 20, 0);
    });
    let grep_non_ascii = sample_non_ascii_query.as_deref().map(|q| {
        measure_n(iters, || {
            let _ = app.grep(q, None, false, 20, 0);
        })
    });

    let empty_suppressed = HashSet::new();
    let orient_cold_t0 = Instant::now();
    let _ = app.orient(&empty_suppressed);
    let orient_cold_ms = orient_cold_t0.elapsed().as_secs_f64() * 1000.0;
    let orient_cached = measure_n(iters.saturating_mul(4).min(40), || {
        let _ = app.orient(&empty_suppressed);
    });

    let topology_ms = measure_n(1, || {
        let _ = app.analyze_topology(5, 10);
    })
    .median_ms;
    let gaps_ms = measure_n(1, || {
        let _ = app.detect_gaps(&empty_suppressed, 10);
    })
    .median_ms;
    let contradictions_ms = measure_n(1, || {
        let _ = app.audit_contradictions(None, 25);
    })
    .median_ms;
    let fragility_ms = measure_n(1, || {
        let _ = app.fragility_report(15);
    })
    .median_ms;
    let diff_ms = measure_diff_graph(&canonical, &base_snap);
    let (rss_kib, hwm_kib) = read_proc_memory_kib();

    let report = BenchReport {
        workspace: canonical.display().to_string(),
        iterations: iters,
        file_count,
        node_count,
        edge_count,
        type_count,
        diag_count,
        sample_query,
        sample_non_ascii_query,
        cold_load_ms,
        incremental,
        search,
        grep_ascii,
        grep_non_ascii,
        orient_cold_ms,
        orient_cached,
        topology_ms,
        gaps_ms,
        contradictions_ms,
        fragility_ms,
        diff_ms,
        rss_kib,
        hwm_kib,
    };

    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&build_bench_json(&report)).expect("json serialization")
        );
    } else {
        print_bench_text(&report);
    }
}
