//! Read-core use cases for [`App`]: workspace metadata, files, content, schema,
//! diagnostics, search, grep, link graph traversal, and mutation outcome inspection.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;

use serde_json::{Value, json};
use tb_contracts::Locator;
use tb_graph::Direction;
use tb_schema::Diagnostic;
use tb_search::{
    EXCERPT_CHARS, distinct_terms, excerpt, grep_text, parse_iso_date_exact, query_channel_profile,
};
use tb_syntax::{Anchor, FrontmatterValue};

use crate::{
    App, AppError, ContentQuery, ContentResult, IndexedFile, LinkResolution, MemberMeta,
    VaultSnapshot, WorkspaceStore, context, file_stem, ingest,
};

impl<W: WorkspaceStore> App<W> {
    /// `tb_overview`
    pub fn overview(&self, repo: Option<&str>) -> Value {
        let snap = self.snapshot();
        let shape = snap.graph.shape();
        let diag_count = snap
            .diagnostics
            .iter()
            .filter(|d| repo.is_none_or(|r| d.repo == r))
            .count();
        let file_count = snap
            .files
            .keys()
            .filter(|loc| repo.is_none_or(|r| loc.repo == r))
            .count();
        let type_count = snap
            .registry
            .iter()
            .filter(|t| repo.is_none_or(|r| t.repo == r))
            .count();
        let member_names: Vec<&str> = snap.members.keys().map(String::as_str).collect();

        json!({
            "overview": {
                "generation": snap.generation.0,
                "members": member_names,
                "file_count": file_count,
                "type_count": type_count,
                "diagnostic_count": diag_count,
                "graph_shape": shape,
            }
        })
    }

    /// `tb_members`
    pub fn members(&self) -> Value {
        let snap = self.snapshot();
        let members: Vec<&MemberMeta> = snap.members.values().collect();
        json!({ "members": members })
    }

    /// `tb_resolve_member`
    pub fn resolve_member(&self, path: &str) -> Value {
        let snap = self.snapshot();
        let found = snap.members.values().find(|m| {
            let prefix = format!("{}/", m.root.trim_end_matches('/'));
            path == m.root || path.starts_with(&prefix)
        });
        match found {
            Some(m) => {
                let prefix = format!("{}/", m.root.trim_end_matches('/'));
                let member_rel = path.strip_prefix(&prefix).unwrap_or("");
                let mp = snap.member_paths_for(&m.repo);
                let relative = if mp.note_root_prefix().is_some() && !member_rel.is_empty() {
                    let Some(note_rel) = mp.member_rel_to_note_rel(member_rel) else {
                        return json!({ "resolve_member": { "found": false } });
                    };
                    note_rel
                } else {
                    member_rel
                };
                json!({
                    "resolve_member": {
                        "repo": m.repo,
                        "root": m.root,
                        "relative_path": relative,
                        "found": true,
                    }
                })
            }
            None => json!({ "resolve_member": { "found": false } }),
        }
    }

    /// `tb_top_level_dirs`
    pub fn top_level_dirs(&self, repo: Option<&str>) -> Value {
        let snap = self.snapshot();
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for loc in snap.files.keys() {
            if repo.is_some_and(|r| loc.repo != r) {
                continue;
            }
            let dir = loc
                .path
                .split_once('/')
                .map_or(".", |(head, _)| head)
                .to_owned();
            *counts.entry(dir).or_insert(0) += 1;
        }
        let dirs: Vec<Value> = counts
            .into_iter()
            .map(|(name, files)| json!({ "name": name, "files": files }))
            .collect();
        json!({ "top_level_dirs": dirs })
    }

    /// `tb_files`
    pub fn files(
        &self,
        repo: Option<&str>,
        prefix: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> Value {
        let snap = self.snapshot();
        let matched: Vec<&IndexedFile> = snap
            .files
            .values()
            .map(Arc::as_ref)
            .filter(|f| repo.is_none_or(|r| f.locator.repo == r))
            .filter(|f| prefix.is_none_or(|p| f.locator.path.starts_with(p)))
            .collect();
        let total = matched.len();
        let page: Vec<Value> = matched
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|f| {
                let root = snap
                    .members
                    .get(&f.locator.repo)
                    .map(|m| m.root.trim_end_matches('/'))
                    .unwrap_or("");
                let member_rel = snap
                    .member_paths_for(&f.locator.repo)
                    .note_rel_to_member_rel(&f.locator.path);
                let abs_path = if root.is_empty() {
                    member_rel
                } else {
                    format!("{root}/{member_rel}")
                };
                let stem = file_stem(&f.locator.path);
                json!({
                    "repo": f.locator.repo,
                    "path": abs_path,
                    "relative_path": f.locator.path,
                    "stem": stem,
                    "type": f.declared_type,
                    "description": f.description,
                    "sha256": f.sha256.to_hex(),
                    "hash": f.short_hash,
                })
            })
            .collect();
        let next_offset = if offset + page.len() < total {
            Some(offset + page.len())
        } else {
            None
        };
        json!({
            "files": page,
            "total": total,
            "offset": offset,
            "next_offset": next_offset,
        })
    }

    /// `tb_content`: exact disk read (or read-only Git-object historical read when `at_commit` is
    /// set) with SEM-04 (strict UTF-8), SEM-18 (symlink confinement), D02 exact SHA-256 +
    /// conditional `expected.sha256`, and `retention` metadata.
    pub fn content(&self, req: &ContentQuery) -> Result<ContentResult, AppError> {
        let (bytes, receipt, retention_obj) = match req.at_commit.as_deref() {
            None => {
                let (b, r) = self.store.read_exact(&req.locator)?;
                (b, r, json!({ "retained": false }))
            }
            Some(git_ref) => {
                let (b, r, commit_sha) = self.store.read_exact_at_git_ref(&req.locator, git_ref)?;
                (
                    b,
                    r,
                    json!({
                        "retained": true,
                        "source": "git_object",
                        "git_commit": commit_sha,
                    }),
                )
            }
        };
        let sha256_hex = receipt.sha256.to_hex();
        let short_hash = receipt.write_guard.to_hex();

        // SEM-04: refuse invalid UTF-8 explicitly; never serve lossy text.
        let text = std::str::from_utf8(&bytes).map_err(|_| {
            AppError::InvalidUtf8(format!("{}/{}", req.locator.repo, req.locator.path))
        })?;

        let total_chars = text.chars().count();
        if let Some(expected) = &req.expected_sha256 {
            let expected_norm = expected.strip_prefix("sha256:").unwrap_or(expected);
            if !expected_norm.eq_ignore_ascii_case(&sha256_hex) {
                let payload = json!({
                    "content": {
                        "repo": req.locator.repo,
                        "path": req.locator.path,
                        "sha256": sha256_hex,
                        "hash": short_hash,
                        "size_bytes": bytes.len(),
                        "total_chars": total_chars,
                        "offset_chars": req.offset_chars,
                        "truncated": true,
                        "text": Value::Null,
                        "revision": {
                            "status": "stale",
                            "expected_sha256": expected_norm,
                            "actual_sha256": sha256_hex,
                        },
                        "retention": retention_obj,
                    }
                });
                return Ok(ContentResult {
                    sha256: sha256_hex,
                    hash: short_hash,
                    truncated: true,
                    payload,
                });
            }
        }

        let sliced: String = match req.max_chars {
            Some(max) => text.chars().skip(req.offset_chars).take(max).collect(),
            None => text.chars().skip(req.offset_chars).collect(),
        };
        let sliced_chars = sliced.chars().count();
        let truncated = req.offset_chars > 0 || (req.offset_chars + sliced_chars < total_chars);

        let mut content_obj = serde_json::Map::new();
        content_obj.insert("repo".into(), json!(req.locator.repo));
        content_obj.insert("path".into(), json!(req.locator.path));
        content_obj.insert("sha256".into(), json!(sha256_hex));
        content_obj.insert("hash".into(), json!(short_hash));
        content_obj.insert("size_bytes".into(), json!(bytes.len()));
        content_obj.insert("total_chars".into(), json!(total_chars));
        content_obj.insert("offset_chars".into(), json!(req.offset_chars));
        content_obj.insert("truncated".into(), json!(truncated));
        content_obj.insert("text".into(), json!(sliced));
        if req.expected_sha256.is_some() {
            content_obj.insert(
                "revision".into(),
                json!({ "status": "match", "actual_sha256": sha256_hex }),
            );
        }
        content_obj.insert("retention".into(), retention_obj);

        Ok(ContentResult {
            sha256: sha256_hex,
            hash: short_hash,
            truncated,
            payload: json!({ "content": Value::Object(content_obj) }),
        })
    }

    /// `tb_frontmatter`
    pub fn frontmatter(&self, locator: &Locator) -> Result<Value, AppError> {
        let snap = self.snapshot();
        let file = snap
            .files
            .get(locator)
            .ok_or_else(|| AppError::NotFound(format!("{}/{}", locator.repo, locator.path)))?;
        let fields = file
            .doc
            .frontmatter
            .as_ref()
            .map(fm_map_to_json)
            .unwrap_or_else(|| json!({}));
        Ok(json!({
            "frontmatter": {
                "repo": locator.repo,
                "path": locator.path,
                "type": file.declared_type,
                "fields": fields,
                "error": file.doc.frontmatter_error,
            }
        }))
    }

    /// `tb_anchors`
    pub fn anchors(&self, locator: &Locator) -> Result<Value, AppError> {
        let snap = self.snapshot();
        let file = snap
            .files
            .get(locator)
            .ok_or_else(|| AppError::NotFound(format!("{}/{}", locator.repo, locator.path)))?;
        Ok(json!({ "anchors": file.doc.anchors }))
    }

    /// `tb_block_ids`
    pub fn block_ids(&self, locator: &Locator) -> Result<Value, AppError> {
        let snap = self.snapshot();
        let file = snap
            .files
            .get(locator)
            .ok_or_else(|| AppError::NotFound(format!("{}/{}", locator.repo, locator.path)))?;
        let ids: Vec<Value> = file
            .doc
            .anchors
            .iter()
            .filter_map(|a| match a {
                Anchor::Block {
                    id,
                    line,
                    byte_start,
                    ..
                } => Some(json!({ "id": id, "line": line, "byte_start": byte_start })),
                Anchor::Heading { .. } => None,
            })
            .collect();
        Ok(json!({ "block_ids": ids }))
    }

    /// `tb_semantic_tokens`
    pub fn semantic_tokens(&self, locator: &Locator) -> Result<Value, AppError> {
        let snap = self.snapshot();
        let file = snap
            .files
            .get(locator)
            .ok_or_else(|| AppError::NotFound(format!("{}/{}", locator.repo, locator.path)))?;
        let tokens: Vec<Value> = file
            .doc
            .wikilinks
            .iter()
            .map(|w| {
                json!({
                    "kind": "wikilink",
                    "edge_kind": w.kind,
                    "target": w.target,
                    "repo": w.repo,
                    "anchor": w.anchor,
                    "byte_start": w.byte_start,
                    "byte_end": w.byte_end,
                })
            })
            .collect();
        Ok(json!({ "semantic_tokens": tokens }))
    }

    /// `tb_types`
    pub fn types(&self, repo: Option<&str>) -> Value {
        let snap = self.snapshot();
        let types: Vec<Value> = snap
            .registry
            .iter()
            .filter(|t| repo.is_none_or(|r| t.repo == r))
            .map(|t| {
                json!({
                    "repo": t.repo,
                    "name": t.name,
                    "abstract": t.is_abstract,
                    "sealed": t.sealed,
                    "meta": t.meta,
                    "extends": t.extends.as_ref().map(|(n, r)| match r {
                        Some(rr) => format!("{n}::{rr}"),
                        None => n.clone(),
                    }),
                    "field_count": t.fields.len(),
                })
            })
            .collect();
        json!({ "types": types })
    }

    /// Helper resolving a type definition under optional Rule #18 `scope_repo` confinement.
    fn resolve_type_scoped<'a>(
        snap: &'a VaultSnapshot,
        repo: &str,
        type_ref: &str,
        scope_repo: Option<&str>,
    ) -> Result<&'a tb_schema::TypeDef, AppError> {
        if let Some(allowed) = scope_repo {
            if repo != allowed {
                return Err(AppError::InvalidArguments(format!(
                    "policy/revoked: access to repository '{repo}' is restricted to '{allowed}'"
                )));
            }
            if let Some((_, explicit_repo)) = type_ref.split_once("::")
                && explicit_repo.trim() != allowed
            {
                let qual = explicit_repo.trim();
                return Err(AppError::InvalidArguments(format!(
                    "policy/revoked: type reference '{type_ref}' targets repository '{qual}' outside scope '{allowed}'"
                )));
            }
        }
        let def = snap
            .registry
            .resolve(repo, type_ref)
            .ok_or_else(|| AppError::NotFound(format!("type '{type_ref}' in '{repo}'")))?;
        if let Some(allowed) = scope_repo
            && def.repo != allowed
        {
            return Err(AppError::NotFound(format!("type '{type_ref}' in '{repo}'")));
        }
        Ok(def)
    }

    /// `tb_type`
    pub fn type_def(&self, repo: &str, name: &str) -> Result<Value, AppError> {
        self.type_def_scoped(repo, name, None)
    }

    /// `tb_type` with optional Rule #18 `scope_repo` confinement.
    pub fn type_def_scoped(
        &self,
        repo: &str,
        name: &str,
        scope_repo: Option<&str>,
    ) -> Result<Value, AppError> {
        let snap = self.snapshot();
        let def = Self::resolve_type_scoped(&snap, repo, name, scope_repo)?;
        let effective = snap
            .registry
            .effective_fields_scoped(&def.repo, &def.name, scope_repo)
            .unwrap_or_else(|_| def.fields.clone());
        Ok(json!({
            "type": {
                "repo": def.repo,
                "name": def.name,
                "abstract": def.is_abstract,
                "sealed": def.sealed,
                "meta": def.meta,
                "location": def.location,
                "body": def.body,
                "extends": def.extends,
                "fields": effective,
            }
        }))
    }

    /// `tb_type_tree`
    pub fn type_tree(&self, repo: Option<&str>) -> Value {
        self.type_tree_scoped(repo, None)
    }

    /// `tb_type_tree` with optional Rule #18 `scope_repo` confinement.
    pub fn type_tree_scoped(&self, repo: Option<&str>, scope_repo: Option<&str>) -> Value {
        if let (Some(r), Some(allowed)) = (repo, scope_repo)
            && r != allowed
        {
            return json!({ "type_tree": [] });
        }
        let effective_repo = scope_repo.or(repo);
        let snap = self.snapshot();
        let nodes: Vec<Value> = snap
            .registry
            .iter()
            .filter(|t| effective_repo.is_none_or(|r| t.repo == r))
            .map(|t| {
                let children: Vec<String> = snap
                    .registry
                    .subtypes_of(&t.repo, &t.name)
                    .into_iter()
                    .filter(|c| scope_repo.is_none_or(|allowed| c.repo == allowed))
                    .map(|c| c.name.clone())
                    .collect();
                json!({
                    "repo": t.repo,
                    "name": t.name,
                    "parent": t.extends.as_ref().map(|(n, _)| n),
                    "children": children,
                })
            })
            .collect();
        json!({ "type_tree": nodes })
    }

    /// `tb_subtypes`
    pub fn subtypes(&self, repo: &str, name: &str) -> Value {
        self.subtypes_scoped(repo, name, None)
            .unwrap_or_else(|_| json!({ "subtypes": [] }))
    }

    /// `tb_subtypes` with optional Rule #18 `scope_repo` confinement.
    pub fn subtypes_scoped(
        &self,
        repo: &str,
        name: &str,
        scope_repo: Option<&str>,
    ) -> Result<Value, AppError> {
        let (base_name, explicit_repo) = match name.split_once("::") {
            Some((n, r)) => (n.trim(), Some(r.trim())),
            None => (name.trim(), None),
        };
        if let Some(allowed) = scope_repo {
            if repo != allowed {
                return Err(AppError::InvalidArguments(format!(
                    "policy/revoked: access to repository '{repo}' is restricted to '{allowed}'"
                )));
            }
            if let Some(qual) = explicit_repo
                && qual != allowed
            {
                return Err(AppError::InvalidArguments(format!(
                    "policy/revoked: type reference '{name}' targets repository '{qual}' outside scope '{allowed}'"
                )));
            }
        }
        let snap = self.snapshot();
        let target_repo = explicit_repo.unwrap_or(repo);
        let subs: Vec<Value> = snap
            .registry
            .subtypes_of(target_repo, base_name)
            .into_iter()
            .filter(|t| scope_repo.is_none_or(|allowed| t.repo == allowed))
            .map(|t| json!({ "repo": t.repo, "name": t.name }))
            .collect();
        Ok(json!({ "subtypes": subs }))
    }

    /// `tb_typed` / `tb_instances`
    pub fn instances(&self, repo: Option<&str>, limit: usize, offset: usize) -> Value {
        let snap = self.snapshot();
        let matched: Vec<&IndexedFile> = snap
            .files
            .values()
            .map(Arc::as_ref)
            .filter(|f| f.declared_type.is_some())
            .filter(|f| repo.is_none_or(|r| f.locator.repo == r))
            .collect();
        let total = matched.len();
        let page: Vec<Value> = matched
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|f| {
                json!({
                    "repo": f.locator.repo,
                    "path": f.locator.path,
                    "type": f.declared_type,
                    "description": f.description,
                })
            })
            .collect();
        let next_offset = (offset + page.len() < total).then_some(offset + page.len());
        json!({
            "instances": page,
            "total": total,
            "offset": offset,
            "next_offset": next_offset,
        })
    }

    /// `tb_instances_of`
    pub fn instances_of(
        &self,
        repo: Option<&str>,
        type_name: &str,
        limit: usize,
        offset: usize,
    ) -> Value {
        self.instances_of_scoped(repo, type_name, false, limit, offset, None)
    }

    /// `tb_instances_of` with normalized qualified type resolution (`finding.open::tb-govern`),
    /// optional subtype matching, and strict Rule #18 `scope_repo` isolation.
    pub fn instances_of_scoped(
        &self,
        repo: Option<&str>,
        type_name: &str,
        include_subtypes: bool,
        limit: usize,
        offset: usize,
        scope_repo: Option<&str>,
    ) -> Value {
        if let (Some(r), Some(allowed)) = (repo, scope_repo)
            && r != allowed
        {
            return json!({
                "instances_of": [],
                "total": 0,
                "offset": offset,
                "next_offset": Value::Null,
            });
        }
        let (q_name, q_explicit_repo) = match type_name.split_once("::") {
            Some((n, r)) => (n.trim(), Some(r.trim())),
            None => (type_name.trim(), None),
        };
        if let (Some(allowed), Some(qr)) = (scope_repo, q_explicit_repo)
            && qr != allowed
        {
            return json!({
                "instances_of": [],
                "total": 0,
                "offset": offset,
                "next_offset": Value::Null,
            });
        }

        let effective_repo = scope_repo.or(repo);
        let snap = self.snapshot();
        let matched: Vec<&IndexedFile> = snap
            .files
            .values()
            .map(Arc::as_ref)
            .filter(|f| effective_repo.is_none_or(|r| f.locator.repo == r))
            .filter(|f| {
                let Some(raw_decl) = f.declared_type.as_deref() else {
                    return false;
                };
                if raw_decl == type_name {
                    return true;
                }
                let f_def = snap
                    .registry
                    .resolve(&f.locator.repo, raw_decl)
                    .filter(|d| scope_repo.is_none_or(|allowed| d.repo == allowed));
                let q_def = snap
                    .registry
                    .resolve(&f.locator.repo, type_name)
                    .or_else(|| {
                        if scope_repo.is_none() {
                            q_explicit_repo.and_then(|qr| snap.registry.resolve(qr, q_name))
                        } else {
                            None
                        }
                    })
                    .filter(|d| scope_repo.is_none_or(|allowed| d.repo == allowed));

                if let (Some(fd), Some(qd)) = (f_def, q_def) {
                    if fd.repo == qd.repo && fd.name == qd.name {
                        return true;
                    }
                    if include_subtypes {
                        let mut visited = BTreeSet::new();
                        let mut cur = fd;
                        while visited.insert((cur.repo.clone(), cur.name.clone())) {
                            let Some((ref p_name, ref p_repo)) = cur.extends else {
                                break;
                            };
                            let parent_ref = match p_repo {
                                Some(r) => format!("{p_name}::{r}"),
                                None => p_name.clone(),
                            };
                            let Some(parent) = snap.registry.resolve(&cur.repo, &parent_ref) else {
                                break;
                            };
                            if let Some(allowed) = scope_repo
                                && parent.repo != allowed
                            {
                                break;
                            }
                            if parent.repo == qd.repo && parent.name == qd.name {
                                return true;
                            }
                            cur = parent;
                        }
                    }
                    return false;
                }

                // Fallback for unregistered types: normalize `name::repo` when repo matches.
                let (d_name, d_repo) = match raw_decl.split_once("::") {
                    Some((n, r)) => (n, Some(r)),
                    None => (raw_decl, None),
                };
                if d_name != q_name {
                    return false;
                }
                match (q_explicit_repo, d_repo) {
                    (Some(qr), Some(dr)) => qr == dr,
                    (Some(qr), None) => qr == f.locator.repo,
                    (None, Some(dr)) => scope_repo.is_none_or(|allowed| dr == allowed),
                    (None, None) => true,
                }
            })
            .collect();
        let total = matched.len();
        let page: Vec<Value> = matched
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|f| {
                json!({
                    "repo": f.locator.repo,
                    "path": f.locator.path,
                    "type": f.declared_type,
                    "description": f.description,
                })
            })
            .collect();
        let next_offset = (offset + page.len() < total).then_some(offset + page.len());
        json!({
            "instances_of": page,
            "total": total,
            "offset": offset,
            "next_offset": next_offset,
        })
    }

    /// `tb_candidates`: untyped notes whose frontmatter satisfies all required fields of `type_name`.
    pub fn candidates(
        &self,
        repo: &str,
        type_name: &str,
        limit: usize,
        offset: usize,
    ) -> Result<Value, AppError> {
        self.candidates_scoped(repo, type_name, limit, offset, None)
    }

    /// `tb_candidates` with optional Rule #18 `scope_repo` confinement.
    pub fn candidates_scoped(
        &self,
        repo: &str,
        type_name: &str,
        limit: usize,
        offset: usize,
        scope_repo: Option<&str>,
    ) -> Result<Value, AppError> {
        let snap = self.snapshot();
        let def = Self::resolve_type_scoped(&snap, repo, type_name, scope_repo)?;
        let fields = snap
            .registry
            .effective_fields_scoped(&def.repo, &def.name, scope_repo)
            .map_err(AppError::InvalidArguments)?;

        let matched: Vec<&IndexedFile> = snap
            .files
            .values()
            .map(Arc::as_ref)
            .filter(|f| f.locator.repo == repo && f.declared_type.is_none())
            .filter(|f| {
                let Some(fm) = &f.doc.frontmatter else {
                    return fields.values().all(|spec| spec.optional);
                };
                fields.iter().all(|(k, spec)| match fm.get(k) {
                    None | Some(FrontmatterValue::Null) => spec.optional,
                    Some(v) => snap
                        .registry
                        .validate_field_value_scoped(&def.repo, &spec.expr, v, scope_repo)
                        .is_ok(),
                })
            })
            .collect();
        let total = matched.len();
        let page: Vec<Value> = matched
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|f| json!({ "repo": f.locator.repo, "path": f.locator.path }))
            .collect();
        let next_offset = (offset + page.len() < total).then_some(offset + page.len());
        Ok(json!({
            "candidates": page,
            "total": total,
            "offset": offset,
            "next_offset": next_offset,
        }))
    }

    /// `tb_validate_value`
    pub fn validate_value(
        &self,
        repo: &str,
        type_name: &str,
        field: &str,
        value: &Value,
    ) -> Result<Value, AppError> {
        self.validate_value_scoped(repo, type_name, field, value, None)
    }

    /// `tb_validate_value` with optional Rule #18 `scope_repo` confinement.
    pub fn validate_value_scoped(
        &self,
        repo: &str,
        type_name: &str,
        field: &str,
        value: &Value,
        scope_repo: Option<&str>,
    ) -> Result<Value, AppError> {
        let snap = self.snapshot();
        let def = Self::resolve_type_scoped(&snap, repo, type_name, scope_repo)?;
        let fields = snap
            .registry
            .effective_fields_scoped(&def.repo, &def.name, scope_repo)
            .map_err(AppError::InvalidArguments)?;
        let spec = fields
            .get(field)
            .ok_or_else(|| AppError::NotFound(format!("field '{field}' on type '{type_name}'")))?;
        let fm_val = json_to_fm_value(value);
        match snap
            .registry
            .validate_field_value_scoped(&def.repo, &spec.expr, &fm_val, scope_repo)
        {
            Ok(()) => Ok(json!({ "validate_value": { "valid": true, "error": Value::Null } })),
            Err(err) => Ok(json!({ "validate_value": { "valid": false, "error": err } })),
        }
    }

    /// `tb_diagnostics`
    pub fn diagnostics(
        &self,
        repo: Option<&str>,
        path: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> Value {
        self.diagnostics_filtered(repo, path, None, limit, offset)
            .expect("unfiltered diagnostics cannot fail severity validation")
    }

    /// `tb_diagnostics` with optional `severity` filter (`error` | `warning` | `drift` | `info`,
    /// case-insensitive trim; fails closed with `AppError::InvalidArguments` on unknown values).
    pub fn diagnostics_filtered(
        &self,
        repo: Option<&str>,
        path: Option<&str>,
        severity: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> Result<Value, AppError> {
        let sev_filter = match severity {
            None => None,
            Some(raw) => match raw.trim().to_ascii_lowercase().as_str() {
                "error" => Some(tb_schema::Severity::Error),
                "warning" => Some(tb_schema::Severity::Warning),
                "drift" | "info" => Some(tb_schema::Severity::Drift),
                other => {
                    return Err(AppError::InvalidArguments(format!(
                        "invalid severity '{other}' (expected 'error', 'warning', 'drift', or 'info')"
                    )));
                }
            },
        };
        let snap = self.snapshot();
        let matched: Vec<&Diagnostic> = snap
            .diagnostics
            .iter()
            .filter(|d| repo.is_none_or(|r| d.repo == r))
            .filter(|d| path.is_none_or(|p| d.path == p))
            .filter(|d| sev_filter.is_none_or(|s| d.severity == s))
            .collect();
        let total = matched.len();
        let page: Vec<&Diagnostic> = matched.into_iter().skip(offset).take(limit).collect();
        let next_offset = (offset + page.len() < total).then_some(offset + page.len());
        Ok(json!({
            "diagnostics": page,
            "total": total,
            "offset": offset,
            "next_offset": next_offset,
        }))
    }

    /// `tb_search` (BM25 + proximity + rare-IDF escape + type-aware freshness + enrichment + excerpts)
    pub fn search(
        &self,
        query: &str,
        repo: Option<&str>,
        exact: bool,
        min_should_match: Option<usize>,
        limit: usize,
        offset: usize,
    ) -> Value {
        self.search_with_options(
            query,
            repo,
            exact,
            min_should_match,
            None,
            false,
            limit,
            offset,
        )
        .expect("default search options without as_of cannot fail validation")
    }

    /// `tb_search` with explicit `as_of` (`YYYY-MM-DD`) and `ignore_freshness` controls.
    #[allow(clippy::too_many_arguments)]
    pub fn search_with_options(
        &self,
        query: &str,
        repo: Option<&str>,
        exact: bool,
        min_should_match: Option<usize>,
        as_of: Option<&str>,
        ignore_freshness: bool,
        limit: usize,
        offset: usize,
    ) -> Result<Value, AppError> {
        self.search_with_fpa_options(
            query,
            repo,
            exact,
            min_should_match,
            as_of,
            ignore_freshness,
            crate::FpaOptions::default(),
            limit,
            offset,
        )
    }

    /// `tb_search` with explicit `as_of`, `ignore_freshness`, and FPA serving admission controls
    /// (`ADR-0015` / `spec/04` C1-FPA).
    ///
    /// `exact: true` (`SEM-09`) and `fpa.include_historical == true` bypass FPA exclusion and
    /// `family:` deduplication so literal audits and historical queries remain exact.
    #[allow(clippy::too_many_arguments)]
    pub fn search_with_fpa_options(
        &self,
        query: &str,
        repo: Option<&str>,
        exact: bool,
        min_should_match: Option<usize>,
        as_of: Option<&str>,
        ignore_freshness: bool,
        fpa: crate::FpaOptions,
        limit: usize,
        offset: usize,
    ) -> Result<Value, AppError> {
        let ref_days = match as_of {
            Some(raw) => Some(parse_iso_date_exact(raw).ok_or_else(|| {
                AppError::InvalidArguments(format!(
                    "invalid 'as_of' date '{raw}' (expected strict YYYY-MM-DD)"
                ))
            })?),
            None => std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()
                .map(|d| (d.as_secs() / 86_400) as i64),
        };
        let snap = self.snapshot();
        let profile = query_channel_profile(query, true);
        let (not_yet_known_locs, active_as_of_locs) = if !exact && as_of.is_some() {
            let scoped_claims = crate::extract_claims_scoped(&snap, repo);
            crate::fpa::compute_as_of_sets(&scoped_claims, as_of)
        } else {
            (BTreeSet::new(), BTreeSet::new())
        };
        let all_hits = snap.search.query_with_options(
            query,
            exact,
            min_should_match,
            repo,
            ref_days,
            !ignore_freshness,
            usize::MAX,
        );
        let pre_hits = filter_search_hits_pre_rerank(
            &snap,
            all_hits,
            exact,
            (fpa, &not_yet_known_locs, &active_as_of_locs),
        );
        // Optional hybrid static-embedding reranker & first-stage semantic recall (U14): strictly
        // bypassed for `exact = true` (SEM-09), `QueryClass::Locator` (Rule #26/#33 exact-path
        // priority), and when unconfigured (single-lock fast exit preserving bit-exact BM25 parity).
        #[cfg(feature = "hybrid-rerank")]
        let pre_hits = if !exact && profile.class != tb_search::QueryClass::Locator {
            self.try_hybrid_rerank_hits_on_snapshot(
                &snap,
                query,
                &pre_hits,
                repo,
                ref_days,
                !ignore_freshness,
            )
            .unwrap_or(pre_hits)
        } else {
            pre_hits
        };
        let (all_hits, collapsed_family_count) = apply_fpa_to_search_hits(
            &snap,
            pre_hits,
            exact,
            (fpa, &not_yet_known_locs, &active_as_of_locs),
        );
        let total = all_hits.len();
        let terms = collect_search_excerpt_terms(
            &snap,
            query,
            (exact, min_should_match.is_none()),
            profile.class,
        );
        let matches = render_search_matches(&snap, all_hits, &terms, (offset, limit));
        let next_offset = (offset + matches.len() < total).then_some(offset + matches.len());
        let mut search_obj = serde_json::Map::new();
        search_obj.insert("query".into(), json!(query));
        search_obj.insert("query_class".into(), json!(profile.class));
        search_obj.insert("alpha".into(), json!(profile.alpha));
        search_obj.insert("exact".into(), json!(exact));
        search_obj.insert("as_of".into(), json!(as_of));
        search_obj.insert("ignore_freshness".into(), json!(ignore_freshness));
        search_obj.insert("include_historical".into(), json!(fpa.include_historical));
        search_obj.insert("exclude_proposed".into(), json!(fpa.exclude_proposed));
        if collapsed_family_count > 0 {
            search_obj.insert(
                "collapsed_family_count".into(),
                json!(collapsed_family_count),
            );
        }
        search_obj.insert("matches".into(), json!(matches));
        Ok(json!({
            "search": Value::Object(search_obj),
            "total": total,
            "offset": offset,
            "next_offset": next_offset,
        }))
    }

    /// `tb_grep` (SEM-09: strictly literal substring search, never BM25 conjunction)
    pub fn grep(
        &self,
        query: &str,
        repo: Option<&str>,
        case_sensitive: bool,
        limit: usize,
        offset: usize,
    ) -> Value {
        let snap = self.snapshot();
        let mut all_matches = Vec::new();
        for file in snap.files.values() {
            if repo.is_some_and(|r| file.locator.repo != r) {
                continue;
            }
            let lines = grep_text(&file.raw_text, query, case_sensitive);
            if !lines.is_empty() {
                all_matches.push(json!({
                    "repo": file.locator.repo,
                    "path": file.locator.path,
                    "line": lines[0].line,
                    "column": lines[0].column,
                    "snippet": lines[0].snippet,
                    "match_count": lines.len(),
                }));
            }
        }
        let total = all_matches.len();
        let page: Vec<Value> = all_matches.into_iter().skip(offset).take(limit).collect();
        let next_offset = (offset + page.len() < total).then_some(offset + page.len());
        json!({
            "grep": {
                "query": query,
                "matches": page,
            },
            "total": total,
            "offset": offset,
            "next_offset": next_offset,
        })
    }

    /// `tb_references` (optionally confined to `scope_repo` under Rule #18 repo restrictions).
    pub fn references(&self, locator: &Locator) -> Result<Value, AppError> {
        self.references_scoped(locator, None)
    }

    pub fn references_scoped(
        &self,
        locator: &Locator,
        scope_repo: Option<&str>,
    ) -> Result<Value, AppError> {
        let snap = self.snapshot();
        let id = snap
            .graph
            .node_id(locator)
            .ok_or_else(|| AppError::NotFound(format!("{}/{}", locator.repo, locator.path)))?;
        let (out_ids, out_kinds) = snap.graph.out_neighbors(id);
        let (in_ids, in_kinds) = snap.graph.in_neighbors(id);
        let outgoing: Vec<Value> = out_ids
            .iter()
            .zip(out_kinds.iter())
            .filter_map(|(&nid, &kind)| {
                let l = snap.graph.locator(nid)?;
                if scope_repo.is_some_and(|r| l.repo != r) {
                    return None;
                }
                Some(json!({ "repo": l.repo, "path": l.path, "kind": kind }))
            })
            .collect();
        let incoming: Vec<Value> = in_ids
            .iter()
            .zip(in_kinds.iter())
            .filter_map(|(&nid, &kind)| {
                let l = snap.graph.locator(nid)?;
                if scope_repo.is_some_and(|r| l.repo != r) {
                    return None;
                }
                Some(json!({ "repo": l.repo, "path": l.path, "kind": kind }))
            })
            .collect();
        Ok(json!({
            "references": {
                "repo": locator.repo,
                "path": locator.path,
                "incoming": incoming,
                "outgoing": outgoing,
            }
        }))
    }

    /// `tb_follow` (optionally confined to `scope_repo` under Rule #18 repo restrictions).
    pub fn follow(&self, from_repo: &str, target: &str) -> Value {
        self.follow_scoped(from_repo, target, None)
    }

    pub fn follow_scoped(&self, from_repo: &str, target: &str, scope_repo: Option<&str>) -> Value {
        let snap = self.snapshot();
        let (base, explicit_repo) = match target.split_once("::") {
            Some((t, r)) => (t.trim(), Some(r.trim())),
            None => (target, None),
        };
        let (base_target, anchor) = match base.split_once('#') {
            Some((t, a)) => (t, Some(a)),
            None => (base, None),
        };
        // Rule #18: never probe revoked/out-of-scope repos as an existence oracle.
        if let (Some(allowed), Some(target_repo)) = (scope_repo, explicit_repo)
            && target_repo != allowed
        {
            return json!({
                "follow": {
                    "status": "unresolved",
                    "target": target,
                }
            });
        }
        match snap.resolve_link(from_repo, base_target, explicit_repo) {
            LinkResolution::Resolved(loc) if scope_repo.is_none_or(|r| loc.repo == r) => json!({
                "follow": {
                    "status": "resolved",
                    "repo": loc.repo,
                    "path": loc.path,
                    "anchor": anchor,
                }
            }),
            LinkResolution::Ambiguous(candidates) => {
                let filtered: Vec<Locator> = candidates
                    .into_iter()
                    .filter(|c| scope_repo.is_none_or(|r| c.repo == r))
                    .collect();
                match filtered.len() {
                    0 => json!({ "follow": { "status": "unresolved", "target": target } }),
                    1 => json!({
                        "follow": {
                            "status": "resolved",
                            "repo": filtered[0].repo,
                            "path": filtered[0].path,
                            "anchor": anchor,
                        }
                    }),
                    _ => json!({
                        "follow": {
                            "status": "ambiguous",
                            "candidates": filtered,
                        }
                    }),
                }
            }
            _ => json!({
                "follow": {
                    "status": "unresolved",
                    "target": target,
                }
            }),
        }
    }

    /// `tb_resolved` (optionally confined to `scope_repo` under Rule #18 repo restrictions).
    pub fn resolved(&self, locator: &Locator) -> Result<Value, AppError> {
        self.resolved_scoped(locator, None)
    }

    pub fn resolved_scoped(
        &self,
        locator: &Locator,
        scope_repo: Option<&str>,
    ) -> Result<Value, AppError> {
        let snap = self.snapshot();
        let file = snap
            .files
            .get(locator)
            .ok_or_else(|| AppError::NotFound(format!("{}/{}", locator.repo, locator.path)))?;
        let links: Vec<Value> = file
            .doc
            .wikilinks
            .iter()
            .map(|w| {
                if let (Some(allowed), Some(target_repo)) = (scope_repo, w.repo.as_deref())
                    && target_repo != allowed
                {
                    return json!({
                        "target": w.target,
                        "status": "unresolved",
                        "kind": w.kind,
                    });
                }
                let resolution = snap.resolve_link(&locator.repo, &w.target, w.repo.as_deref());
                match resolution {
                    LinkResolution::Resolved(t) if scope_repo.is_none_or(|r| t.repo == r) => {
                        json!({
                            "target": w.target,
                            "status": "resolved",
                            "resolved_repo": t.repo,
                            "resolved_path": t.path,
                            "kind": w.kind,
                        })
                    }
                    LinkResolution::Ambiguous(c) => {
                        let filtered: Vec<Locator> = c
                            .into_iter()
                            .filter(|loc| scope_repo.is_none_or(|r| loc.repo == r))
                            .collect();
                        match filtered.len() {
                            0 => json!({
                                "target": w.target,
                                "status": "unresolved",
                                "kind": w.kind,
                            }),
                            1 => json!({
                                "target": w.target,
                                "status": "resolved",
                                "resolved_repo": filtered[0].repo,
                                "resolved_path": filtered[0].path,
                                "kind": w.kind,
                            }),
                            _ => json!({
                                "target": w.target,
                                "status": "ambiguous",
                                "candidates": filtered,
                                "kind": w.kind,
                            }),
                        }
                    }
                    _ => json!({
                        "target": w.target,
                        "status": "unresolved",
                        "kind": w.kind,
                    }),
                }
            })
            .collect();
        Ok(json!({ "resolved": links }))
    }

    /// `tb_children` (optionally confined to `scope_repo` under Rule #18 repo restrictions).
    pub fn children(&self, locator: &Locator) -> Result<Value, AppError> {
        self.children_scoped(locator, None)
    }

    pub fn children_scoped(
        &self,
        locator: &Locator,
        scope_repo: Option<&str>,
    ) -> Result<Value, AppError> {
        let snap = self.snapshot();
        let id = snap
            .graph
            .node_id(locator)
            .ok_or_else(|| AppError::NotFound(format!("{}/{}", locator.repo, locator.path)))?;
        let (out_ids, out_kinds) = snap.graph.out_neighbors(id);
        let children: Vec<Value> = out_ids
            .iter()
            .zip(out_kinds.iter())
            .filter_map(|(&nid, &kind)| {
                let l = snap.graph.locator(nid)?;
                if scope_repo.is_some_and(|r| l.repo != r) {
                    return None;
                }
                Some(json!({ "repo": l.repo, "path": l.path, "kind": kind }))
            })
            .collect();
        Ok(json!({ "children": children }))
    }

    /// `tb_imports`
    pub fn imports(&self, repo: Option<&str>) -> Value {
        let snap = self.snapshot();
        let deps: BTreeMap<String, Vec<String>> = snap
            .members
            .keys()
            .filter(|r| repo.is_none_or(|wanted| r.as_str() == wanted))
            .map(|r| (r.clone(), snap.registry.deps_of(r)))
            .collect();
        json!({ "imports": deps })
    }

    /// `tb_hubs`
    pub fn hubs(&self, limit: usize) -> Value {
        let snap = self.snapshot();
        let rows = snap.graph.hubs(limit);
        json!({ "hubs": rows })
    }

    /// `tb_graph_health`
    pub fn graph_health(&self, repo: Option<&str>) -> Value {
        let snap = self.snapshot();
        let shape = snap.graph.shape();
        let health = snap.graph.health();
        let desc = ingest::audit_descriptions(&snap, repo, 0).summary;
        json!({
            "graph_health": {
                "repo": repo,
                "scope": "workspace",
                "shape": shape,
                "health": health,
                "descriptions": desc,
            }
        })
    }

    /// `tb_neighborhood` (optionally confined strictly to `scope_repo` without traversing
    /// revoked cross-repo bridges, Rule #18).
    pub fn neighborhood(
        &self,
        locator: &Locator,
        depth: u8,
        limit: usize,
    ) -> Result<Value, AppError> {
        self.neighborhood_scoped(locator, depth, limit, None)
    }

    pub fn neighborhood_scoped(
        &self,
        locator: &Locator,
        depth: u8,
        limit: usize,
        scope_repo: Option<&str>,
    ) -> Result<Value, AppError> {
        let snap = self.snapshot();
        let Some(allowed) = scope_repo else {
            let sub = snap
                .graph
                .neighborhood(locator, depth as usize, Direction::Both, limit)
                .ok_or_else(|| AppError::NotFound(format!("{}/{}", locator.repo, locator.path)))?;
            return Ok(json!({ "neighborhood": sub }));
        };
        if locator.repo != allowed {
            return Err(AppError::NotFound(format!(
                "{}/{}",
                locator.repo, locator.path
            )));
        }
        let start = snap
            .graph
            .node_id(locator)
            .ok_or_else(|| AppError::NotFound(format!("{}/{}", locator.repo, locator.path)))?;
        let max_depth = depth as usize;
        let max_nodes = limit.max(1);
        let mut visited: HashSet<tb_contracts::NodeId> = HashSet::new();
        let mut queue: std::collections::VecDeque<(tb_contracts::NodeId, usize)> =
            std::collections::VecDeque::new();
        let mut nodes: Vec<Locator> = Vec::new();
        visited.insert(start);
        queue.push_back((start, 0));
        while let Some((u, d)) = queue.pop_front() {
            if let Some(loc) = snap.graph.locator(u) {
                nodes.push(loc.clone());
            }
            if nodes.len() >= max_nodes || d >= max_depth {
                continue;
            }
            let (out_ids, _) = snap.graph.out_neighbors(u);
            let (in_ids, _) = snap.graph.in_neighbors(u);
            for &v in out_ids.iter().chain(in_ids.iter()) {
                if snap.graph.locator(v).is_some_and(|l| l.repo == allowed) && visited.insert(v) {
                    queue.push_back((v, d + 1));
                    if visited.len() >= max_nodes {
                        break;
                    }
                }
            }
        }
        let mut edges: Vec<Value> = Vec::new();
        let mut seen_edges: HashSet<(tb_contracts::NodeId, tb_contracts::NodeId)> = HashSet::new();
        for &u in &visited {
            let Some(from_loc) = snap.graph.locator(u) else {
                continue;
            };
            let (out_ids, out_kinds) = snap.graph.out_neighbors(u);
            for (&v, &kind) in out_ids.iter().zip(out_kinds.iter()) {
                if visited.contains(&v)
                    && seen_edges.insert((u, v))
                    && let Some(to_loc) = snap.graph.locator(v)
                {
                    edges.push(json!({ "from": from_loc, "to": to_loc, "kind": kind }));
                }
            }
        }
        Ok(json!({
            "neighborhood": {
                "center": locator,
                "depth": max_depth,
                "nodes": nodes,
                "edges": edges,
                "truncated": nodes.len() >= max_nodes,
            }
        }))
    }

    /// `tb_mutation_outcome`
    pub fn mutation_outcome(&self, request_id: &str) -> Result<Value, AppError> {
        let obs = self.outcomes.observe(request_id)?;
        Ok(json!({ "mutation_outcome": obs }))
    }
}

pub(crate) fn fm_map_to_json(map: &BTreeMap<String, FrontmatterValue>) -> Value {
    let mut obj = serde_json::Map::new();
    for (k, v) in map {
        obj.insert(k.clone(), fm_val_to_json(v));
    }
    Value::Object(obj)
}

pub(crate) fn fm_val_to_json(v: &FrontmatterValue) -> Value {
    match v {
        FrontmatterValue::Null => Value::Null,
        FrontmatterValue::Bool(b) => json!(b),
        FrontmatterValue::Int(i) => json!(i),
        FrontmatterValue::Float(f) => json!(f),
        FrontmatterValue::String(s) => json!(s),
        FrontmatterValue::Seq(items) => Value::Array(items.iter().map(fm_val_to_json).collect()),
        FrontmatterValue::Map(m) => fm_map_to_json(m),
    }
}

pub(crate) fn json_to_fm_value(v: &Value) -> FrontmatterValue {
    match v {
        Value::Null => FrontmatterValue::Null,
        Value::Bool(b) => FrontmatterValue::Bool(*b),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                FrontmatterValue::Int(i)
            } else {
                FrontmatterValue::Float(n.as_f64().unwrap_or(0.0))
            }
        }
        Value::String(s) => FrontmatterValue::String(s.clone()),
        Value::Array(arr) => FrontmatterValue::Seq(arr.iter().map(json_to_fm_value).collect()),
        Value::Object(obj) => {
            let mut m = BTreeMap::new();
            for (k, val) in obj {
                m.insert(k.clone(), json_to_fm_value(val));
            }
            FrontmatterValue::Map(m)
        }
    }
}

fn filter_search_hits_pre_rerank(
    snap: &VaultSnapshot,
    hits: Vec<tb_search::SearchHit>,
    exact: bool,
    (fpa, not_yet_known, active_as_of): (crate::FpaOptions, &BTreeSet<Locator>, &BTreeSet<Locator>),
) -> Vec<tb_search::SearchHit> {
    if exact {
        return hits;
    }
    hits.into_iter()
        .filter(|h| {
            !not_yet_known.contains(&h.locator)
                && !crate::fpa::is_note_fpa_excluded(snap, &h.locator, fpa, active_as_of)
        })
        .collect()
}

fn apply_fpa_to_search_hits(
    snap: &VaultSnapshot,
    hits: Vec<tb_search::SearchHit>,
    exact: bool,
    (fpa, not_yet_known, active_as_of): (crate::FpaOptions, &BTreeSet<Locator>, &BTreeSet<Locator>),
) -> (Vec<tb_search::SearchHit>, usize) {
    if exact {
        return (hits, 0);
    }
    let admitted =
        filter_search_hits_pre_rerank(snap, hits, false, (fpa, not_yet_known, active_as_of));
    if fpa.include_historical {
        return (admitted, 0);
    }
    crate::collapse_family_hits(
        admitted,
        |h| &h.locator,
        |h| h.score,
        |loc| snap.recall_meta_for(loc),
    )
}

fn collect_search_excerpt_terms(
    snap: &VaultSnapshot,
    query: &str,
    (exact, no_msm): (bool, bool),
    class: tb_search::QueryClass,
) -> Vec<String> {
    let mut terms = if !exact && no_msm {
        context::excerpt_terms_for_query(query, class)
    } else {
        distinct_terms(query)
    };
    if !exact {
        for tok in snap.search.excerpt_terms_for(query, false, class) {
            if !terms.contains(&tok) {
                terms.push(tok);
            }
        }
    }
    terms
}

fn render_search_matches(
    snap: &VaultSnapshot,
    all_hits: Vec<tb_search::SearchHit>,
    terms: &[String],
    (offset, limit): (usize, usize),
) -> Vec<Value> {
    all_hits
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|hit| {
            let file = snap.files.get(&hit.locator);
            let snip = file
                .map(|f| {
                    let body_snip = excerpt(f.body(), terms, EXCERPT_CHARS);
                    if body_snip.is_empty() {
                        f.description
                            .as_deref()
                            .map(|d| excerpt(d, terms, EXCERPT_CHARS))
                            .unwrap_or_default()
                    } else {
                        body_snip
                    }
                })
                .unwrap_or_default();
            json!({
                "repo": hit.locator.repo,
                "path": hit.locator.path,
                "score": hit.score,
                "freshness_multiplier": hit.freshness_multiplier,
                "matched_terms": hit.matched_terms,
                "weak": hit.weak,
                "description": file.and_then(|f| f.description.as_deref()),
                "excerpt": snip,
            })
        })
        .collect()
}
