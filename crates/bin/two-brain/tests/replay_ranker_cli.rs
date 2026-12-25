//! End-to-end CLI contract tests for `2brain experiment replay-ranker` (Wave 14C).

use std::fs;
use std::process::Command;

use serde_json::Value;

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_2brain"))
}

fn setup_workspace(root: &std::path::Path) -> (std::path::PathBuf, String) {
    fs::create_dir_all(root.join(".2brain")).expect("create .2brain dir");
    let repo_yaml = "name: vault\nrole: primary\ndeps: []\n";
    let repo_yaml_path = root.join(".2brain/repo.yaml");
    fs::write(&repo_yaml_path, repo_yaml).expect("write repo.yaml");

    fs::write(
        root.join("alpha.md"),
        "---\ndescription: Alpha caching policy\nkeywords:\n  - merkle\n  - ppr\n---\n\nAlpha notes about merkle cache invalidation.\n",
    )
    .expect("write alpha.md");
    fs::write(
        root.join("beta.md"),
        "---\ndescription: Beta cache overview\n---\n\nBeta notes about merkle cache overview.\n",
    )
    .expect("write beta.md");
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

#[test]
fn t9_replay_ranker_cli_synonyms_and_stemming_g5_eval_and_fail_closed_validation() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    fs::create_dir_all(ws.join(".2brain")).unwrap();
    fs::write(
        ws.join(".2brain/repo.yaml"),
        "name: vault\nrole: primary\ndeps: []\n",
    )
    .unwrap();
    fs::write(
        ws.join("sandbox.md"),
        "---\ndescription: Agent sandbox isolation guide\n---\n\n# Sandbox\n\nAgent sandboxing guide for isolated execution.\n",
    )
    .unwrap();
    fs::write(
        ws.join("quantum.md"),
        "---\ndescription: Quantum walk overview\n---\n\n# Quantum Walk\n\nDiscrete quantum walk on graphs converges quadratically.\n",
    )
    .unwrap();
    fs::write(
        ws.join("filler.md"),
        "---\ndescription: General operations overview\n---\n\n# Filler\n\nGeneral operations notes.\n",
    )
    .unwrap();

    let suite_path = dir.path().join("ru-en-suite.json");
    fs::write(
        &suite_path,
        r#"{
  "experiment_id": "cli-synonyms-g5",
  "rollback_ref": "git:HEAD",
  "min_tasks": 2,
  "min_families": 2,
  "min_utility_gain": 0.0,
  "max_token_overhead_ratio": 10.0,
  "tasks": [
    {
      "task_id": "t1",
      "family": "sandbox-ru",
      "query": "изоляция в песочнице",
      "expected_paths": ["sandbox.md"],
      "forbidden_top1_paths": [],
      "budget_cap_tokens": 2000
    },
    {
      "task_id": "t2",
      "family": "quantum-ru",
      "query": "квантового блуждания",
      "expected_paths": ["quantum.md"],
      "forbidden_top1_paths": [],
      "budget_cap_tokens": 2000
    }
  ]
}"#,
    )
    .unwrap();

    // 1. YAML synonyms file (`--synonyms` alias) runs paired G5 eval (NOT identity replay!) and emits YAML snippet.
    let syn_yaml = dir.path().join("synonyms.yaml");
    fs::write(
        &syn_yaml,
        "synonym_weight: 0.45\nsynonyms:\n  - [\"песочница\", \"sandbox\"]\n  - [\"изоляция\", \"isolation\"]\n  - [\"квантовое блуждание\", \"quantum walk\"]\n",
    )
    .unwrap();

    let out = bin()
        .args([
            "experiment",
            "replay-ranker",
            ws.to_str().unwrap(),
            "--tasks",
            suite_path.to_str().unwrap(),
            "--synonyms",
            syn_yaml.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "replay-ranker --synonyms failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let rep: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rep["g5_evaluation"]["verdict"], "promote_candidate");
    assert_eq!(rep["recommendation"]["action"], "recommend_manual_update");
    assert!(rep["summary"]["ndcg_delta"].as_f64().unwrap() > 0.5);
    assert!(rep["summary"]["mrr_delta"].as_f64().unwrap() > 0.5);
    let snippet = rep["recommendation"]["proposed_yaml_snippet"]
        .as_str()
        .unwrap();
    assert!(snippet.contains("stemming: true"));
    assert!(snippet.contains("synonym_weight: 0.4500"));
    assert!(snippet.contains("песочница"));

    // 2. JSON bare list + `--candidate-stemming false` is NOT an identity replay.
    let syn_json = dir.path().join("synonyms.json");
    fs::write(&syn_json, r#"[["песочница", "sandbox"]]"#).unwrap();
    let stem_off = bin()
        .args([
            "experiment",
            "replay-ranker",
            ws.to_str().unwrap(),
            "--tasks",
            suite_path.to_str().unwrap(),
            "--candidate-stemming",
            "false",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(stem_off.status.success());
    let stem_rep: Value = serde_json::from_slice(&stem_off.stdout).unwrap();
    assert!(
        !stem_rep["recommendation"]["rationale"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str().unwrap_or("").contains("identity replay")),
        "toggling --candidate-stemming must not trigger identity replay"
    );
    assert!(
        stem_rep["recommendation"]["proposed_yaml_snippet"]
            .as_str()
            .unwrap()
            .contains("stemming: false")
    );

    // 3. Fail-closed exit 2 on symlinked `--synonyms`, SEM-48 negation group, and invalid weight.
    let syn_link = dir.path().join("synonyms-link.yaml");
    symlink(&syn_yaml, &syn_link).unwrap();
    let sym_out = bin()
        .args([
            "experiment",
            "replay-ranker",
            ws.to_str().unwrap(),
            "--tasks",
            suite_path.to_str().unwrap(),
            "--synonyms",
            syn_link.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(sym_out.status.code(), Some(2));

    let neg_syn = dir.path().join("neg-synonyms.yaml");
    fs::write(&neg_syn, "synonyms:\n  - [\"allow\", \"not allow\"]\n").unwrap();
    let neg_out = bin()
        .args([
            "experiment",
            "replay-ranker",
            ws.to_str().unwrap(),
            "--tasks",
            suite_path.to_str().unwrap(),
            "--synonyms",
            neg_syn.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(neg_out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&neg_out.stderr).contains("SEM-48"));

    let bad_w_out = bin()
        .args([
            "experiment",
            "replay-ranker",
            ws.to_str().unwrap(),
            "--tasks",
            suite_path.to_str().unwrap(),
            "--synonyms",
            syn_json.to_str().unwrap(),
            "--candidate-synonym-weight",
            "1.5",
        ])
        .output()
        .unwrap();
    assert_eq!(bad_w_out.status.code(), Some(2));

    // 4. NB3 regression: padded/duplicate entries in `--synonyms` normalize via
    //    `SynonymTable::raw_groups()` so matching workspace synonyms cleanly detect identity replay.
    fs::write(
        ws.join(".2brain/repo.yaml"),
        "name: vault\nrole: primary\ndeps: []\nsearch:\n  synonyms:\n    - [\"песочница\", \"sandbox\"]\n",
    )
    .unwrap();
    let padded_syn = dir.path().join("padded-synonyms.yaml");
    fs::write(
        &padded_syn,
        "synonyms:\n  - [\"  песочница  \", \"sandbox\", \"SANDBOX\"]\n",
    )
    .unwrap();
    let padded_out = bin()
        .args([
            "experiment",
            "replay-ranker",
            ws.to_str().unwrap(),
            "--tasks",
            suite_path.to_str().unwrap(),
            "--synonyms",
            padded_syn.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(padded_out.status.success());
    let padded_rep: Value = serde_json::from_slice(&padded_out.stdout).unwrap();
    assert!(
        padded_rep["recommendation"]["rationale"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str().unwrap_or("").contains("identity replay")),
        "normalized duplicate/padded synonyms matching baseline must trigger identity replay: {padded_rep}"
    );
    assert_eq!(
        padded_rep["recommendation"]["candidate"]["synonyms"],
        serde_json::json!([["песочница", "sandbox"]])
    );
}

#[test]
fn t7_replay_ranker_cli_title_weight_rescues_en_slug_ru_body_and_rejects_negative() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    fs::create_dir_all(ws.join(".2brain")).unwrap();
    let repo_yaml = "name: vault\nrole: primary\ndeps: []\n";
    let repo_yaml_path = ws.join(".2brain/repo.yaml");
    fs::write(&repo_yaml_path, repo_yaml).unwrap();

    fs::write(
        ws.join("a-22k-line-memory-kernel-in-rust.md"),
        "---\ndescription: Разбор ядра памяти\n---\n\n# Подсистема памяти\n\nТолько русский текст без английских терминов.\n",
    )
    .unwrap();
    fs::write(
        ws.join("zero-copy-ring-buffer.md"),
        "---\ndescription: Кольцевой буфер\n---\n\n# Буфер\n\nРусскоязычное описание кольцевого буфера.\n",
    )
    .unwrap();
    fs::write(
        ws.join("filler.md"),
        "---\ndescription: Общая заметка\n---\n\n# Обзор\n\nОбычный операционный текст.\n",
    )
    .unwrap();

    let suite_path = dir.path().join("slug-suite.json");
    fs::write(
        &suite_path,
        r#"{
  "experiment_id": "cli-title-weight-g5",
  "rollback_ref": "git:HEAD",
  "min_tasks": 2,
  "min_families": 2,
  "min_utility_gain": 0.0,
  "max_token_overhead_ratio": 10.0,
  "tasks": [
    {
      "task_id": "t1",
      "family": "memory-slug",
      "query": "memory kernel",
      "expected_paths": ["a-22k-line-memory-kernel-in-rust.md"],
      "forbidden_top1_paths": [],
      "budget_cap_tokens": 2000
    },
    {
      "task_id": "t2",
      "family": "buffer-slug",
      "query": "ring buffer",
      "expected_paths": ["zero-copy-ring-buffer.md"],
      "forbidden_top1_paths": [],
      "budget_cap_tokens": 2000
    }
  ]
}"#,
    )
    .unwrap();

    let title_weights = dir.path().join("title-weights.json");
    fs::write(&title_weights, r#"{"title": 1.8}"#).unwrap();

    let ok = bin()
        .args([
            "experiment",
            "replay-ranker",
            ws.to_str().unwrap(),
            "--tasks",
            suite_path.to_str().unwrap(),
            "--candidate-weights",
            title_weights.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        ok.status.success(),
        "replay-ranker --candidate-weights title failed: {}",
        String::from_utf8_lossy(&ok.stderr)
    );
    let rep: Value = serde_json::from_slice(&ok.stdout).unwrap();
    assert_eq!(rep["g5_evaluation"]["verdict"], "promote_candidate");
    assert_eq!(rep["recommendation"]["action"], "recommend_manual_update");
    assert!(rep["summary"]["ndcg_delta"].as_f64().unwrap() > 0.5);
    let snippet = rep["recommendation"]["proposed_yaml_snippet"]
        .as_str()
        .unwrap();
    assert!(
        snippet.contains("title: 1.8000"),
        "expected title: 1.8000 in snippet:\n{snippet}"
    );
    assert_eq!(
        fs::read_to_string(&repo_yaml_path).unwrap(),
        repo_yaml,
        "replay-ranker must never mutate repo.yaml"
    );

    // Negative title weight fails closed with exit 2.
    let bad_title = dir.path().join("bad-title.json");
    fs::write(&bad_title, r#"{"title": -0.5}"#).unwrap();
    let bad = bin()
        .args([
            "experiment",
            "replay-ranker",
            ws.to_str().unwrap(),
            "--tasks",
            suite_path.to_str().unwrap(),
            "--candidate-weights",
            bad_title.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(2));
}
