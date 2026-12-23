//! Wave 52B regression tests: silent-cap completeness metadata (`tb_context`, `tb_wakeup`),
//! Rule #18 neighbor non-starvation, truncated review-decision ETag busting, and serde
//! backward compatibility on legacy JSON without new `#[serde(default)]` fields.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use serde_json::json;
use tb_contracts::{
    CasVerified, EvidenceReceipt, Generation, Locator, RevisionDigest, WriteIntent,
};
use tb_graph::TypedLinkGraph;
use tb_schema::Diagnostic;
use tb_search::SearchIndex;

use crate::{
    App, IndexedFile, MemberMeta, ReviewDecision, StoreError, VaultSnapshot, WorkspaceStore,
};

struct LiveDecisionStore {
    files: BTreeMap<Locator, String>,
    decisions: Arc<Mutex<Vec<ReviewDecision>>>,
}

impl WorkspaceStore for LiveDecisionStore {
    fn read_exact(&self, locator: &Locator) -> Result<(Vec<u8>, EvidenceReceipt), StoreError> {
        let raw = self
            .files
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
        Ok("ok".into())
    }

    fn load_review_decisions(&self) -> Result<Vec<ReviewDecision>, StoreError> {
        Ok(self.decisions.lock().unwrap().clone())
    }
}

struct NoteSpec<'a> {
    repo: &'a str,
    path: &'a str,
    raw: &'a str,
    dtype: Option<&'a str>,
}

struct SnapshotFixture {
    snap: VaultSnapshot,
    files: BTreeMap<Locator, String>,
    nodes: Vec<Locator>,
    edges: Vec<(Locator, Locator, tb_syntax::EdgeKind)>,
    docs: Vec<(Locator, String)>,
}

impl SnapshotFixture {
    fn new(repos: &[&str]) -> Self {
        let mut snap = VaultSnapshot::empty();
        snap.generation = Generation(1);
        for &r in repos {
            Arc::make_mut(&mut snap.members).insert(
                r.to_owned(),
                MemberMeta {
                    repo: r.to_owned(),
                    root: format!("/tmp/{r}"),
                    role: "primary".to_owned(),
                    deps: vec![],
                },
            );
        }
        Self {
            snap,
            files: BTreeMap::new(),
            nodes: Vec::new(),
            edges: Vec::new(),
            docs: Vec::new(),
        }
    }

    fn add_note(&mut self, spec: NoteSpec<'_>) -> Locator {
        let loc = Locator::new(spec.repo, spec.path).unwrap();
        let bytes = spec.raw.as_bytes();
        let stem = spec
            .path
            .rsplit('/')
            .next()
            .unwrap()
            .strip_suffix(".md")
            .unwrap()
            .to_owned();
        self.snap
            .path_index
            .insert((spec.repo.to_owned(), spec.path.to_owned()), loc.clone());
        self.snap
            .path_index
            .insert((spec.repo.to_owned(), stem.clone()), loc.clone());
        self.snap
            .stem_index
            .entry((spec.repo.to_owned(), stem))
            .or_default()
            .push(loc.clone());
        self.files.insert(loc.clone(), spec.raw.to_owned());
        self.docs.push((loc.clone(), spec.raw.to_owned()));
        self.snap.files.insert(
            loc.clone(),
            Arc::new(IndexedFile {
                locator: loc.clone(),
                sha256: RevisionDigest::of_bytes(bytes),
                short_hash: tb_contracts::WriteGuardHash::of_bytes(bytes).to_hex(),
                size_bytes: bytes.len(),
                raw_text: spec.raw.into(),
                doc: tb_syntax::parse_document(bytes).unwrap(),
                description: Some(format!("desc for {}", spec.path)),
                declared_type: spec.dtype.map(str::to_owned),
            }),
        );
        self.nodes.push(loc.clone());
        loc
    }

    fn finish(mut self, decisions: Arc<Mutex<Vec<ReviewDecision>>>) -> App<LiveDecisionStore> {
        self.snap.graph = Arc::new(TypedLinkGraph::build(self.nodes, &self.edges));
        self.snap.search = Arc::new(SearchIndex::build(
            self.docs.iter().map(|(l, t)| (l.clone(), t.as_str(), "")),
        ));
        App::new(
            LiveDecisionStore {
                files: self.files,
                decisions,
            },
            self.snap,
        )
    }
}

fn make_decision(idx: usize, suffix: Option<usize>) -> ReviewDecision {
    let extra = suffix.map_or_else(String::new, |n| format!(": {}", "R".repeat(n)));
    ReviewDecision {
        id: format!("q-seed-{idx:02}"),
        target_kind: "gap".to_owned(),
        decision: "dismiss".to_owned(),
        rationale: format!("seed rationale {idx}{extra}"),
        decided_at: "2026-12-23".to_owned(),
        principal: None,
        evidence_fingerprint: None,
        wording_revision: None,
    }
}

fn build_wide_context_wakeup_app() -> App<LiveDecisionStore> {
    let mut fx = SnapshotFixture::new(&["own"]);
    let seed = fx.add_note(NoteSpec {
        repo: "own",
        path: "seed.md",
        raw: "# Seed\n\nQuantum consensus anchor note.\n",
        dtype: Some("concept"),
    });
    for i in 0..12 {
        let path = format!("nbr{i:02}.md");
        let raw = format!("# Neighbor {i}\n\nBackground detail {i}.\n");
        let n = fx.add_note(NoteSpec {
            repo: "own",
            path: &path,
            raw: &raw,
            dtype: Some("note"),
        });
        fx.edges
            .push((seed.clone(), n, tb_syntax::EdgeKind::Navigational));
    }
    for i in 0..6 {
        let path = format!("decisions/d{i:02}.md");
        let raw = format!("---\ntype: decision\n---\n\nDecision rationale {i}.\n");
        let d = fx.add_note(NoteSpec {
            repo: "own",
            path: &path,
            raw: &raw,
            dtype: Some("decision"),
        });
        fx.edges
            .push((seed.clone(), d, tb_syntax::EdgeKind::Navigational));
    }
    for i in 0..7 {
        Arc::make_mut(&mut fx.snap.diagnostics).push(Diagnostic {
            repo: "own".to_owned(),
            path: format!("nbr{i:02}.md"),
            byte_start: 0,
            code: "test-warn".to_owned(),
            severity: tb_schema::Severity::Warning,
            message: format!("diag {i}"),
        });
    }
    let decisions = Arc::new(Mutex::new(
        (0..5).map(|i| make_decision(i, Some(120))).collect(),
    ));
    fx.finish(decisions)
}

#[test]
fn wave52b_context_reports_completeness_metadata() {
    let app = build_wide_context_wakeup_app();
    let ctx = app
        .context("quantum consensus anchor", Some("own"), 1, 500)
        .expect("context succeeds");
    assert_eq!(
        (
            ctx["context"]["related_neighbors"]
                .as_array()
                .unwrap()
                .len(),
            ctx["context"]["related_neighbors_total"].as_u64(),
            ctx["context"]["related_neighbors_truncated"].as_bool(),
            ctx["context"]["rationale_hints"].as_array().unwrap().len(),
            ctx["context"]["rationale_hints_total"].as_u64(),
            ctx["context"]["rationale_hints_truncated"].as_bool(),
        ),
        (10, Some(18), Some(true), 4, Some(6), Some(true))
    );
}

#[test]
fn wave52b_wakeup_reports_section_limits() {
    let app = build_wide_context_wakeup_app();
    let wake = app.wakeup(4000).expect("wakeup succeeds");
    let lim = &wake["wakeup"]["section_limits"];
    let digest = wake["wakeup"]["digest"].as_str().unwrap();
    assert_eq!(
        (
            lim["hubs_shown"].clone(),
            lim["hubs_total"].clone(),
            lim["hubs_truncated"].clone(),
            lim["diagnostics_shown"].clone(),
            lim["diagnostics_total"].clone(),
            lim["diagnostics_truncated"].clone(),
            lim["review_decisions_shown"].clone(),
            lim["review_decisions_total"].clone(),
            lim["review_decisions_truncated"].clone(),
        ),
        (
            json!(5),
            json!(18),
            json!(true),
            json!(5),
            json!(7),
            json!(true),
            json!(3),
            json!(5),
            json!(true),
        )
    );
    assert_eq!(
        (
            digest.contains("+13 more hub(s)"),
            digest.contains("+2 more diagnostic(s)"),
            digest.contains("+2 more active review decision(s)"),
            digest.contains('…'),
        ),
        (true, true, true, true)
    );
}

#[test]
fn wave52b_revoked_neighbors_do_not_starve_and_decision_total_busts_etag() {
    let mut fx = SnapshotFixture::new(&["aaa_secret", "own"]);
    let seed = fx.add_note(NoteSpec {
        repo: "own",
        path: "seed.md",
        raw: "# Seed\n\nChronicle consensus note.\n",
        dtype: Some("note"),
    });
    for i in 0..35 {
        let path = format!("s{i:02}.md");
        let rev = fx.add_note(NoteSpec {
            repo: "aaa_secret",
            path: &path,
            raw: "Secret.\n",
            dtype: Some("note"),
        });
        fx.edges
            .push((seed.clone(), rev, tb_syntax::EdgeKind::Navigational));
    }
    for i in 0..12 {
        let path = format!("n{i:02}.md");
        let nbr = fx.add_note(NoteSpec {
            repo: "own",
            path: &path,
            raw: "Visible.\n",
            dtype: Some("note"),
        });
        fx.edges
            .push((seed.clone(), nbr, tb_syntax::EdgeKind::Navigational));
    }
    let decisions = Arc::new(Mutex::new((0..6).map(|i| make_decision(i, None)).collect()));
    let app = fx.finish(Arc::clone(&decisions));

    let scoped = app
        .context("chronicle consensus", Some("own"), 1, 500)
        .unwrap();
    assert_eq!(
        (
            scoped["context"]["related_neighbors"]
                .as_array()
                .unwrap()
                .len(),
            scoped["context"]["related_neighbors_total"].as_u64(),
            scoped["context"]["related_neighbors_truncated"].as_bool(),
        ),
        (10, Some(12), Some(true))
    );

    let c1 = app.context("chronicle consensus", None, 1, 500).unwrap();
    let etag1 = c1["context"]["etag"].as_str().unwrap().to_owned();
    decisions.lock().unwrap().push(make_decision(99, None));
    let c2 = app.context("chronicle consensus", None, 1, 500).unwrap();
    assert_eq!(
        (
            c1["context"]["rationale_hints_total"].as_u64(),
            c2["context"]["rationale_hints_total"].as_u64(),
            c2["context"]["etag"].as_str().unwrap() != etag1,
        ),
        (Some(6), Some(7), true)
    );
}

#[test]
fn wave52b_legacy_json_deserializes_with_default_completeness_fields() {
    let legacy_topology = json!({
        "node_count": 1,
        "edge_count": 0,
        "top_betweenness": [],
        "top_gateways": [],
        "communities": {
            "modularity": 0.0,
            "null_mean_modularity": 0.0,
            "null_std_modularity": 0.0,
            "modularity_z_score": 0.0,
            "mean_nmi": 1.0,
            "min_nmi": 1.0,
            "community_count": 0,
            "communities": []
        },
        "peel": {
            "masked_hubs": [],
            "residual_gateways": [],
            "residual_community_count": 0
        },
        "fragile_hubs": [],
        "discourse": {
            "state": "focused",
            "insufficient_data": true,
            "dominant_share": 0.0,
            "modularity": 0.0,
            "top4_bc_entropy": 0.0,
            "community_count": 0
        }
    });
    let topo: tb_cognition::TopologyReport =
        serde_json::from_value(legacy_topology).expect("legacy TopologyReport deserializes");
    let legacy_diff = json!({
        "shared_concepts": ["raft"],
        "vault_only_blind_spots": [],
        "trace_only_novel_concepts": []
    });
    let diff: tb_cognition::CrossLayerDiff =
        serde_json::from_value(legacy_diff).expect("legacy CrossLayerDiff deserializes");
    assert_eq!(
        (
            topo.top_betweenness_truncated,
            topo.top_gateways_total,
            topo.communities.communities_truncated,
            topo.peel.residual_gateways_truncated,
            topo.discourse.latent_topics_truncated,
            diff.truncated,
        ),
        (false, 0, false, false, false, false)
    );
}
