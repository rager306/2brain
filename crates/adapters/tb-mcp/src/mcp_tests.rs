use std::collections::HashMap;

use super::*;
use tb_app::{App, StoreError, TaskScopeGuard, WorkspaceStore};
use tb_contracts::{CasVerified, EvidenceReceipt, Locator, TaskPacket, WriteIntent};

struct DummyStore;
impl WorkspaceStore for DummyStore {
    fn read_exact(&self, locator: &Locator) -> Result<(Vec<u8>, EvidenceReceipt), StoreError> {
        Err(StoreError::NotFound(locator.path.clone()))
    }
    fn commit_verified(&self, _intent: WriteIntent<CasVerified>) -> Result<String, StoreError> {
        Err(StoreError::Unsupported("dummy".into()))
    }
}

#[test]
fn tool_surface_counts_match_38_readonly_and_54_full() {
    let ro = build_tool_catalog(&LaunchPolicy::default());
    assert_eq!(ro.len(), 38);

    let full = build_tool_catalog(&LaunchPolicy {
        allow_mutations: true,
        allow_composition: true,
        allow_workspace_shape: true,
        allow_ingest: false,
        outcome_registry: false,
        allow_cognitive: false,
        tools_mode: ToolsMode::Concise,
        ..LaunchPolicy::default()
    });
    assert_eq!(full.len(), 54);

    let with_ingest = build_tool_catalog(&LaunchPolicy {
        allow_mutations: true,
        allow_ingest: true,
        ..LaunchPolicy::default()
    });
    assert!(with_ingest.iter().any(|t| t.name.as_ref() == "tb_ingest"));

    let cognitive = build_tool_catalog(&LaunchPolicy {
        allow_cognitive: true,
        ..LaunchPolicy::default()
    });
    assert_eq!(cognitive.len(), 54);
    assert!(cognitive.iter().any(|t| t.name.as_ref() == "tb_wakeup"));
    assert!(
        cognitive
            .iter()
            .any(|t| t.name.as_ref() == "tb_actualization_queue")
    );
    assert!(cognitive.iter().any(|t| t.name.as_ref() == "tb_doctor"));
    assert!(
        cognitive
            .iter()
            .any(|t| t.name.as_ref() == "tb_blast_radius")
    );
    assert!(
        cognitive
            .iter()
            .any(|t| t.name.as_ref() == "tb_health_grade")
    );
    assert!(
        cognitive
            .iter()
            .any(|t| t.name.as_ref() == "tb_record_feedback")
    );
    assert!(
        cognitive
            .iter()
            .any(|t| t.name.as_ref() == "tb_surprising_connections")
    );

    let full_schema_cat = build_tool_catalog(&LaunchPolicy {
        tools_mode: ToolsMode::Full,
        ..LaunchPolicy::default()
    });
    let content_tool = full_schema_cat
        .iter()
        .find(|t| t.name.as_ref() == "tb_content")
        .unwrap();
    assert!(
        content_tool.input_schema["properties"]
            .get("path")
            .is_some()
    );
}

#[test]
fn rmcp_skills_pass_sep2640_protocol_validation() {
    let app = Arc::new(App::new(DummyStore, VaultSnapshot::empty()));
    let server = TwoBrainMcp::new(app, LaunchPolicy::default());
    let catalog = server.skill_catalog();
    let skills: Vec<Skill> = catalog.list().map(to_rmcp_skill).collect();
    rmcp::model::validate_skills(&skills)
        .expect("all built-in skills must pass SEP-2640 validate()");
    assert_eq!(skills.len(), 5);
}

#[test]
fn stateless_hmac_read_receipt_validates_and_rejects_tampering() {
    let signer = ReceiptSigner::try_ephemeral().expect("CSPRNG must succeed");
    let token = signer.sign(
        "vault",
        "ops/task.md",
        "1122334455667788",
        "a".repeat(64).as_str(),
    );
    signer
        .verify(&token, "vault", "ops/task.md", "1122334455667788")
        .expect("valid receipt must verify");
    assert!(
        signer
            .verify(&token, "vault", "ops/other.md", "1122334455667788")
            .is_err()
    );
    assert!(
        signer
            .verify(&token, "vault", "ops/task.md", "deadbeefdeadbeef")
            .is_err()
    );
    let tampered = format!("{token}0");
    assert!(
        signer
            .verify(&tampered, "vault", "ops/task.md", "1122334455667788")
            .is_err()
    );
}

#[test]
fn repeated_prefix_cannot_bypass_cognitive_or_mutation_grants() {
    let app = Arc::new(App::new(DummyStore, VaultSnapshot::empty()));
    let server = TwoBrainMcp::new(app, LaunchPolicy::default());
    let empty = Map::new();
    for sneaky in [
        "tb_orient",
        "tb_tb_orient",
        "tb_tb_analyze_topology",
        "tb_tb_audit_contradictions",
        "tb_tb_fragility_report",
        "tb_tb_diff_graphs",
        "tb_tb_write_file",
    ] {
        let res = server.dispatch_tool(sneaky, &empty);
        assert_eq!(
            res.is_error,
            Some(true),
            "expected '{sneaky}' to be refused under default read-only launch policy"
        );
    }
}

#[tokio::test]
async fn sep2663_task_manager_runs_cognitive_tool_and_reports_completed_state() {
    let app = Arc::new(App::new(DummyStore, VaultSnapshot::empty()));
    let server = TwoBrainMcp::new(
        app,
        LaunchPolicy {
            allow_cognitive: true,
            ..LaunchPolicy::default()
        },
    );
    assert!(server.get_info().capabilities.supports_tasks());

    let this = server.clone();
    let task = server.tasks.spawn(
        TaskOptions::new().with_status_message("running tb_fragility_report"),
        move |_ctx| {
            Box::pin(async move {
                let empty = Map::new();
                Ok(this.dispatch_tool("tb_fragility_report", &empty))
            })
        },
    );

    let mut completed = false;
    for _ in 0..40 {
        let detailed = server
            .tasks
            .get_task(&task.task_id)
            .expect("spawned task must be observable immediately");
        if detailed.task.status == rmcp::model::TaskStatus::Completed {
            completed = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(completed, "SEP-2663 task should reach Completed state");
}

#[test]
fn task_slot_semaphore_enforces_exact_concurrency_cap_atomically() {
    let app = Arc::new(App::new(DummyStore, VaultSnapshot::empty()));
    let server = TwoBrainMcp::new(app, LaunchPolicy::default());
    let mut held = Vec::new();
    for _ in 0..MAX_CONCURRENT_TASKS {
        held.push(
            Arc::clone(&server.task_slots)
                .try_acquire_owned()
                .expect("slot within quota must succeed"),
        );
    }
    assert!(
        Arc::clone(&server.task_slots).try_acquire_owned().is_err(),
        "admission beyond MAX_CONCURRENT_TASKS must fail closed"
    );
    held.pop();
    assert!(
        Arc::clone(&server.task_slots).try_acquire_owned().is_ok(),
        "releasing a finished worker permit must re-open admission"
    );
}

#[test]
fn batch_write_without_prior_read_is_refused_by_sem02_gate() {
    let app = Arc::new(App::new(DummyStore, VaultSnapshot::empty()));
    let server = TwoBrainMcp::new(
        app,
        LaunchPolicy {
            allow_mutations: true,
            ..LaunchPolicy::default()
        },
    );
    let args = json!({
        "operations": [
            {
                "op": "write_file",
                "repo": "vault",
                "path": "a.md",
                "expected_hash": "1122334455667788",
                "content": "hacked\n"
            }
        ]
    });
    let res = server.dispatch_tool("tb_batch", args.as_object().unwrap());
    assert_eq!(res.is_error, Some(true));
    let txt = format!("{res:?}");
    assert!(
        txt.contains("policy/prior_read"),
        "expected SEM-02 policy/prior_read refusal on batch write, got {txt}"
    );
    let sc = res.structured_content.expect("structured error expected");
    assert_eq!(sc["reason_code"], "prior_read");
    assert!(sc["recovery_hint"].as_str().unwrap().contains("tb_content"));
}

#[test]
fn describe_tool_returns_full_schema_even_in_concise_mode() {
    let app = Arc::new(App::new(DummyStore, VaultSnapshot::empty()));
    let server = TwoBrainMcp::new(app, LaunchPolicy::default());
    let args = json!({ "name": "tb_search" });
    let res = server.dispatch_tool("tb_describe_tool", args.as_object().unwrap());
    assert_ne!(res.is_error, Some(true));
    let sc = res.structured_content.unwrap();
    assert!(
        sc["describe_tool"]["inputSchema"]["properties"]
            .get("query")
            .is_some()
    );
}

#[tokio::test]
async fn sep2663_elicitation_pauses_in_input_required_and_resumes_on_update() {
    let app = Arc::new(App::new(DummyStore, VaultSnapshot::empty()));
    let server = TwoBrainMcp::new(
        app,
        LaunchPolicy {
            allow_cognitive: true,
            ..LaunchPolicy::default()
        },
    );
    let req = build_review_decision_elicitation("q_12345678").expect("valid elicitation");
    let task = server.tasks.spawn(
        TaskOptions::new().with_status_message("awaiting decision"),
        move |ctx| {
            Box::pin(async move {
                let ans = ctx.request_input("review_decision", req).await?;
                Ok(ok_json(json!({ "accepted": ans })))
            })
        },
    );

    // Wait briefly for task to enter InputRequired state.
    let mut saw_input_required = false;
    for _ in 0..40 {
        let d = server.tasks.get_task(&task.task_id).unwrap();
        if d.task.status == rmcp::model::TaskStatus::InputRequired {
            saw_input_required = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(saw_input_required, "task must pause in InputRequired state");

    // Fulfill elicitation via tasks/update.
    let mut responses = rmcp::model::InputResponses::new();
    responses.insert(
        "review_decision".to_owned(),
        json!({ "action": "accept", "content": { "decision": "dismiss", "rationale": "intentional" } }),
    );
    server
        .tasks
        .update_task(&task.task_id, responses)
        .expect("update_task must succeed");

    let mut completed = false;
    for _ in 0..40 {
        let d = server.tasks.get_task(&task.task_id).unwrap();
        if d.task.status == rmcp::model::TaskStatus::Completed {
            completed = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(completed, "task must complete after elicitation response");
}

#[test]
fn tb_ingest_enforces_launch_grant_and_sem02_refresh_gate() {
    let app: Arc<dyn AppDispatcher> = Arc::new(App::new(DummyStore, VaultSnapshot::empty()));

    // 1. Refused without --allow-ingest even when --allow-mutations is on.
    let no_ingest = TwoBrainMcp::new(
        Arc::clone(&app),
        LaunchPolicy {
            allow_mutations: true,
            ..LaunchPolicy::default()
        },
    );
    let args = json!({
        "content": "# Hello\n\nBody text for ingest test.\n",
        "stem": "hello"
    });
    let denied = no_ingest.dispatch_tool("tb_ingest", args.as_object().unwrap());
    assert_eq!(denied.is_error, Some(true));
    assert_eq!(
        denied.structured_content.unwrap()["reason_code"],
        "launch_grant"
    );

    // 2. With --allow-ingest, refresh=true without SEM-02 prior read is refused.
    let with_ingest = TwoBrainMcp::new(
        app,
        LaunchPolicy {
            allow_mutations: true,
            allow_ingest: true,
            ..LaunchPolicy::default()
        },
    );
    let refresh_args = json!({
        "repo": "vault",
        "content": "# Updated\n\nBody text for refresh test.\n",
        "stem": "hello",
        "refresh": true,
        "expected_hash": "1122334455667788"
    });
    let refused = with_ingest.dispatch_tool("tb_ingest", refresh_args.as_object().unwrap());
    assert_eq!(refused.is_error, Some(true));
    assert_eq!(
        refused.structured_content.unwrap()["reason_code"],
        "prior_read"
    );

    // 3. Arming only the `stem` path cannot bypass SEM-02 when JSON overrides `slug`.
    with_ingest.ledger.lock().unwrap().record_whole_read(
        "vault",
        "inbox/decoy.md",
        "1122334455667788".to_owned(),
        "a".repeat(64),
    );
    let json_slug_bypass = json!({
        "repo": "vault",
        "format": "json",
        "stem": "decoy",
        "content": "{\"slug\":\"real-target\",\"title\":\"Real\",\"body\":\"Body text\"}",
        "refresh": true,
        "expected_hash": "1122334455667788"
    });
    let blocked = with_ingest.dispatch_tool("tb_ingest", json_slug_bypass.as_object().unwrap());
    assert_eq!(blocked.is_error, Some(true));
    assert_eq!(
        blocked.structured_content.unwrap()["reason_code"],
        "prior_read"
    );
}

#[test]
fn egress_policy_enforces_revocation_external_egress_payload_mode_and_audit_log() {
    struct RecordingAudit(Arc<Mutex<Vec<(String, String, String)>>>);
    impl AuditRecorder for RecordingAudit {
        fn record(
            &self,
            principal: &str,
            tool: &str,
            _repo: &str,
            _path: &str,
            outcome: &str,
            reason_code: &str,
        ) -> Result<(), String> {
            self.0.lock().unwrap().push((
                principal.to_owned(),
                tool.to_owned(),
                format!("{outcome}:{reason_code}"),
            ));
            Ok(())
        }
    }

    let app: Arc<dyn AppDispatcher> = Arc::new(App::new(DummyStore, VaultSnapshot::empty()));
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let audit: Arc<dyn AuditRecorder> = Arc::new(RecordingAudit(Arc::clone(&recorded)));

    // 1. Revoked repo fails closed with `revoked` and emits an audit event.
    let srv = TwoBrainMcp::try_new_with_audit(
        Arc::clone(&app),
        LaunchPolicy {
            principal: Some("agent-1".to_owned()),
            payload_mode: PayloadMode::Structured,
            egress: Some(EgressPolicy {
                revoked_repos: vec!["secret".to_owned()],
                egress_destination: "local".to_owned(),
                allow_external_egress: false,
                ..EgressPolicy::default()
            }),
            ..LaunchPolicy::default()
        },
        Some(audit),
    )
    .unwrap();
    let res = srv.dispatch_tool(
        "tb_content",
        json!({ "repo": "secret", "path": "a.md" })
            .as_object()
            .unwrap(),
    );
    assert_eq!(res.is_error, Some(true));
    assert!(
        res.content.is_empty(),
        "PayloadMode::Structured clears text"
    );
    assert_eq!(res.structured_content.unwrap()["reason_code"], "revoked");
    assert_eq!(recorded.lock().unwrap().len(), 1);
    assert_eq!(recorded.lock().unwrap()[0].2, "denied:revoked");

    // 2. External egress when allow_external_egress=false fails closed.
    let ext_srv = TwoBrainMcp::new(
        app,
        LaunchPolicy {
            payload_mode: PayloadMode::Text,
            egress: Some(EgressPolicy {
                egress_destination: "cloud-llm".to_owned(),
                allow_external_egress: false,
                ..EgressPolicy::default()
            }),
            ..LaunchPolicy::default()
        },
    );
    let ext_res = ext_srv.dispatch_tool("tb_overview", &Map::new());
    assert_eq!(ext_res.is_error, Some(true));
    assert!(
        ext_res.structured_content.is_none(),
        "PayloadMode::Text clears structured"
    );
}

#[test]
fn workflow_tools_are_opt_in_and_enforce_launch_grants() {
    let app: Arc<dyn AppDispatcher> = Arc::new(App::new(DummyStore, VaultSnapshot::empty()));
    let default_srv = TwoBrainMcp::new(Arc::clone(&app), LaunchPolicy::default());
    assert_eq!(default_srv.tools.len(), 38);

    let wf_srv = TwoBrainMcp::new(
        app,
        LaunchPolicy {
            allow_workflows: true,
            ..LaunchPolicy::default()
        },
    );
    assert_eq!(wf_srv.tools.len(), 43);
    assert!(
        wf_srv
            .tools
            .iter()
            .any(|t| t.name.as_ref() == "tb_task_next_step")
    );

    // Non-dry-run procedure without --allow-mutations MUST fail closed.
    let proc_args = json!({
        "spec": {
            "schema_version": "2brain.procedure/v1",
            "id": "p1",
            "title": "Test",
            "required_grants": [],
            "dry_run": false,
            "steps": [{ "op": "create_file", "repo": "vault", "path": "a.md", "content": "x" }],
            "postconditions": []
        }
    });
    let refused = wf_srv.dispatch_tool("tb_run_procedure", proc_args.as_object().unwrap());
    assert_eq!(refused.is_error, Some(true));
    assert_eq!(
        refused.structured_content.unwrap()["reason_code"],
        "launch_grant"
    );
}

#[test]
fn resource_subscriptions_parse_uris_advertise_capability_and_enforce_revocation() {
    let app: Arc<dyn AppDispatcher> = Arc::new(App::new(DummyStore, VaultSnapshot::empty()));
    let hub = ResourceUpdateHub::new();
    let mut rx = hub.subscribe();

    let srv = TwoBrainMcp::new(
        app,
        LaunchPolicy {
            egress: Some(EgressPolicy {
                revoked_repos: vec!["secret".to_owned()],
                egress_destination: "local".to_owned(),
                allow_external_egress: false,
                ..EgressPolicy::default()
            }),
            ..LaunchPolicy::default()
        },
    )
    .with_resource_updates(hub.clone());

    // Capability advertises `resources.subscribe = true`.
    let info = srv.get_info();
    assert_eq!(
        info.capabilities
            .resources
            .as_ref()
            .and_then(|r| r.subscribe),
        Some(true)
    );

    // URI parsing validates locators and rejects traversal / workflow static URIs.
    let ok_loc = parse_note_resource_uri("2brain://vault/notes/a.md").unwrap();
    assert_eq!(ok_loc.repo, "vault");
    assert_eq!(ok_loc.path, "notes/a.md");
    assert!(parse_note_resource_uri("2brain://vault/../etc/passwd").is_err());
    assert!(parse_note_resource_uri("2brain://workflow/answer-shape").is_err());

    // Subscription filter strips revoked repos and malformed URIs while keeping allowed ones.
    let mut req = SubscriptionFilter::new();
    req.resource_subscriptions = Some(vec![
        "2brain://vault/notes/a.md".to_owned(),
        "2brain://secret/private.md".to_owned(),
        "2brain://vault/../escape.md".to_owned(),
    ]);
    let accepted = srv.accepted_subscription_filter(&req).unwrap();
    assert_eq!(
        accepted.resource_subscriptions,
        Some(vec!["2brain://vault/notes/a.md".to_owned()])
    );

    // Broadcast hub delivers canonical `2brain://<repo>/<path>` URI updates.
    hub.notify_locator(&ok_loc);
    assert_eq!(rx.try_recv().unwrap(), "2brain://vault/notes/a.md");

    // Without an attached watcher hub, `resources.subscribe` is NOT advertised and
    // `accepted_subscription_filter` fails closed with `None`.
    let no_hub = TwoBrainMcp::new(
        Arc::new(App::new(DummyStore, VaultSnapshot::empty())),
        LaunchPolicy::default(),
    );
    assert_ne!(
        no_hub
            .get_info()
            .capabilities
            .resources
            .as_ref()
            .and_then(|r| r.subscribe),
        Some(true)
    );
    assert!(no_hub.accepted_subscription_filter(&req).is_none());

    // Blocked external egress also fails closed (`None`).
    let blocked = TwoBrainMcp::new(
        Arc::new(App::new(DummyStore, VaultSnapshot::empty())),
        LaunchPolicy {
            egress: Some(EgressPolicy {
                egress_destination: "cloud-llm".to_owned(),
                allow_external_egress: false,
                ..EgressPolicy::default()
            }),
            ..LaunchPolicy::default()
        },
    )
    .with_resource_updates(hub);
    assert!(blocked.accepted_subscription_filter(&req).is_none());
}

#[tokio::test]
async fn resources_subscribe_pushes_notification_over_mcp_wire() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let app: Arc<dyn AppDispatcher> = Arc::new(App::new(DummyStore, VaultSnapshot::empty()));
    let hub = ResourceUpdateHub::new();
    let server = TwoBrainMcp::new(app, LaunchPolicy::default()).with_resource_updates(hub.clone());

    let (client_io, server_io) = tokio::io::duplex(16 * 1024);
    let server_task = tokio::spawn(async move {
        let running = server.serve(server_io).await.expect("serve duplex");
        let _ = running.waiting().await;
    });

    let (client_read, mut client_write) = tokio::io::split(client_io);
    let mut lines = BufReader::new(client_read).lines();

    // 1. Legacy 2025-11-25 initialize handshake + initialized notification.
    let init_req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "sub-test", "version": "1.0" }
        }
    });
    client_write
        .write_all(format!("{init_req}\n").as_bytes())
        .await
        .unwrap();
    let init_resp = lines.next_line().await.unwrap().unwrap();
    assert!(
        init_resp.contains("\"subscribe\":true"),
        "init: {init_resp}"
    );

    let inited = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized"
    });
    client_write
        .write_all(format!("{inited}\n").as_bytes())
        .await
        .unwrap();

    // 2. Subscribe to `2brain://vault/notes/live.md`.
    let sub_req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "resources/subscribe",
        "params": { "uri": "2brain://vault/notes/live.md" }
    });
    client_write
        .write_all(format!("{sub_req}\n").as_bytes())
        .await
        .unwrap();
    let sub_resp = lines.next_line().await.unwrap().unwrap();
    assert!(sub_resp.contains("\"id\":2"), "sub resp: {sub_resp}");

    // Yield once so background fanout task is actively awaiting the broadcast receiver.
    tokio::task::yield_now().await;

    // 3. Emit watcher update for an unsubscribed note (ignored) and the subscribed note (pushed).
    hub.notify_locator(&Locator::new("vault", "notes/other.md").unwrap());
    hub.notify_locator(&Locator::new("vault", "notes/live.md").unwrap());

    let notif_line = tokio::time::timeout(std::time::Duration::from_secs(3), lines.next_line())
        .await
        .expect("timed out waiting for notifications/resources/updated")
        .unwrap()
        .unwrap();
    let notif: Value = serde_json::from_str(&notif_line).unwrap();
    assert_eq!(notif["method"], "notifications/resources/updated");
    assert_eq!(notif["params"]["uri"], "2brain://vault/notes/live.md");

    // 4. Unsubscribe cleanly.
    let unsub_req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "resources/unsubscribe",
        "params": { "uri": "2brain://vault/notes/live.md" }
    });
    client_write
        .write_all(format!("{unsub_req}\n").as_bytes())
        .await
        .unwrap();
    let unsub_resp = lines.next_line().await.unwrap().unwrap();
    assert!(unsub_resp.contains("\"id\":3"), "unsub resp: {unsub_resp}");

    drop(client_write);
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), server_task).await;
}

#[test]
fn facade_mode_and_response_ring_enforce_effect_separation_and_sem02_dedup() {
    let app = Arc::new(App::new(DummyStore, VaultSnapshot::empty()));
    let mcp = TwoBrainMcp::new(
        app,
        LaunchPolicy {
            tools_mode: ToolsMode::Facade,
            allow_mutations: true,
            allow_cognitive: true,
            ..LaunchPolicy::default()
        },
    );
    // Facade advertises only 4 router tools while keeping full underlying catalog intact.
    assert_eq!(mcp.tools.len(), 4);
    assert!(mcp.underlying_tools.len() >= 58);

    // Raw underlying tool calls are refused in facade mode.
    let raw_call = mcp.dispatch_entrypoint("tb_overview", &Map::new());
    assert_eq!(raw_call.is_error, Some(true));

    // Read-only router refuses mutating actions (effect-class separation).
    let mut bad_q = Map::new();
    bad_q.insert("action".into(), json!("edit_file"));
    let bad_q_res = mcp.dispatch_entrypoint("tb_query", &bad_q);
    assert_eq!(bad_q_res.is_error, Some(true));

    // tb_help returns capabilities & full schema of underlying tools.
    let mut help_caps = Map::new();
    help_caps.insert("action".into(), json!("capabilities"));
    let caps_res = mcp.dispatch_entrypoint("tb_help", &help_caps);
    assert_ne!(caps_res.is_error, Some(true));
    assert_eq!(
        caps_res.structured_content.as_ref().unwrap()["capabilities"]["mode"],
        json!("facade")
    );

    let mut help_desc = Map::new();
    help_desc.insert("action".into(), json!("describe_tool"));
    help_desc.insert("name".into(), json!("tb_context"));
    let desc_res = mcp.dispatch_entrypoint("tb_help", &help_desc);
    assert_ne!(desc_res.is_error, Some(true));

    // tb_mutate still enforces SEM-02 prior-read fail-closed gate.
    let mut mut_args = Map::new();
    mut_args.insert("action".into(), json!("edit_file"));
    mut_args.insert(
        "args".into(),
        json!({
            "repo": "vault",
            "path": "a.md",
            "expected_hash": "deadbeef",
            "old_str": "x",
            "new_str": "y"
        }),
    );
    let mut_res = mcp.dispatch_entrypoint("tb_mutate", &mut_args);
    assert_eq!(mut_res.is_error, Some(true));
    let mut_msg = format!("{:?}", mut_res.content);
    assert!(
        mut_msg.contains("prior_read") || mut_msg.contains("tb_content"),
        "facade tb_mutate must enforce SEM-02: {mut_msg}"
    );

    // ResponseRing inspect works through tb_query(action="response_ring") and session clones stay isolated.
    let mut ring_q = Map::new();
    ring_q.insert("action".into(), json!("response_ring"));
    ring_q.insert("args".into(), json!({ "op": "peek" }));
    let ring_res = mcp.dispatch_entrypoint("tb_query", &ring_q);
    assert_ne!(ring_res.is_error, Some(true));
    assert_eq!(
        ring_res.structured_content.as_ref().unwrap()["response_ring"]["total_entries"],
        json!(0)
    );

    // Regression (B2 & NB2): resolve_entrypoint rejects raw cognitive tools in facade mode,
    // unwraps `tb_analyze` async_task cleanly, and `tb_help` describes `tb_response_ring` & `tb_record_feedback`.
    let mut raw_async = Map::new();
    raw_async.insert("async_task".into(), json!(true));
    assert!(
        mcp.resolve_entrypoint("tb_record_decision", &raw_async)
            .is_err()
    );

    let mut facade_async = Map::new();
    facade_async.insert("action".into(), json!("record_decision"));
    facade_async.insert(
        "args".into(),
        json!({ "target_id": "q_1", "target_kind": "question", "async_task": true }),
    );
    let (resolved_name, resolved_args) = mcp
        .resolve_entrypoint("tb_analyze", &facade_async)
        .expect("tb_analyze unwraps cleanly");
    assert_eq!(resolved_name, "tb_record_decision");
    assert_eq!(resolved_args.get("async_task"), Some(&json!(true)));

    for tool_name in [
        "tb_response_ring",
        "tb_record_feedback",
        "tb_blast_radius",
        "tb_health_grade",
    ] {
        let mut desc_args = Map::new();
        desc_args.insert("action".into(), json!("describe_tool"));
        desc_args.insert("name".into(), json!(tool_name));
        let res = mcp.dispatch_entrypoint("tb_help", &desc_args);
        assert_ne!(
            res.is_error,
            Some(true),
            "tb_help must describe {tool_name}"
        );
    }

    // Wave 12C: facade tb_analyze routes blast_radius and health_grade cleanly.
    let mut br_args = Map::new();
    br_args.insert("action".into(), json!("health_grade"));
    br_args.insert("args".into(), json!({}));
    let hg_res = mcp.dispatch_entrypoint("tb_analyze", &br_args);
    assert_ne!(hg_res.is_error, Some(true));
    assert!(hg_res.structured_content.as_ref().unwrap()["health_grade"].is_object());

    let mut bl_args = Map::new();
    bl_args.insert("action".into(), json!("blast_radius"));
    bl_args.insert("args".into(), json!({ "repo": "vault", "path": "a.md" }));
    let bl_res = mcp.dispatch_entrypoint("tb_analyze", &bl_args);
    assert_ne!(bl_res.is_error, Some(true));
    assert!(bl_res.structured_content.as_ref().unwrap()["blast_radius"].is_object());
}

#[test]
fn blast_radius_and_health_grade_enforce_repo_revocation_isolation() {
    struct RecordingDispatcher(Mutex<Vec<(String, Value)>>);
    impl AppDispatcher for RecordingDispatcher {
        fn call_read(
            &self,
            verb: &str,
            args: &serde_json::Map<String, Value>,
        ) -> Result<Value, tb_app::AppError> {
            self.0
                .lock()
                .unwrap()
                .push((verb.to_owned(), Value::Object(args.clone())));
            Ok(json!({ verb: { "ok": true } }))
        }
        fn call_mutation(
            &self,
            _verb: &str,
            _args: &serde_json::Map<String, Value>,
        ) -> Result<tb_app::IdempotentOutcome, tb_app::AppError> {
            Err(tb_app::AppError::InvalidArguments("unused".into()))
        }
    }

    let rec = Arc::new(RecordingDispatcher(Mutex::new(Vec::new())));
    let rec_clone = Arc::clone(&rec);
    let mcp = TwoBrainMcp::new(
        rec_clone,
        LaunchPolicy {
            allow_cognitive: true,
            egress: Some(EgressPolicy {
                allowed_repos: vec!["own".into()],
                revoked_repos: vec!["secret".into()],
                ..EgressPolicy::default()
            }),
            ..LaunchPolicy::default()
        },
    );

    // Missing repo is rejected under repo restrictions.
    let missing = mcp.dispatch_entrypoint("tb_health_grade", &Map::new());
    assert_eq!(missing.is_error, Some(true));

    // Revoked scope_repo is rejected.
    let mut bad_scope = Map::new();
    bad_scope.insert("repo".into(), json!("own"));
    bad_scope.insert("path".into(), json!("core.md"));
    bad_scope.insert("scope_repo".into(), json!("secret"));
    assert_eq!(
        mcp.dispatch_entrypoint("tb_blast_radius", &bad_scope)
            .is_error,
        Some(true)
    );

    // Allowed repo succeeds and forces scope_repo = "own" on blast_radius (Rule #18).
    let mut ok_args = Map::new();
    ok_args.insert("repo".into(), json!("own"));
    ok_args.insert("path".into(), json!("core.md"));
    let res = mcp.dispatch_entrypoint("tb_blast_radius", &ok_args);
    assert_ne!(res.is_error, Some(true));

    // Health grade scoped to `own` succeeds.
    let mut hg_args = Map::new();
    hg_args.insert("repo".into(), json!("own"));
    let hg = mcp.dispatch_entrypoint("tb_health_grade", &hg_args);
    assert_ne!(hg.is_error, Some(true));

    let calls = rec.0.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].0, "blast_radius");
    assert_eq!(calls[0].1["scope_repo"], json!("own"));
    assert_eq!(calls[1].0, "health_grade");
    assert_eq!(calls[1].1["repo"], json!("own"));
}

#[test]
fn risk_ack_gate_enforces_token_binding_for_delete_rename_batch_and_rename_type() {
    struct RiskDispatcher;
    impl AppDispatcher for RiskDispatcher {
        fn call_read(
            &self,
            verb: &str,
            args: &serde_json::Map<String, Value>,
        ) -> Result<Value, tb_app::AppError> {
            match verb {
                "content" => Ok(json!({
                    "content": {
                        "repo": args["repo"],
                        "path": args["path"],
                        "hash": "deadbeef",
                        "sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                        "truncated": false,
                        "text": "# High Impact Hub\n"
                    }
                })),
                "blast_radius" => {
                    let high = args["path"].as_str() == Some("hub.md");
                    Ok(json!({
                        "blast_radius": {
                            "target_present": true,
                            "fan_in": if high { 12 } else { 1 },
                            "risk_level": if high { "high" } else { "low" },
                            "requires_risk_ack": high
                        }
                    }))
                }
                "preview_mutation" => {
                    let op = args["op"].as_str().unwrap_or("");
                    if op == "rename_type" {
                        Ok(json!({
                            "preview_mutation": {
                                "op": "rename_type",
                                "repo": args.get("repo").and_then(Value::as_str).unwrap_or("vault"),
                                "old_name": args["old_name"],
                                "new_name": args["new_name"],
                                "would_succeed": true,
                                "blast_radius": {
                                    "fan_in": 10,
                                    "risk_level": "high",
                                    "requires_risk_ack": true
                                }
                            }
                        }))
                    } else {
                        Ok(json!({
                            "preview_mutation": {
                                "op": op,
                                "repo": args["repo"],
                                "path": args["path"],
                                "new_path": args.get("new_path").cloned().unwrap_or(Value::Null),
                                "would_succeed": true,
                                "target_hash": "deadbeef",
                                "target_sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                                "blast_radius": {
                                    "fan_in": 12,
                                    "risk_level": "high",
                                    "requires_risk_ack": true
                                }
                            }
                        }))
                    }
                }
                "context" => Ok(json!({
                    "context": {
                        "etag": "\"g1-abcd\"",
                        "not_modified": args.get("if_none_match").and_then(Value::as_str) == Some("\"g1-abcd\""),
                        "budget": {
                            "saved_tokens": 500,
                            "saved_notes": 1,
                            "saved_locators": [{ "repo": "vault", "path": "hub.md" }]
                        },
                        "fragments": []
                    }
                })),
                _ => Ok(json!({ verb: { "ok": true } })),
            }
        }

        fn call_mutation(
            &self,
            verb: &str,
            _args: &serde_json::Map<String, Value>,
        ) -> Result<tb_app::IdempotentOutcome, tb_app::AppError> {
            Ok(tb_app::IdempotentOutcome {
                payload: json!({ verb: { "ok": true } }),
                outcome_state: Some("committed"),
                replayed: false,
            })
        }
    }

    let mcp = TwoBrainMcp::new(
        Arc::new(RiskDispatcher),
        LaunchPolicy {
            allow_mutations: true,
            require_risk_ack: true,
            ..LaunchPolicy::default()
        },
    );

    // Arm SEM-02 whole read for hub.md and leaf.md.
    let mut r_hub = Map::new();
    r_hub.insert("repo".into(), json!("vault"));
    r_hub.insert("path".into(), json!("hub.md"));
    let hub_read = mcp.dispatch_entrypoint("tb_content", &r_hub);
    let hub_receipt = hub_read.structured_content.as_ref().unwrap()["content"]["read_receipt"]
        .as_str()
        .unwrap()
        .to_owned();

    // Low blast-radius leaf delete succeeds without risk_ack_token.
    let mut r_leaf = Map::new();
    r_leaf.insert("repo".into(), json!("vault"));
    r_leaf.insert("path".into(), json!("leaf.md"));
    let leaf_read = mcp.dispatch_entrypoint("tb_content", &r_leaf);
    let leaf_receipt = leaf_read.structured_content.as_ref().unwrap()["content"]["read_receipt"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut del_leaf = Map::new();
    del_leaf.insert("repo".into(), json!("vault"));
    del_leaf.insert("path".into(), json!("leaf.md"));
    del_leaf.insert("expected_hash".into(), json!("deadbeef"));
    del_leaf.insert("read_receipt".into(), json!(leaf_receipt));
    assert_ne!(
        mcp.dispatch_entrypoint("tb_delete_file", &del_leaf)
            .is_error,
        Some(true)
    );

    // High blast-radius hub delete FAILS CLOSED without risk_ack_token.
    let mut del_hub = Map::new();
    del_hub.insert("repo".into(), json!("vault"));
    del_hub.insert("path".into(), json!("hub.md"));
    del_hub.insert("expected_hash".into(), json!("deadbeef"));
    del_hub.insert("read_receipt".into(), json!(hub_receipt.clone()));
    let denied = mcp.dispatch_entrypoint("tb_delete_file", &del_hub);
    assert_eq!(denied.is_error, Some(true));
    let denied_msg = serde_json::to_string(&denied).unwrap();
    assert!(denied_msg.contains("policy/risk_ack"));

    // Preview issues signed risk_ack_token bound to ("delete_file", "vault", "hub.md", hash).
    let mut pm_del = Map::new();
    pm_del.insert("op".into(), json!("delete_file"));
    pm_del.insert("repo".into(), json!("vault"));
    pm_del.insert("path".into(), json!("hub.md"));
    let pm_res = mcp.dispatch_entrypoint("tb_preview_mutation", &pm_del);
    let del_tok = pm_res.structured_content.as_ref().unwrap()["preview_mutation"]["risk_ack_token"]
        .as_str()
        .expect("risk_ack_token issued by preview")
        .to_owned();

    // Cross-operation replay (using delete_file token on rename) MUST be rejected.
    let mut ren_hub = del_hub.clone();
    ren_hub.insert("new_path".into(), json!("hub-renamed.md"));
    ren_hub.insert("risk_ack_token".into(), json!(del_tok.clone()));
    assert_eq!(
        mcp.dispatch_entrypoint("tb_rename", &ren_hub).is_error,
        Some(true)
    );

    // Batch containing high-blast delete without token MUST fail closed.
    let mut batch_bad = Map::new();
    batch_bad.insert(
        "operations".into(),
        json!([{
            "op": "delete_file",
            "repo": "vault",
            "path": "hub.md",
            "expected_hash": "deadbeef",
            "read_receipt": hub_receipt
        }]),
    );
    assert_eq!(
        mcp.dispatch_entrypoint("tb_batch", &batch_bad).is_error,
        Some(true)
    );

    // B1: rename token binds exact `new_path` — token for archive/hub.md MUST fail on unrelated.md!
    let mut pm_ren = Map::new();
    pm_ren.insert("op".into(), json!("rename"));
    pm_ren.insert("repo".into(), json!("vault"));
    pm_ren.insert("path".into(), json!("hub.md"));
    pm_ren.insert("new_path".into(), json!("archive/hub.md"));
    let pm_ren_res = mcp.dispatch_entrypoint("tb_preview_mutation", &pm_ren);
    let ren_tok =
        pm_ren_res.structured_content.as_ref().unwrap()["preview_mutation"]["risk_ack_token"]
            .as_str()
            .expect("rename risk_ack_token")
            .to_owned();
    let mut ren_sub = del_hub.clone();
    ren_sub.insert("new_path".into(), json!("unrelated.md"));
    ren_sub.insert("risk_ack_token".into(), json!(ren_tok.clone()));
    assert_eq!(
        mcp.dispatch_entrypoint("tb_rename", &ren_sub).is_error,
        Some(true),
        "B1: rename risk_ack_token must reject substituted new_path"
    );
    ren_sub.insert("new_path".into(), json!("archive/hub.md"));
    assert_ne!(
        mcp.dispatch_entrypoint("tb_rename", &ren_sub).is_error,
        Some(true),
        "B1: rename risk_ack_token must accept matching new_path"
    );

    // B2: non-canonical path with empty segment (`notes//hub.md`) must be rejected.
    assert!(Locator::new("vault", "notes//hub.md").is_err());

    // Valid risk_ack_token unlocks tb_delete_file.
    del_hub.insert("risk_ack_token".into(), json!(del_tok));
    assert_ne!(
        mcp.dispatch_entrypoint("tb_delete_file", &del_hub).is_error,
        Some(true)
    );

    // B3: rename_type token is strictly case-sensitive on new_name (`Memo` != `memo`).
    let mut rt_args = Map::new();
    rt_args.insert("repo".into(), json!("vault"));
    rt_args.insert("old_name".into(), json!("note"));
    rt_args.insert("new_name".into(), json!("Memo"));
    assert_eq!(
        mcp.dispatch_entrypoint("tb_rename_type", &rt_args).is_error,
        Some(true)
    );
    let mut pm_rt = rt_args.clone();
    pm_rt.insert("op".into(), json!("rename_type"));
    let pm_rt_res = mcp.dispatch_entrypoint("tb_preview_mutation", &pm_rt);
    let rt_tok =
        pm_rt_res.structured_content.as_ref().unwrap()["preview_mutation"]["risk_ack_token"]
            .as_str()
            .unwrap()
            .to_owned();
    let mut rt_case_swap = rt_args.clone();
    rt_case_swap.insert("new_name".into(), json!("memo"));
    rt_case_swap.insert("risk_ack_token".into(), json!(rt_tok.clone()));
    assert_eq!(
        mcp.dispatch_entrypoint("tb_rename_type", &rt_case_swap)
            .is_error,
        Some(true),
        "B3: rename_type risk_ack_token must reject case-swapped new_name"
    );
    rt_args.insert("risk_ack_token".into(), json!(rt_tok));
    assert_ne!(
        mcp.dispatch_entrypoint("tb_rename_type", &rt_args).is_error,
        Some(true)
    );

    // Conservative session savings ledger credits dedup + context ETag once per note/etag.
    let mut dedup_read = r_hub.clone();
    dedup_read.insert("dedup".into(), json!(true));
    let _ = mcp.dispatch_entrypoint("tb_content", &r_hub);
    let _ = mcp.dispatch_entrypoint("tb_content", &dedup_read);
    let _ = mcp.dispatch_entrypoint("tb_content", &dedup_read); // repeat hit -> uncapped only
    let mut ctx_args = Map::new();
    ctx_args.insert("query".into(), json!("hub"));
    ctx_args.insert("if_none_match".into(), json!("\"g1-abcd\""));
    let _ = mcp.dispatch_entrypoint("tb_context", &ctx_args);
    let _ = mcp.dispatch_entrypoint("tb_context", &ctx_args); // repeat hit -> uncapped only

    let mut sav_args = Map::new();
    sav_args.insert("op".into(), json!("savings"));
    let sav = mcp.dispatch_entrypoint("tb_response_ring", &sav_args);
    let s = &sav.structured_content.as_ref().unwrap()["response_ring"]["savings"];
    assert_eq!(s["content_dedup_credits"], json!(1));
    assert_eq!(s["context_etag_credits"], json!(1));
    assert_eq!(s["repeat_hits_uncapped"], json!(2));
    assert!(s["credited_saved_tokens"].as_u64().unwrap() > 500);
}

#[test]
fn tb_doctor_requires_cognitive_grant_works_via_facade_and_enforces_repo_isolation() {
    let mut snap = VaultSnapshot::empty();
    for repo in ["public", "secret"] {
        Arc::make_mut(&mut snap.members).insert(
            repo.to_owned(),
            tb_app::MemberMeta {
                repo: repo.to_owned(),
                root: format!("/tmp/{repo}"),
                role: "own".to_owned(),
                deps: Vec::new(),
            },
        );
    }

    let app = Arc::new(App::new(DummyStore, snap));
    // 1. Default read-only policy preserves 38-tool baseline and rejects tb_doctor.
    let ro_mcp = TwoBrainMcp::new(
        Arc::clone(&app) as Arc<dyn AppDispatcher>,
        LaunchPolicy::default(),
    );
    assert_eq!(ro_mcp.tools.len(), 38);
    assert_eq!(
        ro_mcp
            .dispatch_entrypoint("tb_doctor", &Map::new())
            .is_error,
        Some(true)
    );

    // 2. Facade + allow_cognitive + repo revocation enforces Rule #18 on tb_doctor.
    let pol = LaunchPolicy {
        allow_cognitive: true,
        tools_mode: ToolsMode::Facade,
        egress: Some(EgressPolicy {
            revoked_repos: vec!["secret".to_owned()],
            ..EgressPolicy::default()
        }),
        ..LaunchPolicy::default()
    };
    let mcp = TwoBrainMcp::new(app, pol);

    // Missing repo fails closed under repo restrictions.
    let mut missing_repo = Map::new();
    missing_repo.insert("action".into(), json!("doctor"));
    missing_repo.insert("args".into(), json!({}));
    assert_eq!(
        mcp.dispatch_entrypoint("tb_analyze", &missing_repo)
            .is_error,
        Some(true)
    );

    // Revoked repo fails closed.
    let mut revoked_call = Map::new();
    revoked_call.insert("action".into(), json!("doctor"));
    revoked_call.insert("args".into(), json!({ "repo": "secret" }));
    assert_eq!(
        mcp.dispatch_entrypoint("tb_analyze", &revoked_call)
            .is_error,
        Some(true)
    );

    // Allowed repo succeeds and returns valid 2brain.doctor/v1 scoped report.
    let mut ok_call = Map::new();
    ok_call.insert("action".into(), json!("doctor"));
    ok_call.insert("args".into(), json!({ "repo": "public" }));
    let res = mcp.dispatch_entrypoint("tb_analyze", &ok_call);
    assert_ne!(res.is_error, Some(true));
    let doc = &res.structured_content.as_ref().unwrap()["doctor"];
    assert_eq!(doc["schema_version"], json!("2brain.doctor/v1"));
    assert_eq!(doc["scope_repo"], json!("public"));
    assert_eq!(doc["summary"]["errored"], json!(0));

    // Wave 14B: tb_surprising_connections under facade + repo revocation enforces Rule #18.
    let mut sc_missing = Map::new();
    sc_missing.insert("action".into(), json!("surprising_connections"));
    sc_missing.insert("args".into(), json!({}));
    assert_eq!(
        mcp.dispatch_entrypoint("tb_analyze", &sc_missing).is_error,
        Some(true)
    );
    let mut sc_revoked = Map::new();
    sc_revoked.insert("action".into(), json!("surprising_connections"));
    sc_revoked.insert("args".into(), json!({ "repo": "secret" }));
    assert_eq!(
        mcp.dispatch_entrypoint("tb_analyze", &sc_revoked).is_error,
        Some(true)
    );
    let mut sc_ok = Map::new();
    sc_ok.insert("action".into(), json!("surprising_connections"));
    sc_ok.insert("args".into(), json!({ "repo": "public", "limit": 5 }));
    let sc_res = mcp.dispatch_entrypoint("tb_analyze", &sc_ok);
    assert_ne!(sc_res.is_error, Some(true));
    let sc = &sc_res.structured_content.as_ref().unwrap()["surprising_connections"];
    assert_eq!(sc["schema_version"], json!("2brain.surprising/v1"));
    assert_eq!(sc["scope_repo"], json!("public"));
}

#[test]
fn wave19_schema_parity_rule18_link_isolation_and_poisoned_ledger_fail_closed() {
    struct RecordingDispatcher {
        calls: std::sync::Mutex<Vec<(String, Map<String, Value>)>>,
    }
    impl AppDispatcher for RecordingDispatcher {
        fn call_read(&self, verb: &str, args: &Map<String, Value>) -> Result<Value, AppError> {
            self.calls
                .lock()
                .unwrap()
                .push((verb.to_owned(), args.clone()));
            Ok(json!({ verb: { "ok": true, "scope_repo": args.get("scope_repo") } }))
        }
        fn call_mutation(
            &self,
            _verb: &str,
            _args: &Map<String, Value>,
        ) -> Result<tb_app::IdempotentOutcome, AppError> {
            Ok(tb_app::IdempotentOutcome {
                payload: json!({ "ok": true }),
                outcome_state: Some("committed"),
                replayed: false,
            })
        }
    }

    let rec = Arc::new(RecordingDispatcher {
        calls: std::sync::Mutex::new(Vec::new()),
    });
    let pol = LaunchPolicy {
        allow_mutations: true,
        allow_cognitive: true,
        allow_workflows: true,
        egress: Some(EgressPolicy {
            revoked_repos: vec!["secret".to_owned()],
            ..EgressPolicy::default()
        }),
        ..LaunchPolicy::default()
    };
    let mcp = TwoBrainMcp::new(Arc::clone(&rec) as Arc<dyn AppDispatcher>, pol);

    // 1. P1 Rule #18: tb_graph_health blocked and tb_follow to ::secret denied.
    let gh = mcp.dispatch_tool(
        "tb_graph_health",
        json!({ "repo": "public" }).as_object().unwrap(),
    );
    assert_eq!(gh.is_error, Some(true));

    let flw = mcp.dispatch_tool(
        "tb_follow",
        json!({ "repo": "public", "target": "hidden::secret" })
            .as_object()
            .unwrap(),
    );
    assert_eq!(flw.is_error, Some(true));

    // 2. P1 Rule #18: references/children/neighborhood/follow/resolved inject scope_repo="public".
    for (tool, args) in [
        ("tb_references", json!({ "repo": "public", "path": "a.md" })),
        ("tb_children", json!({ "repo": "public", "path": "a.md" })),
        (
            "tb_neighborhood",
            json!({ "repo": "public", "path": "a.md", "depth": 2 }),
        ),
        ("tb_resolved", json!({ "repo": "public", "path": "a.md" })),
        ("tb_follow", json!({ "repo": "public", "target": "b" })),
    ] {
        let res = mcp.dispatch_tool(tool, args.as_object().unwrap());
        assert_ne!(res.is_error, Some(true), "{tool} failed: {res:?}");
    }
    let logged = rec.calls.lock().unwrap();
    assert_eq!(logged.len(), 5);
    for (verb, forwarded) in logged.iter() {
        assert_eq!(
            forwarded.get("scope_repo").and_then(Value::as_str),
            Some("public"),
            "Rule #18: {verb} did not forward scope_repo='public'"
        );
    }
    drop(logged);

    // 3. P1 Poisoned ReadLedger fails closed on BOTH tb_write_file AND tb_run_procedure.
    std::thread::scope(|s| {
        let _ = s
            .spawn(|| {
                let _guard = mcp.ledger.lock().unwrap();
                panic!("intentional poison");
            })
            .join();
    });
    let write_denied = mcp.dispatch_tool(
        "tb_write_file",
        json!({
            "repo": "public",
            "path": "a.md",
            "expected_hash": "0000000000000000",
            "content": "poison bypass attempt"
        })
        .as_object()
        .unwrap(),
    );
    assert_eq!(write_denied.is_error, Some(true));

    let proc_denied = mcp.dispatch_tool(
        "tb_run_procedure",
        json!({
            "spec": {
                "schema_version": "2brain.procedure/v1",
                "id": "p1",
                "title": "Poison test",
                "required_grants": ["mutations"],
                "dry_run": false,
                "steps": [{
                    "op": "write_file",
                    "repo": "public",
                    "path": "a.md",
                    "expected_hash": "0000000000000000",
                    "content": "poison bypass"
                }],
                "postconditions": []
            }
        })
        .as_object()
        .unwrap(),
    );
    assert_eq!(proc_denied.is_error, Some(true));
}

#[test]
fn catalog_schema_facade_bijection_and_38_54_baseline_counts() {
    let sum = catalog_summary();
    assert_eq!(sum.readonly, 38, "default RO baseline must remain 38");
    assert_eq!(sum.core_total, 54, "core full baseline must remain 54");
    assert_eq!(sum.cognitive, 16, "cognitive tier must have 16 tools");
    assert_eq!(sum.workflows, 5, "workflow tier must have 5 tools");
    assert_eq!(sum.ingest, 1, "ingest tier must have 1 tool");
    assert_eq!(sum.session_internal, 1, "tb_response_ring internal spec");

    let all_policy = LaunchPolicy {
        allow_mutations: true,
        allow_composition: true,
        allow_workspace_shape: true,
        allow_ingest: true,
        allow_cognitive: true,
        allow_workflows: true,
        ..LaunchPolicy::default()
    };
    assert_eq!(build_tool_catalog(&all_policy).len(), sum.advertised_max);

    let mut seen_names = HashSet::new();
    let mut seen_actions = HashSet::new();
    let app = App::new(DummyStore, VaultSnapshot::empty());

    for spec in TOOL_CATALOG {
        assert!(
            seen_names.insert(spec.name),
            "duplicate tool name in TOOL_CATALOG: {}",
            spec.name
        );
        assert!(
            seen_actions.insert(spec.action),
            "duplicate tool action in TOOL_CATALOG: {}",
            spec.action
        );
        assert_eq!(
            spec.name.strip_prefix("tb_"),
            Some(spec.action),
            "tool name/action mismatch for {}",
            spec.name
        );
        assert!(
            schemas::has_explicit_schema(spec.name),
            "missing explicit schema in schemas::full_schema_for for '{}'",
            spec.name
        );
        let sch = schemas::full_schema_for(spec.name);
        assert_eq!(sch.get("type").and_then(Value::as_str), Some("object"));

        // Verify facade bijection.
        match spec.facade_router {
            FacadeRouter::Query => {
                assert_eq!(
                    facade::resolve_facade_action("tb_query", spec.action, &all_policy).unwrap(),
                    spec.name
                );
            }
            FacadeRouter::Mutate => {
                assert_eq!(
                    facade::resolve_facade_action("tb_mutate", spec.action, &all_policy).unwrap(),
                    spec.name
                );
            }
            FacadeRouter::Analyze => {
                assert_eq!(
                    facade::resolve_facade_action("tb_analyze", spec.action, &all_policy).unwrap(),
                    spec.name
                );
            }
            FacadeRouter::Help => {
                assert!(matches!(spec.name, "tb_describe_tool" | "tb_search_tools"));
            }
        }

        // Verify AppDispatcher verb parity for every non-MCP-only tool.
        let mcp_only = matches!(
            spec.name,
            "tb_describe_tool"
                | "tb_search_tools"
                | "tb_response_ring"
                | "tb_task_checkpoint"
                | "tb_task_resume"
                | "tb_task_list"
        );
        if !mcp_only {
            let empty = Map::new();
            // Note: `tb_record_decision` and `tb_record_feedback` route via call_read on AppDispatcher.
            let is_app_mutation = spec.is_mutating && spec.name != "tb_record_decision";
            let err_msg = if is_app_mutation {
                app.call_mutation(spec.action, &empty)
                    .err()
                    .map(|e| e.to_string())
                    .unwrap_or_default()
            } else {
                app.call_read(spec.action, &empty)
                    .err()
                    .map(|e| e.to_string())
                    .unwrap_or_default()
            };
            assert!(
                !err_msg.contains("unknown read verb")
                    && !err_msg.contains("unknown mutation verb"),
                "TOOL_CATALOG entry '{}' has no matching AppDispatcher verb (got: {err_msg})",
                spec.name
            );
        }
    }

    // Verify tb_search_tools returns full catalog (>54) AND discovers tb_response_ring.
    let mcp_all = TwoBrainMcp::new(Arc::new(app), all_policy);
    let search_all = mcp_all.dispatch_tool(
        "tb_search_tools",
        json!({ "query": "tb_", "limit": 100 }).as_object().unwrap(),
    );
    assert_ne!(search_all.is_error, Some(true));
    let found = search_all.structured_content.as_ref().unwrap()["search_tools"]
        .as_array()
        .unwrap();
    assert_eq!(
        found.len(),
        sum.total_specs,
        "tb_search_tools(limit=100) must return every searchable spec including tb_response_ring"
    );
    assert!(
        found
            .iter()
            .any(|t| t["name"].as_str() == Some("tb_response_ring")),
        "tb_response_ring must be discoverable via tb_search_tools"
    );
}

#[test]
fn tb_task_next_step_works_direct_facade_socket_and_enforces_rule18() {
    struct MemTaskStore(std::sync::Mutex<HashMap<String, TaskPacket>>);
    impl TaskStorePort for MemTaskStore {
        fn create_task(&self, packet: TaskPacket) -> Result<TaskPacket, AppError> {
            self.0
                .lock()
                .unwrap()
                .insert(packet.task_id.clone(), packet.clone());
            Ok(packet)
        }
        fn load_task(&self, task_id: &str) -> Result<TaskPacket, AppError> {
            self.0
                .lock()
                .unwrap()
                .get(task_id)
                .cloned()
                .ok_or_else(|| AppError::NotFound(task_id.to_owned()))
        }
        fn list_tasks(&self) -> Result<Vec<TaskPacket>, AppError> {
            Ok(self.0.lock().unwrap().values().cloned().collect())
        }
        fn checkpoint_task(
            &self,
            task_id: &str,
            _expected_revision: u64,
            next: TaskPacket,
            _allow_drop_critical: bool,
            _scope_guard: Option<&TaskScopeGuard>,
        ) -> Result<TaskPacket, AppError> {
            self.0
                .lock()
                .unwrap()
                .insert(task_id.to_owned(), next.clone());
            Ok(next)
        }
    }

    let make_pkt = |id: &str, repos: Vec<&str>| TaskPacket {
        schema_version: tb_contracts::TASK_PACKET_SCHEMA_VERSION.to_owned(),
        task_id: id.to_owned(),
        revision: 1,
        title: format!("Task {id}"),
        status: tb_contracts::TaskStatus::Open,
        criterion_revision: "2brain.criterion/v1".to_owned(),
        scope_repos: repos.into_iter().map(str::to_owned).collect(),
        obligations: Vec::new(),
        budget: tb_contracts::TaskBudget {
            max_actions: 5,
            spent_actions: 0,
            max_tokens: 2000,
            spent_tokens: 0,
        },
        completed_steps: Vec::new(),
        unchecked_steps: vec!["verify".to_owned()],
        rejected_routes: Vec::new(),
        pending_operations: Vec::new(),
        evidence_digests: std::collections::BTreeMap::new(),
        updated_by: "test".to_owned(),
        updated_unix: 0,
    };

    let mut map = HashMap::new();
    map.insert("t-pub".to_owned(), make_pkt("t-pub", vec!["public"]));
    map.insert("t-unscoped".to_owned(), make_pkt("t-unscoped", vec![]));
    map.insert("t-rev".to_owned(), make_pkt("t-rev", vec!["secret"]));
    let task_store: Arc<dyn TaskStorePort> = Arc::new(MemTaskStore(std::sync::Mutex::new(map)));

    let mut snap = VaultSnapshot::empty();
    Arc::make_mut(&mut snap.members).insert(
        "public".to_owned(),
        tb_app::MemberMeta {
            repo: "public".to_owned(),
            root: "/tmp/public".to_owned(),
            role: "own".to_owned(),
            deps: Vec::new(),
        },
    );
    let app = Arc::new(App::new(DummyStore, snap));

    // 1. Gated behind --allow-workflows and budget-exempt.
    assert!(budget::is_budget_exempt_tool("tb_task_next_step"));
    let mcp_no_wf = TwoBrainMcp::new(
        Arc::clone(&app) as Arc<dyn AppDispatcher>,
        LaunchPolicy::default(),
    )
    .with_task_store(Arc::clone(&task_store));
    let denied = mcp_no_wf.dispatch_tool(
        "tb_task_next_step",
        json!({ "task_id": "t-pub" }).as_object().unwrap(),
    );
    assert_eq!(denied.is_error, Some(true));
    assert!(
        denied.structured_content.as_ref().unwrap()["error"]
            .as_str()
            .unwrap()
            .contains("policy/launch_grant")
    );

    // 2. Works directly AND via facade `tb_query(action="task_next_step")` while blocking
    //    unscoped and revoked TaskPackets under `--policy` (Rule #18).
    let wf_pol = LaunchPolicy {
        allow_workflows: true,
        tools_mode: ToolsMode::Facade,
        egress: Some(EgressPolicy {
            allowed_repos: vec!["public".to_owned()],
            revoked_repos: vec!["secret".to_owned()],
            ..EgressPolicy::default()
        }),
        ..LaunchPolicy::default()
    };
    assert_eq!(
        facade::resolve_facade_action("tb_query", "task_next_step", &wf_pol).unwrap(),
        "tb_task_next_step"
    );
    let mcp_wf = TwoBrainMcp::new(app, wf_pol).with_task_store(task_store);

    let ok = mcp_wf.dispatch_tool(
        "tb_task_next_step",
        json!({
            "task_id": "t-pub",
            "candidates": [{
                "route_kind": "tb_search",
                "route_params": "q=abc",
                "estimated_calls": 1,
                "estimated_tokens": 100,
                "permitted": true,
                "targets": ["verify"]
            }]
        })
        .as_object()
        .unwrap(),
    );
    assert_ne!(ok.is_error, Some(true), "expected ok, got: {ok:?}");
    assert_eq!(
        ok.structured_content.as_ref().unwrap()["decision"],
        "execute"
    );

    // Unscoped and revoked tasks fail closed under Rule #18 with uniform redacted errors (NB5).
    for blocked_id in ["t-unscoped", "t-rev"] {
        let blocked = mcp_wf.dispatch_tool(
            "tb_task_next_step",
            json!({ "task_id": blocked_id }).as_object().unwrap(),
        );
        assert_eq!(blocked.is_error, Some(true));
        let err_s = blocked.structured_content.as_ref().unwrap()["error"]
            .as_str()
            .unwrap();
        assert!(
            err_s.contains("policy/revoked")
                && err_s.contains("outside authorized repository scope"),
            "expected uniform policy/revoked for {blocked_id}, got: {err_s}"
        );
        assert!(
            !err_s.contains("secret"),
            "NB5: revoked repo name leaked in tb_task_next_step error: {err_s}"
        );

        let resumed = mcp_wf.dispatch_tool(
            "tb_task_resume",
            json!({ "task_id": blocked_id }).as_object().unwrap(),
        );
        assert_eq!(resumed.is_error, Some(true));
        let res_err = resumed.structured_content.as_ref().unwrap()["error"]
            .as_str()
            .unwrap();
        assert!(res_err.contains("outside authorized repository scope"));
        assert!(!res_err.contains("secret"));
    }
}

#[test]
fn rule18_blocks_mutation_outcome_and_cross_repo_schema_oracles() {
    let mut registry = tb_schema::SchemaRegistry::new();
    registry.add_dep("public", "revoked");
    registry
        .insert(tb_schema::parse_type_def("public", "base", "fields:\n  tldr: String\n").unwrap());
    registry.insert(tb_schema::parse_type_def("public", "pub_sub", "extends: base\n").unwrap());
    registry.insert(
        tb_schema::parse_type_def("revoked", "secret", "fields:\n  tldr: String\n").unwrap(),
    );
    registry.insert(
        tb_schema::parse_type_def("revoked", "rev_sub", "extends: base::public\n").unwrap(),
    );
    let mut snap = VaultSnapshot::empty();
    snap.registry = Arc::new(registry);
    let app = Arc::new(App::new(DummyStore, snap));
    let pol = LaunchPolicy {
        allow_mutations: true,
        allow_workflows: true,
        egress: Some(EgressPolicy {
            allowed_repos: vec!["public".to_owned()],
            revoked_repos: vec!["revoked".to_owned()],
            ..EgressPolicy::default()
        }),
        ..LaunchPolicy::default()
    };
    let mcp = TwoBrainMcp::new(app, pol);

    // 1. tb_mutation_outcome is blocked workspace-wide under repo restrictions.
    let mo = mcp.dispatch_tool(
        "tb_mutation_outcome",
        json!({ "repo": "public", "request_id": "0123456789abcdef0123456789abcdef" })
            .as_object()
            .unwrap(),
    );
    assert_eq!(mo.is_error, Some(true));
    assert!(
        mo.structured_content.as_ref().unwrap()["error"]
            .as_str()
            .unwrap()
            .contains("policy/revoked")
    );

    // 2. tb_type(type="secret::revoked") is rejected.
    let td = mcp.dispatch_tool(
        "tb_type",
        json!({ "repo": "public", "type": "secret::revoked" })
            .as_object()
            .unwrap(),
    );
    assert_eq!(td.is_error, Some(true));
    assert!(
        td.structured_content.as_ref().unwrap()["error"]
            .as_str()
            .unwrap()
            .contains("policy/revoked")
    );

    // 3. tb_subtypes and tb_type_tree leak 0 revoked subtypes.
    let subs = mcp.dispatch_tool(
        "tb_subtypes",
        json!({ "repo": "public", "type": "base" })
            .as_object()
            .unwrap(),
    );
    assert_ne!(subs.is_error, Some(true));
    let subs_json = serde_json::to_string(&subs.structured_content).unwrap();
    assert!(subs_json.contains("pub_sub"));
    assert!(!subs_json.contains("rev_sub") && !subs_json.contains("revoked"));

    // 4. tb_run_procedure rejects cross-repo LinkResolves to ::revoked.
    let proc_res = mcp.dispatch_tool(
        "tb_run_procedure",
        json!({
            "spec": {
                "schema_version": "2brain.procedure/v1",
                "id": "probe",
                "title": "Probe",
                "required_grants": ["procedures"],
                "dry_run": true,
                "steps": [{
                    "op": "create_file",
                    "repo": "public",
                    "path": "a.md",
                    "content": "[[secret::revoked]]"
                }],
                "postconditions": [{
                    "kind": "link_resolves",
                    "repo": "public",
                    "path": "a.md",
                    "target": "secret::revoked"
                }]
            }
        })
        .as_object()
        .unwrap(),
    );
    assert_eq!(proc_res.is_error, Some(true));
    assert!(
        proc_res.structured_content.as_ref().unwrap()["error"]
            .as_str()
            .unwrap()
            .contains("policy/revoked")
    );

    // 5. NB1: whitespace around `::` in `secret:: revoked` is still rejected fail-closed.
    let ws_type = mcp.dispatch_tool(
        "tb_instances_of",
        json!({ "repo": "public", "type": "secret:: revoked" })
            .as_object()
            .unwrap(),
    );
    assert_eq!(ws_type.is_error, Some(true));
    assert!(
        ws_type.structured_content.as_ref().unwrap()["error"]
            .as_str()
            .unwrap()
            .contains("policy/revoked")
    );
}

#[test]
fn tb_doctor_strips_caller_spoofed_governance_fields_and_falls_back_to_daemon_task_store() {
    struct PendingTaskStore;
    impl TaskStorePort for PendingTaskStore {
        fn create_task(&self, packet: TaskPacket) -> Result<TaskPacket, AppError> {
            Ok(packet)
        }
        fn load_task(&self, task_id: &str) -> Result<TaskPacket, AppError> {
            Err(AppError::NotFound(task_id.to_owned()))
        }
        fn list_tasks(&self) -> Result<Vec<TaskPacket>, AppError> {
            Ok(vec![TaskPacket {
                schema_version: tb_contracts::TASK_PACKET_SCHEMA_VERSION.to_owned(),
                task_id: "daemon-pending".to_owned(),
                revision: 1,
                title: "Daemon task".to_owned(),
                status: tb_contracts::TaskStatus::Open,
                criterion_revision: "2brain.criterion/v1".to_owned(),
                scope_repos: vec!["public".to_owned()],
                obligations: Vec::new(),
                budget: tb_contracts::TaskBudget::default(),
                completed_steps: Vec::new(),
                unchecked_steps: vec!["step-1".to_owned()],
                rejected_routes: Vec::new(),
                pending_operations: vec![tb_contracts::PendingOperationRef {
                    request_id: "req-d".to_owned(),
                    verb: "edit".to_owned(),
                    target: "public/a.md".to_owned(),
                    state: "unknown".to_owned(),
                }],
                evidence_digests: std::collections::BTreeMap::new(),
                updated_by: "test".to_owned(),
                updated_unix: 0,
            }])
        }
        fn checkpoint_task(
            &self,
            _task_id: &str,
            _expected_revision: u64,
            next: TaskPacket,
            _allow_drop_critical: bool,
            _scope_guard: Option<&TaskScopeGuard>,
        ) -> Result<TaskPacket, AppError> {
            Ok(next)
        }
    }

    // B4: Without any task store, caller-spoofed governance_task_error & governance_tasks MUST
    // be stripped, and NB3 reports task_store unavailable transparently without erroring.
    let clean_app = Arc::new(App::new(DummyStore, VaultSnapshot::empty()));
    let cog_pol = LaunchPolicy {
        allow_cognitive: true,
        ..LaunchPolicy::default()
    };
    let mcp_no_ts = TwoBrainMcp::new(clean_app, cog_pol.clone());
    let spoofed = mcp_no_ts.dispatch_tool(
        "tb_doctor",
        json!({
            "only": ["governance"],
            "governance_task_error": "SPOOFED_ATTACKER_ERROR",
            "governance_tasks": [{
                "task_id": "spoof",
                "title": "Spoof",
                "status": "blocked",
                "unchecked_steps": 1,
                "unresolved_pending_ops": 9
            }]
        })
        .as_object()
        .unwrap(),
    );
    assert_ne!(spoofed.is_error, Some(true));
    let sc = spoofed.structured_content.as_ref().unwrap();
    let chk = &sc["doctor"]["checks"][0];
    assert_eq!(chk["status"], "pass");
    assert!(
        chk["summary"]
            .as_str()
            .unwrap()
            .contains("task_store unavailable"),
        "NB3: expected transparent unavailable note, got: {}",
        chk["summary"]
    );
    assert!(
        !serde_json::to_string(sc)
            .unwrap()
            .contains("SPOOFED_ATTACKER_ERROR")
    );

    // NB3: When MCP has task_store=None (raw `.sock` mode) but daemon App has with_task_store,
    // tb_doctor still surfaces the daemon's unreconciled task AND strips caller spoof keys!
    let daemon_app = Arc::new(
        App::new(DummyStore, VaultSnapshot::empty()).with_task_store(Arc::new(PendingTaskStore)),
    );
    let mcp_sock = TwoBrainMcp::new(daemon_app, cog_pol);
    let sock_res = mcp_sock.dispatch_tool(
        "tb_doctor",
        json!({
            "only": ["governance"],
            "governance_task_error": "SPOOFED_ATTACKER_ERROR"
        })
        .as_object()
        .unwrap(),
    );
    assert_ne!(sock_res.is_error, Some(true));
    let sock_sc = sock_res.structured_content.as_ref().unwrap();
    let sock_chk = &sock_sc["doctor"]["checks"][0];
    assert_eq!(sock_chk["status"], "error");
    assert_eq!(
        sock_chk["findings"][0]["cause"],
        "unreconciled-task-operations"
    );
    assert!(
        !serde_json::to_string(sock_sc)
            .unwrap()
            .contains("SPOOFED_ATTACKER_ERROR")
    );
}

#[test]
fn tb_wakeup_allowed_with_explicit_repo_under_policy_and_blocked_without() {
    let mut snap = VaultSnapshot::empty();
    for repo in ["public", "secret"] {
        Arc::make_mut(&mut snap.members).insert(
            repo.into(),
            tb_app::MemberMeta {
                repo: repo.into(),
                root: format!("/{repo}"),
                role: "own".into(),
                deps: Vec::new(),
            },
        );
    }
    for (repo, path, summary, decl) in [
        (
            "public",
            "gov/pub-corr.md",
            "Public governance reminder",
            Some("correction.open::tb-govern"),
        ),
        (
            "secret",
            "gov/sec-corr.md",
            "SECRET_CORRECTION_LEAK",
            Some("correction.open::tb-govern"),
        ),
    ] {
        let loc = Locator::new(repo, path).unwrap();
        let raw = format!("---\ntype: {}\ntldr: {summary}\n---\n", decl.unwrap());
        let doc = tb_syntax::parse_document(raw.as_bytes()).unwrap();
        snap.path_index
            .insert((loc.repo.clone(), loc.path.clone()), loc.clone());
        snap.files.insert(
            loc.clone(),
            Arc::new(tb_app::IndexedFile {
                locator: loc,
                sha256: tb_contracts::RevisionDigest::of_bytes(raw.as_bytes()),
                short_hash: "abcd1234".into(),
                size_bytes: raw.len(),
                raw_text: raw.into_boxed_str(),
                doc,
                description: None,
                declared_type: decl.map(str::to_owned),
            }),
        );
    }

    let app = Arc::new(App::new(DummyStore, snap));
    let mcp = TwoBrainMcp::new(
        app,
        LaunchPolicy {
            allow_cognitive: true,
            egress: Some(EgressPolicy {
                allowed_repos: vec!["public".into()],
                revoked_repos: vec!["secret".into()],
                ..EgressPolicy::default()
            }),
            ..LaunchPolicy::default()
        },
    );

    // Missing repo is blocked under repo policy.
    let no_repo = mcp.dispatch_entrypoint("tb_wakeup", &Map::new());
    assert_eq!(no_repo.is_error, Some(true));

    // Revoked repo is blocked.
    let mut bad_args = Map::new();
    bad_args.insert("repo".into(), json!("secret"));
    let rev_res = mcp.dispatch_entrypoint("tb_wakeup", &bad_args);
    assert_eq!(rev_res.is_error, Some(true));

    // Explicit allowed repo succeeds with zero secret leakage.
    let mut ok_args = Map::new();
    ok_args.insert("repo".into(), json!("public"));
    let ok_res = mcp.dispatch_entrypoint("tb_wakeup", &ok_args);
    assert_ne!(ok_res.is_error, Some(true));
    let sc = ok_res.structured_content.as_ref().unwrap();
    let sc_str = serde_json::to_string(sc).unwrap();
    assert!(sc_str.contains("Public governance reminder"));
    assert!(!sc_str.contains("SECRET_CORRECTION_LEAK"));
    assert!(!sc_str.contains("secret"));
}

#[test]
fn adr0010_tools_mode_default_full_repaired_concise_and_annotations_reflection() {
    // 1. Default LaunchPolicy uses ToolsMode::Full and emits complete schemas.
    let def = LaunchPolicy::default();
    assert_eq!(def.tools_mode, ToolsMode::Full);
    assert_eq!(ToolsMode::parse("full").unwrap(), ToolsMode::Full);
    assert_eq!(ToolsMode::parse("CONCISE").unwrap(), ToolsMode::Concise);
    assert_eq!(ToolsMode::parse("facade").unwrap(), ToolsMode::Facade);
    assert!(ToolsMode::parse("bogus").is_err());

    let all_full_pol = LaunchPolicy {
        allow_mutations: true,
        allow_composition: true,
        allow_workspace_shape: true,
        allow_ingest: true,
        allow_cognitive: true,
        allow_workflows: true,
        tools_mode: ToolsMode::Full,
        ..LaunchPolicy::default()
    };
    let full_tools = build_tool_catalog(&all_full_pol);
    let concise_pol = LaunchPolicy {
        tools_mode: ToolsMode::Concise,
        ..all_full_pol.clone()
    };
    let concise_tools = build_tool_catalog(&concise_pol);
    assert_eq!(full_tools.len(), concise_tools.len());

    // 2. Concise mode: tb_describe_tool & tb_search_tools keep complete schemas verbatim;
    //    all other tools keep required + typed properties (never empty `{}` for parameterized
    //    tools), strip nested prose description strings, and omit `additionalProperties: false`.
    for (ft, ct) in full_tools.iter().zip(concise_tools.iter()) {
        assert_eq!(ft.name, ct.name);
        let full_props = ft.input_schema["properties"].as_object().unwrap();
        let concise_props = ct.input_schema["properties"].as_object().unwrap();
        assert_eq!(
            full_props.len(),
            concise_props.len(),
            "concise mode dropped properties for {}",
            ct.name
        );
        assert_eq!(
            ft.input_schema.get("required"),
            ct.input_schema.get("required"),
            "concise mode altered required keys for {}",
            ct.name
        );
        assert_ne!(
            ct.input_schema.get("additionalProperties"),
            Some(&Value::Bool(false)),
            "must omit additionalProperties:false so legacy aliases remain valid ({})",
            ct.name
        );
        if matches!(ct.name.as_ref(), "tb_describe_tool" | "tb_search_tools") {
            assert_eq!(
                ft.input_schema, ct.input_schema,
                "{} must emit full schema verbatim in concise mode",
                ct.name
            );
        } else {
            // Nested property descriptions are stripped in concise mode.
            for (pname, pval) in concise_props {
                if let Some(pobj) = pval.as_object() {
                    assert!(
                        !pobj.contains_key("description"),
                        "concise mode should strip description on {}.{}",
                        ct.name,
                        pname
                    );
                }
            }
        }

        // 3. Single-source ToolAnnotations reflection across every advertised tool.
        let spec = catalog::find_tool_spec(ft.name.as_ref()).expect("catalog spec");
        let ann = ft
            .annotations
            .as_ref()
            .expect("every tool must emit ToolAnnotations");
        assert_eq!(ann.read_only_hint, Some(spec.read_only));
        assert_eq!(ann.destructive_hint, Some(spec.destructive));
        assert_eq!(ann.idempotent_hint, Some(spec.idempotent));
        assert_eq!(ann.open_world_hint, Some(false));
        assert_eq!(ct.annotations, ft.annotations);
    }

    // Verify key semantic annotation assignments explicitly.
    for name in ["tb_record_decision", "tb_record_feedback"] {
        let spec = catalog::find_tool_spec(name).unwrap();
        assert!(!spec.read_only, "{name} mutates state");
        assert!(!spec.destructive, "{name} is non-destructive");
        assert!(!spec.idempotent, "{name} is append-only");
    }
    for name in [
        "tb_write_file",
        "tb_edit_file",
        "tb_delete_file",
        "tb_rename",
        "tb_rename_type",
    ] {
        let spec = catalog::find_tool_spec(name).unwrap();
        assert!(!spec.read_only);
        assert!(spec.destructive, "{name} must be destructive");
    }
    let setter = catalog::find_tool_spec("tb_set_workspace_member_role").unwrap();
    assert!(!setter.read_only && !setter.destructive && setter.idempotent);

    // 4. Facade routers fold annotations dynamically over their enabled ToolSpecs.
    let facade_pol = LaunchPolicy {
        tools_mode: ToolsMode::Facade,
        ..all_full_pol
    };
    let routers = facade::build_facade_catalog(&facade_pol);
    assert_eq!(routers.len(), 4);
    for r in &routers {
        let expected = match r.name.as_ref() {
            "tb_query" => facade::annotations_for_router(FacadeRouter::Query, &facade_pol),
            "tb_help" => facade::annotations_for_router(FacadeRouter::Help, &facade_pol),
            "tb_mutate" => facade::annotations_for_router(FacadeRouter::Mutate, &facade_pol),
            "tb_analyze" => facade::annotations_for_router(FacadeRouter::Analyze, &facade_pol),
            other => panic!("unexpected router {other}"),
        };
        assert_eq!(r.annotations.as_ref(), Some(&expected));
        assert_eq!(expected.open_world_hint, Some(false));
    }
}

#[test]
fn adr0010_self_healing_validation_visible_hints_and_diagnostics_severity_filter() {
    let mut snap = VaultSnapshot::empty();
    Arc::make_mut(&mut snap.members).insert(
        "vault".to_owned(),
        tb_app::MemberMeta {
            repo: "vault".to_owned(),
            root: "/virtual".to_owned(),
            role: "primary".to_owned(),
            deps: vec![],
        },
    );
    snap.diagnostics = Arc::new(vec![
        tb_schema::Diagnostic {
            repo: "vault".to_owned(),
            path: "a.md".to_owned(),
            byte_start: 0,
            code: "broken-link".to_owned(),
            severity: tb_schema::Severity::Error,
            message: "err 1".to_owned(),
        },
        tb_schema::Diagnostic {
            repo: "vault".to_owned(),
            path: "b.md".to_owned(),
            byte_start: 0,
            code: "missing-desc".to_owned(),
            severity: tb_schema::Severity::Warning,
            message: "warn 1".to_owned(),
        },
        tb_schema::Diagnostic {
            repo: "vault".to_owned(),
            path: "c.md".to_owned(),
            byte_start: 0,
            code: "broken-link".to_owned(),
            severity: tb_schema::Severity::Error,
            message: "err 2".to_owned(),
        },
        tb_schema::Diagnostic {
            repo: "vault".to_owned(),
            path: "d.md".to_owned(),
            byte_start: 0,
            code: "location-mismatch".to_owned(),
            severity: tb_schema::Severity::Drift,
            message: "drift 1".to_owned(),
        },
    ]);
    let app: Arc<dyn AppDispatcher> = Arc::new(App::new(DummyStore, snap));

    let mcp = TwoBrainMcp::new(
        Arc::clone(&app),
        LaunchPolicy {
            allow_mutations: true,
            allow_cognitive: true,
            ..LaunchPolicy::default()
        },
    );

    // 1. Single-round validation returns ALL missing required fields + expected summary + visible hint.
    let bad_val = mcp.dispatch_tool("tb_validate_value", &Map::new());
    assert_eq!(bad_val.is_error, Some(true));
    let vis_text = format!("{:?}", bad_val.content[0]);
    assert!(vis_text.contains("missing required 'type'"), "{vis_text}");
    assert!(vis_text.contains("missing required 'field'"), "{vis_text}");
    assert!(vis_text.contains("missing required 'value'"), "{vis_text}");
    assert!(vis_text.contains("expected: {"), "{vis_text}");
    assert!(vis_text.contains(" | hint: "), "{vis_text}");
    let sc = bad_val.structured_content.as_ref().unwrap();
    assert_eq!(sc["reason_code"], "invalid_arguments");
    assert!(
        sc["recovery_hint"]
            .as_str()
            .unwrap()
            .contains("tb_describe_tool")
    );
    // Structured `error` keeps clean error text without duplicating ` | hint: `.
    assert!(!sc["error"].as_str().unwrap().contains(" | hint: "));

    // 2. Type mismatches are caught in one pass alongside missing required fields.
    let bad_types = mcp.dispatch_tool(
        "tb_search",
        json!({ "limit": "ten", "exact": "yes" })
            .as_object()
            .unwrap(),
    );
    assert_eq!(bad_types.is_error, Some(true));
    let bt_txt = bad_types.structured_content.as_ref().unwrap()["error"]
        .as_str()
        .unwrap();
    assert!(bt_txt.contains("missing required 'query'"), "{bt_txt}");
    assert!(
        bt_txt.contains("'limit' expected integer, got string"),
        "{bt_txt}"
    );
    assert!(
        bt_txt.contains("'exact' expected boolean, got string"),
        "{bt_txt}"
    );

    // 3. Legacy aliases remain accepted (including when canonical key is explicitly `null`),
    //    and wrong-typed alias keys are reported strictly once without duplicate pass-2 errors.
    let grep_alias =
        mcp.dispatch_tool("tb_grep", json!({ "query": "needle" }).as_object().unwrap());
    assert_ne!(grep_alias.is_error, Some(true));

    let grep_null_canon = mcp.dispatch_tool(
        "tb_grep",
        json!({ "pattern": null, "query": "needle" })
            .as_object()
            .unwrap(),
    );
    assert_ne!(grep_null_canon.is_error, Some(true));

    assert!(
        schemas::validate_tool_args(
            "tb_record_decision",
            json!({ "target_id": null, "id": "q_1", "target_kind": "question" })
                .as_object()
                .unwrap(),
        )
        .is_ok(),
        "null canonical target_id with valid legacy alias id must pass validation"
    );

    let dup_alias_err = schemas::validate_tool_args(
        "tb_record_decision",
        json!({ "id": 123, "target_kind": "question" })
            .as_object()
            .unwrap(),
    )
    .unwrap_err();
    assert_eq!(
        dup_alias_err
            .matches("'id' expected string, got integer")
            .count(),
        1,
        "alias key in properties must not emit duplicate errors: {dup_alias_err}"
    );

    let pm_alias_err = schemas::validate_tool_args(
        "tb_preview_mutation",
        json!({ "op": "edit_file", "old_string": 42, "to": 7 })
            .as_object()
            .unwrap(),
    )
    .unwrap_err();
    assert!(
        pm_alias_err.contains("'old_string' expected string, got integer"),
        "{pm_alias_err}"
    );
    assert!(
        pm_alias_err.contains("'to' expected string, got integer"),
        "{pm_alias_err}"
    );

    // 4. Unwrapped facade calls ALSO run single-round validation.
    let facade_mcp = TwoBrainMcp::new(
        Arc::clone(&app),
        LaunchPolicy {
            tools_mode: ToolsMode::Facade,
            allow_mutations: true,
            ..LaunchPolicy::default()
        },
    );
    let facade_err = facade_mcp.dispatch_entrypoint(
        "tb_mutate",
        json!({ "action": "write_file", "args": {} })
            .as_object()
            .unwrap(),
    );
    assert_eq!(facade_err.is_error, Some(true));
    let fe_err = facade_err.structured_content.as_ref().unwrap()["error"]
        .as_str()
        .unwrap();
    assert!(fe_err.contains("missing required 'repo'"), "{fe_err}");
    assert!(fe_err.contains("missing required 'path'"), "{fe_err}");
    assert!(
        fe_err.contains("missing required 'expected_hash'"),
        "{fe_err}"
    );
    assert!(fe_err.contains("missing required 'content'"), "{fe_err}");

    // 5. Launch grants still take precedence over argument validation (fail-closed order).
    let ro_mcp = TwoBrainMcp::new(Arc::clone(&app), LaunchPolicy::default());
    let grant_err = ro_mcp.dispatch_tool("tb_write_file", &Map::new());
    assert_eq!(grant_err.is_error, Some(true));
    assert_eq!(
        grant_err.structured_content.as_ref().unwrap()["reason_code"],
        "launch_grant"
    );

    // 6. `tb_diagnostics` optional `severity` filter (case-insensitive trim + paging + fail-closed).
    let err_page1 = mcp.dispatch_tool(
        "tb_diagnostics",
        json!({ "severity": " ERROR ", "limit": 1, "offset": 0 })
            .as_object()
            .unwrap(),
    );
    assert_ne!(err_page1.is_error, Some(true));
    let ep1 = err_page1.structured_content.as_ref().unwrap();
    assert_eq!(ep1["total"], 2);
    assert_eq!(ep1["diagnostics"].as_array().unwrap().len(), 1);
    assert_eq!(ep1["next_offset"], 1);
    assert_eq!(ep1["diagnostics"][0]["severity"], "error");

    let warn_res = mcp.dispatch_tool(
        "tb_diagnostics",
        json!({ "severity": "warning" }).as_object().unwrap(),
    );
    assert_ne!(warn_res.is_error, Some(true));
    assert_eq!(warn_res.structured_content.as_ref().unwrap()["total"], 1);

    let info_res = mcp.dispatch_tool(
        "tb_diagnostics",
        json!({ "severity": "info" }).as_object().unwrap(),
    );
    assert_ne!(info_res.is_error, Some(true));
    assert_eq!(info_res.structured_content.as_ref().unwrap()["total"], 1);

    let bad_sev = mcp.dispatch_tool(
        "tb_diagnostics",
        json!({ "severity": "critical" }).as_object().unwrap(),
    );
    assert_eq!(bad_sev.is_error, Some(true));
    assert_eq!(
        bad_sev.structured_content.as_ref().unwrap()["reason_code"],
        "invalid_arguments"
    );

    // Empty string severity also fails closed.
    let empty_sev = mcp.dispatch_tool(
        "tb_diagnostics",
        json!({ "severity": "   " }).as_object().unwrap(),
    );
    assert_eq!(empty_sev.is_error, Some(true));
    assert_eq!(
        empty_sev.structured_content.as_ref().unwrap()["reason_code"],
        "invalid_arguments"
    );
}

#[test]
fn t2_t4_t5_t9_wave36_mcp_mutations_hints_and_mentions_surface() {
    // Verify exact tool catalog counts are 100% preserved (38 RO / 54 core / 16 cognitive).
    let summary = catalog_summary();
    assert_eq!(summary.readonly, 38);
    assert_eq!(summary.core_total, 54);
    assert_eq!(summary.cognitive, 16);

    struct LiveEditDispatcher {
        snapshot: Arc<VaultSnapshot>,
        seen_scope_repos: Mutex<Vec<Option<String>>>,
    }
    impl AppDispatcher for LiveEditDispatcher {
        fn local_snapshot(&self) -> Option<Arc<VaultSnapshot>> {
            Some(Arc::clone(&self.snapshot))
        }
        fn call_read(&self, verb: &str, args: &Map<String, Value>) -> Result<Value, AppError> {
            match verb {
                "content" => {
                    let repo = args.get("repo").and_then(Value::as_str).unwrap_or("public");
                    let path = args
                        .get("path")
                        .and_then(Value::as_str)
                        .unwrap_or("note.md");
                    let raw = "# Note\n\nOriginal text.\n";
                    let digest = tb_contracts::RevisionDigest::of_bytes(raw.as_bytes()).to_hex();
                    Ok(json!({
                        "content": {
                            "repo": repo,
                            "path": path,
                            "text": raw,
                            "sha256": digest,
                            "hash": &digest[..8],
                            "truncated": false
                        }
                    }))
                }
                "detect_gaps" => {
                    let inc = args
                        .get("include_mentions")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if inc {
                        Ok(json!({
                            "detect_gaps": { "gaps": [] },
                            "unlinked_mentions": {
                                "schema_version": "2brain.unlinked-mentions/v1",
                                "mentions": []
                            },
                            "generation": 1
                        }))
                    } else {
                        Ok(json!({
                            "detect_gaps": { "gaps": [] },
                            "generation": 1
                        }))
                    }
                }
                other => Err(AppError::Unsupported(other.to_owned())),
            }
        }
        fn call_mutation(
            &self,
            verb: &str,
            args: &Map<String, Value>,
        ) -> Result<tb_app::IdempotentOutcome, AppError> {
            self.seen_scope_repos.lock().unwrap().push(
                args.get("scope_repo")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            );
            if verb == "edit_file"
                && args.get("old_str").and_then(Value::as_str) == Some("NON_EXISTENT")
            {
                return Err(AppError::InvalidArguments(
                    "target text not found in current file".into(),
                ));
            }
            Ok(tb_app::IdempotentOutcome {
                payload: json!({
                    verb: {
                        "repo": args.get("repo").and_then(Value::as_str).unwrap_or("public"),
                        "path": args.get("path").and_then(Value::as_str).unwrap_or("note.md"),
                        "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                        "hash": "aaaaaaaa",
                        "commit": "c1"
                    },
                    "post_write_diagnostics": [],
                    "post_write_diagnostics_total": 0,
                    "post_write_diagnostics_truncated": false
                }),
                outcome_state: None,
                replayed: false,
            })
        }
    }

    let mut snap = VaultSnapshot::empty();
    Arc::make_mut(&mut snap.members).insert(
        "public".into(),
        tb_app::MemberMeta {
            repo: "public".into(),
            root: "/public".into(),
            role: "own".into(),
            deps: Vec::new(),
        },
    );
    let disp = Arc::new(LiveEditDispatcher {
        snapshot: Arc::new(snap),
        seen_scope_repos: Mutex::new(Vec::new()),
    });
    let egress = EgressPolicy {
        allowed_repos: vec!["public".into()],
        ..EgressPolicy::default()
    };
    let mcp = TwoBrainMcp::new(
        Arc::clone(&disp) as Arc<dyn AppDispatcher>,
        LaunchPolicy {
            allow_mutations: true,
            allow_cognitive: true,
            egress: Some(egress),
            ..LaunchPolicy::default()
        },
    );

    // T2: Under repo restrictions, `tb_create_file` forwards `scope_repo == "public"`.
    let created = mcp.dispatch_tool(
        "tb_create_file",
        json!({ "repo": "public", "path": "new.md", "content": "# New\n[[secret::revoked]]\n" })
            .as_object()
            .unwrap(),
    );
    assert_ne!(created.is_error, Some(true));
    assert_eq!(
        disp.seen_scope_repos.lock().unwrap().as_slice(),
        &[Some("public".to_owned())]
    );

    // Arm ReadLedger via full `tb_content`.
    let content_res = mcp.dispatch_tool(
        "tb_content",
        json!({ "repo": "public", "path": "note.md" })
            .as_object()
            .unwrap(),
    );
    assert_ne!(content_res.is_error, Some(true));
    let expected_hash = content_res.structured_content.as_ref().unwrap()["content"]["sha256"]
        .as_str()
        .unwrap()
        .to_owned();

    // T5: Even AFTER ReadLedger is armed, a tampered/stale `read_receipt` stays 100% fail-closed
    //     (`is_error == true`, `reason_code == "prior_read"`) AND emits precision stdio hint in
    //     BOTH `content[0].text` and `structured_content`!
    let bad_rcpt = mcp.dispatch_tool(
        "tb_edit_file",
        json!({
            "repo": "public",
            "path": "note.md",
            "expected_hash": expected_hash,
            "read_receipt": "tampered.stale.receipt",
            "old_str": "Original text.",
            "new_str": "Updated text."
        })
        .as_object()
        .unwrap(),
    );
    assert_eq!(bad_rcpt.is_error, Some(true));
    let sc5 = bad_rcpt.structured_content.as_ref().unwrap();
    assert_eq!(sc5["reason_code"], "prior_read");
    let hint5 = sc5["recovery_hint"].as_str().unwrap();
    assert!(hint5.contains("omit read_receipt"), "hint5: {hint5}");
    let txt5 = bad_rcpt.content[0].as_text().unwrap().text.as_str();
    assert!(txt5.contains("omit read_receipt"), "txt5: {txt5}");

    // T4: Omitting `read_receipt` on stateful stdio uses armed ReadLedger -> reaches edit_file
    //     and returns `reason_code == "target_not_found"` with `tb_content` + `old_str` hint!
    let miss = mcp.dispatch_tool(
        "tb_edit_file",
        json!({
            "repo": "public",
            "path": "note.md",
            "expected_hash": expected_hash,
            "old_str": "NON_EXISTENT",
            "new_str": "Updated text."
        })
        .as_object()
        .unwrap(),
    );
    assert_eq!(miss.is_error, Some(true));
    let sc4 = miss.structured_content.as_ref().unwrap();
    assert_eq!(sc4["reason_code"], "target_not_found");
    let hint4 = sc4["recovery_hint"].as_str().unwrap();
    assert!(hint4.contains("tb_content") && hint4.contains("old_str"));
    let txt4 = miss.content[0].as_text().unwrap().text.as_str();
    assert!(txt4.contains("old_str"), "txt4: {txt4}");
    // Also verify `edit_file` forwarded `scope_repo == "public"`.
    assert_eq!(
        disp.seen_scope_repos.lock().unwrap().last(),
        Some(&Some("public".to_owned()))
    );

    // T9: `tb_detect_gaps` schema advertises `include_mentions`, `mention_max_df`, `mention_min_distance`
    //     and unrestricted MCP passes them cleanly.
    let unres_mcp = TwoBrainMcp::new(
        Arc::clone(&disp) as Arc<dyn AppDispatcher>,
        LaunchPolicy {
            allow_mutations: true,
            allow_cognitive: true,
            ..LaunchPolicy::default()
        },
    );
    // B2: Unrestricted writes MUST strip caller-spoofed `"scope_repo"`.
    let spoof_create = unres_mcp.dispatch_tool(
        "tb_create_file",
        json!({
            "repo": "public",
            "path": "spoof.md",
            "content": "# Spoof\n",
            "scope_repo": "other-repo"
        })
        .as_object()
        .unwrap(),
    );
    assert_ne!(spoof_create.is_error, Some(true));
    assert_eq!(
        disp.seen_scope_repos.lock().unwrap().last(),
        Some(&None),
        "unrestricted tb_create_file must strip caller-spoofed scope_repo"
    );
    let unres_content = unres_mcp.dispatch_tool(
        "tb_content",
        json!({ "repo": "public", "path": "note.md" })
            .as_object()
            .unwrap(),
    );
    let unres_hash = unres_content.structured_content.as_ref().unwrap()["content"]["sha256"]
        .as_str()
        .unwrap()
        .to_owned();
    let spoof_write = unres_mcp.dispatch_tool(
        "tb_write_file",
        json!({
            "repo": "public",
            "path": "note.md",
            "expected_hash": unres_hash,
            "content": "# Updated\n",
            "scope_repo": "other-repo"
        })
        .as_object()
        .unwrap(),
    );
    assert_ne!(spoof_write.is_error, Some(true));
    assert_eq!(
        disp.seen_scope_repos.lock().unwrap().last(),
        Some(&None),
        "unrestricted tb_write_file must strip caller-spoofed scope_repo"
    );

    let g_def = unres_mcp.dispatch_tool("tb_detect_gaps", &Map::new());
    assert_ne!(g_def.is_error, Some(true));
    assert!(
        g_def
            .structured_content
            .as_ref()
            .unwrap()
            .get("unlinked_mentions")
            .is_none()
    );
    let g_inc = unres_mcp.dispatch_tool(
        "tb_detect_gaps",
        json!({ "include_mentions": true, "mention_max_df": 5, "mention_min_distance": 3 })
            .as_object()
            .unwrap(),
    );
    assert_ne!(g_inc.is_error, Some(true));
    assert!(
        g_inc
            .structured_content
            .as_ref()
            .unwrap()
            .get("unlinked_mentions")
            .is_some()
    );
}

#[test]
fn t8_wave37_mcp_catalog_invariant_context_as_of_and_record_decision_keep_separate() {
    // 1. MCP tool catalog counts remain bit-identical at 38 RO / 54 core / 16 cognitive / 5 workflow.
    let summary = catalog_summary();
    assert_eq!(summary.readonly, 38);
    assert_eq!(summary.core_total, 54);
    assert_eq!(summary.cognitive, 16);
    assert_eq!(summary.workflows, 5);

    // 2. `tb_context` schema advertises `as_of` string and validates cleanly.
    let ctx_schema = schemas::full_schema_for("tb_context");
    assert_eq!(ctx_schema["properties"]["as_of"]["type"], json!("string"));
    let ok_ctx = json!({ "query": "tls", "as_of": "2026-03-01" });
    assert!(schemas::validate_tool_args("tb_context", ok_ctx.as_object().unwrap()).is_ok());
    let bad_ctx = json!({ "query": "tls", "as_of": 20260301 });
    assert!(schemas::validate_tool_args("tb_context", bad_ctx.as_object().unwrap()).is_err());

    // 3. `tb_record_decision` schema advertises `keep_separate` + `wording_revision` integer,
    //    and SEP-2663 elicitation advertises `keep_separate`.
    let rd_schema = schemas::full_schema_for("tb_record_decision");
    let dec_enum = rd_schema["properties"]["decision"]["enum"]
        .as_array()
        .unwrap();
    assert!(dec_enum.contains(&json!("keep_separate")));
    assert_eq!(
        rd_schema["properties"]["wording_revision"]["type"],
        json!("integer")
    );
    let ok_rd = json!({
        "target_id": "q_1234",
        "target_kind": "question",
        "decision": "keep_separate",
        "wording_revision": 2
    });
    assert!(schemas::validate_tool_args("tb_record_decision", ok_rd.as_object().unwrap()).is_ok());
    let bad_rd = json!({
        "target_id": "q_1234",
        "target_kind": "question",
        "decision": "keep_separate",
        "wording_revision": "two"
    });
    assert!(
        schemas::validate_tool_args("tb_record_decision", bad_rd.as_object().unwrap()).is_err()
    );

    let elicit = build_review_decision_elicitation("q_1234").expect("elicitation");
    let elicit_json = serde_json::to_value(&elicit).expect("serialize elicitation");
    assert!(
        elicit_json.to_string().contains("keep_separate"),
        "SEP-2663 elicitation must advertise keep_separate: {elicit_json}"
    );
}

#[test]
fn t5_mcp_policy_rejects_procedure_history_and_preserves_catalog_counts() {
    // 1. Exact MCP catalog baseline counts remain unchanged (38 RO / 54 core / 16 cog / 5 wf).
    let summary = catalog_summary();
    assert_eq!(summary.readonly, 38);
    assert_eq!(summary.core_total, 54);
    assert_eq!(summary.cognitive, 16);
    assert_eq!(summary.workflows, 5);
    assert!(
        catalog::find_tool_spec("tb_procedure_history").is_none(),
        "procedure_history must stay strictly off TOOL_CATALOG"
    );
    assert!(
        catalog::find_tool_by_action("procedure_history").is_none(),
        "procedure_history action must stay strictly off facade routing"
    );

    // 2. Both `Full` and `Facade` modes with `--allow-workflows --allow-cognitive --policy`
    //    MUST reject `tb_procedure_history` and `tb_query(action="procedure_history")`.
    let disp: Arc<dyn AppDispatcher> = Arc::new(App::new(DummyStore, VaultSnapshot::empty()));
    let egress = EgressPolicy {
        allowed_repos: vec!["vault".to_owned()],
        revoked_repos: vec!["secret".to_owned()],
        ..EgressPolicy::default()
    };

    for mode in [ToolsMode::Full, ToolsMode::Facade] {
        let policy = LaunchPolicy {
            allow_workflows: true,
            allow_cognitive: true,
            tools_mode: mode,
            egress: Some(egress.clone()),
            ..LaunchPolicy::default()
        };

        let server = TwoBrainMcp::try_new(Arc::clone(&disp), policy).expect("mcp init");

        // 1. Direct `tb_procedure_history` entrypoint MUST be rejected as `unknown tool`
        //    even when supplying an explicitly allowed `repo: "vault"`.
        let direct_args = json!({ "repo": "vault", "limit": 20 });
        let res_direct =
            server.dispatch_entrypoint("tb_procedure_history", direct_args.as_object().unwrap());
        assert_eq!(
            res_direct.is_error,
            Some(true),
            "mode={mode:?}: tb_procedure_history must fail closed"
        );
        let txt_direct = format!("{:?}", res_direct.content);
        assert!(
            txt_direct.contains("unknown tool"),
            "mode={mode:?}: expected unknown tool, got {txt_direct}"
        );

        // 2. Without `repo`, active `--policy` also fails closed.
        let direct_no_repo = json!({ "limit": 20 });
        let res_no_repo =
            server.dispatch_entrypoint("tb_procedure_history", direct_no_repo.as_object().unwrap());
        assert_eq!(res_no_repo.is_error, Some(true));

        // 3. Exercise the actual `dispatch_entrypoint("tb_query", ...)` router path
        //    (in `ToolsMode::Facade` this walks `resolve_entrypoint` -> `facade::resolve_facade_action`
        //    and MUST reject `procedure_history` as `unknown action`; in `ToolsMode::Full` as `unknown tool`).
        let facade_args = match mode {
            ToolsMode::Facade => json!({
                "action": "procedure_history",
                "args": { "repo": "vault", "limit": 20 }
            }),
            ToolsMode::Full | ToolsMode::Concise => json!({
                "action": "procedure_history",
                "repo": "vault",
                "limit": 20
            }),
        };
        let res_facade = server.dispatch_entrypoint("tb_query", facade_args.as_object().unwrap());
        assert_eq!(
            res_facade.is_error,
            Some(true),
            "mode={mode:?}: tb_query(action=procedure_history) must fail closed"
        );
        let txt_facade = format!("{:?}", res_facade.content);
        match mode {
            ToolsMode::Facade => assert!(
                txt_facade.contains("unknown action"),
                "mode=Facade: expected facade unknown action, got {txt_facade}"
            ),
            ToolsMode::Full | ToolsMode::Concise => assert!(
                txt_facade.contains("unknown tool"),
                "mode={mode:?}: expected unknown tool, got {txt_facade}"
            ),
        }
    }
}

#[test]
fn w40_t6_t8_historical_tb_content_sem02_ring_policy_isolation_and_schema_parity() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tb_contracts::{Generation, RevisionDigest, WriteGuardHash};

    struct SpyHistStore {
        live: Vec<u8>,
        hist: Vec<u8>,
        commit_sha: String,
        git_calls: Arc<AtomicUsize>,
    }

    impl WorkspaceStore for SpyHistStore {
        fn read_exact(&self, locator: &Locator) -> Result<(Vec<u8>, EvidenceReceipt), StoreError> {
            let bytes = self.live.clone();
            let receipt = EvidenceReceipt {
                locator: locator.clone(),
                sha256: RevisionDigest::of_bytes(&bytes),
                write_guard: WriteGuardHash::of_bytes(&bytes),
                total_bytes: bytes.len(),
                byte_start: 0,
                byte_end: bytes.len(),
                truncated: false,
                generation: Generation(1),
            };
            Ok((bytes, receipt))
        }

        fn read_exact_at_git_ref(
            &self,
            locator: &Locator,
            _git_ref: &str,
        ) -> Result<(Vec<u8>, EvidenceReceipt, String), StoreError> {
            self.git_calls.fetch_add(1, Ordering::SeqCst);
            let bytes = self.hist.clone();
            let receipt = EvidenceReceipt {
                locator: locator.clone(),
                sha256: RevisionDigest::of_bytes(&bytes),
                write_guard: WriteGuardHash::of_bytes(&bytes),
                total_bytes: bytes.len(),
                byte_start: 0,
                byte_end: bytes.len(),
                truncated: false,
                generation: Generation(0),
            };
            Ok((bytes, receipt, self.commit_sha.clone()))
        }

        fn commit_verified(&self, _intent: WriteIntent<CasVerified>) -> Result<String, StoreError> {
            Err(StoreError::Unsupported("spy".into()))
        }
    }

    // T8: Catalog parity (38 RO / 54 core / +16 cognitive / +5 workflow) + `at_commit` schema in Full & Concise.
    assert_eq!(build_tool_catalog(&LaunchPolicy::default()).len(), 38);
    let full_core = build_tool_catalog(&LaunchPolicy {
        allow_mutations: true,
        allow_composition: true,
        allow_workspace_shape: true,
        ..LaunchPolicy::default()
    });
    assert_eq!(full_core.len(), 54);
    let with_cog = build_tool_catalog(&LaunchPolicy {
        allow_cognitive: true,
        ..LaunchPolicy::default()
    });
    assert_eq!(with_cog.len(), 38 + 16);
    let with_wf = build_tool_catalog(&LaunchPolicy {
        allow_workflows: true,
        ..LaunchPolicy::default()
    });
    assert_eq!(with_wf.len(), 38 + 5);

    for mode in [ToolsMode::Full, ToolsMode::Concise] {
        let tools = build_tool_catalog(&LaunchPolicy {
            tools_mode: mode,
            ..LaunchPolicy::default()
        });
        let content_tool = tools
            .iter()
            .find(|t| t.name.as_ref() == "tb_content")
            .expect("tb_content must be advertised");
        let props = content_tool.input_schema["properties"]
            .as_object()
            .expect("tb_content properties");
        assert_eq!(
            props.get("at_commit").and_then(|v| v.get("type")),
            Some(&json!("string")),
            "mode={mode:?}: tb_content must expose at_commit: string"
        );
    }

    // T6: Historical `tb_content(at_commit=...)` never emits `read_receipt`, never arms `ReadLedger`,
    //     never touches `ResponseRing`/`SavingsLedger` (even with `dedup: true`), and enforces Rule #18 BEFORE Git.
    let git_calls = Arc::new(AtomicUsize::new(0));
    let commit_sha = "abcdef0123456789abcdef0123456789abcdef01".to_owned();
    let hist_bytes = b"# Historical v1\nOld body.\n".to_vec();
    let hist_hash = WriteGuardHash::of_bytes(&hist_bytes).to_hex();
    let store = SpyHistStore {
        live: b"# Live v2\nCurrent body.\n".to_vec(),
        hist: hist_bytes,
        commit_sha: commit_sha.clone(),
        git_calls: Arc::clone(&git_calls),
    };
    let mut snap = VaultSnapshot::empty();
    for repo in ["allowed", "revoked"] {
        Arc::make_mut(&mut snap.members).insert(
            repo.to_owned(),
            tb_app::MemberMeta {
                repo: repo.to_owned(),
                root: format!("/{repo}"),
                role: "own".to_owned(),
                deps: Vec::new(),
            },
        );
    }
    let app = Arc::new(App::new(store, snap));
    let policy = LaunchPolicy {
        allow_mutations: true,
        egress: Some(EgressPolicy {
            allowed_repos: vec!["allowed".to_owned()],
            revoked_repos: vec!["revoked".to_owned()],
            ..EgressPolicy::default()
        }),
        ..LaunchPolicy::default()
    };
    let mcp = TwoBrainMcp::try_new(app, policy).expect("mcp");

    // 1. Rule #18: revoked repo AND omitted repo are rejected BEFORE touching Git!
    let revoked_args = json!({
        "repo": "revoked",
        "path": "a.md",
        "at_commit": "HEAD~1"
    });
    let res_revoked = mcp.dispatch_entrypoint("tb_content", revoked_args.as_object().unwrap());
    assert_eq!(res_revoked.is_error, Some(true));
    assert_eq!(
        res_revoked.structured_content.as_ref().unwrap()["reason_code"],
        json!("revoked")
    );
    assert_eq!(
        git_calls.load(Ordering::SeqCst),
        0,
        "Rule #18 must reject revoked repo BEFORE calling read_exact_at_git_ref"
    );

    let omitted_repo = json!({ "path": "a.md", "at_commit": "HEAD~1" });
    let res_omitted = mcp.dispatch_entrypoint("tb_content", omitted_repo.as_object().unwrap());
    assert_eq!(res_omitted.is_error, Some(true));
    assert_eq!(git_calls.load(Ordering::SeqCst), 0);

    // 2. Allowed repo historical read with `dedup: true`:
    //    - succeeds with retention.retained=true
    //    - omits `read_receipt`, `ring_id`, `deduplicated`, `saved_bytes`
    //    - leaves ResponseRing empty and SavingsLedger at 0
    //    - does NOT arm ReadLedger (subsequent tb_write_file fails with policy/prior_read)
    let hist_args = json!({
        "repo": "allowed",
        "path": "a.md",
        "at_commit": "HEAD~1",
        "dedup": true
    });
    let res_hist = mcp.dispatch_entrypoint("tb_content", hist_args.as_object().unwrap());
    assert_ne!(
        res_hist.is_error,
        Some(true),
        "hist read failed: {res_hist:?}"
    );
    assert_eq!(git_calls.load(Ordering::SeqCst), 1);
    let c = &res_hist.structured_content.as_ref().unwrap()["content"];
    assert_eq!(
        c["retention"],
        json!({
            "retained": true,
            "source": "git_object",
            "git_commit": commit_sha,
        })
    );
    assert!(
        c.get("read_receipt").is_none(),
        "historical read must NEVER emit read_receipt"
    );
    assert!(
        c.get("ring_id").is_none(),
        "historical read must NEVER write ResponseRing"
    );
    assert!(
        c.get("deduplicated").is_none(),
        "historical read must NEVER deduplicate via ResponseRing"
    );

    // Verify ResponseRing is still completely empty.
    let peek_args = json!({ "op": "peek" });
    let peek_res = mcp.dispatch_entrypoint("tb_response_ring", peek_args.as_object().unwrap());
    assert_eq!(
        peek_res.structured_content.as_ref().unwrap()["response_ring"]["entries"]
            .as_array()
            .unwrap()
            .len(),
        0
    );

    // Subsequent write using the historical hash MUST fail SEM-02 `prior_read`!
    let write_args = json!({
        "repo": "allowed",
        "path": "a.md",
        "expected_hash": hist_hash,
        "content": "# Attempt\n"
    });
    let res_write = mcp.dispatch_entrypoint("tb_write_file", write_args.as_object().unwrap());
    assert_eq!(res_write.is_error, Some(true));
    assert_eq!(
        res_write.structured_content.as_ref().unwrap()["reason_code"],
        json!("prior_read")
    );

    // 3. Even AFTER a live read populates ResponseRing, a historical read with `dedup: true`
    //    still returns full historical text and does NOT touch ResponseRing or SavingsLedger!
    let live_args = json!({ "repo": "allowed", "path": "a.md" });
    let res_live = mcp.dispatch_entrypoint("tb_content", live_args.as_object().unwrap());
    assert_ne!(res_live.is_error, Some(true));
    assert!(res_live.structured_content.as_ref().unwrap()["content"]["read_receipt"].is_string());

    let res_hist_2 = mcp.dispatch_entrypoint("tb_content", hist_args.as_object().unwrap());
    assert_ne!(res_hist_2.is_error, Some(true));
    let c2 = &res_hist_2.structured_content.as_ref().unwrap()["content"];
    assert_eq!(c2["text"], json!("# Historical v1\nOld body.\n"));
    assert!(c2.get("read_receipt").is_none());
    assert!(c2.get("ring_id").is_none());
    assert!(c2.get("deduplicated").is_none());
    let sav_args = json!({ "op": "savings" });
    let sav_res = mcp.dispatch_entrypoint("tb_response_ring", sav_args.as_object().unwrap());
    assert_eq!(
        sav_res.structured_content.as_ref().unwrap()["response_ring"]["savings"]["content_dedup_credits"],
        json!(0)
    );
    assert_eq!(
        sav_res.structured_content.as_ref().unwrap()["response_ring"]["savings"]["credited_saved_tokens"],
        json!(0)
    );
}

#[test]
fn wave44_tb_actualization_queue_enforces_grants_and_policy() {
    let mut snap = VaultSnapshot::empty();
    let src_loc = Locator::new("public", "src.md").unwrap();
    let dep_loc = Locator::new("public", "synth.md").unwrap();
    let rev_loc = Locator::new("secret", "hidden.md").unwrap();
    for (loc, txt) in [
        (
            &src_loc,
            "# Source\nDistributed quorum consensus lattice.\n",
        ),
        (
            &dep_loc,
            "---\nfreshness: transient\nsource_hashes:\n  src.md: deadbeef0000\n---\n# Synth\n[[src]]\n",
        ),
        (&rev_loc, "# Secret\nHidden notes [[src::public]].\n"),
    ] {
        insert_indexed_test_file(&mut snap, loc, txt);
    }
    snap.graph = Arc::new(tb_app::TypedLinkGraph::build(
        vec![src_loc.clone(), dep_loc.clone(), rev_loc.clone()],
        &[
            (dep_loc, src_loc.clone(), tb_syntax::EdgeKind::Navigational),
            (rev_loc, src_loc, tb_syntax::EdgeKind::Navigational),
        ],
    ));
    register_own_test_repos(&mut snap, &["public", "secret"]);

    let disp: Arc<dyn AppDispatcher> = Arc::new(App::new(DummyStore, snap));
    let denied_ro = TwoBrainMcp::new(Arc::clone(&disp), LaunchPolicy::default());
    assert_eq!(
        denied_ro
            .dispatch_tool("tb_actualization_queue", &Map::new())
            .is_error,
        Some(true)
    );

    let scoped = TwoBrainMcp::new(
        disp,
        LaunchPolicy {
            allow_cognitive: true,
            tools_mode: ToolsMode::Facade,
            egress: Some(EgressPolicy {
                allowed_repos: vec!["public".into()],
                revoked_repos: vec!["secret".into()],
                ..EgressPolicy::default()
            }),
            ..LaunchPolicy::default()
        },
    );
    assert_eq!(
        scoped
            .dispatch_entrypoint(
                "tb_analyze",
                json!({ "action": "actualization_queue" })
                    .as_object()
                    .unwrap()
            )
            .is_error,
        Some(true)
    );
    assert_eq!(
        scoped
            .dispatch_entrypoint(
                "tb_analyze",
                json!({ "action": "actualization_queue", "args": { "repo": "secret" } })
                    .as_object()
                    .unwrap()
            )
            .is_error,
        Some(true)
    );
    let ok_scoped = scoped.dispatch_entrypoint(
        "tb_analyze",
        json!({ "action": "actualization_queue", "args": { "repo": "public" } })
            .as_object()
            .unwrap(),
    );
    assert_ne!(ok_scoped.is_error, Some(true));
    let aq = &ok_scoped.structured_content.as_ref().unwrap()["actualization"];
    assert_eq!(aq["schema_version"], "2brain.actualization/v1");
    assert_eq!(aq["repo_filter"], "public");
    assert!(!aq["items"].as_array().unwrap().is_empty());
}

struct RecordingDecisionStore(std::sync::Mutex<Vec<tb_app::ReviewDecision>>);
impl WorkspaceStore for RecordingDecisionStore {
    fn read_exact(&self, locator: &Locator) -> Result<(Vec<u8>, EvidenceReceipt), StoreError> {
        Err(StoreError::NotFound(locator.path.clone()))
    }
    fn commit_verified(&self, _intent: WriteIntent<CasVerified>) -> Result<String, StoreError> {
        Err(StoreError::Unsupported("dummy".into()))
    }
    fn load_review_decisions(&self) -> Result<Vec<tb_app::ReviewDecision>, StoreError> {
        Ok(self.0.lock().unwrap().clone())
    }
    fn record_review_decision(
        &self,
        decision: tb_app::ReviewDecision,
    ) -> Result<tb_app::ReviewDecision, StoreError> {
        self.0.lock().unwrap().push(decision.clone());
        Ok(decision)
    }
}

#[test]
fn wave44_mcp_cluster_gaps_reasoning_and_actualization_r12_decisions() {
    let mut snap = VaultSnapshot::empty();
    let src_loc = Locator::new("public", "src.md").unwrap();
    insert_indexed_test_file(
        &mut snap,
        &src_loc,
        "# Source\nDistributed quorum consensus lattice.\n",
    );
    snap.graph = Arc::new(tb_app::TypedLinkGraph::build(vec![src_loc], &[]));
    register_own_test_repos(&mut snap, &["public"]);

    let app = App::new(RecordingDecisionStore(Default::default()), snap);
    let decision = app.record_decision_full(
        "public::src.md",
        "actualization",
        "dismiss",
        "Verified up to date",
        None,
        Some("abcdef0123456789"),
        None,
    );
    assert!(
        decision.is_ok(),
        "actualization decision must be accepted: {decision:?}"
    );

    let disp: Arc<dyn AppDispatcher> = Arc::new(app);
    let unres = TwoBrainMcp::new(
        disp,
        LaunchPolicy {
            allow_cognitive: true,
            ..LaunchPolicy::default()
        },
    );
    let gaps = unres.dispatch_tool(
        "tb_detect_gaps",
        json!({ "include_cluster_gaps": true }).as_object().unwrap(),
    );
    assert!(
        gaps.structured_content
            .as_ref()
            .unwrap()
            .get("cluster_gaps")
            .is_some()
    );

    let bias = unres.dispatch_tool(
        "tb_audit_bias",
        json!({
            "response_text": "Short answer ignoring consensus lattice.",
            "sources": [{ "repo": "public", "path": "src.md" }],
            "optimize_reasoning": true
        })
        .as_object()
        .unwrap(),
    );
    assert!(
        bias.structured_content
            .as_ref()
            .unwrap()
            .get("reasoning_steering")
            .is_some()
    );
}

#[test]
fn wave45b_mcp_completions_advertise_capability_and_isolate_revoked_repos() {
    let mut snap = VaultSnapshot::empty();
    let pub_loc = Locator::new("public", "notes/alpha.md").unwrap();
    let sec_loc = Locator::new("secret", "notes/classified.md").unwrap();
    insert_indexed_test_file(&mut snap, &pub_loc, "# Alpha\n");
    insert_indexed_test_file(&mut snap, &sec_loc, "# Classified\n");
    register_own_test_repos(&mut snap, &["public", "secret"]);

    let disp: Arc<dyn AppDispatcher> = Arc::new(App::new(DummyStore, snap));
    let policy = LaunchPolicy {
        egress: Some(EgressPolicy {
            allowed_repos: vec!["public".into()],
            ..EgressPolicy::default()
        }),
        ..LaunchPolicy::default()
    };
    let server = TwoBrainMcp::new(Arc::clone(&disp), policy);
    assert!(server.get_info().capabilities.completions.is_some());

    let repo_req = rmcp::model::CompleteRequestParams::new(
        rmcp::model::Reference::for_resource("2brain://{repo}/{path}"),
        rmcp::model::ArgumentInfo::new("repo", ""),
    );
    let repo_res = crate::completions::handle_complete(&server, repo_req).unwrap();
    assert_eq!(repo_res.completion.values, vec!["public".to_owned()]);

    let path_req = rmcp::model::CompleteRequestParams::new(
        rmcp::model::Reference::for_resource("2brain://{repo}/{path}"),
        rmcp::model::ArgumentInfo::new("path", "notes/"),
    )
    .with_context(rmcp::model::CompletionContext::with_arguments(
        HashMap::from([("repo".into(), "public".into())]),
    ));
    let path_res = crate::completions::handle_complete(&server, path_req).unwrap();
    assert_eq!(
        path_res.completion.values,
        vec!["notes/alpha.md".to_owned()]
    );

    let revoked_req = rmcp::model::CompleteRequestParams::new(
        rmcp::model::Reference::for_resource("2brain://{repo}/{path}"),
        rmcp::model::ArgumentInfo::new("path", ""),
    )
    .with_context(rmcp::model::CompletionContext::with_arguments(
        HashMap::from([("repo".into(), "secret".into())]),
    ));
    let revoked_res = crate::completions::handle_complete(&server, revoked_req).unwrap();
    assert!(revoked_res.completion.values.is_empty());

    let blocked_server = TwoBrainMcp::new(
        disp,
        LaunchPolicy {
            egress: Some(EgressPolicy {
                allow_external_egress: false,
                egress_destination: "cloud".into(),
                ..EgressPolicy::default()
            }),
            ..LaunchPolicy::default()
        },
    );
    let blocked_req = rmcp::model::CompleteRequestParams::new(
        rmcp::model::Reference::for_resource("2brain://{repo}/{path}"),
        rmcp::model::ArgumentInfo::new("repo", ""),
    );
    assert!(crate::completions::handle_complete(&blocked_server, blocked_req).is_err());
}

fn insert_indexed_test_file(snap: &mut VaultSnapshot, loc: &Locator, txt: &str) {
    let doc = tb_syntax::parse_document(txt.as_bytes()).unwrap();
    let digest = tb_contracts::RevisionDigest::of_bytes(txt.as_bytes());
    let short_hash = digest.to_hex()[..16].to_owned();
    snap.files.insert(
        loc.clone(),
        Arc::new(tb_app::IndexedFile {
            locator: loc.clone(),
            sha256: digest,
            short_hash,
            size_bytes: txt.len(),
            raw_text: txt.to_owned().into_boxed_str(),
            description: None,
            declared_type: doc.declared_type.clone(),
            doc,
        }),
    );
}

fn register_own_test_repos(snap: &mut VaultSnapshot, repos: &[&str]) {
    for &repo in repos {
        Arc::make_mut(&mut snap.members).insert(
            repo.into(),
            tb_app::MemberMeta {
                repo: repo.into(),
                root: format!("/{repo}"),
                role: "own".into(),
                deps: Vec::new(),
            },
        );
    }
    snap.generation = tb_contracts::Generation(1);
}

struct SingleFileStore {
    loc: Locator,
    bytes: Vec<u8>,
}

impl WorkspaceStore for SingleFileStore {
    fn read_exact(&self, locator: &Locator) -> Result<(Vec<u8>, EvidenceReceipt), StoreError> {
        if locator != &self.loc {
            return Err(StoreError::NotFound(locator.path.clone()));
        }
        Ok((
            self.bytes.clone(),
            EvidenceReceipt {
                locator: locator.clone(),
                sha256: tb_contracts::RevisionDigest::of_bytes(&self.bytes),
                write_guard: tb_contracts::WriteGuardHash::of_bytes(&self.bytes),
                total_bytes: self.bytes.len(),
                byte_start: 0,
                byte_end: self.bytes.len(),
                truncated: false,
                generation: tb_contracts::Generation(1),
            },
        ))
    }

    fn commit_verified(&self, _intent: WriteIntent<CasVerified>) -> Result<String, StoreError> {
        Err(StoreError::Unsupported("single-file-store".into()))
    }
}

#[test]
fn wave51a_for_session_isolates_read_ledger_across_http_sessions() {
    let mut snap = VaultSnapshot::empty();
    register_own_test_repos(&mut snap, &["vault"]);
    let loc = Locator::new("vault", "notes/a.md").unwrap();
    let body = "# Alpha\n";
    insert_indexed_test_file(&mut snap, &loc, body);
    let expected_hash = tb_contracts::WriteGuardHash::of_bytes(body.as_bytes()).to_hex();

    let app = Arc::new(App::new(
        SingleFileStore {
            loc: loc.clone(),
            bytes: body.as_bytes().to_vec(),
        },
        snap,
    ));
    let base = TwoBrainMcp::new(
        app,
        LaunchPolicy {
            allow_mutations: true,
            ..LaunchPolicy::default()
        },
    );
    let (sess_a, sess_b) = (base.for_session(), base.for_session());

    let read_res = sess_a.dispatch_tool(
        "tb_content",
        json!({ "repo": "vault", "path": "notes/a.md" })
            .as_object()
            .unwrap(),
    );
    assert_ne!(
        read_res.is_error,
        Some(true),
        "tb_content failed: {read_res:?}"
    );

    let write_args = json!({
        "repo": "vault",
        "path": "notes/a.md",
        "content": "# Updated\n",
        "expected_hash": expected_hash,
    });
    let write_b = sess_b.dispatch_tool("tb_write_file", write_args.as_object().unwrap());
    assert_eq!(write_b.is_error, Some(true));
    assert!(
        write_b.structured_content.as_ref().unwrap()["error"]
            .as_str()
            .unwrap()
            .contains("policy/prior_read")
    );

    let write_a = sess_a.dispatch_tool("tb_write_file", write_args.as_object().unwrap());
    let err_a = write_a
        .structured_content
        .as_ref()
        .and_then(|v| v.get("error"))
        .and_then(Value::as_str)
        .unwrap_or("");
    assert!(!err_a.contains("policy/prior_read"), "got: {write_a:?}");
}

#[test]
fn wave51a_read_ledger_evicts_oldest_entries_at_capacity() {
    let mut zero = crate::policy::ReadLedger::with_capacity(0);
    zero.record_whole_read("vault", "x.md", "hx".into(), "sx".into());
    zero.record_whole_read("vault", "y.md", "hy".into(), "sy".into());
    assert_eq!(zero.len(), 1);
    assert!(zero.verify_write("vault", "y.md", "hy").is_ok());

    let mut ledger = crate::policy::ReadLedger::with_capacity(2);
    ledger.record_whole_read("vault", "a.md", "h1".into(), "s1".into());
    ledger.record_whole_read("vault", "b.md", "h2".into(), "s2".into());
    ledger.record_whole_read("vault", "a.md", "h1b".into(), "s1b".into());
    ledger.record_whole_read("vault", "c.md", "h3".into(), "s3".into());
    assert_eq!(ledger.len(), 2);
    assert!(ledger.verify_write("vault", "a.md", "h1b").is_ok());
    assert!(ledger.verify_write("vault", "c.md", "h3").is_ok());
    assert!(
        ledger
            .verify_write("vault", "b.md", "h2")
            .unwrap_err()
            .contains("policy/prior_read")
    );
}

#[test]
fn wave51a_resource_update_hub_notify_lagged_emits_sentinel() {
    let hub = ResourceUpdateHub::new();
    let mut rx = hub.subscribe();
    hub.notify_lagged();
    let msg = rx.try_recv().expect("lagged sentinel should be published");
    assert_eq!(msg, crate::subscriptions::LAGGED_SENTINEL);
    assert!(parse_note_resource_uri(&msg).is_err());
}
