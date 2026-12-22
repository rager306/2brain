//! Declarative CLI `--json` contract introspection (`2brain schema [COMMAND...] [--json]`).
//!
//! Eliminates schema guesswork for agents and shell pipelines by advertising exact top-level keys,
//! optional top-level keys, nested `key_paths`, payload `schema_version`, and copy-pasteable `jq`
//! selectors (`2brain.cli-schema/v1`).

use serde::Serialize;

pub const CLI_SCHEMA_VERSION: &str = "2brain.cli-schema/v1";

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct CliFlagSpec {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub long: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub short: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    pub takes_value: bool,
    pub required: bool,
    pub help: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct CliPositionalSpec {
    pub name: String,
    pub required: bool,
    pub help: String,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct CliFieldSpec {
    pub path: &'static str,
    pub kind: &'static str,
    pub optional: bool,
    pub description: &'static str,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct CliCommandSchema {
    pub command: &'static str,
    pub payload_schema_version: Option<&'static str>,
    pub root_kind: &'static str,
    pub top_level_keys: &'static [&'static str],
    pub optional_top_level_keys: &'static [&'static str],
    pub key_paths: &'static [CliFieldSpec],
    pub example_jq: &'static str,
}

#[derive(Clone, Debug, Serialize)]
pub struct CliCommandSchemaView {
    pub command: &'static str,
    pub payload_schema_version: Option<&'static str>,
    pub root_kind: &'static str,
    pub top_level_keys: &'static [&'static str],
    pub optional_top_level_keys: &'static [&'static str],
    pub key_paths: &'static [CliFieldSpec],
    pub example_jq: &'static str,
    pub flags: Vec<CliFlagSpec>,
    pub positionals: Vec<CliPositionalSpec>,
}

mod analytics;
mod core;
mod experiments;
#[cfg(feature = "gardener")]
mod gardener;
mod ingest_enrich;
mod sleep_extract;
mod workflows;

/// Ordered declarative groups of JSON-capable CLI command schemas.
pub const SCHEMA_GROUPS: &[&[CliCommandSchema]] = &[
    core::SCHEMAS,
    analytics::SCHEMAS,
    workflows::SCHEMAS,
    experiments::SCHEMAS,
    ingest_enrich::SCHEMAS,
    #[cfg(feature = "gardener")]
    gardener::SCHEMAS,
    sleep_extract::SCHEMAS,
];

/// Iterate over every active JSON-capable CLI command schema in canonical declaration order.
pub fn all_schemas() -> impl Iterator<Item = &'static CliCommandSchema> {
    SCHEMA_GROUPS.iter().copied().flatten()
}

/// Normalize user command selector tokens (e.g. `["experiment", "replay-ranker"]`,
/// `["experiment/replay-ranker"]`, or `["experiment:replay-ranker"]`) into canonical
/// space-separated lowercase form.
#[must_use]
pub fn normalize_command_selector(tokens: &[String]) -> String {
    tokens
        .iter()
        .flat_map(|t| t.split([' ', '/', ':']))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

#[must_use]
pub fn find_command_schema(selector: &str) -> Option<&'static CliCommandSchema> {
    all_schemas().find(|s| s.command == selector)
}

/// Walk `root` along space-separated command segments (e.g. `"experiment replay-ranker"`) to
/// resolve the live `clap::Command` node for runtime flag/positional introspection.
#[must_use]
pub fn resolve_clap_subcommand<'a>(
    root: &'a clap::Command,
    selector: &str,
) -> Option<&'a clap::Command> {
    let mut cur = root;
    for seg in selector.split_whitespace() {
        cur = cur.find_subcommand(seg)?;
    }
    Some(cur)
}

fn is_skipped_clap_arg(arg: &clap::Arg) -> bool {
    let id = arg.get_id().as_str();
    arg.is_hide_set() || matches!(id, "help" | "version")
}

fn push_unique_aliases(
    aliases: &mut Vec<String>,
    primary: Option<&str>,
    candidates: impl Iterator<Item = String>,
) {
    for formatted in candidates {
        if primary != Some(formatted.as_str()) && !aliases.contains(&formatted) {
            aliases.push(formatted);
        }
    }
}

fn extract_flag_spec(arg: &clap::Arg, required: bool, help: String) -> CliFlagSpec {
    let long = arg.get_long().map(|l| format!("--{l}"));
    let short = arg.get_short().map(|s| format!("-{s}"));
    let mut aliases = Vec::new();
    if let Some(long_aliases) = arg.get_all_aliases() {
        push_unique_aliases(
            &mut aliases,
            long.as_deref(),
            long_aliases.into_iter().map(|a| format!("--{a}")),
        );
    }
    if let Some(short_aliases) = arg.get_all_short_aliases() {
        push_unique_aliases(
            &mut aliases,
            short.as_deref(),
            short_aliases.into_iter().map(|a| format!("-{a}")),
        );
    }
    CliFlagSpec {
        long,
        short,
        aliases,
        takes_value: arg.get_action().takes_values(),
        required,
        help,
    }
}

/// Extract non-hidden flags and positional arguments directly from a live `clap::Command`
/// (excluding synthetic `help` / `version` flags).
#[must_use]
pub fn extract_clap_args(cmd: &clap::Command) -> (Vec<CliFlagSpec>, Vec<CliPositionalSpec>) {
    let mut flags = Vec::new();
    let mut positionals = Vec::new();

    for arg in cmd.get_arguments() {
        if is_skipped_clap_arg(arg) {
            continue;
        }
        let help = arg.get_help().map(ToString::to_string).unwrap_or_default();
        let required = arg.is_required_set();
        if arg.is_positional() {
            positionals.push(CliPositionalSpec {
                name: arg.get_id().as_str().to_owned(),
                required,
                help,
            });
        } else {
            flags.push(extract_flag_spec(arg, required, help));
        }
    }

    (flags, positionals)
}

#[must_use]
pub fn build_schema_view(
    root_cmd: &clap::Command,
    spec: &'static CliCommandSchema,
) -> CliCommandSchemaView {
    let (flags, positionals) = resolve_clap_subcommand(root_cmd, spec.command)
        .map(extract_clap_args)
        .unwrap_or_default();
    CliCommandSchemaView {
        command: spec.command,
        payload_schema_version: spec.payload_schema_version,
        root_kind: spec.root_kind,
        top_level_keys: spec.top_level_keys,
        optional_top_level_keys: spec.optional_top_level_keys,
        key_paths: spec.key_paths,
        example_jq: spec.example_jq,
        flags,
        positionals,
    }
}

fn format_field_line(field: &CliFieldSpec) -> String {
    if field.optional {
        format!("{} ({}, optional)", field.path, field.kind)
    } else {
        format!("{} ({})", field.path, field.kind)
    }
}

fn print_all_schema_fields() {
    for s in all_schemas() {
        for f in s.key_paths {
            println!("{}\t{}", s.command, format_field_line(f));
        }
    }
}

fn print_all_schemas_table() {
    println!("2brain CLI JSON schemas ({CLI_SCHEMA_VERSION})");
    println!(
        "  {:<28} {:<30} {:<8} TOP-LEVEL KEYS",
        "COMMAND", "PAYLOAD SCHEMA", "ROOT"
    );
    for s in all_schemas() {
        println!(
            "  {:<28} {:<30} {:<8} {}",
            s.command,
            s.payload_schema_version.unwrap_or("-"),
            s.root_kind,
            s.top_level_keys.join(", ")
        );
    }
    println!(
        "\nTip: run `2brain schema <command>` (e.g. `2brain schema doctor`) or `2brain schema <command> --fields` for compact field contracts."
    );
}

fn print_all_schemas(built_root: &clap::Command, as_json: bool, as_fields: bool) {
    if as_fields {
        print_all_schema_fields();
        return;
    }
    if !as_json {
        print_all_schemas_table();
        return;
    }
    let views: Vec<CliCommandSchemaView> = all_schemas()
        .map(|s| build_schema_view(built_root, s))
        .collect();
    let payload = serde_json::json!({
        "schema_version": CLI_SCHEMA_VERSION,
        "commands": views,
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&payload).expect("json serialization")
    );
}

fn print_single_schema(
    built_root: &clap::Command,
    spec: &'static CliCommandSchema,
    as_fields: bool,
) {
    if as_fields {
        for f in spec.key_paths {
            println!("{}", format_field_line(f));
        }
        return;
    }
    let view = build_schema_view(built_root, spec);
    let payload = serde_json::json!({
        "schema_version": CLI_SCHEMA_VERSION,
        "command": view.command,
        "payload_schema_version": view.payload_schema_version,
        "root_kind": view.root_kind,
        "top_level_keys": view.top_level_keys,
        "optional_top_level_keys": view.optional_top_level_keys,
        "key_paths": view.key_paths,
        "example_jq": view.example_jq,
        "flags": view.flags,
        "positionals": view.positionals,
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&payload).expect("json serialization")
    );
}

pub fn run_schema_command(
    root_cmd: &clap::Command,
    command: &[String],
    as_json: bool,
    as_fields: bool,
) {
    // Ensure clap propagates any global flags/subcommand metadata before introspection (NB4).
    let mut built_root = root_cmd.clone();
    built_root.build();

    if command.is_empty() {
        print_all_schemas(&built_root, as_json, as_fields);
        return;
    }

    let normalized = normalize_command_selector(command);
    let Some(spec) = find_command_schema(&normalized) else {
        let available: Vec<&str> = all_schemas().map(|s| s.command).collect();
        eprintln!(
            "error: unknown schema command '{normalized}'\navailable commands: {}",
            available.join(", ")
        );
        std::process::exit(2);
    };
    print_single_schema(&built_root, spec, as_fields);
}
