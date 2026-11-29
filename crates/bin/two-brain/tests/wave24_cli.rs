//! Wave 24 (`v0.6.3`) CLI integration tests verifying `hybrid-eval` fail-closed validation,
//! `2brain mcp --info` & `2brain info --json` live catalog parity, and `2brain doctor --only governance`.

use std::process::Command;

#[test]
fn hybrid_eval_rejects_invalid_alpha_conflict_and_oversized_model() {
    let bin = env!("CARGO_BIN_EXE_2brain");
    let tmp = tempfile::tempdir().unwrap();
    let suite = tmp.path().join("suite.json");
    std::fs::write(&suite, "{}").unwrap();

    let bad_json = tmp.path().join("bad_model.json");
    std::fs::write(
        &bad_json,
        r#"{"dim": 2, "vectors": {"a": [1.0, 0.0]}, "unexpected_field": true}"#,
    )
    .unwrap();

    for (label, extra_args) in [
        ("alpha > 1.0", vec!["--alpha", "1.5"]),
        ("alpha + auto-alpha", vec!["--alpha", "0.2", "--auto-alpha"]),
        ("pool == 0", vec!["--pool", "0"]),
        ("max-ram-mib == 0", vec!["--max-ram-mib", "0"]),
        (
            "unknown JSON field",
            vec!["--model-vectors", bad_json.to_str().unwrap()],
        ),
        (
            "non-regular directory",
            vec!["--model-vectors", tmp.path().to_str().unwrap()],
        ),
    ] {
        let out = Command::new(bin)
            .args(["experiment", "hybrid-eval"])
            .arg(tmp.path())
            .arg("--suite")
            .arg(&suite)
            .args(&extra_args)
            .output()
            .expect("spawn 2brain");
        assert_eq!(
            out.status.code(),
            Some(2),
            "case '{label}': expected exit 2, got {:?}, stderr={}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn mcp_info_and_doc_tool_references_match_live_catalog() {
    let bin = env!("CARGO_BIN_EXE_2brain");
    let sum = tb_mcp::catalog_summary();
    let core_mut = sum.mutations + sum.composition + sum.workspace_shape;

    // 1. `2brain mcp --info` reports live catalog counts.
    let mcp_info = Command::new(bin)
        .args(["mcp", "--info"])
        .output()
        .expect("spawn 2brain mcp --info");
    assert!(mcp_info.status.success());
    let stdout = String::from_utf8_lossy(&mcp_info.stdout);
    assert!(
        stdout.contains(&format!(
            "{} core ({} read-only, {} mutating) + {} cognitive (--allow-cognitive) + {} ingest (--allow-ingest) + {} workflow (--allow-workflows)",
            sum.core_total, sum.readonly, core_mut, sum.cognitive, sum.ingest, sum.workflows
        )),
        "unexpected mcp --info output: {stdout}"
    );

    // 2. `2brain info --json` returns structured JSON matching catalog_summary().
    let info_json = Command::new(bin)
        .args(["info", "--json"])
        .output()
        .expect("spawn 2brain info --json");
    assert!(info_json.status.success());
    let parsed: serde_json::Value =
        serde_json::from_slice(&info_json.stdout).expect("valid JSON from 2brain info --json");
    assert_eq!(parsed["schema_version"], "2brain.info/v1");
    assert_eq!(parsed["version"], env!("CARGO_PKG_VERSION"));
    let reported: tb_mcp::CatalogSummary =
        serde_json::from_value(parsed["mcp_catalog"].clone()).unwrap();
    assert_eq!(reported, sum);

    // 3. `2brain guide doctor` renders the new doctor/governance guide cleanly.
    let guide_doc = Command::new(bin)
        .args(["guide", "doctor"])
        .output()
        .expect("spawn 2brain guide doctor");
    assert!(guide_doc.status.success());
    let guide_out = String::from_utf8_lossy(&guide_doc.stdout);
    assert!(guide_out.contains("governance/open-work"));
}
