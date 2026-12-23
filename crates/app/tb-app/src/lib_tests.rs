use std::collections::HashSet;

use tb_syntax::FrontmatterValue;

use super::*;

struct NoopStore;
impl WorkspaceStore for NoopStore {
    fn read_exact(&self, _locator: &Locator) -> Result<(Vec<u8>, EvidenceReceipt), StoreError> {
        Err(StoreError::NotFound("noop".into()))
    }
    fn commit_verified(&self, _intent: WriteIntent<CasVerified>) -> Result<String, StoreError> {
        Err(StoreError::Unsupported("noop".into()))
    }
}

#[test]
fn app_blast_radius_health_grade_and_preview_mutation_enforce_repo_scope() {
    let mut snap = VaultSnapshot::empty();
    for repo in ["own", "secret"] {
        Arc::make_mut(&mut snap.members).insert(
            repo.to_owned(),
            MemberMeta {
                repo: repo.to_owned(),
                root: format!("/{repo}"),
                role: "own".into(),
                deps: Vec::new(),
            },
        );
    }
    let own_core = Locator::new("own", "core.md").unwrap();
    let own_dep = Locator::new("own", "dep.md").unwrap();
    let rev_dep = Locator::new("secret", "leak.md").unwrap();
    for (loc, raw) in [
        (own_core.clone(), "---\nstatus: current\n---\n# Core\n"),
        // Includes a cross-repo link `[[classified::secret]]` targeting a revoked repo:
        // under `repo_filter = Some("own")`, this MUST NOT act as an existence oracle!
        (
            own_dep.clone(),
            "---\nstatus: deprecated\n---\nSee [[core]] and [[classified::secret]].\n",
        ),
        (
            rev_dep.clone(),
            "See [[core::own]] and [[broken-secret]].\n",
        ),
    ] {
        let doc = tb_syntax::parse_document(raw.as_bytes()).unwrap();
        let stem = file_stem(&loc.path).to_owned();
        snap.path_index
            .insert((loc.repo.clone(), loc.path.clone()), loc.clone());
        snap.stem_index
            .entry((loc.repo.clone(), stem))
            .or_default()
            .push(loc.clone());
        snap.files.insert(
            loc.clone(),
            Arc::new(IndexedFile {
                locator: loc,
                sha256: RevisionDigest::of_bytes(raw.as_bytes()),
                short_hash: "abcd1234".into(),
                size_bytes: raw.len(),
                raw_text: raw.into(),
                doc,
                description: None,
                declared_type: None,
            }),
        );
    }
    snap.graph = Arc::new(TypedLinkGraph::build(
        vec![own_core.clone(), own_dep.clone(), rev_dep.clone()],
        &[
            (
                own_dep.clone(),
                own_core.clone(),
                tb_syntax::EdgeKind::Navigational,
            ),
            (
                rev_dep.clone(),
                own_core.clone(),
                tb_syntax::EdgeKind::Navigational,
            ),
        ],
    ));

    let app = App::new(NoopStore, snap);

    // Scoped to `own`: sees only own/dep.md (fan_in=1), 0 broken links (revoked cross-repo target
    // `classified::secret` is NOT probed as an existence oracle!).
    let br = app
        .blast_radius(&own_core, 3, Some("own"), 50)
        .expect("scoped blast_radius");
    assert_eq!(br["blast_radius"]["fan_in"], json!(1));
    assert_eq!(br["blast_radius"]["lower_bound"], json!(false));
    assert_eq!(br["blast_radius"]["risk_level"], json!("low"));

    // Unscoped workspace-wide blast radius sees both dependents AND unresolved links -> lower_bound=true -> medium.
    let br_all = app
        .blast_radius(&own_core, 3, None, 50)
        .expect("unscoped blast_radius");
    assert_eq!(br_all["blast_radius"]["fan_in"], json!(2));
    assert_eq!(br_all["blast_radius"]["lower_bound"], json!(true));
    assert_eq!(br_all["blast_radius"]["risk_level"], json!("medium"));

    // Scoped health grade counts only 2 nodes in `own`, 0 broken links, 1/2 degraded (`deprecated`) freshness.
    let hg = app.health_grade(Some("own")).expect("scoped health_grade");
    assert_eq!(hg["health_grade"]["node_count"], json!(2));
    assert_eq!(hg["health_grade"]["broken_links"], json!(0));
    let fresh_axis = hg["health_grade"]["axes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == "freshness_hygiene")
        .unwrap();
    assert_eq!(fresh_axis["score"], json!(0.5));

    // preview_mutation includes blast_radius payload both on existing and missing targets.
    let mut p_args = serde_json::Map::new();
    p_args.insert("op".into(), json!("delete_file"));
    p_args.insert("repo".into(), json!("own"));
    p_args.insert("path".into(), json!("core.md"));
    let prev = app.preview_mutation(&p_args).expect("preview_mutation");
    assert_eq!(prev["preview_mutation"]["blast_radius"]["fan_in"], json!(2));

    let mut missing_w = serde_json::Map::new();
    missing_w.insert("op".into(), json!("write_file"));
    missing_w.insert("repo".into(), json!("own"));
    missing_w.insert("path".into(), json!("missing.md"));
    missing_w.insert("content".into(), json!("hi"));
    let prev_missing = app
        .preview_mutation(&missing_w)
        .expect("missing write_file");
    assert_eq!(
        prev_missing["preview_mutation"]["would_succeed"],
        json!(false)
    );
    assert_eq!(
        prev_missing["preview_mutation"]["blast_radius"]["target_present"],
        json!(false)
    );
}

#[test]
fn wave13_speculative_overlay_rationale_projection_and_cochange_context() {
    struct Wave13Store {
        files: BTreeMap<Locator, Vec<u8>>,
        decisions: Vec<ReviewDecision>,
        commits: Vec<Vec<Locator>>,
    }
    impl WorkspaceStore for Wave13Store {
        fn read_exact(&self, locator: &Locator) -> Result<(Vec<u8>, EvidenceReceipt), StoreError> {
            let bytes = self
                .files
                .get(locator)
                .cloned()
                .ok_or_else(|| StoreError::NotFound(locator.path.clone()))?;
            let sha256 = RevisionDigest::of_bytes(&bytes);
            let write_guard = tb_contracts::WriteGuardHash::of_bytes(&bytes);
            let len = bytes.len();
            Ok((
                bytes,
                EvidenceReceipt {
                    locator: locator.clone(),
                    sha256,
                    write_guard,
                    total_bytes: len,
                    byte_start: 0,
                    byte_end: len,
                    truncated: false,
                    generation: Generation(1),
                },
            ))
        }
        fn commit_verified(&self, _intent: WriteIntent<CasVerified>) -> Result<String, StoreError> {
            Err(StoreError::Unsupported("noop".into()))
        }
        fn load_review_decisions(&self) -> Result<Vec<ReviewDecision>, StoreError> {
            Ok(self.decisions.clone())
        }
        fn load_cochange_commits(
            &self,
            _repo_filter: Option<&str>,
            _max_commits: usize,
        ) -> Result<Vec<Vec<Locator>>, StoreError> {
            Ok(self.commits.clone())
        }
    }

    let mut snap = VaultSnapshot::empty();
    snap.generation = Generation(1);
    Arc::make_mut(&mut snap.members).insert(
        "own".into(),
        MemberMeta {
            repo: "own".into(),
            root: "/tmp/own".into(),
            role: "primary".into(),
            deps: vec![],
        },
    );
    Arc::make_mut(&mut snap.members).insert(
        "secret".into(),
        MemberMeta {
            repo: "secret".into(),
            root: "/tmp/secret".into(),
            role: "dependency".into(),
            deps: vec![],
        },
    );

    let loc_core = Locator::new("own", "core.md").unwrap();
    let loc_dep = Locator::new("own", "dep.md").unwrap();
    let loc_fix = Locator::new("own", "error-fix-lock.md").unwrap();
    let loc_co = Locator::new("own", "cochanged.md").unwrap();
    let loc_sec = Locator::new("secret", "secret-ref.md").unwrap();

    let entries = [
        (
            loc_core.clone(),
            "---\ndescription: Core locking protocol\n---\nCore locking specification and invariants.\n",
            None,
        ),
        (
            loc_dep.clone(),
            "---\ndescription: Consumer referencing core\n---\nLinks [[core]] and [[missing-target]].\n",
            None,
        ),
        (
            loc_fix.clone(),
            "---\ntype: error-fix\ndescription: Deadlock fix for core locking\n---\nSee [[core]]. Always acquire write.lock first.\n",
            Some("error-fix"),
        ),
        (
            loc_co.clone(),
            "---\ndescription: Companion runtime note\n---\nUnlinked companion edited in the same commits.\n",
            None,
        ),
        (
            loc_sec.clone(),
            "---\ndescription: Secret consumer\n---\nLinks [[core::own]].\n",
            None,
        ),
    ];

    let mut raw_map = BTreeMap::new();
    for (loc, raw, dtype) in &entries {
        let doc = tb_syntax::parse_document(raw.as_bytes()).unwrap();
        let stem = file_stem(&loc.path).to_owned();
        snap.path_index
            .insert((loc.repo.clone(), loc.path.clone()), loc.clone());
        if let Some(no_ext) = loc.path.strip_suffix(".md") {
            snap.path_index
                .insert((loc.repo.clone(), no_ext.to_owned()), loc.clone());
        }
        snap.stem_index
            .entry((loc.repo.clone(), stem))
            .or_default()
            .push(loc.clone());
        let description = doc
            .frontmatter
            .as_ref()
            .and_then(|fm| match fm.get("description") {
                Some(FrontmatterValue::String(s)) => Some(s.clone()),
                _ => None,
            });
        raw_map.insert(loc.clone(), raw.as_bytes().to_vec());
        snap.files.insert(
            loc.clone(),
            Arc::new(IndexedFile {
                locator: loc.clone(),
                sha256: RevisionDigest::of_bytes(raw.as_bytes()),
                short_hash: tb_contracts::WriteGuardHash::of_bytes(raw.as_bytes()).to_hex(),
                size_bytes: raw.len(),
                raw_text: (*raw).into(),
                doc,
                description,
                declared_type: dtype.map(str::to_owned),
            }),
        );
    }

    snap.graph = Arc::new(TypedLinkGraph::build(
        vec![
            loc_core.clone(),
            loc_dep.clone(),
            loc_fix.clone(),
            loc_co.clone(),
            loc_sec.clone(),
        ],
        &[
            (
                loc_dep.clone(),
                loc_core.clone(),
                tb_syntax::EdgeKind::Navigational,
            ),
            (
                loc_fix.clone(),
                loc_core.clone(),
                tb_syntax::EdgeKind::Navigational,
            ),
            (
                loc_sec.clone(),
                loc_core.clone(),
                tb_syntax::EdgeKind::Navigational,
            ),
        ],
    ));
    snap.search =
        Arc::new(SearchIndex::build(snap.files.iter().map(|(l, f)| {
            (l.clone(), f.body(), f.description.as_deref().unwrap_or(""))
        })));

    let store = Wave13Store {
        files: raw_map,
        decisions: vec![ReviewDecision {
            id: "c_core_lock".into(),
            target_kind: "conflict".into(),
            decision: "accept".into(),
            rationale: "Keep core.md write.lock ordering as canonical.".into(),
            decided_at: "unix:1700000000".into(),
            principal: Some("architect".into()),
            evidence_fingerprint: None,
            wording_revision: None,
        }],
        commits: vec![
            vec![loc_core.clone(), loc_co.clone()],
            vec![loc_core.clone(), loc_co.clone()],
            vec![loc_core.clone(), loc_co.clone()],
        ],
    };
    let app = App::new(store, snap);

    // 1. Speculative overlay on `delete_file(own/core.md)` scoped to `own`:
    //    breaks own/dep.md + own/error-fix-lock.md (2 newly broken), never leaks secret/secret-ref.md!
    let mut del_args = serde_json::Map::new();
    del_args.insert("op".into(), json!("delete_file"));
    del_args.insert("repo".into(), json!("own"));
    del_args.insert("path".into(), json!("core.md"));
    del_args.insert("scope_repo".into(), json!("own"));
    let prev_del = app
        .preview_mutation(&del_args)
        .expect("scoped delete preview");
    let ov = &prev_del["preview_mutation"]["speculative_overlay"];
    assert_eq!(ov["zero_clone"], json!(true));
    assert_eq!(ov["newly_broken_links_total"], json!(2));
    assert_eq!(ov["net_broken_links_delta"], json!(2));
    assert!(
        ov["newly_broken_links"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["source_repo"] == "own")
    );

    // 2. Speculative overlay on `create_file(own/sub/core.md)` detects newly ambiguous stem `own::core`
    //    and `create_file(own/missing-target.md)` resolves previously broken link!
    let mut amb_args = serde_json::Map::new();
    amb_args.insert("op".into(), json!("create_file"));
    amb_args.insert("repo".into(), json!("own"));
    amb_args.insert("path".into(), json!("sub/core.md"));
    amb_args.insert("content".into(), json!("# Duplicate stem\n"));
    let prev_amb = app
        .preview_mutation(&amb_args)
        .expect("ambiguous stem preview");
    assert!(
        prev_amb["preview_mutation"]["speculative_overlay"]["newly_ambiguous_stems"]
            .as_array()
            .unwrap()
            .contains(&json!("own::core"))
    );

    let mut fix_args = serde_json::Map::new();
    fix_args.insert("op".into(), json!("create_file"));
    fix_args.insert("repo".into(), json!("own"));
    fix_args.insert("path".into(), json!("missing-target.md"));
    fix_args.insert("content".into(), json!("# Now exists\n"));
    let prev_fix = app
        .preview_mutation(&fix_args)
        .expect("resolve broken preview");
    assert_eq!(
        prev_fix["preview_mutation"]["speculative_overlay"]["resolved_broken_links_total"],
        json!(1)
    );
    assert_eq!(
        prev_fix["preview_mutation"]["speculative_overlay"]["net_broken_links_delta"],
        json!(-1)
    );

    // B6 + NB3: renaming `dep.md` (which already contains `[[missing-target]]`) to `archive/dep.md`
    // must NOT flag pre-existing `[[missing-target]]` as newly broken, and must report new_path & bytes_after.
    let mut ren_args = serde_json::Map::new();
    ren_args.insert("op".into(), json!("rename"));
    ren_args.insert("repo".into(), json!("own"));
    ren_args.insert("path".into(), json!("dep.md"));
    ren_args.insert("new_path".into(), json!("archive/dep.md"));
    let prev_ren = app.preview_mutation(&ren_args).expect("rename preview");
    assert_eq!(
        prev_ren["preview_mutation"]["new_path"],
        json!("archive/dep.md")
    );
    assert!(
        prev_ren["preview_mutation"]["bytes_after"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert!(prev_ren["preview_mutation"]["next_hash"].is_string());
    assert_eq!(
        prev_ren["preview_mutation"]["speculative_overlay"]["newly_broken_links_total"],
        json!(0)
    );
    assert_eq!(
        prev_ren["preview_mutation"]["speculative_overlay"]["net_broken_links_delta"],
        json!(0)
    );

    // B6: adding a second duplicate `[[missing-target]]` must agree between newly_broken_links_total (+1)
    // and net_broken_links_delta (+1).
    let mut dup_args = serde_json::Map::new();
    dup_args.insert("op".into(), json!("write_file"));
    dup_args.insert("repo".into(), json!("own"));
    dup_args.insert("path".into(), json!("dep.md"));
    dup_args.insert(
        "content".into(),
        json!("Links [[core]], [[missing-target]], and [[missing-target]].\n"),
    );
    let prev_dup = app
        .preview_mutation(&dup_args)
        .expect("dup broken link preview");
    assert_eq!(
        prev_dup["preview_mutation"]["speculative_overlay"]["newly_broken_links_total"],
        json!(1)
    );
    assert_eq!(
        prev_dup["preview_mutation"]["speculative_overlay"]["net_broken_links_delta"],
        json!(1)
    );

    // 3. Rationale projection + v2_cochange vs v2 ablation in `tb_context`
    //    (unrestricted sees BOTH error-fix note AND review-decision; repo-scoped sees ONLY
    //    same-repo error-fix note per Rule #18; v2_cochange pulls in unlinked cochanged.md
    //    while v2 without cochange does not).
    let ctx_v2_only = app
        .context_with_options(ContextOptions {
            query: "core locking protocol",
            repo: None,
            max_notes: 5,
            max_chars_per_note: 1200,
            max_tokens: None,
            if_none_match: None,
            strategy: ContextStrategy::V2,
            criterion: None,
            as_of: None,
        })
        .expect("v2 context");
    assert!(
        !ctx_v2_only["context"]["fragments"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["path"] == "cochanged.md"),
        "plain v2 without cochange should not reach unlinked cochanged.md"
    );

    let ctx_all = app
        .context_with_options(ContextOptions {
            query: "core locking protocol",
            repo: None,
            max_notes: 5,
            max_chars_per_note: 1200,
            max_tokens: None,
            if_none_match: None,
            strategy: ContextStrategy::V2Cochange,
            criterion: None,
            as_of: None,
        })
        .expect("v2_cochange context");
    assert_eq!(ctx_all["context"]["ppr"]["cochange_edges_used"], json!(1));
    let hints_all = ctx_all["context"]["rationale_hints"].as_array().unwrap();
    assert!(
        hints_all
            .iter()
            .any(|h| h["source"] == "review_decision" && h["id"] == "c_core_lock"),
        "expected review decision rationale hint in unrestricted context"
    );
    let frags = ctx_all["context"]["fragments"].as_array().unwrap();
    assert!(
        frags.iter().any(|f| f["path"] == "cochanged.md"),
        "v2_cochange PPR should pull in unlinked cochanged.md companion"
    );

    let ctx_scoped = app
        .context_with_options(ContextOptions {
            query: "core locking protocol",
            repo: Some("own"),
            max_notes: 2,
            max_chars_per_note: 1200,
            max_tokens: None,
            if_none_match: None,
            strategy: ContextStrategy::V2,
            criterion: None,
            as_of: None,
        })
        .expect("scoped v2 context");
    let hints_scoped = ctx_scoped["context"]["rationale_hints"].as_array().unwrap();
    assert!(
        hints_scoped
            .iter()
            .all(|h| h["source"] != "review_decision"),
        "Rule #18: repo-scoped context must not project unscoped workspace review decisions"
    );

    // 4. Wave 19: AppDispatcher schema-key parity (`pattern` for grep, `type` for type/subtypes)
    //    and Rule #18 repo-scoped graph/link reads never leak `secret` repo!
    let grep_pat = app
        .call_read(
            "grep",
            json!({ "repo": "own", "pattern": "core" })
                .as_object()
                .unwrap(),
        )
        .expect("grep with schema key 'pattern'");
    assert!(grep_pat["grep"]["matches"].is_array());

    let refs_scoped = app
        .call_read(
            "references",
            json!({ "repo": "own", "path": "core.md", "scope_repo": "own" })
                .as_object()
                .unwrap(),
        )
        .expect("scoped references");
    assert!(
        !serde_json::to_string(&refs_scoped)
            .unwrap()
            .contains("secret"),
        "Rule #18: scoped references leaked secret repo: {refs_scoped}"
    );

    let nb_scoped = app
        .call_read(
            "neighborhood",
            json!({ "repo": "own", "path": "core.md", "depth": 2, "scope_repo": "own" })
                .as_object()
                .unwrap(),
        )
        .expect("scoped neighborhood");
    assert!(
        !serde_json::to_string(&nb_scoped)
            .unwrap()
            .contains("secret"),
        "Rule #18: scoped neighborhood leaked secret repo: {nb_scoped}"
    );

    let flw_revoked = app
        .call_read(
            "follow",
            json!({ "repo": "own", "target": "secret-ref::secret", "scope_repo": "own" })
                .as_object()
                .unwrap(),
        )
        .expect("scoped follow");
    assert_eq!(flw_revoked["follow"]["status"], json!("unresolved"));
}

#[test]
fn instances_of_resolves_qualified_govern_types_and_scoped_schema_reads() {
    let mut registry = SchemaRegistry::new();
    registry.add_dep("vault", "tb-govern");
    registry.add_dep("public", "revoked");
    let insert_type = |reg: &mut SchemaRegistry, repo: &str, name: &str, ext: Option<&str>| {
        let yaml = match ext {
            Some(parent) => format!("extends: {parent}\nfields:\n  tldr: String\n"),
            None => "fields:\n  tldr: String\n".to_owned(),
        };
        let def = tb_schema::parse_type_def(repo, name, &yaml).unwrap();
        reg.insert(def);
    };
    insert_type(&mut registry, "tb-govern", "finding", None);
    insert_type(&mut registry, "tb-govern", "finding.open", Some("finding"));
    insert_type(&mut registry, "public", "base", None);
    insert_type(&mut registry, "public", "pub_child", Some("base"));
    insert_type(&mut registry, "revoked", "secret_type", None);
    insert_type(&mut registry, "revoked", "rev_child", Some("base::public"));

    let mut files = BTreeMap::new();
    let loc_f = Locator::new("vault", "gov/f1.md").unwrap();
    let raw_f = "---\ntype: finding.open\ntldr: Drift\n---\nBody\n";
    files.insert(
        loc_f.clone(),
        Arc::new(IndexedFile {
            locator: loc_f,
            size_bytes: raw_f.len(),
            raw_text: raw_f.into(),
            sha256: RevisionDigest::of_bytes(raw_f.as_bytes()),
            short_hash: tb_contracts::WriteGuardHash::of_bytes(raw_f.as_bytes()).to_hex(),
            declared_type: Some("finding.open".to_owned()),
            description: Some("Drift".to_owned()),
            doc: tb_syntax::parse_document(raw_f.as_bytes()).unwrap(),
        }),
    );
    let snap = VaultSnapshot {
        generation: Generation(1),
        members: Arc::new(BTreeMap::from([
            (
                "vault".to_owned(),
                MemberMeta {
                    repo: "vault".to_owned(),
                    root: "/tmp/vault".to_owned(),
                    role: "own".to_owned(),
                    deps: vec!["tb-govern".to_owned()],
                },
            ),
            (
                "tb-govern".to_owned(),
                MemberMeta {
                    repo: "tb-govern".to_owned(),
                    root: "/tmp/tb-govern".to_owned(),
                    role: "dependency".to_owned(),
                    deps: Vec::new(),
                },
            ),
            (
                "public".to_owned(),
                MemberMeta {
                    repo: "public".to_owned(),
                    root: "/tmp/public".to_owned(),
                    role: "own".to_owned(),
                    deps: vec!["revoked".to_owned()],
                },
            ),
            (
                "revoked".to_owned(),
                MemberMeta {
                    repo: "revoked".to_owned(),
                    root: "/tmp/revoked".to_owned(),
                    role: "own".to_owned(),
                    deps: Vec::new(),
                },
            ),
        ])),
        files,
        registry: Arc::new(registry),
        ..VaultSnapshot::empty()
    };
    let app = App::new(NoopStore, snap);

    // 1. Qualified `finding.open::tb-govern` resolves notes declaring `type: finding.open`!
    let qual = app.instances_of(None, "finding.open::tb-govern", 50, 0);
    assert_eq!(qual["total"], 1);
    assert_eq!(qual["instances_of"][0]["path"], "gov/f1.md");

    // Subtype lookup works when `include_subtypes = true`.
    let parent_sub = app.instances_of_scoped(None, "finding::tb-govern", true, 50, 0, None);
    assert_eq!(parent_sub["total"], 1);

    // 2. Scoped schema reads reject `::revoked` and hide subtypes declared in `revoked`.
    let err_type = app
        .type_def_scoped("public", "secret_type::revoked", Some("public"))
        .unwrap_err();
    assert!(err_type.to_string().contains("policy/revoked"));

    let err_sub = app
        .subtypes_scoped("public", "secret_type::revoked", Some("public"))
        .unwrap_err();
    assert!(err_sub.to_string().contains("policy/revoked"));

    let subs = app
        .subtypes_scoped("public", "base", Some("public"))
        .expect("scoped subtypes");
    let subs_str = serde_json::to_string(&subs).unwrap();
    assert!(subs_str.contains("pub_child"));
    assert!(
        !subs_str.contains("rev_child") && !subs_str.contains("revoked"),
        "Rule #18: scoped subtypes leaked revoked subtype: {subs_str}"
    );

    let tree = app.type_tree_scoped(Some("public"), Some("public"));
    let tree_str = serde_json::to_string(&tree).unwrap();
    assert!(
        !tree_str.contains("rev_child") && !tree_str.contains("revoked"),
        "Rule #18: scoped type_tree leaked revoked subtype: {tree_str}"
    );

    let val_err = app
        .validate_value_scoped(
            "public",
            "secret_type::revoked",
            "tldr",
            &json!("x"),
            Some("public"),
        )
        .unwrap_err();
    assert!(val_err.to_string().contains("policy/revoked"));

    // B2: cross-repo extends + embedded TypeRef cannot leak revoked schema fields/enums.
    let mut reg_b2 = SchemaRegistry::new();
    reg_b2.add_dep("public", "revoked");
    reg_b2.insert(
        tb_schema::parse_type_def(
            "revoked",
            "secret_parent",
            "fields:\n  secret_enum: [classified_alpha, classified_beta]\n",
        )
        .unwrap(),
    );
    reg_b2.insert(
        tb_schema::parse_type_def(
            "revoked",
            "secret_embed",
            "fields:\n  secret_key: [tok_x, tok_y]\n",
        )
        .unwrap(),
    );
    reg_b2.insert(
        tb_schema::parse_type_def(
            "public",
            "pub_ext",
            "extends: secret_parent::revoked\nfields:\n  title: String\n  nested: secret_embed::revoked\n",
        )
        .unwrap(),
    );
    let app_b2 = App::new(
        NoopStore,
        VaultSnapshot {
            registry: Arc::new(reg_b2),
            ..VaultSnapshot::empty()
        },
    );
    let td_b2 = app_b2
        .type_def_scoped("public", "pub_ext", Some("public"))
        .unwrap();
    let td_str = serde_json::to_string(&td_b2).unwrap();
    assert!(td_str.contains("\"title\""));
    assert!(!td_str.contains("secret_enum") && !td_str.contains("classified_alpha"));

    let vv_b2 = app_b2
        .validate_value_scoped("public", "pub_ext", "nested", &json!({}), Some("public"))
        .unwrap();
    assert_eq!(vv_b2["validate_value"]["valid"], false);
    let err_s = vv_b2["validate_value"]["error"].as_str().unwrap();
    assert!(err_s.contains("policy/revoked"));
    assert!(!err_s.contains("secret_key") && !err_s.contains("tok_x"));
}

#[test]
fn wakeup_scoped_injects_top3_corrections_obeys_budget_and_repo_isolation() {
    struct ReviewDecisionStore;
    impl WorkspaceStore for ReviewDecisionStore {
        fn read_exact(&self, _locator: &Locator) -> Result<(Vec<u8>, EvidenceReceipt), StoreError> {
            Err(StoreError::NotFound("noop".into()))
        }
        fn commit_verified(&self, _intent: WriteIntent<CasVerified>) -> Result<String, StoreError> {
            Err(StoreError::Unsupported("noop".into()))
        }
        fn load_review_decisions(&self) -> Result<Vec<ReviewDecision>, StoreError> {
            Ok(vec![ReviewDecision {
                id: "secret-review-id".into(),
                target_kind: "question".into(),
                decision: "dismiss".into(),
                rationale: "SECRET_DECISION_RATIONALE".into(),
                decided_at: "2026-11-29T00:00:00Z".into(),
                principal: Some("tester".into()),
                evidence_fingerprint: None,
                wording_revision: None,
            }])
        }
    }

    let insert_note =
        |snap: &mut VaultSnapshot, repo: &str, path: &str, raw: &str, decl_type: Option<&str>| {
            let loc = Locator::new(repo, path).unwrap();
            let doc = tb_syntax::parse_document(raw.as_bytes()).unwrap();
            let stem = file_stem(&loc.path).to_owned();
            snap.path_index
                .insert((loc.repo.clone(), loc.path.clone()), loc.clone());
            snap.stem_index
                .entry((loc.repo.clone(), stem))
                .or_default()
                .push(loc.clone());
            snap.files.insert(
                loc.clone(),
                Arc::new(IndexedFile {
                    locator: loc.clone(),
                    sha256: RevisionDigest::of_bytes(raw.as_bytes()),
                    short_hash: "abcd1234".into(),
                    size_bytes: raw.len(),
                    raw_text: raw.into(),
                    doc,
                    description: None,
                    declared_type: decl_type.map(str::to_owned),
                }),
            );
            loc
        };

    // (a) Clean vault: zero governance lines or JSON keys.
    let mut clean = VaultSnapshot::empty();
    Arc::make_mut(&mut clean.members).insert(
        "public".into(),
        MemberMeta {
            repo: "public".into(),
            root: "/public".into(),
            role: "own".into(),
            deps: Vec::new(),
        },
    );
    let p_base = insert_note(&mut clean, "public", "index.md", "# Index\n", None);
    clean.graph = Arc::new(TypedLinkGraph::build(vec![p_base.clone()], &[]));
    let clean_app = App::new(NoopStore, clean);
    let clean_res = clean_app.wakeup(500).unwrap();
    let clean_wk = &clean_res["wakeup"];
    assert!(clean_wk.get("governance").is_none());
    assert!(
        !clean_wk["digest"]
            .as_str()
            .unwrap()
            .contains("Active Governance")
    );

    // (b) 5 correction.open + 2 finding.open in `public` plus secret governance/hubs/diags in `secret`.
    let mut snap = VaultSnapshot::empty();
    for repo in ["public", "secret"] {
        Arc::make_mut(&mut snap.members).insert(
            repo.into(),
            MemberMeta {
                repo: repo.into(),
                root: format!("/{repo}"),
                role: "own".into(),
                deps: Vec::new(),
            },
        );
    }
    let pub_hub = insert_note(&mut snap, "public", "pub-hub.md", "# Pub Hub\n", None);
    let sec_hub = insert_note(&mut snap, "secret", "sec-hub.md", "# Secret Hub\n", None);
    let sec_leaf = insert_note(
        &mut snap,
        "secret",
        "sec-leaf.md",
        "See [[sec-hub]]\n",
        None,
    );

    // 5 open corrections with distinct recurs chains (including trimmed ` :: tb-govern` Debt #5).
    let c1 = insert_note(
        &mut snap,
        "public",
        "gov/c1.md",
        "---\ntype: correction.open :: tb-govern\ntldr: Re-read files after cargo fmt before edit_file\n---\n",
        Some("correction.open :: tb-govern"),
    );
    let c2 = insert_note(
        &mut snap,
        "public",
        "gov/c2.md",
        "---\ntype: correction.open::tb-govern\ntldr: Chain level 1\nrecurs:\n  - \"[[c1]]\"\n---\n",
        Some("correction.open::tb-govern"),
    );
    let c3 = insert_note(
        &mut snap,
        "public",
        "gov/c3.md",
        "---\ntype: correction.open::tb-govern\ntldr: Chain level 2\nrecurs:\n  - \"[[c2]]\"\n---\n",
        Some("correction.open::tb-govern"),
    );
    let c4 = insert_note(
        &mut snap,
        "public",
        "gov/c4.md",
        "---\ntype: correction.open::tb-govern\ntldr: Standalone correction alpha\n---\n",
        Some("correction.open::tb-govern"),
    );
    let c5 = insert_note(
        &mut snap,
        "public",
        "gov/c5.md",
        "---\ntype: correction.open::tb-govern\ntldr: Standalone correction beta\n---\n",
        Some("correction.open::tb-govern"),
    );
    let f1 = insert_note(
        &mut snap,
        "public",
        "gov/f1.md",
        "---\ntype: finding.open::tb-govern\ntldr: Finding one\n---\n",
        Some("finding.open::tb-govern"),
    );
    let f2 = insert_note(
        &mut snap,
        "public",
        "gov/f2.md",
        "---\ntype: finding.open::tb-govern\ntldr: Finding two\n---\n",
        Some("finding.open::tb-govern"),
    );
    let sec_corr = insert_note(
        &mut snap,
        "secret",
        "gov/secret-corr.md",
        "---\ntype: correction.open::tb-govern\ntldr: CLASSIFIED_SECRET_CORRECTION\n---\n",
        Some("correction.open::tb-govern"),
    );
    let sec_find = insert_note(
        &mut snap,
        "secret",
        "gov/secret-find.md",
        "---\ntype: finding.open::tb-govern\ntldr: CLASSIFIED_SECRET_FINDING\n---\n",
        Some("finding.open::tb-govern"),
    );

    Arc::make_mut(&mut snap.diagnostics).push(Diagnostic {
        repo: "secret".into(),
        path: "secret-diag.md".into(),
        byte_start: 0,
        code: "SEC_DIAG".into(),
        severity: tb_schema::Severity::Error,
        message: "CLASSIFIED_SECRET_DIAG".into(),
    });

    snap.graph = Arc::new(TypedLinkGraph::build(
        vec![
            pub_hub.clone(),
            sec_hub.clone(),
            sec_leaf.clone(),
            c1.clone(),
            c2.clone(),
            c3.clone(),
            c4.clone(),
            c5.clone(),
            f1,
            f2,
            sec_corr,
            sec_find,
        ],
        &[
            (c1, pub_hub.clone(), tb_syntax::EdgeKind::Navigational),
            (c2, pub_hub.clone(), tb_syntax::EdgeKind::Navigational),
            (sec_leaf, sec_hub, tb_syntax::EdgeKind::Navigational),
        ],
    ));

    let app = App::new(ReviewDecisionStore, snap);

    // (d) Rule #18 multi-repo scoped wakeup on `public` excludes all `secret` data & global review decisions.
    let scoped = app.wakeup_scoped(500, Some("public")).unwrap();
    let sw = &scoped["wakeup"];
    let sdigest = sw["digest"].as_str().unwrap();
    assert!(sdigest.contains("## Active Governance"));
    assert!(sdigest.contains("- open findings: 2 | open corrections: 5"));
    assert!(sdigest.contains("+2 more open correction(s)"));
    assert!(!sdigest.contains("secret"));
    assert!(!sdigest.contains("CLASSIFIED_SECRET"));
    assert!(!sdigest.contains("SECRET_DECISION_RATIONALE"));

    let gov = &sw["governance"];
    assert_eq!(gov["open_findings_count"], 2);
    assert_eq!(gov["open_corrections_count"], 5);
    let top = gov["top_corrections"].as_array().unwrap();
    assert_eq!(top.len(), 3);
    // Sorted by recurs_count DESC (c3=2, c2=1, c1=0), then locator ASC.
    assert_eq!(top[0]["path"], "gov/c3.md");
    assert_eq!(top[0]["recurs_count"], 2);
    assert_eq!(top[1]["path"], "gov/c2.md");
    assert_eq!(top[1]["recurs_count"], 1);
    assert_eq!(top[2]["path"], "gov/c1.md");
    assert_eq!(top[2]["recurs_count"], 0);

    // (c) Tight max_tokens=128 strictly respects budget and sets truncated=true.
    let tight = app.wakeup_scoped(128, Some("public")).unwrap();
    let tw = &tight["wakeup"];
    assert_eq!(tw["truncated"], true);
    assert!(tw["estimated_tokens"].as_u64().unwrap() <= 128);
    assert!(
        tw["digest"]
            .as_str()
            .unwrap()
            .contains("## Active Governance"),
        "Active Governance must sit right after Scale so it survives tight budgets"
    );

    // B3 regression: extreme small budgets (max_tokens = 0 and 10) must strictly satisfy
    // `estimated_tokens <= max_tokens` without overflowing via TRUNC_NOTICE.
    for tiny_budget in [0usize, 10] {
        let res = app.wakeup_scoped(tiny_budget, Some("public")).unwrap();
        let w = &res["wakeup"];
        assert_eq!(w["truncated"], true);
        assert!(
            w["estimated_tokens"].as_u64().unwrap() <= tiny_budget as u64,
            "estimated_tokens {} exceeded max_tokens {tiny_budget}",
            w["estimated_tokens"]
        );
        if tiny_budget == 0 {
            assert_eq!(w["digest"].as_str().unwrap(), "");
        }
    }
}

#[test]
fn t1_t2_post_write_diagnostics_bounded_sorted_scoped_and_adr0009_replay_identical() {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct MemMutStore {
        files: Mutex<BTreeMap<Locator, String>>,
        extra_diags: Mutex<Vec<Diagnostic>>,
        allow_reload: AtomicBool,
        members: BTreeMap<String, MemberMeta>,
    }

    impl MemMutStore {
        fn build_snapshot(&self, generation: Generation) -> VaultSnapshot {
            let mut snap = VaultSnapshot::empty();
            snap.generation = generation;
            snap.members = Arc::new(self.members.clone());
            let files = self.files.lock().unwrap();
            let mut locs = Vec::new();
            for (loc, raw) in files.iter() {
                let doc = tb_syntax::parse_document(raw.as_bytes()).unwrap();
                let stem = file_stem(&loc.path).to_owned();
                snap.path_index
                    .insert((loc.repo.clone(), loc.path.clone()), loc.clone());
                snap.stem_index
                    .entry((loc.repo.clone(), stem))
                    .or_default()
                    .push(loc.clone());
                let digest = RevisionDigest::of_bytes(raw.as_bytes());
                snap.files.insert(
                    loc.clone(),
                    Arc::new(IndexedFile {
                        locator: loc.clone(),
                        sha256: digest,
                        short_hash: digest.to_hex()[..8].to_owned(),
                        size_bytes: raw.len(),
                        raw_text: raw.as_str().into(),
                        doc,
                        description: None,
                        declared_type: None,
                    }),
                );
                locs.push(loc.clone());
            }
            snap.graph = Arc::new(TypedLinkGraph::build(locs, &[]));
            snap.diagnostics = Arc::new(self.extra_diags.lock().unwrap().clone());
            snap
        }
    }

    impl WorkspaceStore for MemMutStore {
        fn read_exact(&self, locator: &Locator) -> Result<(Vec<u8>, EvidenceReceipt), StoreError> {
            let files = self.files.lock().unwrap();
            let raw = files
                .get(locator)
                .ok_or_else(|| StoreError::NotFound(locator.path.clone()))?;
            let bytes = raw.as_bytes().to_vec();
            let sha256 = RevisionDigest::of_bytes(&bytes);
            let total_bytes = bytes.len();
            Ok((
                bytes,
                EvidenceReceipt {
                    locator: locator.clone(),
                    sha256,
                    write_guard: tb_contracts::WriteGuardHash::of_bytes(raw.as_bytes()),
                    total_bytes,
                    byte_start: 0,
                    byte_end: total_bytes,
                    truncated: false,
                    generation: Generation(1),
                },
            ))
        }

        fn commit_verified(&self, _intent: WriteIntent<CasVerified>) -> Result<String, StoreError> {
            Ok("deadbeef".into())
        }

        fn reload_snapshot(
            &self,
            next_generation: Generation,
        ) -> Result<Option<VaultSnapshot>, StoreError> {
            if !self.allow_reload.load(Ordering::SeqCst) {
                return Ok(None);
            }
            Ok(Some(self.build_snapshot(next_generation)))
        }

        fn create_file(
            &self,
            locator: &Locator,
            content: &str,
            _commit_message: &str,
        ) -> Result<MutationReceipt, StoreError> {
            let mut files = self.files.lock().unwrap();
            files.insert(locator.clone(), content.to_owned());
            let digest = RevisionDigest::of_bytes(content.as_bytes()).to_hex();
            Ok(MutationReceipt {
                repo: locator.repo.clone(),
                path: locator.path.clone(),
                hash: digest[..8].to_owned(),
                sha256: digest,
                commit: Some("c1".into()),
            })
        }

        fn write_file_cas(
            &self,
            locator: &Locator,
            _expected_hash: &str,
            content: &str,
            _commit_message: &str,
        ) -> Result<MutationReceipt, StoreError> {
            let mut files = self.files.lock().unwrap();
            files.insert(locator.clone(), content.to_owned());
            let digest = RevisionDigest::of_bytes(content.as_bytes()).to_hex();
            Ok(MutationReceipt {
                repo: locator.repo.clone(),
                path: locator.path.clone(),
                hash: digest[..8].to_owned(),
                sha256: digest,
                commit: Some("c2".into()),
            })
        }

        fn edit_file_cas(
            &self,
            locator: &Locator,
            _expected_hash: &str,
            old_str: &str,
            new_str: &str,
            _commit_message: &str,
        ) -> Result<MutationReceipt, StoreError> {
            let mut files = self.files.lock().unwrap();
            let cur = files
                .get(locator)
                .ok_or_else(|| StoreError::NotFound(locator.path.clone()))?
                .clone();
            if !cur.contains(old_str) {
                return Err(StoreError::InvalidEdit(
                    "target text not found in current file".into(),
                ));
            }
            let updated = cur.replacen(old_str, new_str, 1);
            files.insert(locator.clone(), updated.clone());
            let digest = RevisionDigest::of_bytes(updated.as_bytes()).to_hex();
            Ok(MutationReceipt {
                repo: locator.repo.clone(),
                path: locator.path.clone(),
                hash: digest[..8].to_owned(),
                sha256: digest,
                commit: Some("c3".into()),
            })
        }
    }

    // In-memory OutcomePort verifying ADR-0009 bit-identical replay including post_write_diagnostics.
    struct MemSession {
        req_id: String,
        saved: Arc<Mutex<BTreeMap<String, Value>>>,
    }
    impl OutcomeSession for MemSession {
        fn record_prepared(&mut self) -> Result<(), AppError> {
            Ok(())
        }
        fn finish_committed(self: Box<Self>, response: &Value) -> Result<(), AppError> {
            self.saved
                .lock()
                .unwrap()
                .insert(self.req_id.clone(), response.clone());
            Ok(())
        }
        fn finish_rejected(self: Box<Self>, _reason: &str) -> Result<(), AppError> {
            Ok(())
        }
        fn finish_unknown(self: Box<Self>) -> Result<(), AppError> {
            Ok(())
        }
    }
    struct ArcMemOutcomePort(Arc<Mutex<BTreeMap<String, Value>>>);
    impl OutcomePort for ArcMemOutcomePort {
        fn observe(&self, request_id: &str) -> Result<OutcomeObservation, AppError> {
            let present = self.0.lock().unwrap().contains_key(request_id);
            Ok(OutcomeObservation {
                enabled: true,
                present,
                request_id: request_id.to_owned(),
                state: if present { "committed" } else { "absent" }.to_owned(),
                replay: if present { "available" } else { "absent" }.to_owned(),
            })
        }
        fn begin_mutation(
            &self,
            request_id: &str,
            _verb: &str,
            _workspace: &str,
            _arguments: &Value,
            _preconditions: &Value,
        ) -> Result<OutcomeBegin, AppError> {
            if let Some(payload) = self.0.lock().unwrap().get(request_id).cloned() {
                return Ok(OutcomeBegin::Replay {
                    payload,
                    outcome_state: "committed",
                });
            }
            Ok(OutcomeBegin::Reserved(Box::new(MemSession {
                req_id: request_id.to_owned(),
                saved: Arc::clone(&self.0),
            })))
        }
    }

    let mut members = BTreeMap::new();
    for r in ["public", "revoked"] {
        members.insert(
            r.to_owned(),
            MemberMeta {
                repo: r.to_owned(),
                root: format!("/{r}"),
                role: "own".to_owned(),
                deps: Vec::new(),
            },
        );
    }
    let mut init_files = BTreeMap::new();
    init_files.insert(
        Locator::new("public", "a/dup.md").unwrap(),
        "# Dup A\n".to_owned(),
    );
    init_files.insert(
        Locator::new("public", "b/dup.md").unwrap(),
        "# Dup B\n".to_owned(),
    );
    init_files.insert(
        Locator::new("revoked", "secret.md").unwrap(),
        "# Secret\n".to_owned(),
    );

    let store = MemMutStore {
        files: Mutex::new(init_files),
        extra_diags: Mutex::new(Vec::new()),
        allow_reload: AtomicBool::new(true),
        members,
    };
    let initial_snap = store.build_snapshot(Generation(0));
    let outcomes = Arc::new(ArcMemOutcomePort(Arc::new(Mutex::new(BTreeMap::new()))));
    let app = App::with_outcomes(store, initial_snap, outcomes);

    // 1. Clean note -> post_write_diagnostics: [], total: 0, truncated: false.
    let clean_loc = Locator::new("public", "clean.md").unwrap();
    let clean_res = app
        .create_file(&clean_loc, "# Clean\n\nValid body.\n", None)
        .unwrap();
    assert_eq!(clean_res.payload["post_write_diagnostics"], json!([]));
    assert_eq!(clean_res.payload["post_write_diagnostics_total"], json!(0));
    assert_eq!(
        clean_res.payload["post_write_diagnostics_truncated"],
        json!(false)
    );

    // 2. Broken note with >20 warnings + 1 Error with >256-char UTF-8 message + ambiguous link:
    //    Error MUST sort first, capped at 20, message <= 256 chars, serialized < 8 KiB.
    let broken_loc = Locator::new("public", "broken.md").unwrap();
    let long_err_msg = format!("Ошибка схемы: {}", "я".repeat(320));
    app.store().extra_diags.lock().unwrap().push(Diagnostic {
        repo: "public".into(),
        path: "broken.md".into(),
        byte_start: 999,
        code: "missing-required-field".into(),
        severity: tb_schema::Severity::Error,
        message: long_err_msg,
    });
    let mut body = String::from("# Broken\n\nSee [[dup]] ");
    for i in 0..25 {
        body.push_str(&format!("[[missing-{i}]] "));
    }
    let req_id = "0123456789abcdef0123456789abcdef";
    let m1 = app
        .create_file_scoped(&broken_loc, &body, Some(req_id), Some("public"))
        .unwrap();
    let diags = m1.payload["post_write_diagnostics"].as_array().unwrap();
    assert_eq!(diags.len(), MAX_POST_WRITE_DIAGNOSTICS);
    assert_eq!(m1.payload["post_write_diagnostics_total"], json!(27)); // 1 err + 1 ambig + 25 unresolved
    assert_eq!(m1.payload["post_write_diagnostics_truncated"], json!(true));
    // Error sorted FIRST ahead of warnings despite byte_start=999!
    assert_eq!(diags[0]["severity"], "error");
    assert_eq!(diags[0]["code"], "missing-required-field");
    let capped_msg = diags[0]["message"].as_str().unwrap();
    assert!(capped_msg.chars().count() <= 256);
    assert!(capped_msg.ends_with("..."));
    // Contains ambiguous-link and unresolved-link warnings.
    assert!(diags.iter().any(|d| d["code"] == "ambiguous-link"));
    assert!(diags.iter().any(|d| d["code"] == "unresolved-link"));
    // Well under ADR-0009 64 KiB frame limit.
    assert!(serde_json::to_vec(&m1.payload).unwrap().len() < 8 * 1024);

    // ADR-0009 replay returns bit-for-bit identical payload including post_write_diagnostics!
    let m_replay = app
        .create_file_scoped(&broken_loc, &body, Some(req_id), Some("public"))
        .unwrap();
    assert!(m_replay.replayed);
    assert_eq!(m1.payload, m_replay.payload);

    // 3. Rule #18 isolation: writing a note with `[[secret::revoked]]` under scope_repo="public"
    //    must NEVER probe or emit a diagnostic revealing whether `revoked` exists or not.
    let iso_loc = Locator::new("public", "iso.md").unwrap();
    let iso_res = app
        .create_file_scoped(
            &iso_loc,
            "# Iso\n\nSee [[secret::revoked]] and [[nonexistent::revoked]].\n",
            None,
            Some("public"),
        )
        .unwrap();
    assert_eq!(iso_res.payload["post_write_diagnostics"], json!([]));

    // 4. KTD9 honesty: when reload_snapshot returns None, omit post_write_diagnostics* keys!
    app.store().allow_reload.store(false, Ordering::SeqCst);
    let edit_res = app
        .edit_file(&clean_loc, "abcd1234", "Valid body.", "Edited body.", None)
        .unwrap();
    let edit_obj = edit_res.payload.as_object().unwrap();
    assert!(edit_obj.contains_key("edit_file"));
    assert!(!edit_obj.contains_key("post_write_diagnostics"));
    assert!(!edit_obj.contains_key("post_write_diagnostics_total"));
    assert!(!edit_obj.contains_key("post_write_diagnostics_truncated"));

    // 5. B2: Unrestricted `batch_mutations` ignores caller-spoofed per-op `scope_repo`
    //    (so `[[missing::revoked]]` IS reported as unresolved when unrestricted).
    app.store().allow_reload.store(true, Ordering::SeqCst);
    let spoof_batch = app
        .batch_mutations(
            &[json!({
                "op": "create_file",
                "repo": "public",
                "path": "batch-spoof.md",
                "content": "# Batch Spoof\n\nSee [[missing::revoked]].\n",
                "scope_repo": "public"
            })],
            None,
        )
        .unwrap();
    let step0_diags = spoof_batch.payload["batch"]["results"][0]["post_write_diagnostics"]
        .as_array()
        .unwrap();
    assert!(
        step0_diags.iter().any(|d| d["code"] == "unresolved-link"),
        "unrestricted batch must ignore caller-spoofed per-op scope_repo: {step0_diags:?}"
    );

    // 6. B3: Large `batch_mutations` with ADR-0009 `request_id` trims per-step
    //    `post_write_diagnostics` arrays to stay <= MAX_DURABLE_RESPONSE_BYTES (48 KiB)
    //    while preserving counts + `post_write_diagnostics_truncated: true` and replay identity.
    let mut big_ops = Vec::new();
    let mut noisy_body = String::from("# Noisy\n\n");
    for j in 0..20 {
        noisy_body.push_str(&format!("[[very-long-missing-link-target-name-{j:02}]] "));
    }
    for i in 0..24 {
        big_ops.push(json!({
            "op": "create_file",
            "repo": "public",
            "path": format!("batch-big-{i:02}.md"),
            "content": noisy_body,
        }));
    }
    let batch_req_id = "fedcba9876543210fedcba9876543210";
    let b1 = app
        .batch_mutations(&big_ops, Some(batch_req_id))
        .expect("durable batch must cap payload under 48 KiB");
    let b1_bytes = serde_json::to_vec(&b1.payload).unwrap().len();
    assert!(
        b1_bytes <= MAX_DURABLE_RESPONSE_BYTES,
        "durable batch payload {b1_bytes} exceeded {MAX_DURABLE_RESPONSE_BYTES}"
    );
    let b1_results = b1.payload["batch"]["results"].as_array().unwrap();
    assert_eq!(b1_results.len(), 24);
    assert!(b1_results[0].get("post_write_diagnostics").is_none());
    assert_eq!(b1_results[0]["post_write_diagnostics_total"], json!(20));
    assert_eq!(
        b1_results[0]["post_write_diagnostics_truncated"],
        json!(true)
    );
    let b_replay = app.batch_mutations(&big_ops, Some(batch_req_id)).unwrap();
    assert!(b_replay.replayed);
    assert_eq!(b1.payload, b_replay.payload);
}

#[test]
fn t9_detect_gaps_include_mentions_opt_in_and_default_bit_identical() {
    let mut snap = VaultSnapshot::empty();
    Arc::make_mut(&mut snap.members).insert(
        "v".into(),
        MemberMeta {
            repo: "v".into(),
            root: "/v".into(),
            role: "own".into(),
            deps: Vec::new(),
        },
    );
    let insert_note = |snap: &mut VaultSnapshot, path: &str, raw: &str| {
        let loc = Locator::new("v", path).unwrap();
        let doc = tb_syntax::parse_document(raw.as_bytes()).unwrap();
        let digest = RevisionDigest::of_bytes(raw.as_bytes());
        snap.files.insert(
            loc.clone(),
            Arc::new(IndexedFile {
                locator: loc.clone(),
                sha256: digest,
                short_hash: digest.to_hex()[..8].to_owned(),
                size_bytes: raw.len(),
                raw_text: raw.into(),
                doc,
                description: None,
                declared_type: None,
            }),
        );
        loc
    };
    let l1 = insert_note(
        &mut snap,
        "a/photon-router.md",
        "# Photon Router\n\nRouting.\n",
    );
    // NB2: note with `# Python Comment` ONLY inside a fenced code block (and single-token stem)
    // must NOT extract the code comment as a title phrase!
    let l_code = insert_note(
        &mut snap,
        "a/snippet.md",
        "```python\n# Secret Code Comment\nprint(1)\n```\n\nBody text.\n",
    );
    let l2 = insert_note(
        &mut snap,
        "b/notes.md",
        "# Field Notes\n\nWe inspected the photon router latency and secret code comment carefully.\n",
    );
    snap.graph = Arc::new(TypedLinkGraph::build(
        vec![l1.clone(), l_code.clone(), l2.clone()],
        &[],
    ));
    let app = App::new(NoopStore, snap);

    // Default `detect_gaps` (include_mentions=false) has exact legacy keys only.
    let def = app.detect_gaps(&HashSet::new(), 15).unwrap();
    let def_obj = def.as_object().unwrap();
    assert!(def_obj.contains_key("detect_gaps"));
    assert!(def_obj.contains_key("generation"));
    assert!(!def_obj.contains_key("unlinked_mentions"));

    // Opt-in `include_mentions=true` returns generation-fenced `unlinked_mentions`.
    let with_m = app
        .detect_gaps_with_options(&HashSet::new(), 15, true, 10, 3)
        .unwrap();
    assert_eq!(with_m["detect_gaps"], def["detect_gaps"]);
    assert_eq!(with_m["generation"], def["generation"]);
    let mentions = with_m["unlinked_mentions"]["mentions"].as_array().unwrap();
    assert_eq!(mentions.len(), 1);
    assert_eq!(mentions[0]["matched_phrase"], "photon router");
    assert_eq!(mentions[0]["finding"]["validity"], "hypothesis");
    assert_eq!(mentions[0]["finding"]["cause_label"], "unlinked_mention");
    assert!(
        !mentions
            .iter()
            .any(|m| m["matched_phrase"] == "secret code comment"),
        "fenced code `# ` comment must never leak as a note title phrase"
    );
}

#[test]
fn t4_record_decision_keep_separate_and_wording_revision_strict_validation() {
    struct RecStore(Mutex<Vec<ReviewDecision>>);
    impl WorkspaceStore for RecStore {
        fn read_exact(&self, _locator: &Locator) -> Result<(Vec<u8>, EvidenceReceipt), StoreError> {
            Err(StoreError::NotFound("noop".into()))
        }
        fn commit_verified(&self, _intent: WriteIntent<CasVerified>) -> Result<String, StoreError> {
            Err(StoreError::Unsupported("noop".into()))
        }
        fn load_review_decisions(&self) -> Result<Vec<ReviewDecision>, StoreError> {
            Ok(self.0.lock().unwrap().clone())
        }
        fn record_review_decision(
            &self,
            decision: ReviewDecision,
        ) -> Result<ReviewDecision, StoreError> {
            self.0.lock().unwrap().push(decision.clone());
            Ok(decision)
        }
    }

    let snap = VaultSnapshot {
        generation: Generation(1),
        members: Arc::new(BTreeMap::new()),
        files: BTreeMap::new(),
        registry: Arc::new(SchemaRegistry::default()),
        graph: Arc::new(TypedLinkGraph::build(Vec::new(), &[])),
        search: Arc::new(SearchIndex::build(
            std::iter::empty::<(Locator, &str, &str)>(),
        )),
        diagnostics: Arc::new(Vec::new()),
        path_index: BTreeMap::new(),
        stem_index: BTreeMap::new(),
        indexed_symlinks: BTreeSet::new(),
        member_paths: Arc::new(BTreeMap::new()),
        recall_index: Arc::new(BTreeMap::new()),
    };
    let app = App::new(RecStore(Mutex::new(Vec::new())), snap);

    // 1. `keep_separate` with `wording_revision: 3` persists cleanly.
    let mut args = serde_json::Map::new();
    args.insert("target_id".into(), json!("q_1234567890abcdef"));
    args.insert("target_kind".into(), json!("question"));
    args.insert("decision".into(), json!("keep_separate"));
    args.insert("rationale".into(), json!("Distinct domain concepts"));
    args.insert("wording_revision".into(), json!(3));
    let res = app
        .call_read("record_decision", &args)
        .expect("record keep_separate");
    assert_eq!(res["record_decision"]["decision"], json!("keep_separate"));
    assert_eq!(res["record_decision"]["wording_revision"], json!(3));

    // 2. Omitted `wording_revision` is omitted from serialized JSON (`skip_serializing_if`).
    let mut args_none = serde_json::Map::new();
    args_none.insert("target_id".into(), json!("q_0000000000000002"));
    args_none.insert("target_kind".into(), json!("question"));
    args_none.insert("decision".into(), json!("keep_separate"));
    let res_none = app
        .call_read("record_decision", &args_none)
        .expect("record without wording_revision");
    assert!(
        res_none["record_decision"]
            .as_object()
            .unwrap()
            .get("wording_revision")
            .is_none(),
        "wording_revision: None must be omitted on serialization"
    );

    // 3. Invalid `wording_revision` values fail closed (`InvalidArguments`).
    for bad in [
        json!(-1),
        json!(1.5),
        json!("3"),
        json!(true),
        json!(u64::from(u32::MAX) + 1),
    ] {
        let mut bad_args = args_none.clone();
        bad_args.insert("wording_revision".into(), bad.clone());
        let err = app.call_read("record_decision", &bad_args);
        assert!(
            matches!(err, Err(AppError::InvalidArguments(_))),
            "expected InvalidArguments for wording_revision={bad}, got {err:?}"
        );
    }

    // 4. Legacy JSONL line without `wording_revision` deserializes cleanly.
    let legacy: ReviewDecision = serde_json::from_str(
        r#"{"id":"q_old","target_kind":"question","decision":"keep_separate","rationale":"old","decided_at":"unix:1","principal":null}"#,
    )
    .expect("legacy JSONL without wording_revision must deserialize");
    assert_eq!(legacy.wording_revision, None);
    assert_eq!(legacy.decision, "keep_separate");
}

#[test]
fn t6_dedup_cache_generation_fence_repo_isolation_ingest_reuse_and_find_duplicates() {
    struct DedupStore;
    impl WorkspaceStore for DedupStore {
        fn read_exact(&self, _locator: &Locator) -> Result<(Vec<u8>, EvidenceReceipt), StoreError> {
            Err(StoreError::NotFound("noop".into()))
        }
        fn commit_verified(&self, _intent: WriteIntent<CasVerified>) -> Result<String, StoreError> {
            Err(StoreError::Unsupported("noop".into()))
        }
    }

    let make_snap = |generation: Generation, extra_secret: bool| {
        let mut members = BTreeMap::new();
        members.insert(
            "own".into(),
            MemberMeta {
                repo: "own".into(),
                root: "/mem/own".into(),
                role: "own".into(),
                deps: Vec::new(),
            },
        );
        members.insert(
            "secret".into(),
            MemberMeta {
                repo: "secret".into(),
                root: "/mem/secret".into(),
                role: "own".into(),
                deps: Vec::new(),
            },
        );
        let mut snap = VaultSnapshot {
            generation,
            members: Arc::new(members),
            files: BTreeMap::new(),
            registry: Arc::new(SchemaRegistry::default()),
            graph: Arc::new(TypedLinkGraph::build(Vec::new(), &[])),
            search: Arc::new(SearchIndex::build(
                std::iter::empty::<(Locator, &str, &str)>(),
            )),
            diagnostics: Arc::new(Vec::new()),
            path_index: BTreeMap::new(),
            stem_index: BTreeMap::new(),
            indexed_symlinks: BTreeSet::new(),
            member_paths: Arc::new(BTreeMap::new()),
            recall_index: Arc::new(BTreeMap::new()),
        };
        let dup_a = "Acquire an exclusive flock on socket lock before unlinking any stale Unix domain socket path. Set directory permissions to 0700 and bound socket mode to 0600 so concurrent startups never clobber a live listener.\n";
        let dup_b = "Acquire an exclusive flock on socket lock before unlinking any stale Unix domain socket path. Set directory permissions to 0700 and bound socket mode to 0600 so concurrent daemon startups never clobber a live listener.\n";
        let distinct = "Quantum phase estimation uses inverse Fourier transforms over ancilla qubits to estimate eigenvalues of unitary operators.\n";
        let mut add = |repo: &str, path: &str, body: &str| {
            let loc = Locator::new(repo, path).unwrap();
            let raw = format!("---\ntype: note\ndescription: \"desc\"\n---\n{body}");
            let doc = tb_syntax::parse_document(raw.as_bytes()).unwrap();
            let sha256 = RevisionDigest::of_bytes(raw.as_bytes());
            let short_hash = tb_contracts::WriteGuardHash::of_bytes(raw.as_bytes()).to_hex();
            snap.path_index
                .insert((loc.repo.clone(), loc.path.clone()), loc.clone());
            snap.files.insert(
                loc.clone(),
                Arc::new(IndexedFile {
                    locator: loc,
                    sha256,
                    short_hash,
                    size_bytes: raw.len(),
                    raw_text: raw.into_boxed_str(),
                    doc,
                    description: Some("desc".into()),
                    declared_type: Some("note".into()),
                }),
            );
        };
        add("own", "socket-a.md", dup_a);
        add("own", "socket-b.md", dup_b);
        add("own", "quantum.md", distinct);
        add("secret", "secret-socket.md", dup_a);
        if extra_secret {
            add("secret", "secret-socket-2.md", dup_b);
        }
        snap.search =
            Arc::new(SearchIndex::build(snap.files.iter().map(|(l, f)| {
                (l.clone(), f.body(), f.description.as_deref().unwrap_or(""))
            })));
        snap
    };

    let snap1 = make_snap(Generation(1), false);
    let app = App::new(DedupStore, snap1.clone());

    // 1. Arc::ptr_eq cache hit within the same Generation AND Rule #18 repo isolation.
    let s1 = app.snapshot();
    let idx_own_1 = app.dedup_index_cached(&s1, Some("own"));
    let idx_own_2 = app.dedup_index_cached(&s1, Some("own"));
    assert!(
        Arc::ptr_eq(&idx_own_1, &idx_own_2),
        "dedup_index_cached must return cached Arc within same generation"
    );
    assert_eq!(idx_own_1.len(), 3, "own scope must only index own notes");

    let idx_all = app.dedup_index_cached(&s1, None);
    assert_eq!(idx_all.len(), 4, "unscoped indexes own + secret");
    assert!(!Arc::ptr_eq(&idx_own_1, &idx_all));

    // 2. `find_duplicates` repo-scoped never leaks `secret` repo.
    let (rep_own, gen_own) = app.find_duplicates(Some("own"), 0.65, 50).unwrap();
    assert_eq!(gen_own, Generation(1));
    assert_eq!(
        rep_own.schema_version,
        tb_cognition::DUPLICATES_SCHEMA_VERSION
    );
    assert_eq!(rep_own.repo_filter.as_deref(), Some("own"));
    assert_eq!(rep_own.notes_indexed, 3);
    assert_eq!(rep_own.pairs.len(), 1);
    assert_eq!(rep_own.pairs[0].a.repo, "own");
    assert_eq!(rep_own.pairs[0].b.repo, "own");

    // 3. `ingest_payload` dry-run reuses the exact cached `Arc<MinHashDedupIndex>` for `own`.
    let mut ingest_args = serde_json::Map::new();
    ingest_args.insert("format".into(), json!("md"));
    ingest_args.insert("repo".into(), json!("own"));
    ingest_args.insert("dest".into(), json!("inbox"));
    ingest_args.insert("stem".into(), json!("incoming-socket"));
    ingest_args.insert("dry_run".into(), json!(true));
    ingest_args.insert(
        "content".into(),
        json!(
            "---\ntype: note\ndescription: \"Incoming\"\n---\nAcquire an exclusive flock on socket lock before unlinking any stale Unix domain socket path. Set directory permissions to 0700 and bound socket mode to 0600 so concurrent startups never clobber a live listener.\n"
        ),
    );
    let dry = app
        .ingest_payload(&ingest_args, None)
        .expect("ingest dry_run");
    assert_eq!(dry.payload["ingest"]["dry_run"], json!(true));
    let idx_own_after_ingest = app.dedup_index_cached(&s1, Some("own"));
    assert!(
        Arc::ptr_eq(&idx_own_1, &idx_own_after_ingest),
        "ingest dry-run must reuse cached MinHashDedupIndex"
    );

    // 4. `swap_snapshot` clears cache AND Rule #31 rejects installing stale `s1` into Generation(2).
    let snap2 = make_snap(Generation(2), true);
    app.swap_snapshot(snap2);
    assert!(
        app.dedup_cache.lock().unwrap().is_none(),
        "swap_snapshot must clear dedup_cache immediately"
    );
    let stale_built = app.dedup_index_cached(&s1, Some("own"));
    assert!(
        app.dedup_cache.lock().unwrap().is_none(),
        "Rule #31: stale Generation(1) build must NOT be installed when snapshot is Generation(2)"
    );
    let s2 = app.snapshot();
    let idx_gen2 = app.dedup_index_cached(&s2, Some("own"));
    assert!(!Arc::ptr_eq(&stale_built, &idx_gen2));

    // 5. Fail-closed bounds & unknown repo on `find_duplicates`.
    assert!(matches!(
        app.find_duplicates(None, 0.04, 10),
        Err(AppError::InvalidArguments(_))
    ));
    assert!(matches!(
        app.find_duplicates(None, 1.01, 10),
        Err(AppError::InvalidArguments(_))
    ));
    assert!(matches!(
        app.find_duplicates(None, f64::NAN, 10),
        Err(AppError::InvalidArguments(_))
    ));
    assert!(matches!(
        app.find_duplicates(None, 0.65, 0),
        Err(AppError::InvalidArguments(_))
    ));
    assert!(matches!(
        app.find_duplicates(None, 0.65, 501),
        Err(AppError::InvalidArguments(_))
    ));
    assert!(matches!(
        app.find_duplicates(Some("nonexistent"), 0.65, 10),
        Err(AppError::InvalidArguments(_))
    ));
}

#[test]
fn w40_t5_content_historical_git_hydration_cas_and_fail_closed_args() {
    use tb_contracts::WriteGuardHash;

    struct HistStore {
        live: BTreeMap<Locator, Vec<u8>>,
        hist: BTreeMap<(Locator, String), (Vec<u8>, String)>,
    }

    impl WorkspaceStore for HistStore {
        fn read_exact(&self, locator: &Locator) -> Result<(Vec<u8>, EvidenceReceipt), StoreError> {
            let bytes = self
                .live
                .get(locator)
                .ok_or_else(|| StoreError::NotFound(locator.path.clone()))?
                .clone();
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
            git_ref: &str,
        ) -> Result<(Vec<u8>, EvidenceReceipt, String), StoreError> {
            let (bytes, sha) = self
                .hist
                .get(&(locator.clone(), git_ref.to_owned()))
                .ok_or_else(|| StoreError::NotFound(format!("{}@{git_ref}", locator.path)))?
                .clone();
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
            Ok((bytes, receipt, sha))
        }

        fn commit_verified(&self, _intent: WriteIntent<CasVerified>) -> Result<String, StoreError> {
            Err(StoreError::Unsupported("hist".into()))
        }
    }

    let loc = Locator::new("vault", "notes/a.md").unwrap();
    let v1_bytes = b"# Version 1\nOld content.\n".to_vec();
    let v2_bytes = b"# Version 2\nLive content.\n".to_vec();
    let v1_sha256 = RevisionDigest::of_bytes(&v1_bytes).to_hex();
    let commit_sha = "0123456789abcdef0123456789abcdef01234567".to_owned();

    let mut live = BTreeMap::new();
    live.insert(loc.clone(), v2_bytes);
    let mut hist = BTreeMap::new();
    hist.insert(
        (loc.clone(), "HEAD~1".to_owned()),
        (v1_bytes, commit_sha.clone()),
    );

    let mut snap = VaultSnapshot::empty();
    Arc::make_mut(&mut snap.members).insert(
        "vault".to_owned(),
        MemberMeta {
            repo: "vault".to_owned(),
            root: "/vault".to_owned(),
            role: "own".to_owned(),
            deps: Vec::new(),
        },
    );
    let app = App::new(HistStore { live, hist }, snap);

    // 1. Live read keeps bit-identical `retention: { "retained": false }`.
    let live_res = app
        .content(&ContentQuery {
            locator: loc.clone(),
            offset_chars: 0,
            max_chars: None,
            expected_sha256: None,
            at_commit: None,
        })
        .expect("live content");
    assert_eq!(
        live_res.payload["content"]["retention"],
        json!({ "retained": false })
    );
    assert!(
        live_res.payload["content"]["text"]
            .as_str()
            .unwrap()
            .contains("Version 2")
    );

    // 2. Historical read returns `retention: { retained: true, source: "git_object", git_commit }`.
    let hist_res = app
        .content(&ContentQuery {
            locator: loc.clone(),
            offset_chars: 0,
            max_chars: None,
            expected_sha256: Some(v1_sha256.clone()),
            at_commit: Some("HEAD~1".to_owned()),
        })
        .expect("historical CAS match");
    assert_eq!(
        hist_res.payload["content"]["retention"],
        json!({
            "retained": true,
            "source": "git_object",
            "git_commit": commit_sha,
        })
    );
    assert_eq!(
        hist_res.payload["content"]["revision"]["status"],
        json!("match")
    );
    assert!(
        hist_res.payload["content"]["text"]
            .as_str()
            .unwrap()
            .contains("Version 1")
    );

    // 3. Historical CAS stale STILL returns `retention.retained == true` + commit SHA.
    let stale_res = app
        .content(&ContentQuery {
            locator: loc.clone(),
            offset_chars: 0,
            max_chars: None,
            expected_sha256: Some("0000000000000000".to_owned()),
            at_commit: Some("HEAD~1".to_owned()),
        })
        .expect("historical CAS stale");
    assert_eq!(
        stale_res.payload["content"]["revision"]["status"],
        json!("stale")
    );
    assert_eq!(stale_res.payload["content"]["text"], Value::Null);
    assert_eq!(
        stale_res.payload["content"]["retention"],
        json!({
            "retained": true,
            "source": "git_object",
            "git_commit": commit_sha,
        })
    );

    // 4. `dispatch("content")` fails closed on empty string `""` or non-string `at_commit`.
    let mut bad_empty = serde_json::Map::new();
    bad_empty.insert("repo".into(), json!("vault"));
    bad_empty.insert("path".into(), json!("notes/a.md"));
    bad_empty.insert("at_commit".into(), json!(""));
    assert!(matches!(
        app.call_read("content", &bad_empty),
        Err(AppError::InvalidArguments(_))
    ));

    let mut bad_type = serde_json::Map::new();
    bad_type.insert("repo".into(), json!("vault"));
    bad_type.insert("path".into(), json!("notes/a.md"));
    bad_type.insert("at_commit".into(), json!(42));
    assert!(matches!(
        app.call_read("content", &bad_type),
        Err(AppError::InvalidArguments(_))
    ));

    let mut good_disp = serde_json::Map::new();
    good_disp.insert("repo".into(), json!("vault"));
    good_disp.insert("path".into(), json!("notes/a.md"));
    good_disp.insert("at_commit".into(), json!("HEAD~1"));
    let disp_val = app.call_read("content", &good_disp).expect("dispatch hist");
    assert_eq!(disp_val["content"]["retention"]["retained"], json!(true));
    assert_eq!(
        disp_val["content"]["retention"]["git_commit"],
        json!(commit_sha)
    );
}

#[test]
fn w40_t7_live_hub_overload_reflex_parity_dedup_scope_sorting_and_replay() {
    let mut snap = VaultSnapshot::empty();
    for repo in ["own", "secret"] {
        Arc::make_mut(&mut snap.members).insert(
            repo.to_owned(),
            MemberMeta {
                repo: repo.to_owned(),
                root: format!("/{repo}"),
                role: "own".into(),
                deps: Vec::new(),
            },
        );
    }

    let add_file = |snap: &mut VaultSnapshot, repo: &str, path: &str, raw: &str| -> Locator {
        let loc = Locator::new(repo, path).unwrap();
        let doc = tb_syntax::parse_document(raw.as_bytes()).unwrap();
        let stem = file_stem(&loc.path).to_owned();
        snap.path_index
            .insert((loc.repo.clone(), loc.path.clone()), loc.clone());
        if let Some(no_ext) = loc.path.strip_suffix(".md") {
            snap.path_index
                .insert((loc.repo.clone(), no_ext.to_owned()), loc.clone());
        }
        snap.stem_index
            .entry((loc.repo.clone(), stem))
            .or_default()
            .push(loc.clone());
        snap.files.insert(
            loc.clone(),
            Arc::new(IndexedFile {
                locator: loc.clone(),
                sha256: RevisionDigest::of_bytes(raw.as_bytes()),
                short_hash: "1234abcd".into(),
                size_bytes: raw.len(),
                raw_text: raw.into(),
                doc,
                description: None,
                declared_type: None,
            }),
        );
        loc
    };

    // 1. Overloaded fragile hub `own/hub6.md`: 3 triangles (degree=6, detached=4).
    let hub6 = add_file(
        &mut snap,
        "own",
        "hub6.md",
        "# Hub 6\n[[c0a]] [[c0b]] [[c1a]] [[c1b]] [[c2a]] [[c2b]]\n",
    );
    let mut nodes = vec![hub6.clone()];
    let mut edges = Vec::new();
    for c in 0..3 {
        let a = add_file(&mut snap, "own", &format!("c{c}a.md"), "# A\n");
        let b = add_file(&mut snap, "own", &format!("c{c}b.md"), "# B\n");
        nodes.push(a.clone());
        nodes.push(b.clone());
        edges.push((hub6.clone(), a.clone(), tb_syntax::EdgeKind::Navigational));
        edges.push((hub6.clone(), b.clone(), tb_syntax::EdgeKind::Navigational));
        edges.push((a, b, tb_syntax::EdgeKind::Navigational));
    }

    // 2. Fragile hub with degree=5 (below OVERLOADED_HUB_DEGREE=6) + 1 neighbor in `secret` repo
    //    (unscoped degree=6, detached=3; scoped to `own` degree=5 -> MUST stay silent under scope!).
    let hub5 = add_file(
        &mut snap,
        "own",
        "hub5.md",
        "# Hub 5\n[[d0]] [[d1]] [[d2]] [[d3]] [[d4]] [[sec0::secret]]\n",
    );
    nodes.push(hub5.clone());
    for i in 0..5 {
        let d = add_file(&mut snap, "own", &format!("d{i}.md"), "# D\n");
        nodes.push(d.clone());
        edges.push((hub5.clone(), d, tb_syntax::EdgeKind::Navigational));
    }
    let sec0 = add_file(&mut snap, "secret", "sec0.md", "# Secret\n");
    nodes.push(sec0.clone());
    edges.push((
        hub5.clone(),
        sec0.clone(),
        tb_syntax::EdgeKind::Navigational,
    ));

    // 3. Well-connected non-fragile MOC (`own/moc6.md`, degree=6, ring of 6 neighbors -> detached=0).
    let moc6 = add_file(
        &mut snap,
        "own",
        "moc6.md",
        "# MOC\n[[r0]] [[r1]] [[r2]] [[r3]] [[r4]] [[r5]]\n",
    );
    nodes.push(moc6.clone());
    let ring: Vec<Locator> = (0..6)
        .map(|i| add_file(&mut snap, "own", &format!("r{i}.md"), "# R\n"))
        .collect();
    for i in 0..6 {
        nodes.push(ring[i].clone());
        edges.push((
            moc6.clone(),
            ring[i].clone(),
            tb_syntax::EdgeKind::Navigational,
        ));
        edges.push((
            ring[i].clone(),
            ring[(i + 1) % 6].clone(),
            tb_syntax::EdgeKind::Navigational,
        ));
    }

    // 4. Leaf linking `hub6` TWICE (must deduplicate to 1 diagnostic with earliest byte_start)
    //    plus an out-of-scope `[[hub_sec::secret]]` and a schema `Error` diagnostic.
    let leaf = add_file(
        &mut snap,
        "own",
        "leaf.md",
        "First [[hub6]] then second [[hub6]] and [[sec0::secret]].\n",
    );
    nodes.push(leaf.clone());
    edges.push((
        leaf.clone(),
        hub6.clone(),
        tb_syntax::EdgeKind::Navigational,
    ));
    edges.push((leaf.clone(), sec0, tb_syntax::EdgeKind::Navigational));

    Arc::make_mut(&mut snap.diagnostics).push(Diagnostic {
        repo: "own".to_owned(),
        path: "leaf.md".to_owned(),
        byte_start: 100,
        code: "schema-error".to_owned(),
        severity: tb_schema::Severity::Error,
        message: "mandatory field missing".to_owned(),
    });

    snap.graph = Arc::new(TypedLinkGraph::build(nodes, &edges));

    // A. Fragile hub6 triggers `hub-overloaded` Warning on itself.
    let (d_hub6, _, _) = collect_post_write_diagnostics(&snap, &hub6, Some("own"));
    assert_eq!(d_hub6.len(), 1);
    assert_eq!(d_hub6[0].code, "hub-overloaded");
    assert_eq!(d_hub6[0].severity, tb_schema::Severity::Warning);
    assert_eq!(d_hub6[0].byte_start, 0);

    // B. Non-fragile well-connected MOC (degree=6, detached=0) stays 100% SILENT (doctor parity!).
    let (d_moc6, _, _) = collect_post_write_diagnostics(&snap, &moc6, Some("own"));
    assert!(
        d_moc6.iter().all(|d| d.code != "hub-overloaded"),
        "well-connected non-fragile MOC must not trigger hub-overloaded: {d_moc6:?}"
    );

    // C. Rule #18 masking: `hub5` is overloaded unscoped (degree=6 via secret/sec0),
    //    but SILENT under `scope_repo = Some("own")` (scoped degree=5 < 6).
    let (d_hub5_unscoped, _, _) = collect_post_write_diagnostics(&snap, &hub5, None);
    assert!(d_hub5_unscoped.iter().any(|d| d.code == "hub-overloaded"));
    let (d_hub5_scoped, _, _) = collect_post_write_diagnostics(&snap, &hub5, Some("own"));
    assert!(
        d_hub5_scoped.iter().all(|d| d.code != "hub-overloaded"),
        "revoked-repo neighbor must be masked under scope_repo: {d_hub5_scoped:?}"
    );

    // D. Leaf linking `hub6` twice: deduplicated to ONCE with earliest byte_start (6),
    //    and `Severity::Error` sorts strictly ahead of `hub-overloaded` Warning!
    let (d_leaf, _, _) = collect_post_write_diagnostics(&snap, &leaf, Some("own"));
    assert_eq!(
        d_leaf.len(),
        2,
        "expected 1 error + 1 deduped hub-overloaded: {d_leaf:?}"
    );
    assert_eq!(d_leaf[0].severity, tb_schema::Severity::Error);
    assert_eq!(d_leaf[0].code, "schema-error");
    assert_eq!(d_leaf[1].code, "hub-overloaded");
    assert_eq!(d_leaf[1].severity, tb_schema::Severity::Warning);
    assert_eq!(d_leaf[1].byte_start, 6);
}

#[test]
fn wave51a_generation_listener_invoked_on_snapshot_swap() {
    let app = App::new(NoopStore, VaultSnapshot::empty());
    let seen = Arc::new(std::sync::Mutex::new(Vec::<u64>::new()));
    let seen_cb = Arc::clone(&seen);
    app.register_generation_listener(Arc::new(move |g| {
        seen_cb.lock().unwrap().push(g);
    }));

    let mut next1 = VaultSnapshot::empty();
    next1.generation = Generation(2);
    app.swap_snapshot(next1);

    let mut next2 = VaultSnapshot::empty();
    next2.generation = Generation(3);
    app.swap_snapshot(next2);

    assert_eq!(*seen.lock().unwrap(), vec![2, 3]);

    // analyze_topology populates cache for generation 3 and rejects regressing cached_gen.
    let res = app.analyze_topology(5, 10).unwrap();
    assert_eq!(res["generation"], serde_json::json!(3));
    assert_eq!(res["cached"], serde_json::json!(false));
    let res2 = app.analyze_topology(5, 10).unwrap();
    assert_eq!(res2["cached"], serde_json::json!(true));
}
