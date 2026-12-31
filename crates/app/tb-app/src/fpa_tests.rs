//! Integration tests for Wave 48A FPA serving admission, `as_of` temporal restoration,
//! and fast `wakeup --dirty-paths` recall (`ADR-0015` / `spec/04`).

use serde_json::json;
use tb_contracts::{Generation, Locator};

use crate::context::tests::MemStore;
use crate::{App, ContextOptions, ContextStrategy, FpaOptions, WakeupOptions};

const FIXTURE_NOTES: &[(&str, &str)] = &[
    (
        "decisions/auth-v1.md",
        "---\ntype: decision\nstatus: superseded\nfamily: auth-flow\nobserved_at: \"2026-01-10\"\ndescription: \"Legacy cookie auth decision\"\ncode_refs:\n  - path: src/auth.rs\n---\n# Auth v1\nquasar_token_policy legacy cookie auth.\n",
    ),
    (
        "decisions/auth-v2-proposed.md",
        "---\ntype: decision\nstatus: proposed\nfamily: auth-flow\nobserved_at: \"2026-06-01\"\ndescription: \"Proposed auth refresh\"\ncode_refs:\n  - path: src/auth.rs\n---\n# Auth v2 Proposed\nquasar_token_policy proposed oauth refresh quasar_token_policy.\n",
    ),
    (
        "decisions/auth-v2-accepted.md",
        "---\ntype: decision\nstatus: accepted\nfamily: auth-flow\nobserved_at: \"2026-06-15\"\nsupersedes: [\"[[decisions/auth-v1]]\"]\ndescription: \"Accepted bearer auth decision\"\ncode_refs:\n  - path: src/auth.rs\n---\n# Auth v2 Accepted\nquasar_token_policy bearer tokens.\n",
    ),
    (
        "facts/stale-note.md",
        "---\ntype: fact\nfreshness: stale\ndescription: \"Stale fact\"\npath_globs:\n  - \"src/**/*.rs\"\n---\n# Stale\nquasar_token_policy stale note.\n",
    ),
    (
        "playbooks/glob-guide.md",
        "---\ntype: playbook\nstatus: active\ndescription: \"Auth module playbook\"\npath_globs:\n  - \"src/**/*.rs\"\n---\n# Auth Playbook\nAlways verify signatures.\n",
    ),
    (
        "facts/module-fact.md",
        "---\ntype: fact\nstatus: active\nmodule: auth\ndescription: \"Module-level auth fact\"\n---\n# Module Fact\nAuth module invariant.\n",
    ),
];

fn build_fpa_fixture_app() -> App<MemStore> {
    let entries = FIXTURE_NOTES
        .iter()
        .map(|(path, body)| (Locator::new("svc", *path).unwrap(), (*body).to_owned()))
        .collect();
    let store = MemStore::new(entries);
    let snap = store.build_snapshot(Generation(1));
    App::new(store, snap)
}

#[test]
fn w48a_fpa_search_excludes_superseded_stale_and_bypasses_on_exact_or_historical() {
    let app = build_fpa_fixture_app();
    let s_def = app
        .search_with_options(
            "quasar_token_policy",
            Some("svc"),
            false,
            None,
            None,
            false,
            10,
            0,
        )
        .expect("default search");
    let paths: Vec<&str> = s_def["search"]["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, vec!["decisions/auth-v2-accepted.md"]);
    assert_eq!(s_def["search"]["collapsed_family_count"], json!(1));

    let s_exact = app
        .search_with_options(
            "quasar_token_policy",
            Some("svc"),
            true,
            None,
            None,
            false,
            10,
            0,
        )
        .expect("exact search");
    assert_eq!(s_exact["search"]["matches"].as_array().unwrap().len(), 4);

    let s_hist = app
        .search_with_fpa_options(
            "quasar_token_policy",
            Some("svc"),
            false,
            None,
            None,
            false,
            FpaOptions {
                include_historical: true,
                exclude_proposed: false,
            },
            10,
            0,
        )
        .expect("historical search");
    assert_eq!(s_hist["search"]["matches"].as_array().unwrap().len(), 4);
}

#[test]
fn w48a_fpa_context_preserves_companion_pole_busts_etag_and_restores_as_of() {
    let app = build_fpa_fixture_app();
    let base_opts = |as_of| ContextOptions {
        query: "quasar_token_policy",
        repo: Some("svc"),
        max_notes: 5,
        max_chars_per_note: 1200,
        max_tokens: None,
        if_none_match: None,
        strategy: ContextStrategy::V2,
        criterion: None,
        as_of,
    };

    let c_def = app.context_with_options(base_opts(None)).expect("default");
    let c_frags = c_def["context"]["fragments"].as_array().unwrap();
    assert!(
        c_frags
            .iter()
            .any(|f| f["path"] == "decisions/auth-v2-accepted.md")
    );
    assert!(
        !c_frags
            .iter()
            .any(|f| f["path"] == "decisions/auth-v2-proposed.md")
    );
    assert!(!c_frags.iter().any(|f| f["path"] == "facts/stale-note.md"));
    assert!(
        c_frags
            .iter()
            .any(|f| f["path"] == "decisions/auth-v1.md" && f["role"] == "exception_or_pole"),
        "Pass 1 supersession companion must survive FPA: {c_frags:?}"
    );

    let c_hist = app
        .context_with_fpa(
            base_opts(None),
            FpaOptions {
                include_historical: true,
                exclude_proposed: false,
            },
        )
        .expect("historical context");
    assert_ne!(c_def["context"]["etag"], c_hist["context"]["etag"]);

    let c_past = app
        .context_with_options(base_opts(Some("2026-03-01")))
        .expect("as_of context");
    assert!(
        c_past["context"]["fragments"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["path"] == "decisions/auth-v1.md" && f["role"] == "primary")
    );
}

#[test]
fn w48a_wakeup_dirty_paths_recall_prioritizes_filters_and_fails_closed() {
    let app = build_fpa_fixture_app();
    let w_plain = app.wakeup_scoped(500, Some("svc")).expect("plain wakeup");
    assert!(w_plain["wakeup"].get("matched_notes").is_none());

    let dirty = vec!["src/auth.rs".to_owned(), "crates/auth/lib.rs".to_owned()];
    let w_dirty = app
        .wakeup_with_options(WakeupOptions {
            max_tokens: 500,
            repo_filter: Some("svc"),
            dirty_paths: &dirty,
            max_recall_items: 5,
            max_recall_bytes: 1200,
            include_historical: false,
        })
        .expect("dirty wakeup");
    let matched = w_dirty["wakeup"]["matched_notes"].as_array().unwrap();
    let m_paths: Vec<(&str, &str)> = matched
        .iter()
        .map(|m| {
            (
                m["path"].as_str().unwrap(),
                m["matched_by"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        m_paths,
        vec![
            ("decisions/auth-v2-accepted.md", "code_ref"),
            ("playbooks/glob-guide.md", "path_glob"),
            ("facts/module-fact.md", "module"),
        ]
    );
    assert!(
        app.wakeup_with_options(WakeupOptions {
            max_tokens: 500,
            repo_filter: Some("svc"),
            dirty_paths: &["../escape.rs".to_owned()],
            max_recall_items: 5,
            max_recall_bytes: 1200,
            include_historical: false,
        })
        .is_err()
    );
}

#[test]
fn w48a_search_as_of_restores_past_and_hides_future() {
    let app = build_fpa_fixture_app();
    let s_past = app
        .search_with_options(
            "quasar_token_policy",
            Some("svc"),
            false,
            None,
            Some("2026-03-01"),
            false,
            10,
            0,
        )
        .expect("as_of search");
    let past_paths: Vec<&str> = s_past["search"]["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["path"].as_str().unwrap())
        .collect();
    assert_eq!(past_paths, vec!["decisions/auth-v1.md"]);

    let too_many: Vec<String> = (0..=crate::fpa::MAX_DIRTY_PATHS)
        .map(|i| format!("src/f{i}.rs"))
        .collect();
    assert!(crate::fpa::normalize_dirty_paths(&too_many).is_err());
}

#[test]
fn w48a_orthogonal_historical_and_exclude_proposed_work_together() {
    let app = build_fpa_fixture_app();
    let ortho = FpaOptions {
        include_historical: true,
        exclude_proposed: true,
    };
    let s_ortho = app
        .search_with_fpa_options(
            "quasar_token_policy",
            Some("svc"),
            false,
            None,
            None,
            false,
            ortho,
            10,
            0,
        )
        .expect("orthogonal search");
    let ortho_paths: Vec<&str> = s_ortho["search"]["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["path"].as_str().unwrap())
        .collect();
    assert!(ortho_paths.contains(&"decisions/auth-v1.md"));
    assert!(ortho_paths.contains(&"facts/stale-note.md"));
    assert!(!ortho_paths.contains(&"decisions/auth-v2-proposed.md"));

    let c_ortho = app
        .context_with_fpa(
            ContextOptions {
                query: "quasar_token_policy",
                repo: Some("svc"),
                max_notes: 5,
                max_chars_per_note: 1200,
                max_tokens: None,
                if_none_match: None,
                strategy: ContextStrategy::V2,
                criterion: None,
                as_of: None,
            },
            ortho,
        )
        .expect("orthogonal context");
    let c_paths: Vec<&str> = c_ortho["context"]["fragments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["path"].as_str().unwrap())
        .collect();
    assert!(!c_paths.contains(&"decisions/auth-v2-proposed.md"));
}

#[test]
fn wave53_wakeup_matched_notes_reports_total_and_truncated_and_trace_ctx_and_coalesce() {
    let app = build_fpa_fixture_app();
    let w = app
        .wakeup_with_options(WakeupOptions {
            max_tokens: 500,
            repo_filter: Some("svc"),
            dirty_paths: &["src/auth.rs".to_owned()],
            include_historical: true,
            max_recall_items: 1,
            max_recall_bytes: 2048,
        })
        .expect("wakeup with dirty_paths");
    let total = w["wakeup"]["matched_notes_total"].as_u64().unwrap();
    let shown = w["wakeup"]["matched_notes"].as_array().unwrap().len() as u64;
    let truncated = w["wakeup"]["matched_notes_truncated"].as_bool().unwrap();
    assert!(total >= shown);
    assert_eq!(truncated, total > shown);

    // trace_ctx restores previous value cleanly across nested scopes.
    assert_eq!(crate::trace_ctx::current_trace_id(), None);
    crate::trace_ctx::with_trace_id(Some("http-1-1".to_owned()), || {
        assert_eq!(
            crate::trace_ctx::current_trace_id().as_deref(),
            Some("http-1-1")
        );
        crate::trace_ctx::with_trace_id(Some("http-1-2".to_owned()), || {
            assert_eq!(
                crate::trace_ctx::current_trace_id().as_deref(),
                Some("http-1-2")
            );
        });
        assert_eq!(
            crate::trace_ctx::current_trace_id().as_deref(),
            Some("http-1-1")
        );
    });
    assert_eq!(crate::trace_ctx::current_trace_id(), None);

    // refresh_snapshot_if_changed coalesces unchanged self-echoes without bumping generation.
    let gen_before = app.generation();
    let (_, after, swapped) = app
        .refresh_snapshot_if_changed(false, |prev, next_gen| -> Result<_, crate::StoreError> {
            let mut cloned = prev.clone();
            cloned.generation = next_gen;
            Ok(cloned)
        })
        .expect("coalesce unchanged echo");
    assert!(!swapped, "unchanged snapshot echo must not swap");
    assert_eq!(after.generation, gen_before);
    assert_eq!(app.generation(), gen_before);

    // Optional timed refresh short-circuits Ok(None) without cloning or bumping generation.
    let (_, after_opt, swapped_opt, _timing) = app
        .refresh_snapshot_if_changed_optional_timed(false, |_, _| -> Result<_, crate::StoreError> {
            Ok(None)
        })
        .expect("optional unchanged short-circuit");
    assert!(!swapped_opt);
    assert_eq!(after_opt.generation, gen_before);
    assert_eq!(app.generation(), gen_before);
}

#[test]
fn wave54_in_flight_mutation_guard_coordinates_watcher_deterministically() {
    use std::sync::{Arc, Barrier};
    use std::time::Duration;

    let app = Arc::new(build_fpa_fixture_app());
    assert!(app.wait_for_in_flight_mutations(Duration::from_millis(50)));

    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let app_t = Arc::clone(&app);
    let entered_t = Arc::clone(&entered);
    let release_t = Arc::clone(&release);

    let handle = std::thread::spawn(move || {
        let _outer = app_t.begin_in_flight_mutation();
        let _nested = app_t.begin_in_flight_mutation();
        entered_t.wait();
        release_t.wait();
        drop(_nested);
        // Outer guard still active until thread exits.
    });

    entered.wait();
    // Zero-duration wait times out cleanly while the guard is held.
    assert!(!app.wait_for_in_flight_mutations(Duration::ZERO));
    release.wait();
    // Bounded wait drains cleanly once both nested guards drop.
    assert!(app.wait_for_in_flight_mutations(Duration::from_secs(2)));
    handle.join().expect("mutation guard thread");
}

struct BarrierWriteStore {
    inner: MemStore,
    entered: std::sync::Arc<std::sync::Barrier>,
    release: std::sync::Arc<std::sync::Barrier>,
}

impl crate::WorkspaceStore for BarrierWriteStore {
    fn read_exact(
        &self,
        locator: &Locator,
    ) -> Result<(Vec<u8>, tb_contracts::EvidenceReceipt), crate::StoreError> {
        self.inner.read_exact(locator)
    }

    fn commit_verified(
        &self,
        intent: tb_contracts::WriteIntent<tb_contracts::CasVerified>,
    ) -> Result<String, crate::StoreError> {
        self.inner.commit_verified(intent)
    }

    fn write_file_cas(
        &self,
        locator: &Locator,
        _expected_hash: &str,
        content: &str,
        _commit_message: &str,
    ) -> Result<crate::MutationReceipt, crate::StoreError> {
        self.entered.wait();
        self.release.wait();
        let bytes = content.as_bytes();
        Ok(crate::MutationReceipt {
            repo: locator.repo.clone(),
            path: locator.path.clone(),
            sha256: tb_contracts::RevisionDigest::of_bytes(bytes).to_hex(),
            hash: tb_contracts::WriteGuardHash::of_bytes(bytes).to_hex(),
            commit: None,
        })
    }

    fn reload_snapshot(
        &self,
        _next_generation: Generation,
    ) -> Result<Option<crate::VaultSnapshot>, crate::StoreError> {
        Ok(None)
    }
}

#[test]
fn wave55_direct_mutator_holds_in_flight_guard_across_store_write() {
    use std::sync::{Arc, Barrier};
    use std::time::Duration;

    let entries = FIXTURE_NOTES
        .iter()
        .map(|(path, body)| (Locator::new("svc", *path).unwrap(), (*body).to_owned()))
        .collect();
    let inner = MemStore::new(entries);
    let snap = inner.build_snapshot(Generation(1));
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let app = Arc::new(App::new(
        BarrierWriteStore {
            inner,
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        },
        snap,
    ));
    let target_loc = Locator::new("svc", "facts/module-fact.md").unwrap();
    let expected_hash = app.snapshot().files[&target_loc].short_hash.clone();

    let app_t = Arc::clone(&app);
    let handle = std::thread::spawn(move || {
        app_t
            .assign_block_id(
                &target_loc,
                &expected_hash,
                "w55-blk",
                crate::BlockTarget::LastLine,
                None,
            )
            .expect("direct assign_block_id succeeds");
    });

    entered.wait();
    assert!(!app.wait_for_in_flight_mutations(Duration::ZERO));
    release.wait();
    assert!(app.wait_for_in_flight_mutations(Duration::from_secs(2)));
    handle.join().expect("direct mutator thread");
}
