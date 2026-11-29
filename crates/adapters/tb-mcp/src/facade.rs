//! Optional static compact MCP facade (`--tools facade`): collapses 38–68 individual tool
//! schemas into 2–4 strict effect-partitioned domain routers (`tb_query`, `tb_help`, plus
//! `tb_mutate` when `--allow-mutations` and `tb_analyze` when `--allow-cognitive`).
//!
//! Security invariants:
//! - Effect-class separation: `tb_query` can NEVER dispatch a mutating or cognitive tool;
//!   `tb_mutate` requires `--allow-mutations`; `tb_analyze` requires `--allow-cognitive`.
//! - Every routed action resolves through an explicit static allowlist and delegates to the
//!   exact same `TwoBrainMcp::dispatch_tool` pipeline (SEM-02 prior read, HMAC read_receipt,
//!   launch grants, Rule #18 egress/revocation, audit pre-check, response budget).

use std::sync::Arc;

use rmcp::model::Tool;
use serde_json::{Map, Value, json};

use crate::LaunchPolicy;

pub const QUERY_ACTIONS: &[&str] = &[
    "overview",
    "members",
    "resolve_member",
    "top_level_dirs",
    "files",
    "content",
    "frontmatter",
    "anchors",
    "block_ids",
    "semantic_tokens",
    "types",
    "type",
    "type_tree",
    "subtypes",
    "typed",
    "instances",
    "instances_of",
    "candidates",
    "validate_value",
    "diagnostics",
    "search",
    "grep",
    "references",
    "follow",
    "resolved",
    "children",
    "imports",
    "hubs",
    "graph_health",
    "neighborhood",
    "context",
    "preview_mutation",
    "reconcile",
    "mutation_outcome",
    "rollback_preview",
    "watch",
    "response_ring",
];

pub const MUTATE_ACTIONS: &[&str] = &[
    "create_file",
    "write_file",
    "edit_file",
    "delete_file",
    "rename",
    "assign_block_id",
    "rename_block_id",
    "rename_type",
    "inline",
    "promote",
    "batch",
    "ingest",
    "add_dep",
    "remove_dep",
    "add_workspace_member",
    "remove_workspace_member",
    "set_workspace_member_role",
];

pub const ANALYZE_ACTIONS: &[&str] = &[
    "orient",
    "wakeup",
    "analyze_topology",
    "detect_gaps",
    "audit_bias",
    "audit_contradictions",
    "fragility_report",
    "blast_radius",
    "health_grade",
    "doctor",
    "surprising_connections",
    "diff_graphs",
    "record_decision",
    "list_decisions",
    "record_feedback",
];

pub const WORKFLOW_READ_ACTIONS: &[&str] = &["task_resume", "task_list"];

pub const WORKFLOW_MUTATE_ACTIONS: &[&str] = &["task_checkpoint", "run_procedure"];

fn schema_obj(v: Value) -> Arc<Map<String, Value>> {
    Arc::new(v.as_object().expect("schema object").clone())
}

/// Build the compact static facade catalog (2–4 router tools depending on launch grants).
#[must_use]
pub fn build_facade_catalog(policy: &LaunchPolicy) -> Vec<Tool> {
    let mut query_actions: Vec<&str> = QUERY_ACTIONS.to_vec();
    if policy.allow_workflows {
        query_actions.extend_from_slice(WORKFLOW_READ_ACTIONS);
    }

    let mut tools = vec![
        Tool::new(
            "tb_query",
            "Read-only knowledge graph router: search, context, content, grep, links, schema, diagnostics, and response_ring.",
            schema_obj(json!({
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": { "type": "string", "enum": query_actions },
                    "args": { "type": "object", "description": "Arguments for the selected action (use tb_help describe_tool to inspect full schema)" }
                }
            })),
        ),
        Tool::new(
            "tb_help",
            "Inspect server capabilities, enabled launch grants, available facade actions, or full JSON schema of any underlying tb_* tool.",
            schema_obj(json!({
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": { "type": "string", "enum": ["capabilities", "describe_tool", "search_tools"] },
                    "name": { "type": "string", "description": "Underlying tool name for describe_tool (e.g. tb_context)" },
                    "query": { "type": "string", "description": "Search filter for search_tools" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 64 }
                }
            })),
        ),
    ];

    if policy.allow_mutations || policy.allow_workflows {
        let mut mut_actions = Vec::new();
        if policy.allow_mutations {
            mut_actions.extend([
                "create_file",
                "write_file",
                "edit_file",
                "delete_file",
                "rename",
                "assign_block_id",
                "rename_block_id",
                "rename_type",
                "inline",
                "promote",
                "batch",
            ]);
            if policy.allow_ingest {
                mut_actions.push("ingest");
            }
            if policy.allow_composition {
                mut_actions.extend(["add_dep", "remove_dep"]);
            }
            if policy.allow_workspace_shape {
                mut_actions.extend([
                    "add_workspace_member",
                    "remove_workspace_member",
                    "set_workspace_member_role",
                ]);
            }
        }
        if policy.allow_workflows {
            mut_actions.extend_from_slice(WORKFLOW_MUTATE_ACTIONS);
        }
        tools.push(Tool::new(
            "tb_mutate",
            "Fail-closed mutation and mutating-workflow router enforcing SEM-02 prior full read, CAS expected_hash/read_receipt, and atomic Git commits.",
            schema_obj(json!({
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": { "type": "string", "enum": mut_actions },
                    "args": { "type": "object", "description": "Mutation parameters (must include expected_hash for existing files)" }
                }
            })),
        ));
    }

    if policy.allow_cognitive {
        tools.push(Tool::new(
            "tb_analyze",
            "Cognitive graph analytics, wakeup digest, contradiction/gap/bias audits, review decisions, and scoped retrieval feedback.",
            schema_obj(json!({
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": { "type": "string", "enum": ANALYZE_ACTIONS },
                    "args": { "type": "object", "description": "Arguments for the selected cognitive action" }
                }
            })),
        ));
    }

    tools
}

/// Resolve a facade router call `(router, action)` to its exact underlying `tb_*` tool name,
/// failing closed on any unknown action or effect-class mismatch.
pub fn resolve_facade_action(
    router: &str,
    action: &str,
    policy: &LaunchPolicy,
) -> Result<String, String> {
    let clean = action.trim().strip_prefix("tb_").unwrap_or(action.trim());
    match router {
        "tb_query" => {
            if QUERY_ACTIONS.contains(&clean) {
                Ok(format!("tb_{clean}"))
            } else if WORKFLOW_READ_ACTIONS.contains(&clean) {
                if policy.allow_workflows {
                    Ok(format!("tb_{clean}"))
                } else {
                    Err(format!(
                        "policy/launch_grant: workflow action '{clean}' requires --allow-workflows"
                    ))
                }
            } else {
                Err(format!(
                    "policy/arguments: action '{action}' is not allowed on read-only router 'tb_query'"
                ))
            }
        }
        "tb_mutate" => {
            if WORKFLOW_MUTATE_ACTIONS.contains(&clean) {
                if policy.allow_workflows {
                    Ok(format!("tb_{clean}"))
                } else {
                    Err(format!(
                        "policy/launch_grant: workflow action '{clean}' requires --allow-workflows"
                    ))
                }
            } else if MUTATE_ACTIONS.contains(&clean) {
                if !policy.allow_mutations {
                    return Err("policy/launch_grant: mutations are disabled".to_owned());
                }
                Ok(format!("tb_{clean}"))
            } else {
                Err(format!(
                    "policy/arguments: unknown mutation action '{action}' on 'tb_mutate'"
                ))
            }
        }
        "tb_analyze" => {
            if !policy.allow_cognitive {
                return Err(
                    "policy/launch_grant: cognitive analytics tools require --allow-cognitive"
                        .to_owned(),
                );
            }
            if ANALYZE_ACTIONS.contains(&clean) {
                Ok(format!("tb_{clean}"))
            } else {
                Err(format!(
                    "policy/arguments: unknown cognitive action '{action}' on 'tb_analyze'"
                ))
            }
        }
        _ => Err(format!("unknown facade router '{router}'")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn facade_catalog_scales_between_2_and_4_routers_and_enforces_effect_separation() {
        let ro = build_facade_catalog(&LaunchPolicy {
            facade_mode: true,
            ..LaunchPolicy::default()
        });
        assert_eq!(ro.len(), 2); // tb_query, tb_help

        let full = build_facade_catalog(&LaunchPolicy {
            facade_mode: true,
            allow_mutations: true,
            allow_cognitive: true,
            ..LaunchPolicy::default()
        });
        assert_eq!(full.len(), 4); // tb_query, tb_help, tb_mutate, tb_analyze

        // Read-only router strictly rejects mutating or cognitive actions.
        assert!(resolve_facade_action("tb_query", "edit_file", &LaunchPolicy::default()).is_err());
        assert!(resolve_facade_action("tb_query", "orient", &LaunchPolicy::default()).is_err());
        assert_eq!(
            resolve_facade_action("tb_query", "context", &LaunchPolicy::default()).unwrap(),
            "tb_context"
        );
        // Mutate router fails closed without allow_mutations.
        assert!(resolve_facade_action("tb_mutate", "edit_file", &LaunchPolicy::default()).is_err());

        // Regression (B1): read-only `tb_query` NEVER dispatches mutating workflows even with allow_workflows.
        let wf_pol = LaunchPolicy {
            facade_mode: true,
            allow_workflows: true,
            ..LaunchPolicy::default()
        };
        assert!(resolve_facade_action("tb_query", "task_checkpoint", &wf_pol).is_err());
        assert!(resolve_facade_action("tb_query", "run_procedure", &wf_pol).is_err());
        assert_eq!(
            resolve_facade_action("tb_query", "task_list", &wf_pol).unwrap(),
            "tb_task_list"
        );
        assert_eq!(
            resolve_facade_action("tb_mutate", "task_checkpoint", &wf_pol).unwrap(),
            "tb_task_checkpoint"
        );
        assert_eq!(
            resolve_facade_action("tb_mutate", "run_procedure", &wf_pol).unwrap(),
            "tb_run_procedure"
        );
    }
}
