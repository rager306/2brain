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

use rmcp::model::{Tool, ToolAnnotations};
use serde_json::{Map, Value, json};

use crate::LaunchPolicy;
use crate::catalog::{FacadeRouter, TOOL_CATALOG, ToolTier, find_tool_by_action};

fn actions_for_router(router: FacadeRouter, policy: &LaunchPolicy) -> Vec<&'static str> {
    TOOL_CATALOG
        .iter()
        .filter(|spec| spec.facade_router == router && spec.is_searchable(policy))
        .map(|spec| spec.action)
        .collect()
}

/// Dynamically compute MCP `ToolAnnotations` for a facade router by folding over every enabled
/// underlying [`crate::catalog::ToolSpec`] routed to it (`read_only = all`, `destructive = any`,
/// `idempotent = all`, `open_world = false`).
#[must_use]
pub fn annotations_for_router(router: FacadeRouter, policy: &LaunchPolicy) -> ToolAnnotations {
    let mut has_any = false;
    let mut read_only = true;
    let mut destructive = false;
    let mut idempotent = true;
    for spec in TOOL_CATALOG
        .iter()
        .filter(|spec| spec.facade_router == router && spec.is_searchable(policy))
    {
        has_any = true;
        read_only &= spec.read_only;
        destructive |= spec.destructive;
        idempotent &= spec.idempotent;
    }
    if !has_any {
        // Fail-closed defensive default if a router ever matched zero tools.
        read_only = false;
        destructive = true;
        idempotent = false;
    }
    ToolAnnotations::new()
        .read_only(read_only)
        .destructive(destructive)
        .idempotent(idempotent)
        .open_world(false)
}

fn with_annotations(mut tool: Tool, annotations: ToolAnnotations) -> Tool {
    tool.annotations = Some(annotations);
    tool
}

fn schema_obj(v: Value) -> Arc<Map<String, Value>> {
    Arc::new(v.as_object().expect("schema object").clone())
}

/// Build the compact static facade catalog (2–4 router tools depending on launch grants),
/// driven directly from [`crate::catalog::TOOL_CATALOG`].
#[must_use]
pub fn build_facade_catalog(policy: &LaunchPolicy) -> Vec<Tool> {
    let query_actions = actions_for_router(FacadeRouter::Query, policy);

    let mut tools = vec![
        with_annotations(
            Tool::new(
                "tb_query",
                "Read-only knowledge graph router: search, context, content, grep, links, schema, diagnostics, task_next_step/resume/list (when --allow-workflows), and response_ring.",
                schema_obj(json!({
                    "type": "object",
                    "required": ["action"],
                    "properties": {
                        "action": { "type": "string", "enum": query_actions },
                        "args": { "type": "object", "description": "Arguments for the selected action (use tb_help describe_tool to inspect full schema)" }
                    }
                })),
            ),
            annotations_for_router(FacadeRouter::Query, policy),
        ),
        with_annotations(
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
                        "limit": { "type": "integer", "minimum": 1, "maximum": 100 }
                    }
                })),
            ),
            annotations_for_router(FacadeRouter::Help, policy),
        ),
    ];

    if policy.allow_mutations || policy.allow_workflows {
        let mut_actions = actions_for_router(FacadeRouter::Mutate, policy);
        tools.push(with_annotations(
            Tool::new(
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
            ),
            annotations_for_router(FacadeRouter::Mutate, policy),
        ));
    }

    if policy.allow_cognitive {
        let analyze_actions = actions_for_router(FacadeRouter::Analyze, policy);
        tools.push(with_annotations(
            Tool::new(
                "tb_analyze",
                "Cognitive graph analytics, wakeup digest, doctor diagnostics, contradiction/gap/bias audits, review decisions, and scoped retrieval feedback.",
                schema_obj(json!({
                    "type": "object",
                    "required": ["action"],
                    "properties": {
                        "action": { "type": "string", "enum": analyze_actions },
                        "args": { "type": "object", "description": "Arguments for the selected cognitive action" }
                    }
                })),
            ),
            annotations_for_router(FacadeRouter::Analyze, policy),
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
    let expected_router = match router {
        "tb_query" => FacadeRouter::Query,
        "tb_mutate" => FacadeRouter::Mutate,
        "tb_analyze" => FacadeRouter::Analyze,
        _ => return Err(format!("unknown facade router '{router}'")),
    };

    let Some(spec) = find_tool_by_action(clean) else {
        return Err(format!(
            "policy/arguments: unknown action '{action}' on '{router}'"
        ));
    };

    if spec.facade_router != expected_router {
        return Err(format!(
            "policy/arguments: action '{action}' is not allowed on router '{router}'"
        ));
    }

    match spec.tier {
        ToolTier::ReadOnly | ToolTier::SessionInternal => Ok(spec.name.to_owned()),
        ToolTier::Workflow => {
            if policy.allow_workflows {
                Ok(spec.name.to_owned())
            } else {
                Err(format!(
                    "policy/launch_grant: workflow action '{clean}' requires --allow-workflows"
                ))
            }
        }
        ToolTier::Mutation
        | ToolTier::Composition
        | ToolTier::WorkspaceShape
        | ToolTier::Ingest => {
            if !policy.allow_mutations {
                return Err("policy/launch_grant: mutations are disabled".to_owned());
            }
            Ok(spec.name.to_owned())
        }
        ToolTier::Cognitive => {
            if policy.allow_cognitive {
                Ok(spec.name.to_owned())
            } else {
                Err(
                    "policy/launch_grant: cognitive analytics tools require --allow-cognitive"
                        .to_owned(),
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ToolsMode;

    #[test]
    fn facade_catalog_scales_between_2_and_4_routers_and_enforces_effect_separation() {
        let ro = build_facade_catalog(&LaunchPolicy {
            tools_mode: ToolsMode::Facade,
            ..LaunchPolicy::default()
        });
        assert_eq!(ro.len(), 2); // tb_query, tb_help
        for t in &ro {
            let ann = t.annotations.as_ref().expect("annotations required");
            assert_eq!(ann.read_only_hint, Some(true));
            assert_eq!(ann.destructive_hint, Some(false));
            assert_eq!(ann.idempotent_hint, Some(true));
            assert_eq!(ann.open_world_hint, Some(false));
        }

        let full = build_facade_catalog(&LaunchPolicy {
            tools_mode: ToolsMode::Facade,
            allow_mutations: true,
            allow_cognitive: true,
            ..LaunchPolicy::default()
        });
        assert_eq!(full.len(), 4); // tb_query, tb_help, tb_mutate, tb_analyze
        let mut_router = full
            .iter()
            .find(|t| t.name.as_ref() == "tb_mutate")
            .unwrap();
        let mut_ann = mut_router.annotations.as_ref().unwrap();
        assert_eq!(mut_ann.read_only_hint, Some(false));
        assert_eq!(mut_ann.destructive_hint, Some(true));
        assert_eq!(mut_ann.idempotent_hint, Some(false));
        assert_eq!(mut_ann.open_world_hint, Some(false));

        let analyze_router = full
            .iter()
            .find(|t| t.name.as_ref() == "tb_analyze")
            .unwrap();
        let an_ann = analyze_router.annotations.as_ref().unwrap();
        // tb_record_decision & tb_record_feedback mutate state non-destructively.
        assert_eq!(an_ann.read_only_hint, Some(false));
        assert_eq!(an_ann.destructive_hint, Some(false));
        assert_eq!(an_ann.idempotent_hint, Some(false));
        assert_eq!(an_ann.open_world_hint, Some(false));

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
            tools_mode: ToolsMode::Facade,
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
