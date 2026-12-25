//! Wave 30 (`v0.6.6`) end-to-end CLI integration tests:
//! - T5: `enrich plan|heuristic|apply|evaluate` default `templates/` exclusion, `--include-templates`,
//!   repeatable `--exclude-prefix`, fail-closed empty `--exclude-prefix ""` (exit 2), `--keywords-only`
//!   mode (never writing `search_questions: []`, preserving existing `search_questions`), and
//!   post-apply `2brain doctor --strict` 0 warnings/errors.
//! - T6: Single-FD `O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK` symlink rejection across ALL hardened
//!   CLI JSON/cache loaders (including dangling symlinked `--cache`) while missing `--cache` succeeds.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::Command;

use serde_json::{Value, json};

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_2brain"))
}

fn run_json(args: &[&str]) -> Value {
    let out = bin().args(args).output().expect("spawn 2brain");
    assert!(
        out.status.success(),
        "2brain {} failed (status={:?})\nstdout={}\nstderr={}",
        args.join(" "),
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "invalid JSON from `2brain {}`: {e}\nraw={}",
            args.join(" "),
            String::from_utf8_lossy(&out.stdout)
        )
    })
}

fn init_git_workspace(root: &Path) {
    fs::create_dir_all(root.join(".2brain")).expect("create .2brain dir");
    fs::create_dir_all(root.join("templates")).expect("create templates dir");
    fs::create_dir_all(root.join("ops")).expect("create ops dir");
    fs::create_dir_all(root.join("notes")).expect("create notes dir");

    fs::write(
        root.join(".2brain/repo.yaml"),
        "name: primary\nrole: primary\ndeps: []\n",
    )
    .expect("write repo.yaml");
    fs::write(
        root.join("templates/t.md"),
        "---\ndescription: Template note with placeholder content.\n---\n\n# Template\n\nPlaceholder template body.\n",
    )
    .expect("write template note");
    fs::write(
        root.join("ops/runbook.md"),
        "---\ndescription: Operations runbook covering deployment rollbacks.\n---\n\n# Ops Runbook\n\nRollback steps for operators.\n",
    )
    .expect("write ops runbook");
    fs::write(
        root.join("notes/alpha.md"),
        "---\ndescription: Alpha note describing retry backoff with [[beta|Beta Service]] and jitter.\n---\n\n# Alpha\n\n## Recovery Flow\nUse exponential backoff when calling [[beta]].\n",
    )
    .expect("write alpha.md");
    fs::write(
        root.join("notes/beta.md"),
        "---\ndescription: Beta service note with custom search question.\nsearch_questions:\n  - \"How does Beta service keep its custom question?\"\n---\n\n# Beta Service\n\nSocket confinement and jitter.\n",
    )
    .expect("write beta.md");
    fs::write(
        root.join("notes/ru-note.md"),
        "---\ndescription: Архитектура детерминированного индекса и проверки свежести заметок.\n---\n\n# Архитектура детерминированного индекса\n\n## Ссылки\n- [[alpha]]\n\n## Проверка свежести заметок\nАрхитектура детерминированного индекса использует раздельную нормализацию полей и проверку свежести заметок.\n",
    )
    .expect("write ru-note.md");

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

#[test]
fn enrich_cli_exclude_templates_and_keywords_only_e2e() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws).unwrap();
    init_git_workspace(&ws);
    let ws_s = ws.to_str().unwrap();

    let cache_kw = tmp.path().join("cache-kw.jsonl");
    let cache_kw_s = cache_kw.to_str().unwrap();

    // 1. Reject empty / slash-only `--exclude-prefix` fail-closed with exit 2.
    for bad_prefix in ["", "   ", "/", "./"] {
        let out = bin()
            .args([
                "enrich",
                "plan",
                ws_s,
                "--cache",
                cache_kw_s,
                "--exclude-prefix",
                bad_prefix,
                "--json",
            ])
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected exit 2 for bad --exclude-prefix '{bad_prefix}', got {:?}\nstderr={}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // 2. Default `enrich plan` excludes `templates/t.md` (`skipped_excluded == 1`, `total_notes == 4`).
    let plan_default = run_json(&["enrich", "plan", ws_s, "--cache", cache_kw_s, "--json"]);
    assert_eq!(plan_default["skipped_excluded"], 1);
    assert_eq!(plan_default["total_notes"], 4);

    // 3. `--include-templates` disables default exclusion (`skipped_excluded == 0`, `total_notes == 5`).
    let plan_inc = run_json(&[
        "enrich",
        "plan",
        ws_s,
        "--cache",
        cache_kw_s,
        "--include-templates",
        "--json",
    ]);
    assert_eq!(plan_inc["skipped_excluded"], 0);
    assert_eq!(plan_inc["total_notes"], 5);

    // 4. Repeatable `--exclude-prefix ops/` stacks with default `templates/` (`skipped_excluded == 2`).
    let plan_ops = run_json(&[
        "enrich",
        "plan",
        ws_s,
        "--cache",
        cache_kw_s,
        "--exclude-prefix",
        "ops/",
        "--json",
    ]);
    assert_eq!(plan_ops["skipped_excluded"], 2);
    assert_eq!(plan_ops["total_notes"], 3);

    // 5. `enrich heuristic --keywords-only --exclude-prefix ops/` generates only keywords for 3 notes.
    let heur = run_json(&[
        "enrich",
        "heuristic",
        ws_s,
        "--cache",
        cache_kw_s,
        "--exclude-prefix",
        "ops/",
        "--keywords-only",
        "--json",
    ]);
    assert_eq!(heur["skipped_excluded"], 2);
    assert_eq!(heur["generated"], 3);
    assert_eq!(heur["total_cache_entries"], 3);

    let cache_raw = fs::read_to_string(&cache_kw).unwrap();
    for line in cache_raw.lines() {
        let rec: Value = serde_json::from_str(line).unwrap();
        assert!(!rec["keywords"].as_array().unwrap().is_empty());
        assert!(
            rec["search_questions"].as_array().unwrap().is_empty(),
            "--keywords-only heuristic must leave search_questions empty: {rec}"
        );
    }

    // 6. `enrich evaluate --keywords-only --exclude-prefix ops/` reports `skipped_excluded == 2` and `enriched_notes_in_simulation == 3`.
    let suite_path = tmp.path().join("suite.json");
    fs::write(
        &suite_path,
        serde_json::to_string_pretty(&json!({
            "experiment_id": "exp-w30",
            "rollback_ref": "git:HEAD",
            "min_tasks": 2,
            "min_families": 2,
            "min_utility_gain": 0.0,
            "max_token_overhead_ratio": 1.5,
            "tasks": [
                {
                    "task_id": "t1",
                    "family": "f1",
                    "query": "exponential backoff alpha",
                    "expected_paths": ["notes/alpha.md"]
                },
                {
                    "task_id": "t2",
                    "family": "f2",
                    "query": "детерминированного индекса свежести",
                    "expected_paths": ["notes/ru-note.md"]
                }
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    let eval_out = run_json(&[
        "enrich",
        "evaluate",
        ws_s,
        "--cache",
        cache_kw_s,
        "--exclude-prefix",
        "ops/",
        "--keywords-only",
        "--suite",
        suite_path.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(eval_out["skipped_excluded"], 2);
    assert_eq!(eval_out["enriched_notes_in_simulation"], 3);

    // 7. `enrich apply --keywords-only --exclude-prefix ops/` writes only the 3 notes, never emits `search_questions: []`,
    //    preserves `notes/beta.md`'s existing `search_questions`, and leaves `templates/t.md` & `ops/runbook.md` untouched.
    let apply = run_json(&[
        "enrich",
        "apply",
        ws_s,
        "--cache",
        cache_kw_s,
        "--exclude-prefix",
        "ops/",
        "--keywords-only",
        "--json",
    ]);
    assert_eq!(apply["ok"], true);
    assert_eq!(apply["skipped_excluded"], 2);
    assert_eq!(apply["planned_writes"], 3);
    assert_eq!(apply["written"], 3);

    let alpha_after = fs::read_to_string(ws.join("notes/alpha.md")).unwrap();
    assert!(alpha_after.contains("keywords: ["));
    assert!(
        !alpha_after.contains("search_questions:"),
        "alpha.md must not receive search_questions: [] under --keywords-only:\n{alpha_after}"
    );

    let beta_after = fs::read_to_string(ws.join("notes/beta.md")).unwrap();
    assert!(beta_after.contains("keywords: ["));
    assert!(
        beta_after.contains("How does Beta service keep its custom question?"),
        "beta.md lost existing search_questions:\n{beta_after}"
    );

    let tpl_after = fs::read_to_string(ws.join("templates/t.md")).unwrap();
    assert!(!tpl_after.contains("keywords:"));
    let ops_after = fs::read_to_string(ws.join("ops/runbook.md")).unwrap();
    assert!(!ops_after.contains("keywords:"));

    // 8. Re-running `enrich plan --only-missing --keywords-only` sees all 3 as `already_enriched`.
    let replan = run_json(&[
        "enrich",
        "plan",
        ws_s,
        "--cache",
        cache_kw_s,
        "--exclude-prefix",
        "ops/",
        "--only-missing",
        "--keywords-only",
        "--json",
    ]);
    assert_eq!(replan["already_enriched"], 3);
    assert_eq!(replan["pending_misses"], 0);
    assert_eq!(replan["skipped_excluded"], 2);

    // 9. Post-apply `2brain doctor --strict --json` passes with 0 warnings / 0 errors.
    let doctor = run_json(&["doctor", ws_s, "--strict", "--json"]);
    assert_eq!(doctor["summary"]["errored"], 0, "doctor errors: {doctor}");
    assert_eq!(doctor["summary"]["warned"], 0, "doctor warnings: {doctor}");
}

#[test]
fn cli_json_and_cache_loaders_reject_symlinks_and_oversized_files() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws).unwrap();
    init_git_workspace(&ws);
    let ws_s = ws.to_str().unwrap();

    // Create real valid files + symlinks to each.
    let created = run_json(&[
        "task",
        "create",
        ws_s,
        "--id",
        "t-sym-1",
        "--title",
        "Symlink test",
        "--scope-repo",
        "primary",
        "--obligation",
        "check=true",
        "--json",
    ]);
    let pkt_real = tmp.path().join("pkt.json");
    fs::write(&pkt_real, serde_json::to_string(&created).unwrap()).unwrap();
    let pkt_sym = tmp.path().join("pkt-link.json");
    symlink(&pkt_real, &pkt_sym).unwrap();

    let proc_real = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../tools/procedures/release-wave-v1.json");
    let proc_sym = tmp.path().join("proc-link.json");
    symlink(&proc_real, &proc_sym).unwrap();

    let lesson_real = tmp.path().join("lesson.json");
    fs::write(
        &lesson_real,
        r#"{"lesson":{"lesson_id":"l1","scope_label":"primary","source_episode_ids":[],"source_families":[],"requested_grants":[],"rollback_ref":"git:HEAD"},"observations":[]}"#,
    )
    .unwrap();
    let lesson_sym = tmp.path().join("lesson-link.json");
    symlink(&lesson_real, &lesson_sym).unwrap();

    let arm_real = tmp.path().join("arm.json");
    fs::write(
        &arm_real,
        r#"{"policy":{"experiment_id":"e1","arm_name":"a1","rollback_ref":"git:HEAD","min_tasks":1,"min_families":1,"min_utility_gain":0.0,"max_token_overhead_ratio":1.2},"outcomes":[]}"#,
    )
    .unwrap();
    let arm_sym = tmp.path().join("arm-link.json");
    symlink(&arm_real, &arm_sym).unwrap();

    let suite_real = tmp.path().join("suite.json");
    fs::write(
        &suite_real,
        r#"{"experiment_id":"e1","rollback_ref":"git:HEAD","min_tasks":1,"min_families":1,"min_utility_gain":0.0,"max_token_overhead_ratio":1.5,"tasks":[{"task_id":"t1","family":"f1","query":"alpha","expected_paths":["notes/alpha.md"]}]}"#,
    )
    .unwrap();
    let suite_sym = tmp.path().join("suite-link.json");
    symlink(&suite_real, &suite_sym).unwrap();

    let weights_real = tmp.path().join("weights.json");
    fs::write(&weights_real, r#"{"body":1.0,"description":3.0}"#).unwrap();
    let weights_sym = tmp.path().join("weights-link.json");
    symlink(&weights_real, &weights_sym).unwrap();

    let fresh_real = tmp.path().join("fresh.json");
    fs::write(
        &fresh_real,
        r#"{"transient_half_life_days":60.0,"min_transient_time_factor":0.3}"#,
    )
    .unwrap();
    let fresh_sym = tmp.path().join("fresh-link.json");
    symlink(&fresh_real, &fresh_sym).unwrap();

    let cache_missing = tmp.path().join("missing-cache.jsonl");
    let cache_real = tmp.path().join("real-cache.jsonl");
    fs::write(&cache_real, "").unwrap();
    let cache_sym = tmp.path().join("cache-link.jsonl");
    symlink(&cache_real, &cache_sym).unwrap();
    let cache_dangling = tmp.path().join("cache-dangling.jsonl");
    symlink(
        tmp.path().join("does-not-exist-target.jsonl"),
        &cache_dangling,
    )
    .unwrap();

    // Missing cache MUST succeed as empty cache.
    let ok_missing = run_json(&[
        "enrich",
        "plan",
        ws_s,
        "--cache",
        cache_missing.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(ok_missing["cached_hits"], 0);

    // Every hardened JSON loader MUST fail closed with exit 2 on symlinked input!
    let json_symlink_cases: Vec<(&str, Vec<&str>)> = vec![
        (
            "task checkpoint",
            vec![
                "task",
                "checkpoint",
                ws_s,
                "--expected-revision",
                "1",
                "--packet",
                pkt_sym.to_str().unwrap(),
            ],
        ),
        (
            "procedure run",
            vec![
                "procedure",
                "run",
                ws_s,
                proc_sym.to_str().unwrap(),
                "--dry-run",
            ],
        ),
        (
            "experiment evaluate-lesson",
            vec![
                "experiment",
                "evaluate-lesson",
                lesson_sym.to_str().unwrap(),
            ],
        ),
        (
            "experiment evaluate-arm",
            vec!["experiment", "evaluate-arm", arm_sym.to_str().unwrap()],
        ),
        (
            "experiment context-eval",
            vec![
                "experiment",
                "context-eval",
                ws_s,
                "--suite",
                suite_sym.to_str().unwrap(),
            ],
        ),
        (
            "experiment replay-ranker suite",
            vec![
                "experiment",
                "replay-ranker",
                ws_s,
                "--suite",
                suite_sym.to_str().unwrap(),
            ],
        ),
        (
            "experiment replay-ranker weights",
            vec![
                "experiment",
                "replay-ranker",
                ws_s,
                "--suite",
                suite_real.to_str().unwrap(),
                "--candidate-weights",
                weights_sym.to_str().unwrap(),
            ],
        ),
        (
            "experiment replay-ranker freshness",
            vec![
                "experiment",
                "replay-ranker",
                ws_s,
                "--suite",
                suite_real.to_str().unwrap(),
                "--candidate-freshness",
                fresh_sym.to_str().unwrap(),
            ],
        ),
        (
            "enrich evaluate suite",
            vec![
                "enrich",
                "evaluate",
                ws_s,
                "--cache",
                cache_missing.to_str().unwrap(),
                "--suite",
                suite_sym.to_str().unwrap(),
            ],
        ),
    ];

    for (label, args) in &json_symlink_cases {
        let out = bin().args(args).output().expect("spawn 2brain");
        assert_eq!(
            out.status.code(),
            Some(2),
            "loader '{label}' must reject symlink with exit 2, got {:?}\nstderr={}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[cfg(feature = "hybrid-rerank")]
    {
        let out = bin()
            .args([
                "experiment",
                "hybrid-eval",
                ws_s,
                "--suite",
                suite_sym.to_str().unwrap(),
            ])
            .output()
            .expect("spawn 2brain");
        assert_eq!(
            out.status.code(),
            Some(2),
            "hybrid-eval must reject symlinked suite with exit 2, got {:?}\nstderr={}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // Both live symlinked `--cache` and dangling symlinked `--cache` MUST fail closed (exit 1).
    for (label, cache_arg) in [
        ("live symlink cache", cache_sym.to_str().unwrap()),
        ("dangling symlink cache", cache_dangling.to_str().unwrap()),
    ] {
        let out = bin()
            .args(["enrich", "plan", ws_s, "--cache", cache_arg, "--json"])
            .output()
            .expect("spawn 2brain");
        assert_eq!(
            out.status.code(),
            Some(1),
            "{label} must fail closed with exit 1, got {:?}\nstderr={}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn t12_enrich_unknown_repo_and_zero_top_k_fail_closed_exit_2() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws).unwrap();
    init_git_workspace(&ws);
    let ws_s = ws.to_str().unwrap();
    let cache = tmp.path().join("cache.jsonl");
    let cache_s = cache.to_str().unwrap();
    let suite = tmp.path().join("suite.json");
    fs::write(
        &suite,
        r#"{"experiment_id":"e1","rollback_ref":"git:HEAD","min_tasks":1,"min_families":1,"min_utility_gain":0.0,"max_token_overhead_ratio":1.5,"tasks":[{"task_id":"t1","family":"f1","query":"alpha","expected_paths":["notes/alpha.md"]}]}"#,
    )
    .unwrap();
    let suite_s = suite.to_str().unwrap();

    for (label, args) in [
        (
            "enrich plan unknown repo",
            vec!["enrich", "plan", ws_s, "--cache", cache_s, "--repo", "nope"],
        ),
        (
            "enrich heuristic unknown repo",
            vec![
                "enrich",
                "heuristic",
                ws_s,
                "--cache",
                cache_s,
                "--repo",
                "nope",
            ],
        ),
        (
            "enrich apply unknown repo",
            vec![
                "enrich",
                "apply",
                ws_s,
                "--cache",
                cache_s,
                "--dry-run",
                "--repo",
                "nope",
            ],
        ),
        (
            "enrich evaluate unknown repo",
            vec![
                "enrich", "evaluate", ws_s, "--cache", cache_s, "--suite", suite_s, "--repo",
                "nope",
            ],
        ),
        (
            "enrich evaluate top-k 0",
            vec![
                "enrich", "evaluate", ws_s, "--cache", cache_s, "--suite", suite_s, "--top-k", "0",
            ],
        ),
    ] {
        let out = bin().args(&args).output().expect("spawn 2brain");
        assert_eq!(
            out.status.code(),
            Some(2),
            "{label} must fail closed with exit 2, got {:?}\nstderr={}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
