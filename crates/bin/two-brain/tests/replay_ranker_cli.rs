//! End-to-end CLI contract tests for `2brain experiment replay-ranker` (Wave 14C).

use std::fs;
use std::process::Command;

use serde_json::Value;

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_2brain"))
}

fn setup_workspace(root: &std::path::Path) -> (std::path::PathBuf, String) {
    fs::create_dir_all(root.join(".2brain")).unwrap();
    let repo_yaml = "name: vault\nrole: primary\ndeps: []\n";
    let repo_yaml_path = root.join(".2brain/repo.yaml");
    fs::write(&repo_yaml_path, repo_yaml).unwrap();

    fs::write(
        root.join("alpha.md"),
        "---\ndescription: Alpha caching policy\nkeywords:\n  - merkle\n  - ppr\n---\n\nAlpha notes about merkle cache invalidation.\n",
    )
    .unwrap();
    fs::write(
        root.join("beta.md"),
        "---\ndescription: Beta cache overview\n---\n\nBeta notes about merkle cache overview.\n",
    )
    .unwrap();
    (repo_yaml_path, repo_yaml.to_owned())
}

#[test]
fn replay_ranker_cli_validates_inputs_computes_ratio12_at_k1_and_never_mutates_config() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    fs::create_dir_all(&ws).unwrap();
    let (repo_yaml_path, original_repo_yaml) = setup_workspace(&ws);

    let suite_path = dir.path().join("suite.json");
    fs::write(
        &suite_path,
        r#"{
  "experiment_id": "cli-replay-test",
  "rollback_ref": "git:HEAD",
  "min_tasks": 2,
  "min_families": 2,
  "min_utility_gain": 0.0,
  "max_token_overhead_ratio": 1.5,
  "tasks": [
    {
      "task_id": "t1",
      "family": "cache",
      "query": "merkle cache",
      "expected_paths": ["alpha.md"],
      "forbidden_top1_paths": [],
      "budget_cap_tokens": 2000
    },
    {
      "task_id": "t2",
      "family": "ppr",
      "query": "merkle ppr",
      "expected_paths": ["alpha.md"],
      "forbidden_top1_paths": [],
      "budget_cap_tokens": 2000
    }
  ]
}"#,
    )
    .unwrap();

    let weights_path = dir.path().join("weights.json");
    fs::write(&weights_path, r#"{"keywords": 4.0}"#).unwrap();

    // 1. `--k 1` must still compute `baseline_mean_ratio12` / `candidate_mean_ratio12` from top-2.
    let ok = bin()
        .args([
            "experiment",
            "replay-ranker",
            ws.to_str().unwrap(),
            "--tasks",
            suite_path.to_str().unwrap(),
            "--candidate-weights",
            weights_path.to_str().unwrap(),
            "--k",
            "1",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        ok.status.success(),
        "replay-ranker --k 1 failed: {}",
        String::from_utf8_lossy(&ok.stderr)
    );
    let report: Value = serde_json::from_slice(&ok.stdout).unwrap();
    assert_eq!(report["schema_version"], "2brain.ranker-replay/v1");
    assert_eq!(report["advisory_only"], true);
    assert_eq!(report["auto_applied"], false);
    assert_eq!(report["summary"]["k"], 1);
    assert!(
        report["summary"]["baseline_mean_ratio12"].is_number(),
        "Ratio12 must be populated at --k 1 when 2+ hits exist: {report}"
    );
    assert!(report["summary"]["candidate_mean_ratio12"].is_number());
    assert_eq!(
        fs::read_to_string(&repo_yaml_path).unwrap(),
        original_repo_yaml,
        "replay-ranker must NEVER mutate repo.yaml"
    );

    // 2. Fail-closed CLI validation checks (`--k 0`, invalid `--as-of`, unknown `--repo`, bad weights/freshness).
    let bad_k0 = bin()
        .args([
            "experiment",
            "replay-ranker",
            ws.to_str().unwrap(),
            "--tasks",
            suite_path.to_str().unwrap(),
            "--k",
            "0",
        ])
        .output()
        .unwrap();
    assert_eq!(bad_k0.status.code(), Some(2));

    let bad_date = bin()
        .args([
            "experiment",
            "replay-ranker",
            ws.to_str().unwrap(),
            "--tasks",
            suite_path.to_str().unwrap(),
            "--as-of",
            "2026-99-99",
        ])
        .output()
        .unwrap();
    assert_eq!(bad_date.status.code(), Some(2));

    let bad_repo = bin()
        .args([
            "experiment",
            "replay-ranker",
            ws.to_str().unwrap(),
            "--tasks",
            suite_path.to_str().unwrap(),
            "--repo",
            "nonexistent",
        ])
        .output()
        .unwrap();
    assert_eq!(bad_repo.status.code(), Some(2));

    let bad_weights = dir.path().join("bad_weights.json");
    fs::write(&bad_weights, r#"{"keywords": -2.0}"#).unwrap();
    let bad_w_out = bin()
        .args([
            "experiment",
            "replay-ranker",
            ws.to_str().unwrap(),
            "--tasks",
            suite_path.to_str().unwrap(),
            "--candidate-weights",
            bad_weights.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(bad_w_out.status.code(), Some(2));

    let bad_fresh = dir.path().join("bad_fresh.json");
    fs::write(&bad_fresh, r#"{"min_transient_time_factor": 2.5}"#).unwrap();
    let bad_f_out = bin()
        .args([
            "experiment",
            "replay-ranker",
            ws.to_str().unwrap(),
            "--tasks",
            suite_path.to_str().unwrap(),
            "--candidate-freshness",
            bad_fresh.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(bad_f_out.status.code(), Some(2));
}
