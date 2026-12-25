#![cfg(feature = "gardener")]
//! Wave 43B end-to-end CLI integration tests for `--features gardener`:
//! `2brain garden dlp|hygiene|intake`, `2brain enrich llm`, `2brain info`, and `2brain schema`.

use std::convert::Infallible;
use std::fs;
use std::net::SocketAddr;
use std::path::Path;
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

fn git_in(root: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).to_string()
}

fn init_typed_git_vault(root: &Path) {
    fs::create_dir_all(root.join(".2brain")).expect("create .2brain dir");
    fs::create_dir_all(root.join("type")).expect("create type dir");
    fs::write(
        root.join(".2brain/repo.yaml"),
        "name: primary\nrole: primary\ndeps: []\n",
    )
    .expect("write repo.yaml");
    fs::write(
        root.join("type/note.type.yaml"),
        "fields:\n  description: String\n  topics?: String[]\n  tags?: String[]\n  keywords?: String[]\n  search_questions?: String[]\n",
    )
    .expect("write note.type.yaml");
    fs::write(
        root.join("type/moc.type.yaml"),
        "extends: note\nfields:\n  status?: \"[active, superseded]\"\n  superseded_by?: String\n",
    )
    .expect("write moc.type.yaml");
    fs::write(root.join("type/adr.type.yaml"), "extends: note\n").expect("write adr.type.yaml");
    git_in(root, &["init", "-q"]);
    git_in(root, &["config", "user.email", "test@2brain.local"]);
    git_in(root, &["config", "user.name", "Test"]);
}

#[derive(Clone, Debug)]
struct CapturedReq {
    #[expect(dead_code, reason = "kept for mock server request diagnostics")]
    path: String,
    body: String,
}

struct MockReply {
    status: u16,
    body: String,
}

async fn spawn_mock_server<F>(handler: F) -> (SocketAddr, Arc<Mutex<Vec<CapturedReq>>>)
where
    F: Fn(&str, &Value) -> MockReply + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock listener");
    let addr = listener.local_addr().expect("mock local_addr");
    let captured = Arc::new(Mutex::new(Vec::new()));
    let handler = Arc::new(handler);
    let log = Arc::clone(&captured);
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let handler = Arc::clone(&handler);
            let log = Arc::clone(&log);
            tokio::spawn(async move {
                let service = service_fn(move |req: Request<hyper::body::Incoming>| {
                    let handler = Arc::clone(&handler);
                    let log = Arc::clone(&log);
                    async move {
                        let (parts, body) = req.into_parts();
                        let bytes = body.collect().await.expect("collect mock body").to_bytes();
                        let body_str = String::from_utf8_lossy(&bytes).to_string();
                        let json_val: Value =
                            serde_json::from_str(&body_str).unwrap_or(Value::Null);
                        let path = parts.uri.path().to_string();
                        log.lock().expect("lock mock log").push(CapturedReq {
                            path: path.clone(),
                            body: body_str,
                        });
                        let reply = handler(&path, &json_val);
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(reply.status)
                                .body(Full::new(Bytes::from(reply.body)))
                                .expect("build mock response"),
                        )
                    }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    (addr, captured)
}

fn assert_matches_schema(schema_args: &[&str], payload: &Value) {
    let mut full_args = vec!["schema"];
    full_args.extend_from_slice(schema_args);
    full_args.push("--json");
    let schema = run_json(&full_args);
    assert_eq!(
        payload["schema_version"], schema["payload_schema_version"],
        "schema_version mismatch for {schema_args:?}"
    );
    let obj = payload.as_object().expect("JSON payload must be object");
    let required: Vec<&str> = schema["top_level_keys"]
        .as_array()
        .expect("top_level_keys array")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    for key in &required {
        assert!(
            obj.contains_key(*key),
            "missing required schema key '{key}' in {schema_args:?}"
        );
    }
    let optional: Vec<&str> = schema["optional_top_level_keys"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    for key in obj.keys() {
        assert!(
            required.contains(&key.as_str()) || optional.contains(&key.as_str()),
            "undocumented key '{key}' emitted by {schema_args:?}"
        );
    }
}

#[test]
fn info_and_schema_expose_gardener_feature_and_preserve_mcp_catalog() {
    let info = run_json(&["info", "--json"]);
    assert_eq!(info["schema_version"], "2brain.info/v1");
    let features: Vec<&str> = info["features"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        features.contains(&"gardener"),
        "expected 'gardener' in info.features, got {features:?}"
    );
    assert_eq!(info["mcp_catalog"]["readonly"], 38);
    assert_eq!(info["mcp_catalog"]["core_total"], 54);
    assert_eq!(info["mcp_catalog"]["cognitive"], 16);
    assert_eq!(info["mcp_catalog"]["ingest"], 1);
    assert_eq!(info["mcp_catalog"]["workflows"], 5);

    let all_schemas = run_json(&["schema", "--json"]);
    let cmds: Vec<&str> = all_schemas["commands"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["command"].as_str())
        .collect();
    for expected in [
        "garden dlp",
        "garden hygiene",
        "garden intake",
        "enrich llm",
    ] {
        assert!(
            cmds.contains(&expected),
            "schema --json missing '{expected}': {cmds:?}"
        );
    }

    let intake_schema = run_json(&["schema", "garden", "intake", "--json"]);
    assert_eq!(
        intake_schema["payload_schema_version"],
        "2brain.garden-intake/v1"
    );
    let llm_schema = run_json(&["schema", "enrich", "llm", "--json"]);
    assert_eq!(llm_schema["payload_schema_version"], "2brain.enrich-llm/v1");
}

#[test]
fn garden_dlp_separates_tiers_without_leaking_secrets() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    init_typed_git_vault(&ws);

    let secret_token = "sk-testSecretValue1234567890abcdef";
    fs::create_dir_all(ws.join("inbox")).unwrap();
    fs::create_dir_all(ws.join("private")).unwrap();
    fs::create_dir_all(ws.join("knowledge")).unwrap();
    fs::write(
        ws.join("inbox/secret.md"),
        format!(
            "---\ntype: note\ndescription: Credential leak test\n---\n\nToken: {secret_token}\n"
        ),
    )
    .unwrap();
    fs::write(
        ws.join("private/diary.md"),
        "---\ntype: note\ndescription: Local private reflection\n---\n\nPersonal diary entry.\n",
    )
    .unwrap();
    fs::write(
        ws.join("knowledge/public.md"),
        "---\ntype: note\ndescription: Public contact note\n---\n\nContact alice@example.com for details.\n",
    )
    .unwrap();
    git_in(&ws, &["add", "."]);
    git_in(&ws, &["commit", "-q", "-m", "init"]);

    let ws_s = ws.to_str().unwrap();
    let out = bin()
        .args(["garden", "dlp", ws_s, "--json"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.contains(secret_token),
        "DLP JSON output leaked raw secret!"
    );
    assert!(
        !stdout.contains("alice@example.com"),
        "DLP JSON output leaked redacted email!"
    );
    let rep: Value = serde_json::from_str(&stdout).unwrap();
    assert_matches_schema(&["garden", "dlp"], &rep);
    assert_eq!(rep["total"], 3);
    assert_eq!(rep["hard_blocked"], 1);
    assert_eq!(rep["local_only"], 1);
    assert_eq!(rep["cloud_eligible"], 1);
    assert_eq!(rep["redacted_notes"], 1);

    let inbox_only = run_json(&["garden", "dlp", ws_s, "--dir", "inbox", "--json"]);
    assert_eq!(inbox_only["total"], 1);
    assert_eq!(inbox_only["hard_blocked"], 1);

    // Unknown --repo exits 2; symlinked --policy exits 2.
    let bad_repo = bin()
        .args(["garden", "dlp", ws_s, "--repo", "unknown"])
        .output()
        .unwrap();
    assert_eq!(bad_repo.status.code(), Some(2));

    let real_pol = tmp.path().join("policy.yaml");
    fs::write(&real_pol, "schema: 2brain.gardener-policy/v1\n").unwrap();
    let sym_pol = tmp.path().join("sym-policy.yaml");
    std::os::unix::fs::symlink(&real_pol, &sym_pol).unwrap();
    let bad_pol = bin()
        .args(["garden", "dlp", ws_s, "--policy", sym_pol.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(bad_pol.status.code(), Some(2));
}

#[test]
fn garden_hygiene_in_process_returns_topology_and_decay() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    init_typed_git_vault(&ws);
    fs::create_dir_all(ws.join("knowledge")).unwrap();
    fs::create_dir_all(ws.join("inbox")).unwrap();

    // Build a 10-node graph with 2 communities + stale transient note + durable ADR.
    for i in 1..=4 {
        let next = if i < 4 { i + 1 } else { 1 };
        fs::write(
            ws.join(format!("knowledge/c1-{i}.md")),
            format!(
                "---\ntype: note\ndescription: Cluster 1 note {i}\n---\n\nLinks [[c1-{next}]] and [[hub]].\n"
            ),
        )
        .unwrap();
    }
    for i in 1..=4 {
        let next = if i < 4 { i + 1 } else { 1 };
        fs::write(
            ws.join(format!("knowledge/c2-{i}.md")),
            format!(
                "---\ntype: note\ndescription: Cluster 2 note {i}\n---\n\nLinks [[c2-{next}]] and [[hub]].\n"
            ),
        )
        .unwrap();
    }
    fs::write(
        ws.join("knowledge/hub.md"),
        "---\ntype: moc\nstatus: active\ndescription: Central hub note\n---\n\nLinks [[c1-1]] and [[c2-1]].\n",
    )
    .unwrap();
    fs::write(
        ws.join("inbox/old-log.md"),
        "---\ntype: note\nfreshness: transient\ncreated: 2020-01-01\ndescription: Old transient inbox log\n---\n\nOld transient note.\n",
    )
    .unwrap();
    fs::write(
        ws.join("knowledge/durable-adr.md"),
        "---\ntype: adr\nfreshness: durable\ncreated: 2020-01-01\ndescription: Durable architecture decision\n---\n\nDurable decision referencing [[hub]].\n",
    )
    .unwrap();
    git_in(&ws, &["add", "."]);
    git_in(&ws, &["commit", "-q", "-m", "init"]);

    let rep = run_json(&["garden", "hygiene", ws.to_str().unwrap(), "--json"]);
    assert_matches_schema(&["garden", "hygiene"], &rep);
    assert!(rep["health"]["grade"].is_string());
    assert!(rep["cognitive_state"]["state"].is_string());
    assert_eq!(rep["cognitive_state"]["insufficient_data"], false);
    assert_eq!(rep["decay_summary"]["assessed"], 1);
    assert_eq!(rep["decay_summary"]["stale"], 1);
    let decay_items = rep["decay"].as_array().unwrap();
    assert_eq!(decay_items.len(), 1);
    assert_eq!(decay_items[0]["path"], "inbox/old-log.md");
    assert_eq!(decay_items[0]["recommendation"], "stale");
    assert!(rep["recommendations"]["cognitive"].is_array());
    assert!(rep["recommendations"]["decay"].is_array());
}

#[test]
fn garden_intake_dry_run_and_apply_with_worktree_rehearsal_and_rollback() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let emit_broken = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let emit_broken_srv = Arc::clone(&emit_broken);

    let (addr, captured) = rt.block_on(spawn_mock_server(move |path, body| {
        if path == "/v1/decisions" {
            let input = body["input"].as_str().unwrap_or("");
            let qs = body["questions"].as_array().unwrap();
            let mut answers = Vec::new();
            for q in qs {
                let qtype = q["type"].as_str().unwrap();
                let name = q["name"].as_str().unwrap();
                match qtype {
                    "score" => {
                        let score = if input.contains("HOLD_TARGET_MARKER") {
                            1.5 // normalized 0.375 -> between 0.2 and 0.5 -> Hold
                        } else {
                            3.5 // normalized 0.875 >= 0.5 -> Pass
                        };
                        answers.push(json!({
                            "type": "score",
                            "name": name,
                            "score": score,
                            "probabilities": [
                                {"value": 0, "probability": 0.05},
                                {"value": 1, "probability": 0.1},
                                {"value": 2, "probability": 0.25},
                                {"value": 3, "probability": 0.3},
                                {"value": 4, "probability": 0.3}
                            ]
                        }));
                    }
                    "predicate" => {
                        answers.push(json!({
                            "type": "predicate",
                            "name": name,
                            "probability": 0.95
                        }));
                    }
                    _ => {}
                }
            }
            MockReply {
                status: 200,
                body: json!({
                    "model": "mock-local-1",
                    "answers": answers,
                    "usage": {"input_tokens": 10, "output_tokens": 0, "total_tokens": 10}
                })
                .to_string(),
            }
        } else if path == "/v1/chat/completions" {
            let content = if emit_broken_srv.load(std::sync::atomic::Ordering::Relaxed) {
                "---\ntype: note\ndescription: Broken link candidate\ntopics:\n  - \"[[moc-old]]\"\n---\n\n# Broken\n\nLinks [[nonexistent-broken-target]].\n"
            } else {
                "---\ntype: note\ndescription: Clean promoted note covering retry backoff and resilience.\ntopics:\n  - \"[[moc-old]]\"\n---\n\n# Clean Note\n\nClean promoted note covering retry backoff and resilience, linking [[moc-old]].\n"
            };
            MockReply {
                status: 200,
                body: json!({
                    "model": "mock-local-1",
                    "choices": [{
                        "index": 0,
                        "finish_reason": "stop",
                        "message": {"role": "assistant", "content": content}
                    }],
                    "usage": {"prompt_tokens": 20, "completion_tokens": 30, "total_tokens": 50}
                })
                .to_string(),
            }
        } else {
            MockReply {
                status: 404,
                body: "not found".to_owned(),
            }
        }
    }));

    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    init_typed_git_vault(&ws);
    fs::create_dir_all(ws.join("inbox")).unwrap();
    fs::create_dir_all(ws.join("knowledge")).unwrap();

    let tier1_secret = "sk-testIntakeSecret1234567890abcdef";
    fs::write(
        ws.join("knowledge/knowledge-moc.md"),
        "---\ntype: moc\nstatus: active\ndescription: Active knowledge map of content indexing promoted notes.\n---\n\n# Knowledge MOC\n\nActive knowledge map of content indexing promoted notes.\n\n## Notes\n",
    )
    .unwrap();
    fs::write(
        ws.join("knowledge/moc-old.md"),
        "---\ntype: moc\nstatus: superseded\nsuperseded_by: \"[[knowledge-moc]]\"\ndescription: Superseded knowledge map of content replaced by knowledge-moc.\n---\n\n# Old MOC\n\nSuperseded knowledge map of content replaced by [[knowledge-moc]].\n",
    )
    .unwrap();
    fs::write(
        ws.join("inbox/clean.md"),
        "---\ntype: note\ndescription: Clean inbox draft covering retry backoff and resilience.\ntopics:\n  - \"[[moc-old]]\"\n---\n\n# Clean Draft\n\nClean inbox draft covering retry backoff and resilience.\n\n## Related\n\n- [[knowledge-moc]]\n",
    )
    .unwrap();
    fs::write(
        ws.join("inbox/secret.md"),
        format!(
            "---\ntype: note\ndescription: Tier one blocked secret credential note retained in inbox.\n---\n\nTier one blocked secret credential note retained in inbox.\n\nKey: {tier1_secret}\n"
        ),
    )
    .unwrap();
    fs::write(
        ws.join("inbox/hold-me.md"),
        "---\ntype: note\ndescription: Inconclusive draft note retained for manual human review.\n---\n\nHOLD_TARGET_MARKER marks this inconclusive draft note retained for manual human review.\n",
    )
    .unwrap();
    git_in(&ws, &["add", "."]);
    git_in(&ws, &["commit", "-q", "-m", "initial vault"]);

    let policy_path = tmp.path().join("gardener-policy.yaml");
    fs::write(
        &policy_path,
        r#"schema: 2brain.gardener-policy/v1
providers:
  local:
    kind: openai-compatible
    endpoint_ref: mock_loopback
    model: mock-local-1
"#,
    )
    .unwrap();

    let stage_dir = tmp.path().join("stage");
    let endpoint_url = format!("http://{addr}");
    let ws_s = ws.to_str().unwrap();
    let pol_s = policy_path.to_str().unwrap();
    let stage_s = stage_dir.to_str().unwrap();

    // 1. Dry-run: stages files & checkpoints without mutating workspace.
    let dry = run_json(&[
        "garden",
        "intake",
        ws_s,
        "--policy",
        pol_s,
        "--stage-dir",
        stage_s,
        "--local-endpoint",
        &endpoint_url,
        "--dry-run",
        "--json",
    ]);
    assert_eq!(dry["schema_version"], "2brain.garden-intake/v1");
    assert_eq!(dry["dry_run"], true);
    assert_eq!(dry["applied"], false);
    assert_eq!(dry["total"], 3);
    assert_eq!(dry["promoted"], 1);
    assert_eq!(dry["held"], 1);
    assert_eq!(dry["hard_blocked"], 1);
    assert_eq!(dry["moc_updates"], 1);
    assert!(ws.join("inbox/clean.md").exists());
    assert!(!ws.join("knowledge/clean.md").exists());
    assert!(stage_dir.join("checkpoint.jsonl").is_file());
    assert!(stage_dir.join("hold.jsonl").is_file());
    assert!(stage_dir.join("staged/knowledge/clean.md").is_file());
    assert!(
        git_in(
            &ws,
            &["status", "--porcelain", "--", ".", ":!.2brain/engine"]
        )
        .trim()
        .is_empty()
    );

    // Confirm Tier-1 secret never crossed loopback HTTP.
    {
        let reqs = captured.lock().unwrap();
        assert!(
            reqs.iter().all(|r| !r.body.contains(tier1_secret)),
            "Tier-1 secret was sent to mock server!"
        );
    }

    // 2. Live apply: worktree rehearsal + tag + atomic write + manifest-only commit + strict doctor.
    let live = run_json(&[
        "garden",
        "intake",
        ws_s,
        "--policy",
        pol_s,
        "--stage-dir",
        stage_s,
        "--local-endpoint",
        &endpoint_url,
        "--apply",
        "--json",
    ]);
    assert_eq!(live["dry_run"], false);
    assert_eq!(live["applied"], true);
    assert_eq!(live["promoted"], 1);
    assert_eq!(live["held"], 1);
    assert_eq!(live["hard_blocked"], 1);
    assert_eq!(live["moc_updates"], 1);

    let tag = live["rollback_tag"].as_str().unwrap();
    assert!(tag.starts_with("pre-gardener-"));
    assert!(git_in(&ws, &["tag"]).lines().any(|t| t.trim() == tag));

    // Promoted note moved to knowledge/, superseded MOC remapped, Related preserved.
    assert!(!ws.join("inbox/clean.md").exists());
    let promoted_text = fs::read_to_string(ws.join("knowledge/clean.md")).unwrap();
    assert!(
        promoted_text.contains("[[knowledge-moc]]") && !promoted_text.contains("[[moc-old]]"),
        "expected moc-old remapped to knowledge-moc: {promoted_text}"
    );
    assert!(
        promoted_text.contains("## Related"),
        "expected ## Related section preserved: {promoted_text}"
    );
    let moc_text = fs::read_to_string(ws.join("knowledge/knowledge-moc.md")).unwrap();
    assert!(
        moc_text.contains("- [[clean]]"),
        "expected MOC updated with - [[clean]]: {moc_text}"
    );

    // Tier-1 & HOLD notes remain quarantined in inbox/.
    assert!(ws.join("inbox/secret.md").is_file());
    assert!(ws.join("inbox/hold-me.md").is_file());

    // Commit touched ONLY manifest paths.
    let changed_files: Vec<String> = git_in(&ws, &["show", "--name-only", "--format=", "HEAD"])
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    assert_eq!(
        changed_files,
        vec![
            "inbox/clean.md",
            "knowledge/clean.md",
            "knowledge/knowledge-moc.md"
        ]
    );
    assert!(
        git_in(
            &ws,
            &["status", "--porcelain", "--", ".", ":!.2brain/engine"]
        )
        .trim()
        .is_empty()
    );

    // Rehearsal worktree was cleaned up cleanly.
    let worktrees_out = git_in(&ws, &["worktree", "list", "--porcelain"]);
    let worktrees: Vec<&str> = worktrees_out
        .lines()
        .filter(|l| l.starts_with("worktree "))
        .collect();
    assert_eq!(worktrees.len(), 1, "stale rehearsal worktree left behind!");

    // Strict doctor passes on the promoted vault!
    let doc = run_json(&["doctor", ws_s, "--strict", "--json"]);
    assert_eq!(doc["healthy"], true, "doctor --strict failed: {doc}");
    assert_eq!(doc["summary"]["errored"], 0);
    assert_eq!(doc["summary"]["warned"], 0);

    // 3. Fail-closed rehearsal: broken link in LLM output aborts before live mutation or tag.
    emit_broken.store(true, std::sync::atomic::Ordering::Relaxed);
    fs::write(
        ws.join("inbox/broken-draft.md"),
        "---\ntype: note\ndescription: Draft that would break a link\n---\n\nDraft.\n",
    )
    .unwrap();
    git_in(&ws, &["add", "inbox/broken-draft.md"]);
    git_in(&ws, &["commit", "-q", "-m", "add broken-draft"]);

    let tags_before = git_in(&ws, &["tag"]);
    let fail_out = bin()
        .args([
            "garden",
            "intake",
            ws_s,
            "--policy",
            pol_s,
            "--stage-dir",
            stage_s,
            "--local-endpoint",
            &endpoint_url,
            "--apply",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        !fail_out.status.success(),
        "broken-link intake must fail closed"
    );
    assert!(ws.join("inbox/broken-draft.md").is_file());
    assert!(!ws.join("knowledge/broken-draft.md").exists());
    assert_eq!(git_in(&ws, &["tag"]), tags_before);
    let worktrees_after_out = git_in(&ws, &["worktree", "list", "--porcelain"]);
    let worktrees_after: Vec<&str> = worktrees_after_out
        .lines()
        .filter(|l| l.starts_with("worktree "))
        .collect();
    assert_eq!(worktrees_after.len(), 1);
}

#[test]
fn enrich_llm_populates_cache_skips_dlp_and_supports_dry_run_apply() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (addr, captured) = rt.block_on(spawn_mock_server(|path, _body| {
        if path == "/v1/chat/completions" {
            MockReply {
                status: 200,
                body: json!({
                    "model": "mock-enrich-1",
                    "choices": [{
                        "index": 0,
                        "finish_reason": "stop",
                        "message": {
                            "role": "assistant",
                            "content": r#"{"keywords": ["retry", "backoff"], "search_questions": ["How does retry backoff work?"]}"#
                        }
                    }],
                    "usage": {"prompt_tokens": 12, "completion_tokens": 18, "total_tokens": 30}
                })
                .to_string(),
            }
        } else {
            MockReply {
                status: 404,
                body: "not found".to_owned(),
            }
        }
    }));

    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    init_typed_git_vault(&ws);
    fs::create_dir_all(ws.join("notes")).unwrap();
    fs::create_dir_all(ws.join("templates")).unwrap();

    let clean_orig = "---\ntype: note\ndescription: Retry policy note\n---\n\n# Retry Policy\n\nExponential backoff details.\n";
    let aws_secret = "AKIAIOSFODNN7EXAMPLE";
    fs::write(ws.join("notes/clean.md"), clean_orig).unwrap();
    fs::write(
        ws.join("notes/secret.md"),
        format!("---\ntype: note\ndescription: Secret note\n---\n\nAWS key {aws_secret}\n"),
    )
    .unwrap();
    fs::write(
        ws.join("templates/tpl.md"),
        "---\ntype: note\ndescription: Template\n---\n\nTemplate body.\n",
    )
    .unwrap();
    git_in(&ws, &["add", "."]);
    git_in(&ws, &["commit", "-q", "-m", "init"]);

    let ws_s = ws.to_str().unwrap();
    let cache_path = tmp.path().join("enrich-llm.jsonl");
    let cache_s = cache_path.to_str().unwrap();
    let endpoint_url = format!("http://{addr}");

    let rep = run_json(&[
        "enrich",
        "llm",
        ws_s,
        "--cache",
        cache_s,
        "--provider",
        "loopback",
        "--endpoint",
        &endpoint_url,
        "--model",
        "mock-enrich-1",
        "--concurrency",
        "2",
        "--apply",
        "--dry-run",
        "--json",
    ]);
    assert_matches_schema(&["enrich", "llm"], &rep);
    assert_eq!(rep["generated"], 1);
    assert_eq!(rep["skipped_dlp"], 1);
    assert_eq!(rep["skipped_excluded"], 1);
    assert_eq!(rep["failed"], 0);
    assert_eq!(rep["applied"], false);
    assert_eq!(rep["written"], 0);
    assert_eq!(rep["tokens_used"], 30);

    // Mock server received only the clean note, never the secret or template.
    {
        let reqs = captured.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        assert!(!reqs[0].body.contains(aws_secret));
    }

    // Cache JSONL populated, while clean.md stays untouched under --dry-run.
    let cache_raw = fs::read_to_string(&cache_path).unwrap();
    assert!(cache_raw.contains("notes/clean.md"));
    assert!(cache_raw.contains("retry"));
    assert_eq!(
        fs::read_to_string(ws.join("notes/clean.md")).unwrap(),
        clean_orig
    );

    // Fail-closed exit 2 checks.
    let key_target = tmp.path().join("real-key.txt");
    fs::write(&key_target, "sk-test-key\n").unwrap();
    let key_sym = tmp.path().join("sym-key.txt");
    std::os::unix::fs::symlink(&key_target, &key_sym).unwrap();

    for bad in [
        vec![
            "enrich",
            "llm",
            ws_s,
            "--cache",
            cache_s,
            "--concurrency",
            "0",
        ],
        vec!["enrich", "llm", ws_s, "--cache", cache_s, "--top-k", "0"],
        vec![
            "enrich",
            "llm",
            ws_s,
            "--cache",
            cache_s,
            "--provider",
            "bogus",
        ],
        vec![
            "enrich",
            "llm",
            ws_s,
            "--cache",
            cache_s,
            "--provider",
            "openai",
            "--endpoint",
            "http://example.com",
        ],
        vec![
            "enrich",
            "llm",
            ws_s,
            "--cache",
            cache_s,
            "--provider",
            "loopback",
            "--endpoint",
            &endpoint_url,
            "--api-key-file",
            key_sym.to_str().unwrap(),
        ],
    ] {
        let out = bin().args(&bad).output().unwrap();
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected exit 2 for {bad:?}, got {:?}: stderr={}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn enrich_llm_redacts_frontmatter_emails_before_prompt_and_intake_same_dir_preserves_note() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (addr, captured) = rt.block_on(spawn_mock_server(|path, body| {
        if path == "/v1/decisions" {
            let qs = body["questions"].as_array().unwrap();
            let mut answers = Vec::new();
            for q in qs {
                let name = q["name"].as_str().unwrap();
                match q["type"].as_str().unwrap() {
                    "score" => {
                        let levels = q["levels"].as_array().unwrap();
                        let top = levels.len() - 1;
                        let probs: Vec<Value> = levels
                            .iter()
                            .enumerate()
                            .map(|(i, lv)| {
                                json!({
                                    "value": i,
                                    "label": lv["label"].as_str().unwrap(),
                                    "probability": if i == top { 1.0 } else { 0.0 }
                                })
                            })
                            .collect();
                        answers.push(json!({
                            "name": name,
                            "type": "score",
                            "score": top as f64,
                            "probabilities": probs,
                            "confidence": 0.99
                        }));
                    }
                    "predicate" => answers.push(json!({
                        "name": name,
                        "type": "predicate",
                        "probability": 0.95,
                        "confidence": 0.99
                    })),
                    "choice" => answers.push(json!({
                        "name": name,
                        "type": "choice",
                        "choice": "keep",
                        "probabilities": [{"value": "keep", "probability": 0.95}],
                        "confidence": 0.99
                    })),
                    _ => {}
                }
            }
            return MockReply {
                status: 200,
                body: json!({
                    "answers": answers,
                    "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
                })
                .to_string(),
            };
        }
        if path == "/v1/responses" || path == "/v1/chat/completions" {
            let full_body = body.to_string();
            let content = if full_body.contains("search_questions") {
                json!({
                    "keywords": ["redaction"],
                    "search_questions": ["How is PII redacted?"]
                })
                .to_string()
            } else {
                "---\ntype: note\ndescription: Refined in place without deletion.\n---\n\n# In Place\n\nRefined in place without deletion.\n".to_owned()
            };
            let body = if path == "/v1/responses" {
                json!({
                    "id": "resp-1",
                    "status": "completed",
                    "output_text": content,
                    "usage": {"input_tokens": 15, "output_tokens": 10, "total_tokens": 25}
                })
            } else {
                json!({
                    "id": "chat-1",
                    "choices": [{
                        "index": 0,
                        "finish_reason": "stop",
                        "message": {"role": "assistant", "content": content}
                    }],
                    "usage": {"prompt_tokens": 15, "completion_tokens": 10, "total_tokens": 25}
                })
            };
            return MockReply {
                status: 200,
                body: body.to_string(),
            };
        }
        MockReply {
            status: 404,
            body: "{}".to_owned(),
        }
    }));

    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    init_typed_git_vault(&ws);
    fs::create_dir_all(ws.join("notes")).unwrap();
    fs::write(
        ws.join("notes/pii.md"),
        "---\ntype: note\ntitle: Contact alice@secret-corp.example\ndescription: Escalate to bob@secret-corp.example on failure.\n---\n\nBody text.\n",
    )
    .unwrap();
    git_in(&ws, &["add", "."]);
    git_in(&ws, &["commit", "-q", "-m", "add pii note"]);

    let cache_path = tmp.path().join("cache.jsonl");
    let endpoint_url = format!("http://{addr}");
    let rep = run_json(&[
        "enrich",
        "llm",
        ws.to_str().unwrap(),
        "--cache",
        cache_path.to_str().unwrap(),
        "--provider",
        "loopback",
        "--endpoint",
        &endpoint_url,
        "--model",
        "mock-enrich-1",
        "--json",
    ]);
    assert_eq!(rep["generated"], 1);
    {
        let reqs = captured.lock().unwrap();
        assert!(!reqs[0].body.contains("alice@secret-corp.example"));
        assert!(!reqs[0].body.contains("bob@secret-corp.example"));
        assert!(reqs[0].body.contains("[REDACTED]"));
    }

    // Same-dir intake (--dir notes --dest notes) refines in place without deleting the note,
    // exercises ChoiceIn + ScoreGte normalization, and counts decision tokens in FSM budget.
    let policy_path = tmp.path().join("policy.yaml");
    fs::write(
        &policy_path,
        r#"schema: 2brain.gardener-policy/v1
providers:
  local:
    kind: openai-compatible
    endpoint_ref: mock_loopback
    model: mock-local
fsm:
  entry_stage: refine
  stages:
    refine:
      role: generate
      prompt_template: "Refine {{path}}\n{{body}}"
      decision_questions:
        - {key: worth, prompt: "Worth?", levels: 5}
      gate:
        and:
          - {local_valid: true}
          - {score_gte: {key: rubric, min: 4.5}}
          - {choice_in: {key: verdict_kind, allowed: [keep, rewrite]}}
"#,
    )
    .unwrap();
    let stage_dir = tmp.path().join("stage");
    let intake = run_json(&[
        "garden",
        "intake",
        ws.to_str().unwrap(),
        "--policy",
        policy_path.to_str().unwrap(),
        "--dir",
        "notes",
        "--dest",
        "notes",
        "--stage-dir",
        stage_dir.to_str().unwrap(),
        "--local-endpoint",
        &endpoint_url,
        "--apply",
        "--json",
    ]);
    assert_matches_schema(&["garden", "intake"], &intake);
    assert_eq!(intake["applied"], true);
    assert_eq!(intake["promoted"], 1);
    assert!(
        ws.join("notes/pii.md").is_file(),
        "in-place promote must never unlink notes/pii.md!"
    );
    assert!(intake["items"][0]["usage_tokens"].as_u64().unwrap() >= 55);
}
