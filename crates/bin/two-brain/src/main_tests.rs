use std::sync::Arc;
use std::time::{Duration, Instant};

use super::*;
#[cfg(feature = "hybrid-rerank")]
use crate::cmd_daemon::load_hybrid_model_file_with_cap;
use crate::cmd_daemon::{
    EventNotifyingDispatcher, build_daemon_runtime, diff_changed_locators,
    format_mcp_info_tools_line, is_mutating_fs_event, load_egress_policy,
    locator_allowed_by_egress, prepare_hybrid_cli_config, read_hybrid_model_file_json,
    read_hybrid_model_file_json_with_cap, resolve_http_token, snapshot_digest_cursor,
    spawn_watcher, validate_hybrid_eval_args, validate_hybrid_model_file_with_cap,
    validate_semantic_recall_args,
};
use notify::EventKind;
use notify::event::{
    AccessKind, AccessMode, CreateKind, DataChange, MetadataKind, ModifyKind, RemoveKind,
    RenameMode,
};
use tb_app::{App, AppDispatcher};
use tb_ipc::IpcClient;
use tb_mcp::{EgressPolicy, ResourceUpdateHub};

#[test]
fn watcher_filter_ignores_read_access_and_atime_metadata_to_prevent_reload_storm() {
    assert!(!is_mutating_fs_event(&EventKind::Access(AccessKind::Open(
        AccessMode::Any
    ))));
    assert!(!is_mutating_fs_event(&EventKind::Access(
        AccessKind::Close(AccessMode::Read)
    )));
    assert!(!is_mutating_fs_event(&EventKind::Modify(
        ModifyKind::Metadata(MetadataKind::AccessTime)
    )));

    assert!(is_mutating_fs_event(&EventKind::Create(CreateKind::File)));
    assert!(is_mutating_fs_event(&EventKind::Remove(RemoveKind::File)));
    assert!(is_mutating_fs_event(&EventKind::Modify(ModifyKind::Data(
        DataChange::Content
    ))));
    assert!(is_mutating_fs_event(&EventKind::Modify(ModifyKind::Name(
        RenameMode::Both
    ))));
    assert!(is_mutating_fs_event(&EventKind::Access(AccessKind::Close(
        AccessMode::Write
    ))));
}

#[test]
fn diff_changed_locators_detects_added_modified_and_removed_notes() {
    let make_indexed = |path: &str, body: &str| {
        let loc = tb_contracts::Locator::new("vault", path).unwrap();
        let doc = tb_syntax::parse_document(body.as_bytes()).unwrap();
        (
            loc.clone(),
            Arc::new(tb_app::IndexedFile {
                locator: loc,
                sha256: tb_contracts::RevisionDigest::of_bytes(body.as_bytes()),
                short_hash: "1111222233334444".to_owned(),
                size_bytes: body.len(),
                raw_text: body.into(),
                doc,
                description: None,
                declared_type: None,
            }),
        )
    };
    let mut prev = tb_app::VaultSnapshot::empty();
    let (la, fa) = make_indexed("a.md", "unchanged");
    let (lb, fb) = make_indexed("b.md", "v1");
    let (lc, fc) = make_indexed("c.md", "removed");
    prev.files.insert(la.clone(), Arc::clone(&fa));
    prev.files.insert(lb.clone(), fb);
    prev.files.insert(lc.clone(), fc);

    let mut fresh = tb_app::VaultSnapshot::empty();
    let (_, fb2) = make_indexed("b.md", "v2");
    let (ld, fd) = make_indexed("d.md", "added");
    fresh.files.insert(la, fa);
    fresh.files.insert(lb.clone(), fb2);
    fresh.files.insert(ld.clone(), fd);

    let diff = diff_changed_locators(&prev, &fresh);
    assert_eq!(diff, vec![lb, lc, ld]);
}

#[tokio::test]
async fn socket_bridge_enforces_egress_revocation_and_forwards_daemon_mutations() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(ws.join(".2brain")).unwrap();
    std::fs::write(ws.join(".2brain/repo.yaml"), "name: allowed\n").unwrap();
    std::fs::write(
        ws.join("note.md"),
        "---\ndescription: initial note\n---\n\nhello\n",
    )
    .unwrap();

    let (store, snap) = tb_fs_git::load_snapshot(&ws).unwrap();
    let app = Arc::new(App::new(store, snap));
    let event_hub = tb_ipc::IpcEventHub::new();
    let last_published = Arc::new(std::sync::Mutex::new(snapshot_digest_cursor(
        &app.snapshot(),
    )));
    let disp: Arc<dyn AppDispatcher> = Arc::new(EventNotifyingDispatcher::for_ipc(
        Arc::clone(&app),
        last_published,
        event_hub.clone(),
    ));
    let sock = dir.path().join("daemon.sock");
    let sock_srv = sock.clone();
    let hub_srv = event_hub.clone();
    let srv = tokio::spawn(async move {
        let _ = tb_ipc::serve_unix_socket_with_events(&sock_srv, disp, Some(hub_srv)).await;
    });
    for _ in 0..40 {
        if sock.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let egress = EgressPolicy {
        allowed_repos: vec!["allowed".to_owned()],
        revoked_repos: vec!["secret".to_owned()],
        egress_destination: "local".to_owned(),
        allow_external_egress: false,
        audit_log_path: None,
    };
    let mcp_hub = ResourceUpdateHub::new();
    let mut mcp_rx = mcp_hub.subscribe();
    let cancel = tokio_util::sync::CancellationToken::new();
    let hub_cb = mcp_hub.clone();
    let egress_cb = Some(egress.clone());
    let bridge = tb_ipc::spawn_resource_event_bridge(sock.clone(), cancel.clone(), move |loc| {
        if locator_allowed_by_egress(egress_cb.as_ref(), &loc) {
            hub_cb.notify_locator(&loc);
        }
    });

    tokio::time::sleep(Duration::from_millis(120)).await;

    // 1. Revoked repo event published by daemon must NEVER cross the bridge filter.
    event_hub.publish_locator(tb_contracts::Locator::new("secret", "classified.md").unwrap());
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(
        mcp_rx.try_recv().is_err(),
        "revoked repository event must be dropped fail-closed"
    );

    // 2. Real mutation over IpcClient triggers EventNotifyingDispatcher -> daemon push -> bridge -> ResourceUpdateHub.
    let ipc_client = IpcClient::new(sock.clone());
    let create_args = serde_json::json!({
        "repo": "allowed",
        "path": "pushed.md",
        "content": "---\ndescription: pushed over ipc\n---\n\nbody\n"
    })
    .as_object()
    .unwrap()
    .clone();
    tokio::task::spawn_blocking(move || ipc_client.call_mutation("create_file", &create_args))
        .await
        .expect("blocking task joined")
        .expect("create_file over IPC succeeds");

    let got_uri = tokio::time::timeout(Duration::from_secs(2), mcp_rx.recv())
        .await
        .expect("expected pushed resource notification")
        .expect("broadcast ok");
    assert_eq!(got_uri, "2brain://allowed/pushed.md");

    cancel.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(2), bridge).await;
    srv.abort();
    let _ = srv.await;
}

#[test]
fn hybrid_eval_args_and_model_json_fail_closed() {
    assert!(validate_hybrid_eval_args(Some(1.5), false, 32, 32, false, None, None, None).is_err());
    assert!(validate_hybrid_eval_args(Some(-0.1), false, 32, 32, false, None, None, None).is_err());
    assert!(
        validate_hybrid_eval_args(Some(f64::NAN), false, 32, 32, false, None, None, None).is_err()
    );
    assert!(validate_hybrid_eval_args(Some(0.2), true, 32, 32, false, None, None, None).is_err());
    assert!(validate_hybrid_eval_args(Some(0.25), false, 0, 32, false, None, None, None).is_err());
    assert!(validate_hybrid_eval_args(Some(0.25), false, 32, 0, false, None, None, None).is_err());
    assert!(validate_hybrid_eval_args(None, true, 32, 32, false, None, None, None).is_ok());
    assert!(validate_hybrid_eval_args(Some(0.25), false, 32, 32, false, None, None, None).is_ok());

    // T7: Fail-closed semantic recall CLI argument validation.
    assert!(
        validate_semantic_recall_args(true, Some(0), None, None).is_err(),
        "top_k == 0 must fail closed"
    );
    for bad_cos in [f64::NAN, -0.1, 1.1, f64::INFINITY] {
        assert!(
            validate_semantic_recall_args(true, None, Some(bad_cos), None).is_err(),
            "min_cos={bad_cos} must fail closed"
        );
    }
    for bad_rrf in [0.0, -5.0, f64::INFINITY, f64::NAN] {
        assert!(
            validate_semantic_recall_args(true, None, None, Some(bad_rrf)).is_err(),
            "rrf_k={bad_rrf} must fail closed"
        );
    }
    assert!(
        validate_semantic_recall_args(false, Some(10), None, None).is_err(),
        "--recall-top-k without --semantic-recall must fail closed"
    );
    assert!(
        validate_semantic_recall_args(false, None, Some(0.3), None).is_err(),
        "--recall-min-cos without --semantic-recall must fail closed"
    );
    assert!(
        validate_semantic_recall_args(false, None, None, Some(30.0)).is_err(),
        "--rrf-k without --semantic-recall must fail closed"
    );
    assert!(validate_semantic_recall_args(true, Some(25), Some(0.25), Some(60.0)).is_ok());

    // Every recall flag sets HybridCliArgs::has_any_flag() so mcp --info, socket mode,
    // and missing --hybrid-model all fail closed before workspace load.
    let recall_only = HybridCliArgs {
        semantic_recall: true,
        ..HybridCliArgs::default()
    };
    assert!(recall_only.has_any_flag());
    assert!(prepare_hybrid_cli_config(&recall_only).is_err());
    assert!(
        HybridCliArgs {
            recall_top_k: Some(10),
            ..HybridCliArgs::default()
        }
        .has_any_flag()
    );
    assert!(
        HybridCliArgs {
            recall_min_cos: Some(0.2),
            ..HybridCliArgs::default()
        }
        .has_any_flag()
    );
    assert!(
        HybridCliArgs {
            rrf_k: Some(60.0),
            ..HybridCliArgs::default()
        }
        .has_any_flag()
    );

    let tmp = tempfile::tempdir().unwrap();
    // Directory is non-regular -> must fail closed.
    let dir_err = read_hybrid_model_file_json(tmp.path()).err().unwrap();
    assert!(dir_err.contains("regular file"), "got: {dir_err}");

    // Unknown JSON field must fail closed via #[serde(deny_unknown_fields)].
    let bad_json = tmp.path().join("bad_model.json");
    std::fs::write(
        &bad_json,
        r#"{"dim": 2, "vectors": {"a": [1.0, 0.0]}, "unexpected_field": true}"#,
    )
    .unwrap();
    let unk_err = read_hybrid_model_file_json(&bad_json).err().unwrap();
    assert!(unk_err.contains("unknown field"), "got: {unk_err}");

    // Debt #3: --http-token-file and --policy reject symlinks fail-closed via O_NOFOLLOW.
    let real_tok = tmp.path().join("token.txt");
    std::fs::write(&real_tok, "super-secret-token\n").unwrap();
    assert_eq!(
        resolve_http_token(Some(&real_tok)).unwrap(),
        Some("super-secret-token".to_owned())
    );
    let sym_tok = tmp.path().join("token-link.txt");
    std::os::unix::fs::symlink(&real_tok, &sym_tok).unwrap();
    assert!(resolve_http_token(Some(&sym_tok)).is_err());

    let real_pol = tmp.path().join("policy.json");
    std::fs::write(&real_pol, r#"{"allowed_repos":["public"]}"#).unwrap();
    assert!(load_egress_policy(&real_pol).is_ok());
    let sym_pol = tmp.path().join("policy-link.json");
    std::os::unix::fs::symlink(&real_pol, &sym_pol).unwrap();
    assert!(load_egress_policy(&sym_pol).is_err());
}

#[test]
fn t10_clap_json_leaves_and_cli_schemas_are_in_strict_bijection() {
    fn collect_json_subcommands(
        cmd: &clap::Command,
        prefix: &mut Vec<String>,
        out: &mut std::collections::BTreeSet<String>,
    ) {
        let has_json = cmd
            .get_arguments()
            .any(|a| !a.is_hide_set() && a.get_long() == Some("json"));
        let has_subcommands = cmd
            .get_subcommands()
            .any(|s| !s.is_hide_set() && s.get_name() != "help");
        if has_json && !prefix.is_empty() && !has_subcommands {
            out.insert(prefix.join(" "));
        }
        for sub in cmd.get_subcommands() {
            if sub.is_hide_set() || sub.get_name() == "help" {
                continue;
            }
            prefix.push(sub.get_name().to_owned());
            collect_json_subcommands(sub, prefix, out);
            prefix.pop();
        }
    }

    let mut root = Cli::command();
    root.build();
    let mut clap_json_cmds = std::collections::BTreeSet::new();
    let mut prefix = Vec::new();
    collect_json_subcommands(&root, &mut prefix, &mut clap_json_cmds);

    let mut schema_cmds = std::collections::BTreeSet::new();
    for spec in schema_cmd::all_schemas() {
        assert!(
            schema_cmds.insert(spec.command.to_owned()),
            "duplicate CLI_SCHEMAS entry '{}'",
            spec.command
        );
        let resolved =
            schema_cmd::resolve_clap_subcommand(&root, spec.command).unwrap_or_else(|| {
                panic!(
                    "CLI_SCHEMAS entry '{}' does not resolve in Cli::command()",
                    spec.command
                )
            });
        let (flags, _positionals) = schema_cmd::extract_clap_args(resolved);
        assert!(
            flags.iter().any(|f| f.long.as_deref() == Some("--json")),
            "CLI_SCHEMAS entry '{}' resolved in clap but lacks --json flag",
            spec.command
        );
    }

    let missing_in_schemas: Vec<&String> = clap_json_cmds.difference(&schema_cmds).collect();
    let extra_in_schemas: Vec<&String> = schema_cmds.difference(&clap_json_cmds).collect();
    assert!(
        missing_in_schemas.is_empty(),
        "clap --json commands missing from CLI_SCHEMAS: {missing_in_schemas:?}"
    );
    assert!(
        extra_in_schemas.is_empty(),
        "CLI_SCHEMAS entries missing from clap --json leaves: {extra_in_schemas:?}"
    );
}

#[test]
fn doc_tool_references_and_mcp_info_line_match_live_catalog() {
    let sum = tb_mcp::catalog_summary();
    let line = format_mcp_info_tools_line(&sum);
    assert!(line.contains("54 core (38 read-only, 16 mutating)"));
    assert!(line.contains("16 cognitive"));
    assert!(line.contains("5 workflow"));

    // Every `tb_*` identifier referenced across SKILL.md, docs/llms.txt, guide.rs, and
    // built-in tb-skills MUST exist in TOOL_CATALOG (or be a facade router).
    let valid_names: std::collections::HashSet<&str> = tb_mcp::TOOL_CATALOG
        .iter()
        .map(|s| s.name)
        .chain(["tb_query", "tb_mutate", "tb_analyze", "tb_help"])
        .collect();

    let extract_tb_tokens = |text: &str| -> Vec<String> {
        let bytes = text.as_bytes();
        let mut out = Vec::new();
        let mut i = 0usize;
        while i + 3 < bytes.len() {
            let boundary =
                i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
            if boundary && &bytes[i..i + 3] == b"tb_" {
                let mut j = i + 3;
                while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                    j += 1;
                }
                if j > i + 3 {
                    out.push(text[i..j].to_owned());
                }
                i = j;
            } else {
                i += 1;
            }
        }
        out
    };

    let mut corpus: Vec<(String, String)> = Vec::new();
    for &topic in guide::AVAILABLE_TOPICS {
        let (name, body) = guide::render_guide(Some(topic)).unwrap();
        corpus.push((format!("guide:{name}"), body.to_owned()));
    }
    let skill_cat = tb_skills::SkillCatalog::from_snapshot(&tb_app::VaultSnapshot::empty());
    for skill in skill_cat.list() {
        for f in &skill.files {
            corpus.push((format!("tb-skills:{}", f.uri), f.content.clone()));
        }
    }

    let mut total_checked = 0usize;
    for (source, body) in &corpus {
        for tok in extract_tb_tokens(body) {
            total_checked += 1;
            assert!(
                valid_names.contains(tok.as_str()),
                "stale/unknown MCP tool token '{tok}' found in {source}"
            );
        }
    }
    assert!(
        total_checked >= 40,
        "expected >= 40 tb_* doc references checked, got {total_checked}"
    );
}

#[test]
fn read_hybrid_model_file_rejects_symlink_and_oversize() {
    let dir = tempfile::tempdir().expect("tempdir");
    let valid_path = dir.path().join("model.json");
    let payload = r#"{"dim":2,"vectors":{"hello":[1.0,0.0]}}"#;
    std::fs::write(&valid_path, payload).expect("write model");

    // Regular file within cap succeeds.
    let parsed =
        read_hybrid_model_file_json_with_cap(&valid_path, 1024).expect("valid model within cap");
    assert_eq!(parsed.dim, 2);

    // Symlink MUST be rejected fail-closed via O_NOFOLLOW.
    let symlink_path = dir.path().join("model-link.json");
    std::os::unix::fs::symlink(&valid_path, &symlink_path).expect("symlink");
    let sym_err = read_hybrid_model_file_json_with_cap(&symlink_path, 1024)
        .expect_err("symlink must be rejected");
    assert!(
        sym_err.contains("symlink") || sym_err.contains("ELOOP") || sym_err.contains("levels"),
        "unexpected symlink error: {sym_err}"
    );

    // Oversize file (payload.len() > cap) MUST be rejected fail-closed.
    let tiny_cap = (payload.len() as u64).saturating_sub(1);
    let size_err = read_hybrid_model_file_json_with_cap(&valid_path, tiny_cap)
        .expect_err("oversize file must be rejected");
    assert!(
        size_err.contains("cap"),
        "unexpected oversize error: {size_err}"
    );

    // Non-regular file (directory) MUST be rejected fail-closed.
    let dir_err = read_hybrid_model_file_json_with_cap(dir.path(), 1024)
        .expect_err("directory must be rejected");
    assert!(
        dir_err.contains("regular file"),
        "unexpected directory error: {dir_err}"
    );
}

#[test]
fn hybrid_loader_autodetects_tbvec_and_legacy_json_nofollow() {
    let dir = tempfile::tempdir().expect("tempdir");

    // 1. Legacy JSON
    let json_path = dir.path().join("legacy.json");
    std::fs::write(&json_path, r#"{"dim":2,"vectors":{"hello":[1.0,0.0]}}"#).expect("write json");
    validate_hybrid_model_file_with_cap(&json_path, 4096, 64 * 1024)
        .expect("legacy JSON validates");

    // 2. Binary TBVEC v1
    let tbvec_path = dir.path().join("model.tbvec");
    let mut wire = Vec::new();
    wire.extend_from_slice(tb_search::tbvec::TBVEC_MAGIC_V1);
    wire.push(tb_search::tbvec::TBVEC_FLAG_USE_CHAR_NGRAM_FALLBACK);
    wire.extend_from_slice(&2u16.to_le_bytes());
    wire.extend_from_slice(&1u32.to_le_bytes());
    wire.extend_from_slice(&0u16.to_le_bytes());
    wire.extend_from_slice(&5u16.to_le_bytes());
    wire.extend_from_slice(b"hello");
    wire.extend_from_slice(&tb_search::tbvec::f32_to_f16(1.0).to_le_bytes());
    wire.extend_from_slice(&tb_search::tbvec::f32_to_f16(0.0).to_le_bytes());
    std::fs::write(&tbvec_path, &wire).expect("write tbvec");

    validate_hybrid_model_file_with_cap(&tbvec_path, 4096, 64 * 1024)
        .expect("binary TBVEC validates");

    // 3. Symlink to TBVEC rejected via O_NOFOLLOW
    let sym_tbvec = dir.path().join("link.tbvec");
    std::os::unix::fs::symlink(&tbvec_path, &sym_tbvec).expect("symlink");
    assert!(validate_hybrid_model_file_with_cap(&sym_tbvec, 4096, 64 * 1024).is_err());

    // 4. Unsupported TBVEC version rejected
    let bad_ver = dir.path().join("bad-ver.tbvec");
    let mut bad_wire = wire.clone();
    bad_wire[6] = 0x02;
    std::fs::write(&bad_ver, &bad_wire).expect("write bad ver");
    let err = validate_hybrid_model_file_with_cap(&bad_ver, 4096, 64 * 1024).unwrap_err();
    assert!(err.contains("unsupported TBVEC format version"));

    // 5. Hybrid-rerank streaming load succeeds for BOTH .tbvec and legacy .json
    #[cfg(feature = "hybrid-rerank")]
    {
        let m_bin =
            load_hybrid_model_file_with_cap(&tbvec_path, 4096, 64 * 1024).expect("load .tbvec");
        let m_json =
            load_hybrid_model_file_with_cap(&json_path, 4096, 64 * 1024).expect("load .json");
        assert_eq!(m_bin.dim(), 2);
        assert_eq!(m_bin.vocab_len(), 1);
        assert_eq!(m_bin.encode("hello"), m_json.encode("hello"));
        assert!(load_hybrid_model_file_with_cap(&sym_tbvec, 4096, 64 * 1024).is_err());
    }
}

#[test]
fn read_regular_file_nofollow_optional_guards_missing_symlink_oversize_dir_and_fifo() {
    let dir = tempfile::tempdir().expect("tempdir");

    // 1. Missing file returns Ok(None).
    let missing = dir.path().join("does-not-exist.jsonl");
    assert_eq!(
        read_regular_file_to_string_nofollow_optional(&missing, 1024, "test file")
            .expect("missing optional file must return Ok(None)"),
        None
    );

    // 2. Regular file within cap returns Ok(Some(contents)).
    let valid = dir.path().join("ok.jsonl");
    std::fs::write(&valid, "{\"ok\":true}\n").expect("write regular");
    assert_eq!(
        read_regular_file_to_string_nofollow_optional(&valid, 1024, "test file")
            .expect("regular file within cap"),
        Some("{\"ok\":true}\n".to_owned())
    );

    // 3. Regular file > cap fails closed.
    let oversize_err = read_regular_file_to_string_nofollow_optional(&valid, 4, "test file")
        .expect_err("oversized file must fail closed");
    assert!(oversize_err.contains("cap"), "err={oversize_err}");

    // 4. Live symlink fails closed (ELOOP).
    let sym = dir.path().join("sym.jsonl");
    std::os::unix::fs::symlink(&valid, &sym).expect("symlink");
    assert!(read_regular_file_to_string_nofollow_optional(&sym, 1024, "test file").is_err());

    // 5. Dangling symlink MUST fail closed (ELOOP, NOT Ok(None)!).
    let dangling = dir.path().join("dangling.jsonl");
    std::os::unix::fs::symlink(dir.path().join("nonexistent-target.jsonl"), &dangling)
        .expect("dangling symlink");
    assert!(
        read_regular_file_to_string_nofollow_optional(&dangling, 1024, "test file").is_err(),
        "dangling symlink must fail closed rather than returning Ok(None)"
    );

    // 6. Directory fails closed (non-regular).
    let dir_err = read_regular_file_to_string_nofollow_optional(dir.path(), 1024, "test file")
        .expect_err("directory must fail closed");
    assert!(dir_err.contains("regular file"), "err={dir_err}");

    // 7. FIFO fails closed immediately without blocking (O_NONBLOCK + fstat regular check).
    let fifo = dir.path().join("pipe.fifo");
    let status = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .expect("mkfifo");
    assert!(status.success(), "mkfifo failed");
    let fifo_err = read_regular_file_to_string_nofollow_optional(&fifo, 1024, "test file")
        .expect_err("FIFO must fail closed immediately");
    assert!(fifo_err.contains("regular file"), "err={fifo_err}");
}

#[test]
fn w38_t8_cli_debug_assert_and_in_process_flags_no_collision() {
    // Verifies zero Clap flag collisions between per-subcommand `--in-process` bool flags
    // and `mcp --in-process <PATH>`.
    let cmd = Cli::command();
    cmd.debug_assert();

    // Parse both `mcp --in-process <PATH>` and read-only `--in-process` flags cleanly.
    let parsed_mcp = Cli::try_parse_from(["2brain", "mcp", "--in-process", "/tmp/ws"])
        .expect("mcp --in-process <PATH> must parse");
    assert!(matches!(
        parsed_mcp.command,
        Command::Mcp {
            in_process: Some(_),
            ..
        }
    ));

    for sub in [
        "wakeup",
        "mentions",
        "analyze",
        "health",
        "fragility",
        "surprising",
        "actualize",
        "audit-claims",
        "duplicates",
    ] {
        let parsed = Cli::try_parse_from(["2brain", sub, "/tmp/ws", "--in-process"])
            .unwrap_or_else(|e| panic!("subcommand '{sub} --in-process' failed to parse: {e}"));
        assert!(
            !matches!(parsed.command, Command::Mcp { .. }),
            "unexpected command variant"
        );
    }
    let parsed_br =
        Cli::try_parse_from(["2brain", "blast-radius", "/tmp/ws", "a.md", "--in-process"])
            .expect("blast-radius --in-process must parse");
    assert!(matches!(
        parsed_br.command,
        Command::BlastRadius {
            in_process: true,
            ..
        }
    ));
}

#[test]
fn w38_b2_four_concurrent_tb_watch_never_starve_watcher_reload() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(ws.join(".2brain")).unwrap();
    std::fs::write(ws.join(".2brain/repo.yaml"), "name: vault\n").unwrap();
    std::fs::write(ws.join("note.md"), "# Note\nInitial body.\n").unwrap();
    let canonical = std::fs::canonicalize(&ws).unwrap();

    let (store, snap) = tb_fs_git::load_snapshot(&canonical).unwrap();
    let initial_gen = snap.generation.0;
    let app = Arc::new(App::new(store, snap));

    let rt = build_daemon_runtime();
    rt.block_on(async move {
        let (_watcher, refresh_task) =
            spawn_watcher(canonical.clone(), Arc::clone(&app), None).expect("watcher must start");

        // Park 4 concurrent long-polling `tb_watch` calls on Tokio's blocking pool.
        let mut watch_handles = Vec::new();
        for _ in 0..4 {
            let app_w = Arc::clone(&app);
            watch_handles.push(tokio::task::spawn_blocking(move || {
                app_w.watch(Some(initial_gen), 15_000)
            }));
        }

        tokio::time::sleep(Duration::from_millis(120)).await;
        std::fs::write(canonical.join("note.md"), "# Note\nExternal disk update.\n").unwrap();

        // Dedicated watcher OS thread must reload and unblock ALL 4 watchers promptly.
        let started = Instant::now();
        for h in watch_handles {
            let res = tokio::time::timeout(Duration::from_secs(5), h)
                .await
                .expect("tb_watch timed out waiting for watcher reload (starvation!)")
                .expect("watch task panicked")
                .expect("watch returned error");
            assert_eq!(res["watch"]["changed"], serde_json::json!(true));
            assert!(
                res["watch"]["generation"].as_u64().unwrap() > initial_gen,
                "expected generation > {initial_gen}, got {res}"
            );
        }
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "watchers must unblock immediately, not wait for 15s timeout"
        );
        refresh_task.abort();
    });
}

#[test]
fn wave51b_daemon_log_jsonl_and_in_process_delta_dedup() {
    let line = crate::daemon_log::format_daemon_event(
        "daemon.start",
        serde_json::json!({ "notes": 42, "generation": 1 }),
    );
    let parsed: serde_json::Value = serde_json::from_str(&line).expect("valid daemon JSONL");
    assert_eq!(parsed["schema"], "2brain.log/v1");
    assert_eq!(parsed["component"], "daemon");
    assert_eq!(parsed["event"], "daemon.start");
    assert_eq!(parsed["notes"], 42);

    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("a.md"), "---\ndescription: initial\n---\n\nhello\n").unwrap();
    let canonical = std::fs::canonicalize(&ws).unwrap();
    let (store, snap) = tb_fs_git::load_snapshot(&canonical).unwrap();
    let app = Arc::new(App::new(store, snap));
    let hub = tb_mcp::ResourceUpdateHub::new();
    let mut rx = hub.subscribe();
    let cursor = Arc::new(std::sync::Mutex::new(snapshot_digest_cursor(
        &app.snapshot(),
    )));
    let disp =
        EventNotifyingDispatcher::for_hub(Arc::clone(&app), Arc::clone(&cursor), hub.clone());

    let repo = app.snapshot().members.keys().next().unwrap().clone();
    let create_args = serde_json::json!({
        "repo": repo,
        "path": "b.md",
        "content": "---\ndescription: second\n---\n\nworld\n",
    });
    disp.call_mutation("create_file", create_args.as_object().unwrap())
        .expect("create_file succeeds");

    // Watcher callback arriving for the exact same generation MUST NOT emit a duplicate notification.
    let sink = crate::cmd_daemon::SnapshotEventSink::Hub(hub);
    crate::cmd_daemon::publish_snapshot_delta(&app, &cursor, &sink);

    let first = rx.try_recv().expect("exactly one notification expected");
    assert_eq!(first, format!("2brain://{repo}/b.md"));
    assert!(
        rx.try_recv().is_err(),
        "monotonic PublishedSnapshotCursor must deduplicate subsequent watcher callback"
    );
}

fn git_ok(root: &std::path::Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .expect("git spawn");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn init_wave52a_git_workspace(
    root: &std::path::Path,
) -> (tb_app::App<tb_fs_git::FsWorkspaceStore>, String) {
    std::fs::create_dir_all(root.join("type")).unwrap();
    std::fs::write(root.join("type/draft.type.yaml"), "name: draft\n").unwrap();
    std::fs::write(root.join("a.md"), "---\ntype: draft\n---\n\nAlpha body\n").unwrap();
    std::fs::write(
        root.join("b.md"),
        "---\ntype: draft\n---\n\nBeta old text\n",
    )
    .unwrap();
    std::fs::write(root.join("c.md"), "Charlie delete me\n").unwrap();
    std::fs::write(root.join("d.md"), "Delta rename source\n").unwrap();
    std::fs::write(
        root.join("owner.md"),
        "# Owner\n\nFact line ^old-blk\n\n## MoveMe\nPromoted body\n",
    )
    .unwrap();
    std::fs::write(root.join("ref1.md"), "See [[owner#^old-blk]].\n").unwrap();

    git_ok(root, &["init", "-q"]);
    git_ok(root, &["config", "user.name", "Test"]);
    git_ok(root, &["config", "user.email", "test@example.com"]);
    git_ok(root, &["add", "."]);
    git_ok(root, &["commit", "-q", "-m", "init"]);

    let canonical = std::fs::canonicalize(root).unwrap();
    let (store, snap) = tb_fs_git::load_snapshot(&canonical).expect("load_snapshot");
    let repo = snap.members.keys().next().unwrap().clone();
    (tb_app::App::new(store, snap), repo)
}

fn git_commit_count(root: &std::path::Path) -> usize {
    git_ok(root, &["rev-list", "--count", "HEAD"])
        .parse()
        .unwrap()
}

fn snap_short_hash(
    app: &tb_app::App<tb_fs_git::FsWorkspaceStore>,
    repo: &str,
    path: &str,
) -> String {
    let loc = tb_contracts::Locator::new(repo, path).unwrap();
    app.snapshot().files[&loc].short_hash.clone()
}

#[test]
fn wave52a_atomic_batch_commits_once_and_rolls_back_on_cas_mismatch() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, repo) = init_wave52a_git_workspace(tmp.path());

    let c0 = git_commit_count(tmp.path());
    let ops = vec![
        serde_json::json!({ "op": "create_file", "repo": repo, "path": "new1.md", "content": "New note\n" }),
        serde_json::json!({ "op": "write_file", "repo": repo, "path": "a.md", "expected_hash": snap_short_hash(&app, &repo, "a.md"), "content": "---\ntype: draft\n---\n\nAlpha rewritten\n" }),
        serde_json::json!({ "op": "edit_file", "repo": repo, "path": "b.md", "expected_hash": snap_short_hash(&app, &repo, "b.md"), "old_str": "old text", "new_str": "new text" }),
        serde_json::json!({ "op": "delete_file", "repo": repo, "path": "c.md", "expected_hash": snap_short_hash(&app, &repo, "c.md") }),
        serde_json::json!({ "op": "rename", "repo": repo, "path": "d.md", "new_path": "d_moved.md", "expected_hash": snap_short_hash(&app, &repo, "d.md") }),
        serde_json::json!({ "op": "assign_block_id", "repo": repo, "path": "ref1.md", "expected_hash": snap_short_hash(&app, &repo, "ref1.md"), "block_id": "ref-anchor" }),
    ];
    let batch_res = app
        .batch_mutations(&ops, None)
        .expect("atomic batch succeeds");
    let ref_body = std::fs::read_to_string(tmp.path().join("ref1.md")).unwrap();
    assert_eq!(
        (
            batch_res.payload["batch"]["completed"].as_u64(),
            git_commit_count(tmp.path()),
            tmp.path().join("new1.md").exists(),
            tmp.path().join("c.md").exists(),
            tmp.path().join("d_moved.md").exists(),
            ref_body.contains("^ref-anchor"),
        ),
        (Some(6), c0 + 1, true, false, true, true)
    );

    let c1 = git_commit_count(tmp.path());
    let bad_ops = vec![
        serde_json::json!({ "op": "create_file", "repo": repo, "path": "should_not_exist.md", "content": "orphan\n" }),
        serde_json::json!({ "op": "write_file", "repo": repo, "path": "b.md", "expected_hash": "00000000", "content": "bad\n" }),
    ];
    let err = app.batch_mutations(&bad_ops, None).unwrap_err();
    assert_eq!(
        (
            matches!(err, tb_app::AppError::CasMismatch(_)),
            tmp.path().join("should_not_exist.md").exists(),
            git_commit_count(tmp.path()),
        ),
        (true, false, c1)
    );
}

#[test]
fn wave52a_promote_and_renames_commit_atomically() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, repo) = init_wave52a_git_workspace(tmp.path());
    let owner_loc = tb_contracts::Locator::new(&repo, "owner.md").unwrap();

    let c0 = git_commit_count(tmp.path());
    let promo = app
        .promote_block(
            &owner_loc,
            &snap_short_hash(&app, &repo, "owner.md"),
            tb_app::PromoteSource::Heading("MoveMe"),
            "promoted.md",
            None,
            None,
        )
        .expect("promote succeeds");
    assert_eq!(
        (
            git_commit_count(tmp.path()),
            promo.payload["promote"]["source"]["commit"]
                == promo.payload["promote"]["created"]["commit"],
        ),
        (c0 + 1, true)
    );

    let c1 = git_commit_count(tmp.path());
    std::fs::write(
        tmp.path().join("ref1.md"),
        "See [[owner#^old-blk]].\nExtra drift\n",
    )
    .unwrap();
    let drift_err = app
        .rename_block_id(
            &owner_loc,
            &snap_short_hash(&app, &repo, "owner.md"),
            "old-blk",
            "new-blk",
            None,
        )
        .unwrap_err();
    let owner_after_drift = std::fs::read_to_string(tmp.path().join("owner.md")).unwrap();
    assert_eq!(
        (
            matches!(drift_err, tb_app::AppError::CasMismatch(_)),
            owner_after_drift.contains("^old-blk"),
            git_commit_count(tmp.path()),
        ),
        (true, true, c1)
    );

    let canonical = std::fs::canonicalize(tmp.path()).unwrap();
    let (_, fresh) = tb_fs_git::load_snapshot(&canonical).unwrap();
    app.swap_snapshot(fresh);
    app.rename_block_id(
        &owner_loc,
        &snap_short_hash(&app, &repo, "owner.md"),
        "old-blk",
        "new-blk",
        None,
    )
    .expect("atomic rename_block_id succeeds");
    assert_eq!(
        (
            git_commit_count(tmp.path()),
            std::fs::read_to_string(tmp.path().join("ref1.md"))
                .unwrap()
                .contains("[[owner#^new-blk]]"),
        ),
        (c1 + 1, true)
    );
}

#[test]
fn wave52a_rename_type_commits_atomically_and_rebuilds_schema() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, repo) = init_wave52a_git_workspace(tmp.path());
    let c0 = git_commit_count(tmp.path());
    app.rename_type(&repo, "draft", "note", None)
        .expect("atomic rename_type succeeds");
    let snap = app.snapshot();
    assert_eq!(
        (
            git_commit_count(tmp.path()),
            tmp.path().join("type/note.type.yaml").exists(),
            tmp.path().join("type/draft.type.yaml").exists(),
            std::fs::read_to_string(tmp.path().join("a.md"))
                .unwrap()
                .contains("type: note"),
            snap.registry.iter().any(|t| t.name == "note"),
            snap.registry.iter().any(|t| t.name == "draft"),
        ),
        (c0 + 1, true, false, true, true, false)
    );
}

#[test]
fn wave52a_batch_overlap_falls_back_sequentially_and_rename_block_id_scopes_repo() {
    let tmp = tempfile::tempdir().unwrap();
    let (app, repo) = init_wave52a_git_workspace(tmp.path());

    // Overlapping same-path ops in one batch fall back cleanly to sequential execution.
    let c0 = git_commit_count(tmp.path());
    let h_a = snap_short_hash(&app, &repo, "a.md");
    let created = serde_json::json!([
        { "op": "edit_file", "repo": repo, "path": "a.md", "expected_hash": h_a, "old_str": "Alpha body", "new_str": "Alpha v2" },
        { "op": "create_file", "repo": repo, "path": "x.md", "content": "x\n" },
        { "op": "delete_file", "repo": repo, "path": "a.md", "expected_hash": "00000000" }
    ]);
    let err = app
        .batch_mutations(created.as_array().unwrap(), None)
        .unwrap_err();
    assert_eq!(
        (
            matches!(err, tb_app::AppError::OutcomeUnknown(_)),
            git_commit_count(tmp.path()) > c0,
        ),
        (true, true)
    );

    // `rename_block_id_scoped` ignores references outside `scope_repo`.
    let owner_loc = tb_contracts::Locator::new(&repo, "owner.md").unwrap();
    let res = app
        .rename_block_id_scoped(
            &owner_loc,
            &snap_short_hash(&app, &repo, "owner.md"),
            "old-blk",
            "scoped-blk",
            None,
            Some("other_repo"),
        )
        .expect("scoped rename succeeds");
    assert_eq!(
        (
            res.payload["rename_block_id"]["updated_references"]
                .as_array()
                .unwrap()
                .len(),
            std::fs::read_to_string(tmp.path().join("ref1.md"))
                .unwrap()
                .contains("^old-blk"),
        ),
        (0, true)
    );
}

#[test]
fn wave53_stdio_runtime_uses_current_thread() {
    let rt = crate::cmd_daemon::build_stdio_runtime();
    assert_eq!(
        rt.handle().runtime_flavor(),
        tokio::runtime::RuntimeFlavor::CurrentThread
    );
}
