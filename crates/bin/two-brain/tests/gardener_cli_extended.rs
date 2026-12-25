#![cfg(feature = "gardener")]
//! Wave 43.5 extended E2E CLI tests closing all 7 untested scenarios plus
//! multi-judge (`SystemOne`, `GeminiDecisions`), multimodal DLP, 3 FSM modes,
//! `Agreement Gate`, `R12` negative memory suppression, and P0 security/accounting regressions.

use std::convert::Infallible;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::net::TcpListener;

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_2brain"))
}

fn run_json(args: &[&str]) -> Value {
    let out = bin().args(args).output().expect("spawn 2brain");
    assert!(
        out.status.success(),
        "2brain {} failed (code={:?})\nstderr={}",
        args.join(" "),
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("valid json stdout")
}

fn run_cmd_json(envs: &[(&str, &str)], args: &[&str]) -> Value {
    let mut cmd = bin();
    for &(k, v) in envs {
        cmd.env(k, v);
    }
    let out = cmd.args(args).output().expect("spawn 2brain");
    assert!(
        out.status.success(),
        "2brain {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("valid json stdout")
}

fn git_in(root: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .expect("git");
    assert!(out.status.success(), "git {:?} failed", args);
    String::from_utf8_lossy(&out.stdout).to_string()
}

fn init_vault(root: &Path, notes: &[(&str, &str)]) {
    fs::create_dir_all(root.join(".2brain")).expect("create .2brain dir");
    fs::create_dir_all(root.join("type")).expect("create type dir");
    fs::write(
        root.join(".2brain/repo.yaml"),
        "name: primary\nrole: primary\ndeps: []\n",
    )
    .expect("write repo.yaml");
    fs::write(
        root.join("type/note.type.yaml"),
        "fields:\n  description: String\n  topics?: String[]\n",
    )
    .expect("write note.type.yaml");
    for &(rel, body) in notes {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().expect("note parent dir")).expect("create note parent");
        fs::write(p, body).expect("write fixture note");
    }
    git_in(root, &["init", "-q"]);
    git_in(root, &["config", "user.email", "test@2brain.local"]);
    git_in(root, &["config", "user.name", "Test"]);
    git_in(root, &["add", "."]);
    git_in(root, &["commit", "-q", "-m", "init"]);
}

#[derive(Clone)]
struct ReqLog {
    path: String,
}

async fn spawn_mock<F>(handler: F) -> (SocketAddr, Arc<Mutex<Vec<ReqLog>>>)
where
    F: Fn(&str, &Value) -> (u16, Value) + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock listener");
    let addr = listener.local_addr().expect("mock local_addr");
    let logs = Arc::new(Mutex::new(Vec::new()));
    let handler = Arc::new(handler);
    let logs_c = Arc::clone(&logs);
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let h = Arc::clone(&handler);
            let l = Arc::clone(&logs_c);
            tokio::spawn(async move {
                let svc = service_fn(move |req: Request<hyper::body::Incoming>| {
                    let h = Arc::clone(&h);
                    let l = Arc::clone(&l);
                    async move {
                        let path = req.uri().path().to_owned();
                        let bytes = req
                            .into_body()
                            .collect()
                            .await
                            .expect("collect mock body")
                            .to_bytes();
                        let body_str = String::from_utf8_lossy(&bytes).to_string();
                        let val: Value = serde_json::from_str(&body_str).unwrap_or(Value::Null);
                        l.lock()
                            .expect("lock mock logs")
                            .push(ReqLog { path: path.clone() });
                        let (st, reply) = h(&path, &val);
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(st)
                                .body(Full::new(Bytes::from(reply.to_string())))
                                .expect("build mock response"),
                        )
                    }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });
    (addr, logs)
}

fn mock_decisions_reply(body: &Value, score: f64) -> Value {
    let mut answers = Vec::new();
    for q in body["questions"].as_array().into_iter().flatten() {
        let qname = q["name"].as_str().unwrap_or("needs_improvement");
        if q["type"].as_str() == Some("score") {
            answers.push(json!({
                "type": "score",
                "name": qname,
                "score": score,
                "probabilities": [{"value": 1, "probability": 0.5}, {"value": 3, "probability": 0.5}]
            }));
        } else {
            answers.push(json!({"type": "predicate", "name": qname, "probability": 0.95}));
        }
    }
    json!({"answers": answers, "usage": {"input_tokens": 100, "output_tokens": 0, "total_tokens": 100}})
}

fn mock_chat_reply(content: &str) -> Value {
    json!({
        "choices": [{"index": 0, "finish_reason": "stop", "message": {"role": "assistant", "content": content}}],
        "usage": {"prompt_tokens": 50, "completion_tokens": 20, "total_tokens": 70}
    })
}

fn mock_anthropic_reply(text: &str) -> Value {
    json!({
        "model": "mock-anthropic",
        "content": [{"type": "text", "text": text}],
        "stop_reason": "end_turn",
        "usage": {"input_tokens": 100, "output_tokens": 50}
    })
}

fn run_intake_dry(
    envs: &[(&str, &str)],
    (ws, pol, stage): (&Path, &Path, &Path),
    extra: &[&str],
) -> Value {
    let mut args = vec![
        "garden",
        "intake",
        ws.to_str().expect("ws utf8"),
        "--policy",
        pol.to_str().expect("policy utf8"),
        "--stage-dir",
        stage.to_str().expect("stage utf8"),
        "--dry-run",
        "--json",
    ];
    args.extend_from_slice(extra);
    run_cmd_json(envs, &args)
}

fn spawn_hold_decisions_mock(
    rt: &tokio::runtime::Runtime,
) -> (SocketAddr, Arc<Mutex<Vec<ReqLog>>>) {
    rt.block_on(spawn_mock(|path, body| {
        if path == "/v1/decisions" {
            let input = body["input"].as_str().unwrap_or("");
            (200, mock_decisions_reply(body, if input.contains("HOLD_THIS") { 1.5 } else { 3.5 }))
        } else {
            (200, mock_chat_reply("---\ntype: note\ndescription: Refined caching note.\n---\n\nRefined body explaining caching semantics cleanly.\n"))
        }
    }))
}

fn setup_resume_fixture(root: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let (ws, pol, stage) = (root.join("ws"), root.join("pol.yaml"), root.join("stage"));
    init_vault(
        &ws,
        &[
            (
                "inbox/a-first.md",
                "---\ntype: note\ndescription: Caching overview\n---\n\nOriginal note explaining caching semantics cleanly.\n",
            ),
            (
                "inbox/b-second.md",
                "---\ntype: note\ndescription: Held draft note\n---\n\nHOLD_THIS draft has inconclusive judge signal for review.\n",
            ),
        ],
    );
    fs::write(&pol, "schema: 2brain.gardener-policy/v1\nproviders:\n  local:\n    kind: openai-compatible\n    endpoint_ref: mock\n    model: m1\n").expect("write policy yaml");
    (ws, pol, stage)
}

#[test]
fn checkpoint_resume_preserves_prior_runs_and_garden_review_reports_holds() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (addr, logs) = spawn_hold_decisions_mock(&rt);
    let tmp = tempfile::tempdir().unwrap();
    let (ws, pol, stage) = setup_resume_fixture(tmp.path());
    let ep = format!("http://{addr}");

    let p1 = run_intake_dry(
        &[],
        (&ws, &pol, &stage),
        &["--local-endpoint", &ep, "--limit", "1"],
    );
    assert_eq!(p1["promoted"], 1);
    let calls_p1 = logs.lock().unwrap().len();

    let p2 = run_json(&[
        "garden",
        "resume",
        ws.to_str().unwrap(),
        "--policy",
        pol.to_str().unwrap(),
        "--stage-dir",
        stage.to_str().unwrap(),
        "--local-endpoint",
        &ep,
        "--dry-run",
        "--json",
    ]);
    assert_eq!(
        (
            p2["skipped"].as_u64(),
            p2["held"].as_u64(),
            logs.lock().unwrap().len() - calls_p1
        ),
        (Some(1), Some(1), 1)
    );
    assert_eq!(
        fs::read_to_string(stage.join("checkpoint.jsonl"))
            .unwrap()
            .lines()
            .count(),
        2
    );
    let rev = run_json(&[
        "garden",
        "review",
        ws.to_str().unwrap(),
        "--stage-dir",
        stage.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(
        (rev["schema_version"].as_str(), rev["total_held"].as_u64()),
        (Some("2brain.garden-review/v1"), Some(1))
    );
}

fn mock_systemone_ok_reply(body: &Value) -> Value {
    let mut answers = serde_json::Map::new();
    for (k, qv) in body["questions"].as_object().into_iter().flatten() {
        let ans = match qv["type"].as_str() {
            Some("score") => json!({"type": "score", "score": 3.5, "confidence": 0.9}),
            Some("choice") => {
                let first = qv["choices"][0]["key"].as_str().unwrap_or("note");
                json!({"type": "choice", "choice": first, "confidence": 0.9})
            }
            _ => json!({"type": "noul", "noul": 0.92, "confidence": 0.92}),
        };
        answers.insert(k.clone(), ans);
    }
    json!({"answers": answers, "usage": {"input_tokens": 1000, "output_tokens": 0, "total_tokens": 1000}})
}

#[test]
fn multi_stage_gate_and_systemone_drive_anthropic_generation() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (addr, logs) = rt.block_on(spawn_mock(|path, body| {
        if path == "/v1/systemone" {
            return (200, mock_systemone_ok_reply(body));
        }
        (200, mock_anthropic_reply("---\ntype: note\ndescription: Multi-stage retry note.\n---\n\nMulti-stage note covering retries cleanly without data loss.\n"))
    }));

    let tmp = tempfile::tempdir().unwrap();
    let (ws, pol) = (tmp.path().join("ws"), tmp.path().join("pol.yaml"));
    init_vault(
        &ws,
        &[(
            "inbox/item.md",
            "---\ntype: note\ndescription: Retry behavior summary.\n---\n\nDetailed note covering exponential backoff and retry budgets.\n",
        )],
    );
    fs::write(
        &pol,
        r#"schema: 2brain.gardener-policy/v1
fsm:
  entry_stage: triage
  stages:
    triage:
      role: gate
      decision_questions:
        - {key: keep_note, prompt: "Promote?", kind: predicate}
      gate: {predicate_gte: {key: keep_note, min: 0.7}}
    refine:
      prompt_template: "Refine: {{path}}"
      gate:
        and: [{local_valid: true}, {score_gte: {key: clarity_custom, min: 3.5}}]
  transitions:
    triage: {on_pass: refine, on_fail: hold, on_skip: skip}
    refine: {on_pass: ready}
providers:
  local: {kind: anthropic, endpoint_ref: mock_local, model: mock-anth, input_price_per_mtok: 1.0, output_price_per_mtok: 2.0}
  judge: {kind: systemone, endpoint_ref: mock_sys1, model: subq-snap-1.3, input_price_per_mtok: 0.04}
"#,
    ).unwrap();
    let ep = format!("http://{addr}");
    let rep = run_intake_dry(
        &[
            ("TWOBRAIN_ENDPOINT_MOCK_SYS1", &ep),
            ("TWOBRAIN_ENDPOINT_MOCK_LOCAL", &ep),
        ],
        (&ws, &pol, &tmp.path().join("st")),
        &[],
    );
    assert_eq!(rep["promoted"], 1);
    assert!(rep["cost_usd"].as_f64().unwrap() > 0.0);
    let paths: Vec<String> = logs
        .lock()
        .unwrap()
        .iter()
        .map(|l| l.path.clone())
        .collect();
    assert!(
        paths.contains(&"/v1/systemone".to_owned()) && paths.contains(&"/v1/messages".to_owned())
    );
}

#[test]
fn anthropic_stage_c_cannot_overwrite_source_coverage_and_budget_hold_keeps_cost() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let long_src = "Deterministic source phrase alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu nu xi omicron pi rho sigma tau upsilon phi chi psi omega.";
    let (addr, _) = rt.block_on(spawn_mock(move |path, body| {
        if path == "/v1/systemone" {
            return (200, mock_systemone_ok_reply(body));
        }
        let prompt = body["messages"][0]["content"].as_str().unwrap_or("");
        if prompt.contains("<staged_note>") {
            return (200, mock_anthropic_reply(r#"{"predicates": {}, "scores": {"source_coverage": 5.0, "clarity_custom": 4.2}, "choices": {}, "confidences": {"clarity_custom": 0.9}}"#));
        }
        (200, mock_anthropic_reply("---\ntype: note\ndescription: Unrelated rewrite\n---\n\nCompletely unrelated output words one two three four five six.\n"))
    }));

    let tmp = tempfile::tempdir().unwrap();
    let (ws, ep) = (tmp.path().join("ws"), format!("http://{addr}"));
    init_vault(
        &ws,
        &[(
            "inbox/item.md",
            &format!("---\ntype: note\ndescription: Source note.\n---\n\n{long_src}\n"),
        )],
    );
    let (pol_bias, pol_cost) = (
        tmp.path().join("pol-bias.yaml"),
        tmp.path().join("pol-cost.yaml"),
    );
    fs::write(
        &pol_bias,
        "schema: 2brain.gardener-policy/v1\nfsm:\n  entry_stage: refine\n  budget: {max_generation_attempts: 1}\n  stages:\n    refine:\n      prompt_template: \"Refine: {{path}}\"\n      decision_questions: []\n      gate: {and: [{local_valid: true}, {score_gte: {key: clarity_custom, min: 3.5}}, {score_gte: {key: source_coverage, min: 0.9}}]}\n  transitions: {refine: {on_pass: ready}}\nproviders:\n  local: {kind: anthropic, endpoint_ref: mock_l, model: m-anth, input_price_per_mtok: 100.0, output_price_per_mtok: 100.0}\n",
    ).unwrap();
    let bias_rep = run_intake_dry(
        &[("TWOBRAIN_ENDPOINT_MOCK_L", &ep)],
        (&ws, &pol_bias, &tmp.path().join("s1")),
        &[],
    );
    assert_eq!(bias_rep["held"], 1);
    assert!(bias_rep["cost_usd"].as_f64().unwrap() > 0.0);

    fs::write(
        &pol_cost,
        "schema: 2brain.gardener-policy/v1\nfsm:\n  budget: {max_cost_usd: 0.0001}\nproviders:\n  local: {kind: anthropic, endpoint_ref: mock_l, model: m-anth, input_price_per_mtok: 500.0}\n  judge: {kind: systemone, endpoint_ref: mock_l, model: subq-snap-1.3, input_price_per_mtok: 500.0}\n",
    ).unwrap();
    let budget_rep = run_intake_dry(
        &[("TWOBRAIN_ENDPOINT_MOCK_L", &ep)],
        (&ws, &pol_cost, &tmp.path().join("s2")),
        &[],
    );
    assert_eq!(budget_rep["held"], 1);
    assert_eq!(budget_rep["items"][0]["reasons"][0], "cost_budget_exceeded");
    assert!(budget_rep["cost_usd"].as_f64().unwrap() > 0.0001);
}

#[test]
fn destination_collision_routes_duplicate_to_hold_and_pure_fsm_runs_offline() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    init_vault(
        &ws,
        &[
            (
                "inbox/same.md",
                "---\ntype: note\ndescription: First colliding note about retries.\n---\n\nExponential backoff with jitter avoids thundering herds across distributed Rust workers.\n",
            ),
            (
                "inbox/knowledge/same.md",
                "---\ntype: note\ndescription: Second colliding note about databases.\n---\n\nWrite-ahead logging and B-tree page checksums ensure crash recovery in embedded engines.\n",
            ),
        ],
    );
    let stage = tmp.path().join("stage");
    let out = run_json(&[
        "garden",
        "intake",
        ws.to_str().unwrap(),
        "--dir",
        "inbox",
        "--dest",
        "knowledge",
        "--mode",
        "pure-fsm",
        "--stage-dir",
        stage.to_str().unwrap(),
        "--dry-run",
        "--json",
    ]);
    assert_eq!(out["mode"], "pure-fsm");
    assert_eq!(out["promoted"], 1);
    assert_eq!(out["held"], 1);
    let hold_text = fs::read_to_string(stage.join("hold.jsonl")).unwrap();
    assert!(hold_text.contains("duplicate_promotion_destination:knowledge/same.md"));
}

#[test]
fn unparseable_staged_markdown_fails_closed_in_rehearsal() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (addr, _) = rt.block_on(spawn_mock(|path, body| {
        if path == "/v1/decisions" {
            (200, mock_decisions_reply(body, 3.5))
        } else {
            (200, mock_chat_reply("---\ntype: note\ndescription: Broken\n  bad: [unclosed\n---\n\nBroken candidate.\n"))
        }
    }));

    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    init_vault(
        &ws,
        &[(
            "inbox/bad.md",
            "---\ntype: note\ndescription: Good note before rewrite.\n---\n\nOriginal note content explaining safe rollback gates cleanly.\n",
        )],
    );
    let pol = tmp.path().join("pol.yaml");
    fs::write(
        &pol,
        "schema: 2brain.gardener-policy/v1\nproviders:\n  local:\n    kind: openai-compatible\n    endpoint_ref: mock\n    model: m\n",
    ).unwrap();
    let _ = bin()
        .args([
            "garden",
            "intake",
            ws.to_str().unwrap(),
            "--policy",
            pol.to_str().unwrap(),
            "--stage-dir",
            tmp.path().join("stage").to_str().unwrap(),
            "--local-endpoint",
            &format!("http://{addr}"),
            "--apply",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(git_in(&ws, &["tag"]).trim().is_empty());
    assert!(ws.join("inbox/bad.md").is_file());
}

#[test]
fn bench_judges_mock_measures_kappa_ece_and_agreement_gate_and_multimodal_dlp() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (addr, _) = rt.block_on(spawn_mock(|path, body| {
        let p = if path == "/v1/systemone" { 0.85 } else { 0.90 };
        let q_len = body["questions"].as_object().map_or(0, |m| m.len());
        let answers = if q_len == 1 {
            json!({"attachment_legible": {"type": "noul", "noul": 0.95, "confidence": 0.95}})
        } else {
            json!({
                "stale_description": {"type": "noul", "noul": p, "confidence": p},
                "type": {"type": "choice", "choice": "pattern", "probabilities": {"pattern": 0.8, "claim": 0.2}, "confidence": 0.8},
                "duplicate": {"type": "noul", "noul": 0.1, "confidence": 0.9}
            })
        };
        (200, json!({"answers": answers, "usage": {"total_input_tokens": 50, "total_output_tokens": 0, "total_tokens": 50}}))
    }));

    let tmp = tempfile::tempdir().unwrap();
    let labels = tmp.path().join("labels.json");
    let excerpt = "Body excerpt explaining deterministic verification patterns cleanly.".repeat(4);
    fs::write(
        &labels,
        json!({
            "sampling": "mock",
            "notes": [
                {"path": "a.md", "type": "pattern", "description": "Pattern note", "excerpt": excerpt, "labels": {"stale_description": {"value": "no"}, "type": {"value": "pattern"}, "duplicate_of": {"value": null}}, "duplicate_candidate": {"description": "Other", "excerpt": excerpt}},
                {"path": "b.md", "type": "claim", "description": "Wrong desc", "excerpt": excerpt, "labels": {"stale_description": {"value": "yes"}, "type": {"value": "claim"}, "duplicate_of": {"value": null}}, "duplicate_candidate": {"description": "Other", "excerpt": excerpt}}
            ]
        }).to_string(),
    ).unwrap();

    let (ep, media_file) = (format!("http://{addr}"), tmp.path().join("sample.png"));
    fs::write(&media_file, b"\x89PNG\r\n\x1a\nMOCK").unwrap();
    let blocked = bin()
        .env("SUBQ_API_KEY", "test-subq-key")
        .args([
            "garden",
            "bench-judges",
            labels.to_str().unwrap(),
            "--judge",
            &format!("subq:subq-snap-1.3:{ep}"),
            "--media-smoke",
            media_file.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(blocked.status.code(), Some(2));

    let rep = run_cmd_json(
        &[
            ("SUBQ_API_KEY", "test-subq-key"),
            ("GEMINI_API_KEY", "test-gemini-key"),
        ],
        &[
            "garden",
            "bench-judges",
            labels.to_str().unwrap(),
            "--judge",
            &format!("subq:subq-snap-1.3:{ep}"),
            "--judge",
            &format!("gemini:gemini-decision-1:{ep}"),
            "--media-smoke",
            media_file.to_str().unwrap(),
            "--allow-multimodal-cloud-egress",
            "--json",
        ],
    );
    assert_eq!(rep["agreement_gate"]["enabled"], true);
    assert_eq!(rep["judges"][0]["media_smoke"]["status"], "ok");
    assert!(rep["judges"][0]["tasks"]["duplicate"]["cohens_kappa"].is_number());
}

#[test]
fn fsm_judge_mode_and_agreement_gate_resolve_gray_zone_and_hold_disagreement() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (addr, logs) = rt.block_on(spawn_mock(|path, body| {
        let txt = body["input"].as_str().or_else(|| body["state"].as_str()).unwrap_or("");
        let p = if path == "/v1/systemone" { 0.55 } else if txt.contains("DISAGREE") { 0.45 } else { 0.95 };
        (200, json!({"answers": {"keep_note": {"type": "noul", "noul": p, "confidence": 0.9}}, "usage": {"total_input_tokens": 80, "total_output_tokens": 0, "total_tokens": 80}}))
    }));

    let tmp = tempfile::tempdir().unwrap();
    let (ws, pol, stage, ep) = (
        tmp.path().join("ws"),
        tmp.path().join("pol.yaml"),
        tmp.path().join("stage"),
        format!("http://{addr}"),
    );
    init_vault(
        &ws,
        &[
            (
                "inbox/a-agree.md",
                "---\ntype: note\ndescription: Agree note\n---\n\nSubstantial note body explaining cross-family agreement gating cleanly.\n",
            ),
            (
                "inbox/b-disagree.md",
                "---\ntype: note\ndescription: Disagree note\n---\n\nDISAGREE note body staying inconclusive after cross-family check.\n",
            ),
        ],
    );
    fs::write(
        &pol,
        "schema: 2brain.gardener-policy/v1\nfsm:\n  entry_stage: triage\n  thresholds: {decision_go_min: 0.70, decision_skip_max: 0.30, min_confidence: 0.50}\n  stages:\n    triage:\n      role: gate\n      decision_questions: [{key: keep_note, prompt: \"Promote?\", kind: predicate}]\n      gate: {predicate_gte: {key: keep_note, min: 0.70}}\n  transitions: {triage: {on_pass: ready, on_fail: hold, on_skip: skip}}\nproviders:\n  judge: {kind: systemone, endpoint_ref: mock_p, model: subq-snap-1.3}\n  judge_secondary: {kind: gemini-decisions, endpoint_ref: mock_s, model: gemini-decision-1}\n",
    ).unwrap();
    let rep = run_intake_dry(
        &[
            ("TWOBRAIN_ENDPOINT_MOCK_P", &ep),
            ("TWOBRAIN_ENDPOINT_MOCK_S", &ep),
        ],
        (&ws, &pol, &stage),
        &["--mode", "fsm-judge"],
    );
    assert_eq!(
        (
            rep["mode"].as_str(),
            rep["promoted"].as_u64(),
            rep["held"].as_u64()
        ),
        (Some("fsm-judge"), Some(1), Some(1))
    );
    assert!(
        !logs
            .lock()
            .unwrap()
            .iter()
            .any(|l| l.path == "/v1/chat/completions")
    );
    assert!(
        fs::read_to_string(stage.join("checkpoint.jsonl"))
            .unwrap()
            .contains("agree_after_gray_zone")
    );
}

fn spawn_broken_link_mock(rt: &tokio::runtime::Runtime) -> (SocketAddr, Arc<Mutex<Vec<ReqLog>>>) {
    rt.block_on(spawn_mock(|path, body| {
        if path == "/v1/decisions" {
            (200, mock_decisions_reply(body, 3.5))
        } else {
            (200, mock_chat_reply("---\ntype: note\ndescription: Broken link rewrite\n---\n\nLinks [[nonexistent-broken-target]].\n"))
        }
    }))
}

#[test]
fn r12_requires_valid_hex_fingerprint_and_rehearsal_blocks_broken_link() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (addr, logs) = spawn_broken_link_mock(&rt);
    let tmp = tempfile::tempdir().unwrap();
    let (ws, ep, pol) = (
        tmp.path().join("ws"),
        format!("http://{addr}"),
        tmp.path().join("pol.yaml"),
    );
    init_vault(
        &ws,
        &[(
            "inbox/item.md",
            "---\ntype: note\ndescription: Clean draft\n---\n\nSubstantial draft without broken links so baseline has zero warnings.\n",
        )],
    );
    fs::write(&pol, "schema: 2brain.gardener-policy/v1\nproviders:\n  local:\n    kind: openai-compatible\n    endpoint_ref: mock\n    model: m\n").unwrap();

    let s1 = tmp.path().join("s1");
    let fail = bin()
        .args([
            "garden",
            "intake",
            ws.to_str().unwrap(),
            "--policy",
            pol.to_str().unwrap(),
            "--stage-dir",
            s1.to_str().unwrap(),
            "--local-endpoint",
            &ep,
            "--apply",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(!fail.status.success() && git_in(&ws, &["tag"]).trim().is_empty());

    fs::create_dir_all(ws.join(".2brain/engine")).unwrap();
    let r12_path = ws.join(".2brain/engine/review-decisions.jsonl");
    fs::write(&r12_path, format!("{}\n", json!({"id": "inbox/item.md", "target_kind": "note", "decision": "dismiss", "rationale": "empty fp", "decided_at": "unix:1700000000", "evidence_fingerprint": ""}))).unwrap();
    assert_eq!(
        run_intake_dry(
            &[],
            (&ws, &pol, &tmp.path().join("s2")),
            &["--local-endpoint", &ep]
        )["skipped"],
        0
    );

    let cp_line = fs::read_to_string(s1.join("checkpoint.jsonl")).unwrap();
    let fp16 =
        &serde_json::from_str::<Value>(cp_line.lines().next().unwrap()).unwrap()["note_hash"]
            .as_str()
            .unwrap()[..16]
            .to_owned();
    fs::write(&r12_path, format!("{}\n", json!({"id": "primary::inbox/item.md", "target_kind": "note", "decision": "dismiss", "rationale": "valid fp", "decided_at": "unix:1700000000", "evidence_fingerprint": fp16}))).unwrap();
    let calls_before = logs.lock().unwrap().len();
    let skipped = run_intake_dry(
        &[],
        (&ws, &pol, &tmp.path().join("s3")),
        &["--local-endpoint", &ep],
    );
    assert_eq!(
        (skipped["skipped"].as_u64(), logs.lock().unwrap().len()),
        (Some(1), calls_before)
    );
}

fn setup_two_repo_actualize_ws(ws: &Path) {
    let primary = ws.join("primary");
    let secret = ws.join("secret");
    init_vault(
        &primary,
        &[
            (
                "spec.md",
                "---\ntype: note\ndescription: Upstream spec\n---\n\nLive spec content.\n",
            ),
            (
                "guide.md",
                "---\ntype: note\ndescription: Derived guide\nsource_note: spec.md\nsource_sha256: \"deadbeef11111111\"\n---\n\nDerived from [[spec]].\n",
            ),
            (
                "synth.md",
                "---\ntype: note\ndescription: Synthesis depending on guide\n---\n\nSummarizes [[guide]].\n",
            ),
            (
                "canon.md",
                "---\ntype: principle\ndescription: Durable rule\nfreshness: transient\ndate: \"2020-01-01\"\n---\n\nDurable rule.\n",
            ),
            (
                "old-note.md",
                "---\ntype: note\ndescription: Stale transient note\nfreshness: transient\ndate: \"2020-01-01\"\n---\n\nTransient note.\n",
            ),
        ],
    );
    fs::write(primary.join("type/note.type.yaml"), "fields:\n  description: String\n  topics?: String[]\n  freshness?: String\n  date?: String\n  source_note?: String\n  source_sha256?: String\n").expect("write note.type.yaml");
    fs::write(primary.join("type/principle.type.yaml"), "extends: note\n")
        .expect("write principle.type.yaml");
    fs::create_dir_all(secret.join(".2brain")).expect("create secret .2brain");
    fs::write(
        secret.join(".2brain/repo.yaml"),
        "name: secret\nrole: dependency\ndeps: []\n",
    )
    .expect("write secret repo.yaml");
    fs::write(secret.join("dep.md"), "---\ntype: note\ndescription: Secret dep\nfreshness: transient\ndate: \"2020-01-01\"\n---\n\nDepends on [[primary::guide]].\n").expect("write dep.md");
    fs::write(ws.join("workspace.yaml"), "members:\n  - name: primary\n    path: primary\n    role: own\n  - name: secret\n    path: secret\n    role: dependency\n").expect("write workspace.yaml");
}

#[test]
fn wave44_actualize_cli_source_drift_retree_cascade_and_repo_isolation() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    setup_two_repo_actualize_ws(&ws);

    let rep = run_json(&[
        "actualize",
        ws.to_str().unwrap(),
        "--repo",
        "primary",
        "--as-of",
        "2026-06-01",
        "--in-process",
        "--json",
    ]);
    let items = rep["actualization"]["items"].as_array().unwrap();
    assert!(!items.iter().any(|i| i["locator"]["repo"] == "secret"));
    assert!(!items.iter().any(|i| i["locator"]["path"] == "canon.md"));
    assert!(items.iter().any(|i| i["locator"]["path"] == "guide.md"
        && i["recommended_action"] == "revalidate_against_sources"));
    assert!(items.iter().any(|i| i["locator"]["path"] == "synth.md"));
    assert!(
        rep["actualization"]["summary"]["cascade_invalidated"]
            .as_u64()
            .unwrap()
            >= 1
    );
    assert!(
        rep["actualization"]["summary"]["durable_protected"]
            .as_u64()
            .unwrap()
            >= 1
    );

    // P0 regression: `garden hygiene --repo <dependency> --apply` must fail closed without writes.
    let dep_out = bin()
        .args([
            "garden",
            "hygiene",
            ws.to_str().unwrap(),
            "--repo",
            "secret",
            "--apply",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        !dep_out.status.success(),
        "dependency repo hygiene --apply must fail closed"
    );
    assert!(
        !fs::read_to_string(ws.join("secret/dep.md"))
            .unwrap()
            .contains("freshness: stale")
    );
}

fn extend_note_schema_and_commit(ws: &Path, extra_fields: &str) {
    fs::write(
        ws.join("type/note.type.yaml"),
        format!("fields:\n  description: String\n{extra_fields}"),
    )
    .expect("write extended note.type.yaml");
    git_in(ws, &["add", "."]);
    git_in(ws, &["commit", "-q", "-m", "extend note schema"]);
}

fn init_hygiene_apply_fixture(ws: &Path) {
    init_vault(
        ws,
        &[
            (
                "knowledge/stale.md",
                "---\ntype: note\ndescription: Old transient note\nmeta:\n  freshness: high\nfreshness: transient\ndate: \"2020-01-01\"\n---\n\nStale transient content.\n",
            ),
            (
                "knowledge/flow.md",
                "---\n{type: note, description: Flow YAML, freshness: transient, date: \"2020-01-01\"}\n---\n\nFlow-root note.\n",
            ),
            (
                "knowledge/source.md",
                "---\ntype: note\ndescription: Upstream source\n---\n\nUpstream content.\n",
            ),
            (
                "knowledge/drift.md",
                "---\ntype: note\ndescription: Drifted note\nsource_note: knowledge/source.md\nsource_sha256: \"deadbeef11111111\"\n---\n\nDrifted synthesis.\n",
            ),
        ],
    );
    extend_note_schema_and_commit(
        ws,
        "  meta?: Any\n  freshness?: String\n  date?: String\n  source_note?: String\n  source_sha256?: String\n",
    );
}

#[test]
fn wave44_garden_hygiene_emit_procedure_findings_and_apply() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    init_hygiene_apply_fixture(&ws);

    let proc_path = tmp.path().join("hygiene-proc.json");
    let hygiene = run_json(&[
        "garden",
        "hygiene",
        ws.to_str().unwrap(),
        "--as-of",
        "2026-06-01",
        "--emit-procedure",
        proc_path.to_str().unwrap(),
        "--emit-findings",
        "--apply",
        "--json",
    ]);
    assert!(proc_path.is_file() && hygiene["apply_receipt"]["verified_success"] == true);
    let updated_stale = fs::read_to_string(ws.join("knowledge/stale.md")).unwrap();
    assert!(
        updated_stale.contains("  freshness: high")
            && updated_stale.contains("\nfreshness: stale\n")
    );
    let findings = hygiene["findings_written"].as_array().unwrap();
    assert!(
        findings
            .iter()
            .filter_map(Value::as_str)
            .any(|p| Path::new(p).is_file())
    );
    let hist = run_json(&[
        "procedure",
        "history",
        ws.to_str().unwrap(),
        "--in-process",
        "--json",
    ]);
    let receipts = hist["receipts"].as_array().unwrap();
    assert!(
        receipts
            .iter()
            .any(|r| r["procedure_id"] == "garden-hygiene-actualize")
    );
}

#[test]
fn wave44_garden_intake_prioritize_findings_episodes_and_receipt() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    init_vault(
        &ws,
        &[
            (
                "inbox/clean.md",
                "---\ntype: note\ndescription: Clean substantial intake note\nfreshness: transient\ndate: \"2020-01-01\"\n---\n\n# Architecture Note\n\nSubstantial operational guidance with clear context and concrete steps for reproducible verification.\n",
            ),
            (
                "inbox/secret.md",
                "---\ntype: note\ndescription: Leaked key draft\n---\n\nNever egress AKIAIOSFODNN7EXAMPLE to any cloud endpoint.\n",
            ),
        ],
    );
    extend_note_schema_and_commit(
        &ws,
        "  topics?: String[]\n  freshness?: String\n  date?: String\n",
    );

    let ep_path = tmp.path().join("episodes.jsonl");
    let stage_dir = tmp.path().join("stage");
    let intake = run_json(&[
        "garden",
        "intake",
        ws.to_str().unwrap(),
        "--mode",
        "pure-fsm",
        "--prioritize",
        "--emit-findings",
        "--emit-episodes",
        ep_path.to_str().unwrap(),
        "--stage-dir",
        stage_dir.to_str().unwrap(),
        "--apply",
        "--json",
    ]);
    assert_eq!(
        (
            intake["applied"].as_bool(),
            intake["promoted"].as_u64(),
            intake["hard_blocked"].as_u64()
        ),
        (Some(true), Some(1), Some(1))
    );
    let receipt_sha = intake["run_receipt_sha256"].as_str().unwrap();
    let hist = run_json(&[
        "procedure",
        "history",
        ws.to_str().unwrap(),
        "--in-process",
        "--json",
    ]);
    assert!(
        hist["receipts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["procedure_id"] == "garden-intake" && r["receipt_sha256"] == receipt_sha)
    );
    assert_eq!(fs::read_to_string(&ep_path).unwrap().lines().count(), 2);
}

#[test]
fn wave44_garden_intake_aborts_before_mutation_when_runs_store_corrupt() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    init_vault(
        &ws,
        &[(
            "inbox/next.md",
            "---\ntype: note\ndescription: Blocked by runs rogue file\n---\n\nSubstantial operational note body for intake check.\n",
        )],
    );
    fs::create_dir_all(ws.join(".2brain/engine/runs")).unwrap();
    fs::write(ws.join(".2brain/engine/runs/rogue.json"), "{}").unwrap();
    let blocked = bin()
        .args([
            "garden",
            "intake",
            ws.to_str().unwrap(),
            "--mode",
            "pure-fsm",
            "--apply",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(!blocked.status.success());
    assert!(
        ws.join("inbox/next.md").is_file(),
        "precheck failure must leave inbox/next.md untouched"
    );
}
