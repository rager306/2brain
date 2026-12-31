use std::sync::Arc;

use super::*;
use crate::scoring::MAX_STEM_SIBLINGS;

#[test]
fn sem09_bm25_finds_split_and_phrase_while_grep_finds_literal_only() {
    let split_body =
        "zqvalpha appears in paragraph one.\n\nParagraph two mentions zqvomega separately.\n";
    let phrase_body = "Exact phrase zqvalpha zqvomega appears together here.\n";

    let l_split = Locator::new("vault", "ops/tck-sem09-split.md").unwrap();
    let l_phrase = Locator::new("vault", "ops/tck-sem09-phrase.md").unwrap();

    let index = SearchIndex::build([
        (l_split.clone(), split_body, ""),
        (l_phrase.clone(), phrase_body, ""),
    ]);

    let hits = index.query("zqvalpha zqvomega", false, None, Some("vault"), 10);
    assert_eq!(hits.len(), 2);
    // Proximity bonus ranks the adjacent phrase above the split note.
    assert_eq!(hits[0].locator, l_phrase);
    assert_eq!(hits[1].locator, l_split);

    assert!(grep_text(split_body, "zqvalpha zqvomega", false).is_empty());
    let g = grep_text(phrase_body, "zqvalpha zqvomega", false);
    assert_eq!(g.len(), 1);
    assert_eq!(g[0].line, 1);
}

#[test]
fn word_forms_and_description_weighting_work() {
    let a = Locator::new("vault", "a.md").unwrap();
    let b = Locator::new("vault", "b.md").unwrap();
    let index = SearchIndex::build([
        (
            a,
            "Long prose mentioning capsule once among many other filler words here.",
            "",
        ),
        (b.clone(), "Short body.", "Authoritative capsule note"),
    ]);
    let hits = index.query("capsules", false, None, None, 10);
    assert_eq!(hits.len(), 2);
    assert_eq!(
        hits[0].locator, b,
        "description weight 3.0 should outrank body mention"
    );
}

#[test]
fn excerpt_windows_around_first_query_term() {
    let body = "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu nu xi omicron pi rho sigma tau upsilon phi chi psi omega";
    let terms = distinct_terms("lambda");
    let snip = excerpt(body, &terms, 36);
    assert!(snip.contains("lambda"), "excerpt was: {snip}");
    assert!(snip.starts_with('…'));
    assert!(snip.ends_with('…'));
}

#[test]
fn excerpt_never_panics_on_long_punctuation_separated_text() {
    let prefix = "a".repeat(120);
    let suffix = "b".repeat(120);
    let body = format!("{prefix}-needle-{suffix}");
    let terms = distinct_terms("needle");
    let snip = excerpt(&body, &terms, 40);
    assert!(snip.contains("needle"), "excerpt was: {snip}");
}

#[test]
fn incremental_upsert_and_remove_match_full_rebuild() {
    let a = Locator::new("vault", "a.md").unwrap();
    let b = Locator::new("vault", "b.md").unwrap();
    let c = Locator::new("vault", "c.md").unwrap();

    // Insert `b` first and `a` later with identical score to verify Locator tie-breaking parity.
    let mut inc = SearchIndex::build([
        (b.clone(), "graph modularity bridge", "topology"),
        (c.clone(), "old content", "old"),
    ]);
    inc.upsert_document(a.clone(), "quantum lattice mechanics", "notes");
    inc.upsert_document(c.clone(), "quantum lattice mechanics", "notes");
    inc.remove_document(&b);

    let rebuilt = SearchIndex::build([
        (a.clone(), "quantum lattice mechanics", "notes"),
        (c, "quantum lattice mechanics", "notes"),
    ]);

    assert_eq!(inc.len(), 2);
    assert_eq!(rebuilt.len(), 2);
    assert!(!inc.contains_locator(&b));
    assert!(inc.body_matches(&a, "quantum lattice mechanics"));
    assert!(!inc.body_matches(&a, "mutated body text"));
    assert!(inc.body_matches(&b, ""));
    assert!(!inc.body_matches(&b, "non-empty"));

    for q in ["quantum", "lattice", "modularity", "bridge"] {
        let lhs = inc.query(q, false, None, None, 10);
        let rhs = rebuilt.query(q, false, None, None, 10);
        assert_eq!(lhs.len(), rhs.len(), "query '{q}' len mismatch");
        for (l, r) in lhs.iter().zip(rhs.iter()) {
            assert_eq!(l.locator, r.locator, "query '{q}' locator order mismatch");
            assert_eq!(l.matched_terms, r.matched_terms);
            assert_eq!(l.weak, r.weak);
            assert!(
                (l.score - r.score).abs() < 1e-12,
                "query '{q}' score drift: {} vs {}",
                l.score,
                r.score
            );
        }
    }
}

#[test]
fn type_aware_freshness_and_enrichment_fields_rank_correctly() {
    assert_eq!(parse_iso_epoch_days("1970-01-01"), Some(0));
    assert_eq!(parse_iso_date_exact("1970-01-01"), Some(0));
    assert_eq!(parse_iso_date_exact("2026-11-28garbage"), None);
    assert_eq!(parse_iso_date_exact("2026-+1-01"), None);
    assert_eq!(
        parse_iso_epoch_days("2026-11-28T12:00:00Z"),
        parse_iso_date_exact("2026-11-28")
    );
    assert_eq!(parse_iso_epoch_days("2026-11-28garbage"), None);
    assert_eq!(parse_iso_epoch_days("2026-02-30"), None);
    assert_eq!(parse_iso_epoch_days("2026-13-01"), None);

    let ref_day = parse_iso_epoch_days("2026-11-28").unwrap();
    let current_durable = Locator::new("vault", "patterns/retry.md").unwrap();
    let superseded_durable = Locator::new("vault", "patterns/retry-old.md").unwrap();
    let aged_transient = Locator::new("vault", "inbox/retry-log.md").unwrap();
    let explicit_durable_inbox = Locator::new("vault", "inbox/backlog.md").unwrap();

    let idx = SearchIndex::build_rich(
        [
            SearchDocInput {
                locator: current_durable.clone(),
                body: "Backoff jitter prevents thundering herds.",
                description: "Retry pattern",
                keywords: "exponential backoff circuit breaker",
                search_questions: "how to stop retry storms",
                freshness: FreshnessMeta::from_fields(
                    Some("current"),
                    None,
                    Some("pattern"),
                    "patterns/retry.md",
                    Some("2025-01-01"),
                ),
            },
            SearchDocInput {
                locator: superseded_durable.clone(),
                body: "Backoff jitter prevents thundering herds.",
                description: "Retry pattern",
                keywords: "",
                search_questions: "",
                freshness: FreshnessMeta::from_fields(
                    Some("superseded"),
                    None,
                    Some("pattern"),
                    "patterns/retry-old.md",
                    Some("2026-11-27"),
                ),
            },
            SearchDocInput {
                locator: aged_transient.clone(),
                body: "Backoff jitter prevents thundering herds.",
                description: "Retry pattern",
                keywords: "",
                search_questions: "",
                freshness: FreshnessMeta::from_fields(
                    Some("current"),
                    None,
                    Some("inbox"),
                    "inbox/retry-log.md",
                    Some("2026-03-31"), // ~242 days old (~2 half-lives -> ~0.25)
                ),
            },
            SearchDocInput {
                locator: explicit_durable_inbox.clone(),
                body: "Backoff jitter prevents thundering herds.",
                description: "Retry pattern",
                keywords: "",
                search_questions: "",
                freshness: FreshnessMeta::from_fields(
                    Some("current"),
                    Some("durable"),
                    Some("extract"),
                    "inbox/backlog.md",
                    Some("2025-01-01"),
                ),
            },
        ],
        Some(ref_day),
    );

    let hits = idx.query("thundering herds", false, None, None, 10);
    assert_eq!(hits.len(), 4);
    // Durable notes keep 1.0 despite being from 2025; aged transient decays (~0.25); superseded is 0.05.
    let by_loc: HashMap<&Locator, &SearchHit> = hits.iter().map(|h| (&h.locator, h)).collect();
    assert!((by_loc[&current_durable].freshness_multiplier - 1.0).abs() < 1e-12);
    assert!((by_loc[&explicit_durable_inbox].freshness_multiplier - 1.0).abs() < 1e-12);
    assert!(by_loc[&aged_transient].freshness_multiplier < 0.30);
    assert!(by_loc[&aged_transient].freshness_multiplier > 0.20);
    assert!((by_loc[&superseded_durable].freshness_multiplier - 0.05).abs() < 1e-12);
    assert_eq!(hits.last().unwrap().locator, superseded_durable);

    // Enrichment field (field 2) matches paraphrase terms absent from body & description!
    let enrich_hits = idx.query("circuit breaker storms", false, None, None, 5);
    assert_eq!(enrich_hits.len(), 1);
    assert_eq!(enrich_hits[0].locator, current_durable);

    // ignore_freshness=true (apply_freshness=false) restores 1.0 multiplier across all docs.
    let raw_hits = idx.query_with_options(
        "thundering herds",
        false,
        None,
        None,
        Some(ref_day),
        false,
        10,
    );
    assert!(
        raw_hits
            .iter()
            .all(|h| (h.freshness_multiplier - 1.0).abs() < 1e-12)
    );

    // Wave 48A: `freshness: stale` and `freshness: aging` apply explicit degradation multipliers.
    let stale_fresh =
        FreshnessMeta::from_fields(None, Some("stale"), Some("pattern"), "a.md", None);
    let aging_fresh =
        FreshnessMeta::from_fields(None, Some("aging"), Some("pattern"), "a.md", None);
    assert!((stale_fresh.multiplier_as_of(None) - 0.3).abs() < 1e-12);
    assert!((aging_fresh.multiplier_as_of(None) - 0.7).abs() < 1e-12);
}

#[test]
fn sparse_optional_enrichment_field_is_not_penalized_by_empty_corpus_docs() {
    let target = Locator::new("vault", "patterns/target.md").unwrap();
    let mut sparse_docs: Vec<(Locator, String, String, String)> = Vec::new();
    sparse_docs.push((
        target.clone(),
        "Generic architecture note body.".to_owned(),
        "Architecture note".to_owned(),
        "anti-accretion governance gate".to_owned(),
    ));
    let filler_count = if cfg!(miri) { 16 } else { 200 };
    for i in 0..filler_count {
        sparse_docs.push((
            Locator::new("vault", format!("filler/doc-{i:03}.md")).unwrap(),
            format!("Unrelated note number {i} discussing ordinary workflows."),
            "Filler note".to_owned(),
            String::new(),
        ));
    }

    let sparse_idx = SearchIndex::build_rich(
        sparse_docs
            .iter()
            .map(|(loc, body, desc, kw)| SearchDocInput {
                locator: loc.clone(),
                body: body.as_str(),
                description: desc.as_str(),
                keywords: kw.as_str(),
                search_questions: if loc == &target {
                    "How do you prevent governance accretion in agent repos?"
                } else {
                    ""
                },
                freshness: FreshnessMeta::default(),
            }),
        None,
    );

    let hits = sparse_idx.query("anti-accretion governance", false, None, None, 5);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].locator, target);
    // With sparse-field non-empty-doc avg length, field_len == avg_len (normalisation = 1.0),
    // so the BM25 score stays strong instead of collapsing under an empty-doc penalty.
    assert!(
        hits[0].score > 8.0,
        "sparse enrichment score collapsed to {}",
        hits[0].score
    );

    // Verify separate keywords vs search_questions weights: keywords (2.2) outranks questions (1.4).
    let kw_doc = Locator::new("vault", "kw.md").unwrap();
    let sq_doc = Locator::new("vault", "sq.md").unwrap();
    let field_idx = SearchIndex::build_rich(
        [
            SearchDocInput {
                locator: kw_doc.clone(),
                body: "neutral prose",
                description: "note",
                keywords: "quorum consensus",
                search_questions: "",
                freshness: FreshnessMeta::default(),
            },
            SearchDocInput {
                locator: sq_doc.clone(),
                body: "neutral prose",
                description: "note",
                keywords: "",
                search_questions: "quorum consensus",
                freshness: FreshnessMeta::default(),
            },
        ],
        None,
    );
    let ranked = field_idx.query("quorum consensus", false, None, None, 2);
    assert_eq!(ranked.len(), 2);
    assert_eq!(ranked[0].locator, kw_doc);
    assert!(ranked[0].score > ranked[1].score);

    // Regression: NaN/Inf SearchWeights & FreshnessMeta::status_mult never poison scores,
    // and SearchIndex::set_freshness_policy adjusts transient age decay dynamically.
    let bad_w = SearchWeights {
        body: f64::NAN,
        description: f64::INFINITY,
        keywords: -5.0,
        search_questions: 1.5,
        title: -1.0,
    };
    let mut safe_idx = SearchIndex::build_rich_with_weights(
        [SearchDocInput {
            locator: kw_doc.clone(),
            body: "quorum",
            description: "quorum",
            keywords: "quorum",
            search_questions: "quorum",
            freshness: FreshnessMeta {
                status_mult: f64::NAN,
                is_transient: true,
                doc_epoch_days: Some(100),
            },
        }],
        Some(160),
        bad_w,
    );
    assert_eq!(safe_idx.weights().body, 0.0);
    assert_eq!(safe_idx.weights().description, 0.0);
    assert_eq!(safe_idx.weights().keywords, 0.0);
    assert_eq!(safe_idx.weights().search_questions, 1.5);
    assert_eq!(safe_idx.weights().title, 0.0);
    let h_default = safe_idx.query("quorum", false, None, None, 1);
    assert_eq!(h_default.len(), 1);
    assert!(h_default[0].score.is_finite());
    assert!(h_default[0].freshness_multiplier.is_finite());
    // Shorten half-life from 120d to 30d -> age 60d decays from ~0.707 to 0.25.
    safe_idx.set_freshness_policy(FreshnessPolicy {
        transient_half_life_days: 30.0,
        min_transient_time_factor: 0.1,
    });
    let h_fast = safe_idx.query("quorum", false, None, None, 1);
    assert!((h_fast[0].freshness_multiplier - 0.25).abs() < 1e-6);

    // Regression: incremental sparse-enrichment toggle matches full rebuild bit-for-bit.
    let mut inc_sparse = SearchIndex::build_rich(
        [
            SearchDocInput {
                locator: kw_doc.clone(),
                body: "alpha",
                description: "note",
                keywords: "",
                search_questions: "",
                freshness: FreshnessMeta::default(),
            },
            SearchDocInput {
                locator: sq_doc.clone(),
                body: "beta",
                description: "note",
                keywords: "",
                search_questions: "",
                freshness: FreshnessMeta::default(),
            },
        ],
        None,
    );
    inc_sparse.upsert_rich_document(SearchDocInput {
        locator: kw_doc.clone(),
        body: "alpha",
        description: "note",
        keywords: "quorum consensus",
        search_questions: "how does quorum work",
        freshness: FreshnessMeta::default(),
    });
    let full_sparse = SearchIndex::build_rich(
        [
            SearchDocInput {
                locator: kw_doc,
                body: "alpha",
                description: "note",
                keywords: "quorum consensus",
                search_questions: "how does quorum work",
                freshness: FreshnessMeta::default(),
            },
            SearchDocInput {
                locator: sq_doc,
                body: "beta",
                description: "note",
                keywords: "",
                search_questions: "",
                freshness: FreshnessMeta::default(),
            },
        ],
        None,
    );
    let inc_h = inc_sparse.query("quorum consensus", false, None, None, 5);
    let full_h = full_sparse.query("quorum consensus", false, None, None, 5);
    assert_eq!(inc_h.len(), 1);
    assert!((inc_h[0].score - full_h[0].score).abs() < 1e-12);
}

#[test]
fn adaptive_keyword_soup_splits_disjuncts_while_exact_stays_conjunctive_and_locator_lifts_exact_path()
 {
    let a = Locator::new("vault", "ops/runbook.md").unwrap();
    let b = Locator::new("vault", "patterns/backoff.md").unwrap();
    let c = Locator::new("vault", "notes/unrelated-runbook-mentions.md").unwrap();
    let idx = SearchIndex::build([
        (a.clone(), "Operational checklist for releases.", "Runbook"),
        (b.clone(), "Exponential backoff with jitter.", "Retry"),
        (
            c,
            "runbook runbook runbook runbook runbook overview.",
            "Runbook mentions",
        ),
    ]);

    // KeywordSoup OR query returns hits from BOTH branches (conjunctive BM25 would miss).
    let soup = idx.query(
        "checklist OR jitter OR nonexistent_term",
        false,
        None,
        None,
        5,
    );
    let locs: Vec<&Locator> = soup.iter().map(|h| &h.locator).collect();
    assert!(locs.contains(&&a), "must find branch 1");
    assert!(locs.contains(&&b), "must find branch 2");

    // SEM-09 exact mode never splits KeywordSoup.
    let exact = idx.query("checklist OR jitter", true, None, None, 5);
    assert!(exact.is_empty());

    // Locator query lifts exact matching path to #1 even when another doc repeats 'runbook'.
    let loc_hits = idx.query("ops/runbook.md", false, None, None, 5);
    assert!(!loc_hits.is_empty());
    assert_eq!(loc_hits[0].locator, a);

    // Repo-qualified locator query respects repo scoping.
    let repo_loc = idx.query("vault::ops/runbook.md", false, None, Some("vault"), 5);
    assert_eq!(repo_loc[0].locator, a);
    let other_repo = idx.query("other::ops/runbook.md", false, None, Some("vault"), 5);
    assert!(other_repo.iter().all(|h| h.locator.repo == "vault"));

    // Regression (Blocking #5): suffix match in BM25 hits must NEVER suppress exact full path.
    let exact_path = Locator::new("vault", "ops/runbook.md").unwrap();
    let suffix_path = Locator::new("vault", "archive/ops/runbook.md").unwrap();
    let idx2 = SearchIndex::build([
        (
            exact_path.clone(),
            "Minimal checklist without filename token.",
            "Checklist",
        ),
        (
            suffix_path,
            "runbook ops runbook archive runbook.",
            "Archived copy",
        ),
    ]);
    let res = idx2.query("ops/runbook.md", false, None, None, 5);
    assert_eq!(
        res[0].locator, exact_path,
        "exact path must always outrank suffix match even when body missed BM25"
    );
}

#[test]
fn t3_exact_beats_stem_beats_synonym_and_slot_dedups_inflections() {
    let l_exact = Locator::new("vault", "a-exact.md").unwrap();
    let l_stem = Locator::new("vault", "b-stem.md").unwrap();
    let l_syn = Locator::new("vault", "c-syn.md").unwrap();
    let l_multi = Locator::new("vault", "d-multi-inflect.md").unwrap();

    let synonyms = SynonymTable::from_groups(
        vec![vec!["песочница".into(), "sandbox".into()]],
        DEFAULT_SYNONYM_WEIGHT,
    )
    .unwrap();

    let cfg = SearchConfig {
        synonyms,
        ..SearchConfig::default()
    };
    let idx = SearchIndex::build_rich_with_config(
        [
            SearchDocInput {
                locator: l_exact.clone(),
                body: "песочница обеспечивает безопасность выполнения задач",
                description: "",
                keywords: "",
                search_questions: "",
                freshness: FreshnessMeta::default(),
            },
            SearchDocInput {
                locator: l_stem.clone(),
                body: "песочницей обеспечивает безопасность выполнения задач",
                description: "",
                keywords: "",
                search_questions: "",
                freshness: FreshnessMeta::default(),
            },
            SearchDocInput {
                locator: l_syn.clone(),
                body: "sandbox обеспечивает безопасность выполнения задач",
                description: "",
                keywords: "",
                search_questions: "",
                freshness: FreshnessMeta::default(),
            },
            SearchDocInput {
                locator: l_multi.clone(),
                body: "песочнице песочницей песочницы песочницу песочницах",
                description: "",
                keywords: "",
                search_questions: "",
                freshness: FreshnessMeta::default(),
            },
        ],
        None,
        cfg,
    );

    let hits = idx.query("песочница", false, None, None, 10);
    let by_loc: HashMap<&Locator, &SearchHit> = hits.iter().map(|h| (&h.locator, h)).collect();
    assert_eq!(hits.len(), 4);
    // Exact > Stem > Synonym strictly preserved (no exact-shadowing!).
    assert!(
        by_loc[&l_exact].score > by_loc[&l_stem].score,
        "exact ({}) must beat stem ({})",
        by_loc[&l_exact].score,
        by_loc[&l_stem].score
    );
    assert!(
        by_loc[&l_stem].score > by_loc[&l_syn].score,
        "stem ({}) must beat synonym ({})",
        by_loc[&l_stem].score,
        by_loc[&l_syn].score
    );
    // 5 inflections in l_multi count as matched_terms == 1 (never inflates COVERAGE).
    assert_eq!(by_loc[&l_multi].matched_terms, 1);
    assert_eq!(by_loc[&l_exact].matched_terms, 1);
}

#[test]
fn t4_sem09_exact_locator_symbol_and_stemming_false_bypass_expansion() {
    let l_plural = Locator::new("vault", "plural.md").unwrap();
    let l_stem = Locator::new("vault", "stem.md").unwrap();
    let l_syn = Locator::new("vault", "syn.md").unwrap();
    let l_sym = Locator::new("vault", "sym.md").unwrap();
    let l_sym_stem = Locator::new("vault", "sym-stem.md").unwrap();

    let synonyms = SynonymTable::from_groups(
        vec![
            vec!["capsule".into(), "pod".into()],
            vec!["SearchWeights".into(), "FieldBias".into()],
        ],
        DEFAULT_SYNONYM_WEIGHT,
    )
    .unwrap();

    let mut idx = SearchIndex::build_rich_with_config(
        [
            SearchDocInput {
                locator: l_plural.clone(),
                body: "capsule design note",
                description: "",
                keywords: "",
                search_questions: "",
                freshness: FreshnessMeta::default(),
            },
            SearchDocInput {
                locator: l_stem,
                body: "encapsulating caching behavior",
                description: "",
                keywords: "",
                search_questions: "",
                freshness: FreshnessMeta::default(),
            },
            SearchDocInput {
                locator: l_syn.clone(),
                body: "pod isolation note",
                description: "",
                keywords: "",
                search_questions: "",
                freshness: FreshnessMeta::default(),
            },
            SearchDocInput {
                locator: l_sym.clone(),
                body: "struct SearchWeights fields",
                description: "",
                keywords: "",
                search_questions: "",
                freshness: FreshnessMeta::default(),
            },
            SearchDocInput {
                locator: l_sym_stem,
                body: "FieldBias weights configuration",
                description: "",
                keywords: "",
                search_questions: "",
                freshness: FreshnessMeta::default(),
            },
        ],
        None,
        SearchConfig {
            synonyms,
            ..SearchConfig::default()
        },
    );

    // SEM-09: exact == true rejects plurals, stems, AND synonyms!
    assert!(idx.query("capsules", true, None, None, 10).is_empty());
    assert!(idx.query("cache", true, None, None, 10).is_empty());
    assert!(idx.query("pod", true, None, None, 10).len() == 1);
    assert_eq!(idx.query("pod", true, None, None, 10)[0].locator, l_syn);

    // QueryClass::Symbol (`SearchWeights`) bypasses synonyms & stemming.
    let sym_hits = idx.query("SearchWeights", false, None, None, 10);
    assert_eq!(sym_hits.len(), 1);
    assert_eq!(sym_hits[0].locator, l_sym);

    // QueryClass::Locator bypasses synonyms & stemming.
    let loc_hits = idx.query("ops/capsules.md", false, None, None, 10);
    assert!(
        !loc_hits.iter().any(|h| h.locator == l_syn),
        "locator query must never expand synonyms"
    );

    // `stemming: false` matches v0.6.6 behavior (exact-miss word_forms only, no derivational stem).
    idx.set_stemming(false);
    assert!(idx.query("cache", false, None, None, 10).is_empty());
    let plural_hits = idx.query("capsules", false, None, None, 10);
    assert!(plural_hits.iter().any(|h| h.locator == l_plural));
}

#[test]
fn t5_multiword_synonym_requires_all_peer_tokens_and_credits_covered_slots() {
    let l_en = Locator::new("vault", "quantum-walk.md").unwrap();
    let l_partial = Locator::new("vault", "walk-only.md").unwrap();
    let synonyms = SynonymTable::from_groups(
        vec![vec!["quantum walk".into(), "квантовое блуждание".into()]],
        DEFAULT_SYNONYM_WEIGHT,
    )
    .unwrap();

    let idx = SearchIndex::build_rich_with_config(
        [
            SearchDocInput {
                locator: l_en.clone(),
                body: "Discrete quantum walk on graphs converges quadratically.",
                description: "",
                keywords: "",
                search_questions: "",
                freshness: FreshnessMeta::default(),
            },
            SearchDocInput {
                locator: l_partial,
                body: "A simple random walk on trees.",
                description: "",
                keywords: "",
                search_questions: "",
                freshness: FreshnessMeta::default(),
            },
        ],
        None,
        SearchConfig {
            synonyms,
            ..SearchConfig::default()
        },
    );

    // Inflected RU query fires multi-word EN peer and credits both query slots (matched_terms == 2).
    let hits = idx.query("квантового блуждания", false, None, None, 10);
    assert_eq!(hits.len(), 1, "partial single-word doc must NOT match");
    assert_eq!(hits[0].locator, l_en);
    assert_eq!(hits[0].matched_terms, 2);
}

#[test]
fn t6_incremental_upsert_remove_compaction_parity_and_docmask_isolation() {
    let pub_a = Locator::new("public", "a.md").unwrap();
    let pub_b = Locator::new("public", "b.md").unwrap();
    let pub_old = Locator::new("public", "old.md").unwrap();
    let secret = Locator::new("secret", "hidden.md").unwrap();

    let synonyms = SynonymTable::from_groups(
        vec![vec!["песочница".into(), "sandbox".into()]],
        DEFAULT_SYNONYM_WEIGHT,
    )
    .unwrap();
    let cfg = SearchConfig {
        synonyms,
        ..SearchConfig::default()
    };

    let mut inc = SearchIndex::build_rich_with_config(
        [
            SearchDocInput {
                locator: pub_old.clone(),
                body: "старая песочницей заметка",
                description: "",
                keywords: "",
                search_questions: "",
                freshness: FreshnessMeta::default(),
            },
            SearchDocInput {
                locator: secret.clone(),
                body: "sandboxed песочницей secret note",
                description: "",
                keywords: "",
                search_questions: "",
                freshness: FreshnessMeta::default(),
            },
        ],
        None,
        cfg.clone(),
    );
    inc.upsert_rich_document(SearchDocInput {
        locator: pub_a.clone(),
        body: "изоляция в песочнице для агентов",
        description: "",
        keywords: "",
        search_questions: "",
        freshness: FreshnessMeta::default(),
    });
    inc.upsert_rich_document(SearchDocInput {
        locator: pub_b.clone(),
        body: "agent sandboxing isolation guide",
        description: "",
        keywords: "",
        search_questions: "",
        freshness: FreshnessMeta::default(),
    });
    inc.remove_document(&pub_old);

    let rebuilt = SearchIndex::build_rich_with_config(
        [
            SearchDocInput {
                locator: pub_a,
                body: "изоляция в песочнице для агентов",
                description: "",
                keywords: "",
                search_questions: "",
                freshness: FreshnessMeta::default(),
            },
            SearchDocInput {
                locator: pub_b,
                body: "agent sandboxing isolation guide",
                description: "",
                keywords: "",
                search_questions: "",
                freshness: FreshnessMeta::default(),
            },
            SearchDocInput {
                locator: secret,
                body: "sandboxed песочницей secret note",
                description: "",
                keywords: "",
                search_questions: "",
                freshness: FreshnessMeta::default(),
            },
        ],
        None,
        cfg,
    );

    for q in ["песочница", "sandbox", "изоляция"] {
        let lhs = inc.query(q, false, None, Some("public"), 10);
        let rhs = rebuilt.query(q, false, None, Some("public"), 10);
        assert_eq!(lhs.len(), rhs.len(), "query '{q}' len mismatch");
        assert!(
            lhs.iter().all(|h| h.locator.repo == "public"),
            "Rule #18 DocMask must strictly isolate stemmed & synonym hits"
        );
        for (l, r) in lhs.iter().zip(rhs.iter()) {
            assert_eq!(l.locator, r.locator);
            assert_eq!(l.matched_terms, r.matched_terms);
            assert!(
                (l.score - r.score).abs() < 1e-12,
                "query '{q}' incremental drift: {} vs {}",
                l.score,
                r.score
            );
        }
    }
}

#[test]
fn b1_max_stem_siblings_enforces_docmask_before_cap_and_canonical_term_order() {
    // 40 distinct RU surface forms all collapsing to stem `квантов` inside revoked repo
    // `"aaa_secret"` (which sorts alphabetically before `"public"`).
    const REVOKED_FORMS: &[&str] = &[
        "квантова",
        "квантову",
        "квантовы",
        "квантови",
        "квантово",
        "квантове",
        "квантовя",
        "квантовю",
        "квантовь",
        "квантовой",
        "квантовей",
        "квантовую",
        "квантовюю",
        "квантовою",
        "квантовею",
        "квантовая",
        "квантовяя",
        "квантовее",
        "квантовые",
        "квантовие",
        "квантовый",
        "квантовий",
        "квантовем",
        "квантовим",
        "квантовым",
        "квантовом",
        "квантових",
        "квантовых",
        "квантовему",
        "квантовому",
        "квантовего",
        "квантовими",
        "квантовыми",
        "квантовами",
        "квантовями",
        "квантовиями",
        "квантовах",
        "квантовях",
        "квантовам",
        "квантовов",
    ];
    assert!(REVOKED_FORMS.len() > MAX_STEM_SIBLINGS);
    for &f in REVOKED_FORMS {
        assert_eq!(stem::stem_key(f).as_deref(), Some("квантов"), "form {f}");
    }
    let secret_body = REVOKED_FORMS.join(" ");
    let secret_loc = Locator::new("aaa_secret", "flood.md").unwrap();
    let pub_loc = Locator::new("public", "note.md").unwrap();
    let synonyms = SynonymTable::from_groups(
        vec![vec!["quantum".into(), "квантовое".into()]],
        DEFAULT_SYNONYM_WEIGHT,
    )
    .unwrap();
    let cfg = SearchConfig {
        synonyms,
        ..SearchConfig::default()
    };

    let with_secret = SearchIndex::build_rich_with_config(
        [
            SearchDocInput {
                locator: secret_loc.clone(),
                body: secret_body.as_str(),
                description: "",
                keywords: "",
                search_questions: "",
                freshness: FreshnessMeta::default(),
            },
            SearchDocInput {
                locator: pub_loc.clone(),
                body: "квантового ускорения алгоритмов",
                description: "",
                keywords: "",
                search_questions: "",
                freshness: FreshnessMeta::default(),
            },
        ],
        None,
        cfg.clone(),
    );
    // Incremental insertion in opposite order (public first, then secret) must produce
    // identical results to sorted full rebuild.
    let mut inc = SearchIndex::build_rich_with_config(
        [SearchDocInput {
            locator: pub_loc.clone(),
            body: "квантового ускорения алгоритмов",
            description: "",
            keywords: "",
            search_questions: "",
            freshness: FreshnessMeta::default(),
        }],
        None,
        cfg,
    );
    inc.upsert_rich_document(SearchDocInput {
        locator: secret_loc,
        body: secret_body.as_str(),
        description: "",
        keywords: "",
        search_questions: "",
        freshness: FreshnessMeta::default(),
    });

    // Both Pass A (stem query `квантовое`) and Pass B (synonym peer stem `quantum`) MUST
    // deliver `"public"`'s hit without starvation from `"aaa_secret"`'s 40 masked siblings.
    for q in ["квантовое", "quantum"] {
        let h_full = with_secret.query(q, false, None, Some("public"), 5);
        let h_inc = inc.query(q, false, None, Some("public"), 5);
        assert_eq!(h_full.len(), 1, "Pass A/B starved under DocMask for '{q}'");
        assert_eq!(h_full[0].locator, pub_loc);
        assert_eq!(h_inc.len(), 1);
        assert_eq!(h_inc[0].locator, pub_loc);
        assert!(
            (h_full[0].score - h_inc[0].score).abs() < 1e-12,
            "arrival-order drift for '{q}': {} vs {}",
            h_full[0].score,
            h_inc[0].score
        );
    }
}

#[test]
fn nb1_legacy_word_forms_never_rewrites_affirmative_to_negation_when_stemming_false() {
    let neg_doc = Locator::new("vault", "neg.md").unwrap();
    let cap_doc = Locator::new("vault", "cap.md").unwrap();
    let idx = SearchIndex::build_rich_with_config(
        [
            SearchDocInput {
                locator: neg_doc,
                body: "do not enable insecure mode",
                description: "",
                keywords: "",
                search_questions: "",
                freshness: FreshnessMeta::default(),
            },
            SearchDocInput {
                locator: cap_doc.clone(),
                body: "capsule isolation overview",
                description: "",
                keywords: "",
                search_questions: "",
                freshness: FreshnessMeta::default(),
            },
        ],
        None,
        SearchConfig {
            stemming: false,
            ..SearchConfig::default()
        },
    );
    // `word_forms("notes")` must NEVER rewrite `"notes"` -> `"not"`.
    assert!(
        idx.query("notes", false, None, None, 5).is_empty(),
        "legacy word_forms must never rewrite 'notes' to negation token 'not'"
    );
    // Legitimate plural folding still works when stemming is disabled.
    let cap_hits = idx.query("capsules", false, None, None, 5);
    assert_eq!(cap_hits.len(), 1);
    assert_eq!(cap_hits[0].locator, cap_doc);
}

#[test]
fn t1_default_title_weight_zero_preserves_bit_identity_and_zero_weight_gate() {
    // 1. Default `title` weight is `0.0` (backward-compatible JSON serde default tested in `tb-app`).
    assert_eq!(SearchWeights::default().title, 0.0);
    assert_eq!(SearchWeights::default().as_array()[4], 0.0);

    // 2. With default `weights.title == 0.0`, filename-only EN slug terms do NOT match and
    //    do NOT pollute corpus DF/IDF.
    let ru_slug = Locator::new("vault", "rust-memory-kernel.md").unwrap();
    let other_a = Locator::new("vault", "other-alpha.md").unwrap();
    let other_b = Locator::new("vault", "other-beta.md").unwrap();
    let idx_with_slug = SearchIndex::build_rich(
        [
            SearchDocInput {
                locator: ru_slug,
                body: "Архитектурная заметка про управление памятью без английских терминов.",
                description: "Заметка о памяти",
                keywords: "",
                search_questions: "",
                freshness: FreshnessMeta::default(),
            },
            SearchDocInput {
                locator: other_a.clone(),
                body: "kernel scheduler overview",
                description: "scheduler",
                keywords: "",
                search_questions: "",
                freshness: FreshnessMeta::default(),
            },
            SearchDocInput {
                locator: other_b.clone(),
                body: "unrelated operational checklist",
                description: "ops",
                keywords: "",
                search_questions: "",
                freshness: FreshnessMeta::default(),
            },
        ],
        None,
    );
    // Same corpus with a neutral filename for doc 0: DF/IDF and scores must be bit-identical.
    let neutral_loc = Locator::new("vault", "neutral-doc.md").unwrap();
    let idx_neutral = SearchIndex::build_rich(
        [
            SearchDocInput {
                locator: neutral_loc,
                body: "Архитектурная заметка про управление памятью без английских терминов.",
                description: "Заметка о памяти",
                keywords: "",
                search_questions: "",
                freshness: FreshnessMeta::default(),
            },
            SearchDocInput {
                locator: other_a.clone(),
                body: "kernel scheduler overview",
                description: "scheduler",
                keywords: "",
                search_questions: "",
                freshness: FreshnessMeta::default(),
            },
            SearchDocInput {
                locator: other_b,
                body: "unrelated operational checklist",
                description: "ops",
                keywords: "",
                search_questions: "",
                freshness: FreshnessMeta::default(),
            },
        ],
        None,
    );

    let hits_slug = idx_with_slug.query("kernel", false, None, None, 10);
    let hits_neutral = idx_neutral.query("kernel", false, None, None, 10);
    assert_eq!(hits_slug.len(), 1);
    assert_eq!(hits_slug[0].locator, other_a);
    assert_eq!(hits_neutral.len(), 1);
    // Exact DF and vocabulary isolation (integer-exact under both native and Miri).
    assert!(idx_with_slug.index.term_posting_count("memory").is_none());
    let df_slug = idx_with_slug.index.term_posting_count("kernel").unwrap();
    let df_neutral = idx_neutral.index.term_posting_count("kernel").unwrap();
    assert_eq!(df_slug, df_neutral, "title=0.0 must not pollute term DF");
    assert!(
        (hits_slug[0].score - hits_neutral[0].score).abs() < 1e-12,
        "title=0.0 must preserve identical scores: {} vs {}",
        hits_slug[0].score,
        hits_neutral[0].score
    );
    // Native libm is deterministic bit-for-bit (Miri injects bounded ULP noise into `f64::ln`).
    #[cfg(not(miri))]
    assert_eq!(
        hits_slug[0].score.to_bits(),
        hits_neutral[0].score.to_bits(),
        "title=0.0 must keep DF/IDF and scores bit-identical"
    );
    assert!(
        idx_with_slug
            .query("memory", false, None, None, 10)
            .is_empty(),
        "slug-only token 'memory' must return 0 hits when title=0.0"
    );
    assert!(
        idx_with_slug
            .query("memory", true, None, None, 10)
            .is_empty(),
        "exact query for slug-only token must return 0 hits when title=0.0"
    );

    // 3. Zero-weight posting gate (defense-in-depth): `weights.keywords = 0.0` must emit
    //    zero phantom `score == 0.0` hits in BOTH `search` and `exact` (single & multi-term).
    let kw_only = Locator::new("vault", "kw-only.md").unwrap();
    let zero_kw_idx = SearchIndex::build_rich_with_weights(
        [SearchDocInput {
            locator: kw_only,
            body: "ordinary runtime alpha",
            description: "note",
            keywords: "zephyrmarker",
            search_questions: "",
            freshness: FreshnessMeta::default(),
        }],
        None,
        SearchWeights {
            keywords: 0.0,
            ..SearchWeights::default()
        },
    );
    assert!(
        zero_kw_idx
            .query("zephyrmarker", false, None, None, 5)
            .is_empty(),
        "zero-weighted keywords must never produce phantom search hits"
    );
    assert!(
        zero_kw_idx
            .query("zephyrmarker", true, None, None, 5)
            .is_empty(),
        "zero-weighted keywords must never produce phantom exact hits"
    );
    assert!(
        zero_kw_idx
            .query("alpha zephyrmarker", true, None, None, 5)
            .is_empty(),
        "conjunctive exact query must not match when one term only lives in a zero-weighted field"
    );
}

#[test]
fn t2_title_field_enables_slug_recall_stemming_synonyms_and_sparse_normalization() {
    let target = Locator::new("vault", "notes/a-22k-line-memory-kernel-in-rust.md").unwrap();
    let filler = Locator::new("vault", "notes/ordinary-ops.md").unwrap();
    let synonyms = SynonymTable::from_groups(
        vec![vec!["ядро памяти".into(), "memory kernel".into()]],
        0.45,
    )
    .unwrap();
    let cfg = SearchConfig {
        weights: SearchWeights {
            title: 1.5,
            ..SearchWeights::default()
        },
        stemming: true,
        synonym_weight: 0.45,
        synonyms,
        ..SearchConfig::default()
    };
    let idx = SearchIndex::build_rich_with_config(
        [
            SearchDocInput {
                locator: target.clone(),
                body: "Разбор архитектуры подсистемы на языке Rust без английских слов из заголовка.",
                description: "Заметка о подсистеме",
                keywords: "",
                search_questions: "",
                freshness: FreshnessMeta::default(),
            },
            SearchDocInput {
                locator: filler,
                body: "Обычный чеклист деплоя и мониторинга.",
                description: "Операции",
                keywords: "",
                search_questions: "",
                freshness: FreshnessMeta::default(),
            },
        ],
        None,
        cfg,
    );

    // 1. Direct EN slug recall on RU-only body.
    let direct = idx.query("memory kernel", false, None, None, 5);
    assert_eq!(direct.len(), 1);
    assert_eq!(direct[0].locator, target);
    assert!(direct[0].score.is_finite() && direct[0].score > 0.0);

    // 2. Conservative stem sibling recall (`kernels` -> `kernel`).
    let stemmed = idx.query("kernels", false, None, None, 5);
    assert_eq!(stemmed.len(), 1);
    assert_eq!(stemmed[0].locator, target);
    assert!(stemmed[0].score.is_finite() && stemmed[0].score > 0.0);

    // 3. Declarative bilingual synonym peer (`ядро памяти` -> `memory kernel`).
    let syn = idx.query("ядро памяти", false, None, None, 5);
    assert_eq!(syn.len(), 1);
    assert_eq!(syn[0].locator, target);
    assert!(syn[0].score.is_finite() && syn[0].score > 0.0);
}

#[test]
fn t3_title_field_sem09_exact_docmask_incremental_parity_and_empty_doc_exclusion() {
    let pub_kernel = Locator::new("public", "kernel.md").unwrap();
    let pub_empty = Locator::new("public", "empty-ghost-slug.md").unwrap();
    let sec_kernel = Locator::new("secret", "kernels-vault.md").unwrap();
    let pub_extra = Locator::new("public", "scheduler-engine.md").unwrap();

    let cfg = SearchConfig {
        weights: SearchWeights {
            title: 1.5,
            ..SearchWeights::default()
        },
        ..SearchConfig::default()
    };

    let docs_all = vec![
        SearchDocInput {
            locator: pub_kernel.clone(),
            body: "Заметка без английских слов.",
            description: "",
            keywords: "",
            search_questions: "",
            freshness: FreshnessMeta::default(),
        },
        SearchDocInput {
            locator: pub_empty.clone(),
            body: "",
            description: "",
            keywords: "",
            search_questions: "",
            freshness: FreshnessMeta::default(),
        },
        SearchDocInput {
            locator: sec_kernel.clone(),
            body: "Секретная заметка.",
            description: "",
            keywords: "",
            search_questions: "",
            freshness: FreshnessMeta::default(),
        },
        SearchDocInput {
            locator: pub_extra,
            body: "Планировщик задач.",
            description: "",
            keywords: "",
            search_questions: "",
            freshness: FreshnessMeta::default(),
        },
    ];

    let full = SearchIndex::build_rich_with_config(docs_all.clone(), None, cfg.clone());

    // (a) Empty 0-byte stub note stays excluded even with `weights.title > 0.0`.
    assert!(!full.contains_locator(&pub_empty));
    assert!(full.query("ghost", false, None, None, 5).is_empty());

    // (b) SEM-09 exact: `exact("kernels")` does NOT fold to `kernel.md`, while `exact("kernel")` does.
    let exact_plural = full.query("kernels", true, None, Some("public"), 5);
    assert!(
        exact_plural.is_empty(),
        "SEM-09: exact('kernels') must not fold to title stem 'kernel'"
    );
    let exact_sing = full.query("kernel", true, None, Some("public"), 5);
    assert_eq!(exact_sing.len(), 1);
    assert_eq!(exact_sing[0].locator, pub_kernel);

    // (c) Rule #18 DocMask isolates title hits and stem siblings from revoked repo `secret`.
    let scoped = full.query("kernels", false, None, Some("public"), 10);
    assert_eq!(scoped.len(), 1);
    assert_eq!(scoped[0].locator, pub_kernel);
    assert!(
        full.query("vault", false, None, Some("public"), 10)
            .is_empty()
    );

    // (d) Incremental `upsert_rich_document` + `remove_document` matches full rebuild bit-for-bit.
    let mut inc = SearchIndex::build_rich_with_config(
        [docs_all[0].clone(), docs_all[2].clone()],
        None,
        cfg.clone(),
    );
    inc.upsert_rich_document(docs_all[3].clone());
    inc.upsert_rich_document(docs_all[1].clone());
    inc.remove_document(&sec_kernel);

    let full_after_rm =
        SearchIndex::build_rich_with_config([docs_all[0].clone(), docs_all[3].clone()], None, cfg);
    for q in ["kernel", "kernels", "scheduler"] {
        let h_inc = inc.query(q, false, None, None, 10);
        let h_full = full_after_rm.query(q, false, None, None, 10);
        assert_eq!(h_inc.len(), h_full.len(), "length mismatch for '{q}'");
        for (a, b) in h_inc.iter().zip(h_full.iter()) {
            assert_eq!(a.locator, b.locator);
            assert!(
                (a.score - b.score).abs() < 1e-12,
                "incremental vs full drift for '{q}': {} vs {}",
                a.score,
                b.score
            );
        }
    }
}

#[test]
fn b1_zero_weight_and_docmask_do_not_shadow_word_forms_or_apply_body_proximity() {
    // (a1) Zero-weighted field (`keywords: 0.0`) holding exact plural `"capsules"` must NOT
    //      suppress legacy `word_forms` fallback (`stemming: false`) to `"capsule"` in body.
    let pub_cap = Locator::new("public", "capsule.md").unwrap();
    let pub_kw = Locator::new("public", "kw-only-plural.md").unwrap();
    let idx_zero_kw = SearchIndex::build_rich_with_config(
        [
            SearchDocInput {
                locator: pub_cap.clone(),
                body: "capsule isolation guide",
                description: "",
                keywords: "",
                search_questions: "",
                freshness: FreshnessMeta::default(),
            },
            SearchDocInput {
                locator: pub_kw,
                body: "unrelated ops",
                description: "",
                keywords: "capsules",
                search_questions: "",
                freshness: FreshnessMeta::default(),
            },
        ],
        None,
        SearchConfig {
            weights: SearchWeights {
                keywords: 0.0,
                ..SearchWeights::default()
            },
            stemming: false,
            ..SearchConfig::default()
        },
    );
    let kw_fallback = idx_zero_kw.query("capsules", false, None, Some("public"), 5);
    assert_eq!(kw_fallback.len(), 1);
    assert_eq!(kw_fallback[0].locator, pub_cap);

    // (a2) Revoked repository (`secret`) holding exact plural `"capsules"` must NOT shadow
    //      `"public"`'s `word_forms` fallback under Rule #18 `DocMask`.
    let sec_plural = Locator::new("secret", "secret-capsules.md").unwrap();
    let idx_masked = SearchIndex::build_rich_with_config(
        [
            SearchDocInput {
                locator: pub_cap.clone(),
                body: "capsule isolation guide",
                description: "",
                keywords: "",
                search_questions: "",
                freshness: FreshnessMeta::default(),
            },
            SearchDocInput {
                locator: sec_plural,
                body: "capsules secret vault",
                description: "",
                keywords: "",
                search_questions: "",
                freshness: FreshnessMeta::default(),
            },
        ],
        None,
        SearchConfig {
            stemming: false,
            ..SearchConfig::default()
        },
    );
    let masked_fallback = idx_masked.query("capsules", false, None, Some("public"), 5);
    assert_eq!(masked_fallback.len(), 1);
    assert_eq!(masked_fallback[0].locator, pub_cap);

    // (b) When `weights.body == 0.0`, Pass D body-position proximity must NOT boost a doc
    //     whose body places query terms adjacent over one whose body separates them.
    let near_doc = Locator::new("vault", "a-near.md").unwrap();
    let far_doc = Locator::new("vault", "b-far.md").unwrap();
    let idx_no_body = SearchIndex::build_rich_with_config(
        [
            SearchDocInput {
                locator: near_doc.clone(),
                body: "alpha beta filler filler filler filler filler filler",
                description: "alpha beta policy",
                keywords: "",
                search_questions: "",
                freshness: FreshnessMeta::default(),
            },
            SearchDocInput {
                locator: far_doc.clone(),
                body: "alpha filler filler filler filler filler filler beta",
                description: "alpha beta policy",
                keywords: "",
                search_questions: "",
                freshness: FreshnessMeta::default(),
            },
        ],
        None,
        SearchConfig {
            weights: SearchWeights {
                body: 0.0,
                ..SearchWeights::default()
            },
            ..SearchConfig::default()
        },
    );
    let hits = idx_no_body.query("alpha beta", false, None, None, 5);
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].locator, near_doc);
    assert_eq!(hits[1].locator, far_doc);
    assert!(
        (hits[0].score - hits[1].score).abs() < 1e-12,
        "weights.body == 0.0 must not apply body proximity boost: {} vs {}",
        hits[0].score,
        hits[1].score
    );
}

#[test]
fn w38_t3_cow_posting_blocks_and_shared_arc_str_vocab() {
    let loc_a = Locator::new("vault", "a.md").unwrap();
    let loc_b = Locator::new("vault", "b.md").unwrap();
    let loc_c = Locator::new("vault", "c.md").unwrap();
    let idx1 = SearchIndex::build_rich(
        [
            SearchDocInput {
                locator: loc_a.clone(),
                body: "quorum consensus replication protocol",
                description: "consensus architecture",
                keywords: "raft",
                search_questions: "",
                freshness: FreshnessMeta::default(),
            },
            SearchDocInput {
                locator: loc_b.clone(),
                body: "snapshot isolation transactions",
                description: "mvcc transactions",
                keywords: "",
                search_questions: "",
                freshness: FreshnessMeta::default(),
            },
            SearchDocInput {
                locator: loc_c.clone(),
                body: "compaction bloom filter storage",
                description: "lsm engine",
                keywords: "",
                search_questions: "",
                freshness: FreshnessMeta::default(),
            },
        ],
        None,
    );

    // 1. Vocabulary Arc<str> terms are shared identically between `term_ids` and `stem_to_terms`.
    let rep_stem = stem::stem_key("replication").expect("replication stems");
    assert!(
        idx1.index.stem_shares_term_arc("replication", &rep_stem),
        "term_ids and stem_to_terms must share the exact same Arc<str> allocation"
    );

    // 2. Capture baseline query results on idx1 before cloning and mutating idx2.
    let baseline_quorum = idx1.query("quorum", false, None, None, 5);
    let baseline_iso = idx1.query("isolation", false, None, None, 5);
    let baseline_bloom = idx1.query("bloom", false, None, None, 5);

    let mut idx2 = idx1.clone();
    idx2.upsert_rich_document(SearchDocInput {
        locator: loc_b.clone(),
        body: "ephemeral journal checkpointing",
        description: "wal recovery",
        keywords: "",
        search_questions: "",
        freshness: FreshnessMeta::default(),
    });

    // 3. Untouched posting blocks & doc_terms share exact Arc pointers across clones.
    assert!(
        idx1.index.posting_block_ptr_eq(&idx2.index, "quorum"),
        "untouched term posting block must be CoW-shared"
    );
    assert!(
        idx1.index.posting_block_ptr_eq(&idx2.index, "bloom"),
        "untouched term posting block must be CoW-shared"
    );
    assert!(
        !idx1.index.posting_block_ptr_eq(&idx2.index, "isolation"),
        "mutated term posting block must CoW-diverge"
    );
    let doc_a = idx1.locator_to_doc[&loc_a];
    let doc_c = idx1.locator_to_doc[&loc_c];
    assert!(Arc::ptr_eq(
        &idx1.index.doc_terms[doc_a],
        &idx2.index.doc_terms[doc_a]
    ));
    assert!(Arc::ptr_eq(
        &idx1.index.doc_terms[doc_c],
        &idx2.index.doc_terms[doc_c]
    ));

    // 4. Original snapshot idx1 is completely untouched while idx2 reflects the edit.
    // Compare scores within 1e-12 (Miri injects ±1 ULP noise into transcendental `f64::ln()`).
    let assert_hits_close = |actual: &[SearchHit], expected: &[SearchHit]| {
        assert_eq!(actual.len(), expected.len());
        for (a, b) in actual.iter().zip(expected.iter()) {
            assert_eq!(a.locator, b.locator);
            assert_eq!(a.matched_terms, b.matched_terms);
            assert_eq!(a.weak, b.weak);
            assert!(
                (a.score - b.score).abs() < 1e-12,
                "score drifted: {} vs {}",
                a.score,
                b.score
            );
        }
    };
    assert_hits_close(
        &idx1.query("quorum", false, None, None, 5),
        &baseline_quorum,
    );
    assert_hits_close(
        &idx1.query("isolation", false, None, None, 5),
        &baseline_iso,
    );
    assert_hits_close(&idx1.query("bloom", false, None, None, 5), &baseline_bloom);
    assert!(idx1.query("checkpointing", false, None, None, 5).is_empty());

    assert!(idx2.query("isolation", false, None, None, 5).is_empty());
    let new_hits = idx2.query("checkpointing", false, None, None, 5);
    assert_eq!(new_hits.len(), 1);
    assert_eq!(new_hits[0].locator, loc_b);
}

#[test]
fn wave54_cow_vocabulary_and_ascii_unicode_grep_parity() {
    let loc_a = Locator::new("vault", "a.md").unwrap();
    let loc_b = Locator::new("vault", "b.md").unwrap();
    let idx1 = SearchIndex::build([
        (loc_a, "quorum consensus raft", "distributed"),
        (loc_b.clone(), "snapshot isolation lock", "storage"),
    ]);

    // In-place edit reusing existing vocabulary shares term_ids, stem_to_terms, locators, and locator_to_doc.
    let mut idx2 = idx1.clone();
    idx2.upsert_document(loc_b.clone(), "quorum lock storage", "distributed");
    assert!(
        idx1.index.vocab_arcs_shared(&idx2.index),
        "editing an existing doc without new vocabulary must share term_ids and stem_to_terms Arcs"
    );
    assert!(Arc::ptr_eq(&idx1.locators, &idx2.locators));
    assert!(Arc::ptr_eq(&idx1.locator_to_doc, &idx2.locator_to_doc));

    // Adding a brand-new term diverges CoW cleanly without mutating idx1.
    let mut idx3 = idx2.clone();
    idx3.upsert_document(loc_b, "brandnewtoken quorum", "distributed");
    assert!(!idx2.index.vocab_arcs_shared(&idx3.index));
    assert!(idx2.query("brandnewtoken", false, None, None, 5).is_empty());
    assert_eq!(idx3.query("brandnewtoken", false, None, None, 5).len(), 1);

    // Zero-alloc ASCII case-insensitive grep matches exact column/line and Unicode/Cyrillic fallback.
    let sample = "first ArcSwap line\nвторая Привет строка\nKelvin \u{212A}elvin\nno match\n";
    let ci_ascii = grep_text(sample, "arcswap", false);
    assert_eq!(ci_ascii.len(), 1);
    assert_eq!((ci_ascii[0].line, ci_ascii[0].column), (1, 7));

    assert!(grep_text(sample, "arcswap", true).is_empty());
    let cs_ascii = grep_text(sample, "ArcSwap", true);
    assert_eq!(cs_ascii.len(), 1);
    assert_eq!((cs_ascii[0].line, cs_ascii[0].column), (1, 7));

    let ci_cyr = grep_text(sample, "привет", false);
    assert_eq!(ci_cyr.len(), 1);
    assert_eq!(ci_cyr[0].line, 2);

    let ci_kelvin = grep_text(sample, "kelvin", false);
    assert_eq!(ci_kelvin.len(), 1);
    assert_eq!(ci_kelvin[0].line, 3);
}

fn assert_cyrillic_case_fold_invariant(cp: u32, ch: char, lowered: &[char]) {
    for &lc in lowered {
        if !matches!(lc, 'а'..='я' | 'ё') {
            continue;
        }
        assert_eq!(
            lowered.len(),
            1,
            "Cyrillic lowercase char {lc:?} came from multi-char fold of U+{cp:04X}"
        );
        let expected_upper = if lc == 'ё' {
            Some('Ё')
        } else {
            char::from_u32(u32::from(lc) - 0x20)
        };
        assert!(
            ch == lc || Some(ch) == expected_upper,
            "unexpected char U+{cp:04X} ({ch:?}) lowercasing to Cyrillic {lc:?}"
        );
    }
}

fn assert_context_lowercase_invariant(cp: u32, ch: char, lowered: &[char]) {
    if ch == '\u{03A3}' {
        return;
    }
    let mut buf = [0u8; 4];
    let s = ch.encode_utf8(&mut buf);
    let ctx_end = format!("a{s}").to_lowercase();
    let expected: String = std::iter::once('a')
        .chain(lowered.iter().copied())
        .collect();
    assert_eq!(
        ctx_end, expected,
        "unexpected context-sensitive str::to_lowercase on U+{cp:04X} ({ch:?})"
    );
}

#[test]
#[cfg_attr(miri, ignore)]
fn wave55_unicode_case_fold_invariants_hold_exhaustively() {
    for cp in 0u32..=u32::from(char::MAX) {
        let Some(ch) = char::from_u32(cp) else {
            continue;
        };
        let lowered: Vec<char> = ch.to_lowercase().collect();
        if ch.is_ascii() {
            assert!(
                lowered.iter().all(char::is_ascii),
                "ASCII char {ch:?} lowercased to non-ASCII {lowered:?}"
            );
        } else if lowered.iter().any(char::is_ascii) {
            assert!(
                ch == '\u{0130}' || ch == '\u{212A}',
                "unexpected non-ASCII char {ch:?} (U+{cp:04X}) lowercasing to ASCII {lowered:?}"
            );
        }
        assert_cyrillic_case_fold_invariant(cp, ch, &lowered);
        assert_context_lowercase_invariant(cp, ch, &lowered);
    }
}

#[test]
fn wave55_bilingual_and_special_unicode_grep_matches_reference_exactly() {
    let lines = [
        "Pure ASCII line with ArcSwap and Tokio",
        "Русская строка с ArcSwap внутри текста",
        "Заголовок про Память и Ёжика в графе",
        "Mixed \u{023A}length-changing prefix then MatchMe",
        "Turkish \u{0130}stanbul and \u{212A}elvin scale",
        "German Straße und Übung",
        "Greek ΟΣ and ΣΟΣ final sigma",
        "No match anywhere here / без совпадений",
    ];
    let doc = lines.join("\n");
    let needles = [
        "arcswap",
        "TOKIO",
        "память",
        "ЁЖИК",
        "matchme",
        "istanbul",
        "i\u{0307}stanbul",
        "kelvin",
        "\u{0307}st",
        "straße",
        "übung",
        "ς",
        "ος",
        "σ",
        "οσ",
        "σος",
        "σοσ",
        "missing",
        "отсутствует",
    ];

    for needle in needles {
        let needle_lower = needle.to_lowercase();
        let expected: Vec<(usize, usize)> = doc
            .lines()
            .enumerate()
            .filter_map(|(idx, line)| {
                line.to_lowercase()
                    .find(&needle_lower)
                    .map(|col| (idx + 1, col + 1))
            })
            .collect();
        let actual: Vec<(usize, usize)> = grep_text(&doc, needle, false)
            .into_iter()
            .map(|m| (m.line, m.column))
            .collect();
        assert_eq!(
            actual, expected,
            "grep_text parity failed for needle '{needle}'"
        );
    }
}
