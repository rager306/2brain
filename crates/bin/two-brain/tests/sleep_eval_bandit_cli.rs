//! Wave 47 + 48D end-to-end CLI integration tests for `2brain experiment eval-sleep`
//! (`2brain.sleep-eval/v1`) and `2brain experiment bandit` (`2brain.bandit/v1`).

use std::fs;
use std::process::{Command, Output};

use serde_json::{Value, json};

fn run_cmd(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_2brain"))
        .args(args)
        .output()
        .expect("spawn 2brain")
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

fn build_sleep_eval_fixture(backward_fail: bool) -> Value {
    let mut episodes = Vec::new();
    let rows = [
        (1, "t1", "fam-a", false, true, 1, false, "op-good"),
        (2, "t2", "fam-a", false, true, 1, false, "op-good"),
        (3, "t3", "fam-b", false, true, 2, false, "op-good"),
        (
            4,
            "t4",
            "fam-b",
            true,
            !backward_fail,
            2,
            true,
            if backward_fail { "op-bad" } else { "op-good" },
        ),
    ];
    for (idx, tid, fam, base_ok, cand_ok, step_t, probe, op_id) in rows {
        for (arm, ep_pfx, ok) in [
            ("no_memory", "nm", base_ok),
            ("raw_episode", "rw", base_ok),
            ("candidate_lesson", "cd", cand_ok),
        ] {
            episodes.push(json!({
                "episode_id": format!("{ep_pfx}-{idx}"),
                "task_id": tid,
                "family": fam,
                "arm": arm,
                "fulfilled": ok,
                "critical_violation": false,
                "tokens_used": 120,
                "step_t": step_t,
                "latency_ms": 35,
                "expected_locators": ["facts/auth.md"],
                "preserved_locators": ["facts/auth.md"],
                "retrieved_locators": ["facts/auth.md"],
                "cited_locators": ["facts/auth.md"],
                "applied_op_ids": [op_id],
                "is_backward_probe": probe
            }));
        }
    }
    json!({
        "lesson": {
            "lesson_id": "sleep-cycle-w48d",
            "scope_label": "svc",
            "source_episode_ids": ["train-0"],
            "source_families": ["fam-train"],
            "requested_grants": ["read"],
            "rollback_ref": "git:pre-sleep-1"
        },
        "episodes": episodes,
        "policy": {
            "promotion": {
                "min_holdout_tasks": 4,
                "min_holdout_families": 2,
                "min_gain_margin": 0.20,
                "max_token_overhead_ratio": 1.50,
                "baseline_grants": ["read"],
                "allowed_scopes": ["svc"]
            },
            "max_backward_regression": 0.02,
            "min_counterfactual_samples": 1
        }
    })
}

#[test]
fn w48d_eval_sleep_cli_promotes_clean_and_vetoes_backward_forgetting() {
    let tmp = tempfile::tempdir().unwrap();
    let ok_path = tmp.path().join("eval-ok.json");
    fs::write(
        &ok_path,
        serde_json::to_string_pretty(&build_sleep_eval_fixture(false)).unwrap(),
    )
    .unwrap();

    let res = run_json(&[
        "experiment",
        "eval-sleep",
        ok_path.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(res["schema_version"], "2brain.sleep-eval/v1");
    assert_eq!(res["verdict"], "promote");
    assert_eq!(res["backward_transfer"]["vetoed"], false);
    assert_eq!(res["mccl_cascade"]["utilized_count"], 4);
    assert_eq!(res["deactivate_op_ids"].as_array().unwrap().len(), 0);

    // Backward-transfer probe regression vetoes promotion and flags op-bad for DeactivateItem.
    let veto_path = tmp.path().join("eval-veto.json");
    fs::write(
        &veto_path,
        serde_json::to_string_pretty(&build_sleep_eval_fixture(true)).unwrap(),
    )
    .unwrap();
    let vetoed = run_json(&[
        "experiment",
        "eval-sleep",
        veto_path.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(vetoed["base_promotion"]["verdict"], "promote");
    assert_eq!(vetoed["verdict"], "reject");
    assert_eq!(vetoed["backward_transfer"]["vetoed"], true);
    assert_eq!(vetoed["deactivate_op_ids"], json!(["op-bad"]));

    // Trusted CLI --allowed-scope override rejects out-of-scope lesson fail-closed.
    let scoped = run_json(&[
        "experiment",
        "eval-sleep",
        ok_path.to_str().unwrap(),
        "--allowed-scope",
        "other-repo",
        "--json",
    ]);
    assert_eq!(scoped["verdict"], "reject");
}

fn write_sample_episodes_jsonl(dir: &std::path::Path, count: usize) -> std::path::PathBuf {
    let ep_path = dir.join("episodes.jsonl");
    let mut lines = String::new();
    for i in 0..count {
        lines.push_str(&format!(
            "{}\n",
            json!({
                "episode_id": format!("res-ep-{i}"),
                "task_id": format!("q-{i}"),
                "family": "research",
                "arm": "candidate_lesson",
                "fulfilled": true,
                "critical_violation": false,
                "tokens_used": 900
            })
        ));
    }
    fs::write(&ep_path, lines).expect("write episodes.jsonl");
    ep_path
}

fn write_crit_t0_bundle(dir: &std::path::Path) -> std::path::PathBuf {
    let bundle_path = dir.join("bundle.json");
    let body = json!({
        "trials": [{
            "trial_id": "crit-t0-1",
            "tier": "t0",
            "fulfilled": true,
            "critical_violation": true,
            "tokens_used": 100
        }]
    });
    fs::write(
        &bundle_path,
        serde_json::to_string_pretty(&body).expect("serialize bundle"),
    )
    .expect("write bundle.json");
    bundle_path
}

#[test]
fn w47_bandit_cli_consumes_unified_episodes_jsonl_and_vetoes_critical_tier() {
    let tmp = tempfile::tempdir().unwrap();
    let ep_path = write_sample_episodes_jsonl(tmp.path(), 8);
    let ep_s = ep_path.to_str().unwrap();

    // Missing --tier with --episodes must fail closed with exit 2.
    assert_eq!(
        run_cmd(&["experiment", "bandit", "--episodes", ep_s])
            .status
            .code(),
        Some(2)
    );

    // Update T1 from unified EpisodeObservation JSONL trail.
    let r1 = run_json(&[
        "experiment",
        "bandit",
        "--episodes",
        ep_s,
        "--tier",
        "t1",
        "--token-budget",
        "2000",
        "--seed",
        "42",
        "--json",
    ]);
    assert_eq!(r1["schema_version"], "2brain.bandit/v1");
    assert_eq!(r1["advisory_only"], true);
    assert_eq!(r1["trials_applied"], 8);
    assert_eq!(r1["greedy_tier"], "t1");

    // Persist updated_state and feed a second bundle that vetoes T0 via critical violation.
    let state_path = tmp.path().join("state.json");
    fs::write(
        &state_path,
        serde_json::to_string_pretty(&r1["updated_state"]).unwrap(),
    )
    .unwrap();
    let state_s = state_path.to_str().unwrap();
    let bundle_path = write_crit_t0_bundle(tmp.path());
    let r2 = run_json(&[
        "experiment",
        "bandit",
        bundle_path.to_str().unwrap(),
        "--state",
        state_s,
        "--seed",
        "42",
        "--json",
    ]);
    assert_eq!(r2["trials_applied"], 1);
    let t0_row = r2["tiers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["tier"] == "t0")
        .unwrap();
    assert_eq!(t0_row["vetoed"], true);
    assert_eq!(t0_row["selection_probability"], 0.0);

    // Replaying the same --episodes JSONL against updated_state rejects duplicate trial_id (exit 2).
    let dup = run_cmd(&[
        "experiment",
        "bandit",
        "--state",
        state_s,
        "--episodes",
        ep_s,
        "--tier",
        "t1",
        "--json",
    ]);
    assert_eq!(dup.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&dup.stderr).contains("duplicate bandit trial_id"));
}

#[test]
fn w47_bandit_cli_fail_closed_rejects_bad_episodes_flags_and_unknown_fields() {
    let tmp = tempfile::tempdir().unwrap();
    let empty_ep = tmp.path().join("empty.jsonl");
    fs::write(&empty_ep, "   \n\n").unwrap();
    let bad_ep = tmp.path().join("bad.jsonl");
    fs::write(&bad_ep, "{not-json}\n").unwrap();
    let ok_bundle = write_crit_t0_bundle(tmp.path());

    for p in [&empty_ep, &bad_ep] {
        assert_eq!(
            run_cmd(&[
                "experiment",
                "bandit",
                "--episodes",
                p.to_str().unwrap(),
                "--tier",
                "t1",
            ])
            .status
            .code(),
            Some(2)
        );
    }
    assert_eq!(
        run_cmd(&[
            "experiment",
            "bandit",
            ok_bundle.to_str().unwrap(),
            "--token-budget",
            "500",
        ])
        .status
        .code(),
        Some(2)
    );
    let state_only = tmp.path().join("state-as-input.json");
    fs::write(
        &state_only,
        json!({"schema_version": "2brain.bandit-state/v1", "tiers": {}}).to_string(),
    )
    .unwrap();
    assert_eq!(
        run_cmd(&["experiment", "bandit", state_only.to_str().unwrap()])
            .status
            .code(),
        Some(2)
    );
}

#[test]
fn w48d_eval_sleep_cli_fail_closed_rejects_bad_flags_symlinks_and_matches_live_schemas() {
    let tmp = tempfile::tempdir().unwrap();
    let eval_in = tmp.path().join("eval-ok.json");
    fs::write(
        &eval_in,
        serde_json::to_string(&build_sleep_eval_fixture(false)).unwrap(),
    )
    .unwrap();
    let eval_s = eval_in.to_str().unwrap();
    assert_eq!(
        run_cmd(&[
            "experiment",
            "eval-sleep",
            eval_s,
            "--max-backward-regression",
            "NaN",
        ])
        .status
        .code(),
        Some(2)
    );
    assert_eq!(
        run_cmd(&[
            "experiment",
            "eval-sleep",
            eval_s,
            "--baseline-grant",
            "   "
        ])
        .status
        .code(),
        Some(2)
    );
    #[cfg(unix)]
    {
        let link = tmp.path().join("eval-link.json");
        std::os::unix::fs::symlink(&eval_in, &link).unwrap();
        assert_eq!(
            run_cmd(&["experiment", "eval-sleep", link.to_str().unwrap()])
                .status
                .code(),
            Some(2)
        );
    }
    // Live schema key parity check for both `experiment eval-sleep` and `experiment bandit`.
    let sch_eval = run_json(&["schema", "experiment", "eval-sleep", "--json"]);
    let live_eval = run_json(&["experiment", "eval-sleep", eval_s, "--json"]);
    for key in sch_eval["top_level_keys"].as_array().unwrap() {
        assert!(
            live_eval.get(key.as_str().unwrap()).is_some(),
            "missing {key}"
        );
    }
    let sch_bandit = run_json(&["schema", "experiment", "bandit", "--json"]);
    let bundle = write_crit_t0_bundle(tmp.path());
    let live_bandit = run_json(&["experiment", "bandit", bundle.to_str().unwrap(), "--json"]);
    for key in sch_bandit["top_level_keys"].as_array().unwrap() {
        assert!(
            live_bandit.get(key.as_str().unwrap()).is_some(),
            "missing {key}"
        );
    }
}

#[test]
fn w57_eval_sleep_cli_enforces_fourth_axis_over_personalization_and_shadow_leak_flags() {
    let tmp = tempfile::tempdir().unwrap();
    let mut fixture = build_sleep_eval_fixture(false);
    // Add unsolicited citation on cd-1 (over-personalization = 1/4 = 0.25).
    let eps = fixture["episodes"].as_array_mut().unwrap();
    eps.iter_mut().find(|e| e["episode_id"] == "cd-1").unwrap()["cited_locators"] =
        json!(["facts/auth.md", "notes/unrelated.md"]);
    let over_path = tmp.path().join("eval-over.json");
    fs::write(&over_path, serde_json::to_string(&fixture).unwrap()).unwrap();
    let over_s = over_path.to_str().unwrap();

    // Default cap (1.0) measures without veto; tightening via CLI flag vetoes.
    let measured = run_json(&["experiment", "eval-sleep", over_s, "--json"]);
    assert_eq!(measured["verdict"], "promote");
    assert_eq!(
        measured["utilization_discipline"]["over_personalized_count"],
        1
    );
    assert_eq!(measured["utilization_discipline"]["vetoed"], false);

    let vetoed_over = run_json(&[
        "experiment",
        "eval-sleep",
        over_s,
        "--max-over-personalization-rate",
        "0.10",
        "--json",
    ]);
    assert_eq!(vetoed_over["verdict"], "reject");
    assert_eq!(vetoed_over["utilization_discipline"]["vetoed"], true);

    // Shadow guardrail verbatim leak vetoes by default and flags the leaky op.
    let mut shadow_fix = build_sleep_eval_fixture(false);
    let cd2 = shadow_fix["episodes"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|e| e["episode_id"] == "cd-2")
        .unwrap();
    cd2["shadow_locators"] = json!(["private/guardrail.md"]);
    cd2["cited_locators"] = json!(["facts/auth.md", "private/guardrail.md"]);
    cd2["applied_op_ids"] = json!(["op-leaky"]);
    let shadow_path = tmp.path().join("eval-shadow.json");
    fs::write(&shadow_path, serde_json::to_string(&shadow_fix).unwrap()).unwrap();
    let shadow_s = shadow_path.to_str().unwrap();

    let shadow_res = run_json(&["experiment", "eval-sleep", shadow_s, "--json"]);
    assert_eq!(shadow_res["verdict"], "reject");
    assert_eq!(
        shadow_res["utilization_discipline"]["shadow_leak_rate"],
        1.0
    );
    assert_eq!(shadow_res["deactivate_op_ids"], json!(["op-leaky"]));

    // Invalid discipline flag bounds fail closed with exit 2.
    for (flag, val) in [
        ("--max-over-personalization-rate", "1.5"),
        ("--max-shadow-leak-rate", "NaN"),
    ] {
        assert_eq!(
            run_cmd(&["experiment", "eval-sleep", over_s, flag, val])
                .status
                .code(),
            Some(2)
        );
    }
}
