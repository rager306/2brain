//! Wave 25 + 26 (`v0.6.4`) CLI integration tests:
//! - Slice 25A: `.tbvec` streaming binary loader parity & non-feature preflight validation
//! - Slice 25B: strict G5 NDCG + zero-lift identity rejection in `hybrid-eval`
//! - Slice 26C: `tools/procedures/release-wave-v1.json` D09 template validation & dry-run
//! - Debt #2: `task next-step` single-FD `O_NOFOLLOW` symlink rejection

use std::fs;
use std::path::Path;
use std::process::Command;

use serde_json::Value;
#[cfg(feature = "hybrid-rerank")]
use serde_json::json;

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_2brain"))
}

fn setup_workspace(root: &Path) {
    fs::create_dir_all(root.join(".2brain")).expect("create .2brain dir");
    fs::write(
        root.join(".2brain/repo.yaml"),
        "name: primary\nrole: primary\ndeps: []\n",
    )
    .expect("write repo.yaml");
    fs::write(
        root.join("release-index.md"),
        "---\ndescription: Release index note tracking verified 2brain release waves.\n---\n\n# Release Index\n",
    )
    .expect("write release-index.md");
    fs::write(
        root.join("a-generic.md"),
        "---\ndescription: General network status diagnostics overview.\n---\n\nTransient network status overview network diagnostics.\n",
    )
    .expect("write a-generic.md");
    fs::write(
        root.join("b-backoff.md"),
        "---\ndescription: Retry policy with exponential backoff and jitter.\n---\n\nNetwork exponential backoff with jitter prevents thundering herds.\n",
    )
    .expect("write b-backoff.md");
}

#[test]
fn release_wave_d09_template_validates_and_dry_runs() {
    let spec_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../tools/procedures/release-wave-v1.json");
    let raw = fs::read_to_string(&spec_path).expect("read release-wave-v1.json");
    let spec: tb_app::ProcedureSpec =
        serde_json::from_str(&raw).expect("parse release-wave-v1.json as ProcedureSpec");
    assert!(
        spec.dry_run,
        "release-wave-v1.json must default to dry_run=true"
    );
    spec.validate()
        .expect("release-wave-v1.json must pass ProcedureSpec::validate()");

    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws).unwrap();
    setup_workspace(&ws);

    let out = bin()
        .args([
            "procedure",
            "run",
            ws.to_str().unwrap(),
            spec_path.to_str().unwrap(),
            "--dry-run",
            "--grant",
            "mutations",
            "--grant",
            "procedures",
            "--json",
        ])
        .output()
        .expect("spawn 2brain procedure run");
    assert!(
        out.status.success(),
        "procedure dry-run failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let receipt: Value = serde_json::from_slice(&out.stdout).expect("valid receipt JSON");
    assert_eq!(receipt["procedure_id"], "release-wave-v1");
    assert_eq!(receipt["dry_run"], true);
    assert_eq!(receipt["operation_outcome"], "preview");
    // Dry-run must not write the release note to disk.
    assert!(!ws.join("releases/wave-release-note.md").exists());
}

#[test]
fn task_next_step_rejects_symlink_candidates_via_nofollow() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws).unwrap();
    setup_workspace(&ws);

    let create = bin()
        .args([
            "task",
            "create",
            ws.to_str().unwrap(),
            "--id",
            "t-nofollow",
            "--title",
            "Test nofollow",
            "--scope-repo",
            "primary",
            "--obligation",
            "check=alpha",
        ])
        .output()
        .unwrap();
    assert!(create.status.success());

    let real_cands = tmp.path().join("real-cands.json");
    fs::write(&real_cands, "[]").unwrap();
    let sym_cands = tmp.path().join("sym-cands.json");
    std::os::unix::fs::symlink(&real_cands, &sym_cands).unwrap();

    let out = bin()
        .args([
            "task",
            "next-step",
            ws.to_str().unwrap(),
            "t-nofollow",
            "--candidates",
            sym_cands.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("symlinks are forbidden") || stderr.contains("ELOOP"),
        "expected symlink rejection, got: {stderr}"
    );
}

#[cfg(not(feature = "hybrid-rerank"))]
#[test]
fn hybrid_eval_non_feature_validates_tbvec_before_feature_disabled_exit() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws).unwrap();
    setup_workspace(&ws);
    let suite = tmp.path().join("suite.json");
    fs::write(&suite, "{}").unwrap();

    // Corrupt TBVEC magic/version must fail with TBVEC version error BEFORE feature-disabled error.
    let bad_tbvec = tmp.path().join("bad.tbvec");
    fs::write(
        &bad_tbvec,
        b"TBVEC\x00\x02\x00\x02\x00\x01\x00\x00\x00\x00\x00",
    )
    .unwrap();
    let bad_out = bin()
        .args([
            "experiment",
            "hybrid-eval",
            ws.to_str().unwrap(),
            "--suite",
            suite.to_str().unwrap(),
            "--model-vectors",
            bad_tbvec.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(bad_out.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&bad_out.stderr).contains("unsupported TBVEC format version"),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&bad_out.stderr)
    );

    // Valid TBVEC v1 passes preflight validation and then reports `--features hybrid-rerank`.
    let good_tbvec = tmp.path().join("good.tbvec");
    let mut wire = Vec::new();
    wire.extend_from_slice(tb_search::tbvec::TBVEC_MAGIC_V1);
    wire.push(tb_search::tbvec::TBVEC_FLAG_USE_CHAR_NGRAM_FALLBACK);
    wire.extend_from_slice(&2u16.to_le_bytes());
    wire.extend_from_slice(&1u32.to_le_bytes());
    wire.extend_from_slice(&0u16.to_le_bytes());
    wire.extend_from_slice(&5u16.to_le_bytes());
    wire.extend_from_slice(b"retry");
    wire.extend_from_slice(&tb_search::tbvec::f32_to_f16(1.0).to_le_bytes());
    wire.extend_from_slice(&tb_search::tbvec::f32_to_f16(0.0).to_le_bytes());
    fs::write(&good_tbvec, &wire).unwrap();

    let good_out = bin()
        .args([
            "experiment",
            "hybrid-eval",
            ws.to_str().unwrap(),
            "--suite",
            suite.to_str().unwrap(),
            "--model-vectors",
            good_tbvec.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(good_out.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&good_out.stderr).contains("--features hybrid-rerank"),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&good_out.stderr)
    );
}

#[cfg(feature = "hybrid-rerank")]
#[test]
fn hybrid_eval_reports_ndcg_and_retains_baseline_on_alpha_zero_identity() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws).unwrap();
    setup_workspace(&ws);

    let suite = tmp.path().join("suite.json");
    fs::write(
        &suite,
        serde_json::to_string_pretty(&json!({
            "experiment_id": "exp-wave25b-identity",
            "rollback_ref": "git:HEAD",
            "min_tasks": 2,
            "min_families": 2,
            "min_utility_gain": 0.0,
            "max_token_overhead_ratio": 1.25,
            "tasks": [
                {
                    "task_id": "t1",
                    "family": "f1",
                    "query": "network retry backoff",
                    "expected_paths": ["b-backoff.md"]
                },
                {
                    "task_id": "t2",
                    "family": "f2",
                    "query": "network diagnostics overview",
                    "expected_paths": ["a-generic.md"]
                }
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    // 1. Alpha=0.0 identity must emit ndcg_delta == 0.0, rank_delta == 0.0, verdict == "retain_baseline".
    let out = bin()
        .args([
            "experiment",
            "hybrid-eval",
            ws.to_str().unwrap(),
            "--suite",
            suite.to_str().unwrap(),
            "--alpha",
            "0.0",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "hybrid-eval failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: Value = serde_json::from_slice(&out.stdout).unwrap();
    let eval = &parsed["evaluation"];
    assert_eq!(eval["verdict"], "retain_baseline");
    assert_eq!(eval["rank_delta"].as_f64(), Some(0.0));
    assert_eq!(eval["ndcg_delta"].as_f64(), Some(0.0));

    // 2. Binary .tbvec vs legacy .json produce matching hybrid-eval scores within f16 tolerance.
    let mut vecs = std::collections::BTreeMap::new();
    vecs.insert("retry".to_owned(), vec![1.0f32, 0.0, 0.0, 0.0]);
    vecs.insert("backoff".to_owned(), vec![1.0f32, 0.0, 0.0, 0.0]);
    vecs.insert("network".to_owned(), vec![0.0f32, 1.0, 0.0, 0.0]);
    vecs.insert("diagnostics".to_owned(), vec![0.0f32, 0.0, 1.0, 0.0]);
    let model =
        tb_search::hybrid::StaticEmbeddingModel::from_vectors(4, vecs.clone(), false, 64 * 1024)
            .unwrap();

    let tbvec_path = tmp.path().join("model.tbvec");
    let mut wire = Vec::new();
    model.write_tbvec(&mut wire).unwrap();
    fs::write(&tbvec_path, &wire).unwrap();

    let json_path = tmp.path().join("model.json");
    fs::write(
        &json_path,
        serde_json::to_string(&json!({
            "dim": 4,
            "use_char_ngram_fallback": false,
            "vectors": vecs,
        }))
        .unwrap(),
    )
    .unwrap();

    let bin_out = bin()
        .args([
            "experiment",
            "hybrid-eval",
            ws.to_str().unwrap(),
            "--suite",
            suite.to_str().unwrap(),
            "--model-vectors",
            tbvec_path.to_str().unwrap(),
            "--alpha",
            "0.40",
            "--json",
        ])
        .output()
        .unwrap();
    let json_out = bin()
        .args([
            "experiment",
            "hybrid-eval",
            ws.to_str().unwrap(),
            "--suite",
            suite.to_str().unwrap(),
            "--model-vectors",
            json_path.to_str().unwrap(),
            "--alpha",
            "0.40",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(bin_out.status.success() && json_out.status.success());
    let bin_val: Value = serde_json::from_slice(&bin_out.stdout).unwrap();
    let json_val: Value = serde_json::from_slice(&json_out.stdout).unwrap();
    assert_eq!(
        bin_val["evaluation"]["verdict"],
        json_val["evaluation"]["verdict"]
    );
    assert!(
        (bin_val["evaluation"]["candidate_mean_rank"]
            .as_f64()
            .unwrap()
            - json_val["evaluation"]["candidate_mean_rank"]
                .as_f64()
                .unwrap())
        .abs()
            < 1e-6
    );
    assert!(
        (bin_val["evaluation"]["candidate_mean_ndcg"]
            .as_f64()
            .unwrap()
            - json_val["evaluation"]["candidate_mean_ndcg"]
                .as_f64()
                .unwrap())
        .abs()
            < 1e-6
    );
}
