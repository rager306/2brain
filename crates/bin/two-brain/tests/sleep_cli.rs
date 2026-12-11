//! Wave 48C end-to-end integration tests for `2brain extract --format sleep-delta`
//! and `2brain sleep run|status|review|accept|reject|rollback` (`ADR-0015` / `spec/04` C3 + C5).

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::{Value, json};

fn bin() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_2brain"));
    // Reproduce clean CI runners with zero global/system ~/.gitconfig identity.
    cmd.env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1");
    cmd
}

fn run_cmd(args: &[&str]) -> Output {
    bin().args(args).output().expect("spawn 2brain")
}

fn run_json(args: &[&str]) -> Value {
    let out = run_cmd(args);
    assert!(
        out.status.success(),
        "2brain {} failed (code={:?})\nstdout={}\nstderr={}",
        args.join(" "),
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("valid JSON output")
}

fn git(root: &Path, args: &[&str]) -> Output {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(root)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .args(args);
    for var in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    ] {
        cmd.env_remove(var);
    }
    cmd.output().expect("spawn git")
}

fn init_in_repo_fixture(root: &Path) {
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/auth.rs"), "pub fn verify_token() {}\n").unwrap();
    // Realistic ~24 KiB source corpus so wiki-to-corpus ratio stays below 25%.
    let mut big_src = String::from("// service core\n");
    for i in 0..400 {
        big_src.push_str(&format!(
            "pub fn service_handler_{i:03}(x: u64) -> u64 {{ x + {i} }}\n"
        ));
    }
    fs::write(root.join("src/lib.rs"), big_src).unwrap();
    fs::write(root.join("AGENTS.md"), "# Policy\nDo not auto-edit.\n").unwrap();
    assert!(git(root, &["init", "-q"]).status.success());
    let root_s = root.to_str().unwrap();
    let init_res = run_json(&["init", root_s, "--in-repo", "--name", "svc", "--json"]);
    assert_eq!(init_res["in_repo"], true);

    fs::write(
        root.join(".2brain/memory/facts/auth.md"),
        "---\ntype: fact\ndescription: Auth token verification\nstatus: accepted\nfreshness: fresh\nfamily: auth\ncode_refs:\n  - path: src/auth.rs\n    symbol: verify_token\n---\n# Auth\n\nVerifies JWT tokens.\n\n## Related\n- [[MEMORY]]\n",
    )
    .unwrap();
    // 9 peer facts in a clean ring -> 12 total notes, zero overloaded-hub warnings.
    for i in 0..9 {
        let next = (i + 1) % 9;
        let extra_link = if i == 0 { "\n- [[MEMORY]]" } else { "" };
        fs::write(
            root.join(format!(".2brain/memory/facts/peer-{i}.md")),
            format!(
                "---\ntype: fact\ndescription: Peer component {i}\nstatus: accepted\nfreshness: fresh\n---\n# Peer {i}\n\n## Related\n- [[facts/peer-{next}]]{extra_link}\n"
            ),
        )
        .unwrap();
    }
    assert!(git(root, &["add", "-A"]).status.success());
    assert!(git(root, &["commit", "-q", "-m", "init"]).status.success());
}

fn extract_sample_error_delta(dir: &Path) -> std::path::PathBuf {
    let err_log = dir.join("app.log");
    fs::write(
        &err_log,
        "ERROR ECONNREFUSED 127.0.0.1:5432\nERROR ECONNREFUSED 127.0.0.1:5432\n",
    )
    .unwrap();
    let delta_out = dir.join("err-delta.jsonl");
    let ext = run_cmd(&[
        "extract",
        "error-fixes",
        "--input",
        err_log.to_str().unwrap(),
        "--format",
        "sleep-delta",
        "--output-jsonl",
        delta_out.to_str().unwrap(),
    ]);
    assert!(
        ext.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&ext.stderr)
    );
    let delta_text = fs::read_to_string(&delta_out).unwrap();
    assert!(delta_text.contains("2brain.sleep-delta-input/v1"));
    assert!(delta_text.contains("\"kind\":\"error_fix\""));
    delta_out
}

#[test]
fn w48c_extract_sleep_delta_and_staged_reject_tombstone_roundtrip() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("svc");
    init_in_repo_fixture(&repo);
    let delta_out = extract_sample_error_delta(tmp.path());

    let repo_s = repo.to_str().unwrap();
    let run1 = run_json(&[
        "sleep",
        "run",
        repo_s,
        "--repo",
        "svc",
        "--delta",
        delta_out.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(run1["schema_version"], "2brain.sleep-cycle/v1");
    assert_eq!(run1["status"], "staged");
    assert_eq!(run1["applied_count"], 0);
    assert_eq!(run1["staged_count"], 1);
    let cycle_id = run1["cycle_id"].as_str().unwrap().to_owned();

    let status = run_json(&["sleep", "status", repo_s, "--repo", "svc", "--json"]);
    assert_eq!(status["cycles_count"], 1);
    let review = run_json(&["sleep", "review", repo_s, "--cycle", &cycle_id, "--json"]);
    let op_id = review["staged"]["items"][0]["planned"]["op"]["op_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let rej = run_json(&[
        "sleep",
        "reject",
        repo_s,
        "--cycle",
        &cycle_id,
        "--only",
        &op_id,
        "--reason",
        "transient local noise",
        "--tombstone",
        "--json",
    ]);
    assert_eq!(rej["delta_tombstones_recorded"], 1);
    assert_eq!(rej["r12_decisions_recorded"], 0);
    assert_eq!(
        run_json(&["doctor", repo_s, "--strict", "--json"])["healthy"],
        true
    );

    let run2 = run_json(&[
        "sleep",
        "run",
        repo_s,
        "--repo",
        "svc",
        "--delta",
        delta_out.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(run2["tombstone_suppressed_count"], 1);
    assert_eq!(run2["staged_count"], 0);
}

#[test]
fn w48c_safe_auto_branch_isolates_dirty_code_and_rollback_deletes_branch() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("svc");
    init_in_repo_fixture(&repo);

    // Break code anchor (triggers SafeAuto FlagCodeDrift) AND leave dirty + staged code files.
    fs::remove_file(repo.join("src/auth.rs")).unwrap();
    fs::write(repo.join("src/dirty.rs"), "// dirty unstaged work\n").unwrap();
    fs::write(repo.join("src/staged.rs"), "// staged work\n").unwrap();
    assert!(git(&repo, &["add", "src/staged.rs"]).status.success());

    let repo_s = repo.to_str().unwrap();
    let run = run_json(&[
        "sleep",
        "run",
        repo_s,
        "--repo",
        "svc",
        "--mode",
        "safe-auto",
        "--json",
    ]);
    assert_eq!(run["status"], "applied");
    assert_eq!(run["apply_target"], "branch");
    assert_eq!(run["applied_count"], 1);
    let branch = run["branch_name"].as_str().unwrap().to_owned();
    assert!(branch.starts_with("2brain/sleep/svc/"));
    assert!(run["run_receipt_sha256"].as_str().unwrap().len() == 64);

    // User's working tree & staged index remain untouched.
    assert!(repo.join("src/dirty.rs").exists());
    let cached = String::from_utf8_lossy(&git(&repo, &["diff", "--cached", "--name-only"]).stdout)
        .to_string();
    assert!(cached.contains("src/staged.rs"), "cached={cached}");

    // Rollback deletes the dedicated sleep branch without touching user code.
    let cycle_id = run["cycle_id"].as_str().unwrap();
    let rb = run_json(&["sleep", "rollback", repo_s, "--cycle", cycle_id, "--json"]);
    assert_eq!(rb["method"], "delete_branch");
    assert_eq!(rb["branch_deleted"], branch);
    assert!(repo.join("src/dirty.rs").exists());
}

#[test]
fn w48c_safe_auto_live_rejects_staged_index_then_applies_and_restores_path_scoped() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("svc");
    init_in_repo_fixture(&repo);

    // Break code anchor, commit deletion, then stage unrelated code file.
    fs::remove_file(repo.join("src/auth.rs")).unwrap();
    assert!(git(&repo, &["add", "-A"]).status.success());
    assert!(
        git(&repo, &["commit", "-q", "-m", "rm auth.rs"])
            .status
            .success()
    );

    fs::write(repo.join("src/wip.rs"), "// wip\n").unwrap();
    assert!(git(&repo, &["add", "src/wip.rs"]).status.success());
    let repo_s = repo.to_str().unwrap();

    // Must fail closed while .git/index has staged changes.
    let refused = run_cmd(&[
        "sleep",
        "run",
        repo_s,
        "--repo",
        "svc",
        "--mode",
        "safe-auto",
        "--apply-target",
        "live",
        "--json",
    ]);
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("staged entries"),
        "stderr={}",
        String::from_utf8_lossy(&refused.stderr)
    );

    // Unstage src/wip.rs (leaving it as dirty untracked code outside .2brain/memory/).
    assert!(
        git(&repo, &["reset", "-q", "HEAD", "src/wip.rs"])
            .status
            .success()
    );
    let applied = run_json(&[
        "sleep",
        "run",
        repo_s,
        "--repo",
        "svc",
        "--mode",
        "safe-auto",
        "--apply-target",
        "live",
        "--json",
    ]);
    assert_eq!(applied["status"], "applied");
    assert_eq!(applied["apply_target"], "live");
    assert_eq!(applied["applied_count"], 1);
    let auth_after = fs::read_to_string(repo.join(".2brain/memory/facts/auth.md")).unwrap();
    assert!(auth_after.contains("## Code Drift"));
    assert!(repo.join("src/wip.rs").exists());

    // Path-scoped rollback restores .2brain/memory/ while keeping src/wip.rs untouched.
    let cycle_id = applied["cycle_id"].as_str().unwrap();
    let rb = run_json(&["sleep", "rollback", repo_s, "--cycle", cycle_id, "--json"]);
    assert_eq!(rb["method"], "path_scoped_restoring_commit");
    let auth_restored = fs::read_to_string(repo.join(".2brain/memory/facts/auth.md")).unwrap();
    assert!(!auth_restored.contains("## Code Drift"));
    assert!(repo.join("src/wip.rs").exists());
}

#[test]
fn w48c_hard_refuses_audit_only_and_routes_vault_reject_to_r12() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("svc");
    init_in_repo_fixture(&repo);

    let ops_file = tmp.path().join("evil-ops.json");
    let ops_json = json!([{
        "op_id": "evil-agents",
        "target": {"repo": "svc", "path": "AGENTS.md"},
        "risk_class": "safe_auto",
        "evidence": [],
        "rationale": "try to rewrite human policy",
        "kind": {
            "op": "create_note",
            "content": "# Overwritten\n"
        }
    }]);
    fs::write(&ops_file, serde_json::to_string(&ops_json).unwrap()).unwrap();

    let repo_s = repo.to_str().unwrap();
    let refused = run_cmd(&[
        "sleep",
        "run",
        repo_s,
        "--repo",
        "svc",
        "--ops",
        ops_file.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(refused.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("policy/audit_only"),
        "stderr={}",
        String::from_utf8_lossy(&refused.stderr)
    );

    // Vault-anchored staged op rejection with --tombstone routes to R12 review-decisions.jsonl.
    fs::remove_file(repo.join("src/auth.rs")).unwrap();
    let staged = run_json(&["sleep", "run", repo_s, "--repo", "svc", "--json"]);
    let cycle_id = staged["cycle_id"].as_str().unwrap();
    let review = run_json(&["sleep", "review", repo_s, "--cycle", cycle_id, "--json"]);
    let op_id = review["staged"]["items"][0]["planned"]["op"]["op_id"]
        .as_str()
        .unwrap();
    let rej = run_json(&[
        "sleep",
        "reject",
        repo_s,
        "--cycle",
        cycle_id,
        "--only",
        op_id,
        "--reason",
        "expected refactor in progress",
        "--tombstone",
        "--json",
    ]);
    assert_eq!(rej["r12_decisions_recorded"], 1);
    assert_eq!(rej["delta_tombstones_recorded"], 0);
    assert!(repo.join(".2brain/engine/review-decisions.jsonl").exists());
}

#[test]
fn w48c_agy_compat_delta_and_sleep_accept_live_roundtrip() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("svc");
    init_in_repo_fixture(&repo);

    let legacy = tmp.path().join("legacy.jsonl");
    fs::write(
        &legacy,
        concat!(
            r#"{"kind":"meta","schema":"agy-dream.export/v1","producer":"agy-dream"}"#,
            "\n",
            r#"{"kind":"delta","role":"user","content":"Always verify JWT audience claim","citation":"sess9:12"}"#,
            "\n"
        ),
    )
    .unwrap();
    let repo_s = repo.to_str().unwrap();
    let run = run_json(&[
        "sleep",
        "run",
        repo_s,
        "--repo",
        "svc",
        "--delta",
        legacy.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(run["status"], "staged");
    assert_eq!(run["staged_count"], 1);
    let cycle_id = run["cycle_id"].as_str().unwrap();

    let acc = run_json(&[
        "sleep",
        "accept",
        repo_s,
        "--cycle",
        cycle_id,
        "--apply-target",
        "live",
        "--json",
    ]);
    assert_eq!(acc["schema_version"], "2brain.sleep-accept/v1");
    assert_eq!(acc["accepted_ids"].as_array().unwrap().len(), 1);
    assert_eq!(acc["run_receipt_sha256"].as_str().unwrap().len(), 64);

    let bad = run_cmd(&[
        "sleep",
        "run",
        repo_s,
        "--repo",
        "svc",
        "--mode",
        "safe-auto",
        "--allow-large-shrink",
    ]);
    assert_eq!(bad.status.code(), Some(2));
}

#[test]
fn w48c_transcript_extract_sleep_delta_emits_canonical_stream() {
    let tmp = tempfile::tempdir().unwrap();
    let tx_path = tmp.path().join("transcript.jsonl");
    fs::write(
        &tx_path,
        concat!(
            r#"{"step_index":1,"type":"tool_result","status":"error","content":"rg: no matches found","tool_calls":[{"name":"run_command"}]}"#,
            "\n",
            r#"{"step_index":2,"type":"tool_result","status":"error","content":"rg: no matches found","tool_calls":[{"name":"run_command"}]}"#,
            "\n"
        ),
    )
    .unwrap();
    let tx_delta = tmp.path().join("tx-delta.jsonl");
    let ext = run_cmd(&[
        "extract",
        "transcript-corrections",
        tx_path.to_str().unwrap(),
        "--format",
        "sleep-delta",
        "--output-jsonl",
        tx_delta.to_str().unwrap(),
    ]);
    assert!(
        ext.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&ext.stderr)
    );
    let tx_text = fs::read_to_string(&tx_delta).unwrap();
    assert!(tx_text.contains("2brain.sleep-delta-input/v1"));
}
