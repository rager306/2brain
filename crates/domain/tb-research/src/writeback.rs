//! Pure-domain Evidence Plane and Synthesis Plane Markdown draft emitter (`0` I/O, Miri-clean).
//!
//! Enforces strict YAML scalar quoting (`Rule #41`), verified non-empty `Support(s)` evidence links
//! on Synthesis notes, content-addressed Evidence filenames (`sources/<slug>-<sha8>.md`), and a
//! mandatory `## Unresolved & Conflicting Evidence` section whenever conflicts exist.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::evidence::EvidenceEvaluation;
use crate::retree::{
    ReTreeNode, sanitize_untrusted_scalar, sanitize_untrusted_text, validate_evidence_url,
};
use crate::spec::{
    LocalRecallWitness, ResearchError, ResearchSpec, hex_digest, slugify_safe, validate_safe_slug,
};

/// Storage plane of a generated research Markdown draft (`NoeVera` three-plane separation).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DraftPlane {
    Evidence,
    Synthesis,
}

/// One generated Markdown note ready for staging or `SpeculativeOverlay` / `ProcedureSpec` writeback.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct WritebackDraft {
    pub relative_path: String,
    pub plane: DraftPlane,
    pub content_sha256: String,
    pub content: String,
    pub support_links: Vec<String>,
}

/// Registry-aware writeback configuration passed into Phase 5 finalization.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct WritebackConfig {
    pub evidence_dir: String,
    pub synthesis_dir: String,
    pub evidence_type: Option<String>,
    pub synthesis_type: Option<String>,
    pub synthesis_slug: String,
}

impl WritebackConfig {
    /// Build a validated writeback config deriving a safe synthesis slug from `topic`.
    pub fn for_topic(topic: &str) -> Result<Self, ResearchError> {
        let slug = validate_safe_slug(&slugify_safe(topic))?;
        Ok(Self {
            evidence_dir: "sources".to_owned(),
            synthesis_dir: "knowledge".to_owned(),
            evidence_type: None,
            synthesis_type: None,
            synthesis_slug: slug,
        })
    }

    pub fn validate(&self) -> Result<(), ResearchError> {
        validate_safe_slug(&self.synthesis_slug)?;
        validate_safe_dir_prefix(&self.evidence_dir)?;
        validate_safe_dir_prefix(&self.synthesis_dir)?;
        Ok(())
    }
}

fn validate_safe_dir_prefix(dir: &str) -> Result<(), ResearchError> {
    let trimmed = dir.trim().trim_matches('/');
    if trimmed.is_empty() {
        return Err(ResearchError::InvalidSlug(
            "directory prefix must be non-empty".to_owned(),
        ));
    }
    for seg in trimmed.split('/') {
        validate_safe_slug(seg)?;
    }
    Ok(())
}

/// Escape a scalar string safely as a JSON-quoted YAML 1.2 string (`Rule #41`).
#[must_use]
pub fn yaml_quote_safe(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') {
                ' '
            } else {
                c
            }
        })
        .collect();
    serde_json::to_string(cleaned.trim()).unwrap_or_else(|_| "\"\"".to_owned())
}

/// Input bundle for Phase 5 Evidence/Synthesis Markdown draft compilation.
pub struct WritebackInput<'a> {
    pub spec: &'a ResearchSpec,
    pub witness: &'a LocalRecallWitness,
    pub unique_nodes: &'a [ReTreeNode],
    pub eval: &'a EvidenceEvaluation,
}

fn validate_evidence_node_fields(node: &ReTreeNode) -> Result<&str, ResearchError> {
    let sha = node.content_sha256.as_str();
    let sha_ok = sha.len() == 64 && sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if !sha_ok {
        return Err(ResearchError::InvalidEvidence(
            "ReTreeNode.content_sha256 must be 64 lowercase hex chars".to_owned(),
        ));
    }
    let sha8 = &sha[..8];
    let anchor = node.passage_anchor.as_str();
    let expected_pfx = format!("^ev-{sha8}-p");
    let suffix_ok = anchor
        .strip_prefix(&expected_pfx)
        .is_some_and(|s| s.len() == 2 && s.bytes().all(|b| b.is_ascii_digit()));
    if !suffix_ok {
        return Err(ResearchError::InvalidEvidence(format!(
            "ReTreeNode.passage_anchor '{anchor}' does not match canonical ^ev-<sha8>-pNN format"
        )));
    }
    Ok(sha8)
}

/// Emit deterministic Evidence Plane capture notes + one grounded Synthesis Plane note.
///
/// Fails closed with [`ResearchError::EmptySupport`] if neither unique external `ReTree` nodes nor
/// local recall notes provide a concrete support link for the synthesis note.
pub fn compile_writeback_drafts(
    input: &WritebackInput<'_>,
    config: &WritebackConfig,
) -> Result<Vec<WritebackDraft>, ResearchError> {
    config.validate()?;
    let ev_dir = config.evidence_dir.trim().trim_matches('/');
    let syn_dir = config.synthesis_dir.trim().trim_matches('/');

    let mut drafts = Vec::with_capacity(input.unique_nodes.len() + 1);
    let mut seen_paths = BTreeSet::new();
    let mut support_links = Vec::new();

    for node in input.unique_nodes {
        let verified_url = validate_evidence_url(&node.canonical_url)?;
        let sha8 = validate_evidence_node_fields(node)?;
        let slug = validate_safe_slug(&slugify_safe(&node.title))?;
        let rel_path = format!("{ev_dir}/{slug}-{sha8}.md");
        if !seen_paths.insert(rel_path.clone()) {
            return Err(ResearchError::InvalidSlug(format!(
                "duplicate writeback path '{rel_path}' within research batch"
            )));
        }
        let content = render_evidence_markdown(node, &verified_url, input.spec, config);
        let content_sha256 = hex_digest(Sha256::digest(content.as_bytes()));
        support_links.push(format!("{rel_path}#{}", node.passage_anchor));
        drafts.push(WritebackDraft {
            relative_path: rel_path,
            plane: DraftPlane::Evidence,
            content_sha256,
            content,
            support_links: Vec::new(),
        });
    }

    for local in &input.witness.local_notes {
        support_links.push(local.locator.path.clone());
    }
    if support_links.is_empty() {
        return Err(ResearchError::EmptySupport(
            "cannot emit Synthesis Plane note without at least one grounded evidence link"
                .to_owned(),
        ));
    }

    let syn_path = format!("{syn_dir}/{}.md", config.synthesis_slug);
    if !seen_paths.insert(syn_path.clone()) {
        return Err(ResearchError::InvalidSlug(format!(
            "synthesis path '{syn_path}' collides with an Evidence Plane path"
        )));
    }
    let syn_content = render_synthesis_markdown(input.spec, input.eval, &support_links, config);
    let syn_sha = hex_digest(Sha256::digest(syn_content.as_bytes()));
    drafts.push(WritebackDraft {
        relative_path: syn_path,
        plane: DraftPlane::Synthesis,
        content_sha256: syn_sha,
        content: syn_content,
        support_links,
    });

    Ok(drafts)
}

fn render_evidence_markdown(
    node: &ReTreeNode,
    verified_url: &str,
    spec: &ResearchSpec,
    config: &WritebackConfig,
) -> String {
    let title = sanitize_untrusted_scalar(&node.title, 160);
    let desc = sanitize_untrusted_scalar(
        &format!(
            "Captured research evidence for '{title}' ({})",
            node.branch_id
        ),
        200,
    );
    let mut out = String::from("---\n");
    if let Some(ref ty) = config.evidence_type {
        out.push_str(&format!("type: {}\n", yaml_quote_safe(ty)));
    }
    out.push_str(&format!("description: {}\n", yaml_quote_safe(&desc)));
    out.push_str(&format!("source_url: {}\n", yaml_quote_safe(verified_url)));
    out.push_str(&format!(
        "content_sha256: {}\n",
        yaml_quote_safe(&node.content_sha256)
    ));
    let clean_scope = sanitize_untrusted_scalar(&spec.scope, 180);
    let clean_summary = sanitize_untrusted_text(&node.summary);
    out.push_str(&format!("scope: {}\n", yaml_quote_safe(&clean_scope)));
    out.push_str(&format!(
        "passage_anchor: {}\n",
        yaml_quote_safe(&node.passage_anchor)
    ));
    out.push_str("---\n\n");
    out.push_str(&format!("# {title}\n\n"));
    out.push_str(&format!("{clean_summary} {}\n", node.passage_anchor));
    out
}

fn append_support_wikilink(out: &mut String, link: &str) {
    let (path_part, anchor_part) = match link.split_once('#') {
        Some((p, a)) => (p, Some(a)),
        None => (link, None),
    };
    let target_no_ext = path_part.strip_suffix(".md").unwrap_or(path_part);
    match anchor_part {
        Some(anchor) => out.push_str(&format!("- [[{target_no_ext}#{anchor}]]\n")),
        None => out.push_str(&format!("- [[{target_no_ext}]]\n")),
    }
}

fn format_source_list(sources: &[String]) -> String {
    if sources.is_empty() {
        "none".to_owned()
    } else {
        sources
            .iter()
            .map(|s| sanitize_untrusted_scalar(s, 160))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

fn append_conflicts_section(out: &mut String, eval: &EvidenceEvaluation) {
    if eval.conflicts.is_empty() {
        return;
    }
    out.push_str("\n## Unresolved & Conflicting Evidence\n\n");
    for conf in &eval.conflicts {
        out.push_str(&format!(
            "- `{}`: {} (supporting: {}; refuting: {})\n",
            sanitize_untrusted_scalar(&conf.criterion_id, 128),
            sanitize_untrusted_scalar(&conf.summary, 200),
            format_source_list(&conf.supporting_sources),
            format_source_list(&conf.refuting_sources),
        ));
    }
}

fn render_synthesis_markdown(
    spec: &ResearchSpec,
    eval: &EvidenceEvaluation,
    support_links: &[String],
    config: &WritebackConfig,
) -> String {
    let clean_topic = sanitize_untrusted_scalar(&spec.topic, 180);
    let clean_scope = sanitize_untrusted_scalar(&spec.scope, 180);
    let desc = format!(
        "SPARC research synthesis for '{clean_topic}' (verdict: {:?})",
        eval.verdict
    );
    let mut out = String::from("---\n");
    if let Some(ref ty) = config.synthesis_type {
        out.push_str(&format!("type: {}\n", yaml_quote_safe(ty)));
    }
    out.push_str(&format!("description: {}\n", yaml_quote_safe(&desc)));
    out.push_str(&format!("scope: {}\n", yaml_quote_safe(&clean_scope)));
    out.push_str(&format!(
        "research_verdict: {}\n",
        yaml_quote_safe(&format!("{:?}", eval.verdict).to_ascii_lowercase())
    ));
    out.push_str(&format!(
        "---\n\n# {clean_topic}\n\n## Acceptance Criteria\n\n"
    ));
    for c in &eval.criteria {
        out.push_str(&format!(
            "- `{}` ({}): `{:?}`\n",
            c.criterion_id,
            sanitize_untrusted_scalar(&c.title, 120),
            c.assessment.sufficiency
        ));
    }
    out.push_str("\n## Evidence Support\n\n");
    for link in support_links {
        append_support_wikilink(&mut out, link);
    }
    append_conflicts_section(&mut out, eval);
    if eval.incomplete_branches > 0 || eval.any_truncated {
        out.push_str("\n## Coverage Caveats\n\n");
        out.push_str(&format!(
            "- Incomplete branches (straggler cutoff / failed): `{}`; truncated passages: `{}`.\n",
            eval.incomplete_branches, eval.any_truncated
        ));
    }
    out
}
