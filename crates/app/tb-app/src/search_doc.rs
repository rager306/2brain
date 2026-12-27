//! Shared pure helpers for projecting [`IndexedFile`] metadata into BM25 fields,
//! type-aware [`FreshnessMeta`], and hybrid document text (single source of truth across
//! `tb-fs-git`, `tb-app::enrich`, and `two-brain`).

use std::collections::BTreeMap;

use tb_cognition::{AmbiguousClaimRef, ClaimRecord, Modality, Polarity, is_claim_relevant};
use tb_contracts::Locator;
use tb_search::FreshnessMeta;
use tb_syntax::FrontmatterValue;

use crate::{IndexedFile, VaultSnapshot};

/// Extract the first non-empty string field matching any key in `keys`.
#[must_use]
pub fn frontmatter_str<'a>(
    fm: &'a BTreeMap<String, FrontmatterValue>,
    keys: &[&str],
) -> Option<&'a str> {
    for &k in keys {
        if let Some(FrontmatterValue::String(s)) = fm.get(k) {
            let t = s.trim();
            if !t.is_empty() {
                return Some(t);
            }
        }
    }
    None
}

/// Collect all non-empty string values (scalar or sequence elements) for the given frontmatter keys.
#[must_use]
pub fn collect_frontmatter_strings(
    fm: Option<&BTreeMap<String, FrontmatterValue>>,
    keys: &[&str],
) -> Vec<String> {
    let Some(fm) = fm else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for key in keys {
        match fm.get(*key) {
            Some(FrontmatterValue::String(s)) => {
                let t = s.trim();
                if !t.is_empty() {
                    out.push(t.to_owned());
                }
            }
            Some(FrontmatterValue::Seq(items)) => {
                for item in items {
                    if let FrontmatterValue::String(s) = item {
                        let t = s.trim();
                        if !t.is_empty() {
                            out.push(t.to_owned());
                        }
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// Extract separate BM25 enrichment fields: `(keywords_and_aliases, search_questions_and_questions)`.
#[must_use]
pub fn extract_enrichment_fields(file: &IndexedFile) -> (String, String) {
    let fm = file.doc.frontmatter.as_ref();
    let kw = collect_frontmatter_strings(fm, &["keywords", "aliases"]).join(" ");
    let sq = collect_frontmatter_strings(fm, &["search_questions", "questions"]).join(" ");
    (kw, sq)
}

/// Extract type-aware [`FreshnessMeta`] from an [`IndexedFile`].
#[must_use]
pub fn extract_freshness_meta(file: &IndexedFile) -> FreshnessMeta {
    let Some(fm) = file.doc.frontmatter.as_ref() else {
        return FreshnessMeta::from_fields(
            None,
            None,
            file.declared_type.as_deref(),
            &file.locator.path,
            None,
        );
    };
    let status = frontmatter_str(fm, &["status"]);
    let freshness = frontmatter_str(fm, &["freshness"]);
    let doc_type = file
        .declared_type
        .as_deref()
        .or_else(|| frontmatter_str(fm, &["type"]));
    let date_str = frontmatter_str(fm, &["updated", "modified", "captured", "created", "date"]);
    FreshnessMeta::from_fields(status, freshness, doc_type, &file.locator.path, date_str)
}

/// Assemble rich note text (`stem + description + title/keywords/aliases/questions + body`)
/// for hybrid semantic embeddings and `SEM-48` negation detection.
#[must_use]
pub fn render_hybrid_doc_text(file: &IndexedFile) -> String {
    let mut buf = String::new();
    let file_name = file
        .locator
        .path
        .rsplit('/')
        .next()
        .unwrap_or(&file.locator.path);
    let stem = file_name
        .strip_suffix(".md")
        .unwrap_or(file_name)
        .replace(['-', '_'], " ");
    buf.push_str(&stem);
    if let Some(ref desc) = file.description {
        buf.push('\n');
        buf.push_str(desc);
    }
    for part in collect_frontmatter_strings(
        file.doc.frontmatter.as_ref(),
        &[
            "title",
            "keywords",
            "aliases",
            "search_questions",
            "questions",
        ],
    ) {
        buf.push('\n');
        buf.push_str(&part);
    }
    buf.push('\n');
    buf.push_str(file.body());
    buf
}

/// Extract normalized `D03`/`R14` [`ClaimRecord`]s from a [`VaultSnapshot`].
#[must_use]
pub fn extract_claims(snap: &VaultSnapshot) -> Vec<ClaimRecord> {
    extract_claims_scoped(snap, None)
}

/// Extract normalized claims from `snap`, strictly confined to `repo_filter` BEFORE
/// resolving `supersedes`/`conflicts_with` and evaluating `is_claim_relevant` (Rule #18).
pub fn extract_claims_scoped(snap: &VaultSnapshot, repo_filter: Option<&str>) -> Vec<ClaimRecord> {
    snap.files
        .values()
        .filter(|f| repo_filter.is_none_or(|allowed| f.locator.repo == allowed))
        .filter_map(|f| extract_single_claim(snap, f, repo_filter))
        .collect()
}

fn fm_as_str(v: &FrontmatterValue) -> Option<&str> {
    match v {
        FrontmatterValue::String(s) => Some(s.as_str()),
        _ => None,
    }
}

fn fm_first_str<'a>(
    fm: Option<&'a BTreeMap<String, FrontmatterValue>>,
    keys: &[&str],
) -> Option<&'a str> {
    let map = fm?;
    keys.iter().find_map(|k| map.get(*k).and_then(fm_as_str))
}

fn extract_valid_bound(
    fm: Option<&BTreeMap<String, FrontmatterValue>>,
    flat_key: &str,
    nested_key: &str,
) -> Option<String> {
    let map = fm?;
    let direct = map.get(flat_key).and_then(fm_as_str);
    let found = direct.or_else(|| match map.get("valid_time") {
        Some(FrontmatterValue::Map(vt)) => vt.get(nested_key).and_then(fm_as_str),
        _ => None,
    });
    found.map(str::to_owned)
}

struct ClaimRelations {
    supersedes: Vec<Locator>,
    conflicts_with: Vec<Locator>,
    ambiguous_references: Vec<AmbiguousClaimRef>,
}

impl ClaimRelations {
    fn has_any(&self) -> bool {
        !self.supersedes.is_empty()
            || !self.conflicts_with.is_empty()
            || !self.ambiguous_references.is_empty()
    }
}

fn scope_claim_relations(rels: &mut ClaimRelations, repo_filter: Option<&str>) {
    let Some(allowed) = repo_filter else {
        return;
    };
    rels.supersedes.retain(|l| l.repo == allowed);
    rels.conflicts_with.retain(|l| l.repo == allowed);
    for amb in &mut rels.ambiguous_references {
        amb.candidates.retain(|l| l.repo == allowed);
    }
    rels.ambiguous_references
        .retain(|amb| !amb.candidates.is_empty());
}

fn extract_claim_relations(
    snap: &VaultSnapshot,
    default_repo: &str,
    fm: Option<&BTreeMap<String, FrontmatterValue>>,
    repo_filter: Option<&str>,
) -> ClaimRelations {
    let mut ambiguous_references = Vec::new();
    let supersedes = TargetLookup {
        snap,
        default_repo,
        field: "supersedes",
    }
    .resolve_field(
        fm.and_then(|m| m.get("supersedes")),
        &mut ambiguous_references,
    );
    let conflicts_with = TargetLookup {
        snap,
        default_repo,
        field: "conflicts_with",
    }
    .resolve_field(
        fm.and_then(|m| m.get("conflicts_with")),
        &mut ambiguous_references,
    );
    let mut rels = ClaimRelations {
        supersedes,
        conflicts_with,
        ambiguous_references,
    };
    scope_claim_relations(&mut rels, repo_filter);
    rels
}

fn extract_single_claim(
    snap: &VaultSnapshot,
    f: &IndexedFile,
    repo_filter: Option<&str>,
) -> Option<ClaimRecord> {
    let fm = f.doc.frontmatter.as_ref();
    let kind = f
        .declared_type
        .clone()
        .or_else(|| fm_first_str(fm, &["kind"]).map(str::to_owned));
    let raw_polarity = fm_first_str(fm, &["polarity"]);
    let raw_modality = fm_first_str(fm, &["modality"]).or(kind.as_deref());
    let valid_from = extract_valid_bound(fm, "valid_from", "from");
    let valid_to = extract_valid_bound(fm, "valid_to", "to");
    let observed_at =
        fm_first_str(fm, &["observed_at", "observed_time", "known_time"]).map(str::to_owned);
    let rels = extract_claim_relations(snap, &f.locator.repo, fm, repo_filter);

    let has_temporal = valid_from.is_some() || valid_to.is_some() || observed_at.is_some();
    if !is_claim_relevant(
        kind.as_deref(),
        raw_polarity.is_some(),
        has_temporal,
        rels.has_any(),
    ) {
        return None;
    }

    let polarity = Polarity::parse(raw_polarity);
    let modality = Modality::parse(raw_modality);
    Some(ClaimRecord {
        locator: f.locator.clone(),
        sha256: f.sha256.to_hex(),
        kind,
        status: fm_first_str(fm, &["status"]).map(str::to_owned),
        claim_key: fm_first_str(fm, &["claim_key", "subject"]).map(str::to_owned),
        polarity,
        modality,
        valid_from,
        valid_to,
        observed_at,
        origin: fm_first_str(fm, &["origin", "source_origin", "source_family", "source"])
            .map(str::to_owned),
        supersedes: rels.supersedes,
        conflicts_with: rels.conflicts_with,
        ambiguous_references: rels.ambiguous_references,
        summary: f.description.clone(),
    })
}

fn collect_fm_raw_strings(val: &FrontmatterValue) -> Vec<&str> {
    match val {
        FrontmatterValue::String(s) => vec![s.as_str()],
        FrontmatterValue::Seq(items) => items.iter().filter_map(fm_as_str).collect(),
        _ => Vec::new(),
    }
}

fn clean_claim_target(raw: &str) -> &str {
    let stripped = raw.trim().trim_start_matches("[[").trim_end_matches("]]");
    let no_alias = stripped.split('|').next().unwrap_or("");
    no_alias.split('#').next().unwrap_or("").trim()
}

struct TargetLookup<'a> {
    snap: &'a VaultSnapshot,
    default_repo: &'a str,
    field: &'a str,
}

impl TargetLookup<'_> {
    fn resolve_one(
        &self,
        cleaned: &str,
        ambiguous_out: &mut Vec<AmbiguousClaimRef>,
    ) -> Option<Locator> {
        let (target_repo, target_path) = match cleaned.split_once("::") {
            Some((t, r)) => (r.trim(), t.trim()),
            None => (self.default_repo, cleaned),
        };
        let key = (target_repo.to_owned(), target_path.to_owned());
        if let Some(loc) = self.snap.path_index.get(&key) {
            return Some(loc.clone());
        }
        if let Some(matches) = self.snap.stem_index.get(&key) {
            if matches.len() == 1 {
                return Some(matches[0].clone());
            }
            if matches.len() > 1 {
                ambiguous_out.push(AmbiguousClaimRef {
                    field: self.field.to_owned(),
                    raw_target: cleaned.to_owned(),
                    candidates: matches.clone(),
                });
            }
            return None;
        }
        Locator::new(target_repo, target_path).ok()
    }

    fn resolve_field(
        &self,
        val: Option<&FrontmatterValue>,
        ambiguous_out: &mut Vec<AmbiguousClaimRef>,
    ) -> Vec<Locator> {
        let Some(val) = val else {
            return Vec::new();
        };
        let mut out: Vec<Locator> = collect_fm_raw_strings(val)
            .into_iter()
            .map(clean_claim_target)
            .filter(|s| !s.is_empty())
            .filter_map(|cleaned| self.resolve_one(cleaned, ambiguous_out))
            .collect();
        out.sort();
        out.dedup();
        out
    }
}
