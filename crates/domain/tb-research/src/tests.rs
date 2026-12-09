//! Pure-domain unit and Miri determinism tests for `tb-research`.

use tb_cognition::{AtomEffect, CriterionAlternative, CriterionAtom, CriterionSpec};
use tb_contracts::Locator;
use tb_syntax::parse_document;

use crate::*;

struct AllowScreener;

impl QueryScreener for AllowScreener {
    fn screen_query(&self, raw_query: &str) -> Result<String, String> {
        if raw_query.contains("SECRET_TOKEN") {
            return Err("secret token detected".to_owned());
        }
        Ok(raw_query.to_owned())
    }
}

fn make_criterion(id: &str, req_phrase: &str, exclude_phrase: Option<&str>) -> ResearchCriterion {
    let mut atoms = vec![CriterionAtom {
        id: format!("{id}-req"),
        text: req_phrase.to_owned(),
        effect: AtomEffect::Require,
        quantity: None,
    }];
    if let Some(ex) = exclude_phrase {
        atoms.push(CriterionAtom {
            id: format!("{id}-excl"),
            text: ex.to_owned(),
            effect: AtomEffect::Exclude,
            quantity: None,
        });
    }
    ResearchCriterion {
        id: id.to_owned(),
        title: format!("Criterion {id}"),
        criterion: CriterionSpec {
            id: id.to_owned(),
            revision: "v1".to_owned(),
            alternatives: vec![CriterionAlternative {
                id: "main".to_owned(),
                atoms,
            }],
        },
        search_hints: vec![req_phrase.to_owned()],
    }
}

fn sample_spec() -> ResearchSpec {
    ResearchSpec {
        task_id: "res-wave46".to_owned(),
        topic: "Rust zero-copy graph engines".to_owned(),
        scope: "pure-rust-local-first".to_owned(),
        criteria: vec![
            make_criterion("c1", "compressed sparse row", Some("unsafe_ub")),
            make_criterion("c2", "miri clean", None),
            make_criterion("c3", "deterministic ordering", None),
        ],
        budget: ResearchBudget {
            max_depth: 2,
            max_breadth: 3,
            per_branch_ops: 8,
            max_tokens: 20_000,
            max_cost_microusd: 100_000,
            wall_clock_ms: 15_000,
            straggler_cutoff_ms: 5_000,
            ..ResearchBudget::default()
        },
        alpha: 0.05,
    }
}

fn make_witness(
    gen_id: u64,
    notes: Vec<LocalRecallNote>,
    gaps: Vec<String>,
    bundle_truncated: bool,
) -> LocalRecallWitness {
    LocalRecallWitness::from_input(LocalRecallInput {
        snapshot_generation: gen_id,
        scope_repo: Some("vault".to_owned()),
        wakeup_digest: "wake".to_owned(),
        local_notes: notes,
        gap_prompts: gaps,
        bundle_truncated,
        active_contradictions: 0,
    })
}

fn make_passage(url: &str, title: &str, body: &str, step_seq: u32) -> RawPassage {
    RawPassage {
        url: url.to_owned(),
        title: title.to_owned(),
        raw_text: body.to_owned(),
        truncated: false,
        step_seq,
        tokens_used: 80,
        cost_microusd: 10,
    }
}

fn completed_branch(branch_id: &str, passages: Vec<RawPassage>) -> BranchOutcome {
    let ops = u32::try_from(passages.len().max(1)).unwrap_or(1);
    BranchOutcome {
        branch_id: branch_id.to_owned(),
        status: BranchStatus::Completed,
        passages,
        ops_executed: ops,
        tokens_used: u64::from(ops) * 80,
        cost_microusd: u64::from(ops) * 10,
    }
}

fn assert_local_short_circuit_result(done: &FinalizedResearch) {
    assert_eq!(
        (
            done.external_ops,
            done.stopped_reason.as_str(),
            done.evaluation.verdict
        ),
        (0, "local_sufficient", EvidenceVerdict::LocalSufficient)
    );
    assert_eq!(done.drafts.len(), 1);
    assert!(!done.drafts[0].support_links.is_empty());
}

#[test]
fn spec_rejects_fewer_than_three_criteria_and_bad_budget_bounds() {
    let mut bad = sample_spec();
    bad.criteria.truncate(2);
    assert!(matches!(
        SparcInit::specify(bad),
        Err(ResearchError::InvalidSpec(_))
    ));

    let mut bad_breadth = sample_spec();
    bad_breadth.budget.max_breadth = 1;
    assert!(matches!(
        SparcInit::specify(bad_breadth),
        Err(ResearchError::InvalidBudget(_))
    ));

    let mut bad_ops = sample_spec();
    bad_ops.budget.per_branch_ops = 13;
    assert!(matches!(
        SparcInit::specify(bad_ops),
        Err(ResearchError::InvalidBudget(_))
    ));

    let mut bad_alpha = sample_spec();
    bad_alpha.alpha = f64::NAN;
    assert!(matches!(
        SparcInit::specify(bad_alpha),
        Err(ResearchError::InvalidSpec(_))
    ));
}

#[test]
fn local_recall_short_circuits_when_all_criteria_met_and_refuses_when_truncated() {
    let spec = sample_spec();
    let note = LocalRecallNote {
        locator: Locator::new("vault", "knowledge/csr.md").unwrap(),
        sha256: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(),
        text: "Our compressed sparse row layout is miri clean with deterministic ordering."
            .to_owned(),
        dlp_cloud_eligible: true,
    };
    let witness = make_witness(7, vec![note.clone()], vec![], false);
    let recalled = SparcInit::specify(spec.clone())
        .unwrap()
        .record_local_recall(witness)
        .unwrap();
    assert!(recalled.is_local_sufficient());

    let wb = WritebackConfig::for_topic(&spec.topic).unwrap();
    let LocalRecallOutcome::Sufficient(done) = recalled.check_short_circuit(&wb).unwrap() else {
        panic!("expected local short-circuit");
    };
    assert_local_short_circuit_result(&done);

    let recalled_trunc = SparcInit::specify(spec)
        .unwrap()
        .record_local_recall(make_witness(7, vec![note], vec![], true))
        .unwrap();
    assert!(!recalled_trunc.is_local_sufficient());
    assert!(matches!(
        recalled_trunc.check_short_circuit(&wb).unwrap(),
        LocalRecallOutcome::NeedsExternal(_)
    ));
}

fn straggler_branch(branch_id: &str) -> BranchOutcome {
    BranchOutcome {
        branch_id: branch_id.to_owned(),
        status: BranchStatus::StragglerCutoff {
            completed_ops: 0,
            remaining_ops: 8,
        },
        passages: vec![],
        ops_executed: 1,
        tokens_used: 50,
        cost_microusd: 5,
    }
}

#[test]
fn straggler_cutoff_blocks_false_sufficiency_and_preserves_partial_flag() {
    let spec = sample_spec();
    let witness = make_witness(1, vec![], vec!["csr layout".to_owned()], false);
    let planned = SparcInit::specify(spec)
        .unwrap()
        .record_local_recall(witness)
        .unwrap()
        .compile_plan(&AllowScreener)
        .unwrap();
    assert_eq!(planned.plan().branches.len(), 3);

    let txt = "compressed sparse row miri clean deterministic ordering";
    let outcomes = vec![
        completed_branch(
            "b1",
            vec![
                make_passage(
                    "https://docs.example.org/csr-1",
                    "CSR 1",
                    &format!("{txt} alpha"),
                    1,
                ),
                make_passage(
                    "https://docs.example.org/csr-2",
                    "CSR 2",
                    &format!("{txt} beta"),
                    2,
                ),
            ],
        ),
        completed_branch(
            "b2",
            vec![
                make_passage(
                    "https://docs.example.org/csr-3",
                    "CSR 3",
                    &format!("{txt} gamma"),
                    1,
                ),
                make_passage(
                    "https://docs.example.org/csr-4",
                    "CSR 4",
                    &format!("{txt} delta"),
                    2,
                ),
            ],
        ),
        straggler_branch("b3"),
    ];
    let fanned = planned.ingest_fanout(outcomes).unwrap();
    let report = fanned.analyze_refinement().report;
    let eval = fanned.skip_refinement(report).evaluate_evidence().unwrap();
    let ev = eval.evaluation();
    assert_eq!(
        (
            ev.e_process.support_crossed,
            ev.incomplete_branches,
            ev.verdict
        ),
        (true, 1, EvidenceVerdict::Unknown)
    );
    assert_eq!(ev.stopped_reason, "straggler_cutoff_incomplete");
}

fn run_sparc_with_outcomes(
    spec: &ResearchSpec,
    witness: &LocalRecallWitness,
    wb: &WritebackConfig,
    outcomes: Vec<BranchOutcome>,
) -> FinalizedResearch {
    let planned = SparcInit::specify(spec.clone())
        .unwrap()
        .record_local_recall(witness.clone())
        .unwrap()
        .compile_plan(&AllowScreener)
        .unwrap();
    let fanned = planned.ingest_fanout(outcomes).unwrap();
    let report = fanned.analyze_refinement().report;
    fanned
        .skip_refinement(report)
        .evaluate_evidence()
        .unwrap()
        .finalize(wb)
        .unwrap()
}

#[test]
fn duplicate_anti_inflation_conflict_preservation_and_arrival_order_invariance() {
    let spec = sample_spec();
    let witness = make_witness(2, vec![], vec![], false);
    let mirrored = "compressed sparse row miri clean deterministic ordering shared text";
    let b1 = completed_branch(
        "b1",
        vec![make_passage(
            "https://a.example.org/doc",
            "Doc A",
            mirrored,
            1,
        )],
    );
    let b2 = completed_branch(
        "b2",
        vec![make_passage(
            "https://mirror.example.org/doc",
            "Mirror A",
            mirrored,
            1,
        )],
    );
    let b3 = completed_branch(
        "b3",
        vec![make_passage(
            "https://audit.example.org/report",
            "Audit",
            "compressed sparse row triggered unsafe_ub",
            1,
        )],
    );
    let wb = WritebackConfig::for_topic(&spec.topic).unwrap();
    let fwd = run_sparc_with_outcomes(
        &spec,
        &witness,
        &wb,
        vec![b1.clone(), b2.clone(), b3.clone()],
    );
    let rev = run_sparc_with_outcomes(&spec, &witness, &wb, vec![b3, b2, b1]);

    assert_eq!(fwd.evaluation.e_process, rev.evaluation.e_process);
    assert_eq!(
        (
            fwd.evaluation.e_process.duplicate_skips,
            fwd.evaluation.e_process.observations_deduplicated,
            fwd.evaluation.verdict
        ),
        (1, 2, EvidenceVerdict::Conflicted)
    );
    assert_eq!(fwd.drafts, rev.drafts);

    let syn = fwd
        .drafts
        .iter()
        .find(|d| d.plane == DraftPlane::Synthesis)
        .unwrap();
    assert!(syn.content.contains("## Unresolved & Conflicting Evidence"));
    assert!(!fwd.evaluation.conflicts.is_empty());
}

fn assert_node_sanitized(node: &ReTreeNode) {
    assert!(node.word_count <= MAX_RETREE_WORDS && node.truncated);
    let forbidden = ["[[", "]]", "alert(1)", "^forged-anchor", "```"];
    assert!(forbidden.iter().all(|tok| !node.summary.contains(tok)));
    assert!(!node.title.contains("[["));
}

#[test]
fn untrusted_html_wikilinks_forged_anchors_and_long_text_are_sanitized_and_parse_cleanly() {
    let long_words = (0..220)
        .map(|i| format!("word{i}"))
        .collect::<Vec<_>>()
        .join(" ");
    let hostile = format!(
        "<script>alert(1)</script>&lt;script&gt;bad()&lt;/script&gt; [[evil::secret]] ^forged-anchor ```yaml\n---\n``` {long_words}\u{2028}tail"
    );
    let passage = make_passage(
        "https://docs.example.org/hostile",
        "Title [[injected]] --- \u{2029} <script>x</script>",
        &hostile,
        1,
    );
    let node = build_retree_node("b1", 3, &passage).unwrap();
    assert_node_sanitized(&node);

    let spec = sample_spec();
    let witness = make_witness(1, vec![], vec![], false);
    let eval = evaluate_evidence_tree(
        &spec.criteria,
        &witness,
        std::slice::from_ref(&node),
        (0.05, 0),
    )
    .unwrap();
    let wb = WritebackConfig::for_topic(&spec.topic).unwrap();
    let drafts = compile_writeback_drafts(
        &WritebackInput {
            spec: &spec,
            witness: &witness,
            unique_nodes: &[node],
            eval: &eval,
        },
        &wb,
    )
    .unwrap();
    for draft in &drafts {
        let parsed = parse_document(draft.content.as_bytes()).unwrap();
        assert!(parsed.frontmatter_error.is_none());
        if draft.plane == DraftPlane::Evidence {
            assert!(parsed.wikilinks.is_empty());
        }
    }
}

#[test]
fn dlp_taint_gate_excludes_non_cloud_local_notes_from_refinement_and_blocks_secret_queries() {
    let spec = sample_spec();
    let secret_note = LocalRecallNote {
        locator: Locator::new("vault", "private/creds.md").unwrap(),
        sha256: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned(),
        text: "SECRET_TOKEN internal_vault_only_jargon_xyzzy".to_owned(),
        dlp_cloud_eligible: false,
    };
    let witness = make_witness(3, vec![secret_note], vec![], false);
    let planned = SparcInit::specify(spec)
        .unwrap()
        .record_local_recall(witness)
        .unwrap()
        .compile_plan(&AllowScreener)
        .unwrap();
    let fanned = planned.ingest_fanout(vec![]).unwrap();
    let assess = fanned.analyze_refinement();
    assert!(
        !assess
            .report
            .cross_layer
            .vault_only_blind_spots
            .iter()
            .any(|t| t.contains("xyzzy"))
    );
    assert!(matches!(
        ScreenedQuery::screen("query with SECRET_TOKEN", &AllowScreener),
        Err(ResearchError::DlpBlocked(_))
    ));
}
