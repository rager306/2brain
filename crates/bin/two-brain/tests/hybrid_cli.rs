//! End-to-end CLI fail-closed and live MCP rerank tests for `--hybrid-model` / `--hybrid-*` flags.

use std::fs;
#[cfg(feature = "hybrid-rerank")]
use std::io::Write;
use std::process::Command;
#[cfg(feature = "hybrid-rerank")]
use std::process::Stdio;

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_2brain"))
}

fn setup_workspace(root: &std::path::Path) {
    fs::create_dir_all(root.join(".2brain")).expect("create .2brain dir");
    fs::write(
        root.join(".2brain/repo.yaml"),
        "name: vault\nrole: primary\ndeps: []\n",
    )
    .expect("write repo.yaml");
    fs::write(
        root.join("a-generic.md"),
        "---\ndescription: General network diagnostics\n---\n\nTransient network status overview network diagnostics.\n",
    )
    .expect("write a-generic.md");
    fs::write(
        root.join("b-backoff.md"),
        "---\ndescription: Retry policy with exponential backoff\n---\n\nNetwork exponential backoff with jitter prevents thundering herds.\n",
    )
    .expect("write b-backoff.md");
}

#[test]
fn hybrid_cli_rejects_socket_proxy_mode_and_missing_model_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    fs::create_dir_all(&ws).unwrap();
    setup_workspace(&ws);

    let fake_sock = dir.path().join("nonexistent.sock");
    let model = dir.path().join("model.json");
    fs::write(
        &model,
        r#"{"dim": 4, "vectors": {"retry": [1.0, 0.0, 0.0, 0.0], "backoff": [1.0, 0.0, 0.0, 0.0]}}"#,
    )
    .unwrap();

    // Socket proxy mode must reject --hybrid-model fail-closed (exit 2).
    let proxy = bin()
        .args([
            "mcp",
            fake_sock.to_str().unwrap(),
            "--hybrid-model",
            model.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(proxy.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&proxy.stderr).contains("not socket proxy mode"),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&proxy.stderr)
    );

    // Passing --hybrid-alpha without --hybrid-model fails closed (exit 2).
    let missing_model = bin()
        .args([
            "daemon",
            "start",
            ws.to_str().unwrap(),
            "--hybrid-alpha",
            "0.3",
        ])
        .output()
        .unwrap();
    assert_eq!(missing_model.status.code(), Some(2));

    // Combining --info with --hybrid-* must fail closed (exit 2), never exit 0.
    let info_hybrid = bin()
        .args(["mcp", "--info", "--hybrid-model", model.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(info_hybrid.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&info_hybrid.stderr).contains("--info"),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&info_hybrid.stderr)
    );
}

#[cfg(not(feature = "hybrid-rerank"))]
#[test]
fn hybrid_cli_fails_closed_when_feature_disabled() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    fs::create_dir_all(&ws).unwrap();
    setup_workspace(&ws);

    let model = dir.path().join("model.json");
    fs::write(&model, r#"{"dim": 4, "vectors": {"retry": [1,0,0,0]}}"#).unwrap();

    let out = bin()
        .args([
            "mcp",
            "--in-process",
            ws.to_str().unwrap(),
            "--hybrid-model",
            model.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("--features hybrid-rerank"),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(feature = "hybrid-rerank")]
#[test]
fn hybrid_cli_validates_flags_and_reranks_live_in_process_mcp_search() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    fs::create_dir_all(&ws).unwrap();
    setup_workspace(&ws);

    let model = dir.path().join("model.json");
    fs::write(
        &model,
        r#"{
  "dim": 4,
  "vectors": {
    "retry": [1.0, 0.0, 0.0, 0.0],
    "backoff": [1.0, 0.0, 0.0, 0.0],
    "jitter": [1.0, 0.0, 0.0, 0.0],
    "network": [0.0, 1.0, 0.0, 0.0],
    "diagnostics": [0.0, 0.0, 1.0, 0.0]
  },
  "use_char_ngram_fallback": false
}"#,
    )
    .unwrap();

    // Invalid alpha (> 1.0) and pool (0) must exit 2.
    let bad_alpha = bin()
        .args([
            "mcp",
            "--in-process",
            ws.to_str().unwrap(),
            "--hybrid-model",
            model.to_str().unwrap(),
            "--hybrid-alpha",
            "1.5",
        ])
        .output()
        .unwrap();
    assert_eq!(bad_alpha.status.code(), Some(2));

    let bad_pool = bin()
        .args([
            "mcp",
            "--in-process",
            ws.to_str().unwrap(),
            "--hybrid-model",
            model.to_str().unwrap(),
            "--hybrid-pool",
            "0",
        ])
        .output()
        .unwrap();
    assert_eq!(bad_pool.status.code(), Some(2));

    let bad_ram = bin()
        .args([
            "mcp",
            "--in-process",
            ws.to_str().unwrap(),
            "--hybrid-model",
            model.to_str().unwrap(),
            "--hybrid-max-ram-mib",
            "0",
        ])
        .output()
        .unwrap();
    assert_eq!(bad_ram.status.code(), Some(2));

    let conflict_alpha = bin()
        .args([
            "mcp",
            "--in-process",
            ws.to_str().unwrap(),
            "--hybrid-model",
            model.to_str().unwrap(),
            "--hybrid-alpha",
            "0.3",
            "--hybrid-auto-alpha",
        ])
        .output()
        .unwrap();
    assert_eq!(conflict_alpha.status.code(), Some(2));

    let nan_alpha = bin()
        .args([
            "mcp",
            "--in-process",
            ws.to_str().unwrap(),
            "--hybrid-model",
            model.to_str().unwrap(),
            "--hybrid-alpha",
            "NaN",
        ])
        .output()
        .unwrap();
    assert_eq!(nan_alpha.status.code(), Some(2));

    // Live in-process MCP search with --hybrid-model + --hybrid-idle-ttl-secs lifts paraphrase hit.
    let mut child = bin()
        .args([
            "mcp",
            "--in-process",
            ws.to_str().unwrap(),
            "--hybrid-model",
            model.to_str().unwrap(),
            "--hybrid-alpha",
            "0.45",
            "--hybrid-idle-ttl-secs",
            "1800",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let reqs = [
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2026-07-28","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"tb_search","arguments":{"query":"network retry","min_should_match":1,"limit":5}}}"#,
    ];
    {
        let stdin = child.stdin.as_mut().unwrap();
        for line in reqs {
            writeln!(stdin, "{line}").unwrap();
        }
    }
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "in-process hybrid MCP failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    let search_resp: serde_json::Value = stdout
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .find(|m| m.get("id").and_then(|v| v.as_u64()) == Some(2))
        .expect("missing tb_search response");
    let matches = search_resp["result"]["structuredContent"]["search"]["matches"]
        .as_array()
        .expect("matches array");
    assert_eq!(matches[0]["path"].as_str(), Some("b-backoff.md"));
}
