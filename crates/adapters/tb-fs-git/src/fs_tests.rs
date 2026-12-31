use std::fs;
use std::os::unix::fs::symlink;
use std::process::Command;

use super::*;
use crate::git_ops::{git_commit_paths, rollback_applied_batch, validate_git_ref};
use crate::scanner::{splice_repo_yaml_deps, splice_yaml_top_level_section};
use tb_schema::Severity;
use tb_search::{DEFAULT_SYNONYM_WEIGHT, FreshnessPolicy, SearchWeights};
use tb_syntax::EdgeKind;

#[test]
fn escaping_manifest_symlink_is_refused_before_reading() {
    let outer = tempfile::tempdir().unwrap();
    let outside_file = outer.path().join("secret.yaml");
    fs::write(&outside_file, "name: leaked-outside\n").unwrap();

    let ws = outer.path().join("ws");
    fs::create_dir_all(ws.join(".2brain")).unwrap();
    symlink(&outside_file, ws.join(".2brain/repo.yaml")).unwrap();

    let err = check_workspace(&ws).expect_err("escaping repo.yaml symlink must fail closed");
    assert!(matches!(err, FsError::SymlinkEscape(_)));
}

#[test]
fn gitignore_rules_exclude_files_and_dirs_from_graph() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join(".2brain")).unwrap();
    fs::create_dir_all(dir.path().join("scratch")).unwrap();
    fs::write(dir.path().join(".2brain/ignore"), "scratch/\nsecret.md\n").unwrap();
    fs::write(
        dir.path().join("index.md"),
        "See [[hidden]] and [[secret]].\n",
    )
    .unwrap();
    fs::write(dir.path().join("scratch/hidden.md"), "Ignored note.\n").unwrap();
    fs::write(dir.path().join("secret.md"), "Ignored secret.\n").unwrap();

    let summary = check_workspace(dir.path()).unwrap();
    assert_eq!(summary.markdown_files, 1);
    assert_eq!(summary.shape.node_count, 1);
    assert_eq!(summary.shape.edge_count, 0);
    assert_eq!(summary.broken_links, 2);
}

#[test]
fn duplicate_stems_report_ambiguity_instead_of_arbitrary_edge() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("a")).unwrap();
    fs::create_dir_all(dir.path().join("b")).unwrap();
    fs::write(dir.path().join("a/note.md"), "First.\n").unwrap();
    fs::write(dir.path().join("b/note.md"), "Second.\n").unwrap();
    fs::write(
        dir.path().join("index.md"),
        "Ambiguous [[note]] and exact [[a/note]].\n",
    )
    .unwrap();

    let summary = check_workspace(dir.path()).unwrap();
    assert_eq!(summary.shape.edge_count, 1);
    assert_eq!(summary.ambiguous_links, 1);
    assert!(
        summary
            .diagnostics
            .iter()
            .any(|d| d.code == "ambiguous-link")
    );
}

#[test]
fn malformed_type_yaml_emits_explicit_schema_diagnostic() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("type")).unwrap();
    fs::write(dir.path().join("type/broken.type.yaml"), "fields: [\n").unwrap();
    fs::write(dir.path().join("note.md"), "Plain note.\n").unwrap();

    let summary = check_workspace(dir.path()).unwrap();
    assert_eq!(summary.types_loaded, 0);
    assert_eq!(summary.schema_diagnostics, 1);
    assert!(
        summary
            .diagnostics
            .iter()
            .any(|d| d.code == "invalid-type-def")
    );
}

#[test]
fn qualified_links_resolve_self_repo_and_report_external_repo() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join(".2brain")).unwrap();
    fs::write(dir.path().join(".2brain/repo.yaml"), "name: vault\n").unwrap();
    fs::write(dir.path().join("target.md"), "Target.\n").unwrap();
    fs::write(
        dir.path().join("source.md"),
        "Self [[target::vault]] and external [[other::upstream]].\n",
    )
    .unwrap();

    let summary = check_workspace(dir.path()).unwrap();
    assert_eq!(summary.shape.edge_count, 1);
    assert_eq!(summary.unresolved_qualified_links, 1);
    assert!(
        summary
            .diagnostics
            .iter()
            .any(|d| d.code == "unresolved-qualified-link")
    );
}

#[test]
fn dirfd_confinement_allows_internal_symlink_and_refuses_escape() {
    let outer = tempfile::tempdir().unwrap();
    let outside = outer.path().join("outside.md");
    fs::write(&outside, "secret outside bytes\n").unwrap();

    let ws = outer.path().join("ws");
    fs::create_dir_all(ws.join("notes")).unwrap();
    fs::write(ws.join("notes/real.md"), "inside note\n").unwrap();
    symlink("real.md", ws.join("notes/internal-link.md")).unwrap();
    symlink("../../outside.md", ws.join("notes/rel-escape.md")).unwrap();

    let (store, _snap) = load_snapshot(&ws).unwrap();
    let ok_loc = Locator::new("ws", "notes/internal-link.md").unwrap();
    let (bytes, _) = store.read_exact(&ok_loc).unwrap();
    assert_eq!(bytes, b"inside note\n");

    let esc_loc = Locator::new("ws", "notes/rel-escape.md").unwrap();
    let err = store.read_exact(&esc_loc).unwrap_err();
    assert!(matches!(err, StoreError::SymlinkEscape(_)));
}

#[test]
fn context_refreshes_snapshot_after_external_edit() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("note.md"), "alpha original uniquev1\n").unwrap();

    let (store, snap) = load_snapshot(dir.path()).unwrap();
    let repo = snap.members.keys().next().unwrap().clone();
    let app = tb_app::App::new(store, snap);
    assert_eq!(app.generation(), Generation(1));

    // Simulate external edit on disk without telling App directly.
    fs::write(dir.path().join("note.md"), "alpha updated uniquev2\n").unwrap();

    // Context detects SHA-256 drift on the selected fragment, reloads Generation(2),
    // and serves fresh bytes (never stale original text).
    let ctx = app.context("alpha", Some(&repo), 5, 500).unwrap();
    assert_eq!(ctx["context"]["generation"], 2);
    let text = ctx["context"]["fragments"][0]["text"].as_str().unwrap();
    assert!(text.contains("uniquev2"), "stale text returned: {text}");
    assert!(!text.contains("uniquev1"));
}

#[test]
fn independent_store_instances_serialize_cas_via_interprocess_write_lock() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("note.md"), "rev1\n").unwrap();
    let canonical = fs::canonicalize(dir.path()).unwrap();
    let store_a = FsWorkspaceStore::single("ws", canonical.clone());
    let store_b = FsWorkspaceStore::single("ws", canonical);
    let loc = Locator::new("ws", "note.md").unwrap();
    let (_, r1) = store_a.read_exact(&loc).unwrap();
    let guard = r1.write_guard.to_hex();

    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let b1 = std::sync::Arc::clone(&barrier);
    let b2 = std::sync::Arc::clone(&barrier);
    let loc1 = loc.clone();
    let loc2 = loc;
    let g1 = guard.clone();
    let g2 = guard;

    let t1 = std::thread::spawn(move || {
        b1.wait();
        store_a.write_file_cas(&loc1, &g1, "rev2-a\n", "a")
    });
    let t2 = std::thread::spawn(move || {
        b2.wait();
        store_b.write_file_cas(&loc2, &g2, "rev2-b\n", "b")
    });

    let r_a = t1.join().unwrap();
    let r_b = t2.join().unwrap();
    assert!(
        (r_a.is_ok() && matches!(r_b, Err(StoreError::CasMismatch(_))))
            || (r_b.is_ok() && matches!(r_a, Err(StoreError::CasMismatch(_)))),
        "expected exactly one winner and one CasMismatch, got a={r_a:?}, b={r_b:?}"
    );
}

#[test]
fn git_ref_loader_rejects_unsafe_refs_and_diffs_historical_commit_without_checkout() {
    for bad in [
        "-n",
        "--upload-pack=x",
        "HEAD..main",
        "HEAD@{0}",
        "a b",
        "x:y",
        "",
    ] {
        assert!(
            validate_git_ref(bad).is_err(),
            "expected git ref '{bad}' to be rejected"
        );
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let run_git = |args: &[&str]| {
        let st = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .status()
            .unwrap();
        assert!(st.success(), "git {args:?} failed");
    };
    run_git(&["init", "-q"]);
    run_git(&["config", "user.name", "Test"]);
    run_git(&["config", "user.email", "test@example.com"]);
    fs::create_dir_all(root.join(".2brain")).unwrap();
    fs::write(root.join(".2brain/ignore"), "secret.md\n").unwrap();
    fs::write(root.join("secret.md"), "ignored secret note\n").unwrap();
    fs::write(root.join("source.md"), "source v1\n").unwrap();
    fs::write(root.join("derived.md"), "depends on [[source]]\n").unwrap();
    run_git(&["add", "."]);
    run_git(&["commit", "-q", "-m", "v1"]);

    // Commit v2 modifies source.md and adds extra.md; derived.md stays untouched.
    fs::write(root.join("source.md"), "source v2 updated\n").unwrap();
    fs::write(root.join("extra.md"), "links [[source]]\n").unwrap();
    run_git(&["add", "."]);
    run_git(&["commit", "-q", "-m", "v2"]);

    let (store, snap) = load_snapshot(root).unwrap();
    let app = tb_app::App::new(store, snap);
    let diff_json = app.diff_graphs("HEAD~1", None, None, 10).unwrap();
    let d = &diff_json["diff_graphs"];
    assert_eq!(d["added_nodes_count"], 1);
    assert_eq!(d["removed_nodes_count"], 0);
    assert_eq!(d["modified_nodes_count"], 1);
    assert_eq!(d["decay_candidates"][0]["locator"]["path"], "derived.md");

    // Unchanged HEAD -> WORKING_TREE must NOT report ignored `secret.md` as removed.
    let clean_diff = app.diff_graphs("HEAD", None, None, 10).unwrap();
    assert_eq!(clean_diff["diff_graphs"]["removed_nodes_count"], 0);
    assert_eq!(clean_diff["diff_graphs"]["added_nodes_count"], 0);
}

#[test]
fn ambiguous_conflicts_with_stem_surfaces_explicit_ambiguous_reference_warning() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("a")).unwrap();
    fs::create_dir_all(root.join("b")).unwrap();
    fs::write(
        root.join("a/decision.md"),
        "---\ntype: claim\npolarity: positive\n---\nPole A\n",
    )
    .unwrap();
    fs::write(
        root.join("b/decision.md"),
        "---\ntype: claim\npolarity: positive\n---\nPole B\n",
    )
    .unwrap();
    fs::write(
        root.join("counter.md"),
        "---\ntype: claim\npolarity: negative\nconflicts_with: decision\n---\nCounter\n",
    )
    .unwrap();

    let (store, snap) = load_snapshot(root).unwrap();
    let app = tb_app::App::new(store, snap);
    let audit = app.audit_contradictions(Some("2026-11-28"), 20).unwrap();
    let conflicts = audit["audit_contradictions"]["conflicts"]
        .as_array()
        .unwrap();
    assert!(
        conflicts.iter().any(|c| c["kind"] == "ambiguous_reference"),
        "expected explicit ambiguous_reference warning, got {conflicts:?}"
    );
}

#[test]
fn wave_a_structural_mutations_preview_reconcile_watch_and_deps_work_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("type")).unwrap();
    fs::write(
        root.join("type/draft.type.yaml"),
        "fields:\n  status:\n    type: string\n",
    )
    .unwrap();
    fs::write(
        root.join("target.md"),
        "---\ntype: draft\nstatus: current\n---\n\nImportant core paragraph.\n",
    )
    .unwrap();
    fs::write(root.join("caller.md"), "Refer to [[target]].\n").unwrap();

    let (store, snap) = load_snapshot(root).unwrap();
    let repo = snap.members.keys().next().unwrap().clone();
    let app = Arc::new(tb_app::App::new(store, snap));
    let target_loc = Locator::new(&repo, "target.md").unwrap();
    let caller_loc = Locator::new(&repo, "caller.md").unwrap();

    // 1. preview_mutation catches stale CAS and validates clean edit.
    let h0 = app.snapshot().files[&target_loc].short_hash.clone();
    let bad_preview = app
        .preview_mutation(
            json!({
                "op": "edit_file",
                "repo": repo,
                "path": "target.md",
                "expected_hash": "deadbeefdeadbeef",
                "old_str": "Important",
                "new_str": "Updated"
            })
            .as_object()
            .unwrap(),
        )
        .unwrap();
    assert_eq!(bad_preview["preview_mutation"]["would_succeed"], false);

    // 2. assign_block_id -> rename_block_id (rewriting inbound wikilink).
    app.assign_block_id(
        &target_loc,
        &h0,
        "fact-1",
        tb_app::BlockTarget::MatchText("Important"),
        None,
    )
    .unwrap();
    let h_caller = app.snapshot().files[&caller_loc].short_hash.clone();
    app.write_file(
        &caller_loc,
        &h_caller,
        "Refer to [[target#^fact-1|fact]].\n",
        None,
    )
    .unwrap();
    let h1 = app.snapshot().files[&target_loc].short_hash.clone();
    let rb = app
        .rename_block_id(&target_loc, &h1, "fact-1", "core-1", None)
        .unwrap();
    assert_eq!(
        rb.payload["rename_block_id"]["updated_references"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(
        app.snapshot().files[&caller_loc]
            .raw_text
            .contains("^core-1")
    );

    // 3. promote block into new note, then inline it back into caller.
    let h2 = app.snapshot().files[&target_loc].short_hash.clone();
    app.promote_block(
        &target_loc,
        &h2,
        tb_app::PromoteSource::BlockId("core-1"),
        "promoted.md",
        Some("draft"),
        None,
    )
    .unwrap();
    assert!(
        app.snapshot()
            .files
            .contains_key(&Locator::new(&repo, "promoted.md").unwrap())
    );
    let h3 = app.snapshot().files[&target_loc].short_hash.clone();
    app.inline_note(&target_loc, &h3, "promoted", None).unwrap();
    assert!(
        app.snapshot().files[&target_loc]
            .raw_text
            .contains("Important core paragraph.")
    );

    // 4. rename_type updates schema file + instance frontmatter.
    let rt = app.rename_type(&repo, "draft", "note", None).unwrap();
    assert!(
        !rt.payload["rename_type"]["updated_instances"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(
        app.snapshot()
            .registry
            .iter()
            .any(|t| t.repo == repo && t.name == "note")
    );
    assert!(
        !app.snapshot()
            .registry
            .iter()
            .any(|t| t.repo == repo && t.name == "draft")
    );

    // 5. batch + add_dep + remove_dep + reconcile + watch wakeup.
    let batch = app
        .batch_mutations(
            &[json!({
                "op": "create_file",
                "repo": repo,
                "path": "batched.md",
                "content": "hello batch\n"
            })],
            None,
        )
        .unwrap();
    assert_eq!(batch.payload["batch"]["completed"], 1);

    let added = app.mutate_dep(&repo, "shared-lib", true, None).unwrap();
    assert_eq!(added.payload["add_dep"]["changed"], true);
    let removed = app.mutate_dep(&repo, "shared-lib", false, None).unwrap();
    assert_eq!(removed.payload["remove_dep"]["changed"], true);

    let rec = app
        .reconcile(&Locator::new(&repo, "batched.md").unwrap(), None, None)
        .unwrap();
    assert_eq!(rec["reconcile"]["status"], "matched");

    let app_bg = Arc::clone(&app);
    let gen_before = app.generation().0;
    let waiter = std::thread::spawn(move || app_bg.watch(Some(gen_before), 3_000).unwrap());
    std::thread::sleep(std::time::Duration::from_millis(40));
    app.create_file(&Locator::new(&repo, "wake.md").unwrap(), "wake\n", None)
        .unwrap();
    let watch_res = waiter.join().unwrap();
    assert_eq!(watch_res["watch"]["changed"], true);
    assert!(watch_res["watch"]["generation"].as_u64().unwrap() > gen_before);
}

#[test]
fn multi_member_workspace_yaml_resolves_cross_repo_links_and_member_mutations() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("alpha")).unwrap();
    fs::create_dir_all(root.join("beta")).unwrap();
    fs::create_dir_all(root.join("gamma")).unwrap();
    fs::write(
            root.join("workspace.yaml"),
            "members:\n  - name: alpha\n    path: alpha\n    role: own\n  - name: beta\n    path: beta\n    role: dependency\n",
        )
        .unwrap();
    fs::write(
        root.join("alpha/a.md"),
        "Links across repo to [[b::beta]].\n",
    )
    .unwrap();
    fs::write(root.join("beta/b.md"), "Target in beta.\n").unwrap();
    fs::write(root.join("gamma/g.md"), "Note in gamma.\n").unwrap();

    let (store, snap) = load_snapshot(root).unwrap();
    assert_eq!(snap.members.len(), 2);
    assert_eq!(snap.graph.edge_count(), 1);
    let app = tb_app::App::new(store, snap);

    app.mutate_workspace_member(
        WorkspaceMemberAction::Add {
            name: "gamma".into(),
            path: "gamma".into(),
            role: "dependency".into(),
        },
        None,
    )
    .unwrap();
    assert_eq!(app.snapshot().members.len(), 3);
    assert!(
        app.snapshot()
            .files
            .contains_key(&Locator::new("gamma", "g.md").unwrap())
    );

    app.mutate_workspace_member(
        WorkspaceMemberAction::SetRole {
            name: "gamma".into(),
            role: "own".into(),
        },
        None,
    )
    .unwrap();
    assert_eq!(app.snapshot().members["gamma"].role, "own");

    app.mutate_workspace_member(
        WorkspaceMemberAction::Remove {
            name: "gamma".into(),
        },
        None,
    )
    .unwrap();
    assert_eq!(app.snapshot().members.len(), 2);

    // Post-load symlink swap of a member directory must fail closed with SymlinkEscape.
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("pwn.md"), "outside\n").unwrap();
    fs::remove_dir_all(root.join("beta")).unwrap();
    std::os::unix::fs::symlink(outside.path(), root.join("beta")).unwrap();
    let err = app
        .store()
        .read_exact(&Locator::new("beta", "pwn.md").unwrap())
        .unwrap_err();
    assert!(
        matches!(err, StoreError::SymlinkEscape(_)),
        "expected SymlinkEscape after member dir symlink swap, got {err:?}"
    );
}

#[test]
fn persistent_negative_memory_suppresses_dismissed_gap_across_restarts() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    // Two disconnected notes with rich shared rare technical vocabulary -> produces a structural gap.
    fs::write(
        root.join("alpha.md"),
        "Deterministic quasar telemetry calibration hypergraph lattice synchronization protocol.\n",
    )
    .unwrap();
    fs::write(
            root.join("beta.md"),
            "Deterministic quasar telemetry calibration hypergraph lattice synchronization benchmark.\n",
        )
        .unwrap();
    fs::write(
        root.join("other1.md"),
        "Unrelated cooking recipe banana bread.\n",
    )
    .unwrap();
    fs::write(
        root.join("other2.md"),
        "Unrelated gardening tomato soil compost.\n",
    )
    .unwrap();
    fs::write(
        root.join("other3.md"),
        "Unrelated sailing wind compass harbor.\n",
    )
    .unwrap();

    let (store1, snap1) = load_snapshot(root).unwrap();
    let app1 = tb_app::App::new(store1, snap1);
    let before = app1
        .detect_gaps(&std::collections::HashSet::new(), 10)
        .unwrap();
    let gaps_before = before["detect_gaps"]["gaps"].as_array().unwrap();
    assert!(
        !gaps_before.is_empty(),
        "expected at least one structural gap"
    );
    let qid = gaps_before[0]["question_id"].as_str().unwrap().to_owned();

    // Persist dismissal in Negative Memory.
    app1.record_decision(
        &qid,
        "question",
        "dismiss",
        "intentional separation",
        Some("tester"),
    )
    .unwrap();

    // Reload a completely fresh App instance (simulating daemon restart).
    let (store2, snap2) = load_snapshot(root).unwrap();
    let app2 = tb_app::App::new(store2, snap2);
    let after = app2
        .detect_gaps(&std::collections::HashSet::new(), 10)
        .unwrap();
    let gaps_after = after["detect_gaps"]["gaps"].as_array().unwrap();
    assert!(
        !gaps_after.iter().any(|g| g["question_id"] == qid),
        "dismissed question '{qid}' must stay suppressed across restart"
    );
    let listed = app2.list_decisions(Some("question")).unwrap();
    assert_eq!(listed["list_decisions"]["count"], 1);

    // Corrupted JSONL line must fail closed instead of silently restoring dismissed questions.
    let log_path = root.join(".2brain/engine/review-decisions.jsonl");
    let mut raw = fs::read(&log_path).unwrap();
    raw.extend_from_slice(b"{not valid json\n");
    fs::write(&log_path, raw).unwrap();
    assert!(app2.list_decisions(None).is_err());
    assert!(
        app2.record_decision("q_next", "question", "dismiss", "nope", None)
            .is_err()
    );
}

#[test]
fn incremental_refresh_matches_full_reload_across_create_edit_and_delete() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    fs::write(root.join("a.md"), "Alpha links [[b]].\n").unwrap();
    fs::write(root.join("b.md"), "Beta original.\n").unwrap();

    let (_, s1) = load_snapshot(&root).unwrap();
    assert_eq!(s1.files.len(), 2);
    assert_eq!(s1.graph.edge_count(), 1);

    // Create c.md and edit b.md -> incremental refresh must match fresh full scan.
    fs::write(root.join("c.md"), "Gamma links [[a]] and [[b]].\n").unwrap();
    fs::write(root.join("b.md"), "Beta edited unique_token_v2.\n").unwrap();
    let inc_add = refresh_snapshot_incremental(
        &root,
        &s1,
        &[root.join("c.md"), root.join("b.md")],
        Generation(2),
    )
    .unwrap();
    let full_add = load_snapshot_with_generation(&root, Generation(2)).unwrap();
    assert_eq!(inc_add.files.len(), full_add.files.len());
    assert_eq!(inc_add.graph.edge_count(), full_add.graph.edge_count());
    assert_eq!(
        inc_add
            .search
            .query("unique_token_v2", false, None, None, 5)
            .len(),
        full_add
            .search
            .query("unique_token_v2", false, None, None, 5)
            .len()
    );

    // Delete c.md -> incremental refresh removes node and edges cleanly.
    fs::remove_file(root.join("c.md")).unwrap();
    let inc_del =
        refresh_snapshot_incremental(&root, &inc_add, &[root.join("c.md")], Generation(3)).unwrap();
    let full_del = load_snapshot_with_generation(&root, Generation(3)).unwrap();
    assert_eq!(inc_del.files.len(), full_del.files.len());
    assert_eq!(inc_del.graph.edge_count(), full_del.graph.edge_count());

    // Confined symlink alias must also refresh when its target is edited.
    std::os::unix::fs::symlink(root.join("b.md"), root.join("alias.md")).unwrap();
    let s_sym = load_snapshot_with_generation(&root, Generation(4)).unwrap();
    assert!(!s_sym.indexed_symlinks.is_empty());
    fs::write(root.join("b.md"), "Beta v3_symlink_sync.\n").unwrap();
    let inc_sym =
        refresh_snapshot_incremental(&root, &s_sym, &[root.join("b.md")], Generation(5)).unwrap();
    let repo = inc_sym.members.keys().next().unwrap().clone();
    assert!(
        inc_sym.files[&Locator::new(&repo, "alias.md").unwrap()]
            .raw_text
            .contains("v3_symlink_sync"),
        "symlink alias must reflect target edit after incremental refresh"
    );
}

#[test]
fn repo_yaml_search_config_overrides_bm25_weights_and_freshness_policy() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join(".2brain")).unwrap();
    fs::write(
            root.join(".2brain/repo.yaml"),
            "name: custom\nsearch:\n  weights:\n    body: 1.0\n    description: 0.5\n    keywords: 5.0\n    search_questions: 2.0\n  freshness:\n    transient_half_life_days: 30\n    min_transient_time_factor: 0.2\n",
        )
        .unwrap();
    fs::write(
        root.join("desc-hit.md"),
        "---\ndescription: quorum consensus note\n---\n\nneutral body\n",
    )
    .unwrap();
    fs::write(
        root.join("kw-hit.md"),
        "---\ndescription: neutral note\nkeywords: [\"quorum consensus\"]\n---\n\nneutral body\n",
    )
    .unwrap();

    let (_, snap) = load_snapshot(root).expect("load workspace with search config");
    assert_eq!(snap.search.weights().keywords, 5.0);
    assert_eq!(snap.search.weights().description, 0.5);
    assert_eq!(
        snap.search.freshness_policy().transient_half_life_days,
        30.0
    );
    assert_eq!(
        snap.search.freshness_policy().min_transient_time_factor,
        0.2
    );

    let hits = snap.search.query("quorum consensus", false, None, None, 2);
    assert_eq!(hits.len(), 2);
    assert_eq!(
        hits[0].locator.path, "kw-hit.md",
        "custom keywords weight (5.0) must outrank description weight (0.5)"
    );
}

#[test]
fn update_repo_deps_preserves_search_config_and_comments() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join(".2brain")).unwrap();
    let initial = "# custom manifest\nname: main\ndescription: \"Main vault\"\nsearch:\n  weights:\n    keywords: 4.5\n  freshness:\n    transient_half_life_days: 45\n";
    fs::write(root.join(".2brain/repo.yaml"), initial).unwrap();
    fs::write(root.join("note.md"), "# Note\n").unwrap();

    let (store, _) = load_snapshot(root).unwrap();
    store.update_repo_deps("main", "lib-a", true).unwrap();
    let after_add = fs::read_to_string(root.join(".2brain/repo.yaml")).unwrap();
    assert!(
        after_add.contains("keywords: 4.5"),
        "add_dep must preserve search.weights"
    );
    assert!(
        after_add.contains("transient_half_life_days: 45"),
        "add_dep must preserve search.freshness"
    );
    assert!(after_add.contains("- name: lib-a"));

    store.update_repo_deps("main", "lib-a", false).unwrap();
    let after_rm = fs::read_to_string(root.join(".2brain/repo.yaml")).unwrap();
    assert!(
        after_rm.contains("keywords: 4.5"),
        "remove_dep must preserve search.weights"
    );
    assert!(!after_rm.contains("lib-a"));

    let (_, snap) = load_snapshot(root).unwrap();
    assert_eq!(snap.search.weights().keywords, 4.5);
    assert_eq!(
        snap.search.freshness_policy().transient_half_life_days,
        45.0
    );
}

#[test]
fn invalid_repo_search_config_emits_diagnostics_and_preserves_defaults() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join(".2brain")).unwrap();
    fs::write(
            root.join(".2brain/repo.yaml"),
            "name: bad\nsearch:\n  weights:\n    body: -1.0\n    description: .nan\n    keywords: \"inf\"\n    search_questions: 2.5\n  freshness:\n    transient_half_life_days: 0\n    min_transient_time_factor: 2.0\n",
        )
        .unwrap();
    fs::write(root.join("note.md"), "# Note\n").unwrap();

    let (_, snap) = load_snapshot(root).unwrap();
    let defaults = SearchWeights::default();
    assert_eq!(
        snap.search.weights().body,
        defaults.body,
        "negative weight must preserve default instead of coercing to 0.0"
    );
    assert_eq!(snap.search.weights().description, defaults.description);
    assert_eq!(snap.search.weights().keywords, defaults.keywords);
    assert_eq!(snap.search.weights().search_questions, 2.5);
    assert_eq!(
        snap.search.freshness_policy(),
        FreshnessPolicy::default(),
        "invalid freshness fields must preserve defaults"
    );
    let cfg_diags: Vec<_> = snap
        .diagnostics
        .iter()
        .filter(|d| d.code == "invalid-repo-config")
        .collect();
    assert!(
        cfg_diags.len() >= 5,
        "expected diagnostics for each invalid field, got: {cfg_diags:?}"
    );
}

#[test]
fn multi_member_workspace_reads_own_member_search_config() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let own_dir = root.join("own-vault");
    let dep_dir = root.join("dep-lib");
    fs::create_dir_all(own_dir.join(".2brain")).unwrap();
    fs::create_dir_all(dep_dir.join(".2brain")).unwrap();
    fs::write(
            root.join("workspace.yaml"),
            "members:\n  - name: own-vault\n    path: own-vault\n    role: own\n  - name: dep-lib\n    path: dep-lib\n    role: dependency\n",
        )
        .unwrap();
    fs::write(
            own_dir.join(".2brain/repo.yaml"),
            "name: own-vault\nsearch:\n  weights:\n    keywords: 6.0\n  freshness:\n    transient_half_life_days: 15\n",
        )
        .unwrap();
    fs::write(
        dep_dir.join(".2brain/repo.yaml"),
        "name: dep-lib\nsearch:\n  weights:\n    keywords: 99.0\n",
    )
    .unwrap();
    fs::write(own_dir.join("a.md"), "# Own\n").unwrap();
    fs::write(dep_dir.join("b.md"), "# Dep\n").unwrap();

    let (_, snap) = load_snapshot(root).unwrap();
    assert_eq!(
        snap.search.weights().keywords,
        6.0,
        "own member search config must be honored and dependency member ignored"
    );
    assert_eq!(
        snap.search.freshness_policy().transient_half_life_days,
        15.0
    );
}

#[test]
fn workspace_yaml_search_config_overrides_member_repo_yaml_and_survives_member_edits() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let own_dir = root.join("own-vault");
    let extra_dir = root.join("extra-lib");
    fs::create_dir_all(own_dir.join(".2brain")).unwrap();
    fs::create_dir_all(extra_dir.join(".2brain")).unwrap();
    fs::write(
            root.join("workspace.yaml"),
            "# workspace config\nmembers:\n  - name: own-vault\n    path: own-vault\n    role: own\nsearch:\n  weights:\n    keywords: 7.25\n  freshness:\n    transient_half_life_days: 20\n",
        )
        .unwrap();
    fs::write(
        own_dir.join(".2brain/repo.yaml"),
        "name: own-vault\nsearch:\n  weights:\n    keywords: 3.0\n",
    )
    .unwrap();
    fs::write(own_dir.join("a.md"), "# Own\n").unwrap();
    fs::write(extra_dir.join("b.md"), "# Extra\n").unwrap();

    let (store, snap) = load_snapshot(root).unwrap();
    assert_eq!(
        snap.search.weights().keywords,
        7.25,
        "workspace.yaml search config must take precedence over member repo.yaml"
    );
    assert_eq!(
        snap.search.freshness_policy().transient_half_life_days,
        20.0
    );

    store
        .update_workspace_member(WorkspaceMemberAction::Add {
            name: "extra-lib".to_owned(),
            path: "extra-lib".to_owned(),
            role: "dependency".to_owned(),
        })
        .unwrap();
    let ws_after = fs::read_to_string(root.join("workspace.yaml")).unwrap();
    assert!(ws_after.contains("# workspace config"));
    assert!(ws_after.contains("keywords: 7.25"));
    assert!(ws_after.contains("transient_half_life_days: 20"));

    let (_, snap2) = load_snapshot(root).unwrap();
    assert_eq!(snap2.search.weights().keywords, 7.25);
    assert_eq!(snap2.members.len(), 2);
}

#[test]
fn splice_yaml_handles_zero_indent_sequences_flow_and_doc_end_marker() {
    let zero_indent = "members:\n- name: a\n  path: a\n# keep search comment\nsearch:\n  weights:\n    keywords: 4.0\n...\n";
    let spliced = splice_yaml_top_level_section(
        zero_indent,
        "members",
        "members:\n  - name: a\n    path: a\n  - name: b\n    path: b\n",
    );
    validate_rendered_yaml_mapping("workspace.yaml", &spliced).unwrap();
    assert!(spliced.contains("# keep search comment"));
    assert!(spliced.contains("keywords: 4.0"));
    assert!(spliced.contains("- name: b"));
    assert!(!spliced.contains("\n- name: a"));

    let flow_seq = "members: [\n  {name: a, path: a}\n]\nsearch:\n  weights:\n    body: 2.0\n";
    let spliced_flow =
        splice_yaml_top_level_section(flow_seq, "members", "members:\n  - name: a\n    path: a\n");
    validate_rendered_yaml_mapping("workspace.yaml", &spliced_flow).unwrap();
    assert!(spliced_flow.contains("body: 2.0"));
    assert!(!spliced_flow.contains("\n]\n"));

    let doc_end = "name: v\nsearch:\n  weights:\n    body: 1.5\n...\n";
    let with_deps = splice_repo_yaml_deps(Some(doc_end), "v", &["dep-x".to_owned()]);
    validate_rendered_yaml_mapping(".2brain/repo.yaml", &with_deps).unwrap();
    let deps_pos = with_deps.find("deps:").unwrap();
    let end_pos = with_deps.find("...").unwrap();
    assert!(
        deps_pos < end_pos,
        "inserted deps must precede `...` marker"
    );
}

#[test]
fn malformed_workspace_yaml_emits_error_and_validates_member_repo_yaml_under_ws_search() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("workspace.yaml"), "members: [\nunclosed").unwrap();
    fs::write(root.join("secret.md"), "# Secret\n").unwrap();

    let (_, snap) = load_snapshot(root).unwrap();
    assert!(
        snap.files.is_empty(),
        "malformed workspace.yaml must not silently fall back to scanning root as primary"
    );
    assert!(
        snap.diagnostics.iter().any(|d| d.path == "workspace.yaml"
            && d.code == "invalid-workspace-manifest"
            && d.severity == Severity::Error),
        "expected error diagnostic for malformed workspace.yaml, got: {:?}",
        snap.diagnostics
    );

    // Even when workspace.yaml provides `search:`, an escaping symlink in a member's
    // `.2brain/repo.yaml` must still be caught fail-closed.
    let dir2 = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let outside_file = outside.path().join("leak.yaml");
    fs::write(&outside_file, "name: leak\n").unwrap();
    let root2 = dir2.path();
    let own = root2.join("own");
    fs::create_dir_all(own.join(".2brain")).unwrap();
    fs::write(
            root2.join("workspace.yaml"),
            "members:\n  - name: own\n    path: own\n    role: own\nsearch:\n  weights:\n    keywords: 5.0\n",
        )
        .unwrap();
    std::os::unix::fs::symlink(&outside_file, own.join(".2brain/repo.yaml")).unwrap();
    let err = load_snapshot(root2).expect_err("escaping member repo.yaml must fail closed");
    assert!(matches!(err, FsError::SymlinkEscape(_)), "got: {err:?}");
}

#[test]
fn commit_ingest_batch_handles_1200_notes_with_o1_fds_and_nul_pathspecs_and_rolls_back() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join(".2brain")).unwrap();
    fs::write(root.join(".2brain/repo.yaml"), "name: vault\n").unwrap();
    for args in [
        vec!["init", "-q"],
        vec!["config", "user.email", "test@2brain.local"],
        vec!["config", "user.name", "Test"],
        vec!["add", "."],
        vec!["commit", "-q", "-m", "init"],
    ] {
        let st = Command::new("git")
            .current_dir(root)
            .args(&args)
            .status()
            .unwrap();
        assert!(st.success(), "git {args:?} failed");
    }

    let (store, _) = load_snapshot(root).unwrap();

    // 1. Commit 1,200 notes across 12 subdirectories (> default RLIMIT_NOFILE=1024 and > 256 pathspec threshold).
    let mut items = Vec::with_capacity(1200);
    for i in 0..1200usize {
        let sub = format!("dir-{:02}", i % 12);
        let rel = format!("{sub}/note-{i:04}.md");
        items.push(IngestWriteOp {
            locator: Locator::new("vault", &rel).unwrap(),
            content: format!("---\ndescription: Batch note {i}\n---\n\nBody {i}.\n"),
            expected_hash: None,
        });
    }
    let receipts = store
        .commit_ingest_batch("vault", &items, "batch 1200 notes")
        .expect("1200-note batch must succeed without EMFILE or ARG_MAX");
    assert_eq!(receipts.len(), 1200);
    assert!(receipts[0].commit.is_some());
    assert!(root.join("dir-11/note-1199.md").is_file());

    // 2. Refresh 1,100 existing notes cleanly in one atomic commit (exercises prior-byte tracking + NUL pathspecs).
    let refresh_items: Vec<IngestWriteOp> = items[..1100]
        .iter()
        .zip(receipts[..1100].iter())
        .map(|(op, rec)| IngestWriteOp {
            locator: op.locator.clone(),
            content: format!("{}updated\n", op.content),
            expected_hash: Some(rec.sha256.clone()),
        })
        .collect();
    let refresh_receipts = store
        .commit_ingest_batch("vault", &refresh_items, "refresh 1100 notes")
        .expect("1100-note refresh batch must succeed");
    assert_eq!(refresh_receipts.len(), 1100);
    assert!(
        fs::read_to_string(root.join("dir-00/note-0000.md"))
            .unwrap()
            .contains("updated")
    );

    // 3. Rollback on duplicate target inside a batch restores earlier written files with O(1) FDs.
    let rollback_target = Locator::new("vault", "dir-00/note-0000.md").unwrap();
    let before_bytes = fs::read(root.join("dir-00/note-0000.md")).unwrap();
    let failing_batch = vec![
        IngestWriteOp {
            locator: rollback_target,
            content: "temporary overwrite that must roll back\n".to_owned(),
            expected_hash: Some(refresh_receipts[0].sha256.clone()),
        },
        IngestWriteOp {
            locator: Locator::new("vault", "dir-00/brand-new-temp.md").unwrap(),
            content: "brand new file that must be unlinked on rollback\n".to_owned(),
            expected_hash: None,
        },
        // Duplicate create of the same brand-new path triggers AlreadyExists during Phase 2.
        IngestWriteOp {
            locator: Locator::new("vault", "dir-00/brand-new-temp.md").unwrap(),
            content: "duplicate\n".to_owned(),
            expected_hash: None,
        },
    ];
    let err = store
        .commit_ingest_batch("vault", &failing_batch, "should rollback")
        .expect_err("duplicate create must fail and roll back");
    assert!(matches!(err, StoreError::AlreadyExists(_)), "got: {err:?}");
    assert_eq!(
        fs::read(root.join("dir-00/note-0000.md")).unwrap(),
        before_bytes,
        "modified file must be restored byte-for-byte on rollback"
    );
    assert!(
        !root.join("dir-00/brand-new-temp.md").exists(),
        "newly created file must be unlinked on rollback"
    );

    // 4. B2 regression: >64 KiB NUL pathspec payload with early git failure (`.git/index.lock`)
    //    must NOT deadlock, must reap child, and must surface git's real stderr (not BrokenPipe).
    let long_paths: Vec<String> = (0..1800usize)
        .map(|i| format!("subdir-with-long-name-for-pipe-stress/note-item-{i:05}.md"))
        .collect();
    let total_bytes: usize = long_paths.iter().map(|s| s.len() + 1).sum();
    assert!(
        total_bytes > 80 * 1024,
        "expected >64 KiB payload to exceed Linux pipe buffer, got {total_bytes}"
    );
    let long_refs: Vec<&str> = long_paths.iter().map(String::as_str).collect();
    let index_lock = root.join(".git/index.lock");
    fs::write(&index_lock, b"locked").unwrap();
    let err = git_commit_paths(root, &long_refs, "should surface index.lock stderr")
        .expect_err("index.lock must fail git add");
    fs::remove_file(&index_lock).unwrap();
    let msg = err.to_string();
    assert!(
        msg.contains("index.lock") || msg.contains("git add failed"),
        "expected real git stderr on early >64 KiB exit, got: {msg}"
    );
    assert!(
        !msg.contains("Broken pipe"),
        "must surface git stderr instead of BrokenPipe, got: {msg}"
    );

    // 5. NB1 regression: `rollback_applied_batch` rejects symlinked leaf even when `prior == None`.
    let outside = tempfile::tempdir().unwrap();
    let outside_file = outside.path().join("outside.md");
    fs::write(&outside_file, "outside").unwrap();
    let tampered = root.join("dir-00/tampered-link.md");
    std::os::unix::fs::symlink(&outside_file, &tampered).unwrap();
    let root_fd = rustix::fs::open(
        root,
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::DIRECTORY | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    )
    .unwrap();
    let rb_err = rollback_applied_batch(
        std::os::fd::AsFd::as_fd(&root_fd),
        vec![("dir-00/tampered-link.md".to_owned(), None)],
        StoreError::Io("simulated git failure".to_owned()),
    );
    assert!(
        matches!(rb_err, StoreError::PostEffectFailure(_)),
        "expected PostEffectFailure on symlinked rollback leaf, got: {rb_err:?}"
    );
}

#[test]
fn t7_search_config_stemming_synonyms_precedence_diagnostics_git_ref_compaction_and_deps_splice() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join(".2brain")).unwrap();
    fs::write(
            root.join(".2brain/repo.yaml"),
            "name: vault\ndeps:\n  - core\nsearch:\n  stemming: false\n  synonym_weight: 0.40\n  synonyms:\n    - [\"песочница\", \"sandbox\"]\n",
        )
        .unwrap();
    fs::write(
            root.join("sandbox.md"),
            "---\ntype: note\ndescription: \"Agent sandbox\"\n---\n\n# Sandbox\n\nIsolated sandbox guide.\n",
        )
        .unwrap();

    // 1. P2 (.2brain/repo.yaml) loads stemming=false, synonym_weight=0.40, and synonyms.
    let (store, snap_repo) = load_snapshot(root).unwrap();
    assert!(!snap_repo.search.stemming());
    assert!((snap_repo.search.synonyms().weight() - 0.40).abs() < 1e-12);
    assert_eq!(snap_repo.search.synonyms().len(), 1);
    let syn_hits = snap_repo.search.query("песочница", false, None, None, 5);
    assert_eq!(syn_hits.len(), 1);

    // 2. Git commit + `update_repo_deps` preserves `search.stemming`, `search.synonym_weight`, and `search.synonyms`.
    let git_ok = |args: &[&str]| {
        let st = Command::new("git")
            .args(args)
            .current_dir(root)
            .status()
            .expect("git");
        assert!(st.success(), "git {args:?} failed");
    };
    git_ok(&["init", "-q"]);
    git_ok(&["config", "user.email", "test@example.com"]);
    git_ok(&["config", "user.name", "Test"]);
    git_ok(&["add", "."]);
    git_ok(&["commit", "-q", "-m", "init"]);

    store.update_repo_deps("vault", "extra", true).unwrap();
    let updated_manifest = fs::read_to_string(root.join(".2brain/repo.yaml")).unwrap();
    assert!(updated_manifest.contains("stemming: false"));
    assert!(updated_manifest.contains("synonym_weight: 0.40"));
    assert!(updated_manifest.contains("песочница"));

    // 3. `load_snapshot_at_git_ref` preserves SearchConfig.
    let git_snap = load_snapshot_at_git_ref(root, "HEAD").unwrap();
    assert!(!git_snap.search.stemming());
    assert!((git_snap.search.synonyms().weight() - 0.40).abs() < 1e-12);
    assert_eq!(git_snap.search.synonyms().len(), 1);

    // 4. Compaction rebuild in `refresh_snapshot_incremental` preserves SearchConfig.
    // Delete in <= 16-file chunks so `refresh_snapshot_incremental` stays on the incremental
    // path (instead of `changed_paths.len() > 16` full reload) and genuinely enters
    // `search.needs_compaction()` (NB2).
    let mut bulk_paths = Vec::new();
    for i in 0..70 {
        let p = root.join(format!("temp-{i:03}.md"));
        fs::write(&p, format!("# Temp {i}\n\nfiller body {i}\n")).unwrap();
        bulk_paths.push(p);
    }
    let (_, mut snap_cur) = load_snapshot(root).unwrap();
    assert_eq!(snap_cur.search.synonyms().len(), 1);
    for (chunk_idx, chunk) in bulk_paths.chunks(14).enumerate() {
        for p in chunk {
            fs::remove_file(p).unwrap();
        }
        snap_cur = refresh_snapshot_incremental(
            root,
            &snap_cur,
            chunk,
            Generation((chunk_idx as u64) + 2),
        )
        .unwrap();
    }
    assert!(
        !snap_cur.search.needs_compaction(),
        "compaction must have reclaimed deleted tombstones"
    );
    assert!(!snap_cur.search.stemming());
    assert!((snap_cur.search.synonyms().weight() - 0.40).abs() < 1e-12);
    assert_eq!(snap_cur.search.synonyms().len(), 1);

    // 5. P1 (`workspace.yaml`) overrides P2 (`.2brain/repo.yaml`) and emits Rule #24 diagnostics
    //    on invalid stemming, bad synonym_weight, SEM-48 negation group, and non-string items.
    fs::write(
            root.join("workspace.yaml"),
            "members:\n  - name: vault\n    path: .\n    role: own\nsearch:\n  stemming: \"not-a-bool\"\n  synonym_weight: 2.5\n  synonyms:\n    - [\"allow\", \"not allow\"]\n    - [\"valid_a\", \"valid_b\"]\n    - [123, \"bad\"]\n",
        )
        .unwrap();
    let (_, snap_ws) = load_snapshot(root).unwrap();
    assert!(
        snap_ws.search.stemming(),
        "invalid bool falls back to default true"
    );
    assert!(
        (snap_ws.search.synonyms().weight() - DEFAULT_SYNONYM_WEIGHT).abs() < 1e-12,
        "invalid weight falls back to default"
    );
    assert_eq!(
        snap_ws.search.synonyms().len(),
        1,
        "valid group kept while invalid groups emitted diagnostics"
    );
    let cfg_diags: Vec<&str> = snap_ws
        .diagnostics
        .iter()
        .filter(|d| d.code == "invalid-repo-config")
        .map(|d| d.message.as_str())
        .collect();
    assert!(
        cfg_diags.iter().any(|m| m.contains("search.stemming")),
        "missing stemming diag: {cfg_diags:?}"
    );
    assert!(
        cfg_diags
            .iter()
            .any(|m| m.contains("search.synonym_weight")),
        "missing synonym_weight diag: {cfg_diags:?}"
    );
    assert!(
        cfg_diags.iter().any(|m| m.contains("SEM-48")),
        "missing SEM-48 diag: {cfg_diags:?}"
    );
    assert!(
        cfg_diags.iter().any(|m| m.contains("non-string")),
        "missing non-string diag: {cfg_diags:?}"
    );
}

#[test]
fn t4_search_weights_title_precedence_diagnostics_compaction_and_deps_splice() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join(".2brain")).unwrap();
    fs::write(
        root.join(".2brain/repo.yaml"),
        "name: vault\nrole: primary\ndeps: []\nsearch:\n  weights:\n    title: 1.25\n",
    )
    .unwrap();
    fs::write(
            root.join("rust-memory-kernel.md"),
            "---\ndescription: Заметка о памяти\n---\n\nТолько русский текст без английских терминов.\n",
        )
        .unwrap();

    // 1. P2 `.2brain/repo.yaml` loads `search.weights.title: 1.25` and recalls slug-only note.
    let (store, snap_p2) = load_snapshot(root).unwrap();
    assert!((snap_p2.search.weights().title - 1.25).abs() < 1e-12);
    let hits = snap_p2.search.query("memory kernel", false, None, None, 5);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].locator.path, "rust-memory-kernel.md");

    // 2. `update_repo_deps` preserves `search.weights.title` verbatim.
    store
        .update_repo_deps("vault", "shared-types", true)
        .unwrap();
    let repo_yaml_after = fs::read_to_string(root.join(".2brain/repo.yaml")).unwrap();
    assert!(
        repo_yaml_after.contains("title: 1.25"),
        "update_repo_deps dropped search.weights.title:\n{repo_yaml_after}"
    );

    // 3. Incremental refresh + compaction preserves `search.weights.title`.
    let mut temp_paths = Vec::new();
    for i in 0..70 {
        let p = root.join(format!("ephemeral-{i:03}.md"));
        fs::write(&p, format!("# Ephemeral {i}\n\nfiller body {i}\n")).unwrap();
        temp_paths.push(p);
    }
    let (_, mut snap_cur) = load_snapshot(root).unwrap();
    assert!((snap_cur.search.weights().title - 1.25).abs() < 1e-12);
    for (chunk_idx, chunk) in temp_paths.chunks(14).enumerate() {
        for p in chunk {
            fs::remove_file(p).unwrap();
        }
        snap_cur = refresh_snapshot_incremental(
            root,
            &snap_cur,
            chunk,
            Generation((chunk_idx as u64) + 2),
        )
        .unwrap();
    }
    assert!(!snap_cur.search.needs_compaction());
    assert!((snap_cur.search.weights().title - 1.25).abs() < 1e-12);
    let hits_after = snap_cur.search.query("memory kernel", false, None, None, 5);
    assert_eq!(hits_after.len(), 1);
    assert_eq!(hits_after[0].locator.path, "rust-memory-kernel.md");

    // 4. P1 `workspace.yaml` overrides P2 `.2brain/repo.yaml`.
    fs::write(
            root.join("workspace.yaml"),
            "members:\n  - name: vault\n    path: .\n    role: own\nsearch:\n  weights:\n    title: 1.5\n",
        )
        .unwrap();
    let (_, snap_p1) = load_snapshot(root).unwrap();
    assert!((snap_p1.search.weights().title - 1.5).abs() < 1e-12);

    // 5. Rule #24 diagnostics on invalid `search.weights.title` (`-1.0`, `.nan`, `"inf"`).
    for bad_val in ["-1.0", ".nan", "\"inf\""] {
        fs::write(
                root.join("workspace.yaml"),
                format!(
                    "members:\n  - name: vault\n    path: .\n    role: own\nsearch:\n  weights:\n    title: {bad_val}\n"
                ),
            )
            .unwrap();
        let (_, snap_bad) = load_snapshot(root).unwrap();
        assert_eq!(
            snap_bad.search.weights().title,
            0.0,
            "invalid title '{bad_val}' must keep default 0.0"
        );
        assert!(
            snap_bad
                .diagnostics
                .iter()
                .any(|d| d.code == "invalid-repo-config"
                    && d.message.contains("search.weights.title")),
            "expected invalid-repo-config diagnostic for '{bad_val}': {:?}",
            snap_bad.diagnostics
        );
    }
}

#[test]
fn t8_single_pass_check_with_descriptions_parity_and_escaping_symlink_fail_closed() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("ws");
    fs::create_dir_all(root.join(".2brain")).unwrap();
    fs::write(
        root.join(".2brain/repo.yaml"),
        "name: vault\nrole: primary\ndeps: []\n",
    )
    .unwrap();
    fs::write(
            root.join("good.md"),
            "---\ndescription: Alpha caching policy for retry backoff.\n---\n\n# Good\n\nAlpha caching policy for retry backoff.\n",
        )
        .unwrap();
    fs::write(
        root.join("missing.md"),
        "# Missing\n\nNo frontmatter description.\n",
    )
    .unwrap();
    fs::write(
        root.join("weak.md"),
        "---\ndescription: TODO\n---\n\n# Weak\n\nBody content here.\n",
    )
    .unwrap();
    fs::write(
            root.join("stale.md"),
            "---\ndescription: Quantum submarine propulsion telemetry handbook.\n---\n\n# Stale\n\nBaking sourdough bread recipes with flour and water.\n",
        )
        .unwrap();

    let (summary, single_pass_desc) = check_workspace_with_descriptions(&root, 10).unwrap();
    let summary_plain = check_workspace(&root).unwrap();
    assert_eq!(summary.markdown_files, summary_plain.markdown_files);
    assert_eq!(summary.markdown_files, 4);

    let (_, snap) = load_snapshot(&root).unwrap();
    let snap_desc = tb_app::ingest::audit_descriptions(&snap, None, 10);
    assert_eq!(
        single_pass_desc, snap_desc,
        "single-pass description audit must match snapshot audit_descriptions exactly"
    );
    assert_eq!(single_pass_desc.summary.total, 4);
    assert_eq!(single_pass_desc.summary.ok, 1);
    assert_eq!(single_pass_desc.summary.missing, 1);
    assert_eq!(single_pass_desc.summary.weak, 1);
    assert_eq!(single_pass_desc.summary.stale, 1);
    assert_eq!(single_pass_desc.findings.len(), 3);

    // Escaping `.2brain/repo.yaml` symlink must fail closed with SymlinkEscape.
    let outside = dir.path().join("outside-repo.yaml");
    fs::write(&outside, "name: escaped\nrole: primary\ndeps: []\n").unwrap();
    fs::remove_file(root.join(".2brain/repo.yaml")).unwrap();
    symlink(&outside, root.join(".2brain/repo.yaml")).unwrap();
    let err = check_workspace_with_descriptions(&root, 10).unwrap_err();
    assert!(
        matches!(err, FsError::SymlinkEscape(_)),
        "expected SymlinkEscape for escaping .2brain/repo.yaml, got {err:?}"
    );
}

#[test]
fn t4_fs_review_decisions_keep_separate_and_legacy_jsonl_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    fs::write(
        root.join("alpha.md"),
        "Alpha distributed consensus quorum.\n",
    )
    .unwrap();
    fs::write(root.join("beta.md"), "Beta distributed consensus quorum.\n").unwrap();

    // Seed legacy JSONL line without `wording_revision`.
    let log_dir = root.join(".2brain/engine");
    fs::create_dir_all(&log_dir).unwrap();
    let log_path = log_dir.join("review-decisions.jsonl");
    fs::write(
            &log_path,
            "{\"id\":\"q_legacy\",\"target_kind\":\"question\",\"decision\":\"dismiss\",\"rationale\":\"old\",\"decided_at\":\"unix:1\",\"principal\":null}\n",
        )
        .unwrap();

    let (store, snap) = load_snapshot(&root).unwrap();
    let app = tb_app::App::new(store, snap);
    app.record_decision_full(
        "q_keep_sep",
        "question",
        "keep_separate",
        "Distinct concepts",
        Some("architect"),
        None,
        Some(4),
    )
    .expect("record keep_separate with wording_revision");

    let (store2, snap2) = load_snapshot(&root).unwrap();
    let app2 = tb_app::App::new(store2, snap2);
    let listed = app2.list_decisions(Some("question")).unwrap();
    let decs = listed["list_decisions"]["decisions"].as_array().unwrap();
    assert_eq!(decs.len(), 2);
    let legacy = decs.iter().find(|d| d["id"] == "q_legacy").unwrap();
    assert!(legacy.get("wording_revision").is_none());
    let ks = decs.iter().find(|d| d["id"] == "q_keep_sep").unwrap();
    assert_eq!(ks["decision"], "keep_separate");
    assert_eq!(ks["wording_revision"], 4);
}

#[test]
fn w38_t1_incremental_refresh_shares_untouched_arcs_and_matches_cold_load() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    fs::create_dir_all(root.join("type")).unwrap();
    fs::write(
        root.join("type/note.type.yaml"),
        "fields:\n  description: String\n",
    )
    .unwrap();
    fs::write(
        root.join("a.md"),
        "---\ntype: note\ndescription: Alpha note\n---\n# Alpha\nSee [[b]].\n",
    )
    .unwrap();
    fs::write(
        root.join("b.md"),
        "---\ntype: note\ndescription: Beta note\n---\n# Beta\nOriginal beta quorum text.\n",
    )
    .unwrap();
    fs::write(
        root.join("c.md"),
        "---\ntype: note\ndescription: Gamma note\n---\n# Gamma\nGamma storage engine.\n",
    )
    .unwrap();
    fs::write(
        root.join("d.md"),
        "---\ntype: note\ndescription: Delta note\n---\n# Delta\nLinks [[a]] and [[c]].\n",
    )
    .unwrap();

    let (_, snap1) = load_snapshot(&root).unwrap();
    let repo = snap1.members.keys().next().unwrap().clone();
    let loc_a = Locator::new(&repo, "a.md").unwrap();
    let loc_b = Locator::new(&repo, "b.md").unwrap();
    let loc_c = Locator::new(&repo, "c.md").unwrap();
    let loc_d = Locator::new(&repo, "d.md").unwrap();

    fs::write(
            root.join("b.md"),
            "---\ntype: note\ndescription: Beta updated\n---\n# Beta\nUpdated beta phoenix text linking [[c]].\n",
        )
        .unwrap();

    let snap2 = refresh_snapshot_incremental(&root, &snap1, &[root.join("b.md")], Generation(2))
        .expect("incremental refresh");
    let cold = load_snapshot_with_generation(&root, Generation(2)).expect("cold reload");

    assert!(Arc::ptr_eq(&snap1.registry, &snap2.registry));
    assert!(Arc::ptr_eq(&snap1.members, &snap2.members));
    assert!(Arc::ptr_eq(&snap1.files[&loc_a], &snap2.files[&loc_a]));
    assert!(Arc::ptr_eq(&snap1.files[&loc_c], &snap2.files[&loc_c]));
    assert!(Arc::ptr_eq(&snap1.files[&loc_d], &snap2.files[&loc_d]));
    assert!(
        !Arc::ptr_eq(&snap1.files[&loc_b], &snap2.files[&loc_b]),
        "mutated note must allocate a fresh Arc<IndexedFile>"
    );

    // Exact parity with full cold reload on files, graph, search, and diagnostics.
    assert_eq!(snap2.files.len(), cold.files.len());
    for (loc, f_inc) in &snap2.files {
        let f_cold = &cold.files[loc];
        assert_eq!(f_inc.sha256, f_cold.sha256);
        assert_eq!(f_inc.raw_text, f_cold.raw_text);
    }
    assert_eq!(snap2.graph.shape(), cold.graph.shape());
    assert_eq!(
        snap2.search.query("phoenix", false, None, None, 10),
        cold.search.query("phoenix", false, None, None, 10)
    );
    assert_eq!(
        snap2.search.query("quorum", false, None, None, 10),
        cold.search.query("quorum", false, None, None, 10)
    );
    assert_eq!(
        snap2.search.query("storage", false, None, None, 10),
        cold.search.query("storage", false, None, None, 10)
    );
    assert_eq!(snap2.diagnostics.len(), cold.diagnostics.len());
}

#[test]
fn w38_t2_incremental_refresh_content_unchanged_short_circuits_all_arcs() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    fs::write(root.join("a.md"), "# Alpha\nStable content.\n").unwrap();
    fs::write(root.join("b.md"), "# Beta\nMore stable content.\n").unwrap();

    let (_, snap1) = load_snapshot(&root).unwrap();
    let snap2 = refresh_snapshot_incremental(&root, &snap1, &[root.join("a.md")], Generation(2))
        .expect("unchanged incremental refresh");

    assert_eq!(snap2.generation, Generation(2));
    assert!(Arc::ptr_eq(&snap1.members, &snap2.members));
    assert!(Arc::ptr_eq(&snap1.registry, &snap2.registry));
    assert!(Arc::ptr_eq(&snap1.graph, &snap2.graph));
    assert!(Arc::ptr_eq(&snap1.search, &snap2.search));
    assert!(Arc::ptr_eq(&snap1.diagnostics, &snap2.diagnostics));
    for (loc, f1) in &snap1.files {
        assert!(
            Arc::ptr_eq(f1, &snap2.files[loc]),
            "unchanged refresh must share Arc<IndexedFile> for {loc:?}"
        );
    }
}

#[test]
fn w38_t4_app_mutations_use_incremental_reload_and_share_untouched_files() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    fs::write(root.join("keep.md"), "# Keep\nUntouched baseline anchor.\n").unwrap();
    fs::write(root.join("target.md"), "# Target\nInitial target body.\n").unwrap();
    fs::write(root.join("old.md"), "# Old\nNote to be renamed.\n").unwrap();

    let (store, snap0) = load_snapshot(&root).unwrap();
    let repo = snap0.members.keys().next().unwrap().clone();
    let loc_keep = Locator::new(&repo, "keep.md").unwrap();
    let loc_target = Locator::new(&repo, "target.md").unwrap();
    let loc_created = Locator::new(&repo, "created.md").unwrap();
    let loc_old = Locator::new(&repo, "old.md").unwrap();
    let loc_renamed = Locator::new(&repo, "renamed.md").unwrap();

    let app = tb_app::App::new(store, snap0);
    let baseline_keep = Arc::clone(&app.snapshot().files[&loc_keep]);
    let baseline_reg = Arc::clone(&app.snapshot().registry);

    // 1. create_file -> shares keep.md & registry, emits post_write_diagnostics for broken link.
    let created = app
        .create_file(
            &loc_created,
            "# Created\nSee [[nonexistent-target]] and [[keep]].\n",
            None,
        )
        .expect("create_file");
    assert!(
        created.payload["post_write_diagnostics_total"]
            .as_u64()
            .unwrap_or(0)
            >= 1
    );
    assert!(Arc::ptr_eq(
        &baseline_keep,
        &app.snapshot().files[&loc_keep]
    ));
    assert!(Arc::ptr_eq(&baseline_reg, &app.snapshot().registry));

    // 2. edit_file -> shares keep.md & updates search index.
    let h1 = app.snapshot().files[&loc_target].short_hash.clone();
    app.edit_file(
        &loc_target,
        &h1,
        "Initial target body.",
        "Edited zephyr body.",
        None,
    )
    .expect("edit_file");
    assert!(Arc::ptr_eq(
        &baseline_keep,
        &app.snapshot().files[&loc_keep]
    ));
    assert_eq!(
        app.snapshot()
            .search
            .query("zephyr", false, None, None, 5)
            .len(),
        1
    );

    // 3. write_file -> shares keep.md.
    let h2 = app.snapshot().files[&loc_target].short_hash.clone();
    app.write_file(
        &loc_target,
        &h2,
        "# Target\nRewritten nebula body linking [[keep]].\n",
        None,
    )
    .expect("write_file");
    assert!(Arc::ptr_eq(
        &baseline_keep,
        &app.snapshot().files[&loc_keep]
    ));

    // 4. rename_file -> shares keep.md & moves old.md -> renamed.md.
    let h_old = app.snapshot().files[&loc_old].short_hash.clone();
    app.rename_file(&loc_old, &loc_renamed, &h_old, None)
        .expect("rename_file");
    assert!(Arc::ptr_eq(
        &baseline_keep,
        &app.snapshot().files[&loc_keep]
    ));
    assert!(!app.snapshot().files.contains_key(&loc_old));
    assert!(app.snapshot().files.contains_key(&loc_renamed));

    // 5. delete_file -> shares keep.md & removes created.md.
    let h_created = app.snapshot().files[&loc_created].short_hash.clone();
    app.delete_file(&loc_created, &h_created, None)
        .expect("delete_file");
    assert!(Arc::ptr_eq(
        &baseline_keep,
        &app.snapshot().files[&loc_keep]
    ));
    assert!(!app.snapshot().files.contains_key(&loc_created));

    // 6. Final state matches full cold reload identically.
    let live = app.snapshot();
    let cold = load_snapshot_with_generation(&root, live.generation).unwrap();
    assert_eq!(live.files.len(), cold.files.len());
    assert_eq!(live.graph.shape(), cold.graph.shape());
    assert_eq!(
        live.search.query("nebula", false, None, None, 10),
        cold.search.query("nebula", false, None, None, 10)
    );
    assert_eq!(
        live.search.query("zephyr", false, None, None, 10),
        cold.search.query("zephyr", false, None, None, 10)
    );
}

#[test]
fn w38_b1_concurrent_incremental_refresh_serialized_no_lost_updates() {
    use std::sync::Barrier;

    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    fs::write(root.join("keep.md"), "# Keep\nUntouched anchor note.\n").unwrap();
    fs::write(root.join("a.md"), "# A\nInitial alpha v0.\n").unwrap();
    fs::write(root.join("b.md"), "# B\nInitial beta v0.\n").unwrap();

    let (store, snap0) = load_snapshot(&root).unwrap();
    let repo = snap0.members.keys().next().unwrap().clone();
    let loc_keep = Locator::new(&repo, "keep.md").unwrap();
    let loc_a = Locator::new(&repo, "a.md").unwrap();
    let loc_b = Locator::new(&repo, "b.md").unwrap();

    let app = Arc::new(tb_app::App::new(store, snap0));
    let baseline_keep = Arc::clone(&app.snapshot().files[&loc_keep]);

    // 1. Concurrent `refresh_snapshot_serialized` on distinct files from two threads:
    //    generations must stay strictly monotonic and neither thread may revert the other.
    let barrier = Arc::new(Barrier::new(2));
    let app_a = Arc::clone(&app);
    let root_a = root.clone();
    let bar_a = Arc::clone(&barrier);
    let t_a = std::thread::spawn(move || {
        for iter in 1..=4usize {
            bar_a.wait();
            fs::write(
                root_a.join("a.md"),
                format!("# A\nAlpha token alphazephyr{iter}.\n"),
            )
            .unwrap();
            let (prev, fresh) = app_a
                .refresh_snapshot_serialized(|p, next_gen| {
                    refresh_snapshot_incremental(&root_a, p, &[root_a.join("a.md")], next_gen)
                })
                .expect("serialized refresh A");
            assert!(fresh.generation.0 > prev.generation.0);
        }
    });

    let app_b = Arc::clone(&app);
    let root_b = root;
    let bar_b = Arc::clone(&barrier);
    let t_b = std::thread::spawn(move || {
        for iter in 1..=4usize {
            bar_b.wait();
            fs::write(
                root_b.join("b.md"),
                format!("# B\nBeta token betaphoenix{iter}.\n"),
            )
            .unwrap();
            let (prev, fresh) = app_b
                .refresh_snapshot_serialized(|p, next_gen| {
                    refresh_snapshot_incremental(&root_b, p, &[root_b.join("b.md")], next_gen)
                })
                .expect("serialized refresh B");
            assert!(fresh.generation.0 > prev.generation.0);
        }
    });

    t_a.join().unwrap();
    t_b.join().unwrap();

    let snap_mid = app.snapshot();
    assert_eq!(snap_mid.generation, Generation(9));
    assert!(snap_mid.files[&loc_a].raw_text.contains("alphazephyr4"));
    assert!(snap_mid.files[&loc_b].raw_text.contains("betaphoenix4"));
    assert_eq!(
        snap_mid
            .search
            .query("alphazephyr4", false, None, None, 5)
            .len(),
        1
    );
    assert_eq!(
        snap_mid
            .search
            .query("betaphoenix4", false, None, None, 5)
            .len(),
        1
    );
    assert!(Arc::ptr_eq(&baseline_keep, &snap_mid.files[&loc_keep]));

    // 2. Concurrent `App::edit_file` on distinct files also serializes incremental reloads.
    let ha = snap_mid.files[&loc_a].short_hash.clone();
    let hb = snap_mid.files[&loc_b].short_hash.clone();
    let bar2 = Arc::new(Barrier::new(2));
    let app_ea = Arc::clone(&app);
    let la = loc_a.clone();
    let b2a = Arc::clone(&bar2);
    let te_a = std::thread::spawn(move || {
        b2a.wait();
        app_ea
            .edit_file(&la, &ha, "alphazephyr4", "alphafinaledit", None)
            .expect("concurrent edit A");
    });
    let app_eb = Arc::clone(&app);
    let lb = loc_b.clone();
    let b2b = Arc::clone(&bar2);
    let te_b = std::thread::spawn(move || {
        b2b.wait();
        app_eb
            .edit_file(&lb, &hb, "betaphoenix4", "betafinaledit", None)
            .expect("concurrent edit B");
    });
    te_a.join().unwrap();
    te_b.join().unwrap();

    let snap_final = app.snapshot();
    assert_eq!(snap_final.generation, Generation(11));
    assert!(snap_final.files[&loc_a].raw_text.contains("alphafinaledit"));
    assert!(snap_final.files[&loc_b].raw_text.contains("betafinaledit"));
    assert_eq!(
        snap_final
            .search
            .query("alphafinaledit", false, None, None, 5)
            .len(),
        1
    );
    assert_eq!(
        snap_final
            .search
            .query("betafinaledit", false, None, None, 5)
            .len(),
        1
    );
    assert!(Arc::ptr_eq(&baseline_keep, &snap_final.files[&loc_keep]));
}

#[test]
fn w40_t1_semantic_claim_edges_parity_across_all_four_graph_builders() {
    assert_eq!(
        serde_json::to_string(&EdgeKind::Supersedes).unwrap(),
        "\"supersedes\""
    );
    assert_eq!(
        serde_json::to_string(&EdgeKind::ConflictsWith).unwrap(),
        "\"conflicts_with\""
    );
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join(".2brain")).unwrap();
    fs::write(root.join(".2brain/repo.yaml"), "name: vault\n").unwrap();
    fs::create_dir_all(root.join("a")).unwrap();
    fs::create_dir_all(root.join("b")).unwrap();

    fs::write(root.join("old.md"), "---\ntype: claim\n---\nOld claim.\n").unwrap();
    fs::write(
        root.join("extra.md"),
        "---\ntype: claim\n---\nExtra claim.\n",
    )
    .unwrap();
    fs::write(
        root.join("rival.md"),
        "---\ntype: claim\n---\nRival claim.\n",
    )
    .unwrap();
    fs::write(
        root.join("bare-rival.md"),
        "---\ntype: claim\n---\nBare rival.\n",
    )
    .unwrap();
    // Duplicate stem `dup.md` in two directories -> ambiguous -> MUST NOT emit edge (Rule #4/#10).
    fs::write(root.join("a/dup.md"), "# Dup A\n").unwrap();
    fs::write(root.join("b/dup.md"), "# Dup B\n").unwrap();
    fs::write(
        root.join("new.md"),
        concat!(
            "---\n",
            "type: claim\n",
            "supersedes:\n",
            "  - \"[[old]]\"\n",
            "  - \"[[old.md]]\"\n",
            "  - \"old\"\n",
            "  - \"dup\"\n",
            "  - \"missing::other-repo\"\n",
            "conflicts_with:\n",
            "  - \"[[rival]]\"\n",
            "  - \"[[rival.md]]\"\n",
            "  - \"bare-rival#sec|alias\"\n",
            "  - \"bare-rival\"\n",
            "---\n",
            "# New Claim\n"
        ),
    )
    .unwrap();

    // Commit in git so we can test `load_snapshot_at_git_ref` parity too.
    assert!(
        Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["init", "-q"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["config", "user.email", "test@example.com"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["config", "user.name", "Test"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["add", "-A"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["commit", "-q", "-m", "init"])
            .status()
            .unwrap()
            .success()
    );

    let (_, full_snap) = load_snapshot(root).expect("full load");
    let git_snap = load_snapshot_at_git_ref(root, "HEAD").expect("git ref load");
    let check_sum = check_workspace(root).expect("check_workspace");

    let new_loc = Locator::new("vault", "new.md").unwrap();
    let collect_out = |snap: &VaultSnapshot| -> Vec<(String, EdgeKind)> {
        let nid = snap.graph.node_id(&new_loc).unwrap();
        let (tgts, kinds) = snap.graph.out_neighbors(nid);
        let mut out: Vec<(String, EdgeKind)> = tgts
            .iter()
            .zip(kinds.iter())
            .map(|(&t, &k)| (snap.graph.locator(t).unwrap().path.clone(), k))
            .collect();
        out.sort();
        out
    };

    // NB1: duplicate explicit wikilink spellings (`[[old]]` + `[[old.md]]`,
    // `[[rival]]` + `[[rival.md]]`) AND bare strings deduplicate to 1 edge per `(target, kind)`.
    let expected = vec![
        ("bare-rival.md".to_owned(), EdgeKind::ConflictsWith),
        ("old.md".to_owned(), EdgeKind::Supersedes),
        ("rival.md".to_owned(), EdgeKind::ConflictsWith),
    ];
    assert_eq!(collect_out(&full_snap), expected);
    assert_eq!(collect_out(&git_snap), expected);

    assert_eq!(full_snap.graph.shape().edges_structural, 3);
    assert_eq!(git_snap.graph.shape().edges_structural, 3);
    assert_eq!(check_sum.shape.edges_structural, 3);
    assert_eq!(check_sum.shape.edge_count, 3);

    // NB2: mutate `new.md` on disk between `load_snapshot` and `refresh_snapshot_incremental`
    // so the unchanged-digest short-circuit is NOT taken; verify `inc_snap` differs from
    // `full_snap` AND matches a fresh `load_snapshot`.
    fs::write(
        root.join("new.md"),
        concat!(
            "---\n",
            "type: claim\n",
            "supersedes:\n",
            "  - \"[[old]]\"\n",
            "  - \"extra\"\n",
            "conflicts_with: \"bare-rival\"\n",
            "---\n",
            "# Updated Claim\n"
        ),
    )
    .unwrap();
    let inc_snap =
        refresh_snapshot_incremental(root, &full_snap, &[root.join("new.md")], Generation(2))
            .expect("mutated incremental load");
    let (_, fresh_snap) = load_snapshot(root).expect("fresh load after mutation");
    let expected_after = vec![
        ("bare-rival.md".to_owned(), EdgeKind::ConflictsWith),
        ("extra.md".to_owned(), EdgeKind::Supersedes),
        ("old.md".to_owned(), EdgeKind::Supersedes),
    ];
    assert_ne!(collect_out(&inc_snap), expected);
    assert_eq!(collect_out(&inc_snap), expected_after);
    assert_eq!(collect_out(&fresh_snap), expected_after);
    assert_eq!(inc_snap.graph.shape().edges_structural, 3);
    assert_eq!(fresh_snap.graph.shape().edges_structural, 3);
}

#[test]
fn w40_t4_read_exact_at_git_ref_hydration_ignore_symlink_utf8_size_cap_and_glob_literal() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join(".2brain")).unwrap();
    fs::write(root.join(".2brain/repo.yaml"), "name: vault\n").unwrap();
    fs::create_dir_all(root.join("notes")).unwrap();
    fs::create_dir_all(root.join("secret")).unwrap();

    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .output()
            .expect("git cmd");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };

    run_git(&["init", "-q"]);
    run_git(&["config", "user.email", "test@example.com"]);
    run_git(&["config", "user.name", "Test"]);

    // Commit 1: v1 note, deleted-later note, glob-char filename `[v1].md`, ignored file,
    //           symlink (120000), invalid UTF-8 file, and > MAX_NOTE_BYTES oversized file.
    fs::write(root.join(".2brain/ignore"), "secret/\n").unwrap();
    fs::write(root.join("notes/alpha.md"), "# Alpha v1\nOriginal bytes.\n").unwrap();
    fs::write(root.join("notes/gone.md"), "# Gone v1\nWill be deleted.\n").unwrap();
    fs::write(root.join("notes/[v1].md"), "# Literal Glob Name\n").unwrap();
    fs::write(root.join("secret/hidden.md"), "# Secret at v1\n").unwrap();
    std::os::unix::fs::symlink("/etc/hosts", root.join("notes/link.md")).unwrap();
    fs::write(root.join("notes/bad-utf8.md"), [0xffu8, 0xfe, 0x00, 0x41]).unwrap();
    let oversized = vec![b'x'; MAX_NOTE_BYTES + 16];
    fs::write(root.join("notes/huge.md"), &oversized).unwrap();

    run_git(&["add", "-A"]);
    run_git(&["commit", "-q", "-m", "v1"]);
    let sha_v1 = run_git(&["rev-parse", "HEAD"]);
    assert_eq!(sha_v1.len(), 40);

    // Commit 2: modify alpha.md, delete gone.md, remove huge.md & bad-utf8.md & link.md so live load succeeds.
    fs::write(root.join("notes/alpha.md"), "# Alpha v2\nUpdated live.\n").unwrap();
    fs::remove_file(root.join("notes/gone.md")).unwrap();
    fs::remove_file(root.join("notes/link.md")).unwrap();
    fs::remove_file(root.join("notes/bad-utf8.md")).unwrap();
    fs::remove_file(root.join("notes/huge.md")).unwrap();
    run_git(&["add", "-A"]);
    run_git(&["commit", "-q", "-m", "v2"]);

    let (store, _snap) = load_snapshot(root).expect("load live snapshot");

    // 1. Happy path v1 blob + exact 40-hex commit SHA + receipt.
    let alpha_loc = Locator::new("vault", "notes/alpha.md").unwrap();
    let (bytes, receipt, got_sha) = store
        .read_exact_at_git_ref(&alpha_loc, "HEAD~1")
        .expect("read v1");
    assert_eq!(bytes, b"# Alpha v1\nOriginal bytes.\n");
    assert_eq!(got_sha, sha_v1);
    assert_eq!(receipt.sha256, RevisionDigest::of_bytes(&bytes));

    // 2. Deleted file still readable at v1 commit.
    let gone_loc = Locator::new("vault", "notes/gone.md").unwrap();
    let (gone_bytes, _, _) = store
        .read_exact_at_git_ref(&gone_loc, &sha_v1)
        .expect("read deleted historical file");
    assert_eq!(gone_bytes, b"# Gone v1\nWill be deleted.\n");
    assert!(matches!(
        store.read_exact_at_git_ref(&gone_loc, "HEAD"),
        Err(StoreError::NotFound(_))
    ));

    // 3. Literal glob-char filename `[v1].md` resolves accurately.
    let glob_loc = Locator::new("vault", "notes/[v1].md").unwrap();
    let (glob_bytes, _, _) = store
        .read_exact_at_git_ref(&glob_loc, &sha_v1)
        .expect("literal glob filename");
    assert_eq!(glob_bytes, b"# Literal Glob Name\n");

    // 4. Rule #10 `.2brain/ignore` at commit -> NotFound.
    let hidden_loc = Locator::new("vault", "secret/hidden.md").unwrap();
    assert!(matches!(
        store.read_exact_at_git_ref(&hidden_loc, &sha_v1),
        Err(StoreError::NotFound(_))
    ));

    // 5. Symlink mode 120000 -> SymlinkEscape.
    let link_loc = Locator::new("vault", "notes/link.md").unwrap();
    assert!(matches!(
        store.read_exact_at_git_ref(&link_loc, &sha_v1),
        Err(StoreError::SymlinkEscape(_))
    ));

    // 6. Non-UTF-8 -> InvalidUtf8.
    let utf8_loc = Locator::new("vault", "notes/bad-utf8.md").unwrap();
    assert!(matches!(
        store.read_exact_at_git_ref(&utf8_loc, &sha_v1),
        Err(StoreError::InvalidUtf8(_))
    ));

    // 7. Oversized > MAX_NOTE_BYTES -> fail closed before allocation (InvalidEdit).
    let huge_loc = Locator::new("vault", "notes/huge.md").unwrap();
    assert!(matches!(
        store.read_exact_at_git_ref(&huge_loc, &sha_v1),
        Err(StoreError::InvalidEdit(_))
    ));

    // 8. Option-injection / invalid refs -> InvalidEdit.
    for bad_ref in [
        "",
        "--help",
        "-x",
        "HEAD..HEAD~1",
        "HEAD@{0}",
        "nonexistent_ref_xyz",
    ] {
        assert!(
            matches!(
                store.read_exact_at_git_ref(&alpha_loc, bad_ref),
                Err(StoreError::InvalidEdit(_))
            ),
            "expected InvalidEdit for bad ref '{bad_ref}'"
        );
    }

    // 9. Internal `.git/` and `.2brain/engine/` paths -> NotFound.
    let git_internal = Locator::new("vault", ".git/HEAD").unwrap();
    assert!(matches!(
        store.read_exact_at_git_ref(&git_internal, &sha_v1),
        Err(StoreError::NotFound(_))
    ));
}

#[test]
fn w40_b1_b2_b3_historical_member_confinement_worktree_dir_and_no_lazy_fetch() {
    fn run_git_at(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("git cmd");
        assert!(
            out.status.success(),
            "git -C {} {:?} failed: {}",
            dir.display(),
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn count_files_recursive(dir: &Path) -> usize {
        let mut count = 0usize;
        if let Ok(rd) = fs::read_dir(dir) {
            for entry in rd.flatten() {
                let p = entry.path();
                if p.is_dir() {
                    count += count_files_recursive(&p);
                } else {
                    count += 1;
                }
            }
        }
        count
    }

    // 1. B1 + B2(b): shared-`.git` two-member monorepo workspace (`public` + `secret`).
    let mono_dir = tempfile::tempdir().unwrap();
    let ws = mono_dir.path().join("ws");
    fs::create_dir_all(ws.join("public/.2brain")).unwrap();
    fs::create_dir_all(ws.join("public/notes")).unwrap();
    fs::create_dir_all(ws.join("public/private")).unwrap();
    fs::create_dir_all(ws.join("secret/.2brain")).unwrap();
    fs::write(
            ws.join("workspace.yaml"),
            "members:\n  - name: public\n    path: public\n    role: own\n  - name: secret\n    path: secret\n    role: own\n",
        )
        .unwrap();
    fs::write(ws.join("public/.2brain/repo.yaml"), "name: public\n").unwrap();
    fs::write(ws.join("public/.2brain/ignore"), "private/\n").unwrap();
    fs::write(ws.join("public/notes/a.md"), "# Public v1\n").unwrap();
    fs::write(ws.join("public/private/hidden.md"), "# Public ignored\n").unwrap();
    fs::write(ws.join("secret/.2brain/repo.yaml"), "name: secret\n").unwrap();
    fs::write(ws.join("secret/classified.md"), "# Top Secret\n").unwrap();

    run_git_at(&ws, &["init", "-q"]);
    run_git_at(&ws, &["config", "user.email", "test@example.com"]);
    run_git_at(&ws, &["config", "user.name", "Test"]);
    run_git_at(&ws, &["add", "-A"]);
    run_git_at(&ws, &["commit", "-q", "-m", "v1"]);
    let mono_v1 = run_git_at(&ws, &["rev-parse", "HEAD"]);

    fs::write(ws.join("public/notes/a.md"), "# Public v2\n").unwrap();
    run_git_at(&ws, &["add", "-A"]);
    run_git_at(&ws, &["commit", "-q", "-m", "v2"]);

    let (mono_store, _) = load_snapshot(&ws).expect("load monorepo workspace");
    // Member `public` reads its own historical `notes/a.md` at v1.
    let pub_a = Locator::new("public", "notes/a.md").unwrap();
    let (bytes, _, sha) = mono_store
        .read_exact_at_git_ref(&pub_a, "HEAD~1")
        .expect("public reads its own historical note");
    assert_eq!(bytes, b"# Public v1\n");
    assert_eq!(sha, mono_v1);
    // Member `public` honors `public/.2brain/ignore`.
    let pub_hidden = Locator::new("public", "private/hidden.md").unwrap();
    assert!(matches!(
        mono_store.read_exact_at_git_ref(&pub_hidden, "HEAD~1"),
        Err(StoreError::NotFound(_))
    ));
    // Member `public` CANNOT escape member prefix to read `secret/classified.md`.
    let escape_secret = Locator::new("public", "secret/classified.md").unwrap();
    assert!(matches!(
        mono_store.read_exact_at_git_ref(&escape_secret, "HEAD"),
        Err(StoreError::NotFound(_))
    ));
    // Directory path `notes` returns NotFound cleanly (no `-r` subtree dump).
    let dir_path = Locator::new("public", "notes").unwrap();
    assert!(matches!(
        mono_store.read_exact_at_git_ref(&dir_path, "HEAD"),
        Err(StoreError::NotFound(_))
    ));

    // 2. B2(c): detached `git worktree` checkout (where `.git` is a gitfile).
    let wt_path = mono_dir.path().join("detached-wt");
    run_git_at(
        &ws,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            wt_path.to_str().unwrap(),
            "HEAD",
        ],
    );
    let (wt_store, _) = load_snapshot(&wt_path).expect("load detached worktree");
    let (wt_bytes, _, wt_sha) = wt_store
        .read_exact_at_git_ref(&pub_a, "HEAD~1")
        .expect("read historical note inside detached git worktree");
    assert_eq!(wt_bytes, b"# Public v1\n");
    assert_eq!(wt_sha, mono_v1);
    assert!(matches!(
        wt_store.read_exact_at_git_ref(&escape_secret, "HEAD"),
        Err(StoreError::NotFound(_))
    ));

    // 3. B3: local partial clone (`--filter=blob:none`) MUST fail closed without lazy-fetching
    //    from the remote or writing any new objects to `.git/objects`.
    let partial_dir = tempfile::tempdir().unwrap();
    let origin = partial_dir.path().join("origin");
    fs::create_dir_all(origin.join(".2brain")).unwrap();
    fs::create_dir_all(origin.join("notes")).unwrap();
    fs::write(origin.join(".2brain/repo.yaml"), "name: vault\n").unwrap();
    fs::write(origin.join("notes/a.md"), "# Origin v1\n").unwrap();
    run_git_at(&origin, &["init", "-q"]);
    run_git_at(&origin, &["config", "user.email", "test@example.com"]);
    run_git_at(&origin, &["config", "user.name", "Test"]);
    run_git_at(&origin, &["config", "uploadpack.allowFilter", "true"]);
    run_git_at(&origin, &["add", "-A"]);
    run_git_at(&origin, &["commit", "-q", "-m", "v1"]);
    let origin_v1 = run_git_at(&origin, &["rev-parse", "HEAD"]);
    fs::write(origin.join("notes/a.md"), "# Origin v2\n").unwrap();
    run_git_at(&origin, &["add", "-A"]);
    run_git_at(&origin, &["commit", "-q", "-m", "v2"]);

    let clone_path = partial_dir.path().join("clone");
    let clone_url = format!("file://{}", origin.display());
    let clone_out = Command::new("git")
        .args([
            "clone",
            "-q",
            "--filter=blob:none",
            &clone_url,
            clone_path.to_str().unwrap(),
        ])
        .output()
        .expect("git partial clone");
    assert!(
        clone_out.status.success(),
        "partial clone failed: {}",
        String::from_utf8_lossy(&clone_out.stderr)
    );
    let (clone_store, _) = load_snapshot(&clone_path).expect("load partial clone");
    let obj_dir = clone_path.join(".git/objects");
    let objs_before = count_files_recursive(&obj_dir);
    let note_loc = Locator::new("vault", "notes/a.md").unwrap();
    let partial_res = clone_store.read_exact_at_git_ref(&note_loc, &origin_v1);
    assert!(
        partial_res.is_err(),
        "B3: missing promisor blob must fail closed without lazy fetch, got {partial_res:?}"
    );
    let objs_after = count_files_recursive(&obj_dir);
    assert_eq!(
        objs_before, objs_after,
        "B3: read_exact_at_git_ref must never write new objects to .git/objects"
    );
}

#[test]
fn w48a_memory_root_roundtrip_cas_git_at_commit_cochange_and_incremental() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join(".2brain/memory/type")).unwrap();
    fs::create_dir_all(root.join(".2brain/memory/facts")).unwrap();
    fs::write(
        root.join(".2brain/repo.yaml"),
        "type: 2brain.repo\nname: svc\nmemory_root: \".2brain/memory\"\ncode_root: \".\"\n",
    )
    .unwrap();
    fs::write(
        root.join(".2brain/memory/type/fact.type.yaml"),
        "fields:\n  description: String\n",
    )
    .unwrap();
    fs::write(
        root.join(".2brain/memory/facts/a.md"),
        "---\ntype: fact\nfamily: auth\ndescription: Auth flow v1\ncode_refs:\n  - path: src/auth.rs\n---\n# Auth v1\nSee [[facts/b]]\n",
    )
    .unwrap();
    fs::write(
        root.join(".2brain/memory/facts/b.md"),
        "---\ntype: fact\ndescription: Session helper\n---\n# Session\nBack to [[facts/a]]\n",
    )
    .unwrap();
    // Outside `memory_root`: must NEVER be indexed as a vault note.
    fs::write(root.join("README.md"), "# Code Repo README\n").unwrap();

    let run_git = |args: &[&str]| -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    run_git(&["init", "-q"]);
    run_git(&["config", "user.email", "test@example.com"]);
    run_git(&["config", "user.name", "Test"]);
    run_git(&["add", "-A"]);
    run_git(&["commit", "-q", "-m", "v1"]);
    let rev1 = run_git(&["rev-parse", "HEAD"]);

    let (store, snap1) = load_snapshot(root).expect("load memory_root snapshot");
    assert_eq!(snap1.files.len(), 2, "README.md must be excluded");
    let loc_a = Locator::new("svc", "facts/a.md").unwrap();
    assert!(snap1.files.contains_key(&loc_a));
    assert_eq!(
        snap1.recall_meta_for(&loc_a).family.as_deref(),
        Some("auth")
    );
    assert_eq!(
        snap1.recall_meta_for(&loc_a).code_ref_paths,
        vec!["src/auth.rs".to_owned()]
    );

    // CAS edit commits `.2brain/memory/facts/a.md` cleanly and preserves `at_commit` v1.
    let hash_a = snap1.files[&loc_a].short_hash.clone();
    store
        .edit_file_cas(&loc_a, &hash_a, "Auth v1", "Auth v2", "update a")
        .expect("edit under memory_root");
    let (v1_bytes, _, _) = store
        .read_exact_at_git_ref(&loc_a, &rev1)
        .expect("at_commit v1 under memory_root");
    assert!(std::str::from_utf8(&v1_bytes).unwrap().contains("Auth v1"));

    let hist_snap = load_snapshot_at_git_ref(root, &rev1).expect("hist snap");
    assert_eq!(hist_snap.files.len(), 2);
    assert!(hist_snap.files[&loc_a].raw_text.contains("Auth v1"));

    // Incremental refresh ignores README.md outside `memory_root`, refreshes edited note inside it.
    fs::write(root.join("README.md"), "# Code Repo README v2\n").unwrap();
    let inc_ignored =
        refresh_snapshot_incremental(root, &snap1, &[root.join("README.md")], Generation(2))
            .expect("incremental ignore outside memory_root");
    assert!(Arc::ptr_eq(
        &snap1.files[&loc_a],
        &inc_ignored.files[&loc_a]
    ));

    let inc_updated = refresh_snapshot_incremental(
        root,
        &snap1,
        &[root.join(".2brain/memory/facts/a.md")],
        Generation(3),
    )
    .expect("incremental update inside memory_root");
    assert!(inc_updated.files[&loc_a].raw_text.contains("Auth v2"));

    // Co-change & rename history strip `.2brain/memory/` back to canonical Locator paths.
    let cochange = store.load_cochange_commits(Some("svc"), 10).unwrap();
    assert!(cochange.iter().flatten().any(|l| l == &loc_a));

    let loc_b = Locator::new("svc", "facts/b.md").unwrap();
    let loc_c = Locator::new("svc", "facts/c.md").unwrap();
    let hash_b = snap1.files[&loc_b].short_hash.clone();
    store
        .rename_file_cas(&loc_b, &loc_c, &hash_b, "rename b to c")
        .expect("rename under memory_root");
    let renames = store.load_git_renames(Some("svc"), 10).unwrap();
    assert!(
        renames
            .iter()
            .flatten()
            .any(|(old_l, new_l)| old_l == &loc_b && new_l == &loc_c),
        "expected rename {loc_b:?} -> {loc_c:?}, got {renames:?}"
    );

    // Single-pass `check_workspace_with_descriptions` also scopes to `memory_root`.
    let (check, _) = check_workspace_with_descriptions(root, 10).expect("check under memory_root");
    assert_eq!(check.markdown_files, 2);

    // Invalid escaping `memory_root` fails closed (zero files indexed across load, check, and doctor).
    let bad_dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(bad_dir.path().join(".2brain")).unwrap();
    fs::write(bad_dir.path().join("README.md"), "# Must not be indexed\n").unwrap();
    fs::write(
        bad_dir.path().join(".2brain/repo.yaml"),
        "name: bad\nmemory_root: \"../escape\"\n",
    )
    .unwrap();
    let (bad_store, bad_snap) = load_snapshot(bad_dir.path()).expect("load bad manifest");
    assert!(
        bad_snap.files.is_empty(),
        "invalid memory_root must fail closed"
    );
    assert!(
        bad_snap
            .diagnostics
            .iter()
            .any(|d| d.code == "invalid-repo-manifest")
    );
    let (bad_check, _) = check_workspace_with_descriptions(bad_dir.path(), 10).unwrap();
    assert_eq!(bad_check.markdown_files, 0);
    let doc = tb_app::run_workspace_doctor(
        &bad_store,
        &bad_snap,
        &tb_app::DoctorOptions::default(),
        Vec::new(),
    )
    .unwrap();
    assert!(
        doc.report.summary.errored > 0,
        "doctor must surface invalid-repo-manifest"
    );
}

#[test]
fn w48b_atomic_supersede_note_commits_once_under_memory_root_and_rolls_back_on_git_error() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let run_git = |args: &[&str]| -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    run_git(&["init", "-q"]);
    run_git(&["config", "user.name", "test"]);
    run_git(&["config", "user.email", "test@local"]);

    fs::create_dir_all(root.join(".2brain/memory/facts")).unwrap();
    fs::write(
        root.join(".2brain/repo.yaml"),
        "name: svc\nrole: primary\nmemory_root: \".2brain/memory\"\ncode_root: \".\"\n",
    )
    .unwrap();
    let old_text = "---\ndescription: Old auth rule\nstatus: accepted\nfamily: auth-rule\n---\n# Auth v1\n\nLegacy token flow.\n";
    fs::write(root.join(".2brain/memory/facts/auth-v1.md"), old_text).unwrap();
    run_git(&["add", ".2brain"]);
    run_git(&["commit", "-q", "-m", "seed memory"]);
    let commits_before: usize = run_git(&["rev-list", "--count", "HEAD"]).parse().unwrap();

    let (store, snap) = load_snapshot(root).unwrap();
    let app = tb_app::App::new(store, snap);
    let old_loc = Locator::new("svc", "facts/auth-v1.md").unwrap();
    let new_loc = Locator::new("svc", "facts/auth-v2.md").unwrap();
    let old_sha = app.snapshot().files.get(&old_loc).unwrap().sha256.to_hex();
    let new_text = "---\ndescription: New auth rule\nstatus: accepted\nfamily: auth-rule\n---\n# Auth v2\n\nRotated token flow.\n";

    // 1. Forced Git failure (`.git/index.lock`) must roll back BOTH files cleanly with 0 commits.
    let index_lock = root.join(".git/index.lock");
    fs::write(&index_lock, b"locked").unwrap();
    let failed_receipt = app
        .supersede_note_atomic(
            &tb_app::SupersedeNoteRequest {
                old_locator: &old_loc,
                old_expected_hash: &old_sha,
                new_locator: &new_loc,
                new_content: new_text,
                commit_message: None,
                procedure_id: None,
            },
            Some("svc"),
        )
        .unwrap();
    fs::remove_file(&index_lock).unwrap();
    assert_eq!(failed_receipt.operation_outcome, "failed");
    assert!(!failed_receipt.verified_success);
    assert!(
        !root.join(".2brain/memory/facts/auth-v2.md").exists(),
        "new replacement note must be unlinked on rollback"
    );
    assert_eq!(
        fs::read_to_string(root.join(".2brain/memory/facts/auth-v1.md")).unwrap(),
        old_text,
        "old note must be restored byte-for-byte on rollback"
    );
    let commits_after_fail: usize = run_git(&["rev-list", "--count", "HEAD"]).parse().unwrap();
    assert_eq!(commits_after_fail, commits_before);

    // 2. Clean atomic SupersedeNote commits BOTH files in exactly ONE Git commit and verifies postconditions.
    let ok_receipt = app
        .supersede_note_atomic(
            &tb_app::SupersedeNoteRequest {
                old_locator: &old_loc,
                old_expected_hash: &old_sha,
                new_locator: &new_loc,
                new_content: new_text,
                commit_message: None,
                procedure_id: None,
            },
            Some("svc"),
        )
        .unwrap();
    assert_eq!(ok_receipt.operation_outcome, "committed");
    assert_eq!(ok_receipt.postcondition_outcome, "verified");
    assert!(ok_receipt.verified_success);
    assert_eq!(ok_receipt.steps.len(), 2);
    assert_eq!(ok_receipt.steps[0].commit, ok_receipt.steps[1].commit);
    assert!(ok_receipt.steps[0].commit.is_some());

    let commits_after_ok: usize = run_git(&["rev-list", "--count", "HEAD"]).parse().unwrap();
    assert_eq!(
        commits_after_ok,
        commits_before + 1,
        "SupersedeNote must execute in exactly ONE Git commit"
    );
    let updated_old = fs::read_to_string(root.join(".2brain/memory/facts/auth-v1.md")).unwrap();
    assert!(updated_old.contains("status: superseded\n"));
    assert!(updated_old.contains("superseded_by: \"[[facts/auth-v2]]\"\n"));
}

#[test]
fn w48b_atomic_batch_preflight_symlink_and_delete_cas_rollback() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let outside = tempfile::tempdir().unwrap();
    fs::create_dir_all(root.join("notes")).unwrap();
    fs::write(root.join("notes/keep.md"), "# Keep\n").unwrap();
    std::os::unix::fs::symlink(outside.path(), root.join("linked_dir")).unwrap();

    let store = FsWorkspaceStore::single("vault", fs::canonicalize(root).unwrap());
    let keep_loc = Locator::new("vault", "notes/keep.md").unwrap();
    let keep_sha = RevisionDigest::of_bytes(b"# Keep\n").to_hex();

    // Symlinked Create parent in op 1 must fail during preflight BEFORE op 0 deletes keep.md!
    let ops = vec![
        tb_app::AtomicWriteOp::DeleteCas {
            locator: keep_loc,
            expected_hash: keep_sha,
        },
        tb_app::AtomicWriteOp::Create {
            locator: Locator::new("vault", "linked_dir/escape.md").unwrap(),
            content: "# Escape\n".into(),
        },
    ];
    let err = store
        .commit_atomic_batch("vault", &ops, "preflight fail")
        .unwrap_err();
    assert!(matches!(err, StoreError::SymlinkEscape(_)), "got: {err:?}");
    assert_eq!(
        fs::read_to_string(root.join("notes/keep.md")).unwrap(),
        "# Keep\n"
    );

    // DeleteCas rollback recreates missing parent dir if needed.
    let root_fd = rustix::fs::open(
        root,
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::DIRECTORY | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    )
    .unwrap();
    fs::remove_dir_all(root.join("notes")).unwrap();
    let rb = rollback_applied_batch(
        std::os::fd::AsFd::as_fd(&root_fd),
        vec![("notes/keep.md".to_owned(), Some(b"# Keep\n".to_vec()))],
        StoreError::Io("simulated".into()),
    );
    assert!(
        matches!(rb, StoreError::Io(_)),
        "expected clean restore, got: {rb:?}"
    );
    assert_eq!(
        fs::read_to_string(root.join("notes/keep.md")).unwrap(),
        "# Keep\n"
    );
}

#[test]
fn wave51a_write_lock_rejects_symlink_leaf_and_symlink_engine_dir() {
    let ws = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(ws.path()).unwrap();
    let mutex = std::sync::Mutex::new(());

    // Case 1: `.2brain/engine/write.lock` is a symlink to an outside file -> SymlinkEscape.
    fs::create_dir_all(root.join(".2brain/engine")).unwrap();
    let target_file = outside.path().join("outside.lock");
    fs::write(&target_file, b"").unwrap();
    std::os::unix::fs::symlink(&target_file, root.join(".2brain/engine/write.lock")).unwrap();
    let err = crate::confinement::acquire_workspace_write_lock(&mutex, &root)
        .err()
        .expect("symlink write.lock must fail closed");
    assert!(matches!(err, StoreError::SymlinkEscape(_)), "got: {err:?}");

    // Case 2: `.2brain/engine` itself is a symlink directory -> SymlinkEscape.
    fs::remove_dir_all(root.join(".2brain/engine")).unwrap();
    std::os::unix::fs::symlink(outside.path(), root.join(".2brain/engine")).unwrap();
    let err2 = crate::confinement::acquire_workspace_write_lock(&mutex, &root)
        .err()
        .expect("symlink .2brain/engine must fail closed");
    assert!(
        matches!(err2, StoreError::SymlinkEscape(_)),
        "got: {err2:?}"
    );

    // Case 3: Clean regular directory acquires lock cleanly.
    fs::remove_file(root.join(".2brain/engine")).unwrap();
    let _guard = crate::confinement::acquire_workspace_write_lock(&mutex, &root)
        .expect("clean write.lock acquisition should succeed");
}

#[test]
fn wave54_incremental_refresh_shares_graph_recall_diags_and_short_circuits_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    fs::write(root.join("a.md"), "# Note A\nSee [[b]]\n").unwrap();
    fs::write(root.join("b.md"), "# Note B\nPlain text\n").unwrap();

    let (store, snap1) = load_snapshot(&root).expect("initial load");
    let a_path = root.join("a.md");
    let b_path = root.join("b.md");

    // 1. Unchanged disk file -> `snapshot: None` (zero clone) and `did_full: false`.
    let unchanged = store
        .refresh_for_watcher_detailed(&snap1, std::slice::from_ref(&a_path), false, Generation(2))
        .expect("unchanged refresh");
    assert!(unchanged.snapshot.is_none());
    assert!(!unchanged.did_full);
    assert!(!unchanged.search_compacted);

    // 2. In-place body edit without link or recall-meta changes -> shares graph, diags, recall_index Arcs.
    fs::write(&b_path, "# Note B\nUpdated plain text without new links\n").unwrap();
    let body_only = store
        .refresh_for_watcher_detailed(&snap1, std::slice::from_ref(&b_path), false, Generation(2))
        .expect("body-only edit refresh");
    let snap2 = body_only.snapshot.expect("edited note produces snapshot");
    assert!(!body_only.did_full);
    assert!(Arc::ptr_eq(&snap1.graph, &snap2.graph));
    assert!(Arc::ptr_eq(&snap1.diagnostics, &snap2.diagnostics));
    assert!(Arc::ptr_eq(&snap1.recall_index, &snap2.recall_index));

    // 3. In-place edit adding a wikilink -> updates graph incrementally matching full cold load.
    fs::write(&b_path, "# Note B\nNow links back to [[a]]\n").unwrap();
    let link_edit = store
        .refresh_for_watcher_detailed(&snap2, std::slice::from_ref(&b_path), false, Generation(3))
        .expect("link edit refresh");
    let snap3 = link_edit.snapshot.expect("link edit produces snapshot");
    assert!(!link_edit.did_full);
    assert!(!Arc::ptr_eq(&snap2.graph, &snap3.graph));
    let (_, cold3) = load_snapshot(&root).expect("cold load 3");
    assert_eq!(snap3.graph.shape(), cold3.graph.shape());
    assert_eq!(snap3.graph.health(), cold3.graph.health());

    // 4. Creating a new note -> full graph rebuild with zero-alloc borrowed lookups matches cold load.
    let c_path = root.join("c.md");
    fs::write(&c_path, "# Note C\nLinks to [[a]] and [[b]]\n").unwrap();
    let created = store
        .refresh_for_watcher_detailed(&snap3, std::slice::from_ref(&c_path), false, Generation(4))
        .expect("create refresh");
    let snap4 = created.snapshot.expect("create produces snapshot");
    assert!(!created.did_full);
    let (_, cold4) = load_snapshot(&root).expect("cold load 4");
    assert_eq!(snap4.graph.shape(), cold4.graph.shape());
    assert_eq!(snap4.graph.health(), cold4.graph.health());
}

#[test]
fn wave55_incremental_refresh_invalid_utf8_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let a_path = root.join("a.md");
    let b_path = root.join("b.md");
    fs::write(&a_path, "# Note A\nLinks to [[b]]\n").unwrap();
    fs::write(
        &b_path,
        "---\nstatus: active\n---\n# Note B\nBody with uniquetokenbeta\n",
    )
    .unwrap();

    let (store, snap1) = load_snapshot(&root).expect("initial load");
    let repo = snap1.members.keys().next().unwrap().clone();
    let b_loc = Locator::new(&repo, "b.md").unwrap();

    // Corrupt b.md with invalid UTF-8 -> removed from files/search/recall and emits invalid-utf8 diag.
    fs::write(&b_path, [0xFFu8, 0xFE, 0x80]).unwrap();
    let corrupt = store
        .refresh_for_watcher_detailed(&snap1, std::slice::from_ref(&b_path), false, Generation(2))
        .expect("corrupt refresh");
    let snap2 = corrupt.snapshot.expect("corrupt produces snapshot");
    assert!(!corrupt.did_full);
    assert!(!snap2.files.contains_key(&b_loc));
    assert!(!snap2.recall_index.contains_key(&b_loc));
    assert!(
        snap2
            .search
            .query("uniquetokenbeta", false, None, None, 5)
            .is_empty()
    );
    assert!(
        snap2
            .diagnostics
            .iter()
            .any(|d| d.path == "b.md" && d.code == "invalid-utf8")
    );

    // Restore valid UTF-8 on b.md -> clears invalid-utf8 diag and restores search/graph/recall.
    fs::write(
        &b_path,
        "---\nstatus: active\n---\n# Note B Restored\nBody with uniquetokengamma and [[a]]\n",
    )
    .unwrap();
    let restored = store
        .refresh_for_watcher_detailed(&snap2, std::slice::from_ref(&b_path), false, Generation(3))
        .expect("restore refresh");
    let snap3 = restored.snapshot.expect("restore produces snapshot");
    assert!(!restored.did_full);
    assert!(snap3.files.contains_key(&b_loc));
    assert!(snap3.recall_index.contains_key(&b_loc));
    assert!(
        !snap3
            .diagnostics
            .iter()
            .any(|d| d.path == "b.md" && d.code == "invalid-utf8")
    );
    assert_eq!(
        snap3
            .search
            .query("uniquetokengamma", false, None, None, 5)
            .len(),
        1
    );
    let (_, cold3) = load_snapshot(&root).expect("cold load 3");
    assert_eq!(snap3.graph.shape(), cold3.graph.shape());
}

#[test]
fn wave55_incremental_refresh_delete_matches_cold_load() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let a_path = root.join("a.md");
    let b_path = root.join("b.md");
    fs::write(&a_path, "# Note A\nLinks to [[b]]\n").unwrap();
    fs::write(
        &b_path,
        "---\nstatus: active\n---\n# Note B\nBody with uniquetokendel and [[a]]\n",
    )
    .unwrap();

    let (store, snap1) = load_snapshot(&root).expect("initial load");
    let repo = snap1.members.keys().next().unwrap().clone();
    let b_loc = Locator::new(&repo, "b.md").unwrap();
    assert_eq!(
        snap1
            .search
            .query("uniquetokendel", false, None, None, 5)
            .len(),
        1
    );

    fs::remove_file(&b_path).unwrap();
    let deleted = store
        .refresh_for_watcher_detailed(&snap1, std::slice::from_ref(&b_path), false, Generation(2))
        .expect("delete refresh");
    let snap2 = deleted.snapshot.expect("delete produces snapshot");
    assert!(!deleted.did_full);
    assert!(!snap2.files.contains_key(&b_loc));
    assert!(!snap2.recall_index.contains_key(&b_loc));
    assert!(
        snap2
            .search
            .query("uniquetokendel", false, None, None, 5)
            .is_empty()
    );
    let (_, cold) = load_snapshot(&root).expect("cold load after delete");
    assert_eq!(snap2.graph.shape(), cold.graph.shape());
}
