//! MCP 2.0 `completion/complete` handler (`TwoBrainMcp::complete`).
//!
//! Completes resource template arguments (`2brain://{repo}/{path}`) and prompt
//! arguments while strictly enforcing `EgressPolicy` and Rule #18 repository
//! isolation (revoked repositories never appear as completion suggestions).

use rmcp::ErrorData as McpError;
use rmcp::model::{
    ArgumentInfo, CompleteRequestParams, CompleteResult, CompletionContext, CompletionInfo,
    Reference,
};
use serde_json::{Map, Value};

use crate::TwoBrainMcp;

const NOTE_TEMPLATE_URI: &str = "2brain://{repo}/{path}";

pub(crate) fn handle_complete(
    mcp: &TwoBrainMcp,
    request: CompleteRequestParams,
) -> Result<CompleteResult, McpError> {
    mcp.require_egress_allowed()?;
    match &request.r#ref {
        Reference::Resource(res) if res.uri == NOTE_TEMPLATE_URI => {
            complete_note_template(mcp, &request.argument, request.context.as_ref())
        }
        Reference::Prompt(prompt) => complete_prompt(mcp, &prompt.name, &request.argument),
        _ => Ok(CompleteResult::default()),
    }
}

fn is_repo_visible(mcp: &TwoBrainMcp, repo: &str) -> bool {
    !mcp.policy
        .egress
        .as_ref()
        .is_some_and(|e| e.is_repo_revoked(repo))
}

fn visible_repos(mcp: &TwoBrainMcp) -> Vec<String> {
    if let Some(snap) = mcp.dispatcher.local_snapshot() {
        return snap
            .members
            .keys()
            .filter(|r| is_repo_visible(mcp, r))
            .cloned()
            .collect();
    }
    let Ok(val) = mcp.dispatcher.call_read("repos", &Map::new()) else {
        return Vec::new();
    };
    val.get("repos")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item.get("name").and_then(Value::as_str))
                .filter(|r| is_repo_visible(mcp, r))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn visible_paths_from_ipc(mcp: &TwoBrainMcp, repo_filter: Option<&str>) -> Vec<String> {
    let mut args = Map::new();
    if let Some(r) = repo_filter {
        args.insert("repo".into(), Value::String(r.to_owned()));
    }
    args.insert("limit".into(), Value::from(500u64));
    let Ok(val) = mcp.dispatcher.call_read("files", &args) else {
        return Vec::new();
    };
    val.get("files")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let repo = item.get("repo").and_then(Value::as_str)?;
                    let path = item.get("path").and_then(Value::as_str)?;
                    is_repo_visible(mcp, repo).then(|| path.to_owned())
                })
                .collect()
        })
        .unwrap_or_default()
}

fn visible_paths(mcp: &TwoBrainMcp, repo_filter: Option<&str>) -> Vec<String> {
    if let Some(r) = repo_filter
        && !is_repo_visible(mcp, r)
    {
        return Vec::new();
    }
    if let Some(snap) = mcp.dispatcher.local_snapshot() {
        return snap
            .files
            .keys()
            .filter(|loc| is_repo_visible(mcp, &loc.repo))
            .filter(|loc| repo_filter.is_none_or(|r| loc.repo == r))
            .map(|loc| loc.path.clone())
            .collect();
    }
    visible_paths_from_ipc(mcp, repo_filter)
}

fn build_paginated_result(
    candidates: Vec<String>,
    prefix: &str,
) -> Result<CompleteResult, McpError> {
    let prefix_lower = prefix.to_ascii_lowercase();
    let mut matched: Vec<String> = candidates
        .into_iter()
        .filter(|c| c.to_ascii_lowercase().starts_with(&prefix_lower))
        .collect();
    matched.sort();
    matched.dedup();

    let total = u32::try_from(matched.len()).unwrap_or(u32::MAX);
    let has_more = matched.len() > CompletionInfo::MAX_VALUES;
    matched.truncate(CompletionInfo::MAX_VALUES);
    let info = CompletionInfo::with_pagination(matched, Some(total), has_more)
        .map_err(|e| McpError::internal_error(e, None))?;
    Ok(CompleteResult::new(info))
}

fn complete_note_template(
    mcp: &TwoBrainMcp,
    argument: &ArgumentInfo,
    context: Option<&CompletionContext>,
) -> Result<CompleteResult, McpError> {
    match argument.name.as_str() {
        "repo" => build_paginated_result(visible_repos(mcp), &argument.value),
        "path" => {
            let repo_ctx = context
                .and_then(|c| c.get_argument("repo"))
                .map(String::as_str);
            build_paginated_result(visible_paths(mcp, repo_ctx), &argument.value)
        }
        _ => Ok(CompleteResult::default()),
    }
}

fn complete_prompt(
    mcp: &TwoBrainMcp,
    prompt_name: &str,
    argument: &ArgumentInfo,
) -> Result<CompleteResult, McpError> {
    let valid_arg = matches!(
        (prompt_name, argument.name.as_str()),
        ("recall", "question") | ("intake", "record") | ("handoff", "state")
    );
    if !valid_arg {
        return Ok(CompleteResult::default());
    }
    build_paginated_result(visible_paths(mcp, None), &argument.value)
}
