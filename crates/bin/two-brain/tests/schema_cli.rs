//! Wave 26A integration test: verifies `2brain schema [subcommand] [--json]` (`2brain.cli-schema/v1`)
//! against live `--json` outputs of every JSON-capable CLI subcommand.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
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

fn resolve_path<'a>(root: &'a Value, path: &str) -> Option<&'a Value> {
    let mut cur = root;
    for seg in path.split('.') {
        cur = cur.get(seg)?;
    }
    Some(cur)
}

fn value_matches_kind(val: &Value, kind: &str) -> bool {
    kind.split('|').any(|part| match part.trim() {
        "null" => val.is_null(),
        "boolean" => val.is_boolean(),
        "integer" => val.is_i64() || val.is_u64(),
        "number" => val.is_number(),
        "string" => val.is_string(),
        "array" => val.is_array(),
        "object" => val.is_object(),
        _ => false,
    })
}

fn assert_matches_schema(schema: &Value, live: &Value) {
    let cmd = schema["command"].as_str().unwrap();
    let root_kind = schema["root_kind"].as_str().unwrap();
    match root_kind {
        "object" => {
            let obj = live
                .as_object()
                .unwrap_or_else(|| panic!("command '{cmd}' expected JSON object, got {live}"));
            let required: BTreeSet<&str> = schema["top_level_keys"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap())
                .collect();
            let optional: BTreeSet<&str> = schema["optional_top_level_keys"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap())
                .collect();

            for &req in &required {
                assert!(
                    obj.contains_key(req),
                    "command '{cmd}' live JSON missing required top-level key '{req}'; actual keys: {:?}",
                    obj.keys().collect::<Vec<_>>()
                );
            }
            for key in obj.keys() {
                assert!(
                    required.contains(key.as_str()) || optional.contains(key.as_str()),
                    "command '{cmd}' emitted undeclared top-level key '{key}' (declared required={required:?}, optional={optional:?})"
                );
            }
        }
        "array" => {
            assert!(
                live.is_array(),
                "command '{cmd}' expected JSON array, got {live}"
            );
        }
        other => panic!("unexpected root_kind '{other}' for '{cmd}'"),
    }

    if let Some(expected_ver) = schema["payload_schema_version"].as_str() {
        assert_eq!(
            live.get("schema_version").and_then(Value::as_str),
            Some(expected_ver),
            "command '{cmd}' payload schema_version mismatch"
        );
    }

    for field in schema["key_paths"].as_array().unwrap() {
        let optional = field["optional"].as_bool().unwrap();
        let path = field["path"].as_str().unwrap();
        let kind = field["kind"].as_str().unwrap();
        if let Some(rest) = path.strip_prefix("[].") {
            if let Some(arr) = live.as_array() {
                for item in arr {
                    if let Some(v) = resolve_path(item, rest) {
                        assert!(
                            value_matches_kind(v, kind),
                            "command '{cmd}' array item key_path '{path}' expected kind '{kind}', got {v}"
                        );
                    } else if !optional {
                        panic!("command '{cmd}' array item missing required key_path '{path}'");
                    }
                }
            }
            continue;
        }
        match resolve_path(live, path) {
            Some(v) => {
                assert!(
                    value_matches_kind(v, kind),
                    "command '{cmd}' key_path '{path}' expected kind '{kind}', got {v}"
                );
            }
            None => {
                assert!(
                    optional,
                    "command '{cmd}' missing declared non-optional key_path '{path}' in live JSON:\n{live}"
                );
            }
        }
    }
}

fn init_git_workspace(root: &Path) {
    fs::create_dir_all(root.join(".2brain")).unwrap();
    fs::write(
        root.join(".2brain/repo.yaml"),
        "name: primary\nrole: primary\ndeps: []\n",
    )
    .unwrap();
    fs::write(
        root.join("alpha.md"),
        "---\ndescription: Alpha architecture note describing retry backoff and graph topology.\n---\n\n# Alpha\n\nAlpha links to [[beta]] and [[release-index]].\n",
    )
    .unwrap();
    fs::write(
        root.join("beta.md"),
        "---\ndescription: Beta operations note covering socket confinement and exponential jitter.\n---\n\n# Beta\n\nBeta links back to [[alpha]].\n",
    )
    .unwrap();
    fs::write(
        root.join("release-index.md"),
        "---\ndescription: Index of verified 2brain release waves.\n---\n\n# Release Index\n\nTracks releases.\n",
    )
    .unwrap();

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
fn schema_lists_all_commands_and_matches_live_json_outputs() {
    // 1. `2brain schema --json` lists all declarative schemas.
    let all_schemas = run_json(&["schema", "--json"]);
    assert_eq!(all_schemas["schema_version"], "2brain.cli-schema/v1");
    let cmds = all_schemas["commands"].as_array().unwrap();
    assert!(
        cmds.len() >= 30,
        "expected >= 30 CLI schemas, got {}",
        cmds.len()
    );

    let mut by_cmd: BTreeMap<String, Value> = BTreeMap::new();
    for entry in cmds {
        let name = entry["command"].as_str().unwrap().to_owned();
        by_cmd.insert(name, entry.clone());
    }

    // Verify self-schema + separator normalization + clap-derived flags/positionals + unknown exit 2.
    assert_matches_schema(&by_cmd["schema"], &all_schemas);
    for entry in cmds {
        let name = entry["command"].as_str().unwrap();
        let flags = entry["flags"]
            .as_array()
            .unwrap_or_else(|| panic!("command '{name}' missing clap-derived 'flags' array"));
        assert!(
            entry["positionals"].is_array(),
            "command '{name}' missing clap-derived 'positionals' array"
        );
        assert!(
            flags
                .iter()
                .any(|f| f["long"].as_str() == Some("--json") && f["takes_value"] == false),
            "command '{name}' must expose boolean '--json' flag in schema"
        );
    }

    let spaced = run_json(&["schema", "experiment", "replay-ranker"]);
    let slashed = run_json(&["schema", "experiment/replay-ranker"]);
    assert_eq!(spaced, slashed);
    assert_eq!(spaced["command"], "experiment replay-ranker");
    let rr_flags = spaced["flags"].as_array().unwrap();
    let tasks_flag = rr_flags
        .iter()
        .find(|f| f["long"].as_str() == Some("--tasks"))
        .expect("replay-ranker must expose --tasks flag");
    assert_eq!(tasks_flag["takes_value"], true);
    assert_eq!(tasks_flag["required"], true);
    assert!(
        tasks_flag["aliases"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a.as_str() == Some("--suite")),
        "replay-ranker --tasks must advertise --suite alias"
    );
    assert!(
        rr_flags
            .iter()
            .any(|f| f["long"].as_str() == Some("--k") && f["takes_value"] == true)
    );
    assert!(
        spaced["positionals"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["name"].as_str() == Some("workspace") && p["required"] == true)
    );

    let he_schema = run_json(&["schema", "experiment", "hybrid-eval"]);
    let he_flags = he_schema["flags"].as_array().unwrap();
    for expected_flag in [
        "--semantic-recall",
        "--recall-top-k",
        "--recall-min-cos",
        "--rrf-k",
    ] {
        assert!(
            he_flags
                .iter()
                .any(|f| f["long"].as_str() == Some(expected_flag)),
            "experiment hybrid-eval schema must expose '{expected_flag}'"
        );
    }

    let nope = bin().args(["schema", "nope"]).output().unwrap();
    assert_eq!(nope.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&nope.stderr).contains("unknown schema command"));

    // 2. Build temp Git workspace + helper fixtures and exercise live CLI commands with `--json`.
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws).unwrap();
    init_git_workspace(&ws);
    let ws_s = ws.to_str().unwrap();

    // Core read & analytics commands (including the 4 newly added --json commands).
    assert_matches_schema(&by_cmd["info"], &run_json(&["info", "--json"]));
    assert_matches_schema(&by_cmd["wakeup"], &run_json(&["wakeup", ws_s, "--json"]));
    assert_matches_schema(&by_cmd["check"], &run_json(&["check", ws_s, "--json"]));
    assert_matches_schema(&by_cmd["doctor"], &run_json(&["doctor", ws_s, "--json"]));
    assert_matches_schema(&by_cmd["health"], &run_json(&["health", ws_s, "--json"]));
    assert_matches_schema(
        &by_cmd["surprising"],
        &run_json(&["surprising", ws_s, "--json"]),
    );
    assert_matches_schema(
        &by_cmd["mentions"],
        &run_json(&["mentions", ws_s, "--json"]),
    );
    assert_matches_schema(
        &by_cmd["duplicates"],
        &run_json(&["duplicates", ws_s, "--json"]),
    );
    assert_matches_schema(
        &by_cmd["blast-radius"],
        &run_json(&["blast-radius", ws_s, "alpha.md", "--json"]),
    );
    assert_matches_schema(&by_cmd["analyze"], &run_json(&["analyze", ws_s, "--json"]));
    assert_matches_schema(
        &by_cmd["audit-claims"],
        &run_json(&["audit-claims", ws_s, "--json"]),
    );
    assert_matches_schema(
        &by_cmd["fragility"],
        &run_json(&["fragility", ws_s, "--json"]),
    );
    assert_matches_schema(
        &by_cmd["diff"],
        &run_json(&["diff", ws_s, "HEAD", "--json"]),
    );
    assert_matches_schema(
        &by_cmd["outcomes status"],
        &run_json(&["outcomes", "status", ws_s, "--json"]),
    );
    assert_matches_schema(
        &by_cmd["bench"],
        &run_json(&["bench", ws_s, "--iterations", "1", "--json"]),
    );

    // Backup & Restore
    let bak_dir = tmp.path().join("bak");
    let restore_dir = tmp.path().join("restored");
    assert_matches_schema(
        &by_cmd["backup"],
        &run_json(&["backup", ws_s, "--out", bak_dir.to_str().unwrap(), "--json"]),
    );
    assert_matches_schema(
        &by_cmd["restore"],
        &run_json(&[
            "restore",
            bak_dir.to_str().unwrap(),
            "--to",
            restore_dir.to_str().unwrap(),
            "--json",
        ]),
    );

    // Task create / show / list / checkpoint / next-step
    let created = run_json(&[
        "task",
        "create",
        ws_s,
        "--id",
        "t-schema-1",
        "--title",
        "Schema test task",
        "--scope-repo",
        "primary",
        "--obligation",
        "verify=alpha",
        "--json",
    ]);
    assert_matches_schema(&by_cmd["task create"], &created);
    assert_matches_schema(
        &by_cmd["task show"],
        &run_json(&["task", "show", ws_s, "t-schema-1", "--json"]),
    );
    assert_matches_schema(
        &by_cmd["task list"],
        &run_json(&["task", "list", ws_s, "--json"]),
    );

    let pkt_file = tmp.path().join("pkt.json");
    fs::write(&pkt_file, serde_json::to_string_pretty(&created).unwrap()).unwrap();
    assert_matches_schema(
        &by_cmd["task checkpoint"],
        &run_json(&[
            "task",
            "checkpoint",
            ws_s,
            "--expected-revision",
            "1",
            "--packet",
            pkt_file.to_str().unwrap(),
            "--json",
        ]),
    );

    let cands_file = tmp.path().join("cands.json");
    fs::write(
        &cands_file,
        serde_json::to_string(&json!([
            {
                "route_kind": "tb_search",
                "route_params": "alpha",
                "estimated_calls": 1,
                "estimated_tokens": 50,
                "permitted": true,
                "missing_capability": null,
                "targets": ["verify"]
            }
        ]))
        .unwrap(),
    )
    .unwrap();
    assert_matches_schema(
        &by_cmd["task next-step"],
        &run_json(&[
            "task",
            "next-step",
            ws_s,
            "t-schema-1",
            "--candidates",
            cands_file.to_str().unwrap(),
            "--json",
        ]),
    );

    // Procedure run --dry-run
    let proc_spec = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../tools/procedures/release-wave-v1.json");
    assert_matches_schema(
        &by_cmd["procedure run"],
        &run_json(&[
            "procedure",
            "run",
            ws_s,
            proc_spec.to_str().unwrap(),
            "--dry-run",
            "--grant",
            "mutations",
            "--grant",
            "procedures",
            "--json",
        ]),
    );

    // Procedure history --in-process --json
    assert_matches_schema(
        &by_cmd["procedure history"],
        &run_json(&[
            "procedure",
            "history",
            ws_s,
            "--limit",
            "20",
            "--in-process",
            "--json",
        ]),
    );

    // Ingest --dry-run
    let src_md = tmp.path().join("draft.md");
    fs::write(
        &src_md,
        "---\ndescription: Draft ingest note describing retry policy and graph links.\n---\n\nLinks to [[alpha]].\n",
    )
    .unwrap();
    assert_matches_schema(
        &by_cmd["ingest"],
        &run_json(&[
            "ingest",
            ws_s,
            src_md.to_str().unwrap(),
            "--dry-run",
            "--json",
        ]),
    );

    // Enrich plan / heuristic / apply --dry-run / evaluate
    let cache_path = tmp.path().join("enrich.jsonl");
    let suite_path = tmp.path().join("suite.json");
    fs::write(
        &suite_path,
        serde_json::to_string_pretty(&json!({
            "experiment_id": "exp-schema-test",
            "rollback_ref": "git:HEAD",
            "min_tasks": 2,
            "min_families": 2,
            "min_utility_gain": 0.0,
            "max_token_overhead_ratio": 1.5,
            "tasks": [
                {
                    "task_id": "t1",
                    "family": "f1",
                    "query": "alpha architecture retry",
                    "expected_paths": ["alpha.md"]
                },
                {
                    "task_id": "t2",
                    "family": "f2",
                    "query": "beta socket jitter",
                    "expected_paths": ["beta.md"]
                }
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    assert_matches_schema(
        &by_cmd["enrich plan"],
        &run_json(&[
            "enrich",
            "plan",
            ws_s,
            "--cache",
            cache_path.to_str().unwrap(),
            "--json",
        ]),
    );
    assert_matches_schema(
        &by_cmd["enrich heuristic"],
        &run_json(&[
            "enrich",
            "heuristic",
            ws_s,
            "--cache",
            cache_path.to_str().unwrap(),
            "--json",
        ]),
    );
    assert_matches_schema(
        &by_cmd["enrich apply"],
        &run_json(&[
            "enrich",
            "apply",
            ws_s,
            "--cache",
            cache_path.to_str().unwrap(),
            "--dry-run",
            "--json",
        ]),
    );
    assert_matches_schema(
        &by_cmd["enrich evaluate"],
        &run_json(&[
            "enrich",
            "evaluate",
            ws_s,
            "--cache",
            cache_path.to_str().unwrap(),
            "--suite",
            suite_path.to_str().unwrap(),
            "--json",
        ]),
    );

    // Experiment evaluate-lesson / evaluate-arm / ppr / context-eval / replay-ranker / hybrid-eval
    let lesson_in = tmp.path().join("lesson.json");
    fs::write(
        &lesson_in,
        serde_json::to_string(&json!({
            "lesson": {
                "lesson_id": "l1",
                "scope_label": "primary",
                "source_episode_ids": [],
                "source_families": [],
                "requested_grants": [],
                "rollback_ref": "git:HEAD"
            },
            "observations": []
        }))
        .unwrap(),
    )
    .unwrap();
    assert_matches_schema(
        &by_cmd["experiment evaluate-lesson"],
        &run_json(&[
            "experiment",
            "evaluate-lesson",
            lesson_in.to_str().unwrap(),
            "--json",
        ]),
    );

    let arm_in = tmp.path().join("arm.json");
    fs::write(
        &arm_in,
        serde_json::to_string(&json!({
            "policy": {
                "experiment_id": "e1",
                "arm_name": "a1",
                "rollback_ref": "git:HEAD",
                "min_tasks": 2,
                "min_families": 2,
                "min_utility_gain": 0.0,
                "max_token_overhead_ratio": 1.25,
                "min_null_z_score": null
            },
            "outcomes": [
                {
                    "task_id": "t1",
                    "family": "f1",
                    "budget_cap_tokens": 1000,
                    "baseline_fulfilled": true,
                    "candidate_fulfilled": true,
                    "baseline_critical_violation": false,
                    "candidate_critical_violation": false,
                    "baseline_rank_score": 0.5,
                    "candidate_rank_score": 1.0,
                    "baseline_ndcg": 0.5,
                    "candidate_ndcg": 1.0,
                    "baseline_tokens": 100,
                    "candidate_tokens": 100
                },
                {
                    "task_id": "t2",
                    "family": "f2",
                    "budget_cap_tokens": 1000,
                    "baseline_fulfilled": true,
                    "candidate_fulfilled": true,
                    "baseline_critical_violation": false,
                    "candidate_critical_violation": false,
                    "baseline_rank_score": 0.5,
                    "candidate_rank_score": 1.0,
                    "baseline_ndcg": 0.5,
                    "candidate_ndcg": 1.0,
                    "baseline_tokens": 100,
                    "candidate_tokens": 100
                }
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    assert_matches_schema(
        &by_cmd["experiment evaluate-arm"],
        &run_json(&[
            "experiment",
            "evaluate-arm",
            arm_in.to_str().unwrap(),
            "--json",
        ]),
    );

    assert_matches_schema(
        &by_cmd["experiment ppr"],
        &run_json(&["experiment", "ppr", ws_s, "--seed", "alpha.md", "--json"]),
    );
    assert_matches_schema(
        &by_cmd["experiment context-eval"],
        &run_json(&[
            "experiment",
            "context-eval",
            ws_s,
            "--suite",
            suite_path.to_str().unwrap(),
            "--skip-null-z",
            "--json",
        ]),
    );
    assert_matches_schema(
        &by_cmd["experiment replay-ranker"],
        &run_json(&[
            "experiment",
            "replay-ranker",
            ws_s,
            "--suite",
            suite_path.to_str().unwrap(),
            "--json",
        ]),
    );

    #[cfg(feature = "hybrid-rerank")]
    {
        assert_matches_schema(
            &by_cmd["experiment hybrid-eval"],
            &run_json(&[
                "experiment",
                "hybrid-eval",
                ws_s,
                "--suite",
                suite_path.to_str().unwrap(),
                "--json",
            ]),
        );
        let recall_live = run_json(&[
            "experiment",
            "hybrid-eval",
            ws_s,
            "--suite",
            suite_path.to_str().unwrap(),
            "--semantic-recall",
            "--json",
        ]);
        assert_matches_schema(&by_cmd["experiment hybrid-eval"], &recall_live);
        assert_eq!(recall_live["semantic_recall"], true);
    }
}

#[test]
fn schema_bijection_and_guide_parity() {
    for sub in ["plan", "heuristic", "apply", "evaluate"] {
        let sch = run_json(&["schema", "enrich", sub, "--json"]);
        assert_eq!(sch, run_json(&["schema", "--json", "enrich", sub]));
        assert_eq!(sch, run_json(&["schema", "enrich", sub]));
        let flags = sch["flags"].as_array().unwrap();
        for expected in ["--exclude-prefix", "--include-templates", "--keywords-only"] {
            assert!(
                flags.iter().any(|f| f["long"].as_str() == Some(expected)),
                "schema `enrich {sub}` missing clap-derived flag '{expected}'"
            );
        }
        let keys = sch["top_level_keys"].as_array().unwrap();
        assert!(
            keys.iter().any(|k| k.as_str() == Some("skipped_excluded")),
            "schema `enrich {sub}` missing top-level key 'skipped_excluded'"
        );
    }

    let overview_out = bin().args(["guide", "overview"]).output().unwrap();
    assert!(overview_out.status.success());
    let overview = String::from_utf8_lossy(&overview_out.stdout);
    let step1_line = overview
        .lines()
        .find(|l| l.contains("**1."))
        .expect("guide overview must contain Step 1");
    assert!(
        step1_line.contains("2brain schema"),
        "guide overview Step 1 must recommend `2brain schema`: {step1_line}"
    );

    let enrich_out = bin().args(["guide", "enrich"]).output().unwrap();
    assert!(enrich_out.status.success());
    let enrich_guide = String::from_utf8_lossy(&enrich_out.stdout);
    assert!(enrich_guide.contains("--keywords-only"));
    assert!(enrich_guide.contains("--exclude-prefix"));
    assert!(enrich_guide.contains("--include-templates"));

    // T11: `2brain schema <cmd> --fields`, `2brain schema --fields`, and `--fields --json` conflict (exit 2).
    let rr_fields_out = bin()
        .args(["schema", "experiment", "replay-ranker", "--fields"])
        .output()
        .unwrap();
    assert!(
        rr_fields_out.status.success(),
        "replay-ranker --fields failed: {}",
        String::from_utf8_lossy(&rr_fields_out.stderr)
    );
    let rr_fields = String::from_utf8_lossy(&rr_fields_out.stdout);
    for expected_line in [
        "summary.baseline_mean_mrr (number)",
        "summary.baseline_mean_ndcg (number)",
        "g5_evaluation.critical_regressions (integer)",
        "g5_evaluation.baseline_fulfillment_rate (number|null)",
        "recommendation.proposed_yaml_snippet (string)",
    ] {
        assert!(
            rr_fields.lines().any(|l| l == expected_line),
            "replay-ranker --fields missing '{expected_line}'; got:\n{rr_fields}"
        );
    }

    let he_fields_out = bin()
        .args(["schema", "experiment", "hybrid-eval", "--fields"])
        .output()
        .unwrap();
    assert!(he_fields_out.status.success());
    let he_fields = String::from_utf8_lossy(&he_fields_out.stdout);
    for expected_line in [
        "evaluation.baseline_fulfillment_rate (number|null)",
        "evaluation.critical_regressions (integer)",
        "evaluation.ndcg_delta (number, optional)",
    ] {
        assert!(
            he_fields.lines().any(|l| l == expected_line),
            "hybrid-eval --fields missing '{expected_line}'; got:\n{he_fields}"
        );
    }

    let all_fields_out = bin().args(["schema", "--fields"]).output().unwrap();
    assert!(all_fields_out.status.success());
    let all_fields = String::from_utf8_lossy(&all_fields_out.stdout);
    assert!(
        all_fields.contains("experiment replay-ranker\tsummary.baseline_mean_mrr (number)"),
        "all --fields missing replay-ranker entry"
    );
    assert!(
        all_fields.contains("doctor\tsummary.passed (integer)"),
        "all --fields missing doctor entry"
    );

    let conflict_out = bin()
        .args(["schema", "doctor", "--fields", "--json"])
        .output()
        .unwrap();
    assert_eq!(
        conflict_out.status.code(),
        Some(2),
        "--fields + --json must conflict with exit 2"
    );
}

#[test]
fn t8_check_cli_single_pass_descriptions_and_escaping_symlink_fail_closed() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    init_git_workspace(&ws);

    // 1. `2brain check --json` always emits non-null `descriptions.summary.*` + `descriptions.findings`.
    let live = run_json(&["check", ws.to_str().unwrap(), "--json"]);
    assert!(live["descriptions"].is_object());
    assert!(live["descriptions"]["summary"]["total"].is_u64());
    assert!(live["descriptions"]["findings"].is_array());
    let check_schema = run_json(&["schema", "check", "--json"]);
    assert_matches_schema(&check_schema, &live);

    // 2. Escaping `.2brain/repo.yaml` symlink fails closed with exit 1 (never `descriptions: null`).
    let outside = dir.path().join("outside-repo.yaml");
    fs::write(&outside, "name: outside\nrole: primary\ndeps: []\n").unwrap();
    fs::remove_file(ws.join(".2brain/repo.yaml")).unwrap();
    symlink(&outside, ws.join(".2brain/repo.yaml")).unwrap();
    let fail = bin()
        .args(["check", ws.to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    assert_eq!(
        fail.status.code(),
        Some(1),
        "escaping .2brain/repo.yaml must fail closed with exit 1: stdout={} stderr={}",
        String::from_utf8_lossy(&fail.stdout),
        String::from_utf8_lossy(&fail.stderr)
    );
    assert!(
        fail.stdout.is_empty(),
        "failed check must not emit partial JSON with descriptions: null"
    );
}

#[test]
fn t12_corrupt_outcome_registry_fails_closed_and_context_eval_populates_paired_ndcg() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    init_git_workspace(&ws);

    // Part (b): `experiment context-eval` populates paired `baseline_mean_ndcg`,
    // `candidate_mean_ndcg`, and `ndcg_delta`, and passes `schema` validation.
    let suite = dir.path().join("ctx-suite.json");
    fs::write(
        &suite,
        serde_json::to_string_pretty(&json!({
            "experiment_id": "t12-ctx-ndcg",
            "rollback_ref": "git:HEAD",
            "min_tasks": 2,
            "min_families": 2,
            "min_utility_gain": 0.0,
            "max_token_overhead_ratio": 5.0,
            "tasks": [
                {
                    "task_id": "t1",
                    "family": "arch",
                    "query": "alpha retry backoff",
                    "expected_paths": ["alpha.md"],
                    "forbidden_top1_paths": [],
                    "budget_cap_tokens": 2000
                },
                {
                    "task_id": "t2",
                    "family": "ops",
                    "query": "beta socket confinement",
                    "expected_paths": ["beta.md"],
                    "forbidden_top1_paths": [],
                    "budget_cap_tokens": 2000
                }
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    let ctx_live = run_json(&[
        "experiment",
        "context-eval",
        ws.to_str().unwrap(),
        "--suite",
        suite.to_str().unwrap(),
        "--skip-null-z",
        "--json",
    ]);
    assert!(
        ctx_live["evaluation"]["baseline_mean_ndcg"].is_number(),
        "context-eval must populate evaluation.baseline_mean_ndcg: {ctx_live}"
    );
    assert!(
        ctx_live["evaluation"]["candidate_mean_ndcg"].is_number(),
        "context-eval must populate evaluation.candidate_mean_ndcg: {ctx_live}"
    );
    assert!(
        ctx_live["evaluation"]["ndcg_delta"].is_number(),
        "context-eval must populate evaluation.ndcg_delta: {ctx_live}"
    );
    for row in ctx_live["outcomes"].as_array().unwrap() {
        assert!(row["baseline_ndcg"].is_number());
        assert!(row["candidate_ndcg"].is_number());
    }
    let ctx_schema = run_json(&["schema", "experiment", "context-eval", "--json"]);
    assert_matches_schema(&ctx_schema, &ctx_live);

    // Part (a): Corrupt outcome registry fails closed (exit 1) in BOTH `procedure run` and `mcp`.
    let outcomes_dir = ws.join(".2brain/engine/outcomes");
    fs::create_dir_all(&outcomes_dir).unwrap();
    fs::write(
        outcomes_dir.join("registry.version"),
        "2brain.outcome-registry/v1\n",
    )
    .unwrap();
    fs::write(outcomes_dir.join("not-a-valid-uuid.journal"), b"corrupt").unwrap();

    let proc_spec = dir.path().join("proc.json");
    fs::write(
        &proc_spec,
        serde_json::to_string_pretty(&json!({
            "schema_version": "2brain.procedure/v1",
            "id": "t12-proc",
            "title": "T12 corrupt registry check",
            "dry_run": true,
            "required_grants": [],
            "steps": [],
            "postconditions": []
        }))
        .unwrap(),
    )
    .unwrap();

    let proc_out = bin()
        .args([
            "procedure",
            "run",
            ws.to_str().unwrap(),
            proc_spec.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(
        proc_out.status.code(),
        Some(1),
        "procedure run must fail closed (exit 1) on corrupt outcome registry: stderr={}",
        String::from_utf8_lossy(&proc_out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&proc_out.stderr).contains("outcome registry"),
        "expected outcome registry error message: {}",
        String::from_utf8_lossy(&proc_out.stderr)
    );

    let mcp_out = bin()
        .args(["mcp", "--in-process", ws.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(
        mcp_out.status.code(),
        Some(1),
        "mcp must fail closed (exit 1) on corrupt outcome registry: stderr={}",
        String::from_utf8_lossy(&mcp_out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&mcp_out.stderr).contains("outcome registry"),
        "expected outcome registry error message: {}",
        String::from_utf8_lossy(&mcp_out.stderr)
    );
}

#[test]
fn t10_mentions_cli_end_to_end_and_symmetric_suite_tasks_aliases() {
    // 1. Symmetric `--suite` / `--tasks` aliases across ALL 4 eval subcommands.
    let rr = run_json(&["schema", "experiment", "replay-ranker"]);
    assert!(
        rr["flags"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["long"] == "--tasks"
                && f["aliases"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|a| a == "--suite")),
        "replay-ranker --tasks must advertise --suite alias"
    );
    for cmd_path in [
        &["schema", "experiment", "hybrid-eval"][..],
        &["schema", "experiment", "context-eval"][..],
        &["schema", "enrich", "evaluate"][..],
    ] {
        let s = run_json(cmd_path);
        assert!(
            s["flags"]
                .as_array()
                .unwrap()
                .iter()
                .any(|f| f["long"] == "--suite"
                    && f["aliases"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|a| a == "--tasks")),
            "{cmd_path:?} --suite must advertise --tasks alias: {s}"
        );
    }

    // Verify `2brain schema health --fields` exposes `health_grade.score (number)`.
    let health_fields = bin()
        .args(["schema", "health", "--fields"])
        .output()
        .unwrap();
    assert!(health_fields.status.success());
    let hf_str = String::from_utf8_lossy(&health_fields.stdout);
    assert!(
        hf_str.contains("health_grade.score (number)"),
        "expected health_grade.score (number), got:\n{hf_str}"
    );

    // 2. End-to-end `2brain mentions <ws> --json` including --repo, --max-df, --min-distance,
    //    --exclude-prefix, and fail-closed exit 2 on invalid flags.
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    init_git_workspace(&ws);
    fs::write(
        ws.join("quantum-router.md"),
        "---\ndescription: Quantum router design note.\n---\n\n# Quantum Router\n\nRouter spec.\n",
    )
    .unwrap();
    fs::write(
        ws.join("observer.md"),
        "---\ndescription: Observer note mentioning quantum router.\n---\n\n# Observer\n\nObserved quantum router behavior in detail.\n",
    )
    .unwrap();
    fs::create_dir_all(ws.join("custom-skip")).unwrap();
    fs::write(
        ws.join("custom-skip/draft.md"),
        "# Draft\n\nMentions quantum router too.\n",
    )
    .unwrap();

    let ws_s = ws.to_str().unwrap();
    let live = run_json(&[
        "mentions",
        ws_s,
        "--repo",
        "primary",
        "--max-df",
        "10",
        "--min-distance",
        "3",
        "--exclude-prefix",
        "custom-skip/",
        "--limit",
        "10",
        "--json",
    ]);
    let m_schema = run_json(&["schema", "mentions", "--json"]);
    assert_matches_schema(&m_schema, &live);
    let um = &live["unlinked_mentions"];
    assert_eq!(um["schema_version"], "2brain.unlinked-mentions/v1");
    assert_eq!(um["notes_excluded"], 1);
    let mentions = um["mentions"].as_array().unwrap();
    assert_eq!(mentions.len(), 1, "live mentions: {um}");
    assert_eq!(mentions[0]["matched_phrase"], "quantum router");
    assert_eq!(mentions[0]["finding"]["validity"], "hypothesis");
    assert_eq!(mentions[0]["finding"]["cause_label"], "unlinked_mention");

    // Fail-closed exit 2 on invalid flags (--max-df 0, --min-distance 0, --limit 0, empty --exclude-prefix, unknown --repo).
    for bad_args in [
        vec!["mentions", ws_s, "--max-df", "0"],
        vec!["mentions", ws_s, "--min-distance", "0"],
        vec!["mentions", ws_s, "--limit", "0"],
        vec!["mentions", ws_s, "--exclude-prefix", "///"],
        vec!["mentions", ws_s, "--repo", "nonexistent"],
    ] {
        let out = bin().args(&bad_args).output().unwrap();
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected exit 2 for {bad_args:?}, got {:?}: stderr={}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn t7_duplicates_cli_end_to_end_schema_and_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    init_git_workspace(&ws);

    let orig = "Acquire an exclusive flock on socket lock before unlinking any stale Unix domain socket path. Set directory permissions to 0700 and bound socket mode to 0600 so concurrent startups never clobber a live listener.\n";
    let dup = "Acquire an exclusive flock on socket lock before unlinking any stale Unix domain socket path. Set directory permissions to 0700 and bound socket mode to 0600 so concurrent daemon startups never clobber a live listener.\n";
    fs::write(
        ws.join("socket-a.md"),
        format!("---\ntype: note\ndescription: \"Socket lock A\"\n---\n{orig}"),
    )
    .unwrap();
    fs::write(
        ws.join("socket-b.md"),
        format!("---\ntype: note\ndescription: \"Socket lock B\"\n---\n{dup}"),
    )
    .unwrap();

    let ws_s = ws.to_str().unwrap();

    // 1. Schema (`--json` & `--fields`) matches live `2brain duplicates --json`.
    let d_schema = run_json(&["schema", "duplicates", "--json"]);
    let fields_out = bin()
        .args(["schema", "duplicates", "--fields"])
        .output()
        .unwrap();
    assert!(fields_out.status.success());
    let fields_txt = String::from_utf8_lossy(&fields_out.stdout);
    for expected in [
        "duplicates.schema_version (string)",
        "duplicates.repo_filter (string|null)",
        "duplicates.notes_indexed (integer)",
        "duplicates.min_jaccard (number)",
        "duplicates.total_pairs_above_threshold (integer)",
        "duplicates.truncated (boolean)",
        "duplicates.pairs (array)",
        "elapsed_ms (number)",
    ] {
        assert!(
            fields_txt.lines().any(|l| l == expected),
            "duplicates --fields missing '{expected}'; got:\n{fields_txt}"
        );
    }

    let live = run_json(&[
        "duplicates",
        ws_s,
        "--repo",
        "primary",
        "--min-jaccard",
        "0.65",
        "--limit",
        "20",
        "--json",
    ]);
    assert_matches_schema(&d_schema, &live);
    let rep = &live["duplicates"];
    assert_eq!(rep["schema_version"], "2brain.near-duplicates/v1");
    assert_eq!(rep["repo_filter"], "primary");
    assert_eq!(rep["truncated"], false);
    let pairs = rep["pairs"].as_array().unwrap();
    assert!(
        pairs
            .iter()
            .any(|p| p["a"]["path"] == "socket-a.md" && p["b"]["path"] == "socket-b.md"),
        "expected socket-a.md <-> socket-b.md near-duplicate pair, got: {rep}"
    );

    // 2. Fail-closed exit 2 on invalid bounds and unknown `--repo`.
    for bad_args in [
        vec!["duplicates", ws_s, "--min-jaccard", "0.01"],
        vec!["duplicates", ws_s, "--min-jaccard", "1.5"],
        vec!["duplicates", ws_s, "--min-jaccard", "NaN"],
        vec!["duplicates", ws_s, "--limit", "0"],
        vec!["duplicates", ws_s, "--limit", "501"],
        vec!["duplicates", ws_s, "--repo", "nonexistent"],
    ] {
        let out = bin().args(&bad_args).output().unwrap();
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected exit 2 for {bad_args:?}, got {:?}: stderr={}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn t9_eval_cli_k_and_top_k_alias_symmetry_in_schema_and_live_runs() {
    // 1. Clap-derived `2brain schema` exposes `--k` / `--top-k` aliases on all 4 eval commands.
    let checks: &[(&[&str], &str, &[&str])] = &[
        (
            &["schema", "experiment", "replay-ranker", "--json"],
            "--k",
            &["--top-k"],
        ),
        (
            &["schema", "experiment", "hybrid-eval", "--json"],
            "--top-k",
            &["--k"],
        ),
        (
            &["schema", "experiment", "context-eval", "--json"],
            "--max-notes",
            &["--k", "--top-k"],
        ),
        (
            &["schema", "enrich", "evaluate", "--json"],
            "--top-k",
            &["--k"],
        ),
    ];
    for (schema_cmd, primary_long, expected_aliases) in checks {
        let sch = run_json(schema_cmd);
        let flag = sch["flags"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["long"].as_str() == Some(*primary_long))
            .unwrap_or_else(|| panic!("missing flag {primary_long} in {schema_cmd:?}"));
        let aliases: Vec<&str> = flag["aliases"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        for want in *expected_aliases {
            assert!(
                aliases.contains(want),
                "{schema_cmd:?} flag {primary_long} missing alias {want}; got {aliases:?}"
            );
        }
    }

    // 2. Live CLI execution using alias flags on a real workspace + minimal eval suite.
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    init_git_workspace(&ws);
    let ws_s = ws.to_str().unwrap();

    let suite_path = dir.path().join("suite.json");
    fs::write(
        &suite_path,
        serde_json::to_string_pretty(&json!({
            "experiment_id": "exp-alias-symmetry",
            "rollback_ref": "git:HEAD",
            "min_tasks": 1,
            "min_families": 1,
            "min_utility_gain": 0.0,
            "max_token_overhead_ratio": 2.0,
            "tasks": [
                {
                    "task_id": "t1",
                    "family": "fam-a",
                    "query": "alpha",
                    "expected_paths": ["alpha.md"],
                    "forbidden_top1_paths": []
                }
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    let suite_s = suite_path.to_str().unwrap();

    // `replay-ranker --top-k`
    let rr = run_json(&[
        "experiment",
        "replay-ranker",
        ws_s,
        "--suite",
        suite_s,
        "--top-k",
        "3",
        "--json",
    ]);
    assert_eq!(rr["schema_version"], "2brain.ranker-replay/v1");

    // `context-eval --k` and `--top-k`
    let ce_k = run_json(&[
        "experiment",
        "context-eval",
        ws_s,
        "--suite",
        suite_s,
        "--k",
        "3",
        "--skip-null-z",
        "--json",
    ]);
    let ce_tk = run_json(&[
        "experiment",
        "context-eval",
        ws_s,
        "--suite",
        suite_s,
        "--top-k",
        "3",
        "--skip-null-z",
        "--json",
    ]);
    assert_eq!(
        ce_k["evaluation"]["verdict"],
        ce_tk["evaluation"]["verdict"]
    );

    // `enrich evaluate --k` (using a generated heuristic cache)
    let cache_path = dir.path().join("enrich-cache.json");
    let cache_s = cache_path.to_str().unwrap();
    let _ = run_json(&["enrich", "heuristic", ws_s, "--cache", cache_s, "--json"]);
    let ee = run_json(&[
        "enrich", "evaluate", ws_s, "--cache", cache_s, "--suite", suite_s, "--k", "3", "--json",
    ]);
    assert!(ee.get("evaluation").is_some());

    // `hybrid-eval --k`: passes clap parsing cleanly (no clap unknown-flag error).
    let he_out = bin()
        .args([
            "experiment",
            "hybrid-eval",
            ws_s,
            "--suite",
            suite_s,
            "--k",
            "3",
            "--json",
        ])
        .output()
        .unwrap();
    let he_stderr = String::from_utf8_lossy(&he_out.stderr);
    assert!(
        !he_stderr.contains("unexpected argument '--k'"),
        "hybrid-eval must accept --k alias; stderr={he_stderr}"
    );
    #[cfg(feature = "hybrid-rerank")]
    assert!(
        he_out.status.success(),
        "hybrid-eval --k must succeed under --features hybrid-rerank: stderr={he_stderr}"
    );
}

#[test]
fn t10_eval_cli_zero_cutoff_fails_closed_exit_2_via_aliases() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    init_git_workspace(&ws);
    let ws_s = ws.to_str().unwrap();

    let suite_path = dir.path().join("suite.json");
    fs::write(
        &suite_path,
        serde_json::to_string(&json!({
            "experiment_id": "exp-zero-cutoff",
            "rollback_ref": "git:HEAD",
            "tasks": []
        }))
        .unwrap(),
    )
    .unwrap();
    let suite_s = suite_path.to_str().unwrap();

    let cache_path = dir.path().join("enrich-cache.json");
    fs::write(&cache_path, "{}").unwrap();
    let cache_s = cache_path.to_str().unwrap();

    for bad_args in [
        vec![
            "experiment",
            "replay-ranker",
            ws_s,
            "--suite",
            suite_s,
            "--top-k",
            "0",
        ],
        vec![
            "experiment",
            "hybrid-eval",
            ws_s,
            "--suite",
            suite_s,
            "--k",
            "0",
        ],
        vec![
            "experiment",
            "context-eval",
            ws_s,
            "--suite",
            suite_s,
            "--k",
            "0",
        ],
        vec![
            "experiment",
            "context-eval",
            ws_s,
            "--suite",
            suite_s,
            "--top-k",
            "0",
        ],
        vec![
            "enrich", "evaluate", ws_s, "--cache", cache_s, "--suite", suite_s, "--k", "0",
        ],
    ] {
        let out = bin().args(&bad_args).output().unwrap();
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected fail-closed exit 2 for {bad_args:?}, got {:?}: stderr={}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn t4_procedure_run_persists_history_dry_run_skips_and_limit_bounds_exit_2() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    init_git_workspace(&ws);
    let ws_s = ws.to_str().unwrap();

    // 1. Write a declarative procedure spec targeting the fixture workspace (`primary`).
    let spec_path = dir.path().join("proc.json");
    let spec_json = json!({
        "schema_version": "2brain.procedure/v1",
        "id": "proc-t4-live",
        "title": "Persist live receipt",
        "required_grants": ["mutations", "procedures"],
        "dry_run": false,
        "steps": [
            {
                "op": "create_file",
                "repo": "primary",
                "path": "notes/proc_t4_out.md",
                "content": "---\ndescription: Procedure T4 created note for persistence test.\n---\n\nCreated with EXPECTED_T4_TOKEN.\n"
            }
        ],
        "postconditions": [
            { "kind": "file_exists", "repo": "primary", "path": "notes/proc_t4_out.md" },
            { "kind": "contains_text", "repo": "primary", "path": "notes/proc_t4_out.md", "needle": "EXPECTED_T4_TOKEN" }
        ]
    });
    fs::write(
        &spec_path,
        serde_json::to_string_pretty(&spec_json).unwrap(),
    )
    .unwrap();
    let spec_s = spec_path.to_str().unwrap();

    // 2. `2brain procedure run --dry-run` creates ZERO files in `.2brain/engine/runs/`.
    let dry_val = run_json(&[
        "procedure",
        "run",
        ws_s,
        spec_s,
        "--dry-run",
        "--grant",
        "mutations",
        "--grant",
        "procedures",
        "--json",
    ]);
    assert_eq!(dry_val["operation_outcome"], "preview");
    assert_eq!(dry_val["persisted"], false);
    assert!(dry_val.get("recorded_unix_ms").is_none());
    assert!(
        !ws.join(".2brain/engine/runs").exists(),
        "dry-run must never create .2brain/engine/runs/"
    );

    // 3. Live `2brain procedure run` persists receipt with persisted=true and recorded_unix_ms.
    let live_val = run_json(&[
        "procedure",
        "run",
        ws_s,
        spec_s,
        "--grant",
        "mutations",
        "--grant",
        "procedures",
        "--json",
    ]);
    assert_eq!(live_val["operation_outcome"], "committed");
    assert_eq!(live_val["postcondition_outcome"], "verified");
    assert_eq!(live_val["verified_success"], true);
    assert_eq!(live_val["persisted"], true);
    let ts_ms = live_val["recorded_unix_ms"].as_u64().unwrap();
    let sha = live_val["receipt_sha256"].as_str().unwrap();
    assert_eq!(sha.len(), 64);
    let expected_file = ws
        .join(".2brain/engine/runs")
        .join(format!("{ts_ms}-{}.json", &sha[..16]));
    assert!(
        expected_file.is_file(),
        "expected persisted receipt at {}",
        expected_file.display()
    );

    // 4. `2brain procedure history <ws> --limit 20 --in-process --json` matches schema & receipt.
    let hist = run_json(&[
        "procedure",
        "history",
        ws_s,
        "--limit",
        "20",
        "--in-process",
        "--json",
    ]);
    let schema = run_json(&["schema", "procedure", "history", "--json"]);
    assert_matches_schema(&schema, &hist);
    assert_eq!(hist["schema_version"], "2brain.run-receipt-history/v1");
    assert_eq!(hist["total"], 1);
    assert_eq!(hist["limit"], 20);
    assert_eq!(hist["truncated"], false);
    assert_eq!(hist["receipts"].as_array().unwrap().len(), 1);
    assert_eq!(hist["receipts"][0], live_val);

    // 5. `--limit 0` and `--limit 1001` fail closed with exit code 2.
    for bad_limit in ["0", "1001"] {
        let out = bin()
            .args([
                "procedure",
                "history",
                ws_s,
                "--limit",
                bad_limit,
                "--in-process",
                "--json",
            ])
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected exit 2 for --limit {bad_limit}, got {:?}: stderr={}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
