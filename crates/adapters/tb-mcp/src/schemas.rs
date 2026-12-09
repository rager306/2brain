//! Complete JSON Schema catalog for `--tools full` and `tb_describe_tool`,
//! plus structured `reason_code` + `recovery_hint` error classification.

use std::sync::Arc;

use serde_json::{Map, Value, json};

/// Return the full JSON Schema object for any 2brain tool in [`crate::catalog::TOOL_CATALOG`].
#[must_use]
pub fn full_schema_for(name: &str) -> Arc<Map<String, Value>> {
    let schema =
        explicit_schema_for(name).unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
    Arc::new(schema.as_object().expect("schema is a JSON object").clone())
}

/// Return a compact typed JSON Schema for `--tools concise` (`ADR-0010`).
///
/// - `tb_describe_tool` and `tb_search_tools` ALWAYS emit their full `inputSchema` verbatim so
///   discovery never fails blind.
/// - Every other tool preserves `"type"`, `"required"`, and typed `"properties"` while stripping
///   nested prose `"description"` metadata strings (never empty `"properties": {}` for tools that
///   take arguments, and omitting `additionalProperties: false` so legacy aliases remain valid).
#[must_use]
pub fn compact_schema_for(name: &str) -> Arc<Map<String, Value>> {
    if matches!(name, "tb_describe_tool" | "tb_search_tools") {
        return full_schema_for(name);
    }
    let raw =
        explicit_schema_for(name).unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
    let compact = strip_schema_descriptions(&raw);
    Arc::new(
        compact
            .as_object()
            .expect("compact schema is a JSON object")
            .clone(),
    )
}

fn strip_schema_descriptions(val: &Value) -> Value {
    match val {
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                if k == "description" && v.is_string() {
                    continue;
                }
                if k == "properties"
                    && let Value::Object(props) = v
                {
                    let mut clean_props = Map::with_capacity(props.len());
                    for (prop_name, prop_schema) in props {
                        clean_props
                            .insert(prop_name.clone(), strip_schema_descriptions(prop_schema));
                    }
                    out.insert(k.clone(), Value::Object(clean_props));
                } else {
                    out.insert(k.clone(), strip_schema_descriptions(v));
                }
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(strip_schema_descriptions).collect()),
        other => other.clone(),
    }
}

/// Legacy parameter aliases accepted by `AppDispatcher` / `TwoBrainMcp` for specific tools.
fn legacy_aliases_for(tool_name: &str, key: &str) -> &'static [&'static str] {
    match (tool_name, key) {
        ("tb_type" | "tb_subtypes" | "tb_instances_of" | "tb_candidates", "type")
        | ("tb_add_dep" | "tb_remove_dep", "dep") => &["name"],
        ("tb_grep", "pattern") => &["query"],
        ("tb_rename" | "tb_preview_mutation", "new_path") => &["to"],
        ("tb_edit_file" | "tb_preview_mutation", "old_str") => &["old_string"],
        ("tb_edit_file" | "tb_preview_mutation", "new_str") => &["new_string"],
        ("tb_record_decision", "target_id") => &["id"],
        ("tb_ingest", "stem") => &["title"],
        _ => &[],
    }
}

fn json_value_kind(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(n) if n.is_i64() || n.is_u64() => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn matches_json_type(tool_name: &str, key: &str, expected_type: &str, val: &Value) -> bool {
    // Compatibility parity with `AppDispatcher` (`tb_doctor` accepts a single string or array for `only`).
    if tool_name == "tb_doctor" && key == "only" && val.is_string() {
        return true;
    }
    match expected_type {
        "string" => val.is_string(),
        "integer" => val.is_i64() || val.is_u64(),
        "number" => val.is_number(),
        "boolean" => val.is_boolean(),
        "array" => val.is_array(),
        "object" => val.is_object(),
        _ => true,
    }
}

fn format_expected_params(
    props: &Map<String, Value>,
    required: &std::collections::HashSet<&str>,
) -> String {
    let mut parts = Vec::with_capacity(props.len());
    for (k, v) in props {
        let ty = v.get("type").and_then(Value::as_str).unwrap_or("any");
        let star = if required.contains(k.as_str()) {
            "*"
        } else {
            ""
        };
        parts.push(format!("{k}: {ty}{star}"));
    }
    format!("{{{}}}", parts.join(", "))
}

/// Schema-driven single-round pre-dispatch validator (`ADR-0010`).
///
/// Backed directly by [`full_schema_for`] (zero hardcoded per-tool parameter lists): checks ALL
/// `required` fields (respecting supported legacy aliases) and top-level JSON value types in one
/// pass, returning ONE `policy/arguments:` error listing EVERY missing/mismatched parameter plus
/// a compact `expected: {k: type*, ...}` signature so agents self-heal on attempt #2.
pub fn validate_tool_args(tool_name: &str, args: &Map<String, Value>) -> Result<(), String> {
    if !has_explicit_schema(tool_name) {
        return Ok(());
    }
    let schema = full_schema_for(tool_name);
    let required_list: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let required_set: std::collections::HashSet<&str> = required_list.iter().copied().collect();
    let empty_props = Map::new();
    let props = schema
        .get("properties")
        .and_then(Value::as_object)
        .unwrap_or(&empty_props);

    let mut problems: Vec<String> = Vec::new();
    let mut checked_keys: std::collections::HashSet<&str> = std::collections::HashSet::new();

    // 1. Check ALL required fields in schema order.
    for &req_key in &required_list {
        let prop_schema = props.get(req_key).and_then(Value::as_object);
        let expected_type = prop_schema
            .and_then(|p| p.get("type"))
            .and_then(Value::as_str);

        let present_entry: Option<(&str, &Value)> = if expected_type.is_some() {
            args.get(req_key)
                .filter(|v| !v.is_null())
                .map(|v| (req_key, v))
                .or_else(|| {
                    legacy_aliases_for(tool_name, req_key)
                        .iter()
                        .find_map(|&alias| {
                            args.get(alias).filter(|v| !v.is_null()).map(|v| (alias, v))
                        })
                })
                .or_else(|| args.get(req_key).map(|v| (req_key, v)))
                .or_else(|| {
                    legacy_aliases_for(tool_name, req_key)
                        .iter()
                        .find_map(|&alias| args.get(alias).map(|v| (alias, v)))
                })
        } else {
            args.get(req_key).map(|v| (req_key, v)).or_else(|| {
                legacy_aliases_for(tool_name, req_key)
                    .iter()
                    .find_map(|&alias| args.get(alias).map(|v| (alias, v)))
            })
        };

        checked_keys.insert(req_key);
        match present_entry {
            None => {
                problems.push(format!("missing required '{req_key}'"));
            }
            Some((used_key, val)) => {
                checked_keys.insert(used_key);
                if val.is_null() {
                    // Untyped properties (e.g. `tb_validate_value.value`) explicitly allow null.
                    if expected_type.is_some() {
                        problems.push(format!("missing required '{req_key}' (got null)"));
                    }
                } else if let Some(ty) = expected_type
                    && !matches_json_type(tool_name, req_key, ty, val)
                {
                    problems.push(format!(
                        "'{used_key}' expected {ty}, got {}",
                        json_value_kind(val)
                    ));
                }
            }
        }
    }

    // 2. Check top-level JSON types of ALL provided optional properties (and their aliases).
    for (prop_key, prop_val) in props {
        if required_set.contains(prop_key.as_str()) || checked_keys.contains(prop_key.as_str()) {
            continue;
        }
        let Some(expected_type) = prop_val
            .as_object()
            .and_then(|o| o.get("type"))
            .and_then(Value::as_str)
        else {
            continue;
        };
        if let Some(actual) = args.get(prop_key)
            && !actual.is_null()
            && !matches_json_type(tool_name, prop_key, expected_type, actual)
        {
            problems.push(format!(
                "'{prop_key}' expected {expected_type}, got {}",
                json_value_kind(actual)
            ));
        }
        checked_keys.insert(prop_key.as_str());
        for &alias in legacy_aliases_for(tool_name, prop_key) {
            if checked_keys.contains(alias) || props.contains_key(alias) {
                continue;
            }
            if args.get(prop_key).is_none_or(Value::is_null)
                && let Some(actual) = args.get(alias)
                && !actual.is_null()
                && !matches_json_type(tool_name, prop_key, expected_type, actual)
            {
                problems.push(format!(
                    "'{alias}' expected {expected_type}, got {}",
                    json_value_kind(actual)
                ));
            }
            checked_keys.insert(alias);
        }
    }

    if problems.is_empty() {
        Ok(())
    } else {
        let summary = format_expected_params(props, &required_set);
        Err(format!(
            "policy/arguments: invalid arguments for '{tool_name}': {}; expected: {summary}",
            problems.join(", ")
        ))
    }
}

/// Returns `true` if `name` has an explicit schema definition (not falling through to default).
#[must_use]
pub fn has_explicit_schema(name: &str) -> bool {
    explicit_schema_for(name).is_some()
}

fn tb_wakeup_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "max_tokens": { "type": "integer", "minimum": 128, "maximum": 4000, "default": 500 },
            "repo": { "type": "string", "description": "Optional repository filter (required under --policy repository restrictions)." },
            "dirty_paths": { "type": "array", "maxItems": 256, "items": { "type": "string" }, "description": "Optional repo-relative dirty source paths for fast FPA-filtered code_refs/path_globs/module recall." },
            "max_recall_items": { "type": "integer", "minimum": 1, "maximum": 10, "default": 5 },
            "max_recall_bytes": { "type": "integer", "minimum": 128, "maximum": 4096, "default": 1200 },
            "include_historical": { "type": "boolean", "default": false }
        }
    })
}

fn detect_gaps_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "suppressed_question_ids": { "type": "array", "items": { "type": "string" } },
            "limit": { "type": "integer", "minimum": 1, "maximum": 30 },
            "include_mentions": { "type": "boolean", "default": false, "description": "If true, also attach offline hypothesis-only unlinked prose mentions (ADR-0011)" },
            "mention_max_df": { "type": "integer", "minimum": 1, "maximum": 1000, "default": 10, "description": "C4 anti-hub-collapse DF ceiling for unlinked mentions (default 10)" },
            "mention_min_distance": { "type": "integer", "minimum": 1, "maximum": 10, "default": 3, "description": "Minimum undirected graph distance for unlinked mentions (default 3; excludes d=1 and d=2)" },
            "include_cluster_gaps": { "type": "boolean", "default": false, "description": "If true, also attach community-level disconnected / low-conductance cluster gaps (2brain.cluster-gaps/v1)" },
            "async_task": { "type": "boolean" }
        }
    })
}

fn actualization_queue_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "repo": { "type": "string", "description": "Optional repository slug (required under repo restrictions)" },
            "as_of": { "type": "string", "description": "Optional ISO-8601 date YYYY-MM-DD for temporal claim/decay evaluation" },
            "from_ref": { "type": "string", "description": "Optional Git ref/SHA for change-driven decay comparison" },
            "limit": { "type": "integer", "minimum": 1, "maximum": 200, "default": 25 },
            "max_cascade_hops": { "type": "integer", "minimum": 0, "maximum": 4, "default": 2 },
            "async_task": { "type": "boolean" }
        }
    })
}

fn explicit_schema_for(name: &str) -> Option<Value> {
    let schema = match name {
        "tb_overview" | "tb_graph_health" | "tb_imports" | "tb_top_level_dirs" | "tb_types"
        | "tb_type_tree" => json!({
            "type": "object",
            "properties": {
                "repo": { "type": "string", "description": "Optional workspace member repository slug" }
            }
        }),
        "tb_typed" | "tb_instances" => json!({
            "type": "object",
            "properties": {
                "repo": { "type": "string", "description": "Optional workspace member repository slug" },
                "limit": { "type": "integer", "minimum": 1, "maximum": 500 },
                "offset": { "type": "integer", "minimum": 0 }
            }
        }),
        "tb_members" => json!({
            "type": "object",
            "properties": {}
        }),
        "tb_resolve_member" => json!({
            "type": "object",
            "required": ["path"],
            "properties": {
                "path": { "type": "string", "description": "Absolute or member-relative path to map to its workspace member" }
            }
        }),
        "tb_files" => json!({
            "type": "object",
            "properties": {
                "repo": { "type": "string" },
                "prefix": { "type": "string", "description": "Optional directory prefix filter" },
                "limit": { "type": "integer", "minimum": 1, "maximum": 500 },
                "offset": { "type": "integer", "minimum": 0 }
            }
        }),
        "tb_content" => json!({
            "type": "object",
            "required": ["path"],
            "properties": {
                "repo": { "type": "string" },
                "path": { "type": "string", "description": "Member-relative POSIX path to the markdown note" },
                "offset_chars": { "type": "integer", "minimum": 0 },
                "max_chars": { "type": "integer", "minimum": 1, "description": "Omit to perform a complete write-arming read (SEM-02)" },
                "dedup": { "type": "boolean", "default": false, "description": "If true and this session already received this exact live-verified SHA-256 in ResponseRing, omit duplicate body text while still issuing a fresh read_receipt" },
                "at_commit": { "type": "string", "description": "Optional Git commit SHA or ref for read-only historical blob hydration (retention.retained=true; never issues read_receipt or arms SEM-02)" },
                "expected": {
                    "type": "object",
                    "properties": {
                        "sha256": { "type": "string", "description": "Conditional hydration digest; skips body when unchanged" }
                    }
                }
            }
        }),
        "tb_frontmatter" | "tb_anchors" | "tb_block_ids" | "tb_semantic_tokens"
        | "tb_references" | "tb_children" | "tb_resolved" => json!({
            "type": "object",
            "required": ["path"],
            "properties": {
                "repo": { "type": "string" },
                "path": { "type": "string" }
            }
        }),
        "tb_follow" => json!({
            "type": "object",
            "required": ["target"],
            "properties": {
                "repo": { "type": "string" },
                "target": { "type": "string", "description": "Wikilink target stem or relative path" }
            }
        }),
        "tb_diagnostics" => json!({
            "type": "object",
            "properties": {
                "repo": { "type": "string" },
                "path": { "type": "string" },
                "severity": {
                    "type": "string",
                    "enum": ["error", "warning", "drift", "info"],
                    "description": "Optional severity filter (error, warning, drift, or info)"
                },
                "limit": { "type": "integer", "minimum": 1, "maximum": 500 },
                "offset": { "type": "integer", "minimum": 0 }
            }
        }),
        "tb_type" | "tb_subtypes" => json!({
            "type": "object",
            "required": ["type"],
            "properties": {
                "repo": { "type": "string" },
                "type": { "type": "string", "description": "Type name (or qualified name::repo)" }
            }
        }),
        "tb_instances_of" => json!({
            "type": "object",
            "required": ["type"],
            "properties": {
                "repo": { "type": "string" },
                "type": { "type": "string", "description": "Type name (or qualified name::repo, e.g. finding.open::tb-govern)" },
                "include_subtypes": { "type": "boolean", "default": false, "description": "If true, also include notes declaring transitive subtypes" },
                "limit": { "type": "integer", "minimum": 1, "maximum": 500 },
                "offset": { "type": "integer", "minimum": 0 }
            }
        }),
        "tb_candidates" => json!({
            "type": "object",
            "required": ["type"],
            "properties": {
                "repo": { "type": "string" },
                "type": { "type": "string", "description": "Type name (or qualified name::repo)" },
                "limit": { "type": "integer", "minimum": 1, "maximum": 500 },
                "offset": { "type": "integer", "minimum": 0 }
            }
        }),
        "tb_validate_value" => json!({
            "type": "object",
            "required": ["type", "field", "value"],
            "properties": {
                "repo": { "type": "string" },
                "type": { "type": "string" },
                "field": { "type": "string" },
                "value": { "description": "Candidate YAML/JSON field value to validate" }
            }
        }),
        "tb_search" => json!({
            "type": "object",
            "required": ["query"],
            "properties": {
                "query": { "type": "string", "description": "BM25 + proximity + type-aware freshness search query" },
                "repo": { "type": "string" },
                "exact": { "type": "boolean", "default": false, "description": "Require all query terms to match" },
                "min_should_match": { "type": "integer", "minimum": 1 },
                "as_of": { "type": "string", "description": "Optional YYYY-MM-DD reference date for transient freshness decay" },
                "ignore_freshness": { "type": "boolean", "default": false, "description": "Disable type-aware freshness multipliers to inspect raw lexical BM25" },
                "include_historical": { "type": "boolean", "default": false, "description": "Include superseded, archived, rejected, deprecated, and stale notes normally filtered by FPA admission" },
                "exclude_proposed": { "type": "boolean", "default": false, "description": "Exclude status=proposed notes from default conceptual retrieval" },
                "limit": { "type": "integer", "minimum": 1, "maximum": 200 },
                "offset": { "type": "integer", "minimum": 0 }
            }
        }),
        "tb_grep" => json!({
            "type": "object",
            "required": ["pattern"],
            "properties": {
                "pattern": { "type": "string", "description": "Exact literal substring (SEM-09)" },
                "repo": { "type": "string" },
                "case_sensitive": { "type": "boolean", "default": false },
                "limit": { "type": "integer", "minimum": 1, "maximum": 200 },
                "offset": { "type": "integer", "minimum": 0 }
            }
        }),
        "tb_context" => {
            let quantity_schema = json!({
                "type": "object",
                "required": ["value", "unit", "comparator"],
                "properties": {
                    "value": { "type": "number" },
                    "unit": { "type": "string" },
                    "comparator": { "type": "string", "enum": ["eq", "lt", "lte", "gt", "gte"] }
                }
            });
            let atom_schema = json!({
                "type": "object",
                "required": ["id", "text"],
                "properties": {
                    "id": { "type": "string" },
                    "text": { "type": "string" },
                    "effect": { "type": "string", "enum": ["require", "exclude"], "default": "require" },
                    "quantity": quantity_schema
                }
            });
            let criterion_schema = json!({
                "type": "object",
                "description": "Optional typed D04/R7/R26 task criterion (1-8 OR alternatives, each 1-8 AND require/exclude phrase atoms with optional quantity {value, unit, comparator})",
                "required": ["id", "revision", "alternatives"],
                "properties": {
                    "id": { "type": "string" },
                    "revision": { "type": "string" },
                    "alternatives": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 8,
                        "items": {
                            "type": "object",
                            "required": ["id", "atoms"],
                            "properties": {
                                "id": { "type": "string" },
                                "atoms": {
                                    "type": "array",
                                    "minItems": 1,
                                    "maxItems": 8,
                                    "items": atom_schema
                                }
                            }
                        }
                    }
                }
            });
            json!({
                "type": "object",
                "required": ["query"],
                "properties": {
                    "query": { "type": "string" },
                    "repo": { "type": "string" },
                    "max_notes": { "type": "integer", "minimum": 1, "maximum": 20 },
                    "max_chars_per_note": { "type": "integer", "minimum": 100, "maximum": 4000 },
                    "max_tokens": { "type": "integer", "minimum": 128, "maximum": 32000, "description": "Optional overall token budget driving L0/L1/L2 graded-fidelity packing" },
                    "if_none_match": { "type": "string", "description": "Optional ETag from a prior tb_context call; returns compact not_modified delta when unchanged" },
                    "strategy": { "type": "string", "enum": ["v2", "v2_cochange", "baseline"], "default": "v2", "description": "v2 (kernel-seeded PPR + orthogonal slots + graded fidelity), v2_cochange (adds offline Git co-change edges), or baseline (lexical only)" },
                    "as_of": { "type": "string", "description": "Optional ISO-8601 date YYYY-MM-DD for R14 temporal claim validity and transient freshness decay" },
                    "include_historical": { "type": "boolean", "default": false, "description": "Include superseded, archived, rejected, deprecated, and stale notes normally filtered by FPA admission" },
                    "exclude_proposed": { "type": "boolean", "default": false, "description": "Exclude status=proposed notes from primary retrieval admission" },
                    "criterion": criterion_schema
                }
            })
        }
        "tb_hubs" => json!({
            "type": "object",
            "properties": {
                "limit": { "type": "integer", "minimum": 1, "maximum": 200 }
            }
        }),
        "tb_neighborhood" => json!({
            "type": "object",
            "required": ["path"],
            "properties": {
                "repo": { "type": "string" },
                "path": { "type": "string" },
                "depth": { "type": "integer", "minimum": 1, "maximum": 4 },
                "limit": { "type": "integer", "minimum": 1, "maximum": 200 }
            }
        }),
        "tb_describe_tool" => json!({
            "type": "object",
            "required": ["name"],
            "properties": {
                "name": { "type": "string", "description": "Exact tool name (e.g. tb_content)" }
            }
        }),
        "tb_search_tools" => json!({
            "type": "object",
            "required": ["query"],
            "properties": {
                "query": { "type": "string" },
                "limit": { "type": "integer", "minimum": 1, "maximum": 100 }
            }
        }),
        "tb_mutation_outcome" => json!({
            "type": "object",
            "required": ["request_id"],
            "properties": {
                "request_id": { "type": "string", "description": "32-hex idempotent request identifier" }
            }
        }),
        "tb_preview_mutation" => json!({
            "type": "object",
            "required": ["op"],
            "properties": {
                "op": { "type": "string", "enum": ["create_file", "write_file", "edit_file", "delete_file", "rename", "rename_type"] },
                "repo": { "type": "string" },
                "path": { "type": "string" },
                "expected_hash": { "type": "string" },
                "content": { "type": "string" },
                "old_str": { "type": "string" },
                "new_str": { "type": "string" },
                "new_path": { "type": "string" },
                "old_name": { "type": "string", "description": "Source type name when op='rename_type'" },
                "new_name": { "type": "string", "description": "Target type name when op='rename_type'" },
                "scope_repo": { "type": "string", "description": "Optional repository slug confining blast radius and speculative overlay" }
            }
        }),
        "tb_reconcile" => json!({
            "type": "object",
            "required": ["path"],
            "properties": {
                "repo": { "type": "string" },
                "path": { "type": "string" },
                "expected_hash": { "type": "string" },
                "request_id": { "type": "string" }
            }
        }),
        "tb_rollback_preview" => json!({
            "type": "object",
            "properties": {
                "repo": { "type": "string" },
                "commit": { "type": "string", "description": "Git ref or SHA (default HEAD)" },
                "limit": { "type": "integer", "minimum": 1, "maximum": 200 }
            }
        }),
        "tb_watch" => json!({
            "type": "object",
            "properties": {
                "since_generation": { "type": "integer", "minimum": 0 },
                "timeout_ms": { "type": "integer", "minimum": 10, "maximum": 30000 }
            }
        }),
        "tb_create_file" => json!({
            "type": "object",
            "required": ["repo", "path", "content"],
            "properties": {
                "repo": { "type": "string" },
                "path": { "type": "string" },
                "content": { "type": "string" },
                "request_id": { "type": "string" }
            }
        }),
        "tb_write_file" => json!({
            "type": "object",
            "required": ["repo", "path", "expected_hash", "content"],
            "properties": {
                "repo": { "type": "string" },
                "path": { "type": "string" },
                "expected_hash": { "type": "string" },
                "read_receipt": { "type": "string", "description": "Optional stateless MCP 2.0 HMAC receipt from whole tb_content (omit on stateful stdio after fresh tb_content; pass verbatim without truncation if supplied)" },
                "content": { "type": "string" },
                "request_id": { "type": "string" }
            }
        }),
        "tb_edit_file" => json!({
            "type": "object",
            "required": ["repo", "path", "expected_hash", "old_str", "new_str"],
            "properties": {
                "repo": { "type": "string" },
                "path": { "type": "string" },
                "expected_hash": { "type": "string" },
                "read_receipt": { "type": "string", "description": "Optional stateless MCP 2.0 HMAC receipt from whole tb_content (omit on stateful stdio after fresh tb_content; pass verbatim without truncation if supplied)" },
                "old_str": { "type": "string" },
                "new_str": { "type": "string" },
                "request_id": { "type": "string" }
            }
        }),
        "tb_delete_file" => json!({
            "type": "object",
            "required": ["repo", "path", "expected_hash"],
            "properties": {
                "repo": { "type": "string" },
                "path": { "type": "string" },
                "expected_hash": { "type": "string" },
                "read_receipt": { "type": "string", "description": "Optional stateless MCP 2.0 HMAC receipt from whole tb_content (omit on stateful stdio after fresh tb_content; pass verbatim without truncation if supplied)" },
                "risk_ack_token": { "type": "string", "description": "HMAC token from tb_preview_mutation required for high blast-radius targets under --require-risk-ack" },
                "request_id": { "type": "string" }
            }
        }),
        "tb_rename" => json!({
            "type": "object",
            "required": ["repo", "path", "expected_hash", "new_path"],
            "properties": {
                "repo": { "type": "string" },
                "path": { "type": "string" },
                "expected_hash": { "type": "string" },
                "read_receipt": { "type": "string", "description": "Optional stateless MCP 2.0 HMAC receipt from whole tb_content (omit on stateful stdio after fresh tb_content; pass verbatim without truncation if supplied)" },
                "risk_ack_token": { "type": "string", "description": "HMAC token from tb_preview_mutation required for high blast-radius targets under --require-risk-ack" },
                "new_path": { "type": "string" },
                "request_id": { "type": "string" }
            }
        }),
        "tb_assign_block_id" => json!({
            "type": "object",
            "required": ["repo", "path", "expected_hash", "block_id"],
            "properties": {
                "repo": { "type": "string" },
                "path": { "type": "string" },
                "expected_hash": { "type": "string" },
                "read_receipt": { "type": "string", "description": "Optional stateless MCP 2.0 HMAC receipt from whole tb_content (omit on stateful stdio after fresh tb_content; pass verbatim without truncation if supplied)" },
                "block_id": { "type": "string" },
                "line": { "type": "integer", "minimum": 1 },
                "match_text": { "type": "string" },
                "heading": { "type": "string" },
                "request_id": { "type": "string" }
            }
        }),
        "tb_rename_block_id" => json!({
            "type": "object",
            "required": ["repo", "path", "expected_hash", "old_id", "new_id"],
            "properties": {
                "repo": { "type": "string" },
                "path": { "type": "string" },
                "expected_hash": { "type": "string" },
                "read_receipt": { "type": "string", "description": "Optional stateless MCP 2.0 HMAC receipt from whole tb_content (omit on stateful stdio after fresh tb_content; pass verbatim without truncation if supplied)" },
                "old_id": { "type": "string" },
                "new_id": { "type": "string" },
                "request_id": { "type": "string" }
            }
        }),
        "tb_rename_type" => json!({
            "type": "object",
            "required": ["old_name", "new_name"],
            "properties": {
                "repo": { "type": "string" },
                "old_name": { "type": "string" },
                "new_name": { "type": "string" },
                "risk_ack_token": { "type": "string", "description": "HMAC token from tb_preview_mutation(op='rename_type') required for high blast-radius renames under --require-risk-ack" },
                "request_id": { "type": "string" }
            }
        }),
        "tb_inline" => json!({
            "type": "object",
            "required": ["repo", "path", "expected_hash", "target"],
            "properties": {
                "repo": { "type": "string" },
                "path": { "type": "string" },
                "expected_hash": { "type": "string" },
                "read_receipt": { "type": "string", "description": "Optional stateless MCP 2.0 HMAC receipt from whole tb_content (omit on stateful stdio after fresh tb_content; pass verbatim without truncation if supplied)" },
                "target": { "type": "string" },
                "request_id": { "type": "string" }
            }
        }),
        "tb_promote" => json!({
            "type": "object",
            "required": ["repo", "path", "expected_hash", "new_path"],
            "properties": {
                "repo": { "type": "string" },
                "path": { "type": "string" },
                "expected_hash": { "type": "string" },
                "read_receipt": { "type": "string", "description": "Optional stateless MCP 2.0 HMAC receipt from whole tb_content (omit on stateful stdio after fresh tb_content; pass verbatim without truncation if supplied)" },
                "block_id": { "type": "string" },
                "heading": { "type": "string" },
                "new_path": { "type": "string" },
                "new_type": { "type": "string" },
                "request_id": { "type": "string" }
            }
        }),
        "tb_batch" => json!({
            "type": "object",
            "required": ["operations"],
            "properties": {
                "operations": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": 64,
                    "items": { "type": "object" }
                },
                "request_id": { "type": "string" }
            }
        }),
        "tb_add_dep" | "tb_remove_dep" => json!({
            "type": "object",
            "required": ["dep"],
            "properties": {
                "repo": { "type": "string" },
                "dep": { "type": "string" },
                "request_id": { "type": "string" }
            }
        }),
        "tb_add_workspace_member" => json!({
            "type": "object",
            "required": ["name", "path"],
            "properties": {
                "name": { "type": "string" },
                "path": { "type": "string" },
                "role": { "type": "string", "enum": ["own", "dependency", "primary"] },
                "request_id": { "type": "string" }
            }
        }),
        "tb_remove_workspace_member" => json!({
            "type": "object",
            "required": ["name"],
            "properties": {
                "name": { "type": "string" },
                "request_id": { "type": "string" }
            }
        }),
        "tb_set_workspace_member_role" => json!({
            "type": "object",
            "required": ["name", "role"],
            "properties": {
                "name": { "type": "string" },
                "role": { "type": "string", "enum": ["own", "dependency", "primary"] },
                "request_id": { "type": "string" }
            }
        }),
        "tb_orient" => json!({
            "type": "object",
            "properties": {
                "suppressed_question_ids": { "type": "array", "items": { "type": "string" } },
                "async_task": { "type": "boolean" }
            }
        }),
        "tb_wakeup" => tb_wakeup_schema(),
        "tb_analyze_topology" => json!({
            "type": "object",
            "properties": {
                "peel_top_k": { "type": "integer", "minimum": 1, "maximum": 20 },
                "limit": { "type": "integer", "minimum": 1, "maximum": 30 },
                "async_task": { "type": "boolean" }
            }
        }),
        "tb_detect_gaps" => detect_gaps_schema(),
        "tb_audit_bias" => json!({
            "type": "object",
            "required": ["response_text", "sources"],
            "properties": {
                "response_text": { "type": "string" },
                "sources": { "type": "array", "items": { "type": "object" } },
                "optimize_reasoning": { "type": "boolean", "default": false, "description": "If true, also attach ephemeral 4-token sliding-window reasoning steering (2brain.reasoning-steering/v1)" },
                "async_task": { "type": "boolean" }
            }
        }),
        "tb_audit_contradictions" => json!({
            "type": "object",
            "properties": {
                "as_of": { "type": "string", "description": "ISO-8601 date YYYY-MM-DD" },
                "limit": { "type": "integer", "minimum": 1, "maximum": 200 },
                "async_task": { "type": "boolean" }
            }
        }),
        "tb_fragility_report" => json!({
            "type": "object",
            "properties": {
                "limit": { "type": "integer", "minimum": 1, "maximum": 200 },
                "async_task": { "type": "boolean" }
            }
        }),
        "tb_blast_radius" => json!({
            "type": "object",
            "required": ["path"],
            "properties": {
                "repo": { "type": "string", "description": "Repository slug of the target note (required under repo restrictions)" },
                "path": { "type": "string", "description": "Member-relative path of the target note" },
                "max_hops": { "type": "integer", "minimum": 1, "maximum": 6, "default": 3 },
                "limit": { "type": "integer", "minimum": 1, "maximum": 200, "default": 50 },
                "scope_repo": { "type": "string", "description": "Optional repository slug confining traversal and diagnostic caveats" },
                "async_task": { "type": "boolean" }
            }
        }),
        "tb_health_grade" => json!({
            "type": "object",
            "properties": {
                "repo": { "type": "string", "description": "Optional repository slug (required under repo restrictions)" },
                "async_task": { "type": "boolean" }
            }
        }),
        "tb_doctor" => json!({
            "type": "object",
            "properties": {
                "repo": { "type": "string", "description": "Optional repository slug (required under repo restrictions)" },
                "only": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Optional list of categories (env, journals, config, schema, links, content, graph, governance) or exact check IDs"
                },
                "strict": { "type": "boolean", "default": false, "description": "Treat warnings as non-healthy (exit_code=1)" },
                "limit": { "type": "integer", "minimum": 1, "maximum": 500, "default": 50 },
                "include_git_renames": { "type": "boolean", "default": true },
                "async_task": { "type": "boolean" }
            }
        }),
        "tb_surprising_connections" => json!({
            "type": "object",
            "properties": {
                "repo": { "type": "string", "description": "Optional repository slug (required under repo restrictions)" },
                "limit": { "type": "integer", "minimum": 1, "maximum": 200, "default": 20 },
                "async_task": { "type": "boolean" }
            }
        }),
        "tb_actualization_queue" => actualization_queue_schema(),
        "tb_diff_graphs" => json!({
            "type": "object",
            "required": ["from_ref"],
            "properties": {
                "from_ref": { "type": "string" },
                "to_ref": { "type": "string" },
                "repo": { "type": "string" },
                "limit": { "type": "integer", "minimum": 1, "maximum": 200 },
                "async_task": { "type": "boolean" }
            }
        }),
        "tb_record_decision" => json!({
            "type": "object",
            "required": ["target_id", "target_kind"],
            "properties": {
                "target_id": { "type": "string", "description": "QuestionId (q_...), ConflictId (c_...), or Locator (repo::path)" },
                "id": { "type": "string", "description": "Alias for target_id" },
                "target_kind": { "type": "string", "enum": ["question", "conflict", "actualization", "note"] },
                "decision": { "type": "string", "enum": ["accept", "dismiss", "defer", "keep_separate"], "description": "Optional when async_task=true with elicitation" },
                "rationale": { "type": "string" },
                "principal": { "type": "string" },
                "evidence_fingerprint": { "type": "string", "description": "Optional 16-hex content fingerprint from tb_detect_gaps; when recorded, editing either endpoint note reopens the question (R12/AE12)" },
                "wording_revision": { "type": "integer", "minimum": 0, "description": "Optional monotonically increasing wording revision of the reviewed question or conflict (R12)" },
                "async_task": { "type": "boolean", "description": "If true and decision/rationale omitted, pauses in MCP SEP-2663 input_required elicitation" }
            }
        }),
        "tb_list_decisions" => json!({
            "type": "object",
            "properties": {
                "target_kind": { "type": "string", "enum": ["question", "conflict", "actualization", "note"] }
            }
        }),
        "tb_record_feedback" => json!({
            "type": "object",
            "required": ["query", "path"],
            "properties": {
                "query": { "type": "string", "description": "Original retrieval query" },
                "repo": { "type": "string", "description": "Repository slug of the selected note (required under repo restrictions)" },
                "path": { "type": "string", "description": "Member-relative path of the note that fulfilled the query" },
                "skipped_above": {
                    "type": "array",
                    "maxItems": 16,
                    "description": "Notes ranked above the selected note that were skipped",
                    "items": { "type": "object", "properties": { "repo": { "type": "string" }, "path": { "type": "string" } } }
                }
            }
        }),
        "tb_response_ring" => json!({
            "type": "object",
            "properties": {
                "op": { "type": "string", "enum": ["peek", "slice", "grep", "savings"], "default": "peek" },
                "ring_id": { "type": "integer", "minimum": 1, "description": "Required for slice and grep" },
                "offset_chars": { "type": "integer", "minimum": 0 },
                "max_chars": { "type": "integer", "minimum": 1, "maximum": 32000 },
                "pattern": { "type": "string", "description": "Literal substring pattern for grep" }
            }
        }),
        "tb_ingest" => json!({
            "type": "object",
            "required": ["content", "stem"],
            "properties": {
                "content": { "type": "string", "description": "Inline UTF-8 payload to convert and ingest (max 2 MiB)" },
                "stem": { "type": "string", "description": "Base filename stem or title used to derive target slug" },
                "format": { "type": "string", "enum": ["md", "txt", "html", "csv", "json", "jsonl", "error-fix"], "default": "md" },
                "dest": { "type": "string", "default": "inbox", "description": "Destination folder inside target repo" },
                "repo": { "type": "string", "description": "Target member repo (required when refresh=true)" },
                "type": { "type": "string", "description": "Default frontmatter type when source omits one" },
                "date": { "type": "string", "description": "Optional capture date (YYYY-MM-DD)" },
                "source": { "type": "string", "description": "Optional provenance label" },
                "allow_unresolved_links": { "type": "boolean", "default": false },
                "allow_ambiguous_links": { "type": "boolean", "default": false },
                "refresh": { "type": "boolean", "default": false, "description": "Overwrite existing target(s); requires SEM-02 prior read + expected_hash/expected_hashes" },
                "expected_hash": { "type": "string", "description": "CAS hash for single-target refresh" },
                "expected_hashes": { "type": "object", "additionalProperties": { "type": "string" }, "description": "Map of target path -> CAS hash for multi-target refresh" },
                "read_receipt": { "type": "string", "description": "Stateless MCP 2.0 HMAC read_receipt for single-target refresh" },
                "read_receipts": { "type": "object", "additionalProperties": { "type": "string" }, "description": "Map of target path -> read_receipt for multi-target refresh" },
                "dedup_threshold": { "type": "number", "description": "Optional BM25 score threshold to reject near-duplicates" },
                "minhash_threshold": { "type": "number", "minimum": 0.05, "maximum": 1.0, "description": "Optional 64-slot MinHash+CMS Jaccard threshold to reject structural clones" },
                "dry_run": { "type": "boolean", "default": false },
                "request_id": { "type": "string", "description": "Optional idempotency key for ADR-0009 outcome registry" }
            }
        }),
        "tb_task_checkpoint" => json!({
            "type": "object",
            "required": ["packet"],
            "properties": {
                "expected_revision": { "type": "integer", "minimum": 0, "description": "0 (or omit) to create a new TaskPacket; >=1 for optimistic CAS update" },
                "packet": { "type": "object", "description": "D08 TaskPacket JSON object (schema_version='2brain.task-packet/v1'); critical obligations cannot be dropped over MCP" }
            }
        }),
        "tb_task_resume" => json!({
            "type": "object",
            "required": ["task_id"],
            "properties": {
                "task_id": { "type": "string", "description": "Task identifier ([a-zA-Z0-9_-]{1,64})" }
            }
        }),
        "tb_task_list" => json!({
            "type": "object",
            "properties": {}
        }),
        "tb_task_next_step" => json!({
            "type": "object",
            "required": ["task_id"],
            "properties": {
                "task_id": { "type": "string", "description": "Task identifier ([a-zA-Z0-9_-]{1,64})" },
                "candidates": {
                    "type": "array",
                    "description": "Candidate investigation routes (route_kind, route_params, estimated_calls, estimated_tokens, permitted, missing_capability, targets)",
                    "items": {
                        "type": "object",
                        "required": ["route_kind", "route_params", "estimated_calls", "estimated_tokens", "permitted"],
                        "properties": {
                            "route_kind": { "type": "string" },
                            "route_params": { "type": "string" },
                            "estimated_calls": { "type": "integer", "minimum": 0 },
                            "estimated_tokens": { "type": "integer", "minimum": 0 },
                            "permitted": { "type": "boolean" },
                            "missing_capability": { "type": "string" },
                            "targets": { "type": "array", "items": { "type": "string" } }
                        }
                    }
                },
                "source_generation": { "type": "integer", "minimum": 0, "description": "Optional explicit source generation override (defaults to scoped content digest)" },
                "policy_digest": { "type": "string", "description": "Optional policy digest label (default 'policy-local')" },
                "cancelled": { "type": "boolean", "default": false }
            }
        }),
        "tb_run_procedure" => json!({
            "type": "object",
            "required": ["spec"],
            "properties": {
                "spec": { "type": "object", "description": "D09 ProcedureSpec JSON object (schema_version='2brain.procedure/v1')" },
                "dry_run": { "type": "boolean", "description": "Optional override to force dry-run preview (never weakens spec.dry_run=true)" },
                "read_receipts": { "type": "object", "additionalProperties": { "type": "string" }, "description": "Optional map of 'repo/path' -> stateless read_receipt for write/edit steps" }
            }
        }),
        _ => return None,
    };

    Some(schema)
}

fn is_exact_target_not_found(msg: &str) -> bool {
    const EXACT: &str = "invalid_arguments: target text not found in current file";
    if msg == EXACT {
        return true;
    }
    if let Some(rest) = msg.strip_prefix("operation[")
        && let Some((digits, tail)) = rest.split_once("]: ")
        && !digits.is_empty()
        && digits.bytes().all(|b| b.is_ascii_digit())
    {
        return tail == EXACT;
    }
    false
}

/// Classify an error string into a machine-readable `(reason_code, recovery_hint)` pair.
#[must_use]
pub fn classify_error_with_hint(msg: &str) -> (&'static str, &'static str) {
    if is_exact_target_not_found(msg) {
        (
            "target_not_found",
            "Call tb_content on the target file to inspect its exact current text, then retry tb_edit_file with an exact verbatim substring in 'old_str' (preserving whitespace and newlines).",
        )
    } else if msg.starts_with("policy/arguments:") || msg.starts_with("invalid_arguments:") {
        (
            "invalid_arguments",
            "Call tb_describe_tool({\"name\": \"<tool>\"}) to inspect required parameters and valid value formats.",
        )
    } else if msg.contains("policy/launch_grant") {
        (
            "launch_grant",
            "Restart '2brain mcp' with the required capability flag (--allow-mutations, --allow-composition, --allow-workspace-shape, --allow-ingest, --allow-cognitive, or --allow-workflows).",
        )
    } else if msg.contains("policy/revoked") {
        (
            "revoked",
            "Access to this repository is revoked or excluded by the active --policy file; choose an allowed member or update policy.",
        )
    } else if msg.contains("policy/egress") {
        (
            "egress_denied",
            "External egress is blocked by the active --policy file (AE24/R24); switch to a local destination or update egress_policy.",
        )
    } else if msg.contains("policy/risk_ack") {
        (
            "risk_ack_required",
            "Call tb_preview_mutation on the target operation to inspect its blast radius and obtain a short-lived risk_ack_token, then retry with risk_ack_token.",
        )
    } else if msg.contains("policy/prior_read") {
        if msg.contains("read_receipt") {
            (
                "prior_read",
                "Call tb_content on the target file without max_chars truncation to re-arm it; on stateful stdio sessions you may omit read_receipt after that fresh tb_content, or pass the exact unmodified read_receipt returned by tb_content (stateless MCP 2.0).",
            )
        } else {
            (
                "prior_read",
                "Call tb_content on the target file without max_chars truncation, then retry with the returned hash (omit read_receipt on stateful stdio, or pass the exact read_receipt in stateless MCP 2.0).",
            )
        }
    } else if msg.contains("policy/freshness") || msg.contains("expected_hash_mismatch") {
        (
            "expected_hash_mismatch",
            "Re-read the full file with tb_content to obtain its latest hash and merge your edit before retrying.",
        )
    } else if msg.contains("policy/path_scope") || msg.contains("symlink") {
        (
            "path_scope",
            "Use a workspace-confined relative POSIX path without '..' or escaping symlinks.",
        )
    } else if msg.contains("invalid_utf8") {
        (
            "invalid_utf8",
            "Repair or exclude the non-UTF-8 file via .2brain/ignore before indexing or editing.",
        )
    } else if msg.contains("snapshot_stale") {
        (
            "snapshot_stale",
            "The workspace changed while computing; retry the read immediately against the newer generation.",
        )
    } else if msg.contains("outcome_quota") {
        (
            "outcome_quota",
            "Prune/compact the outcome registry or raise quota with '2brain outcomes quota'.",
        )
    } else if msg.contains("outcome_conflict") {
        (
            "outcome_conflict",
            "Use a fresh 32-hex request_id for distinct arguments, or inspect the prior call via tb_mutation_outcome.",
        )
    } else if msg.contains("outcome_unknown") {
        (
            "outcome_unknown",
            "Do NOT retry blindly; inspect tb_mutation_outcome and tb_reconcile on the target path first.",
        )
    } else if msg.contains("policy/task_quota") {
        (
            "task_quota",
            "Wait for in-flight SEP-2663 tasks to finish or cancel an unneeded task via tasks/cancel.",
        )
    } else if msg.contains("already_exists") {
        (
            "already_exists",
            "Read the existing note via tb_content and update it with tb_write_file/tb_edit_file, or choose a new path.",
        )
    } else if msg.contains("not found") || msg.contains("not_found") {
        (
            "not_found",
            "Verify the repository and relative path with tb_members and tb_files.",
        )
    } else if msg.contains("policy/arguments") || msg.contains("invalid_arguments") {
        (
            "invalid_arguments",
            "Call tb_describe_tool({\"name\": \"<tool>\"}) to inspect required parameters and valid value formats.",
        )
    } else {
        (
            "internal_error",
            "Inspect server diagnostics and verify workspace health with tb_overview and tb_diagnostics.",
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_error_prefers_exact_invalid_arguments_prefix_over_echoed_substrings() {
        for msg in [
            "invalid_arguments: invalid severity 'symlink' (expected 'error', 'warning', 'drift', or 'info')",
            "policy/arguments: tb_diagnostics invalid field 'not found' or 'expected_hash_mismatch'",
            "invalid_arguments: bad token 'invalid_utf8'",
            "invalid_arguments: bad 'target text not found'",
            "invalid_arguments: invalid severity 'target text not found'",
        ] {
            let (code, hint) = classify_error_with_hint(msg);
            assert_eq!(code, "invalid_arguments", "msg: {msg}");
            assert!(hint.contains("tb_describe_tool"), "hint: {hint}");
        }
    }

    #[test]
    fn t4_classify_exact_target_not_found_and_prior_read_receipt_hints() {
        for msg in [
            "invalid_arguments: target text not found in current file",
            "operation[0]: invalid_arguments: target text not found in current file",
            "operation[12]: invalid_arguments: target text not found in current file",
        ] {
            let (code, hint) = classify_error_with_hint(msg);
            assert_eq!(code, "target_not_found", "msg: {msg}");
            assert!(hint.contains("tb_content"), "hint: {hint}");
            assert!(hint.contains("old_str"), "hint: {hint}");
        }

        // Non-numeric operation index or echoed suffix must NOT hijack into target_not_found.
        let (bad_op_code, _) = classify_error_with_hint(
            "operation[abc]: invalid_arguments: target text not found in current file",
        );
        assert_ne!(bad_op_code, "target_not_found");

        let (receipt_code, receipt_hint) =
            classify_error_with_hint("policy/prior_read: invalid read_receipt signature");
        assert_eq!(receipt_code, "prior_read");
        assert!(receipt_hint.contains("omit read_receipt"));
        assert!(receipt_hint.contains("unmodified read_receipt"));

        let (plain_code, plain_hint) =
            classify_error_with_hint("policy/prior_read: file must be read before mutation");
        assert_eq!(plain_code, "prior_read");
        assert!(plain_hint.contains("omit read_receipt on stateful stdio"));
    }
}
