//! Superseded-MOC remapping and topic-index assignment for `2brain garden intake`.

use std::collections::BTreeMap;

use tb_app::{VaultSnapshot, search_doc};
use tb_contracts::Locator;
use tb_gardener::append_moc_entries_dedup;
use tb_syntax::FrontmatterValue;

use super::file_stem;
use crate::rehearsal::PlannedPromotion;

pub(super) fn extract_topics_from_fm(
    fm: Option<&BTreeMap<String, FrontmatterValue>>,
) -> Vec<String> {
    let Some(fm) = fm else {
        return Vec::new();
    };
    tb_app::search_doc::collect_frontmatter_strings(Some(fm), &["topics"])
        .into_iter()
        .filter_map(|raw| {
            let trimmed = strip_wikilink_decoration(&raw);
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        })
        .collect()
}

pub(super) fn collect_superseded_moc_map(
    snap: &VaultSnapshot,
    repo: &str,
) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for (loc, file) in &snap.files {
        if loc.repo != repo {
            continue;
        }
        let Some(target_stem) = superseded_target_stem(file.doc.frontmatter.as_ref()) else {
            continue;
        };
        let old_stem = file_stem(&loc.path);
        if !old_stem.is_empty() && old_stem != target_stem {
            map.insert(old_stem.to_owned(), target_stem.to_owned());
        }
    }
    map
}

fn superseded_target_stem(fm: Option<&BTreeMap<String, FrontmatterValue>>) -> Option<&str> {
    let fm = fm?;
    let is_superseded = search_doc::frontmatter_str(fm, &["status"])
        .is_some_and(|s| s.eq_ignore_ascii_case("superseded"));
    if !is_superseded {
        return None;
    }
    let raw_target = search_doc::frontmatter_str(
        fm,
        &["superseded_by", "replaced_by", "canonical", "redirect_to"],
    )?;
    let target_clean = strip_wikilink_decoration(raw_target);
    let last_seg = target_clean.rsplit('/').next().unwrap_or(target_clean);
    let stem = last_seg.strip_suffix(".md").unwrap_or(last_seg);
    (!stem.is_empty()).then_some(stem)
}

fn strip_wikilink_decoration(raw: &str) -> &str {
    let inner = raw.trim().trim_start_matches("[[").trim_end_matches("]]");
    let before_alias = inner.split('|').next().unwrap_or("");
    before_alias.split('#').next().unwrap_or("").trim()
}

pub(super) fn plan_moc_updates(
    snap: &VaultSnapshot,
    target_repo: &str,
    promotions: &[PlannedPromotion],
) -> Vec<(Locator, String)> {
    let live_mocs = collect_live_mocs(snap, target_repo);
    let superseded_map = collect_superseded_moc_map(snap, target_repo);
    let ctx = MocAssignmentCtx {
        snap,
        target_repo,
        superseded_map: &superseded_map,
        live_mocs: &live_mocs,
    };
    let mut moc_entries: BTreeMap<Locator, Vec<(String, String)>> = BTreeMap::new();
    for promo in promotions {
        assign_promo_to_mocs(&ctx, promo, &mut moc_entries);
    }
    moc_entries
        .into_iter()
        .filter_map(|(moc_loc, entries)| {
            let moc_file = snap.files.get(&moc_loc)?;
            let heading = choose_moc_heading(&moc_file.raw_text);
            let (updated_moc, added) =
                append_moc_entries_dedup(&moc_file.raw_text, heading, &entries);
            (added > 0).then_some((moc_loc, updated_moc))
        })
        .collect()
}

fn collect_live_mocs(snap: &VaultSnapshot, target_repo: &str) -> Vec<Locator> {
    snap.files
        .iter()
        .filter(|(l, f)| is_live_moc(l, f, target_repo))
        .map(|(l, _)| l.clone())
        .collect()
}

fn is_live_moc(loc: &Locator, file: &tb_app::IndexedFile, target_repo: &str) -> bool {
    if loc.repo != target_repo {
        return false;
    }
    let is_moc = file
        .declared_type
        .as_deref()
        .is_some_and(|t| t.eq_ignore_ascii_case("moc"));
    let superseded = file
        .doc
        .frontmatter
        .as_ref()
        .and_then(|m| search_doc::frontmatter_str(m, &["status"]))
        .is_some_and(|s| s.eq_ignore_ascii_case("superseded"));
    is_moc && !superseded
}

struct MocAssignmentCtx<'a> {
    snap: &'a VaultSnapshot,
    target_repo: &'a str,
    superseded_map: &'a BTreeMap<String, String>,
    live_mocs: &'a [Locator],
}

fn assign_promo_to_mocs(
    ctx: &MocAssignmentCtx<'_>,
    promo: &PlannedPromotion,
    moc_entries: &mut BTreeMap<Locator, Vec<(String, String)>>,
) {
    let mut matched = false;
    for topic in &promo.topics {
        if let Some(moc_loc) = resolve_topic_moc(ctx, topic, promo) {
            push_moc_entry(moc_entries, moc_loc, promo);
            matched = true;
        }
    }
    if !matched && ctx.live_mocs.len() == 1 {
        let sole_moc = &ctx.live_mocs[0];
        if *sole_moc != promo.dst_loc && *sole_moc != promo.src_loc {
            push_moc_entry(moc_entries, sole_moc.clone(), promo);
        }
    }
}

fn resolve_topic_moc(
    ctx: &MocAssignmentCtx<'_>,
    topic: &str,
    promo: &PlannedPromotion,
) -> Option<Locator> {
    let last_seg = topic.rsplit('/').next().unwrap_or(topic);
    let stem_only = last_seg.strip_suffix(".md").unwrap_or(last_seg);
    let resolved_topic = ctx
        .superseded_map
        .get(stem_only)
        .map(String::as_str)
        .unwrap_or(topic);
    let tb_app::LinkResolution::Resolved(moc_loc) =
        ctx.snap.resolve_link(ctx.target_repo, resolved_topic, None)
    else {
        return None;
    };
    (moc_loc != promo.dst_loc && moc_loc != promo.src_loc).then_some(moc_loc)
}

fn push_moc_entry(
    moc_entries: &mut BTreeMap<Locator, Vec<(String, String)>>,
    moc_loc: Locator,
    promo: &PlannedPromotion,
) {
    moc_entries
        .entry(moc_loc)
        .or_default()
        .push((promo.stem.clone(), promo.description.clone()));
}

fn choose_moc_heading(moc_text: &str) -> &'static str {
    for candidate in ["Notes", "Entries", "Index", "Contents", "Items"] {
        let needle = format!("## {candidate}");
        if moc_text
            .lines()
            .any(|l| l.trim().eq_ignore_ascii_case(&needle))
        {
            return candidate;
        }
    }
    "Notes"
}
