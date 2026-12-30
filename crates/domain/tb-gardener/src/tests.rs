//! Test matrix for `tb-gardener`. Everything is pure and Miri-compatible.

use std::collections::BTreeMap;

use tb_cognition::{
    CallonQuadrant, CommunityReport, CommunitySummary, FragileHub, GatewayRow, PeelReport,
    TopologyReport,
};
use tb_contracts::Locator;

use crate::cognitive::{
    CognitiveAction, CognitiveState, DecayRecommendation, StalenessChange, assess_decay,
    classify_cognitive_state, decay_score, diff_source_hashes, effective_half_life,
};
use crate::dlp::{
    ClassifiedNote, DlpEngine, DlpMatchKind, DlpRoute, DlpSurface, DlpTier, REDACTION_MARKER,
    distinct_rule_ids, shannon_entropy,
};
use crate::fsm::{
    CHECKPOINT_SCHEMA, FinishKind, FsmError, GardenerCheckpoint, GardenerEffect, GardenerEvent,
    GardenerFsm, GardenerState, JudgeVerdict, PredicateExpr, StageRole, Usage,
    normalize_expected_score, render_meta_prompt, template_placeholders,
};
use crate::policy::{
    CognitiveStateThresholds, DlpPolicy, FsmPolicy, GardenerPolicy, HygienePolicy, POLICY_SCHEMA,
    PolicyError, ProvidersPolicy,
};
use crate::policy_yaml::parse_policy_yaml;
use crate::sanitize::{
    SanitizeError, append_moc_entries_dedup, preserve_related_bullets, remap_superseded_mocs,
    sanitize_frontmatter,
};

fn vars(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

fn policy_yaml(body: &str) -> String {
    format!("schema: {POLICY_SCHEMA}\n{body}")
}

fn parse_err(body: &str) -> PolicyError {
    parse_policy_yaml(&policy_yaml(body)).expect_err("policy must be rejected")
}

// ---------------------------------------------------------------------------------------------
// policy
// ---------------------------------------------------------------------------------------------

mod policy_tests {
    use super::*;

    #[test]
    #[cfg_attr(
        miri,
        ignore = "regex-automata compile/match is slow under Miri; verified natively"
    )]
    fn default_policy_validates_and_compiles() {
        let policy = GardenerPolicy::default();
        policy.validate().expect("default policy is valid");
        DlpEngine::compile(&policy.dlp).expect("default DLP compiles");
        assert_eq!(policy.providers, ProvidersPolicy::default());
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "regex-automata compile/match is slow under Miri; verified natively"
    )]
    fn schema_only_document_yields_defaults() {
        let parsed = parse_policy_yaml(&policy_yaml("")).expect("parses");
        assert_eq!(parsed, GardenerPolicy::default());
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "regex-automata compile/match is slow under Miri; verified natively"
    )]
    fn schema_is_required_and_exact() {
        assert_eq!(
            parse_policy_yaml("dlp: {}\n"),
            Err(PolicyError::Schema {
                found: String::new()
            })
        );
        assert_eq!(
            parse_policy_yaml("schema: 2brain.gardener-policy/v2\n"),
            Err(PolicyError::Schema {
                found: "2brain.gardener-policy/v2".to_owned()
            })
        );
        assert!(matches!(parse_policy_yaml(""), Err(PolicyError::Yaml(_))));
        assert!(matches!(
            parse_policy_yaml("schema: [unclosed"),
            Err(PolicyError::Yaml(_))
        ));
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "regex-automata compile/match is slow under Miri; verified natively"
    )]
    fn unknown_keys_fail_closed() {
        assert!(matches!(
            parse_policy_yaml(&policy_yaml("surprise: 1\n")),
            Err(PolicyError::UnknownKey { .. })
        ));
        assert!(matches!(
            parse_err("dlp:\n  tier3_phrases: [x]\n"),
            PolicyError::UnknownKey { .. }
        ));
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "regex-automata compile/match is slow under Miri; verified natively"
    )]
    fn raw_api_keys_are_unrepresentable() {
        let err = parse_err(
            "providers:\n  cloud:\n    kind: openai-compatible\n    endpoint_ref: main\n    model: m\n    api_key: sk-live\n",
        );
        assert!(matches!(err, PolicyError::UnknownKey { ref key, .. } if key == "api_key"));
        for bad in ["sk-live-abc", "lower_case", "9LEADING", "WITH SPACE"] {
            let err = parse_err(&format!(
                "providers:\n  cloud:\n    kind: k\n    endpoint_ref: main\n    model: m\n    api_key_env: \"{bad}\"\n"
            ));
            assert!(matches!(err, PolicyError::Invalid { .. }), "{bad}: {err:?}");
        }
        let err = parse_err(
            "providers:\n  cloud:\n    kind: k\n    endpoint_ref: \"https://x.example/v1\"\n    model: m\n",
        );
        assert!(matches!(err, PolicyError::Invalid { .. }));
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "regex-automata compile/match is slow under Miri; verified natively"
    )]
    fn symbolic_providers_parse() {
        let parsed = parse_policy_yaml(&policy_yaml(
            "providers:\n  local:\n    kind: openai-compatible\n    endpoint_ref: local_default\n    model: small\n  cloud:\n    kind: openai-compatible\n    endpoint_ref: cloud_main\n    model: big\n    api_key_env: CLOUD_API_KEY\n",
        ))
        .expect("parses");
        assert_eq!(parsed.providers.local.expect("local").model, "small");
        assert_eq!(
            parsed
                .providers
                .cloud
                .expect("cloud")
                .api_key_env
                .as_deref(),
            Some("CLOUD_API_KEY")
        );
        assert!(parsed.providers.judge.is_none());
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "regex-automata compile/match is slow under Miri; verified natively"
    )]
    fn invalid_and_empty_matching_regexes_are_rejected() {
        assert!(matches!(
            parse_err("dlp:\n  tier1_regexes: [\"(unclosed\"]\n"),
            PolicyError::Regex { index: 0, .. }
        ));
        assert!(matches!(
            parse_err("dlp:\n  redact_regexes: [\"a*\"]\n"),
            PolicyError::Invalid { .. }
        ));
        assert!(matches!(
            parse_err("dlp:\n  tier2_path_patterns: [\"ok\", \"[z-a]\"]\n"),
            PolicyError::Regex { index: 1, .. }
        ));
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "regex-automata compile/match is slow under Miri; verified natively"
    )]
    fn empty_phrase_and_bad_entropy_are_rejected() {
        assert!(matches!(
            parse_err("dlp:\n  tier1_phrases: [\"ok\", \"\"]\n"),
            PolicyError::Invalid { .. }
        ));
        for bad in ["0", "-1.0", "9", ".nan", ".inf"] {
            assert!(
                parse_policy_yaml(&policy_yaml(&format!(
                    "dlp:\n  entropy:\n    threshold: {bad}\n"
                )))
                .is_err(),
                "threshold {bad}"
            );
        }
        assert!(matches!(
            parse_err("dlp:\n  entropy:\n    min_len: 0\n"),
            PolicyError::Invalid { .. }
        ));
        assert!(matches!(
            parse_err("dlp:\n  entropy:\n    min_len: -4\n"),
            PolicyError::Invalid { .. }
        ));
    }

    const TWO_STAGE: &str = "\
fsm:
  entry_stage: triage
  stages:
    triage:
      role: gate
      prompt_template: \"Triage {{path}}\"
      decision_questions:
        - {key: relevant, prompt: \"Is it relevant?\", levels: 4}
    rewrite:
      prompt_template: \"Rewrite {{body}}\"
      gate:
        and:
          - local_valid: true
          - predicate_gte: {key: faithful, min: 0.8}
          - or:
              - score_gte: {key: clarity, min: 3}
              - choice_in: {key: verdict, allowed: [accept, accept_with_edits]}
  transitions:
    triage: {on_pass: rewrite, on_skip: skip, on_fail: hold}
    rewrite: {on_pass: ready}
  thresholds: {decision_go_min: 0.6, decision_skip_max: 0.1}
  budget: {max_tokens_per_note: 1000, max_cost_usd: 0.25, max_generation_attempts: 3}
";

    #[test]
    #[cfg_attr(
        miri,
        ignore = "regex-automata compile/match is slow under Miri; verified natively"
    )]
    fn multi_stage_policy_parses_with_full_gate_grammar() {
        let parsed = parse_policy_yaml(&policy_yaml(TWO_STAGE)).expect("parses");
        let fsm = &parsed.fsm;
        assert_eq!(fsm.entry_stage, "triage");
        assert_eq!(fsm.stages.len(), 2);
        assert_eq!(fsm.stage("triage").expect("triage").role, StageRole::Gate);
        let rewrite = fsm.stage("rewrite").expect("rewrite");
        assert_eq!(rewrite.role, StageRole::Generate);
        assert!(matches!(&rewrite.gate_expr, PredicateExpr::And(items) if items.len() == 3));
        assert_eq!(fsm.budget.max_generation_attempts, 3);
        assert_eq!(fsm.budget.max_tokens_per_note, 1000);
        assert!((fsm.thresholds.decision_go_min - 0.6).abs() < f64::EPSILON);
        assert_eq!(fsm.transition("rewrite").on_fail, crate::fsm::Target::Hold);
        assert!(fsm.stage("nope").is_err());
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "regex-automata compile/match is slow under Miri; verified natively"
    )]
    fn stage_graph_violations_fail_closed() {
        let base = "fsm:\n  entry_stage: a\n  stages:\n    a:\n      prompt_template: \"x\"\n      gate: {local_valid: true}\n";
        // unknown transition target
        assert!(matches!(
            parse_err(&format!(
                "{base}  transitions:\n    a: {{on_pass: ghost}}\n"
            )),
            PolicyError::Invalid { .. }
        ));
        // transition for unknown stage
        assert!(matches!(
            parse_err(&format!(
                "{base}  transitions:\n    ghost: {{on_pass: ready}}\n"
            )),
            PolicyError::Invalid { .. }
        ));
        // self-cycle
        assert!(matches!(
            parse_err(&format!("{base}  transitions:\n    a: {{on_fail: a}}\n")),
            PolicyError::Invalid { .. }
        ));
        // missing entry stage
        assert!(matches!(
            parse_err(
                "fsm:\n  entry_stage: zzz\n  stages:\n    a:\n      prompt_template: \"x\"\n      gate: {local_valid: true}\n"
            ),
            PolicyError::Invalid { .. }
        ));
        // entry_stage required once stages are declared
        assert!(matches!(
            parse_err(
                "fsm:\n  stages:\n    a:\n      prompt_template: \"x\"\n      gate: {local_valid: true}\n"
            ),
            PolicyError::MissingField { .. }
        ));
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "regex-automata compile/match is slow under Miri; verified natively"
    )]
    fn two_stage_cycle_is_rejected() {
        let yaml = "fsm:\n  entry_stage: a\n  stages:\n    a: {prompt_template: x, gate: {local_valid: true}}\n    b: {prompt_template: y, gate: {local_valid: true}}\n  transitions:\n    a: {on_pass: b}\n    b: {on_pass: a}\n";
        assert!(
            matches!(parse_err(yaml), PolicyError::Invalid { reason, .. } if reason.contains("cycle"))
        );
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "regex-automata compile/match is slow under Miri; verified natively"
    )]
    fn empty_reserved_and_malformed_stage_ids_are_rejected() {
        for id in ["\"\"", "ready", "hold", "skip", "\"has space\""] {
            let yaml = format!(
                "fsm:\n  entry_stage: {id}\n  stages:\n    {id}: {{prompt_template: x, gate: {{local_valid: true}}}}\n"
            );
            assert!(parse_policy_yaml(&policy_yaml(&yaml)).is_err(), "id {id}");
        }
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "regex-automata compile/match is slow under Miri; verified natively"
    )]
    fn budgets_and_thresholds_fail_closed() {
        for body in [
            "fsm:\n  budget: {max_tokens_per_note: -1}\n",
            "fsm:\n  budget: {max_cost_usd: -0.1}\n",
            "fsm:\n  budget: {max_cost_usd: .nan}\n",
            "fsm:\n  budget: {max_cost_usd: .inf}\n",
            "fsm:\n  budget: {max_generation_attempts: 0}\n",
            "fsm:\n  budget: {max_generation_attempts: 17}\n",
            "fsm:\n  thresholds: {decision_go_min: .nan}\n",
            "fsm:\n  thresholds: {decision_go_min: 1.5}\n",
            "fsm:\n  thresholds: {decision_go_min: 0.2, decision_skip_max: 0.4}\n",
        ] {
            assert!(parse_policy_yaml(&policy_yaml(body)).is_err(), "{body}");
        }
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "regex-automata compile/match is slow under Miri; verified natively"
    )]
    fn question_and_gate_violations_fail_closed() {
        let stage = |extra: &str| {
            format!(
                "fsm:\n  entry_stage: a\n  stages:\n    a:\n      prompt_template: \"x\"\n{extra}"
            )
        };
        for extra in [
            "      gate: {local_valid: true}\n      decision_questions: [{key: q, prompt: p, levels: 1}]\n",
            "      gate: {local_valid: true}\n      decision_questions: [{key: q, prompt: p, levels: 5000}]\n",
            "      gate: {local_valid: true}\n      decision_questions: [{key: q, prompt: p, levels: 3}, {key: q, prompt: p, levels: 3}]\n",
            "      gate: {local_valid: true}\n      decision_questions: [{key: \"\", prompt: p, levels: 3}]\n",
            "      gate: {and: []}\n",
            "      gate: {all_predicates_gte: .nan}\n",
            "      gate: {choice_in: {key: k, allowed: []}}\n",
            "      gate: {local_valid: false}\n",
            "      gate: {mystery: 1}\n",
            "      gate: {local_valid: true, and: [{local_valid: true}]}\n",
            "      role: gate\n",
            "      role: sorcerer\n      gate: {local_valid: true}\n",
            "",
        ] {
            assert!(
                parse_policy_yaml(&policy_yaml(&stage(extra))).is_err(),
                "{extra}"
            );
        }
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "regex-automata compile/match is slow under Miri; verified natively"
    )]
    fn malformed_template_is_rejected() {
        let yaml = "fsm:\n  entry_stage: a\n  stages:\n    a: {prompt_template: \"oops {{unclosed\", gate: {local_valid: true}}\n";
        assert!(matches!(parse_err(yaml), PolicyError::Invalid { .. }));
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "regex-automata compile/match is slow under Miri; verified natively"
    )]
    fn deeply_nested_gate_is_rejected() {
        let mut gate = "{local_valid: true}".to_owned();
        for _ in 0..20 {
            gate = format!("{{and: [{gate}]}}");
        }
        let yaml = format!(
            "fsm:\n  entry_stage: a\n  stages:\n    a: {{prompt_template: x, gate: {gate}}}\n"
        );
        assert!(parse_policy_yaml(&policy_yaml(&yaml)).is_err());
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "regex-automata compile/match is slow under Miri; verified natively"
    )]
    fn duplicate_block_keys_are_rejected_but_legal_repeats_pass() {
        for dup in [
            "dlp: {}\ndlp: {}\n",
            "dlp:\n  tier1_phrases: [a]\n  tier1_phrases: [b]\n",
            "\"dlp\": {}\n'dlp': {}\n",
            "fsm:\n  stages:\n    a: {prompt_template: x}\n    a: {prompt_template: y}\n",
            "providers:\n  cloud:\n    kind: k\n    model: m\n    kind: z\n",
        ] {
            let err = parse_policy_yaml(&policy_yaml(dup)).expect_err(dup);
            assert!(
                matches!(err, PolicyError::Invalid { ref reason, .. } if reason.contains("duplicate key")),
                "{dup}: {err:?}"
            );
        }
        // same key under different parents / list items / block scalars is legal
        let yaml = "\
fsm:
  entry_stage: a
  stages:
    a:
      prompt_template: |
        key: not a key
        key: still text
      decision_questions:
        - {key: q1, prompt: p, levels: 3}
        - {key: q2, prompt: p, levels: 3}
      gate: {local_valid: true}
    b:
      prompt_template: y
      gate: {local_valid: true}
  transitions:
    a: {on_pass: b}
";
        parse_policy_yaml(&policy_yaml(yaml)).expect("legal repeats parse");
        let seq_items = "dlp:\n  tier1_phrases:\n    - a\n    - a\n";
        parse_policy_yaml(&policy_yaml(seq_items)).expect("repeated list values are not keys");
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "regex-automata compile/match is slow under Miri; verified natively"
    )]
    fn extra_documents_are_rejected() {
        assert!(
            parse_policy_yaml(&format!(
                "schema: {POLICY_SCHEMA}\n---\nschema: {POLICY_SCHEMA}\n"
            ))
            .is_err()
        );
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "regex-automata compile/match is slow under Miri; verified natively"
    )]
    fn hygiene_section_overrides_and_validates() {
        let parsed = parse_policy_yaml(&policy_yaml(
            "hygiene:\n  cognitive: {biased_dominant_share: 0.7, min_nodes: 3, max_targets_per_action: 2}\n  half_life_days: {ephemeral: 3}\n  reinforcement_multiplier: 2\n  grace_days: 1\n  aging_below: 0.6\n  stale_below: 0.3\n",
        ))
        .expect("parses");
        assert_eq!(parsed.hygiene.cognitive.min_nodes, 3);
        assert_eq!(parsed.hygiene.half_life_days.len(), 1);
        assert!((parsed.hygiene.reinforcement_multiplier - 2.0).abs() < f64::EPSILON);
        for bad in [
            "hygiene:\n  reinforcement_multiplier: 0.5\n",
            "hygiene:\n  grace_days: -1\n",
            "hygiene:\n  half_life_days: {x: 0}\n",
            "hygiene:\n  half_life_days: {x: .inf}\n",
            "hygiene:\n  aging_below: 0.2\n  stale_below: 0.5\n",
            "hygiene:\n  cognitive: {focused_max_modularity: 0.9, dispersed_min_modularity: 0.1}\n",
            "hygiene:\n  cognitive: {biased_dominant_share: 2}\n",
        ] {
            assert!(parse_policy_yaml(&policy_yaml(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "regex-automata compile/match is slow under Miri; verified natively"
    )]
    fn dlp_section_replaces_defaults_when_present() {
        let parsed = parse_policy_yaml(&policy_yaml(
            "dlp:\n  tier1_regexes: []\n  tier2_phrases: [\"internal only\"]\n  entropy: {threshold: 4.0, min_len: 20}\n",
        ))
        .expect("parses");
        assert!(parsed.dlp.tier1_regexes.is_empty());
        assert_eq!(parsed.dlp.tier2_phrases, vec!["internal only".to_owned()]);
        assert_eq!(parsed.dlp.entropy.min_len, 20);
        // untouched keys keep generic defaults
        assert_eq!(
            parsed.dlp.redact_regexes,
            DlpPolicy::default().redact_regexes
        );
    }

    #[test]
    fn default_fsm_policy_has_single_acyclic_stage() {
        let fsm = FsmPolicy::default();
        fsm.validate().expect("valid");
        assert_eq!(fsm.stages.len(), 1);
        assert_eq!(
            fsm.transition("refine"),
            &crate::fsm::StageTransition::default()
        );
    }
}

// ---------------------------------------------------------------------------------------------
// dlp
// ---------------------------------------------------------------------------------------------

mod dlp_tests {
    use super::*;

    fn engine() -> &'static DlpEngine {
        static ENGINE: std::sync::OnceLock<DlpEngine> = std::sync::OnceLock::new();
        ENGINE.get_or_init(|| DlpEngine::compile(&DlpPolicy::default()).expect("compiles"))
    }

    fn custom(tier1: &[&str], tier2: &[&str]) -> DlpEngine {
        let policy = DlpPolicy {
            tier1_phrases: tier1.iter().map(|s| (*s).to_owned()).collect(),
            tier2_phrases: tier2.iter().map(|s| (*s).to_owned()).collect(),
            ..DlpPolicy::default()
        };
        DlpEngine::compile(&policy).expect("compiles")
    }

    const HIGH_ENTROPY: &str = "q9Zx3Lm7Vb2NcR8tYw5KpD1fGh6JsA4e";

    #[test]
    fn miri_fast_dlp_phrases_entropy_and_typestates() {
        let policy = DlpPolicy {
            tier1_phrases: vec!["top-secret-codename".to_owned()],
            tier1_regexes: Vec::new(),
            tier2_phrases: vec!["internal-only-project".to_owned()],
            tier2_path_patterns: Vec::new(),
            tier2_regexes: Vec::new(),
            redact_regexes: Vec::new(),
            entropy: crate::EntropyPolicy::default(),
            ..DlpPolicy::default()
        };
        let eng = DlpEngine::compile(&policy).expect("zero-regex policy compiles");
        assert!(matches!(
            eng.classify("inbox/a.md", "---\ntype: note\n---\nClean [[ref]].\n"),
            ClassifiedNote::CloudEligible(ref cp) if cp.frontmatter_raw() == "---\ntype: note\n---\n"
        ));
        assert!(matches!(
            eng.classify("inbox/b.md", "Contains Internal-Only-Project details.\n"),
            ClassifiedNote::LocalOnly(_)
        ));
        assert!(matches!(
            eng.classify("inbox/c.md", "Contains TOP-SECRET-CODENAME.\n"),
            ClassifiedNote::HardBlocked { .. }
        ));
        assert!(matches!(
            eng.classify("inbox/d.md", &format!("token = {HIGH_ENTROPY}\n")),
            ClassifiedNote::HardBlocked { .. }
        ));
        assert!(matches!(
            eng.classify("inbox/e.md", &format!("See [[{HIGH_ENTROPY}]].\n")),
            ClassifiedNote::CloudEligible(_)
        ));
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "regex-automata compile/match is slow under Miri; verified natively"
    )]
    fn unclosed_multiline_wikilink_and_url_userinfo_still_scan_entropy() {
        let multiline = format!(
            "---\ntype: note\n---\nUnclosed [[ref\nSecret: {HIGH_ENTROPY}\nClosing [[ok]]\n"
        );
        assert!(matches!(
            engine().classify("notes/multi.md", &multiline),
            ClassifiedNote::HardBlocked { .. }
        ));

        let url_userinfo = format!(
            "---\ntype: note\n---\nEndpoint: https://admin:{HIGH_ENTROPY}@10.0.0.5:8443/api\n"
        );
        assert!(matches!(
            engine().classify("notes/url.md", &url_userinfo),
            ClassifiedNote::HardBlocked { .. }
        ));
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "regex-automata compile/match is slow under Miri; verified natively"
    )]
    fn clean_note_is_cloud_eligible_with_digest_and_split() {
        let note = "---\ntype: note\n---\n# Title\nPlain prose about gardens.\n";
        let ClassifiedNote::CloudEligible(payload) = engine().classify("notes/a.md", note) else {
            panic!("expected cloud eligible");
        };
        assert_eq!(payload.path(), "notes/a.md");
        assert_eq!(payload.note_hash().len(), 64);
        assert_eq!(payload.frontmatter_raw(), "---\ntype: note\n---\n");
        assert_eq!(payload.body(), "# Title\nPlain prose about gardens.\n");
        assert_eq!(payload.redact_count(), 0);
        assert_eq!(
            engine().classify("notes/a.md", note).route(),
            DlpRoute::CloudEligible
        );
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "regex-automata compile/match is slow under Miri; verified natively"
    )]
    fn note_without_frontmatter_is_all_body() {
        let ClassifiedNote::CloudEligible(payload) = engine().classify("a.md", "just text\n")
        else {
            panic!("expected cloud eligible");
        };
        assert_eq!(payload.frontmatter_raw(), "");
        assert_eq!(payload.body(), "just text\n");
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "regex-automata compile/match is slow under Miri; verified natively"
    )]
    fn redaction_replaces_spans_and_counts_them() {
        let note =
            "---\nowner: boss@corp.example\n---\nMail a@b.io or c@d.io today, again a@b.io.\n";
        let ClassifiedNote::CloudEligible(payload) = engine().classify("a.md", note) else {
            panic!("expected cloud eligible");
        };
        assert_eq!(payload.redact_count(), 4);
        assert!(!payload.body().contains('@'));
        assert!(!payload.frontmatter_raw().contains('@'));
        assert!(payload.body().contains(REDACTION_MARKER));
        // the hash binds the original, not the redacted, bytes
        assert_ne!(
            payload.note_hash(),
            tb_contracts::RevisionDigest::of_bytes(
                format!("{}{}", payload.frontmatter_raw(), payload.body()).as_bytes()
            )
            .to_hex()
        );
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "regex-automata compile/match is slow under Miri; verified natively"
    )]
    fn tier1_regex_hard_blocks_without_leaking_the_secret() {
        let secret = format!("AKIA{}", "ABCDEFGHIJKLMNOP");
        let note = format!("config uses {secret} here\n");
        let ClassifiedNote::HardBlocked { path, reasons } = engine().classify("n.md", &note) else {
            panic!("expected hard block");
        };
        assert_eq!(path, "n.md");
        assert_eq!(reasons.len(), 1);
        let hit = &reasons[0];
        assert_eq!(hit.tier, DlpTier::Tier1);
        assert_eq!(hit.kind, DlpMatchKind::Regex);
        assert_eq!(hit.surface, DlpSurface::Content);
        assert_eq!(hit.rule_id, "tier1.regex.1");
        assert_eq!(&note[hit.start..hit.end], secret);
        let debug = format!("{reasons:?}");
        let json = serde_json::to_string(&reasons).expect("serializes");
        assert!(!debug.contains(&secret) && !json.contains(&secret));
        assert!(json.contains("tier1.regex.1"));
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "regex-automata compile/match is slow under Miri; verified natively"
    )]
    fn tier1_phrase_is_ascii_case_insensitive_and_reports_all_hits() {
        let engine = custom(&["Project Nightfall"], &[]);
        let ClassifiedNote::HardBlocked { reasons, .. } =
            engine.classify("n.md", "see PROJECT NIGHTFALL and project nightfall\n")
        else {
            panic!("expected hard block");
        };
        assert_eq!(reasons.len(), 2);
        assert!(reasons.iter().all(|r| r.rule_id == "tier1.phrase.0"));
        assert!(reasons[0].start < reasons[1].start);
        assert_eq!(
            distinct_rule_ids(&reasons),
            vec!["tier1.phrase.0".to_owned()]
        );
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "regex-automata compile/match is slow under Miri; verified natively"
    )]
    fn tier1_phrase_in_path_blocks() {
        let engine = custom(&["codename"], &[]);
        let ClassifiedNote::HardBlocked { reasons, .. } =
            engine.classify("x/codename/a.md", "ok\n")
        else {
            panic!("expected hard block");
        };
        assert_eq!(reasons[0].surface, DlpSurface::Path);
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "regex-automata compile/match is slow under Miri; verified natively"
    )]
    fn tier2_phrase_and_path_force_local_only() {
        let local_engine = custom(&[], &["client list"]);
        let ClassifiedNote::LocalOnly(local) =
            local_engine.classify("a.md", "---\nk: v\n---\nThe Client List grew\n")
        else {
            panic!("expected local only");
        };
        assert_eq!(local.reasons().len(), 1);
        assert_eq!(local.reasons()[0].tier, DlpTier::Tier2);
        assert!(local.body().contains("Client List"));
        assert_eq!(local.frontmatter_raw(), "---\nk: v\n---\n");
        assert_eq!(local.note_hash().len(), 64);

        let ClassifiedNote::LocalOnly(by_path) =
            engine().classify("vault/Private/x.md", "harmless\n")
        else {
            panic!("expected local only");
        };
        assert_eq!(by_path.reasons()[0].kind, DlpMatchKind::Path);
        assert_eq!(by_path.reasons()[0].surface, DlpSurface::Path);
        assert_eq!(by_path.path(), "vault/Private/x.md");
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "regex-automata compile/match is slow under Miri; verified natively"
    )]
    fn tier1_takes_precedence_over_tier2() {
        let engine = custom(&["alpha"], &["beta"]);
        assert_eq!(
            engine.classify("a.md", "alpha beta\n").route(),
            DlpRoute::HardBlocked
        );
        assert_eq!(
            engine.classify("a.md", "beta only\n").route(),
            DlpRoute::LocalOnly
        );
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "regex-automata compile/match is slow under Miri; verified natively"
    )]
    fn tier2_regex_on_content_forces_local_only() {
        let policy = DlpPolicy {
            tier2_regexes: vec![r"\bTICKET-\d{4}\b".to_owned()],
            ..DlpPolicy::default()
        };
        let engine = DlpEngine::compile(&policy).expect("compiles");
        assert_eq!(
            engine.classify("a.md", "tracked in TICKET-1234\n").route(),
            DlpRoute::LocalOnly
        );
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "regex-automata compile/match is slow under Miri; verified natively"
    )]
    fn entropy_flags_secret_like_tokens_only() {
        let engine = engine();
        let secret_note = format!("token = {HIGH_ENTROPY}\n");
        let ClassifiedNote::HardBlocked { reasons, .. } = engine.classify("n.md", &secret_note)
        else {
            panic!("expected hard block");
        };
        assert_eq!(reasons[0].kind, DlpMatchKind::Entropy);
        assert_eq!(reasons[0].rule_id, "tier1.entropy");
        assert_eq!(&secret_note[reasons[0].start..reasons[0].end], HIGH_ENTROPY);

        let sha = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";
        let benign = format!(
            "commit {sha}\nsentence-transformers-all-minilm-l6-v2-multilingual-embedding stays\n"
        );
        assert_eq!(
            engine.classify("n.md", &benign).route(),
            DlpRoute::CloudEligible
        );
        // short tokens and purely alphabetic tokens never trip the scanner
        assert_eq!(
            engine
                .classify(
                    "n.md",
                    "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ\nx1y2\n"
                )
                .route(),
            DlpRoute::CloudEligible
        );
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "regex-automata compile/match is slow under Miri; verified natively"
    )]
    fn entropy_skips_wikilinks_and_url_paths_but_not_url_queries() {
        let engine = engine();
        let wikilink = format!("see [[{HIGH_ENTROPY}]] and [[{HIGH_ENTROPY}|alias]]\n");
        assert_eq!(
            engine.classify("n.md", &wikilink).route(),
            DlpRoute::CloudEligible
        );

        let url_path = format!("link https://example.org/{HIGH_ENTROPY}/page ok\n");
        assert_eq!(
            engine.classify("n.md", &url_path).route(),
            DlpRoute::CloudEligible
        );

        let url_query = format!("link https://example.org/page?key={HIGH_ENTROPY} ok\n");
        assert_eq!(
            engine.classify("n.md", &url_query).route(),
            DlpRoute::HardBlocked
        );

        let unclosed = format!("broken [[ {HIGH_ENTROPY}\n");
        assert_eq!(
            engine.classify("n.md", &unclosed).route(),
            DlpRoute::HardBlocked
        );
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "regex-automata compile/match is slow under Miri; verified natively"
    )]
    fn entropy_threshold_and_min_len_are_policy_driven() {
        let lenient = DlpPolicy {
            entropy: crate::policy::EntropyPolicy {
                threshold: 5.2,
                min_len: 40,
            },
            ..DlpPolicy::default()
        };
        let engine = DlpEngine::compile(&lenient).expect("compiles");
        assert_eq!(
            engine.classify("n.md", HIGH_ENTROPY).route(),
            DlpRoute::CloudEligible
        );
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "regex-automata compile/match is slow under Miri; verified natively"
    )]
    fn classification_is_deterministic() {
        let engine = engine();
        let note = format!("a {HIGH_ENTROPY} b AKIA{} c\n", "ABCDEFGHIJKLMNOP");
        assert_eq!(
            engine.classify("n.md", &note),
            engine.classify("n.md", &note)
        );
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "regex-automata compile/match is slow under Miri; verified natively"
    )]
    fn payload_debug_never_prints_note_text() {
        let note = "---\nt: x\n---\nSECRET-BODY-TEXT\n";
        let ClassifiedNote::CloudEligible(cloud) = engine().classify("a.md", note) else {
            panic!("expected cloud eligible");
        };
        assert!(!format!("{cloud:?}").contains("SECRET-BODY-TEXT"));
        let engine = custom(&[], &["secret-body"]);
        let ClassifiedNote::LocalOnly(local) = engine.classify("a.md", note) else {
            panic!("expected local only");
        };
        assert!(!format!("{local:?}").contains("SECRET-BODY-TEXT"));
        assert!(format!("{engine:?}").contains("DlpEngine"));
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "regex-automata compile/match is slow under Miri; verified natively"
    )]
    fn compile_rejects_invalid_policy() {
        let bad = DlpPolicy {
            tier1_regexes: vec!["(".to_owned()],
            ..DlpPolicy::default()
        };
        assert!(DlpEngine::compile(&bad).is_err());
        let empty_phrase = DlpPolicy {
            tier2_phrases: vec![String::new()],
            ..DlpPolicy::default()
        };
        assert!(DlpEngine::compile(&empty_phrase).is_err());
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "regex-automata compile/match is slow under Miri; verified natively"
    )]
    fn match_cap_bounds_report_size() {
        let engine = custom(&["x1"], &[]);
        let note = "x1 ".repeat(200);
        let ClassifiedNote::HardBlocked { reasons, .. } = engine.classify("a.md", &note) else {
            panic!("expected hard block");
        };
        assert_eq!(reasons.len(), 32);
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "regex-automata compile/match is slow under Miri; verified natively"
    )]
    fn multibyte_content_keeps_spans_on_char_boundaries() {
        let engine = custom(&["тайна"], &[]);
        let note = format!("привет ТАЙНА мир {HIGH_ENTROPY} 日本語\n");
        let ClassifiedNote::HardBlocked { reasons, .. } = engine.classify("a.md", &note) else {
            panic!("expected hard block");
        };
        for hit in &reasons {
            assert!(note.is_char_boundary(hit.start) && note.is_char_boundary(hit.end));
        }
        assert!(reasons.iter().any(|r| r.kind == DlpMatchKind::Entropy));
    }

    #[test]
    fn shannon_entropy_reference_values() {
        assert!(shannon_entropy("").abs() < f64::EPSILON);
        assert!(shannon_entropy("aaaa").abs() < f64::EPSILON);
        assert!((shannon_entropy("abcd") - 2.0).abs() < 1e-12);
        assert!((shannon_entropy(HIGH_ENTROPY) - 5.0).abs() < 1e-12);
    }
}

// ---------------------------------------------------------------------------------------------
// fsm
// ---------------------------------------------------------------------------------------------

mod fsm_tests {
    use super::*;

    fn step(
        state: GardenerState,
        event: GardenerEvent,
        policy: &FsmPolicy,
    ) -> (GardenerState, Vec<GardenerEffect>) {
        GardenerFsm::step(state, event, policy).expect("step ok")
    }

    fn passing_verdict() -> JudgeVerdict {
        JudgeVerdict {
            predicates: BTreeMap::from([("faithful".to_owned(), 0.9)]),
            local_valid: true,
            ..JudgeVerdict::default()
        }
    }

    fn answers(value: f64) -> GardenerEvent {
        GardenerEvent::decision_answered(
            BTreeMap::from([("needs_improvement".to_owned(), value)]),
            Usage::default(),
        )
    }

    fn to_awaiting_decision(policy: &FsmPolicy) -> GardenerState {
        let (s, e) = step(
            GardenerState::Queued,
            GardenerEvent::DlpClassified(DlpRoute::CloudEligible),
            policy,
        );
        assert!(e.is_empty());
        let (s, e) = step(s, GardenerEvent::Begin, policy);
        assert!(
            matches!(e.as_slice(), [GardenerEffect::RequestDecision { stage, route, questions }]
            if stage == "refine" && *route == DlpRoute::CloudEligible && questions.len() == 1)
        );
        s
    }

    fn tokens(n: u64) -> Usage {
        Usage {
            tokens: n,
            cost_usd: 0.0,
        }
    }

    #[test]
    fn render_substitutes_deterministically() {
        let v = vars(&[("path", "a.md"), ("body", "text")]);
        assert_eq!(
            render_meta_prompt("P={{path}} B={{ body }} P={{path}}", &v).expect("renders"),
            "P=a.md B=text P=a.md"
        );
        assert_eq!(
            render_meta_prompt("no vars", &v).expect("renders"),
            "no vars"
        );
    }

    #[test]
    fn render_fails_closed() {
        let v = vars(&[("a", "1")]);
        assert_eq!(
            render_meta_prompt("{{a}} {{missing}}", &v),
            Err(FsmError::UnresolvedPlaceholder("missing".to_owned()))
        );
        assert_eq!(
            render_meta_prompt("x {{a", &v),
            Err(FsmError::MalformedPlaceholder(2))
        );
        assert!(matches!(
            render_meta_prompt("{{}}", &v),
            Err(FsmError::MalformedPlaceholder(0))
        ));
        assert!(matches!(
            render_meta_prompt("{{a b}}", &v),
            Err(FsmError::MalformedPlaceholder(0))
        ));
        assert_eq!(render_meta_prompt("   ", &v), Err(FsmError::EmptyPrompt));
        assert_eq!(
            render_meta_prompt("{{a}}", &vars(&[("a", "  ")])),
            Err(FsmError::EmptyPrompt)
        );
    }

    #[test]
    fn render_does_not_rescan_substituted_values() {
        let v = vars(&[("body", "inject {{path}} now"), ("path", "P")]);
        assert_eq!(
            render_meta_prompt("{{body}}", &v).expect("renders"),
            "inject {{path}} now"
        );
    }

    #[test]
    fn template_placeholders_lists_names_in_order() {
        assert_eq!(
            template_placeholders("{{b}} {{a}} {{b}}").expect("ok"),
            vec!["b", "a", "b"]
        );
        assert!(template_placeholders("{{").is_err());
        assert!(template_placeholders("").is_err());
    }

    #[test]
    fn normalizer_maps_zero_based_to_one_based() {
        assert!((normalize_expected_score(0.0, 5).expect("ok") - 1.0).abs() < f64::EPSILON);
        assert!((normalize_expected_score(4.0, 5).expect("ok") - 5.0).abs() < f64::EPSILON);
        assert!((normalize_expected_score(1.5, 4).expect("ok") - 2.5).abs() < f64::EPSILON);
        assert!((normalize_expected_score(-1e-12, 3).expect("ok") - 1.0).abs() < f64::EPSILON);
        assert!((normalize_expected_score(2.0 + 1e-12, 3).expect("ok") - 3.0).abs() < f64::EPSILON);
    }

    #[test]
    fn normalizer_rejects_bad_input() {
        assert_eq!(
            normalize_expected_score(0.0, 1),
            Err(FsmError::InvalidLevels(1))
        );
        assert_eq!(
            normalize_expected_score(0.0, 0),
            Err(FsmError::InvalidLevels(0))
        );
        assert_eq!(
            normalize_expected_score(f64::NAN, 5),
            Err(FsmError::NonFiniteScore)
        );
        assert_eq!(
            normalize_expected_score(f64::INFINITY, 5),
            Err(FsmError::NonFiniteScore)
        );
        assert!(matches!(
            normalize_expected_score(4.1, 5),
            Err(FsmError::ScoreOutOfRange { max: 4, .. })
        ));
        assert!(matches!(
            normalize_expected_score(-0.1, 5),
            Err(FsmError::ScoreOutOfRange { .. })
        ));
    }

    #[test]
    fn predicate_expressions_fail_closed() {
        let v = JudgeVerdict {
            predicates: BTreeMap::from([("a".to_owned(), 0.9), ("b".to_owned(), 0.5)]),
            scores: BTreeMap::from([("clarity".to_owned(), 4.0), ("nan".to_owned(), f64::NAN)]),
            choices: BTreeMap::from([("verdict".to_owned(), "accept".to_owned())]),
            local_valid: true,
            ..JudgeVerdict::default()
        };
        assert!(PredicateExpr::AllPredicatesGte(0.5).eval(&v));
        assert!(!PredicateExpr::AllPredicatesGte(0.6).eval(&v));
        assert!(!PredicateExpr::AllPredicatesGte(0.0).eval(&JudgeVerdict::default()));
        assert!(
            PredicateExpr::PredicateGte {
                key: "a".into(),
                min: 0.9
            }
            .eval(&v)
        );
        assert!(
            !PredicateExpr::PredicateGte {
                key: "missing".into(),
                min: 0.0
            }
            .eval(&v)
        );
        assert!(
            PredicateExpr::ScoreGte {
                key: "clarity".into(),
                min: 4.0
            }
            .eval(&v)
        );
        assert!(
            !PredicateExpr::ScoreGte {
                key: "nan".into(),
                min: 0.0
            }
            .eval(&v)
        );
        let choice = |allowed: &[&str]| PredicateExpr::ChoiceIn {
            key: "verdict".into(),
            allowed: allowed.iter().map(|s| (*s).to_owned()).collect(),
        };
        assert!(choice(&["accept", "x"]).eval(&v));
        assert!(!choice(&["reject"]).eval(&v));
        assert!(PredicateExpr::LocalValid.eval(&v));
        assert!(!PredicateExpr::LocalValid.eval(&JudgeVerdict::default()));
        assert!(!PredicateExpr::And(Vec::new()).eval(&v));
        assert!(!PredicateExpr::Or(Vec::new()).eval(&v));
        assert!(
            PredicateExpr::Or(vec![
                PredicateExpr::AllPredicatesGte(0.99),
                PredicateExpr::LocalValid
            ])
            .eval(&v)
        );
        assert!(
            !PredicateExpr::And(vec![
                PredicateExpr::LocalValid,
                PredicateExpr::AllPredicatesGte(0.99)
            ])
            .eval(&v)
        );
    }

    #[test]
    fn happy_path_reaches_ready_for_apply() {
        let policy = FsmPolicy::default();
        let s = to_awaiting_decision(&policy);
        let (s, e) = step(s, answers(4.0), &policy);
        assert_eq!(
            e,
            vec![GardenerEffect::RequestGeneration {
                stage: "refine".into(),
                route: DlpRoute::CloudEligible,
                attempt: 1
            }]
        );
        let (s, e) = step(s, GardenerEvent::Generated { usage: tokens(100) }, &policy);
        assert!(matches!(
            e.as_slice(),
            [GardenerEffect::RequestJudge { .. }]
        ));
        let (s, e) = step(
            s,
            GardenerEvent::Judged {
                verdict: passing_verdict(),
                usage: tokens(50),
            },
            &policy,
        );
        assert_eq!(e, vec![GardenerEffect::Finished(FinishKind::ReadyForApply)]);
        let GardenerState::ReadyForApply { progress } = s else {
            panic!("expected ReadyForApply");
        };
        assert_eq!(progress.spent.tokens, 150);
        assert_eq!(progress.route, DlpRoute::CloudEligible);
    }

    #[test]
    fn hard_block_is_terminal_and_emits_finish() {
        let policy = FsmPolicy::default();
        let (s, e) = step(
            GardenerState::Queued,
            GardenerEvent::DlpClassified(DlpRoute::HardBlocked),
            &policy,
        );
        assert_eq!(s, GardenerState::HardBlocked);
        assert_eq!(e, vec![GardenerEffect::Finished(FinishKind::HardBlocked)]);
        assert_eq!(
            GardenerFsm::step(s, GardenerEvent::Begin, &policy),
            Err(FsmError::Terminal("hard_blocked"))
        );
    }

    #[test]
    fn local_route_is_carried_through_effects() {
        let policy = FsmPolicy::default();
        let (s, _) = step(
            GardenerState::Queued,
            GardenerEvent::DlpClassified(DlpRoute::LocalOnly),
            &policy,
        );
        let (_, e) = step(s, GardenerEvent::Begin, &policy);
        assert!(matches!(
            e.as_slice(),
            [GardenerEffect::RequestDecision {
                route: DlpRoute::LocalOnly,
                ..
            }]
        ));
    }

    #[test]
    fn decision_below_skip_threshold_skips() {
        let policy = FsmPolicy::default();
        let s = to_awaiting_decision(&policy);
        let (s, e) = step(s, answers(0.0), &policy);
        assert_eq!(s, GardenerState::Skipped);
        assert_eq!(e, vec![GardenerEffect::Finished(FinishKind::Skipped)]);
    }

    #[test]
    fn inconclusive_decision_holds() {
        let policy = FsmPolicy::default();
        let s = to_awaiting_decision(&policy);
        let (s, e) = step(s, answers(1.5), &policy);
        assert_eq!(
            s,
            GardenerState::Hold {
                reasons: vec!["decision_inconclusive:refine".to_owned()]
            }
        );
        assert_eq!(e, vec![GardenerEffect::Finished(FinishKind::Hold)]);
    }

    #[test]
    fn malformed_decision_answers_are_errors_not_states() {
        let policy = FsmPolicy::default();
        let s = to_awaiting_decision(&policy);
        let empty = GardenerEvent::decision_answered(BTreeMap::new(), Usage::default());
        assert_eq!(
            GardenerFsm::step(s.clone(), empty, &policy),
            Err(FsmError::MissingAnswer("needs_improvement".to_owned()))
        );
        let extra = GardenerEvent::decision_answered(
            BTreeMap::from([
                ("needs_improvement".to_owned(), 3.0),
                ("rogue".to_owned(), 1.0),
            ]),
            Usage::default(),
        );
        assert_eq!(
            GardenerFsm::step(s.clone(), extra, &policy),
            Err(FsmError::UnexpectedAnswer("rogue".to_owned()))
        );
        assert!(matches!(
            GardenerFsm::step(s.clone(), answers(9.0), &policy),
            Err(FsmError::ScoreOutOfRange { .. })
        ));
        assert_eq!(
            GardenerFsm::step(s, answers(f64::NAN), &policy),
            Err(FsmError::NonFiniteScore)
        );
    }

    #[test]
    fn judge_failure_retries_then_follows_on_fail() {
        let policy = FsmPolicy::default();
        let s = to_awaiting_decision(&policy);
        let (s, _) = step(s, answers(4.0), &policy);
        let (s, _) = step(s, GardenerEvent::Generated { usage: tokens(1) }, &policy);
        let failing = || GardenerEvent::Judged {
            verdict: JudgeVerdict::default(),
            usage: tokens(1),
        };
        let (s, e) = step(s, failing(), &policy);
        assert_eq!(
            e,
            vec![GardenerEffect::RequestGeneration {
                stage: "refine".into(),
                route: DlpRoute::CloudEligible,
                attempt: 2
            }]
        );
        let (s, _) = step(s, GardenerEvent::Generated { usage: tokens(1) }, &policy);
        let (s, e) = step(s, failing(), &policy);
        assert_eq!(
            s,
            GardenerState::Hold {
                reasons: vec!["judge_rejected:refine".to_owned()]
            }
        );
        assert_eq!(e, vec![GardenerEffect::Finished(FinishKind::Hold)]);
    }

    #[test]
    fn token_and_cost_budgets_hold_with_reasons() {
        let policy = FsmPolicy::default();
        let s = to_awaiting_decision(&policy);
        let (s, _) = step(s, answers(4.0), &policy);
        let over = Usage {
            tokens: policy.budget.max_tokens_per_note + 1,
            cost_usd: policy.budget.max_cost_usd + 1.0,
        };
        let (s, _) = step(s, GardenerEvent::Generated { usage: over }, &policy);
        assert_eq!(
            s,
            GardenerState::Hold {
                reasons: vec![
                    "token_budget_exceeded".into(),
                    "cost_budget_exceeded".into()
                ]
            }
        );
    }

    #[test]
    fn exactly_at_budget_is_allowed_and_nan_cost_trips_the_cap() {
        let policy = FsmPolicy::default();
        let s = to_awaiting_decision(&policy);
        let (s, _) = step(s, answers(4.0), &policy);
        let at_cap = Usage {
            tokens: policy.budget.max_tokens_per_note,
            cost_usd: policy.budget.max_cost_usd,
        };
        let (s, _) = step(s, GardenerEvent::Generated { usage: at_cap }, &policy);
        assert!(matches!(s, GardenerState::AwaitingJudge { .. }));
        let nan = Usage {
            tokens: 0,
            cost_usd: f64::NAN,
        };
        let (s, _) = step(
            s,
            GardenerEvent::Judged {
                verdict: passing_verdict(),
                usage: nan,
            },
            &policy,
        );
        assert_eq!(
            s,
            GardenerState::Hold {
                reasons: vec!["cost_budget_exceeded".into()]
            }
        );
    }

    #[test]
    fn negative_cost_cannot_refund_budget() {
        let policy = FsmPolicy::default();
        let s = to_awaiting_decision(&policy);
        let (s, _) = step(s, answers(4.0), &policy);
        let refund = Usage {
            tokens: 0,
            cost_usd: -100.0,
        };
        let (s, _) = step(s, GardenerEvent::Generated { usage: refund }, &policy);
        let GardenerState::AwaitingJudge { progress, .. } = s else {
            panic!("expected AwaitingJudge");
        };
        assert!(progress.spent.cost_usd.abs() < f64::EPSILON);
    }

    #[test]
    fn provider_failure_holds_from_any_live_state() {
        let policy = FsmPolicy::default();
        let (s, e) = step(
            GardenerState::Queued,
            GardenerEvent::ProviderFailed {
                reason: "timeout".into(),
            },
            &policy,
        );
        assert_eq!(
            s,
            GardenerState::Hold {
                reasons: vec!["provider_failed: timeout".into()]
            }
        );
        assert_eq!(e, vec![GardenerEffect::Finished(FinishKind::Hold)]);
    }

    #[test]
    fn illegal_events_and_terminal_states_are_errors() {
        let policy = FsmPolicy::default();
        assert_eq!(
            GardenerFsm::step(GardenerState::Queued, GardenerEvent::Begin, &policy),
            Err(FsmError::WrongEvent {
                state: "queued",
                event: "begin"
            })
        );
        let s = to_awaiting_decision(&policy);
        assert_eq!(
            GardenerFsm::step(s, GardenerEvent::Generated { usage: tokens(1) }, &policy),
            Err(FsmError::WrongEvent {
                state: "awaiting_decision",
                event: "generated"
            })
        );
        for terminal in [
            GardenerState::Skipped,
            GardenerState::HardBlocked,
            GardenerState::Hold { reasons: vec![] },
        ] {
            assert!(terminal.is_terminal());
            assert!(matches!(
                GardenerFsm::step(terminal, GardenerEvent::Begin, &policy),
                Err(FsmError::Terminal(_))
            ));
        }
    }

    #[test]
    fn unknown_stage_in_state_is_an_error() {
        let policy = FsmPolicy::default();
        let state = GardenerState::AwaitingJudge {
            stage: "ghost".into(),
            progress: crate::fsm::Progress {
                route: DlpRoute::LocalOnly,
                spent: Usage::default(),
                attempts: 1,
            },
        };
        assert_eq!(
            GardenerFsm::step(
                state,
                GardenerEvent::Judged {
                    verdict: passing_verdict(),
                    usage: Usage::default()
                },
                &policy
            ),
            Err(FsmError::UnknownStage("ghost".into()))
        );
    }

    #[test]
    fn begin_with_unknown_entry_stage_is_an_error() {
        let policy = FsmPolicy {
            entry_stage: "ghost".into(),
            ..FsmPolicy::default()
        };
        let state = GardenerState::DlpClassified {
            route: DlpRoute::LocalOnly,
        };
        assert_eq!(
            GardenerFsm::step(state, GardenerEvent::Begin, &policy),
            Err(FsmError::UnknownStage("ghost".into()))
        );
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "regex-automata compile/match is slow under Miri; verified natively"
    )]
    fn declarative_two_stage_pipeline_runs_gate_then_generate() {
        let policy = parse_policy_yaml(&policy_yaml(TWO_STAGE_FSM))
            .expect("parses")
            .fsm;
        let (s, _) = step(
            GardenerState::Queued,
            GardenerEvent::DlpClassified(DlpRoute::CloudEligible),
            &policy,
        );
        let (s, e) = step(s, GardenerEvent::Begin, &policy);
        assert!(
            matches!(e.as_slice(), [GardenerEffect::RequestDecision { stage, .. }] if stage == "triage")
        );
        let ask = |v: f64| {
            GardenerEvent::decision_answered(
                BTreeMap::from([("relevant".to_owned(), v)]),
                Usage::default(),
            )
        };
        // gate passes (3/3 = 1.0) and routes straight into the generate stage, which has no questions
        let (s, e) = step(s, ask(3.0), &policy);
        assert!(
            matches!(e.as_slice(), [GardenerEffect::RequestGeneration { stage, attempt: 1, .. }] if stage == "rewrite")
        );
        let (s, _) = step(s, GardenerEvent::Generated { usage: tokens(10) }, &policy);
        let (s, e) = step(
            s,
            GardenerEvent::Judged {
                verdict: passing_verdict(),
                usage: tokens(10),
            },
            &policy,
        );
        assert_eq!(e, vec![GardenerEffect::Finished(FinishKind::ReadyForApply)]);
        let GardenerState::ReadyForApply { progress } = s else {
            panic!("expected ReadyForApply");
        };
        assert_eq!(progress.spent.tokens, 20);
    }

    #[test]
    fn decision_usage_counts_against_token_budget() {
        let mut policy = FsmPolicy::default();
        policy.budget.max_tokens_per_note = 100;
        let s = to_awaiting_decision(&policy);
        let (s, e) = step(
            s,
            GardenerEvent::decision_answered(
                BTreeMap::from([("needs_improvement".to_owned(), 4.0)]),
                tokens(150),
            ),
            &policy,
        );
        assert_eq!(
            s,
            GardenerState::Hold {
                reasons: vec!["token_budget_exceeded".to_owned()]
            }
        );
        assert_eq!(e, vec![GardenerEffect::Finished(FinishKind::Hold)]);
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "regex-automata compile/match is slow under Miri; verified natively"
    )]
    fn gate_stage_skip_and_hold_follow_transitions() {
        let policy = parse_policy_yaml(&policy_yaml(TWO_STAGE_FSM))
            .expect("parses")
            .fsm;
        let start = || {
            let (s, _) = step(
                GardenerState::Queued,
                GardenerEvent::DlpClassified(DlpRoute::LocalOnly),
                &policy,
            );
            step(s, GardenerEvent::Begin, &policy).0
        };
        let ask = |v: f64| {
            GardenerEvent::decision_answered(
                BTreeMap::from([("relevant".to_owned(), v)]),
                Usage::default(),
            )
        };
        assert_eq!(step(start(), ask(0.0), &policy).0, GardenerState::Skipped);
        assert_eq!(
            step(start(), ask(1.2), &policy).0,
            GardenerState::Hold {
                reasons: vec!["decision_inconclusive:triage".into()]
            }
        );
    }

    const TWO_STAGE_FSM: &str = "\
fsm:
  entry_stage: triage
  stages:
    triage:
      role: gate
      prompt_template: \"Triage {{path}}\"
      decision_questions:
        - {key: relevant, prompt: \"Relevant?\", levels: 4}
    rewrite:
      prompt_template: \"Rewrite {{body}}\"
      gate:
        and:
          - local_valid: true
          - predicate_gte: {key: faithful, min: 0.8}
  transitions:
    triage: {on_pass: rewrite}
    rewrite: {on_pass: ready}
";

    #[test]
    fn checkpoint_roundtrips_every_state_shape() {
        let progress = crate::fsm::Progress {
            route: DlpRoute::LocalOnly,
            spent: Usage {
                tokens: 7,
                cost_usd: 0.125,
            },
            attempts: 2,
        };
        let states = [
            GardenerState::Queued,
            GardenerState::DlpClassified {
                route: DlpRoute::CloudEligible,
            },
            GardenerState::AwaitingDecision {
                stage: "s".into(),
                progress: progress.clone(),
            },
            GardenerState::AwaitingGeneration {
                stage: "s".into(),
                progress: progress.clone(),
            },
            GardenerState::AwaitingJudge {
                stage: "s".into(),
                progress: progress.clone(),
            },
            GardenerState::ReadyForApply { progress },
            GardenerState::Hold {
                reasons: vec!["a".into(), "b".into()],
            },
            GardenerState::Skipped,
            GardenerState::HardBlocked,
        ];
        for state in states {
            let cp = GardenerCheckpoint::new("notes/a.md", "ab".repeat(32), state);
            let json = cp.to_json().expect("serializes");
            assert!(json.contains(CHECKPOINT_SCHEMA));
            assert_eq!(GardenerCheckpoint::from_json(&json).expect("parses"), cp);
        }
    }

    #[test]
    fn checkpoint_rejects_wrong_schema_unknown_fields_and_garbage() {
        let good = GardenerCheckpoint::new("a.md", "h", GardenerState::Queued)
            .to_json()
            .expect("serializes");
        let wrong = good.replace(CHECKPOINT_SCHEMA, "2brain.gardener-checkpoint/v0");
        assert!(matches!(
            GardenerCheckpoint::from_json(&wrong),
            Err(FsmError::Checkpoint(m)) if m.contains("unsupported schema")
        ));
        let extra = good.replacen('{', "{\"extra\":1,", 1);
        assert!(matches!(
            GardenerCheckpoint::from_json(&extra),
            Err(FsmError::Checkpoint(_))
        ));
        assert!(GardenerCheckpoint::from_json("not json").is_err());
        assert!(GardenerCheckpoint::from_json("{\"schema\":\"x\"}").is_err());
    }

    #[test]
    fn step_is_deterministic_and_resumable_from_checkpoint() {
        let policy = FsmPolicy::default();
        let s = to_awaiting_decision(&policy);
        let cp = GardenerCheckpoint::new("a.md", "h", s.clone());
        let resumed = GardenerCheckpoint::from_json(&cp.to_json().expect("ser"))
            .expect("de")
            .state;
        assert_eq!(resumed, s);
        assert_eq!(
            step(s, answers(4.0), &policy),
            step(resumed, answers(4.0), &policy)
        );
    }
}

// ---------------------------------------------------------------------------------------------
// cognitive
// ---------------------------------------------------------------------------------------------

mod cognitive_tests {
    use super::*;

    fn loc(name: &str) -> Locator {
        Locator::new("repo", format!("{name}.md")).expect("locator")
    }

    fn community(id: usize, size: usize, rep: &str) -> CommunitySummary {
        CommunitySummary {
            id,
            size,
            internal_edges: size,
            external_edges: 1,
            density: 0.5,
            centrality: 0.1,
            influence_share: 0.25,
            quadrant: CallonQuadrant::Niche,
            representatives: vec![loc(rep)],
        }
    }

    fn gateway(name: &str) -> GatewayRow {
        GatewayRow {
            locator: loc(name),
            betweenness: 1.0,
            degree: 2,
            gateway_ratio: 0.5,
        }
    }

    fn topology(modularity: f64, sizes: &[usize], fragile: &[&str]) -> TopologyReport {
        let communities: Vec<CommunitySummary> = sizes
            .iter()
            .enumerate()
            .map(|(i, &size)| community(i, size, &format!("rep{i}")))
            .collect();
        TopologyReport {
            node_count: sizes.iter().sum(),
            edge_count: 10,
            top_betweenness: Vec::new(),
            top_betweenness_total: 0,
            top_betweenness_truncated: false,
            top_gateways: vec![gateway("gw1"), gateway("gw2"), gateway("gw3")],
            top_gateways_total: 3,
            top_gateways_truncated: false,
            communities: CommunityReport {
                modularity,
                null_mean_modularity: 0.0,
                null_std_modularity: 0.0,
                modularity_z_score: 0.0,
                mean_nmi: 1.0,
                min_nmi: 1.0,
                top4_bc_entropy: 1.5,
                community_count: communities.len(),
                communities,
                communities_truncated: false,
            },
            peel: PeelReport {
                masked_hubs: Vec::new(),
                residual_gateways: Vec::new(),
                residual_gateways_total: 0,
                residual_gateways_truncated: false,
                residual_community_count: 0,
            },
            fragile_hubs: fragile
                .iter()
                .map(|n| FragileHub {
                    locator: loc(n),
                    degree: 9,
                })
                .collect(),
            fragile_hubs_total: fragile.len(),
            fragile_hubs_truncated: false,
            discourse: Default::default(),
        }
    }

    fn actions(report: &crate::cognitive::CognitiveStateReport) -> Vec<CognitiveAction> {
        report.recommendations.iter().map(|r| r.action).collect()
    }

    #[test]
    fn four_states_route_by_policy_thresholds() {
        let t = CognitiveStateThresholds::default();
        let biased = classify_cognitive_state(&topology(0.3, &[14, 3, 3], &[]), &t);
        assert_eq!(biased.state, CognitiveState::Biased);
        assert!(biased.dominant_share >= 0.6);
        assert_eq!(
            actions(&biased),
            vec![
                CognitiveAction::DiversifyTopics,
                CognitiveAction::DevelopPeripheralTopics
            ]
        );

        let dispersed = classify_cognitive_state(&topology(0.7, &[5, 5, 5, 5], &[]), &t);
        assert_eq!(dispersed.state, CognitiveState::Dispersed);
        assert_eq!(
            actions(&dispersed),
            vec![
                CognitiveAction::BridgeCommunities,
                CognitiveAction::ConsolidateClusters
            ]
        );

        let diversified = classify_cognitive_state(&topology(0.5, &[5, 5, 5, 5], &[]), &t);
        assert_eq!(diversified.state, CognitiveState::Diversified);
        assert_eq!(
            actions(&diversified),
            vec![CognitiveAction::StrengthenGateways]
        );

        let focused = classify_cognitive_state(&topology(0.2, &[5, 5, 5, 5], &[]), &t);
        assert_eq!(focused.state, CognitiveState::Focused);
        assert_eq!(
            actions(&focused),
            vec![
                CognitiveAction::BridgeCommunities,
                CognitiveAction::DevelopPeripheralTopics
            ]
        );
    }

    #[test]
    fn boundaries_are_inclusive_at_thresholds() {
        let t = CognitiveStateThresholds::default();
        // modularity exactly at the dispersed threshold
        assert_eq!(
            classify_cognitive_state(&topology(0.65, &[5, 5, 5, 5], &[]), &t).state,
            CognitiveState::Dispersed
        );
        // exactly at the focused/diversified boundary
        assert_eq!(
            classify_cognitive_state(&topology(0.4, &[5, 5, 5, 5], &[]), &t).state,
            CognitiveState::Diversified
        );
        // dominant share exactly 0.6 (12 of 20)
        assert_eq!(
            classify_cognitive_state(&topology(0.5, &[12, 4, 4], &[]), &t).state,
            CognitiveState::Biased
        );
    }

    #[test]
    fn thresholds_come_from_policy_not_constants() {
        let strict = CognitiveStateThresholds {
            biased_dominant_share: 0.2,
            ..CognitiveStateThresholds::default()
        };
        assert_eq!(
            classify_cognitive_state(&topology(0.5, &[5, 5, 5, 5], &[]), &strict).state,
            CognitiveState::Biased
        );
    }

    #[test]
    fn insufficient_data_only_asks_for_more_notes() {
        let t = CognitiveStateThresholds::default();
        let small = classify_cognitive_state(&topology(0.9, &[3, 2], &["hub"]), &t);
        assert!(small.insufficient_data);
        assert_eq!(small.state, CognitiveState::Focused);
        assert_eq!(actions(&small), vec![CognitiveAction::CollectMoreNotes]);
        let empty = classify_cognitive_state(&topology(0.0, &[], &[]), &t);
        assert!(empty.insufficient_data);
        assert!(empty.dominant_share.abs() < f64::EPSILON);
    }

    #[test]
    fn ranks_are_sequential_and_fragile_hubs_come_last_with_bounded_targets() {
        let t = CognitiveStateThresholds {
            max_targets_per_action: 2,
            ..CognitiveStateThresholds::default()
        };
        let report =
            classify_cognitive_state(&topology(0.5, &[5, 5, 5, 5], &["h1", "h2", "h3"]), &t);
        let ranks: Vec<u32> = report.recommendations.iter().map(|r| r.rank).collect();
        assert_eq!(ranks, vec![1, 2]);
        let last = report.recommendations.last().expect("rec");
        assert_eq!(last.action, CognitiveAction::ReinforceFragileHubs);
        assert_eq!(last.targets, vec![loc("h1"), loc("h2")]);
        assert_eq!(
            report.recommendations[0].targets,
            vec![loc("gw1"), loc("gw2")]
        );
    }

    #[test]
    fn peripheral_targets_start_from_the_smallest_community() {
        let t = CognitiveStateThresholds::default();
        let report = classify_cognitive_state(&topology(0.3, &[14, 4, 2], &[]), &t);
        let peripheral = report
            .recommendations
            .iter()
            .find(|r| r.action == CognitiveAction::DevelopPeripheralTopics)
            .expect("rec");
        assert_eq!(peripheral.targets.first(), Some(&loc("rep2")));
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "regex-automata compile/match is slow under Miri; verified natively"
    )]
    fn classification_is_deterministic() {
        let t = CognitiveStateThresholds::default();
        let topo = topology(0.3, &[14, 4, 4, 4], &["h"]);
        assert_eq!(
            classify_cognitive_state(&topo, &t),
            classify_cognitive_state(&topo, &t)
        );
    }

    #[test]
    fn half_life_scales_with_reinforcements() {
        assert!((effective_half_life(10.0, 0, 1.5) - 10.0).abs() < 1e-12);
        assert!((effective_half_life(10.0, 2, 1.5) - 22.5).abs() < 1e-12);
        assert!((effective_half_life(10.0, 3, 1.0) - 10.0).abs() < 1e-12);
        // multiplier below 1 or non-finite is treated as 1; invalid base fails safe
        assert!((effective_half_life(10.0, 5, 0.5) - 10.0).abs() < 1e-12);
        assert!((effective_half_life(10.0, 5, f64::NAN) - 10.0).abs() < 1e-12);
        assert!(effective_half_life(0.0, 1, 2.0).abs() < f64::EPSILON);
        assert!(effective_half_life(-3.0, 1, 2.0).abs() < f64::EPSILON);
        assert!(effective_half_life(f64::NAN, 1, 2.0).abs() < f64::EPSILON);
        // exponent is capped so the value stays finite
        assert!(effective_half_life(1e300, u32::MAX, 1e10).is_finite());
        assert_eq!(
            effective_half_life(1.0, 64, 2.0).to_bits(),
            effective_half_life(1.0, 10_000, 2.0).to_bits()
        );
    }

    #[test]
    fn decay_score_follows_half_life_law() {
        assert!((decay_score(0.0, 10.0) - 1.0).abs() < 1e-12);
        assert!((decay_score(10.0, 10.0) - 0.5).abs() < 1e-12);
        assert!((decay_score(20.0, 10.0) - 0.25).abs() < 1e-12);
        assert!((decay_score(-5.0, 10.0) - 1.0).abs() < 1e-12);
        assert!(decay_score(f64::NAN, 10.0).abs() < f64::EPSILON);
        assert!(decay_score(f64::INFINITY, 10.0).abs() < f64::EPSILON);
        assert!(decay_score(5.0, 0.0).abs() < f64::EPSILON);
        assert!(decay_score(5.0, f64::NAN).abs() < f64::EPSILON);
        let s = decay_score(3.0, 10.0);
        assert!(decay_score(4.0, 10.0) < s && decay_score(3.0, 20.0) > s);
    }

    #[test]
    fn recommendation_buckets_use_policy_thresholds() {
        assert_eq!(
            DecayRecommendation::from_retention(0.9, 0.5, 0.25),
            DecayRecommendation::Current
        );
        assert_eq!(
            DecayRecommendation::from_retention(0.5, 0.5, 0.25),
            DecayRecommendation::Current
        );
        assert_eq!(
            DecayRecommendation::from_retention(0.4, 0.5, 0.25),
            DecayRecommendation::Aging
        );
        assert_eq!(
            DecayRecommendation::from_retention(0.25, 0.5, 0.25),
            DecayRecommendation::Aging
        );
        assert_eq!(
            DecayRecommendation::from_retention(0.1, 0.5, 0.25),
            DecayRecommendation::Stale
        );
    }

    #[test]
    fn assess_decay_only_applies_to_configured_classes() {
        let policy = HygienePolicy::default();
        assert!(assess_decay("durable", 10_000.0, 0, &policy).is_none());
        let fresh = assess_decay("transient", 5.0, 0, &policy).expect("transient decays");
        assert_eq!(fresh.recommendation, DecayRecommendation::Current); // inside grace
        let aging = assess_decay("transient", 20.0, 0, &policy).expect("decays");
        assert_eq!(aging.recommendation, DecayRecommendation::Aging); // 0.5^(20/14) ≈ 0.37
        let stale = assess_decay("transient", 60.0, 0, &policy).expect("decays");
        assert_eq!(stale.recommendation, DecayRecommendation::Stale);
        assert_eq!(stale.freshness_class, "transient");
        // reinforcement rescues the same age
        let reinforced = assess_decay("transient", 60.0, 6, &policy).expect("decays");
        assert!(reinforced.half_life_days > stale.half_life_days);
        assert!(reinforced.recommendation < stale.recommendation);
    }

    #[test]
    fn grace_days_protect_even_with_invalid_half_life_inputs() {
        let mut policy = HygienePolicy::default();
        policy.half_life_days.insert("fragile".into(), 0.001);
        let within = assess_decay("fragile", 7.0, 0, &policy).expect("decays");
        assert_eq!(within.recommendation, DecayRecommendation::Current);
        let beyond = assess_decay("fragile", 8.0, 0, &policy).expect("decays");
        assert_eq!(beyond.recommendation, DecayRecommendation::Stale);
    }

    #[test]
    fn source_hash_diff_reports_each_change_kind_in_order() {
        let recorded = vars(&[
            ("b.md", "AAAA"),
            ("a.md", "1111"),
            ("gone.md", "ff"),
            ("same.md", "0a"),
        ]);
        let live = vars(&[
            ("b.md", "bbbb"),
            ("a.md", "1111"),
            ("new.md", "ee"),
            ("same.md", "0A"),
        ]);
        let diff = diff_source_hashes(&recorded, &live);
        assert_eq!(
            diff,
            vec![
                StalenessChange::Changed {
                    source: "b.md".into(),
                    recorded: "AAAA".into(),
                    live: "bbbb".into()
                },
                StalenessChange::Removed {
                    source: "gone.md".into(),
                    recorded: "ff".into()
                },
                StalenessChange::Added {
                    source: "new.md".into(),
                    live: "ee".into()
                },
            ]
        );
        let sources: Vec<&str> = diff.iter().map(StalenessChange::source).collect();
        assert_eq!(sources, vec!["b.md", "gone.md", "new.md"]);
    }

    #[test]
    fn source_hash_diff_handles_empty_and_identical_maps() {
        let empty = BTreeMap::new();
        assert!(diff_source_hashes(&empty, &empty).is_empty());
        let same = vars(&[("a", "1")]);
        assert!(diff_source_hashes(&same, &same).is_empty());
        assert_eq!(diff_source_hashes(&same, &empty).len(), 1);
        assert_eq!(diff_source_hashes(&empty, &same).len(), 1);
    }
}

// ---------------------------------------------------------------------------------------------
// sanitize
// ---------------------------------------------------------------------------------------------

mod sanitize_tests {
    use super::*;

    fn fm_of(text: &str) -> BTreeMap<String, tb_syntax::FrontmatterValue> {
        let parsed = tb_syntax::parse_document(text.as_bytes()).expect("utf8");
        assert!(
            parsed.frontmatter_error.is_none(),
            "{:?}",
            parsed.frontmatter_error
        );
        parsed.frontmatter.expect("frontmatter")
    }

    #[test]
    fn quotes_colons_hashes_and_braces() {
        let staged = "---\ntitle: Gardens: a guide\ndescription: uses {{template}} text\nsummary: ends with:\nnote: value # not a comment\nok: plain\ntype: note\n---\nBody: stays # untouched\n";
        let out = sanitize_frontmatter(staged, "").expect("sanitizes");
        let fm = fm_of(&out);
        assert_eq!(fm["title"].as_str(), Some("Gardens: a guide"));
        assert_eq!(fm["description"].as_str(), Some("uses {{template}} text"));
        assert_eq!(fm["summary"].as_str(), Some("ends with:"));
        assert_eq!(fm["note"].as_str(), Some("value # not a comment"));
        assert_eq!(fm["ok"].as_str(), Some("plain"));
        assert!(out.ends_with("Body: stays # untouched\n"));
    }

    #[test]
    fn already_valid_frontmatter_is_byte_identical() {
        let staged = "---\ntitle: \"Quoted: fine\"\ntags: [a, b]\nflow: {k: v}\ncount: 3\nurl: https://x.example/a:b\nblock: |\n  literal: text\ntopics:\n  - \"[[moc-a]]\"\n---\nbody\n";
        assert_eq!(sanitize_frontmatter(staged, "").expect("ok"), staged);
    }

    #[test]
    fn embedded_quotes_and_backslashes_are_escaped() {
        let staged = "---\ntitle: He said \"hi\": path C:\\dir\n---\nx\n";
        let out = sanitize_frontmatter(staged, "").expect("sanitizes");
        assert_eq!(
            fm_of(&out)["title"].as_str(),
            Some("He said \"hi\": path C:\\dir")
        );
    }

    #[test]
    fn crlf_frontmatter_is_supported() {
        let staged = "---\r\ntitle: a: b\r\n---\r\nbody\r\n";
        let out = sanitize_frontmatter(staged, "").expect("sanitizes");
        assert_eq!(fm_of(&out)["title"].as_str(), Some("a: b"));
        assert!(out.contains("\r\n"));
    }

    #[test]
    fn claim_target_and_evidence_are_restored_from_original() {
        let orig = "---\ntype: claim\ntarget: \"[[subject]]\"\nevidence:\n  - \"[[src-a]]\"\n  - \"[[src-b]]\"\nconfidence: 0.8\n---\nOld body\n";
        let staged = "---\ntype: claim\nconfidence: 0.9\n---\nNew body\n";
        let out = sanitize_frontmatter(staged, orig).expect("sanitizes");
        let fm = fm_of(&out);
        assert_eq!(fm["target"].as_str(), Some("[[subject]]"));
        match &fm["evidence"] {
            tb_syntax::FrontmatterValue::Seq(items) => assert_eq!(items.len(), 2),
            other => panic!("evidence must be a sequence, got {other:?}"),
        }
        assert!(out.ends_with("New body\n"));
        assert!(out.contains("confidence: 0.9"));
    }

    #[test]
    fn claim_empty_fields_are_replaced_but_present_ones_win() {
        let orig = "---\ntype: claim\ntarget: old-target\nevidence: old-evidence\n---\nx\n";
        let staged = "---\ntype: claim\ntarget:\nevidence: new-evidence\n---\nx\n";
        let out = sanitize_frontmatter(staged, orig).expect("sanitizes");
        let fm = fm_of(&out);
        assert_eq!(fm["target"].as_str(), Some("old-target"));
        assert_eq!(fm["evidence"].as_str(), Some("new-evidence"));
        assert_eq!(out.matches("target:").count(), 1);
    }

    #[test]
    fn non_claim_notes_are_not_given_claim_fields() {
        let orig = "---\ntype: claim\ntarget: t\nevidence: e\n---\nx\n";
        let staged = "---\ntype: note\n---\nx\n";
        let out = sanitize_frontmatter(staged, orig).expect("sanitizes");
        assert!(!fm_of(&out).contains_key("target"));
    }

    #[test]
    fn claim_without_usable_original_is_left_alone() {
        let staged = "---\ntype: claim\n---\nx\n";
        assert_eq!(
            sanitize_frontmatter(staged, "no frontmatter").expect("ok"),
            staged
        );
    }

    #[test]
    fn structural_errors_fail_closed() {
        assert_eq!(
            sanitize_frontmatter("no fence\n", ""),
            Err(SanitizeError::MissingFrontmatter)
        );
        assert_eq!(
            sanitize_frontmatter("", ""),
            Err(SanitizeError::MissingFrontmatter)
        );
        assert_eq!(
            sanitize_frontmatter("---\ntitle: x\n", ""),
            Err(SanitizeError::UnterminatedFrontmatter)
        );
        assert!(matches!(
            sanitize_frontmatter("---\nkey: [unclosed\n---\nbody\n", ""),
            Err(SanitizeError::InvalidFrontmatter(_))
        ));
        assert!(matches!(
            sanitize_frontmatter("---\n- just\n- a list\n---\nbody\n", ""),
            Err(SanitizeError::InvalidFrontmatter(_))
        ));
    }

    fn remap_map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        vars(pairs)
    }

    #[test]
    fn remap_rewrites_topics_and_body_links_preserving_suffixes() {
        let text = "---\ntype: note\ntopics:\n  - \"[[old-a]]\"\n  - \"[[keep]]\"\n---\nSee [[old-a|alias]] and [[old-b#Heading]] and [[old-a^blk]] and [[ old-a ]] and [[other]].\n";
        let (out, n) =
            remap_superseded_mocs(text, &remap_map(&[("old-a", "new-a"), ("old-b", "new-b")]));
        assert_eq!(n, 5);
        assert!(out.contains("  - \"[[new-a]]\"\n"));
        assert!(out.contains("[[new-a|alias]]"));
        assert!(out.contains("[[new-b#Heading]]"));
        assert!(out.contains("[[new-a^blk]]"));
        assert!(out.contains("[[ new-a ]]"));
        assert!(out.contains("[[other]]"));
        assert!(!out.contains("old-"));
    }

    #[test]
    fn remap_deduplicates_topics_after_collapsing() {
        let text = "---\ntopics:\n  - \"[[old]]\"\n  - \"[[new]]\"\n  - \"[[old]]\"\n  - \"[[z]]\"\nother: 1\n---\nbody\n";
        let (out, n) = remap_superseded_mocs(text, &remap_map(&[("old", "new")]));
        assert_eq!(n, 2);
        assert_eq!(out.matches("[[new]]").count(), 1);
        assert!(out.contains("  - \"[[z]]\"\nother: 1\n"));
        let fm = fm_of(&out);
        assert_eq!(fm.len(), 2);
    }

    #[test]
    fn remap_handles_flow_and_bare_topics() {
        let (flow, n) = remap_superseded_mocs(
            "---\ntopics: [\"[[old]]\", \"[[new]]\", \"[[x]]\"]\n---\nb\n",
            &remap_map(&[("old", "new")]),
        );
        assert_eq!(n, 1);
        assert!(flow.contains("topics: [\"[[new]]\", \"[[x]]\"]\n"));

        let (bare, n) = remap_superseded_mocs(
            "---\ntopics:\n  - old\n  - 'old'\n  - other\n---\nb\n",
            &remap_map(&[("old", "new")]),
        );
        assert_eq!(n, 2);
        assert_eq!(bare.matches("new").count(), 1);
        assert!(bare.contains("  - other\n"));
    }

    #[test]
    fn remap_resolves_chains_and_ignores_cycles() {
        let chain = remap_map(&[("a", "b"), ("b", "c")]);
        let (out, n) = remap_superseded_mocs("[[a]] [[b]] [[c]]\n", &chain);
        assert_eq!(out, "[[c]] [[c]] [[c]]\n");
        assert_eq!(n, 2);
        let cycle = remap_map(&[("a", "b"), ("b", "a")]);
        let (out, n) = remap_superseded_mocs("[[a]] [[b]]\n", &cycle);
        assert_eq!(out, "[[a]] [[b]]\n");
        assert_eq!(n, 0);
        let identity = remap_map(&[("a", "a")]);
        assert_eq!(remap_superseded_mocs("[[a]]\n", &identity).1, 0);
    }

    #[test]
    fn remap_skips_code_fences_and_leaves_unrelated_text_alone() {
        let text = "---\ntitle: t\n---\n[[old]]\n```\n[[old]]\n```\n~~~\n[[old]]\n~~~\n[[old]]\n";
        let (out, n) = remap_superseded_mocs(text, &remap_map(&[("old", "new")]));
        assert_eq!(n, 2);
        assert_eq!(out.matches("[[old]]").count(), 2);
        assert_eq!(out.matches("[[new]]").count(), 2);
        let (same, zero) = remap_superseded_mocs(text, &BTreeMap::new());
        assert_eq!((same.as_str(), zero), (text, 0));
        // non-topics frontmatter keys are untouched
        let (fm_text, n) = remap_superseded_mocs(
            "---\nrelated: \"[[old]]\"\n---\nx\n",
            &remap_map(&[("old", "new")]),
        );
        assert_eq!(n, 0);
        assert!(fm_text.contains("[[old]]"));
        // unterminated wikilink is ignored
        let (open, n) = remap_superseded_mocs("[[old and more\n", &remap_map(&[("old", "new")]));
        assert_eq!((open.as_str(), n), ("[[old and more\n", 0));
    }

    #[test]
    fn remap_works_without_frontmatter_and_without_trailing_newline() {
        let (out, n) = remap_superseded_mocs("x [[old]]", &remap_map(&[("old", "new")]));
        assert_eq!((out.as_str(), n), ("x [[new]]", 1));
    }

    #[test]
    fn related_bullets_are_restored_in_live_order_without_duplicates() {
        let live = "# T\n\n## Related\n\n- [[a]] — first\n- [[b]]\n- [[c|alias]] note\n- plain text bullet\n\n## Other\n";
        let staged = "# T\n\nbody\n\n## Related\n\n- [[b]] — reworded\n\n## Other\n\nmore\n";
        let (out, n) = preserve_related_bullets(staged, live);
        assert_eq!(n, 3);
        let expected = "# T\n\nbody\n\n## Related\n\n- [[b]] — reworded\n- [[a]] — first\n- [[c|alias]] note\n- plain text bullet\n\n## Other\n\nmore\n";
        assert_eq!(out, expected);
        // idempotent
        assert_eq!(preserve_related_bullets(&out, live), (out.clone(), 0));
    }

    #[test]
    fn related_section_is_created_when_missing() {
        let live = "## related\n- [[a]]\n";
        let (out, n) = preserve_related_bullets("body without section", live);
        assert_eq!(n, 1);
        assert_eq!(out, "body without section\n\n## Related\n\n- [[a]]\n");
    }

    #[test]
    fn related_ignores_frontmatter_and_code_but_includes_subsections() {
        let live = "---\nk: v\n---\n```\n## Related\n- [[fenced]]\n```\n## Related\n- [[real]]\n### Sub\n- [[sub]]\n";
        let staged = "---\nk: v\n---\n## Related\n- [[real]]\n";
        let (out, n) = preserve_related_bullets(staged, live);
        // the fenced `[[fenced]]` is ignored; `### Sub` is part of Related, so `[[sub]]` is restored
        assert_eq!(
            (out.as_str(), n),
            ("---\nk: v\n---\n## Related\n- [[real]]\n- [[sub]]\n", 1)
        );
        assert_eq!(preserve_related_bullets("x\n", "no related here\n").1, 0);
    }

    #[test]
    fn related_unlinked_bullets_match_case_and_whitespace_insensitively() {
        let (_, n) = preserve_related_bullets(
            "## Related\n- See  The   Docs\n",
            "## Related\n- see the docs\n",
        );
        assert_eq!(n, 0);
    }

    #[test]
    fn moc_entries_append_to_existing_section_in_place() {
        let moc = "# MOC\n\n## Notes\n\n- [[a]] — one\n\n## Footer\n\ntext\n";
        let entries = vec![
            ("b".to_owned(), "two".to_owned()),
            ("a".to_owned(), "dup of existing".to_owned()),
            ("b".to_owned(), "dup within batch".to_owned()),
            (" c ".to_owned(), String::new()),
            (String::new(), "ignored".to_owned()),
        ];
        let (out, n) = append_moc_entries_dedup(moc, "Notes", &entries);
        assert_eq!(n, 2);
        assert_eq!(
            out,
            "# MOC\n\n## Notes\n\n- [[a]] — one\n- [[b]] — two\n- [[c]]\n\n## Footer\n\ntext\n"
        );
        assert_eq!(
            append_moc_entries_dedup(&out, "Notes", &entries),
            (out.clone(), 0)
        );
    }

    #[test]
    fn moc_section_is_created_and_heading_is_normalized() {
        let (out, n) = append_moc_entries_dedup(
            "# MOC\n",
            "### New Section",
            &[("x".to_owned(), "multi\nline   desc".to_owned())],
        );
        assert_eq!(n, 1);
        assert_eq!(
            out,
            "# MOC\n\n## New Section\n\n- [[x]] — multi line desc\n"
        );
        let (no_newline, _) =
            append_moc_entries_dedup("# MOC", "S", &[("x".into(), String::new())]);
        assert_eq!(no_newline, "# MOC\n\n## S\n\n- [[x]]\n");
    }

    #[test]
    fn moc_dedup_sees_links_with_aliases_anywhere() {
        let moc = "---\ntopics: [\"[[a]]\"]\n---\ntext [[b#h|alias]]\n";
        let (_, n) = append_moc_entries_dedup(
            moc,
            "Notes",
            &[
                ("a".into(), "d".into()),
                ("b".into(), "d".into()),
                ("c".into(), "d".into()),
            ],
        );
        assert_eq!(n, 1);
        assert_eq!(
            append_moc_entries_dedup(moc, "  ", &[("c".into(), "d".into())]).1,
            0
        );
        assert_eq!(append_moc_entries_dedup(moc, "Notes", &[]).1, 0);
    }

    #[test]
    fn moc_empty_section_gets_bullets_right_after_heading() {
        let (out, n) = append_moc_entries_dedup(
            "## Notes\n\n## Next\n",
            "Notes",
            &[("a".into(), "d".into())],
        );
        assert_eq!(n, 1);
        assert_eq!(out, "## Notes\n- [[a]] — d\n\n## Next\n");
    }

    #[test]
    fn moc_dedup_normalizes_qualified_and_path_links() {
        let moc = "## Notes\n- [[knowledge/alpha::primary]]\n- [[beta:title|Beta]]\n";
        let (out, n) = append_moc_entries_dedup(
            moc,
            "Notes",
            &[
                ("alpha".into(), "desc".into()),
                ("beta".into(), "desc".into()),
                ("gamma".into(), "new".into()),
            ],
        );
        assert_eq!(n, 1);
        assert!(out.contains("- [[gamma]] — new"));
    }
}

#[test]
fn crate_surface_reexports_are_usable() {
    // Compile-time check that the documented flat re-exports stay available.
    let _ = crate::GardenerPolicy::default();
    let _ = crate::CHECKPOINT_SCHEMA;
    let _: Option<crate::ClassifiedNote> = None;
    let _: crate::DlpRoute = crate::DlpRoute::LocalOnly;
}
