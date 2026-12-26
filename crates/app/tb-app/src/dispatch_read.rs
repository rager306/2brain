//! Read-verb dispatch helpers for FPA-enabled `search`, `context`, and `wakeup`.

use serde_json::Value;

use crate::{App, AppError, ContextOptions, ContextStrategy, WorkspaceStore};

pub(crate) fn parse_fpa_options(args: &serde_json::Map<String, Value>) -> crate::FpaOptions {
    crate::FpaOptions {
        include_historical: args
            .get("include_historical")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        exclude_proposed: args
            .get("exclude_proposed")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    }
}

pub(crate) fn dispatch_search<W: WorkspaceStore>(
    app: &App<W>,
    args: &serde_json::Map<String, Value>,
) -> Result<Value, AppError> {
    let query = args
        .get("query")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::InvalidArguments("'query' is required".into()))?;
    let opt_str = |k: &str| {
        args.get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    };
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .map_or(20, |v| usize::try_from(v).unwrap_or(usize::MAX))
        .clamp(1, 200);
    let offset = args
        .get("offset")
        .and_then(Value::as_u64)
        .map_or(0, |v| usize::try_from(v).unwrap_or(usize::MAX));
    app.search_with_fpa_options(
        query,
        opt_str("repo"),
        args.get("exact").and_then(Value::as_bool).unwrap_or(false),
        args.get("min_should_match")
            .and_then(Value::as_u64)
            .map(|n| usize::try_from(n).unwrap_or(usize::MAX)),
        opt_str("as_of"),
        args.get("ignore_freshness")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        parse_fpa_options(args),
        limit,
        offset,
    )
}

pub(crate) fn dispatch_context<W: WorkspaceStore>(
    app: &App<W>,
    args: &serde_json::Map<String, Value>,
) -> Result<Value, AppError> {
    let opt_str = |k: &str| {
        args.get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    };
    let query =
        opt_str("query").ok_or_else(|| AppError::InvalidArguments("'query' is required".into()))?;
    let strategy = match opt_str("strategy") {
        Some(raw) => ContextStrategy::parse(raw)?,
        None => ContextStrategy::V2,
    };
    let parsed_criterion: Option<tb_cognition::CriterionSpec> =
        match args.get("criterion") {
            None | Some(Value::Null) => None,
            Some(raw) => Some(serde_json::from_value(raw.clone()).map_err(|e| {
                AppError::InvalidArguments(format!("invalid 'criterion' object: {e}"))
            })?),
        };
    app.context_with_fpa(
        ContextOptions {
            query,
            repo: opt_str("repo"),
            max_notes: args
                .get("max_notes")
                .and_then(Value::as_u64)
                .map_or(5, |v| usize::try_from(v).unwrap_or(usize::MAX)),
            max_chars_per_note: args
                .get("max_chars_per_note")
                .and_then(Value::as_u64)
                .map_or(1200, |v| usize::try_from(v).unwrap_or(usize::MAX)),
            max_tokens: args
                .get("max_tokens")
                .and_then(Value::as_u64)
                .map(|n| usize::try_from(n).unwrap_or(usize::MAX)),
            if_none_match: opt_str("if_none_match"),
            strategy,
            criterion: parsed_criterion.as_ref(),
            as_of: opt_str("as_of"),
        },
        parse_fpa_options(args),
    )
}

fn opt_strict_usize(
    args: &serde_json::Map<String, Value>,
    key: &str,
    default: usize,
) -> Result<usize, AppError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => v
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| {
                AppError::InvalidArguments(format!("'{key}' must be a non-negative integer"))
            }),
    }
}

fn opt_strict_bool(
    args: &serde_json::Map<String, Value>,
    key: &str,
    default: bool,
) -> Result<bool, AppError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => v
            .as_bool()
            .ok_or_else(|| AppError::InvalidArguments(format!("'{key}' must be a boolean"))),
    }
}

pub(crate) fn dispatch_wakeup<W: WorkspaceStore>(
    app: &App<W>,
    args: &serde_json::Map<String, Value>,
) -> Result<Value, AppError> {
    let max_tokens = opt_strict_usize(args, "max_tokens", 500)?.clamp(128, 4_000);
    let dirty_paths = match args.get("dirty_paths") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(arr)) => arr
            .iter()
            .map(|item| {
                item.as_str().map(ToOwned::to_owned).ok_or_else(|| {
                    AppError::InvalidArguments("'dirty_paths' entries must be strings".into())
                })
            })
            .collect::<Result<Vec<_>, _>>()?,
        Some(_) => {
            return Err(AppError::InvalidArguments(
                "'dirty_paths' must be an array of repo-relative path strings".into(),
            ));
        }
    };
    let max_recall_items =
        opt_strict_usize(args, "max_recall_items", crate::DEFAULT_WAKEUP_RECALL_ITEMS)?;
    let max_recall_bytes =
        opt_strict_usize(args, "max_recall_bytes", crate::DEFAULT_WAKEUP_RECALL_BYTES)?;
    let include_historical = opt_strict_bool(args, "include_historical", false)?;
    let repo_filter = args
        .get("repo")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    app.wakeup_with_options(crate::WakeupOptions {
        max_tokens,
        repo_filter,
        dirty_paths: &dirty_paths,
        max_recall_items,
        max_recall_bytes,
        include_historical,
    })
}
