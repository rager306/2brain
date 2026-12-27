//! Wave 43.5 unit tests for `tb-gardener` enhancements (Miri-clean).

use std::collections::BTreeMap;

use crate::dlp::DlpRoute;
use crate::fsm::{
    DecisionQuestionKind, ExecutionMode, FinishKind, GardenerCheckpoint, GardenerEffect,
    GardenerEvent, GardenerFsm, GardenerState, JudgeVerdict, PredicateExpr, RunManifest, Usage,
};
use crate::policy::{DlpPolicy, FsmPolicy, POLICY_SCHEMA, PolicyError, ProviderRef};
use crate::policy_yaml::parse_policy_yaml;
use crate::sanitize::check_note_substance;

fn gate_policy() -> crate::policy::GardenerPolicy {
    let yaml = format!(
        "schema: {POLICY_SCHEMA}
fsm:
  entry_stage: triage
  stages:
    triage:
      role: gate
      decision_questions:
        - {{key: is_stale, prompt: \"Still describes body?\", kind: predicate, invert: true, min_confidence: 0.6}}
      gate:
        and:
          - predicate_lte: {{key: is_stale, max: 0.35}}
          - confidence_gte: {{key: is_stale, min: 0.6}}
    rewrite:
      prompt_template: \"Rewrite {{path}}\"
      gate: {{local_valid: true}}
  transitions:
    triage: {{on_pass: rewrite, on_fail: hold, on_skip: skip}}
    rewrite: {{on_pass: ready}}
"
    );
    parse_policy_yaml(&yaml).expect("gate without prompt parses")
}

#[test]
#[cfg_attr(
    miri,
    ignore = "regex-automata compile/match is slow under Miri; verified natively"
)]
fn gate_stage_allows_empty_prompt_and_routes_pass_or_fail() {
    let policy = gate_policy();
    let (s, _) = GardenerFsm::step(
        GardenerState::Queued,
        GardenerEvent::DlpClassified(DlpRoute::CloudEligible),
        &policy.fsm,
    )
    .unwrap();
    let (s, eff) = GardenerFsm::step(s, GardenerEvent::Begin, &policy.fsm).unwrap();
    assert!(matches!(
        eff.as_slice(),
        [GardenerEffect::RequestDecision { stage, .. }] if stage == "triage"
    ));
    let (s2, eff2) = GardenerFsm::step(
        s.clone(),
        GardenerEvent::DecisionAnswered {
            answers: BTreeMap::from([("is_stale".to_owned(), 0.1)]),
            confidences: BTreeMap::from([("is_stale".to_owned(), 0.85)]),
            choices: BTreeMap::new(),
            usage: Usage::default(),
        },
        &policy.fsm,
    )
    .unwrap();
    assert!(matches!(s2, GardenerState::AwaitingGeneration { .. }));
    assert!(matches!(
        eff2.as_slice(),
        [GardenerEffect::RequestGeneration { stage, .. }] if stage == "rewrite"
    ));

    let (fail_gate, eff_fail) = GardenerFsm::step(
        s,
        GardenerEvent::DecisionAnswered {
            answers: BTreeMap::from([("is_stale".to_owned(), 0.45)]),
            confidences: BTreeMap::from([("is_stale".to_owned(), 0.9)]),
            choices: BTreeMap::new(),
            usage: Usage::default(),
        },
        &policy.fsm,
    )
    .unwrap();
    assert_eq!(
        fail_gate,
        GardenerState::Hold {
            reasons: vec!["judge_rejected:triage".to_owned()]
        }
    );
    assert_eq!(eff_fail, vec![GardenerEffect::Finished(FinishKind::Hold)]);
}

#[test]
#[cfg_attr(
    miri,
    ignore = "regex-automata compile/match is slow under Miri; verified natively"
)]
fn gate_stage_holds_when_confidence_below_floor() {
    let policy = gate_policy();
    let (s, _) = GardenerFsm::step(
        GardenerState::Queued,
        GardenerEvent::DlpClassified(DlpRoute::CloudEligible),
        &policy.fsm,
    )
    .unwrap();
    let (s, _) = GardenerFsm::step(s, GardenerEvent::Begin, &policy.fsm).unwrap();
    let (low_conf, _) = GardenerFsm::step(
        s,
        GardenerEvent::DecisionAnswered {
            answers: BTreeMap::from([("is_stale".to_owned(), 0.1)]),
            confidences: BTreeMap::from([("is_stale".to_owned(), 0.4)]),
            choices: BTreeMap::new(),
            usage: Usage::default(),
        },
        &policy.fsm,
    )
    .unwrap();
    assert_eq!(
        low_conf,
        GardenerState::Hold {
            reasons: vec!["low_decision_confidence:triage:is_stale".to_owned()]
        }
    );
}

#[test]
#[cfg_attr(
    miri,
    ignore = "regex-automata compile/match is slow under Miri; verified natively"
)]
fn choice_none_triggers_early_skip_in_decision_stage() {
    let yaml = format!(
        "schema: {POLICY_SCHEMA}
fsm:
  entry_stage: route
  stages:
    route:
      role: gate
      decision_questions:
        - {{key: action, prompt: \"Which action?\", kind: choice, options: [promote, none]}}
      gate: {{choice_in: {{key: action, allowed: [promote]}}}}
"
    );
    let policy = parse_policy_yaml(&yaml).expect("choice gate parses");
    assert!(matches!(
        policy.fsm.stage("route").unwrap().decision_questions[0].kind,
        DecisionQuestionKind::Choice { .. }
    ));
    let (s, _) = GardenerFsm::step(
        GardenerState::Queued,
        GardenerEvent::DlpClassified(DlpRoute::CloudEligible),
        &policy.fsm,
    )
    .unwrap();
    let (s, _) = GardenerFsm::step(s, GardenerEvent::Begin, &policy.fsm).unwrap();
    let (s, eff) = GardenerFsm::step(
        s,
        GardenerEvent::DecisionAnswered {
            answers: BTreeMap::new(),
            confidences: BTreeMap::from([("action".to_owned(), 0.92)]),
            choices: BTreeMap::from([("action".to_owned(), "none".to_owned())]),
            usage: Usage::default(),
        },
        &policy.fsm,
    )
    .unwrap();
    assert_eq!(s, GardenerState::Skipped);
    assert_eq!(eff, vec![GardenerEffect::Finished(FinishKind::Skipped)]);
}

#[test]
fn new_predicate_lte_score_lte_and_confidence_gte_fail_closed() {
    let v = JudgeVerdict {
        predicates: BTreeMap::from([("drift".to_owned(), 0.25), ("nan".to_owned(), f64::NAN)]),
        scores: BTreeMap::from([("risk".to_owned(), 2.0)]),
        confidences: BTreeMap::from([("drift".to_owned(), 0.85)]),
        local_valid: true,
        ..JudgeVerdict::default()
    };
    let cases = [
        (
            PredicateExpr::PredicateLte {
                key: "drift".into(),
                max: 0.3,
            },
            true,
        ),
        (
            PredicateExpr::PredicateLte {
                key: "nan".into(),
                max: 1.0,
            },
            false,
        ),
        (
            PredicateExpr::ScoreLte {
                key: "risk".into(),
                max: 2.0,
            },
            true,
        ),
        (
            PredicateExpr::ConfidenceGte {
                key: "drift".into(),
                min: 0.8,
            },
            true,
        ),
        (
            PredicateExpr::ConfidenceGte {
                key: "missing".into(),
                min: 0.0,
            },
            false,
        ),
    ];
    for (expr, expected) in cases {
        assert_eq!(expr.eval(&v), expected);
    }
}

#[test]
fn dlp_multimodal_fails_closed_by_default() {
    let def = DlpPolicy::default();
    let cases = [
        (DlpRoute::HardBlocked, "image/png", 10, false),
        (DlpRoute::CloudEligible, "image/png", 10, false),
        (DlpRoute::LocalOnly, "image/png", 10, true),
    ];
    for (route, mime, len, ok) in cases {
        assert_eq!(def.admit_media(route, mime, len).is_ok(), ok);
    }
}

#[test]
fn dlp_multimodal_enforces_mime_and_size() {
    let allowed = DlpPolicy {
        allow_multimodal_cloud_egress: true,
        max_media_bytes: 1024,
        ..DlpPolicy::default()
    };
    let cases = [
        ("image/png", 512, true),
        ("application/pdf", 512, true),
        ("image/png", 0, false),
        ("image/png", 2048, false),
        ("application/x-msdownload", 100, false),
    ];
    for (mime, len, ok) in cases {
        assert_eq!(
            allowed
                .admit_media(DlpRoute::CloudEligible, mime, len)
                .is_ok(),
            ok
        );
    }
}

#[test]
#[cfg_attr(
    miri,
    ignore = "regex-automata compile/match is slow under Miri; verified natively"
)]
fn dlp_multimodal_yaml_rejects_zero_max_media_bytes() {
    let bad_yaml = format!(
        "schema: {POLICY_SCHEMA}
dlp:
  max_media_bytes: 0
"
    );
    assert!(matches!(
        parse_policy_yaml(&bad_yaml),
        Err(PolicyError::Invalid { .. })
    ));
}

#[test]
fn provider_cost_estimation_and_manifest_roundtrip() {
    let pref = ProviderRef {
        kind: "subq".to_owned(),
        endpoint_ref: "subq".to_owned(),
        model: "subq-snap-1.3".to_owned(),
        api_key_env: Some("SUBQ_API_KEY".to_owned()),
        input_price_per_mtok: Some(0.04),
        output_price_per_mtok: Some(0.0),
    };
    let cost = pref.estimate_cost_usd(500_000, 100_000);
    assert!((cost - 0.02).abs() < 1e-12);

    let cp = GardenerCheckpoint::new("inbox/a.md", "h1", GardenerState::Skipped).with_manifest(
        RunManifest {
            mode: ExecutionMode::FsmJudge,
            model_id: Some("subq-snap-1.3".to_owned()),
            secondary_model_id: Some("gemini-decision-1".to_owned()),
            rubric_id: Some("triage".to_owned()),
            threshold: Some(0.7),
            comparison: Some("agree".to_owned()),
            confidence: Some(0.91),
            bypassed_callback: false,
            cost_usd: 0.0001,
        },
    );
    let json = cp.to_json().expect("serializes");
    assert_eq!(GardenerCheckpoint::from_json(&json).expect("parses"), cp);
}

#[test]
fn pre_judge_substance_gate_catches_empty_and_todo_stubs() {
    let cases = [
        ("---\ntype: note\n---\n\n# Empty Header Only\n", false),
        ("---\ntype: note\n---\n\nTODO TBD\n", false),
        ("---\ntype: note\n---\n\nTiny.\n", false),
        (
            "---\ntype: note\ndescription: Draft that would break a link\n---\n\nDraft.\n",
            true,
        ),
        (
            "---\ntype: note\n---\n\nRetry backoff prevents thundering-herd retries under load.\n",
            true,
        ),
    ];
    for (raw, expect_ok) in cases {
        assert_eq!(check_note_substance(raw).is_ok(), expect_ok);
    }
    assert!(FsmPolicy::default().validate().is_ok());
}
