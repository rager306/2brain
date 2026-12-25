#![cfg(feature = "research")]
//! End-to-end CLI tests for feature-gated `2brain research` (`ADR-0014` Wave 46):
//! 1. Local-recall short-circuit (`external_ops == 0`, `stopped_reason == "local_sufficient"`).
//! 2. 3-branch fixture fan-out with straggler cutoff (`incomplete_branches == 1`, `verdict == "unknown"`).
//! 3. Mirrored duplicate + refuting evidence (`verdict == "conflicted"`, `## Unresolved & Conflicting Evidence`).
//! 4. Two-layer DLP blocking Tier-1 secret / private terms + SSRF refusal on loopback `--search-endpoint`.
//! 5. Staged dry-run (`Git` tree untouched, `procedure.json` with `required_grants: ["mutations"]`)
//!    followed by rehearsed `--apply --emit-episodes <jsonl>` (`RunReceipt`, rollback tag `pre-research-*`,
//!    `EpisodeObservation` JSONL) and fail-closed exit `2` on dirty worktree or `dependency` repo.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::{Value, json};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_2brain")
}

fn run_raw(args: &[&str]) -> Output {
    Command::new(bin())
        .args(args)
        .output()
        .expect("spawn 2brain")
}

fn run_json(args: &[&str]) -> Value {
    let out = run_raw(args);
    assert!(
        out.status.success(),
        "2brain {:?} failed ({:?}):\nstdout:\n{}\nstderr:\n{}",
        args,
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "invalid JSON from 2brain {:?}: {e}\nstdout:\n{}",
            args,
            String::from_utf8_lossy(&out.stdout)
        )
    })
}

fn init_research_workspace(root: &Path) {
    fs::create_dir_all(root.join("vault/notes")).expect("create vault/notes");
    fs::create_dir_all(root.join("vault/private")).expect("create vault/private");
    fs::create_dir_all(root.join("dep-repo")).expect("create dep-repo");
    fs::write(
        root.join("workspace.yaml"),
        concat!(
            "members:\n",
            "  - name: vault\n",
            "    path: vault\n",
            "    role: own\n",
            "  - name: ext-dep\n",
            "    path: dep-repo\n",
            "    role: dependency\n",
        ),
    )
    .expect("write workspace.yaml");
    fs::write(
        root.join("vault/index.md"),
        "---\ndescription: Vault entry index.\n---\n# Index\nSee [[notes/local-graph-engine]].\n",
    )
    .expect("write vault/index.md");
    fs::write(
        root.join("vault/notes/local-graph-engine.md"),
        concat!(
            "---\n",
            "description: Local verified notes on pure Rust CSR graph engines.\n",
            "---\n\n",
            "# Local Graph Engine\n\n",
            "Our engine uses compressed sparse row storage, is miri clean, ",
            "and maintains deterministic ordering across reloads.\n",
        ),
    )
    .expect("write local-graph-engine.md");
    fs::write(
        root.join("vault/private/secret-codename.md"),
        concat!(
            "---\n",
            "description: Private internal roadmap note.\n",
            "---\n\n",
            "# Private\n\n",
            "Internal project codename_obsidian_999 must never leave local vault.\n",
        ),
    )
    .expect("write secret-codename.md");
    fs::write(
        root.join("dep-repo/readme.md"),
        "---\ndescription: Read-only dependency note.\n---\n# Dep\nReadonly dependency.\n",
    )
    .expect("write dep-repo/readme.md");
    fs::write(root.join(".gitignore"), ".2brain/\n").expect("write .gitignore");

    for git_args in [
        vec!["init", "-q"],
        vec!["config", "user.email", "test@2brain.local"],
        vec!["config", "user.name", "Test"],
        vec!["add", "."],
        vec!["commit", "-q", "-m", "initial"],
    ] {
        let st = Command::new("git")
            .current_dir(root)
            .args(&git_args)
            .status()
            .expect("run git");
        assert!(st.success(), "git {:?} failed", git_args);
    }
}

fn write_criteria_file(path: &Path, topic: &str, terms: [(&str, Option<&str>); 3]) {
    let criteria: Vec<Value> = terms
        .iter()
        .enumerate()
        .map(|(i, (req, excl))| {
            let id = format!("c{}", i + 1);
            let mut atoms = vec![json!({
                "id": format!("{id}-req"),
                "text": req,
                "effect": "require"
            })];
            if let Some(ex) = excl {
                atoms.push(json!({
                    "id": format!("{id}-excl"),
                    "text": ex,
                    "effect": "exclude"
                }));
            }
            json!({
                "id": id,
                "title": format!("Criterion {}", i + 1),
                "criterion": {
                    "id": format!("c{}", i + 1),
                    "revision": "v1",
                    "alternatives": [{ "id": "main", "atoms": atoms }]
                },
                "search_hints": [req]
            })
        })
        .collect();
    let payload = json!({
        "task_id": "wave46-e2e",
        "topic": topic,
        "scope": "e2e-test",
        "criteria": criteria,
        "alpha": 0.05,
        "budget": {
            "max_depth": 2,
            "max_breadth": 3,
            "per_branch_ops": 8,
            "wall_clock_ms": 30000,
            "straggler_cutoff_ms": 10000
        }
    });
    fs::write(
        path,
        serde_json::to_vec_pretty(&payload).expect("serialize criteria"),
    )
    .expect("write criteria file");
}

#[test]
fn local_recall_short_circuits_with_zero_external_ops() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    init_research_workspace(&ws);
    let crit_path = tmp.path().join("criteria.json");
    write_criteria_file(
        &crit_path,
        "compressed sparse row graph engine",
        [
            ("compressed sparse row", None),
            ("miri clean", None),
            ("deterministic ordering", None),
        ],
    );

    let out = run_json(&[
        "research",
        ws.to_str().unwrap(),
        "--repo",
        "vault",
        "--criteria",
        crit_path.to_str().unwrap(),
        "--local-only",
        "--json",
    ]);
    assert_eq!(out["verdict"], "local_sufficient");
    assert_eq!(out["stopped_reason"], "local_sufficient");
    assert_eq!(out["external_ops"], 0);
    assert_eq!(out["refinement_passes"], 0);
    assert_eq!(out["applied"], false);
}

#[test]
fn three_branch_fixture_fanout_with_straggler_cutoff_yields_unknown() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    init_research_workspace(&ws);
    let crit_path = tmp.path().join("criteria.json");
    write_criteria_file(
        &crit_path,
        "quantum_mesh_consensus",
        [
            ("alpha_quorum_proof", None),
            ("beta_latency_bound", None),
            ("gamma_byzantine_fault", None),
        ],
    );
    let fix_path = tmp.path().join("fixtures.json");
    let fixtures = json!({
        "search_by_substring": {
            "alpha_quorum_proof": [{
                "url": "https://example.org/alpha",
                "title": "Alpha Quorum",
                "snippet": "alpha proof"
            }],
            "beta_latency_bound": [{
                "url": "https://example.org/beta",
                "title": "Beta Latency",
                "snippet": "beta bound"
            }],
            "gamma_byzantine_fault": [{
                "url": "https://example.org/slow-gamma",
                "title": "Slow Gamma",
                "snippet": "slow page"
            }]
        },
        "pages": {
            "https://example.org/alpha": {
                "body": "Verified alpha_quorum_proof holds under deterministic ordering."
            },
            "https://example.org/beta": {
                "body": "Measured beta_latency_bound under 5ms p99."
            },
            "https://example.org/slow-gamma": {
                "body": "Never reached because straggler times out.",
                "simulate_timeout": true,
                "simulated_latency_ms": 25000
            }
        }
    });
    fs::write(&fix_path, serde_json::to_vec_pretty(&fixtures).unwrap()).unwrap();

    let out = run_json(&[
        "research",
        ws.to_str().unwrap(),
        "--repo",
        "vault",
        "--criteria",
        crit_path.to_str().unwrap(),
        "--fixtures",
        fix_path.to_str().unwrap(),
        "--max-breadth",
        "3",
        "--json",
    ]);
    assert_eq!(out["verdict"], "unknown");
    assert_eq!(out["stopped_reason"], "straggler_cutoff_incomplete");
    assert!(out["incomplete_branches"].as_u64().unwrap() >= 1);
    assert!(out["external_ops"].as_u64().unwrap() >= 3);
}

#[test]
fn mirrored_duplicate_and_refuting_evidence_preserve_conflicts() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    init_research_workspace(&ws);
    let crit_path = tmp.path().join("criteria.json");
    write_criteria_file(
        &crit_path,
        "vector_index_safety",
        [
            ("zero_copy_reader", Some("critical_data_corruption")),
            ("bounded_memory", None),
            ("deterministic_ranking", None),
        ],
    );
    let fix_path = tmp.path().join("fixtures.json");
    let mirrored_body =
        "Benchmark confirms zero_copy_reader with bounded_memory and deterministic_ranking.";
    let fixtures = json!({
        "search_by_substring": {
            "zero_copy_reader": [
                { "url": "https://mirror-a.example.org/paper", "title": "Mirror A", "snippet": "a" },
                { "url": "https://mirror-b.example.org/paper", "title": "Mirror B", "snippet": "b" }
            ],
            "bounded_memory": [
                { "url": "https://refute.example.org/audit", "title": "Counter Audit", "snippet": "refute" }
            ],
            "deterministic_ranking": [
                { "url": "https://mirror-a.example.org/paper", "title": "Mirror A Again", "snippet": "dup" }
            ]
        },
        "pages": {
            "https://mirror-a.example.org/paper": { "body": mirrored_body },
            "https://mirror-b.example.org/paper": { "body": mirrored_body },
            "https://refute.example.org/audit": {
                "body": "Security audit reproduced critical_data_corruption under concurrent writes."
            }
        }
    });
    fs::write(&fix_path, serde_json::to_vec_pretty(&fixtures).unwrap()).unwrap();

    let out = run_json(&[
        "research",
        ws.to_str().unwrap(),
        "--repo",
        "vault",
        "--criteria",
        crit_path.to_str().unwrap(),
        "--fixtures",
        fix_path.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(out["verdict"], "conflicted");
    assert!(out["e_process"]["duplicate_skips"].as_u64().unwrap() >= 1);
    assert!(!out["conflicts"].as_array().unwrap().is_empty());

    let staged = out["staged_files"].as_array().unwrap();
    let synth_path = staged
        .iter()
        .filter_map(Value::as_str)
        .find(|p| p.contains("/knowledge/"))
        .expect("synthesis draft staged");
    let synth_md = fs::read_to_string(synth_path).unwrap();
    assert!(
        synth_md.contains("## Unresolved & Conflicting Evidence"),
        "missing mandatory conflict section in synthesis:\n{synth_md}"
    );
}

#[test]
fn dlp_blocks_secret_queries_and_ssrf_blocks_loopback_endpoint() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    init_research_workspace(&ws);

    // 1. SSRF refusal on loopback HTTP endpoint (exit 2).
    let ssrf_out = run_raw(&[
        "research",
        ws.to_str().unwrap(),
        "--repo",
        "vault",
        "--query",
        "graph indexing",
        "--search-endpoint",
        "http://127.0.0.1:8080/search",
        "--json",
    ]);
    assert_eq!(ssrf_out.status.code(), Some(2));

    // 2. Two-layer DLP blocks Tier-1 secret token in outbound query (exit 2).
    let fix_path = tmp.path().join("empty-fixtures.json");
    fs::write(&fix_path, "{}").unwrap();
    let dlp_out = run_raw(&[
        "research",
        ws.to_str().unwrap(),
        "--repo",
        "vault",
        "--query",
        "leak ghp_1234567890abcdefghijklmnopqrstuvwxyzABCD token",
        "--fixtures",
        fix_path.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(dlp_out.status.code(), Some(2));
}

fn write_apply_test_fixtures(crit_path: &Path, fix_path: &Path) {
    write_criteria_file(
        crit_path,
        "durable_snapshot_design",
        [
            ("arc_swap_lockfree", None),
            ("cas_write_gate", None),
            ("miri_verified_domain", None),
        ],
    );
    let fixtures = json!({
        "default_hits": [{
            "url": "https://docs.example.org/architecture",
            "title": "Architecture Spec",
            "snippet": "lockfree snapshot"
        }],
        "pages": {
            "https://docs.example.org/architecture": {
                "body": "Uses arc_swap_lockfree snapshots, cas_write_gate verification, and miri_verified_domain crates."
            }
        }
    });
    fs::write(
        fix_path,
        serde_json::to_vec_pretty(&fixtures).expect("serialize fixtures"),
    )
    .expect("write fixtures file");
}

fn assert_receipt_and_dirty_rejection(
    ws: &Path,
    crit_path: &Path,
    fix_path: &Path,
    (receipt_sha, episodes_path): (&str, &Path),
) {
    let ws_s = ws.to_str().expect("ws utf8");
    let crit_s = crit_path.to_str().expect("crit utf8");
    let fix_s = fix_path.to_str().expect("fix utf8");
    let hist = run_json(&["procedure", "history", ws_s, "--json"]);
    let receipts = hist["receipts"].as_array().expect("receipts array");
    assert!(
        receipts
            .iter()
            .any(|r| r["receipt_sha256"].as_str() == Some(receipt_sha)),
        "expected RunReceipt {receipt_sha} in procedure history: {hist}"
    );
    let ep_raw = fs::read_to_string(episodes_path).expect("read episodes file");
    let ep_line: Value = serde_json::from_str(ep_raw.trim()).expect("parse episode json");
    assert_eq!(ep_line["task_id"], "wave46-e2e");
    assert_eq!(ep_line["critical_violation"], false);

    fs::write(ws.join("vault/notes/uncommitted-dirty.md"), "# Dirty\n").expect("write dirty note");
    let dirty_out = run_raw(&[
        "research",
        ws_s,
        "--repo",
        "vault",
        "--criteria",
        crit_s,
        "--fixtures",
        fix_s,
        "--slug",
        "second-run",
        "--apply",
        "--json",
    ]);
    assert_eq!(dirty_out.status.code(), Some(2));
}

fn assert_dry_run_and_dep_rejected(ws: &Path, crit_path: &Path, fix_path: &Path) {
    let ws_s = ws.to_str().expect("ws utf8");
    let crit_s = crit_path.to_str().expect("crit utf8");
    let fix_s = fix_path.to_str().expect("fix utf8");
    let dep_out = run_raw(&[
        "research",
        ws_s,
        "--repo",
        "ext-dep",
        "--criteria",
        crit_s,
        "--fixtures",
        fix_s,
        "--json",
    ]);
    assert_eq!(dep_out.status.code(), Some(2));

    let dry = run_json(&[
        "research",
        ws_s,
        "--repo",
        "vault",
        "--criteria",
        crit_s,
        "--fixtures",
        fix_s,
        "--slug",
        "durable-snapshot-study",
        "--json",
    ]);
    assert_eq!(dry["applied"], false);
    assert!(
        dry["stage_dir"]
            .as_str()
            .expect("stage_dir string")
            .contains(".2brain/research-stage")
    );
    let proc_path = Path::new(
        dry["procedure_path"]
            .as_str()
            .expect("procedure_path string"),
    );
    let proc_json: Value =
        serde_json::from_str(&fs::read_to_string(proc_path).expect("read procedure file"))
            .expect("parse procedure json");
    assert_eq!(proc_json["required_grants"], json!(["mutations"]));
    assert!(
        !ws.join("vault/knowledge/durable-snapshot-study.md")
            .exists()
    );
}

#[test]
fn staged_dry_run_then_rehearsed_apply_emits_receipt_and_episodes_and_fails_closed_when_dirty() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    init_research_workspace(&ws);
    let crit_path = tmp.path().join("criteria.json");
    let fix_path = tmp.path().join("fixtures.json");
    write_apply_test_fixtures(&crit_path, &fix_path);
    assert_dry_run_and_dep_rejected(&ws, &crit_path, &fix_path);

    let episodes_path = tmp.path().join("episodes.jsonl");
    let applied = run_json(&[
        "research",
        ws.to_str().unwrap(),
        "--repo",
        "vault",
        "--criteria",
        crit_path.to_str().unwrap(),
        "--fixtures",
        fix_path.to_str().unwrap(),
        "--slug",
        "durable-snapshot-study",
        "--apply",
        "--emit-episodes",
        episodes_path.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(applied["applied"], true);
    assert_eq!(applied["postconditions_verified"], true);
    assert!(
        applied["rollback_tag"]
            .as_str()
            .unwrap()
            .starts_with("pre-research-")
    );
    assert!(
        ws.join("vault/knowledge/durable-snapshot-study.md")
            .is_file()
    );
    let receipt_sha = applied["run_receipt_sha256"].as_str().unwrap();
    assert_eq!(receipt_sha.len(), 64);

    assert_receipt_and_dirty_rejection(&ws, &crit_path, &fix_path, (receipt_sha, &episodes_path));
}
