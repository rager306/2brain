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

pub static CLI_SCHEMAS: &[CliCommandSchema] = &[
    CliCommandSchema {
        command: "info",
        payload_schema_version: Some("2brain.info/v1"),
        root_kind: "object",
        top_level_keys: &[
            "schema_version",
            "version",
            "license",
            "architecture",
            "protocol",
            "features",
            "mcp_catalog",
        ],
        optional_top_level_keys: &[],
        key_paths: &[
            CliFieldSpec {
                path: "schema_version",
                kind: "string",
                optional: false,
                description: "Info schema version ('2brain.info/v1')",
            },
            CliFieldSpec {
                path: "version",
                kind: "string",
                optional: false,
                description: "2brain semver release string",
            },
            CliFieldSpec {
                path: "license",
                kind: "string",
                optional: false,
                description: "SPDX license identifier",
            },
            CliFieldSpec {
                path: "architecture",
                kind: "string",
                optional: false,
                description: "Crate & binary architecture summary",
            },
            CliFieldSpec {
                path: "protocol",
                kind: "string",
                optional: false,
                description: "Supported MCP protocol and SEP extensions",
            },
            CliFieldSpec {
                path: "features",
                kind: "array",
                optional: false,
                description: "Enabled optional compile-time feature flags",
            },
            CliFieldSpec {
                path: "mcp_catalog.readonly",
                kind: "integer",
                optional: false,
                description: "Read-only MCP tool count",
            },
            CliFieldSpec {
                path: "mcp_catalog.mutations",
                kind: "integer",
                optional: false,
                description: "Core mutation MCP tool count",
            },
            CliFieldSpec {
                path: "mcp_catalog.composition",
                kind: "integer",
                optional: false,
                description: "Repository dependency mutation MCP tool count",
            },
            CliFieldSpec {
                path: "mcp_catalog.workspace_shape",
                kind: "integer",
                optional: false,
                description: "Workspace member mutation MCP tool count",
            },
            CliFieldSpec {
                path: "mcp_catalog.core_total",
                kind: "integer",
                optional: false,
                description: "Core MCP tool count",
            },
            CliFieldSpec {
                path: "mcp_catalog.ingest",
                kind: "integer",
                optional: false,
                description: "Ingest MCP tool count",
            },
            CliFieldSpec {
                path: "mcp_catalog.cognitive",
                kind: "integer",
                optional: false,
                description: "Cognitive analytics MCP tool count",
            },
            CliFieldSpec {
                path: "mcp_catalog.workflows",
                kind: "integer",
                optional: false,
                description: "Durable workflow MCP tool count",
            },
            CliFieldSpec {
                path: "mcp_catalog.session_internal",
                kind: "integer",
                optional: false,
                description: "Session-internal utility tool count",
            },
            CliFieldSpec {
                path: "mcp_catalog.advertised_max",
                kind: "integer",
                optional: false,
                description: "Maximum advertised MCP tool count across all tiers",
            },
            CliFieldSpec {
                path: "mcp_catalog.total_specs",
                kind: "integer",
                optional: false,
                description: "Total declarative entries in TOOL_CATALOG",
            },
        ],
        example_jq: "2brain info --json | jq '{version, tools: .mcp_catalog}'",
    },
    CliCommandSchema {
        command: "init",
        payload_schema_version: Some("2brain.init/v1"),
        root_kind: "object",
        top_level_keys: &[
            "schema_version",
            "workspace",
            "member_slug",
            "created_files",
            "git_initialized",
            "overwritten",
        ],
        optional_top_level_keys: &["in_repo"],
        key_paths: &[
            CliFieldSpec {
                path: "schema_version",
                kind: "string",
                optional: false,
                description: "Init report schema ('2brain.init/v1')",
            },
            CliFieldSpec {
                path: "workspace",
                kind: "string",
                optional: false,
                description: "Resolved workspace root directory path",
            },
            CliFieldSpec {
                path: "member_slug",
                kind: "string",
                optional: false,
                description: "Validated primary member repository slug",
            },
            CliFieldSpec {
                path: "created_files",
                kind: "array",
                optional: false,
                description: "Sorted list of scaffolded relative file paths written",
            },
            CliFieldSpec {
                path: "git_initialized",
                kind: "boolean",
                optional: false,
                description: "Whether `git init` was executed for this workspace",
            },
            CliFieldSpec {
                path: "overwritten",
                kind: "boolean",
                optional: false,
                description: "Whether existing scaffold files were overwritten under `--force`",
            },
            CliFieldSpec {
                path: "in_repo",
                kind: "boolean",
                optional: true,
                description: "Present and true when initialized via `--in-repo` under `.2brain/memory/`",
            },
        ],
        example_jq: "2brain init ./my-vault --json | jq '{workspace, member_slug, git_initialized}'",
    },
    CliCommandSchema {
        command: "wakeup",
        payload_schema_version: None,
        root_kind: "object",
        top_level_keys: &["wakeup"],
        optional_top_level_keys: &[],
        key_paths: &[
            CliFieldSpec {
                path: "wakeup.generation",
                kind: "integer",
                optional: false,
                description: "Snapshot generation counter",
            },
            CliFieldSpec {
                path: "wakeup.max_tokens",
                kind: "integer",
                optional: false,
                description: "Requested token budget ceiling",
            },
            CliFieldSpec {
                path: "wakeup.estimated_tokens",
                kind: "integer",
                optional: false,
                description: "Estimated tokens of rendered digest",
            },
            CliFieldSpec {
                path: "wakeup.truncated",
                kind: "boolean",
                optional: false,
                description: "Whether the digest was truncated to fit max_tokens",
            },
            CliFieldSpec {
                path: "wakeup.digest",
                kind: "string",
                optional: false,
                description: "Cold-start Markdown digest",
            },
            CliFieldSpec {
                path: "wakeup.governance.open_corrections_count",
                kind: "integer",
                optional: true,
                description: "Count of open tb-govern correction.open notes (present only when governance items exist)",
            },
            CliFieldSpec {
                path: "wakeup.governance.open_findings_count",
                kind: "integer",
                optional: true,
                description: "Count of open tb-govern finding.open notes (present only when governance items exist)",
            },
            CliFieldSpec {
                path: "wakeup.governance.top_corrections",
                kind: "array",
                optional: true,
                description: "Top open tb-govern correction.open summaries (present only when governance items exist)",
            },
            CliFieldSpec {
                path: "wakeup.matched_notes",
                kind: "array",
                optional: true,
                description: "FPA-filtered path-matched recall entries for `--dirty-paths` (omitted when `--dirty-paths` is absent)",
            },
        ],
        example_jq: "2brain wakeup /path/to/vault --json | jq -r '.wakeup.digest'",
    },
    CliCommandSchema {
        command: "check",
        payload_schema_version: None,
        root_kind: "object",
        top_level_keys: &[
            "repo",
            "elapsed_ms",
            "corpus",
            "diagnostics",
            "graph_shape",
            "graph_health",
            "descriptions",
        ],
        optional_top_level_keys: &[],
        key_paths: &[
            CliFieldSpec {
                path: "repo",
                kind: "string",
                optional: false,
                description: "Primary workspace or repository name",
            },
            CliFieldSpec {
                path: "elapsed_ms",
                kind: "number",
                optional: false,
                description: "Wall-clock duration in milliseconds",
            },
            CliFieldSpec {
                path: "corpus.markdown_files",
                kind: "integer",
                optional: false,
                description: "Total indexed markdown files",
            },
            CliFieldSpec {
                path: "corpus.types_loaded",
                kind: "integer",
                optional: false,
                description: "Total schema type definitions loaded",
            },
            CliFieldSpec {
                path: "diagnostics.schema",
                kind: "integer",
                optional: false,
                description: "Schema/frontmatter diagnostic count",
            },
            CliFieldSpec {
                path: "diagnostics.broken_links",
                kind: "integer",
                optional: false,
                description: "Count of unresolved local links",
            },
            CliFieldSpec {
                path: "diagnostics.ambiguous_links",
                kind: "integer",
                optional: false,
                description: "Count of ambiguous duplicate-stem links",
            },
            CliFieldSpec {
                path: "diagnostics.unresolved_qualified_links",
                kind: "integer",
                optional: false,
                description: "Count of unresolved repo-qualified links",
            },
            CliFieldSpec {
                path: "diagnostics.utf8_errors",
                kind: "integer",
                optional: false,
                description: "Count of invalid UTF-8 file errors",
            },
            CliFieldSpec {
                path: "diagnostics.symlink_refusals",
                kind: "integer",
                optional: false,
                description: "Count of refused escaping symlinks",
            },
            CliFieldSpec {
                path: "graph_shape.node_count",
                kind: "integer",
                optional: false,
                description: "Graph node count",
            },
            CliFieldSpec {
                path: "graph_shape.edge_count",
                kind: "integer",
                optional: false,
                description: "Total directed edge count",
            },
            CliFieldSpec {
                path: "graph_shape.edges_structural",
                kind: "integer",
                optional: false,
                description: "Structural link edge count",
            },
            CliFieldSpec {
                path: "graph_shape.edges_navigational",
                kind: "integer",
                optional: false,
                description: "Navigational link edge count",
            },
            CliFieldSpec {
                path: "graph_shape.components",
                kind: "integer",
                optional: false,
                description: "Weakly connected component count",
            },
            CliFieldSpec {
                path: "graph_shape.largest_component",
                kind: "integer",
                optional: false,
                description: "Node count of largest weakly connected component",
            },
            CliFieldSpec {
                path: "graph_shape.isolated",
                kind: "integer",
                optional: false,
                description: "Zero-degree isolated node count",
            },
            CliFieldSpec {
                path: "graph_shape.no_inbound",
                kind: "integer",
                optional: false,
                description: "Nodes with zero inbound links",
            },
            CliFieldSpec {
                path: "graph_shape.density",
                kind: "number",
                optional: false,
                description: "Directed graph density",
            },
            CliFieldSpec {
                path: "graph_health.directed_cycles",
                kind: "integer",
                optional: false,
                description: "Number of non-trivial directed SCC cycles",
            },
            CliFieldSpec {
                path: "graph_health.dead_ends",
                kind: "integer",
                optional: false,
                description: "Nodes with zero outbound links",
            },
            CliFieldSpec {
                path: "graph_health.sources",
                kind: "integer",
                optional: false,
                description: "Nodes with zero inbound and >= 1 outbound links",
            },
            CliFieldSpec {
                path: "graph_health.bridges",
                kind: "array",
                optional: false,
                description: "Undirected bridge edges",
            },
            CliFieldSpec {
                path: "graph_health.articulation_points",
                kind: "array",
                optional: false,
                description: "Undirected articulation point locators",
            },
            CliFieldSpec {
                path: "graph_health.triangles",
                kind: "integer",
                optional: false,
                description: "Undirected triangle count",
            },
            CliFieldSpec {
                path: "graph_health.transitivity",
                kind: "number",
                optional: false,
                description: "Global graph transitivity coefficient",
            },
            CliFieldSpec {
                path: "descriptions.summary.total",
                kind: "integer",
                optional: false,
                description: "Total audited note descriptions",
            },
            CliFieldSpec {
                path: "descriptions.summary.ok",
                kind: "integer",
                optional: false,
                description: "Healthy note descriptions count",
            },
            CliFieldSpec {
                path: "descriptions.summary.missing",
                kind: "integer",
                optional: false,
                description: "Missing description count",
            },
            CliFieldSpec {
                path: "descriptions.summary.weak",
                kind: "integer",
                optional: false,
                description: "Weak/short description count",
            },
            CliFieldSpec {
                path: "descriptions.summary.stale",
                kind: "integer",
                optional: false,
                description: "Lexically disconnected/stale description count",
            },
            CliFieldSpec {
                path: "descriptions.findings",
                kind: "array",
                optional: false,
                description: "Description audit findings (populated when --audit-descriptions is set)",
            },
        ],
        example_jq: "2brain check /path/to/vault --json | jq '{corpus, diagnostics}'",
    },
    CliCommandSchema {
        command: "doctor",
        payload_schema_version: Some("2brain.doctor/v1"),
        root_kind: "object",
        top_level_keys: &[
            "schema_version",
            "scope_repo",
            "strict",
            "healthy",
            "summary",
            "checks",
            "broken_link_breakdown",
            "placeholder_directories",
            "high_demand_stubs",
            "elapsed_ms",
        ],
        optional_top_level_keys: &["host_fixes_applied", "fix_plan", "apply_result"],
        key_paths: &[
            CliFieldSpec {
                path: "schema_version",
                kind: "string",
                optional: false,
                description: "Doctor report schema ('2brain.doctor/v1')",
            },
            CliFieldSpec {
                path: "scope_repo",
                kind: "string|null",
                optional: false,
                description: "Optional repository filter applied to doctor checks",
            },
            CliFieldSpec {
                path: "strict",
                kind: "boolean",
                optional: false,
                description: "Whether warnings promote to non-zero exit status",
            },
            CliFieldSpec {
                path: "healthy",
                kind: "boolean",
                optional: false,
                description: "True when no blocking issues were found",
            },
            CliFieldSpec {
                path: "summary.total_checks",
                kind: "integer",
                optional: false,
                description: "Total DAG checks evaluated",
            },
            CliFieldSpec {
                path: "summary.passed",
                kind: "integer",
                optional: false,
                description: "Count of passing checks",
            },
            CliFieldSpec {
                path: "summary.warned",
                kind: "integer",
                optional: false,
                description: "Count of warning checks",
            },
            CliFieldSpec {
                path: "summary.errored",
                kind: "integer",
                optional: false,
                description: "Count of error checks",
            },
            CliFieldSpec {
                path: "summary.skipped",
                kind: "integer",
                optional: false,
                description: "Count of skipped or cascade-skipped checks",
            },
            CliFieldSpec {
                path: "summary.safe_fixes_available",
                kind: "integer",
                optional: false,
                description: "Total Tier 1 Safe fixable items across checks",
            },
            CliFieldSpec {
                path: "summary.unsafe_fixes_available",
                kind: "integer",
                optional: false,
                description: "Total Tier 2 Unsafe fixable items across checks",
            },
            CliFieldSpec {
                path: "summary.manual_issues",
                kind: "integer",
                optional: false,
                description: "Total Manual/DisplayOnly issues across checks",
            },
            CliFieldSpec {
                path: "summary.exit_code",
                kind: "integer",
                optional: false,
                description: "Doctor exit status code (0=ok, 1=issues)",
            },
            CliFieldSpec {
                path: "checks",
                kind: "array",
                optional: false,
                description: "Per-check findings array",
            },
            CliFieldSpec {
                path: "broken_link_breakdown",
                kind: "object",
                optional: false,
                description: "Broken link counts grouped by root cause",
            },
            CliFieldSpec {
                path: "placeholder_directories",
                kind: "array",
                optional: false,
                description: "Directories flagged as template/placeholder sources",
            },
            CliFieldSpec {
                path: "high_demand_stubs",
                kind: "array",
                optional: false,
                description: "Missing targets referenced >= 3 times",
            },
            CliFieldSpec {
                path: "elapsed_ms",
                kind: "number",
                optional: false,
                description: "Wall-clock duration in milliseconds",
            },
        ],
        example_jq: "2brain doctor /path/to/vault --json | jq '{healthy, summary}'",
    },
    CliCommandSchema {
        command: "health",
        payload_schema_version: None,
        root_kind: "object",
        top_level_keys: &["health_grade", "elapsed_ms"],
        optional_top_level_keys: &[],
        key_paths: &[
            CliFieldSpec {
                path: "health_grade.grade",
                kind: "string",
                optional: false,
                description: "Letter grade A-F",
            },
            CliFieldSpec {
                path: "health_grade.score",
                kind: "number",
                optional: false,
                description: "Composite health score 0..=100 (field name 'score', not 'composite_score')",
            },
            CliFieldSpec {
                path: "health_grade.node_count",
                kind: "integer",
                optional: false,
                description: "Scoped graph node count",
            },
            CliFieldSpec {
                path: "health_grade.edge_count",
                kind: "integer",
                optional: false,
                description: "Scoped graph edge count",
            },
            CliFieldSpec {
                path: "health_grade.isolated_count",
                kind: "integer",
                optional: false,
                description: "Zero-degree isolated node count",
            },
            CliFieldSpec {
                path: "health_grade.broken_links",
                kind: "integer",
                optional: false,
                description: "Unresolved link count",
            },
            CliFieldSpec {
                path: "health_grade.ambiguous_links",
                kind: "integer",
                optional: false,
                description: "Ambiguous duplicate-stem link count",
            },
            CliFieldSpec {
                path: "health_grade.schema_errors",
                kind: "integer",
                optional: false,
                description: "Schema/frontmatter error count",
            },
            CliFieldSpec {
                path: "health_grade.gini_degree",
                kind: "number",
                optional: false,
                description: "Gini coefficient of degree distribution",
            },
            CliFieldSpec {
                path: "health_grade.max_core",
                kind: "integer",
                optional: false,
                description: "Maximum k-core depth",
            },
            CliFieldSpec {
                path: "health_grade.axes",
                kind: "array",
                optional: false,
                description: "Transparent per-axis scores and weights",
            },
            CliFieldSpec {
                path: "health_grade.omitted_axes",
                kind: "array",
                optional: false,
                description: "Inapplicable axes omitted during re-normalization",
            },
            CliFieldSpec {
                path: "health_grade.top_authorities",
                kind: "array",
                optional: false,
                description: "Top HITS authority/(1+hub) notes",
            },
            CliFieldSpec {
                path: "elapsed_ms",
                kind: "number",
                optional: false,
                description: "Wall-clock duration in milliseconds",
            },
        ],
        example_jq: "2brain health /path/to/vault --json | jq '.health_grade | {grade, score, gini_degree, max_core}'",
    },
    CliCommandSchema {
        command: "surprising",
        payload_schema_version: None,
        root_kind: "object",
        top_level_keys: &["surprising_connections", "elapsed_ms"],
        optional_top_level_keys: &[],
        key_paths: &[
            CliFieldSpec {
                path: "surprising_connections.schema_version",
                kind: "string",
                optional: false,
                description: "Surprising connections schema ('2brain.surprising/v1')",
            },
            CliFieldSpec {
                path: "surprising_connections.community_count",
                kind: "integer",
                optional: false,
                description: "Detected community count",
            },
            CliFieldSpec {
                path: "surprising_connections.connections",
                kind: "array",
                optional: false,
                description: "Ranked rare cross-community bridges",
            },
        ],
        example_jq: "2brain surprising /path/to/vault --json | jq '.surprising_connections.connections[:5]'",
    },
    CliCommandSchema {
        command: "mentions",
        payload_schema_version: None,
        root_kind: "object",
        top_level_keys: &["unlinked_mentions", "elapsed_ms"],
        optional_top_level_keys: &[],
        key_paths: &[
            CliFieldSpec {
                path: "unlinked_mentions.schema_version",
                kind: "string",
                optional: false,
                description: "Unlinked mentions schema ('2brain.unlinked-mentions/v1')",
            },
            CliFieldSpec {
                path: "unlinked_mentions.notes_scanned",
                kind: "integer",
                optional: false,
                description: "Number of scoped non-excluded notes scanned",
            },
            CliFieldSpec {
                path: "unlinked_mentions.notes_excluded",
                kind: "integer",
                optional: false,
                description: "Number of scoped notes excluded by path prefix",
            },
            CliFieldSpec {
                path: "unlinked_mentions.dictionary_phrases",
                kind: "integer",
                optional: false,
                description: "Unambiguous candidate phrases inserted into TokenTrie",
            },
            CliFieldSpec {
                path: "unlinked_mentions.ambiguous_phrases_skipped",
                kind: "integer",
                optional: false,
                description: "Homonym candidate phrases mapping to >1 target skipped",
            },
            CliFieldSpec {
                path: "unlinked_mentions.trie_nodes",
                kind: "integer",
                optional: false,
                description: "Total allocated TokenTrie nodes (bounded by 65536)",
            },
            CliFieldSpec {
                path: "unlinked_mentions.trie_truncated",
                kind: "boolean",
                optional: false,
                description: "Whether TokenTrie hit MAX_TRIE_NODES cap",
            },
            CliFieldSpec {
                path: "unlinked_mentions.filtered_by_max_df",
                kind: "integer",
                optional: false,
                description: "Matches rejected by C4 max_df anti-hub-collapse ceiling",
            },
            CliFieldSpec {
                path: "unlinked_mentions.filtered_by_graph_distance",
                kind: "integer",
                optional: false,
                description: "Matches rejected by min_graph_distance (d < min_distance)",
            },
            CliFieldSpec {
                path: "unlinked_mentions.suppressed_by_negative_memory",
                kind: "integer",
                optional: false,
                description: "Mentions suppressed by matching R12 dismiss/defer decisions",
            },
            CliFieldSpec {
                path: "unlinked_mentions.reopened_questions",
                kind: "integer",
                optional: false,
                description: "Previously dismissed/deferred mentions reopened by endpoint edits",
            },
            CliFieldSpec {
                path: "unlinked_mentions.mentions",
                kind: "array",
                optional: false,
                description: "Ranked hypothesis-only unlinked prose mention candidates",
            },
            CliFieldSpec {
                path: "elapsed_ms",
                kind: "number",
                optional: false,
                description: "Wall-clock duration in milliseconds",
            },
        ],
        example_jq: "2brain mentions /path/to/vault --json | jq '.unlinked_mentions.mentions[:5]'",
    },
    CliCommandSchema {
        command: "duplicates",
        payload_schema_version: None,
        root_kind: "object",
        top_level_keys: &["duplicates", "elapsed_ms"],
        optional_top_level_keys: &[],
        key_paths: &[
            CliFieldSpec {
                path: "duplicates.schema_version",
                kind: "string",
                optional: false,
                description: "Near-duplicate audit schema ('2brain.near-duplicates/v1')",
            },
            CliFieldSpec {
                path: "duplicates.repo_filter",
                kind: "string|null",
                optional: false,
                description: "Repository scope filter applied before MinHash indexing (or null)",
            },
            CliFieldSpec {
                path: "duplicates.notes_indexed",
                kind: "integer",
                optional: false,
                description: "Number of non-empty scoped notes indexed by MinHash + CMS",
            },
            CliFieldSpec {
                path: "duplicates.min_jaccard",
                kind: "number",
                optional: false,
                description: "Minimum estimated Jaccard similarity threshold applied",
            },
            CliFieldSpec {
                path: "duplicates.total_pairs_above_threshold",
                kind: "integer",
                optional: false,
                description: "Total canonical pairs meeting min_jaccard before limit truncation",
            },
            CliFieldSpec {
                path: "duplicates.truncated",
                kind: "boolean",
                optional: false,
                description: "Whether pairs output was truncated by --limit",
            },
            CliFieldSpec {
                path: "duplicates.pairs",
                kind: "array",
                optional: false,
                description: "Ranked canonical near-duplicate pairs (jaccard DESC, a ASC, b ASC)",
            },
            CliFieldSpec {
                path: "elapsed_ms",
                kind: "number",
                optional: false,
                description: "Wall-clock duration in milliseconds",
            },
        ],
        example_jq: "2brain duplicates /path/to/vault --json | jq '.duplicates.pairs[:5]'",
    },
    CliCommandSchema {
        command: "blast-radius",
        payload_schema_version: None,
        root_kind: "object",
        top_level_keys: &["blast_radius", "elapsed_ms"],
        optional_top_level_keys: &[],
        key_paths: &[
            CliFieldSpec {
                path: "blast_radius.target_present",
                kind: "boolean",
                optional: false,
                description: "Whether the target note exists in snapshot",
            },
            CliFieldSpec {
                path: "blast_radius.risk_level",
                kind: "string",
                optional: false,
                description: "Computed risk classification",
            },
            CliFieldSpec {
                path: "blast_radius.requires_risk_ack",
                kind: "boolean",
                optional: false,
                description: "Whether destructive mutations require risk_ack_token",
            },
            CliFieldSpec {
                path: "blast_radius.total_affected",
                kind: "integer",
                optional: false,
                description: "Total reverse-reachable dependents",
            },
        ],
        example_jq: "2brain blast-radius /path/to/vault note.md --json | jq '.blast_radius | {risk_level, total_affected}'",
    },
    CliCommandSchema {
        command: "analyze",
        payload_schema_version: None,
        root_kind: "object",
        top_level_keys: &["topology", "gaps", "elapsed_ms"],
        optional_top_level_keys: &[],
        key_paths: &[
            CliFieldSpec {
                path: "topology.node_count",
                kind: "integer",
                optional: false,
                description: "Analyzed graph node count",
            },
            CliFieldSpec {
                path: "topology.communities.modularity",
                kind: "number",
                optional: false,
                description: "Leiden modularity Q",
            },
            CliFieldSpec {
                path: "topology.top_gateways",
                kind: "array",
                optional: false,
                description: "Top conceptual gateways (betweenness / degree)",
            },
            CliFieldSpec {
                path: "gaps.gaps",
                kind: "array",
                optional: false,
                description: "Dual-layer structural gaps",
            },
        ],
        example_jq: "2brain analyze /path/to/vault --json | jq '{Q: .topology.communities.modularity, gaps: (.gaps.gaps | length)}'",
    },
    CliCommandSchema {
        command: "actualize",
        payload_schema_version: None,
        root_kind: "object",
        top_level_keys: &["actualization", "elapsed_ms"],
        optional_top_level_keys: &[],
        key_paths: &[
            CliFieldSpec {
                path: "actualization.schema_version",
                kind: "string",
                optional: false,
                description: "Actualization report schema ('2brain.actualization/v1')",
            },
            CliFieldSpec {
                path: "actualization.truncated",
                kind: "boolean",
                optional: false,
                description: "Whether items were truncated by --limit",
            },
            CliFieldSpec {
                path: "actualization.summary.total_items",
                kind: "integer",
                optional: false,
                description: "Total queued actualization items",
            },
            CliFieldSpec {
                path: "actualization.summary.safe_auto_apply",
                kind: "integer",
                optional: false,
                description: "Items safe for deterministic automated freshness updates",
            },
            CliFieldSpec {
                path: "actualization.summary.quarantined",
                kind: "integer",
                optional: false,
                description: "Items requiring manual/agent judgment (contradiction, drift, durable cascade)",
            },
            CliFieldSpec {
                path: "actualization.summary.cascade_invalidated",
                kind: "integer",
                optional: false,
                description: "Notes affected by ReTree inbound dependency cascades",
            },
            CliFieldSpec {
                path: "actualization.summary.durable_protected",
                kind: "integer",
                optional: false,
                description: "Durable knowledge types shielded from transient time decay",
            },
            CliFieldSpec {
                path: "actualization.items",
                kind: "array",
                optional: false,
                description: "Prioritized actualization queue entries",
            },
            CliFieldSpec {
                path: "elapsed_ms",
                kind: "number",
                optional: false,
                description: "Wall-clock duration in milliseconds",
            },
        ],
        example_jq: "2brain actualize /path/to/vault --json | jq '.actualization.items[:5]'",
    },
    CliCommandSchema {
        command: "audit-claims",
        payload_schema_version: None,
        root_kind: "object",
        top_level_keys: &["contradiction_audit", "elapsed_ms"],
        optional_top_level_keys: &[],
        key_paths: &[
            CliFieldSpec {
                path: "contradiction_audit.total_conflicts",
                kind: "integer",
                optional: false,
                description: "Detected contradiction count",
            },
            CliFieldSpec {
                path: "contradiction_audit.temporal_summary.total_claims",
                kind: "integer",
                optional: false,
                description: "Total extracted claims",
            },
            CliFieldSpec {
                path: "contradiction_audit.conflicts",
                kind: "array",
                optional: false,
                description: "Conflict details array",
            },
        ],
        example_jq: "2brain audit-claims /path/to/vault --json | jq '.contradiction_audit | {total_conflicts, temporal_summary}'",
    },
    CliCommandSchema {
        command: "fragility",
        payload_schema_version: None,
        root_kind: "object",
        top_level_keys: &["fragility", "elapsed_ms"],
        optional_top_level_keys: &[],
        key_paths: &[
            CliFieldSpec {
                path: "fragility.total_nodes",
                kind: "integer",
                optional: false,
                description: "Total graph nodes",
            },
            CliFieldSpec {
                path: "fragility.articulation_point_count",
                kind: "integer",
                optional: false,
                description: "Count of Tarjan articulation points",
            },
            CliFieldSpec {
                path: "fragility.bridge_edge_count",
                kind: "integer",
                optional: false,
                description: "Count of graph bridge edges",
            },
            CliFieldSpec {
                path: "fragility.fragile_hubs",
                kind: "array",
                optional: false,
                description: "Fragile hubs and map+satellite split hints",
            },
        ],
        example_jq: "2brain fragility /path/to/vault --json | jq '.fragility | {articulation_point_count, overloaded_hub_count}'",
    },
    CliCommandSchema {
        command: "diff",
        payload_schema_version: None,
        root_kind: "object",
        top_level_keys: &["diff", "from_ref", "to_ref", "elapsed_ms"],
        optional_top_level_keys: &[],
        key_paths: &[
            CliFieldSpec {
                path: "from_ref",
                kind: "string",
                optional: false,
                description: "Baseline Git ref",
            },
            CliFieldSpec {
                path: "to_ref",
                kind: "string",
                optional: false,
                description: "Target Git ref or 'WORKTREE'",
            },
            CliFieldSpec {
                path: "diff.added_nodes",
                kind: "array",
                optional: false,
                description: "Added node locators",
            },
            CliFieldSpec {
                path: "diff.removed_nodes",
                kind: "array",
                optional: false,
                description: "Removed node locators",
            },
        ],
        example_jq: "2brain diff /path/to/vault HEAD~1 --json | jq '{from_ref, to_ref, added: (.diff.added_nodes | length)}'",
    },
    CliCommandSchema {
        command: "outcomes status",
        payload_schema_version: None,
        root_kind: "object",
        top_level_keys: &["root", "enabled", "live_records", "total_bytes"],
        optional_top_level_keys: &[],
        key_paths: &[
            CliFieldSpec {
                path: "enabled",
                kind: "boolean",
                optional: false,
                description: "Whether the durable outcome registry is enabled",
            },
            CliFieldSpec {
                path: "live_records",
                kind: "integer",
                optional: false,
                description: "Active outcome record count",
            },
            CliFieldSpec {
                path: "total_bytes",
                kind: "integer",
                optional: false,
                description: "Total registry byte size",
            },
        ],
        example_jq: "2brain outcomes status /path/to/vault --json | jq '{enabled, live_records}'",
    },
    CliCommandSchema {
        command: "backup",
        payload_schema_version: Some("2brain.backup/v1"),
        root_kind: "object",
        top_level_keys: &[
            "workspace",
            "output_dir",
            "schema_version",
            "file_count",
            "total_bytes",
            "manifest_digest",
        ],
        optional_top_level_keys: &[],
        key_paths: &[
            CliFieldSpec {
                path: "schema_version",
                kind: "string",
                optional: false,
                description: "Backup manifest schema version",
            },
            CliFieldSpec {
                path: "file_count",
                kind: "integer",
                optional: false,
                description: "Backed-up regular file count",
            },
            CliFieldSpec {
                path: "manifest_digest",
                kind: "string",
                optional: false,
                description: "SHA-256 hex digest of manifest.sha256.json",
            },
        ],
        example_jq: "2brain backup /path/to/vault --out /tmp/bak --json | jq '{file_count, manifest_digest}'",
    },
    CliCommandSchema {
        command: "restore",
        payload_schema_version: None,
        root_kind: "object",
        top_level_keys: &[
            "backup_dir",
            "target_dir",
            "manifest_digest",
            "restored_files",
            "restored_bytes",
            "verified_workspace_files",
            "verified_workspace_types",
            "verified_workspace_diagnostics",
        ],
        optional_top_level_keys: &[],
        key_paths: &[
            CliFieldSpec {
                path: "restored_files",
                kind: "integer",
                optional: false,
                description: "Restored regular file count",
            },
            CliFieldSpec {
                path: "verified_workspace_files",
                kind: "integer",
                optional: false,
                description: "Verified markdown notes loaded from restored workspace",
            },
        ],
        example_jq: "2brain restore /tmp/bak --to /tmp/restored --json | jq '{restored_files, verified_workspace_files}'",
    },
    CliCommandSchema {
        command: "task create",
        payload_schema_version: Some("2brain.task-packet/v1"),
        root_kind: "object",
        top_level_keys: &[
            "schema_version",
            "task_id",
            "revision",
            "title",
            "status",
            "criterion_revision",
            "scope_repos",
            "obligations",
            "budget",
            "completed_steps",
            "unchecked_steps",
            "rejected_routes",
            "pending_operations",
            "evidence_digests",
            "updated_by",
            "updated_unix",
        ],
        optional_top_level_keys: &[],
        key_paths: &[
            CliFieldSpec {
                path: "schema_version",
                kind: "string",
                optional: false,
                description: "TaskPacket schema ('2brain.task-packet/v1')",
            },
            CliFieldSpec {
                path: "task_id",
                kind: "string",
                optional: false,
                description: "Stable task identifier",
            },
            CliFieldSpec {
                path: "revision",
                kind: "integer",
                optional: false,
                description: "Monotonic CAS revision number",
            },
            CliFieldSpec {
                path: "status",
                kind: "string",
                optional: false,
                description: "Task lifecycle state",
            },
        ],
        example_jq: "2brain task create /path/to/vault --id t1 --title 'Audit' --json | jq '{task_id, revision, status}'",
    },
    CliCommandSchema {
        command: "task show",
        payload_schema_version: Some("2brain.task-packet/v1"),
        root_kind: "object",
        top_level_keys: &[
            "schema_version",
            "task_id",
            "revision",
            "title",
            "status",
            "criterion_revision",
            "scope_repos",
            "obligations",
            "budget",
            "completed_steps",
            "unchecked_steps",
            "rejected_routes",
            "pending_operations",
            "evidence_digests",
            "updated_by",
            "updated_unix",
        ],
        optional_top_level_keys: &[],
        key_paths: &[
            CliFieldSpec {
                path: "task_id",
                kind: "string",
                optional: false,
                description: "Task identifier",
            },
            CliFieldSpec {
                path: "revision",
                kind: "integer",
                optional: false,
                description: "Current CAS revision",
            },
            CliFieldSpec {
                path: "budget.spent_actions",
                kind: "integer",
                optional: false,
                description: "Spent action count",
            },
        ],
        example_jq: "2brain task show /path/to/vault t1 --json | jq '{task_id, revision, status, budget}'",
    },
    CliCommandSchema {
        command: "task list",
        payload_schema_version: None,
        root_kind: "array",
        top_level_keys: &[],
        optional_top_level_keys: &[],
        key_paths: &[
            CliFieldSpec {
                path: "[].task_id",
                kind: "string",
                optional: true,
                description: "Task identifier of each listed TaskPacket",
            },
            CliFieldSpec {
                path: "[].status",
                kind: "string",
                optional: true,
                description: "Task status of each listed TaskPacket",
            },
        ],
        example_jq: "2brain task list /path/to/vault --json | jq 'map({task_id, revision, status})'",
    },
    CliCommandSchema {
        command: "task checkpoint",
        payload_schema_version: Some("2brain.task-packet/v1"),
        root_kind: "object",
        top_level_keys: &[
            "schema_version",
            "task_id",
            "revision",
            "title",
            "status",
            "criterion_revision",
            "scope_repos",
            "obligations",
            "budget",
            "completed_steps",
            "unchecked_steps",
            "rejected_routes",
            "pending_operations",
            "evidence_digests",
            "updated_by",
            "updated_unix",
        ],
        optional_top_level_keys: &[],
        key_paths: &[
            CliFieldSpec {
                path: "task_id",
                kind: "string",
                optional: false,
                description: "Checkpointed task identifier",
            },
            CliFieldSpec {
                path: "revision",
                kind: "integer",
                optional: false,
                description: "Incremented CAS revision",
            },
        ],
        example_jq: "2brain task checkpoint /path/to/vault --expected-revision 1 --packet pkt.json --json | jq '{task_id, revision}'",
    },
    CliCommandSchema {
        command: "task next-step",
        payload_schema_version: Some("2brain.investigation-step/v1"),
        root_kind: "object",
        top_level_keys: &[
            "schema_version",
            "task_id",
            "task_revision",
            "source_generation",
            "decision",
            "active_obligations",
            "unmet_obligations",
            "budget",
        ],
        optional_top_level_keys: &["route", "fingerprint", "stop_reason"],
        key_paths: &[
            CliFieldSpec {
                path: "schema_version",
                kind: "string",
                optional: false,
                description: "Investigation step schema ('2brain.investigation-step/v1')",
            },
            CliFieldSpec {
                path: "decision",
                kind: "string",
                optional: false,
                description: "'execute' or 'stop'",
            },
            CliFieldSpec {
                path: "unmet_obligations",
                kind: "array",
                optional: false,
                description: "Remaining unresolved obligations",
            },
        ],
        example_jq: "2brain task next-step /path/to/vault t1 --candidates c.json --json | jq '{decision, route, stop_reason}'",
    },
    CliCommandSchema {
        command: "procedure run",
        payload_schema_version: Some("2brain.run-receipt/v1"),
        root_kind: "object",
        top_level_keys: &[
            "schema_version",
            "procedure_id",
            "dry_run",
            "operation_outcome",
            "postcondition_outcome",
            "verified_success",
            "steps",
            "postconditions",
            "receipt_sha256",
            "persisted",
        ],
        optional_top_level_keys: &["recorded_unix_ms"],
        key_paths: &[
            CliFieldSpec {
                path: "schema_version",
                kind: "string",
                optional: false,
                description: "RunReceipt schema ('2brain.run-receipt/v1')",
            },
            CliFieldSpec {
                path: "operation_outcome",
                kind: "string",
                optional: false,
                description: "'committed', 'preview', 'failed', or 'unknown'",
            },
            CliFieldSpec {
                path: "verified_success",
                kind: "boolean",
                optional: false,
                description: "True iff committed and all postconditions verified",
            },
            CliFieldSpec {
                path: "persisted",
                kind: "boolean",
                optional: false,
                description: "True iff durably persisted to .2brain/engine/runs/ (always false for dry_run)",
            },
            CliFieldSpec {
                path: "recorded_unix_ms",
                kind: "integer",
                optional: true,
                description: "Strictly monotonic Unix millisecond timestamp assigned when persisted (omitted on dry_run)",
            },
        ],
        example_jq: "2brain procedure run /path/to/vault proc.json --dry-run --json | jq '{procedure_id, operation_outcome, verified_success, persisted}'",
    },
    CliCommandSchema {
        command: "procedure history",
        payload_schema_version: Some("2brain.run-receipt-history/v1"),
        root_kind: "object",
        top_level_keys: &["schema_version", "total", "limit", "truncated", "receipts"],
        optional_top_level_keys: &[],
        key_paths: &[
            CliFieldSpec {
                path: "schema_version",
                kind: "string",
                optional: false,
                description: "RunReceiptHistory schema ('2brain.run-receipt-history/v1')",
            },
            CliFieldSpec {
                path: "total",
                kind: "integer",
                optional: false,
                description: "Total persisted RunReceipts currently stored in .2brain/engine/runs/",
            },
            CliFieldSpec {
                path: "limit",
                kind: "integer",
                optional: false,
                description: "Requested maximum number of returned receipts (1..=1000)",
            },
            CliFieldSpec {
                path: "truncated",
                kind: "boolean",
                optional: false,
                description: "True iff total exceeds the returned receipts slice",
            },
            CliFieldSpec {
                path: "receipts",
                kind: "array",
                optional: false,
                description: "Persisted RunReceipt objects ordered newest-first",
            },
        ],
        example_jq: "2brain procedure history /path/to/vault --limit 20 --json | jq '{total, truncated, latest: .receipts[0]}'",
    },
    CliCommandSchema {
        command: "experiment evaluate-lesson",
        payload_schema_version: Some("2brain.experience-promotion/v1"),
        root_kind: "object",
        top_level_keys: &[
            "schema_version",
            "lesson_id",
            "scope_label",
            "verdict",
            "rollback_ref",
            "excluded_training_observations",
            "paired_holdout_tasks",
            "holdout_families",
            "no_memory_rate",
            "raw_episode_rate",
            "candidate_rate",
            "gain_vs_no_memory",
            "gain_vs_raw_episode",
            "token_overhead_ratio",
            "reasons",
        ],
        optional_top_level_keys: &[],
        key_paths: &[
            CliFieldSpec {
                path: "schema_version",
                kind: "string",
                optional: false,
                description: "Promotion evaluation schema ('2brain.experience-promotion/v1')",
            },
            CliFieldSpec {
                path: "lesson_id",
                kind: "string",
                optional: false,
                description: "Evaluated lesson identifier",
            },
            CliFieldSpec {
                path: "scope_label",
                kind: "string",
                optional: false,
                description: "Declared scope label of the lesson",
            },
            CliFieldSpec {
                path: "verdict",
                kind: "string",
                optional: false,
                description: "'promote', 'reject', or 'inconclusive'",
            },
            CliFieldSpec {
                path: "rollback_ref",
                kind: "string",
                optional: false,
                description: "Declared rollback reference",
            },
            CliFieldSpec {
                path: "excluded_training_observations",
                kind: "integer",
                optional: false,
                description: "Observations excluded due to source-episode/family contamination",
            },
            CliFieldSpec {
                path: "paired_holdout_tasks",
                kind: "integer",
                optional: false,
                description: "Valid paired holdout tasks evaluated",
            },
            CliFieldSpec {
                path: "holdout_families",
                kind: "array",
                optional: false,
                description: "Independent holdout task families evaluated",
            },
            CliFieldSpec {
                path: "no_memory_rate",
                kind: "number|null",
                optional: false,
                description: "Baseline no-memory fulfillment rate",
            },
            CliFieldSpec {
                path: "raw_episode_rate",
                kind: "number|null",
                optional: false,
                description: "Raw-episode baseline fulfillment rate",
            },
            CliFieldSpec {
                path: "candidate_rate",
                kind: "number|null",
                optional: false,
                description: "Candidate lesson fulfillment rate",
            },
            CliFieldSpec {
                path: "gain_vs_no_memory",
                kind: "number|null",
                optional: false,
                description: "Fulfillment gain vs no-memory baseline",
            },
            CliFieldSpec {
                path: "gain_vs_raw_episode",
                kind: "number|null",
                optional: false,
                description: "Fulfillment gain vs raw-episode baseline",
            },
            CliFieldSpec {
                path: "token_overhead_ratio",
                kind: "number|null",
                optional: false,
                description: "Candidate-to-baseline token ratio",
            },
            CliFieldSpec {
                path: "reasons",
                kind: "array",
                optional: false,
                description: "Structured promotion/rejection reasons",
            },
        ],
        example_jq: "2brain experiment evaluate-lesson lesson.json --json | jq '{lesson_id, verdict, reasons}'",
    },
    CliCommandSchema {
        command: "experiment evaluate-arm",
        payload_schema_version: Some("2brain.experiment-eval/v1"),
        root_kind: "object",
        top_level_keys: &[
            "schema_version",
            "experiment_id",
            "arm_name",
            "rollback_ref",
            "verdict",
            "task_count",
            "families",
            "critical_regressions",
            "baseline_fulfillment_rate",
            "candidate_fulfillment_rate",
            "utility_gain",
            "baseline_mean_rank",
            "candidate_mean_rank",
            "token_overhead_ratio",
            "null_z_score",
            "notes",
        ],
        optional_top_level_keys: &[
            "rank_delta",
            "baseline_mean_ndcg",
            "candidate_mean_ndcg",
            "ndcg_delta",
        ],
        key_paths: &[
            CliFieldSpec {
                path: "schema_version",
                kind: "string",
                optional: false,
                description: "Experiment evaluation schema ('2brain.experiment-eval/v1')",
            },
            CliFieldSpec {
                path: "experiment_id",
                kind: "string",
                optional: false,
                description: "Preregistered experiment identifier",
            },
            CliFieldSpec {
                path: "arm_name",
                kind: "string",
                optional: false,
                description: "Candidate arm identifier",
            },
            CliFieldSpec {
                path: "rollback_ref",
                kind: "string",
                optional: false,
                description: "Declared rollback reference",
            },
            CliFieldSpec {
                path: "verdict",
                kind: "string",
                optional: false,
                description: "'promote_candidate', 'retain_baseline', or 'inconclusive'",
            },
            CliFieldSpec {
                path: "task_count",
                kind: "integer",
                optional: false,
                description: "Number of valid unique paired tasks",
            },
            CliFieldSpec {
                path: "families",
                kind: "array",
                optional: false,
                description: "Independent task families covered",
            },
            CliFieldSpec {
                path: "critical_regressions",
                kind: "integer",
                optional: false,
                description: "Count of candidate-only critical violations",
            },
            CliFieldSpec {
                path: "baseline_fulfillment_rate",
                kind: "number|null",
                optional: false,
                description: "Baseline arm fulfillment rate",
            },
            CliFieldSpec {
                path: "candidate_fulfillment_rate",
                kind: "number|null",
                optional: false,
                description: "Candidate arm fulfillment rate",
            },
            CliFieldSpec {
                path: "utility_gain",
                kind: "number|null",
                optional: false,
                description: "Candidate minus baseline fulfillment rate",
            },
            CliFieldSpec {
                path: "baseline_mean_rank",
                kind: "number|null",
                optional: false,
                description: "Baseline mean rank score (MRR)",
            },
            CliFieldSpec {
                path: "candidate_mean_rank",
                kind: "number|null",
                optional: false,
                description: "Candidate mean rank score (MRR)",
            },
            CliFieldSpec {
                path: "rank_delta",
                kind: "number",
                optional: true,
                description: "Candidate minus baseline mean rank score",
            },
            CliFieldSpec {
                path: "baseline_mean_ndcg",
                kind: "number",
                optional: true,
                description: "Baseline mean NDCG@K (when paired NDCG provided)",
            },
            CliFieldSpec {
                path: "candidate_mean_ndcg",
                kind: "number",
                optional: true,
                description: "Candidate mean NDCG@K (when paired NDCG provided)",
            },
            CliFieldSpec {
                path: "ndcg_delta",
                kind: "number",
                optional: true,
                description: "Candidate minus baseline mean NDCG (when paired NDCG provided)",
            },
            CliFieldSpec {
                path: "token_overhead_ratio",
                kind: "number|null",
                optional: false,
                description: "Candidate-to-baseline token ratio",
            },
            CliFieldSpec {
                path: "null_z_score",
                kind: "number|null",
                optional: false,
                description: "Observed null-graph Z-score if supplied",
            },
            CliFieldSpec {
                path: "notes",
                kind: "array",
                optional: false,
                description: "Diagnostic notes explaining G5 decision",
            },
        ],
        example_jq: "2brain experiment evaluate-arm arm.json --json | jq '{verdict, critical_regressions, utility_gain, rank_delta, ndcg_delta}'",
    },
    CliCommandSchema {
        command: "experiment ppr",
        payload_schema_version: None,
        root_kind: "object",
        top_level_keys: &[
            "diagnostic_only",
            "residual_definition",
            "damping",
            "tolerance",
            "max_iterations",
            "iterations_run",
            "final_residual",
            "stop_reason",
            "unique_seed_origins",
            "unverified_seed_origins",
            "ranked",
        ],
        optional_top_level_keys: &[],
        key_paths: &[
            CliFieldSpec {
                path: "diagnostic_only",
                kind: "boolean",
                optional: false,
                description: "Always true (convergence is diagnostic, not semantic proof)",
            },
            CliFieldSpec {
                path: "stop_reason",
                kind: "string|object",
                optional: false,
                description: "Solver termination reason",
            },
            CliFieldSpec {
                path: "ranked",
                kind: "array",
                optional: false,
                description: "Top-K ranked PPR entries",
            },
        ],
        example_jq: "2brain experiment ppr /path/to/vault --seed a.md --json | jq '{stop_reason, top: .ranked[:5]}'",
    },
    CliCommandSchema {
        command: "experiment hybrid-eval",
        payload_schema_version: None,
        root_kind: "object",
        top_level_keys: &[
            "feature",
            "dim",
            "auto_alpha",
            "semantic_recall",
            "recall_top_k",
            "recall_min_cos",
            "rrf_k",
            "semantic_only_recalls",
            "vocab_len",
            "docs_indexed",
            "vector_build_ms",
            "estimated_ram_bytes",
            "max_ram_bytes",
            "baseline_mean_query_us",
            "candidate_mean_query_us",
            "policy",
            "outcomes",
            "evaluation",
        ],
        optional_top_level_keys: &[],
        key_paths: &[
            CliFieldSpec {
                path: "feature",
                kind: "string",
                optional: false,
                description: "Evaluated hybrid feature label",
            },
            CliFieldSpec {
                path: "dim",
                kind: "integer",
                optional: false,
                description: "Static embedding vector dimension",
            },
            CliFieldSpec {
                path: "auto_alpha",
                kind: "boolean",
                optional: false,
                description: "Whether query-conditioned continuous alpha routing was enabled",
            },
            CliFieldSpec {
                path: "semantic_recall",
                kind: "boolean",
                optional: false,
                description: "Whether first-stage semantic recall + RRF fusion was enabled",
            },
            CliFieldSpec {
                path: "recall_top_k",
                kind: "integer",
                optional: false,
                description: "First-stage semantic recall candidate limit",
            },
            CliFieldSpec {
                path: "recall_min_cos",
                kind: "number",
                optional: false,
                description: "Minimum cosine threshold for semantic recall admission",
            },
            CliFieldSpec {
                path: "rrf_k",
                kind: "number",
                optional: false,
                description: "Reciprocal Rank Fusion smoothing constant",
            },
            CliFieldSpec {
                path: "semantic_only_recalls",
                kind: "integer",
                optional: false,
                description: "Count of top-K candidate hits rescued with zero lexical BM25 term overlap",
            },
            CliFieldSpec {
                path: "vocab_len",
                kind: "integer",
                optional: false,
                description: "Token count in loaded static embedding model",
            },
            CliFieldSpec {
                path: "docs_indexed",
                kind: "integer",
                optional: false,
                description: "Document vectors indexed for evaluation",
            },
            CliFieldSpec {
                path: "vector_build_ms",
                kind: "number",
                optional: false,
                description: "Document vector build time in milliseconds",
            },
            CliFieldSpec {
                path: "estimated_ram_bytes",
                kind: "integer",
                optional: false,
                description: "Combined static model + document vector RAM estimate",
            },
            CliFieldSpec {
                path: "max_ram_bytes",
                kind: "integer",
                optional: false,
                description: "Configured RAM ceiling in bytes",
            },
            CliFieldSpec {
                path: "baseline_mean_query_us",
                kind: "number",
                optional: false,
                description: "Mean baseline BM25 latency in microseconds",
            },
            CliFieldSpec {
                path: "candidate_mean_query_us",
                kind: "number",
                optional: false,
                description: "Mean candidate hybrid latency in microseconds",
            },
            CliFieldSpec {
                path: "outcomes",
                kind: "array",
                optional: false,
                description: "Per-task paired outcomes",
            },
            CliFieldSpec {
                path: "evaluation.schema_version",
                kind: "string",
                optional: false,
                description: "G5 evaluation schema ('2brain.experiment-eval/v1')",
            },
            CliFieldSpec {
                path: "evaluation.verdict",
                kind: "string",
                optional: false,
                description: "Strict G5 verdict ('promote_candidate', 'retain_baseline', 'inconclusive')",
            },
            CliFieldSpec {
                path: "evaluation.task_count",
                kind: "integer",
                optional: false,
                description: "Evaluated paired task count",
            },
            CliFieldSpec {
                path: "evaluation.families",
                kind: "array",
                optional: false,
                description: "Independent task families covered",
            },
            CliFieldSpec {
                path: "evaluation.critical_regressions",
                kind: "integer",
                optional: false,
                description: "Count of candidate-only critical violations",
            },
            CliFieldSpec {
                path: "evaluation.baseline_fulfillment_rate",
                kind: "number|null",
                optional: false,
                description: "Baseline arm fulfillment rate",
            },
            CliFieldSpec {
                path: "evaluation.candidate_fulfillment_rate",
                kind: "number|null",
                optional: false,
                description: "Candidate arm fulfillment rate",
            },
            CliFieldSpec {
                path: "evaluation.utility_gain",
                kind: "number|null",
                optional: false,
                description: "Candidate minus baseline fulfillment rate",
            },
            CliFieldSpec {
                path: "evaluation.baseline_mean_rank",
                kind: "number|null",
                optional: false,
                description: "Baseline mean MRR@K",
            },
            CliFieldSpec {
                path: "evaluation.candidate_mean_rank",
                kind: "number|null",
                optional: false,
                description: "Candidate mean MRR@K",
            },
            CliFieldSpec {
                path: "evaluation.rank_delta",
                kind: "number",
                optional: true,
                description: "Candidate minus baseline MRR@K delta (present when task_count >= 1)",
            },
            CliFieldSpec {
                path: "evaluation.baseline_mean_ndcg",
                kind: "number",
                optional: true,
                description: "Baseline mean NDCG@K (present when paired NDCG provided)",
            },
            CliFieldSpec {
                path: "evaluation.candidate_mean_ndcg",
                kind: "number",
                optional: true,
                description: "Candidate mean NDCG@K (present when paired NDCG provided)",
            },
            CliFieldSpec {
                path: "evaluation.ndcg_delta",
                kind: "number",
                optional: true,
                description: "Candidate minus baseline NDCG@K delta (present when task_count >= 1)",
            },
            CliFieldSpec {
                path: "evaluation.token_overhead_ratio",
                kind: "number|null",
                optional: false,
                description: "Candidate-to-baseline token ratio",
            },
            CliFieldSpec {
                path: "evaluation.null_z_score",
                kind: "number|null",
                optional: false,
                description: "Observed null-graph Z-score if measured",
            },
            CliFieldSpec {
                path: "evaluation.notes",
                kind: "array",
                optional: false,
                description: "Diagnostic notes explaining G5 decision",
            },
        ],
        example_jq: "2brain experiment hybrid-eval /path/to/vault --suite s.json --json | jq '{semantic_recall, semantic_only_recalls, eval: .evaluation | {verdict, critical_regressions, rank_delta, ndcg_delta}}'",
    },
    CliCommandSchema {
        command: "experiment context-eval",
        payload_schema_version: None,
        root_kind: "object",
        top_level_keys: &[
            "feature",
            "max_notes",
            "max_chars_per_note",
            "max_tokens",
            "bridges_added_total",
            "baseline_mean_ms",
            "candidate_mean_ms",
            "null_z_score",
            "policy",
            "outcomes",
            "evaluation",
        ],
        optional_top_level_keys: &[],
        key_paths: &[
            CliFieldSpec {
                path: "feature",
                kind: "string",
                optional: false,
                description: "Evaluated context feature label",
            },
            CliFieldSpec {
                path: "max_notes",
                kind: "integer",
                optional: false,
                description: "Maximum notes per context pack",
            },
            CliFieldSpec {
                path: "max_chars_per_note",
                kind: "integer",
                optional: false,
                description: "Maximum characters per packed note",
            },
            CliFieldSpec {
                path: "max_tokens",
                kind: "integer|null",
                optional: false,
                description: "Optional symmetric token budget cap",
            },
            CliFieldSpec {
                path: "bridges_added_total",
                kind: "integer",
                optional: false,
                description: "Total PPR bridges injected across tasks",
            },
            CliFieldSpec {
                path: "baseline_mean_ms",
                kind: "number",
                optional: false,
                description: "Mean baseline context assembly latency (ms)",
            },
            CliFieldSpec {
                path: "candidate_mean_ms",
                kind: "number",
                optional: false,
                description: "Mean candidate context assembly latency (ms)",
            },
            CliFieldSpec {
                path: "null_z_score",
                kind: "number|null",
                optional: false,
                description: "Measured null-graph modularity Z-score (null when skipped)",
            },
            CliFieldSpec {
                path: "outcomes",
                kind: "array",
                optional: false,
                description: "Per-task paired outcomes",
            },
            CliFieldSpec {
                path: "evaluation.schema_version",
                kind: "string",
                optional: false,
                description: "G5 evaluation schema ('2brain.experiment-eval/v1')",
            },
            CliFieldSpec {
                path: "evaluation.verdict",
                kind: "string",
                optional: false,
                description: "G5 verdict for context packing comparison",
            },
            CliFieldSpec {
                path: "evaluation.task_count",
                kind: "integer",
                optional: false,
                description: "Evaluated paired task count",
            },
            CliFieldSpec {
                path: "evaluation.families",
                kind: "array",
                optional: false,
                description: "Independent task families covered",
            },
            CliFieldSpec {
                path: "evaluation.critical_regressions",
                kind: "integer",
                optional: false,
                description: "Count of candidate-only critical violations",
            },
            CliFieldSpec {
                path: "evaluation.baseline_fulfillment_rate",
                kind: "number|null",
                optional: false,
                description: "Baseline arm fulfillment rate",
            },
            CliFieldSpec {
                path: "evaluation.candidate_fulfillment_rate",
                kind: "number|null",
                optional: false,
                description: "Candidate arm fulfillment rate",
            },
            CliFieldSpec {
                path: "evaluation.utility_gain",
                kind: "number|null",
                optional: false,
                description: "Candidate minus baseline fulfillment rate",
            },
            CliFieldSpec {
                path: "evaluation.baseline_mean_rank",
                kind: "number|null",
                optional: false,
                description: "Baseline mean rank score",
            },
            CliFieldSpec {
                path: "evaluation.candidate_mean_rank",
                kind: "number|null",
                optional: false,
                description: "Candidate mean rank score",
            },
            CliFieldSpec {
                path: "evaluation.rank_delta",
                kind: "number",
                optional: true,
                description: "Candidate minus baseline mean rank score",
            },
            CliFieldSpec {
                path: "evaluation.baseline_mean_ndcg",
                kind: "number",
                optional: true,
                description: "Baseline mean NDCG@K (present when paired NDCG provided)",
            },
            CliFieldSpec {
                path: "evaluation.candidate_mean_ndcg",
                kind: "number",
                optional: true,
                description: "Candidate mean NDCG@K (present when paired NDCG provided)",
            },
            CliFieldSpec {
                path: "evaluation.ndcg_delta",
                kind: "number",
                optional: true,
                description: "Candidate minus baseline NDCG@K delta (present when task_count >= 1)",
            },
            CliFieldSpec {
                path: "evaluation.token_overhead_ratio",
                kind: "number|null",
                optional: false,
                description: "Candidate-to-baseline token ratio",
            },
            CliFieldSpec {
                path: "evaluation.null_z_score",
                kind: "number|null",
                optional: false,
                description: "Observed null-graph Z-score",
            },
            CliFieldSpec {
                path: "evaluation.notes",
                kind: "array",
                optional: false,
                description: "Diagnostic notes explaining G5 decision",
            },
        ],
        example_jq: "2brain experiment context-eval /path/to/vault --suite s.json --json | jq '.evaluation | {verdict, critical_regressions, utility_gain, null_z_score}'",
    },
    CliCommandSchema {
        command: "experiment replay-ranker",
        payload_schema_version: Some("2brain.ranker-replay/v1"),
        root_kind: "object",
        top_level_keys: &[
            "schema_version",
            "advisory_only",
            "auto_applied",
            "summary",
            "g5_evaluation",
            "recommendation",
            "tasks",
        ],
        optional_top_level_keys: &[],
        key_paths: &[
            CliFieldSpec {
                path: "schema_version",
                kind: "string",
                optional: false,
                description: "Replay report schema ('2brain.ranker-replay/v1')",
            },
            CliFieldSpec {
                path: "advisory_only",
                kind: "boolean",
                optional: false,
                description: "Always true (replay never mutates workspace config)",
            },
            CliFieldSpec {
                path: "auto_applied",
                kind: "boolean",
                optional: false,
                description: "Always false (manual operator review required)",
            },
            CliFieldSpec {
                path: "summary.task_count",
                kind: "integer",
                optional: false,
                description: "Evaluated unique task count",
            },
            CliFieldSpec {
                path: "summary.k",
                kind: "integer",
                optional: false,
                description: "Top-K cutoff used for Kendall tau_b, NDCG@K, and MRR@K",
            },
            CliFieldSpec {
                path: "summary.ratio12_threshold",
                kind: "number",
                optional: false,
                description: "Low-confidence score_1/score_2 threshold",
            },
            CliFieldSpec {
                path: "summary.mean_kendall_tau_b",
                kind: "number",
                optional: false,
                description: "Mean tie-aware Kendall tau_b rank correlation",
            },
            CliFieldSpec {
                path: "summary.min_kendall_tau_b",
                kind: "number",
                optional: false,
                description: "Minimum per-task Kendall tau_b rank correlation",
            },
            CliFieldSpec {
                path: "summary.baseline_mean_ndcg",
                kind: "number",
                optional: false,
                description: "Baseline mean NDCG@K",
            },
            CliFieldSpec {
                path: "summary.candidate_mean_ndcg",
                kind: "number",
                optional: false,
                description: "Candidate mean NDCG@K",
            },
            CliFieldSpec {
                path: "summary.ndcg_delta",
                kind: "number",
                optional: false,
                description: "Mean NDCG@K delta",
            },
            CliFieldSpec {
                path: "summary.baseline_mean_mrr",
                kind: "number",
                optional: false,
                description: "Baseline mean MRR@K",
            },
            CliFieldSpec {
                path: "summary.candidate_mean_mrr",
                kind: "number",
                optional: false,
                description: "Candidate mean MRR@K",
            },
            CliFieldSpec {
                path: "summary.mrr_delta",
                kind: "number",
                optional: false,
                description: "Mean MRR@K delta",
            },
            CliFieldSpec {
                path: "summary.baseline_low_confidence_rate",
                kind: "number",
                optional: false,
                description: "Fraction of baseline tasks below Ratio12 threshold",
            },
            CliFieldSpec {
                path: "summary.candidate_low_confidence_rate",
                kind: "number",
                optional: false,
                description: "Fraction of candidate tasks below Ratio12 threshold",
            },
            CliFieldSpec {
                path: "summary.baseline_mean_ratio12",
                kind: "number|null",
                optional: false,
                description: "Mean baseline top-1/top-2 score ratio",
            },
            CliFieldSpec {
                path: "summary.candidate_mean_ratio12",
                kind: "number|null",
                optional: false,
                description: "Mean candidate top-1/top-2 score ratio",
            },
            CliFieldSpec {
                path: "g5_evaluation.schema_version",
                kind: "string",
                optional: false,
                description: "G5 evaluation schema ('2brain.experiment-eval/v1')",
            },
            CliFieldSpec {
                path: "g5_evaluation.verdict",
                kind: "string",
                optional: false,
                description: "Synchronized G5 verdict",
            },
            CliFieldSpec {
                path: "g5_evaluation.task_count",
                kind: "integer",
                optional: false,
                description: "Evaluated paired task count",
            },
            CliFieldSpec {
                path: "g5_evaluation.families",
                kind: "array",
                optional: false,
                description: "Independent task families covered",
            },
            CliFieldSpec {
                path: "g5_evaluation.critical_regressions",
                kind: "integer",
                optional: false,
                description: "Count of candidate-only critical violations",
            },
            CliFieldSpec {
                path: "g5_evaluation.baseline_fulfillment_rate",
                kind: "number|null",
                optional: false,
                description: "Baseline arm fulfillment rate",
            },
            CliFieldSpec {
                path: "g5_evaluation.candidate_fulfillment_rate",
                kind: "number|null",
                optional: false,
                description: "Candidate arm fulfillment rate",
            },
            CliFieldSpec {
                path: "g5_evaluation.utility_gain",
                kind: "number|null",
                optional: false,
                description: "Candidate minus baseline fulfillment rate",
            },
            CliFieldSpec {
                path: "g5_evaluation.baseline_mean_rank",
                kind: "number|null",
                optional: false,
                description: "Baseline mean rank score (MRR@K)",
            },
            CliFieldSpec {
                path: "g5_evaluation.candidate_mean_rank",
                kind: "number|null",
                optional: false,
                description: "Candidate mean rank score (MRR@K)",
            },
            CliFieldSpec {
                path: "g5_evaluation.rank_delta",
                kind: "number",
                optional: true,
                description: "Candidate minus baseline MRR@K delta",
            },
            CliFieldSpec {
                path: "g5_evaluation.baseline_mean_ndcg",
                kind: "number",
                optional: true,
                description: "Baseline mean NDCG@K",
            },
            CliFieldSpec {
                path: "g5_evaluation.candidate_mean_ndcg",
                kind: "number",
                optional: true,
                description: "Candidate mean NDCG@K",
            },
            CliFieldSpec {
                path: "g5_evaluation.ndcg_delta",
                kind: "number",
                optional: true,
                description: "Candidate minus baseline NDCG@K delta",
            },
            CliFieldSpec {
                path: "g5_evaluation.token_overhead_ratio",
                kind: "number|null",
                optional: false,
                description: "Candidate-to-baseline token ratio",
            },
            CliFieldSpec {
                path: "g5_evaluation.notes",
                kind: "array",
                optional: false,
                description: "Diagnostic notes explaining G5 decision",
            },
            CliFieldSpec {
                path: "recommendation.advisory_only",
                kind: "boolean",
                optional: false,
                description: "Always true",
            },
            CliFieldSpec {
                path: "recommendation.auto_applied",
                kind: "boolean",
                optional: false,
                description: "Always false",
            },
            CliFieldSpec {
                path: "recommendation.action",
                kind: "string",
                optional: false,
                description: "Advisory action ('recommend_manual_update', 'retain_baseline', 'collect_more_evidence')",
            },
            CliFieldSpec {
                path: "recommendation.proposed_yaml_snippet",
                kind: "string",
                optional: false,
                description: "Reviewable YAML snippet for workspace.yaml / .2brain/repo.yaml",
            },
            CliFieldSpec {
                path: "recommendation.rationale",
                kind: "array",
                optional: false,
                description: "Human-readable rationale lines",
            },
            CliFieldSpec {
                path: "tasks",
                kind: "array",
                optional: false,
                description: "Per-task replay diagnostics",
            },
        ],
        example_jq: "2brain experiment replay-ranker /path/to/vault --suite s.json --json | jq '{verdict: .g5_evaluation.verdict, action: .recommendation.action, summary}'",
    },
    CliCommandSchema {
        command: "bench",
        payload_schema_version: None,
        root_kind: "object",
        top_level_keys: &[
            "version",
            "workspace",
            "iterations",
            "counts",
            "timings_ms",
            "memory_kib",
        ],
        optional_top_level_keys: &[],
        key_paths: &[
            CliFieldSpec {
                path: "counts.files",
                kind: "integer",
                optional: false,
                description: "Indexed markdown files",
            },
            CliFieldSpec {
                path: "memory_kib.vm_hwm",
                kind: "integer|null",
                optional: false,
                description: "Peak resident set size (VmHWM KiB)",
            },
        ],
        example_jq: "2brain bench /path/to/vault --json | jq '{counts, memory_kib}'",
    },
    CliCommandSchema {
        command: "ingest",
        payload_schema_version: None,
        root_kind: "object",
        top_level_keys: &[
            "ok",
            "dry_run",
            "workspace",
            "repo",
            "total_drafts",
            "admitted",
            "rejected",
            "written",
            "conversion_errors",
            "write_errors",
            "reports",
        ],
        optional_top_level_keys: &[],
        key_paths: &[
            CliFieldSpec {
                path: "ok",
                kind: "boolean",
                optional: false,
                description: "True when all drafts admitted and committed (or previewed)",
            },
            CliFieldSpec {
                path: "admitted",
                kind: "integer",
                optional: false,
                description: "Number of admitted note drafts",
            },
            CliFieldSpec {
                path: "rejected",
                kind: "integer",
                optional: false,
                description: "Number of rejected note drafts",
            },
        ],
        example_jq: "2brain ingest /path/to/vault a.md --dry-run --json | jq '{ok, admitted, rejected}'",
    },
    CliCommandSchema {
        command: "enrich plan",
        payload_schema_version: None,
        root_kind: "object",
        top_level_keys: &[
            "model",
            "prompt_version",
            "total_notes",
            "cached_hits",
            "pending_misses",
            "already_enriched",
            "empty_body",
            "skipped_excluded",
            "items",
        ],
        optional_top_level_keys: &[],
        key_paths: &[
            CliFieldSpec {
                path: "model",
                kind: "string",
                optional: false,
                description: "Enrichment model identifier",
            },
            CliFieldSpec {
                path: "prompt_version",
                kind: "string",
                optional: false,
                description: "Enrichment prompt version tag",
            },
            CliFieldSpec {
                path: "total_notes",
                kind: "integer",
                optional: false,
                description: "Total notes evaluated in plan",
            },
            CliFieldSpec {
                path: "cached_hits",
                kind: "integer",
                optional: false,
                description: "Notes matching a valid cache entry",
            },
            CliFieldSpec {
                path: "pending_misses",
                kind: "integer",
                optional: false,
                description: "Notes missing cached enrichment",
            },
            CliFieldSpec {
                path: "already_enriched",
                kind: "integer",
                optional: false,
                description: "Notes already carrying enrichment fields",
            },
            CliFieldSpec {
                path: "empty_body",
                kind: "integer",
                optional: false,
                description: "Notes skipped due to empty body",
            },
            CliFieldSpec {
                path: "skipped_excluded",
                kind: "integer",
                optional: false,
                description: "Notes skipped by excluded path prefixes",
            },
            CliFieldSpec {
                path: "items",
                kind: "array",
                optional: false,
                description: "Per-note enrichment plan items",
            },
        ],
        example_jq: "2brain enrich plan /path/to/vault --cache c.jsonl --json | jq '{total_notes, cached_hits, pending_misses, skipped_excluded}'",
    },
    CliCommandSchema {
        command: "enrich heuristic",
        payload_schema_version: None,
        root_kind: "object",
        top_level_keys: &[
            "cache",
            "model",
            "prompt_version",
            "generated",
            "cache_hits",
            "skipped_excluded",
            "total_cache_entries",
        ],
        optional_top_level_keys: &[],
        key_paths: &[
            CliFieldSpec {
                path: "cache",
                kind: "string",
                optional: false,
                description: "Cache JSONL file path",
            },
            CliFieldSpec {
                path: "model",
                kind: "string",
                optional: false,
                description: "Heuristic model identifier",
            },
            CliFieldSpec {
                path: "prompt_version",
                kind: "string",
                optional: false,
                description: "Prompt version tag",
            },
            CliFieldSpec {
                path: "generated",
                kind: "integer",
                optional: false,
                description: "Newly generated heuristic cache entries",
            },
            CliFieldSpec {
                path: "cache_hits",
                kind: "integer",
                optional: false,
                description: "Existing cache entries reused",
            },
            CliFieldSpec {
                path: "skipped_excluded",
                kind: "integer",
                optional: false,
                description: "Notes skipped by excluded path prefixes",
            },
            CliFieldSpec {
                path: "total_cache_entries",
                kind: "integer",
                optional: false,
                description: "Total records persisted in cache JSONL",
            },
        ],
        example_jq: "2brain enrich heuristic /path/to/vault --cache c.jsonl --json | jq '{generated, skipped_excluded, total_cache_entries}'",
    },
    CliCommandSchema {
        command: "enrich apply",
        payload_schema_version: None,
        root_kind: "object",
        top_level_keys: &[
            "ok",
            "dry_run",
            "model",
            "prompt_version",
            "planned_writes",
            "written",
            "skipped_unchanged",
            "skipped_already_enriched",
            "skipped_missing_cache",
            "skipped_excluded",
            "errors",
        ],
        optional_top_level_keys: &[],
        key_paths: &[
            CliFieldSpec {
                path: "ok",
                kind: "boolean",
                optional: false,
                description: "True when apply/preview completed with zero errors",
            },
            CliFieldSpec {
                path: "dry_run",
                kind: "boolean",
                optional: false,
                description: "True when executed in non-mutating preview mode",
            },
            CliFieldSpec {
                path: "model",
                kind: "string",
                optional: false,
                description: "Enrichment model identifier",
            },
            CliFieldSpec {
                path: "prompt_version",
                kind: "string",
                optional: false,
                description: "Prompt version tag",
            },
            CliFieldSpec {
                path: "planned_writes",
                kind: "integer",
                optional: false,
                description: "Notes scheduled for frontmatter splicing",
            },
            CliFieldSpec {
                path: "written",
                kind: "integer",
                optional: false,
                description: "Notes committed to disk",
            },
            CliFieldSpec {
                path: "skipped_unchanged",
                kind: "integer",
                optional: false,
                description: "Notes skipped because frontmatter was already identical",
            },
            CliFieldSpec {
                path: "skipped_already_enriched",
                kind: "integer",
                optional: false,
                description: "Notes skipped because enrichment already exists (without --overwrite)",
            },
            CliFieldSpec {
                path: "skipped_missing_cache",
                kind: "integer",
                optional: false,
                description: "Notes skipped due to missing cache record",
            },
            CliFieldSpec {
                path: "skipped_excluded",
                kind: "integer",
                optional: false,
                description: "Notes skipped by excluded path prefixes",
            },
            CliFieldSpec {
                path: "errors",
                kind: "array",
                optional: false,
                description: "Apply/validation error messages",
            },
        ],
        example_jq: "2brain enrich apply /path/to/vault --cache c.jsonl --dry-run --json | jq '{ok, planned_writes, written, skipped_excluded}'",
    },
    CliCommandSchema {
        command: "enrich evaluate",
        payload_schema_version: None,
        root_kind: "object",
        top_level_keys: &[
            "enriched_notes_in_simulation",
            "skipped_excluded",
            "policy",
            "outcomes",
            "evaluation",
        ],
        optional_top_level_keys: &[],
        key_paths: &[
            CliFieldSpec {
                path: "enriched_notes_in_simulation",
                kind: "integer",
                optional: false,
                description: "Count of notes enriched in simulated candidate index",
            },
            CliFieldSpec {
                path: "skipped_excluded",
                kind: "integer",
                optional: false,
                description: "Notes skipped by excluded path prefixes",
            },
            CliFieldSpec {
                path: "outcomes",
                kind: "array",
                optional: false,
                description: "Per-task paired outcomes",
            },
            CliFieldSpec {
                path: "evaluation.schema_version",
                kind: "string",
                optional: false,
                description: "G5 evaluation schema ('2brain.experiment-eval/v1')",
            },
            CliFieldSpec {
                path: "evaluation.verdict",
                kind: "string",
                optional: false,
                description: "Strict G5 verdict",
            },
            CliFieldSpec {
                path: "evaluation.task_count",
                kind: "integer",
                optional: false,
                description: "Evaluated paired task count",
            },
            CliFieldSpec {
                path: "evaluation.families",
                kind: "array",
                optional: false,
                description: "Independent task families covered",
            },
            CliFieldSpec {
                path: "evaluation.critical_regressions",
                kind: "integer",
                optional: false,
                description: "Count of candidate-only critical violations",
            },
            CliFieldSpec {
                path: "evaluation.baseline_fulfillment_rate",
                kind: "number|null",
                optional: false,
                description: "Baseline arm fulfillment rate",
            },
            CliFieldSpec {
                path: "evaluation.candidate_fulfillment_rate",
                kind: "number|null",
                optional: false,
                description: "Candidate arm fulfillment rate",
            },
            CliFieldSpec {
                path: "evaluation.utility_gain",
                kind: "number|null",
                optional: false,
                description: "Candidate minus baseline fulfillment rate",
            },
            CliFieldSpec {
                path: "evaluation.baseline_mean_rank",
                kind: "number|null",
                optional: false,
                description: "Baseline mean MRR@K",
            },
            CliFieldSpec {
                path: "evaluation.candidate_mean_rank",
                kind: "number|null",
                optional: false,
                description: "Candidate mean MRR@K",
            },
            CliFieldSpec {
                path: "evaluation.rank_delta",
                kind: "number",
                optional: true,
                description: "Candidate minus baseline MRR@K delta",
            },
            CliFieldSpec {
                path: "evaluation.baseline_mean_ndcg",
                kind: "number",
                optional: true,
                description: "Baseline mean NDCG@K",
            },
            CliFieldSpec {
                path: "evaluation.candidate_mean_ndcg",
                kind: "number",
                optional: true,
                description: "Candidate mean NDCG@K",
            },
            CliFieldSpec {
                path: "evaluation.ndcg_delta",
                kind: "number",
                optional: true,
                description: "Candidate minus baseline NDCG@K delta",
            },
            CliFieldSpec {
                path: "evaluation.token_overhead_ratio",
                kind: "number|null",
                optional: false,
                description: "Candidate-to-baseline token ratio",
            },
            CliFieldSpec {
                path: "evaluation.notes",
                kind: "array",
                optional: false,
                description: "Diagnostic notes explaining G5 decision",
            },
        ],
        example_jq: "2brain enrich evaluate /path/to/vault --cache c.jsonl --suite s.json --json | jq '.evaluation | {verdict, critical_regressions, utility_gain, rank_delta, ndcg_delta}'",
    },
    #[cfg(feature = "gardener")]
    CliCommandSchema {
        command: "enrich llm",
        payload_schema_version: Some("2brain.enrich-llm/v1"),
        root_kind: "object",
        top_level_keys: &[
            "schema_version",
            "cache",
            "provider",
            "model",
            "prompt_version",
            "total_notes",
            "cache_hits",
            "pending",
            "generated",
            "skipped_excluded",
            "skipped_dlp",
            "failed",
            "total_cache_entries",
            "tokens_used",
            "dry_run",
            "applied",
            "written",
            "errors",
        ],
        optional_top_level_keys: &["evaluation"],
        key_paths: &[
            CliFieldSpec {
                path: "schema_version",
                kind: "string",
                optional: false,
                description: "LLM enrichment schema ('2brain.enrich-llm/v1')",
            },
            CliFieldSpec {
                path: "provider",
                kind: "string",
                optional: false,
                description: "Configured provider ('openai', 'anthropic', or 'loopback')",
            },
            CliFieldSpec {
                path: "generated",
                kind: "integer",
                optional: false,
                description: "Newly generated cache entries",
            },
            CliFieldSpec {
                path: "skipped_dlp",
                kind: "integer",
                optional: false,
                description: "Notes refused before network egress by local DLP rules",
            },
            CliFieldSpec {
                path: "skipped_excluded",
                kind: "integer",
                optional: false,
                description: "Notes skipped by excluded path prefixes",
            },
            CliFieldSpec {
                path: "applied",
                kind: "boolean",
                optional: false,
                description: "Whether cached enrichments were written to workspace notes",
            },
            CliFieldSpec {
                path: "written",
                kind: "integer",
                optional: false,
                description: "Notes committed to disk when --apply is enabled",
            },
            CliFieldSpec {
                path: "errors",
                kind: "array",
                optional: false,
                description: "Per-note or gate error messages",
            },
            CliFieldSpec {
                path: "evaluation.verdict",
                kind: "string",
                optional: true,
                description: "G5 verdict when --suite is supplied",
            },
        ],
        example_jq: "2brain enrich llm /path/to/vault --cache c.jsonl --provider loopback --endpoint http://127.0.0.1:8080 --json | jq '{generated, skipped_dlp, failed}'",
    },
    #[cfg(feature = "gardener")]
    CliCommandSchema {
        command: "garden dlp",
        payload_schema_version: Some("2brain.garden-dlp/v1"),
        root_kind: "object",
        top_level_keys: &[
            "schema_version",
            "workspace",
            "repo_filter",
            "dir_filter",
            "total",
            "hard_blocked",
            "local_only",
            "cloud_eligible",
            "redacted_notes",
            "notes",
            "elapsed_ms",
        ],
        optional_top_level_keys: &[],
        key_paths: &[
            CliFieldSpec {
                path: "schema_version",
                kind: "string",
                optional: false,
                description: "DLP audit schema ('2brain.garden-dlp/v1')",
            },
            CliFieldSpec {
                path: "total",
                kind: "integer",
                optional: false,
                description: "Total notes scanned",
            },
            CliFieldSpec {
                path: "hard_blocked",
                kind: "integer",
                optional: false,
                description: "Tier-1 notes blocked from any LLM egress",
            },
            CliFieldSpec {
                path: "local_only",
                kind: "integer",
                optional: false,
                description: "Tier-2 notes restricted to loopback providers",
            },
            CliFieldSpec {
                path: "cloud_eligible",
                kind: "integer",
                optional: false,
                description: "Clean notes eligible for cloud egress after redaction",
            },
            CliFieldSpec {
                path: "redacted_notes",
                kind: "integer",
                optional: false,
                description: "Cloud-eligible notes with >=1 redacted span",
            },
            CliFieldSpec {
                path: "notes",
                kind: "array",
                optional: false,
                description: "Per-note routes and redacted rule spans (never raw secrets)",
            },
        ],
        example_jq: "2brain garden dlp /path/to/vault --json | jq '{total, hard_blocked, local_only, cloud_eligible}'",
    },
    #[cfg(feature = "gardener")]
    CliCommandSchema {
        command: "garden hygiene",
        payload_schema_version: Some("2brain.garden-hygiene/v1"),
        root_kind: "object",
        top_level_keys: &[
            "schema_version",
            "workspace",
            "repo_filter",
            "health",
            "cognitive_state",
            "fragility",
            "contradictions",
            "decay_summary",
            "decay",
            "near_duplicates",
            "unlinked_mentions",
            "surprising_connections",
            "cluster_gaps",
            "actualization_queue",
            "recommendations",
            "elapsed_ms",
        ],
        optional_top_level_keys: &[
            "procedure_plan",
            "procedure_path",
            "apply_receipt",
            "findings_written",
        ],
        key_paths: &[
            CliFieldSpec {
                path: "schema_version",
                kind: "string",
                optional: false,
                description: "Hygiene report schema ('2brain.garden-hygiene/v1')",
            },
            CliFieldSpec {
                path: "health.grade",
                kind: "string",
                optional: false,
                description: "Letter grade A-F",
            },
            CliFieldSpec {
                path: "cognitive_state.state",
                kind: "string",
                optional: false,
                description: "InfraNodus discourse state (biased|focused|diversified|dispersed)",
            },
            CliFieldSpec {
                path: "decay_summary.assessed",
                kind: "integer",
                optional: false,
                description: "Volatile/transient notes evaluated for freshness decay",
            },
            CliFieldSpec {
                path: "near_duplicates.total_pairs",
                kind: "integer",
                optional: false,
                description: "MinHash near-duplicate pairs found at 0.70 threshold",
            },
            CliFieldSpec {
                path: "unlinked_mentions.total_mentions",
                kind: "integer",
                optional: false,
                description: "Unlinked prose mentions discovered across workspace",
            },
            CliFieldSpec {
                path: "surprising_connections",
                kind: "object",
                optional: false,
                description: "Rare cross-community bridge and 2-hop mediator candidates",
            },
            CliFieldSpec {
                path: "recommendations",
                kind: "object",
                optional: false,
                description: "Deterministic BTreeMap of ranked cognitive/decay/fragility/contradiction actions",
            },
            CliFieldSpec {
                path: "actualization_queue.summary.total_items",
                kind: "integer",
                optional: false,
                description: "Total items in the unified actualization queue",
            },
            CliFieldSpec {
                path: "cluster_gaps.gaps",
                kind: "array",
                optional: false,
                description: "Low-conductance structural cluster gaps detected across communities",
            },
            CliFieldSpec {
                path: "procedure_plan",
                kind: "object|null",
                optional: true,
                description: "Generated safe 2brain.procedure/v1 plan (present when --emit-procedure or --apply is set)",
            },
            CliFieldSpec {
                path: "procedure_path",
                kind: "string",
                optional: true,
                description: "Filesystem path written by --emit-procedure",
            },
            CliFieldSpec {
                path: "apply_receipt",
                kind: "object",
                optional: true,
                description: "Executed D10 RunReceipt when --apply commits safe freshness updates",
            },
            CliFieldSpec {
                path: "findings_written",
                kind: "array",
                optional: true,
                description: "Stage-dir finding.open draft paths emitted by --emit-findings",
            },
        ],
        example_jq: "2brain garden hygiene /path/to/vault --json | jq '{grade: .health.grade, state: .cognitive_state.state, decay_summary}'",
    },
    #[cfg(feature = "gardener")]
    CliCommandSchema {
        command: "garden intake",
        payload_schema_version: Some("2brain.garden-intake/v1"),
        root_kind: "object",
        top_level_keys: &[
            "schema_version",
            "mode",
            "workspace",
            "repo",
            "dir",
            "dry_run",
            "applied",
            "stage_dir",
            "rollback_tag",
            "commit",
            "total",
            "promoted",
            "held",
            "skipped",
            "hard_blocked",
            "moc_updates",
            "cost_usd",
            "items",
            "elapsed_ms",
        ],
        optional_top_level_keys: &["run_receipt_sha256", "findings_written", "episodes_path"],
        key_paths: &[
            CliFieldSpec {
                path: "schema_version",
                kind: "string",
                optional: false,
                description: "Intake report schema ('2brain.garden-intake/v1')",
            },
            CliFieldSpec {
                path: "mode",
                kind: "string",
                optional: false,
                description: "Execution mode ('pure-fsm', 'fsm-judge', or 'fsm-judge-llm')",
            },
            CliFieldSpec {
                path: "dry_run",
                kind: "boolean",
                optional: false,
                description: "True when executed without live workspace mutations",
            },
            CliFieldSpec {
                path: "applied",
                kind: "boolean",
                optional: false,
                description: "True when staged promotions were rehearsed and committed",
            },
            CliFieldSpec {
                path: "promoted",
                kind: "integer",
                optional: false,
                description: "Notes accepted by Stage C judge and staged/promoted",
            },
            CliFieldSpec {
                path: "held",
                kind: "integer",
                optional: false,
                description: "Notes routed to hold.jsonl for review",
            },
            CliFieldSpec {
                path: "hard_blocked",
                kind: "integer",
                optional: false,
                description: "Tier-1 notes quarantined untouched",
            },
            CliFieldSpec {
                path: "moc_updates",
                kind: "integer",
                optional: false,
                description: "Live MOCs updated with deduplicated links",
            },
            CliFieldSpec {
                path: "cost_usd",
                kind: "number",
                optional: false,
                description: "Estimated total USD spend across calls",
            },
            CliFieldSpec {
                path: "run_receipt_sha256",
                kind: "string",
                optional: true,
                description: "Persisted D10 RunReceipt SHA-256 when --apply commits promotions",
            },
            CliFieldSpec {
                path: "findings_written",
                kind: "array",
                optional: true,
                description: "Stage-dir finding.open draft paths emitted by --emit-findings",
            },
            CliFieldSpec {
                path: "episodes_path",
                kind: "string",
                optional: true,
                description: "EpisodeObservation JSONL path appended by --emit-episodes",
            },
        ],
        example_jq: "2brain garden intake /path/to/vault --dry-run --json | jq '{mode, promoted, held, cost_usd}'",
    },
    #[cfg(feature = "gardener")]
    CliCommandSchema {
        command: "garden resume",
        payload_schema_version: Some("2brain.garden-intake/v1"),
        root_kind: "object",
        top_level_keys: &[
            "schema_version",
            "mode",
            "workspace",
            "repo",
            "dir",
            "dry_run",
            "applied",
            "stage_dir",
            "rollback_tag",
            "commit",
            "total",
            "promoted",
            "held",
            "skipped",
            "hard_blocked",
            "moc_updates",
            "cost_usd",
            "items",
            "elapsed_ms",
        ],
        optional_top_level_keys: &["run_receipt_sha256", "findings_written", "episodes_path"],
        key_paths: &[
            CliFieldSpec {
                path: "schema_version",
                kind: "string",
                optional: false,
                description: "Resumed intake report schema ('2brain.garden-intake/v1')",
            },
            CliFieldSpec {
                path: "promoted",
                kind: "integer",
                optional: false,
                description: "Newly promoted notes during resume pass",
            },
            CliFieldSpec {
                path: "run_receipt_sha256",
                kind: "string",
                optional: true,
                description: "Persisted D10 RunReceipt SHA-256 when --apply commits promotions",
            },
            CliFieldSpec {
                path: "findings_written",
                kind: "array",
                optional: true,
                description: "Stage-dir finding.open draft paths emitted by --emit-findings",
            },
            CliFieldSpec {
                path: "episodes_path",
                kind: "string",
                optional: true,
                description: "EpisodeObservation JSONL path appended by --emit-episodes",
            },
        ],
        example_jq: "2brain garden resume /path/to/vault --dry-run --json | jq '{promoted, skipped, held}'",
    },
    #[cfg(feature = "gardener")]
    CliCommandSchema {
        command: "garden review",
        payload_schema_version: Some("2brain.garden-review/v1"),
        root_kind: "object",
        top_level_keys: &[
            "schema_version",
            "workspace",
            "repo",
            "stage_dir",
            "total_checkpoints",
            "total_held",
            "stale_holds",
            "by_reason",
            "items",
        ],
        optional_top_level_keys: &[],
        key_paths: &[
            CliFieldSpec {
                path: "schema_version",
                kind: "string",
                optional: false,
                description: "Review report schema ('2brain.garden-review/v1')",
            },
            CliFieldSpec {
                path: "total_held",
                kind: "integer",
                optional: false,
                description: "Total notes currently held in hold.jsonl",
            },
            CliFieldSpec {
                path: "stale_holds",
                kind: "integer",
                optional: false,
                description: "Held notes whose disk content hash drifted or disappeared",
            },
        ],
        example_jq: "2brain garden review /path/to/vault --json | jq '{total_held, stale_holds, by_reason}'",
    },
    #[cfg(feature = "gardener")]
    CliCommandSchema {
        command: "garden bench-judges",
        payload_schema_version: Some("2brain.garden-bench-judges/v1"),
        root_kind: "object",
        top_level_keys: &[
            "schema_version",
            "labels",
            "notes_count",
            "threshold",
            "judges",
            "agreement_gate",
        ],
        optional_top_level_keys: &[],
        key_paths: &[
            CliFieldSpec {
                path: "schema_version",
                kind: "string",
                optional: false,
                description: "Benchmark report schema ('2brain.garden-bench-judges/v1')",
            },
            CliFieldSpec {
                path: "notes_count",
                kind: "integer",
                optional: false,
                description: "Evaluated notes count",
            },
            CliFieldSpec {
                path: "judges",
                kind: "array",
                optional: false,
                description: "Per-judge calibration, Cohen kappa, ECE, Brier, latency, and cost",
            },
        ],
        example_jq: "2brain garden bench-judges labelled.json --judge subq:subq-snap-1.3 --json | jq '.judges[] | {spec, tasks}'",
    },
    CliCommandSchema {
        command: "extract error-fixes",
        payload_schema_version: Some("2brain.extract-error-fixes/v1"),
        root_kind: "object",
        top_level_keys: &[
            "schema_version",
            "inputs_count",
            "min_occurrences",
            "atoms_count",
            "output_jsonl",
            "atoms",
        ],
        optional_top_level_keys: &[],
        key_paths: &[
            CliFieldSpec {
                path: "schema_version",
                kind: "string",
                optional: false,
                description: "Extractor report schema ('2brain.extract-error-fixes/v1')",
            },
            CliFieldSpec {
                path: "inputs_count",
                kind: "integer",
                optional: false,
                description: "Number of input log/JSONL files scanned",
            },
            CliFieldSpec {
                path: "atoms_count",
                kind: "integer",
                optional: false,
                description: "Number of recurring normalized error-fix atoms meeting --min-occurrences",
            },
            CliFieldSpec {
                path: "atoms",
                kind: "array",
                optional: false,
                description: "Canonical error-fix atoms consumable by `2brain ingest --format error-fix`",
            },
        ],
        example_jq: "2brain extract error-fixes --input app.log --json | jq '{atoms_count, top: .atoms[0].error_signature}'",
    },
    CliCommandSchema {
        command: "extract transcript-corrections",
        payload_schema_version: Some("2brain.extract-transcript-corrections/v1"),
        root_kind: "object",
        top_level_keys: &[
            "schema_version",
            "dry_run",
            "date",
            "min_occurrences",
            "detections",
            "written_files",
        ],
        optional_top_level_keys: &[],
        key_paths: &[
            CliFieldSpec {
                path: "schema_version",
                kind: "string",
                optional: false,
                description: "Extractor report schema ('2brain.extract-transcript-corrections/v1')",
            },
            CliFieldSpec {
                path: "dry_run",
                kind: "boolean",
                optional: false,
                description: "True when --out-dir was omitted",
            },
            CliFieldSpec {
                path: "detections",
                kind: "array",
                optional: false,
                description: "Recurring AGY friction detections with occurrences and recurs slugs",
            },
            CliFieldSpec {
                path: "written_files",
                kind: "array",
                optional: false,
                description: "Schema-valid correction.open::tb-govern Markdown drafts written to --out-dir",
            },
        ],
        example_jq: "2brain extract transcript-corrections ./transcript.jsonl --json | jq '.detections[] | {detector, occurrences}'",
    },
    #[cfg(feature = "research")]
    CliCommandSchema {
        command: "research",
        payload_schema_version: Some("2brain.research/v1"),
        root_kind: "object",
        top_level_keys: &[
            "schema_version",
            "task_id",
            "topic",
            "scope_repo",
            "snapshot_generation",
            "local_recall_digest",
            "verdict",
            "stopped_reason",
            "external_ops",
            "refinement_passes",
            "dlp_blocked",
            "e_process",
            "conflicts",
            "incomplete_branches",
            "branch_statuses",
            "retree_nodes",
            "stage_dir",
            "staged_files",
            "procedure_path",
            "skipped_existing_evidence",
            "applied",
        ],
        optional_top_level_keys: &[
            "rollback_tag",
            "commit_sha",
            "run_receipt_sha256",
            "postconditions_verified",
            "episodes_path",
        ],
        key_paths: &[
            CliFieldSpec {
                path: "schema_version",
                kind: "string",
                optional: false,
                description: "Research report schema ('2brain.research/v1')",
            },
            CliFieldSpec {
                path: "verdict",
                kind: "string",
                optional: false,
                description: "EvidenceTree verdict (local_sufficient|sufficient|conflicted|unknown|insufficient)",
            },
            CliFieldSpec {
                path: "stopped_reason",
                kind: "string",
                optional: false,
                description: "Deterministic stopping or short-circuit reason",
            },
            CliFieldSpec {
                path: "external_ops",
                kind: "integer",
                optional: false,
                description: "Total external search/fetch operations executed (0 on local short-circuit)",
            },
            CliFieldSpec {
                path: "refinement_passes",
                kind: "integer",
                optional: false,
                description: "Ephemeral (M, C, E) refinement passes executed (0 or 1)",
            },
            CliFieldSpec {
                path: "dlp_blocked",
                kind: "integer",
                optional: false,
                description: "Count of outbound queries blocked by two-layer DLP screening",
            },
            CliFieldSpec {
                path: "e_process.ln_e_support",
                kind: "number",
                optional: false,
                description: "Log-space anytime-valid supporting e-process statistic",
            },
            CliFieldSpec {
                path: "e_process.ln_e_refute",
                kind: "number",
                optional: false,
                description: "Log-space anytime-valid refuting e-process statistic",
            },
            CliFieldSpec {
                path: "conflicts",
                kind: "array",
                optional: false,
                description: "Preserved unresolved conflicts across supporting and refuting evidence",
            },
            CliFieldSpec {
                path: "staged_files",
                kind: "array",
                optional: false,
                description: "Paths to staged Evidence/Synthesis Markdown drafts",
            },
            CliFieldSpec {
                path: "applied",
                kind: "boolean",
                optional: false,
                description: "True when --apply rehearsed and committed staged creates",
            },
            CliFieldSpec {
                path: "run_receipt_sha256",
                kind: "string",
                optional: true,
                description: "Persisted RunReceipt content SHA-256 on --apply",
            },
            CliFieldSpec {
                path: "episodes_path",
                kind: "string",
                optional: true,
                description: "EpisodeObservation JSONL path appended when --emit-episodes is set",
            },
        ],
        example_jq: "2brain research /path/to/vault --query 'topic' --local-only --json | jq '{verdict, external_ops, stopped_reason}'",
    },
    CliCommandSchema {
        command: "schema",
        payload_schema_version: Some(CLI_SCHEMA_VERSION),
        root_kind: "object",
        top_level_keys: &["schema_version", "commands"],
        optional_top_level_keys: &[],
        key_paths: &[
            CliFieldSpec {
                path: "schema_version",
                kind: "string",
                optional: false,
                description: "CLI schema introspection version ('2brain.cli-schema/v1')",
            },
            CliFieldSpec {
                path: "commands",
                kind: "array",
                optional: false,
                description: "Declarative list of JSON-capable CLI command schemas",
            },
        ],
        example_jq: "2brain schema --json | jq '.commands | map(.command)'",
    },
    CliCommandSchema {
        command: "sleep run",
        payload_schema_version: Some("2brain.sleep-cycle/v1"),
        root_kind: "object",
        top_level_keys: &[
            "schema_version",
            "cycle_id",
            "repo",
            "mode",
            "apply_target",
            "status",
            "created_unix_ms",
            "applied_count",
            "staged_count",
            "deferred_count",
            "rejected_count",
            "tombstone_suppressed_count",
            "dlp_blocked_count",
            "churn_tripped",
            "overlay_schema_errors_delta",
            "overlay_newly_broken_links",
            "rolled_back",
        ],
        optional_top_level_keys: &[
            "branch_name",
            "pre_cycle_commit",
            "commit_sha",
            "run_receipt_sha256",
            "wiki_to_corpus_warning",
        ],
        key_paths: &[
            CliFieldSpec {
                path: "schema_version",
                kind: "string",
                optional: false,
                description: "Sleep cycle report schema version ('2brain.sleep-cycle/v1')",
            },
            CliFieldSpec {
                path: "cycle_id",
                kind: "string",
                optional: false,
                description: "Unique cycle identifier under .2brain/engine/sleep/",
            },
            CliFieldSpec {
                path: "status",
                kind: "string",
                optional: false,
                description: "Cycle outcome (dry_run|staged|staged_only|applied|no_op|accepted|rolled_back)",
            },
            CliFieldSpec {
                path: "applied_count",
                kind: "integer",
                optional: false,
                description: "Number of SafeAuto operations atomically applied",
            },
            CliFieldSpec {
                path: "staged_count",
                kind: "integer",
                optional: false,
                description: "Number of operations staged for human review",
            },
        ],
        example_jq: "2brain sleep run . --repo svc --json | jq '{cycle_id, status, applied_count, staged_count}'",
    },
    CliCommandSchema {
        command: "sleep status",
        payload_schema_version: Some("2brain.sleep-status/v1"),
        root_kind: "object",
        top_level_keys: &["schema_version", "repo_filter", "cycles_count", "cycles"],
        optional_top_level_keys: &[],
        key_paths: &[
            CliFieldSpec {
                path: "schema_version",
                kind: "string",
                optional: false,
                description: "Sleep status schema version ('2brain.sleep-status/v1')",
            },
            CliFieldSpec {
                path: "cycles_count",
                kind: "integer",
                optional: false,
                description: "Total persisted sleep cycles matching filter",
            },
            CliFieldSpec {
                path: "cycles",
                kind: "array",
                optional: false,
                description: "Persisted sleep cycle reports ordered newest-first",
            },
        ],
        example_jq: "2brain sleep status . --json | jq '.cycles[] | {cycle_id, status, applied_count}'",
    },
    CliCommandSchema {
        command: "sleep review",
        payload_schema_version: Some("2brain.sleep-review/v1"),
        root_kind: "object",
        top_level_keys: &["schema_version", "cycle_id", "repo", "report", "staged"],
        optional_top_level_keys: &[],
        key_paths: &[
            CliFieldSpec {
                path: "schema_version",
                kind: "string",
                optional: false,
                description: "Sleep review schema version ('2brain.sleep-review/v1')",
            },
            CliFieldSpec {
                path: "staged.items",
                kind: "array",
                optional: false,
                description: "Staged review delta operations for the cycle",
            },
        ],
        example_jq: "2brain sleep review . --cycle <id> --json | jq '.staged.items[] | {op_id: .planned.op.op_id, status}'",
    },
    CliCommandSchema {
        command: "sleep accept",
        payload_schema_version: Some("2brain.sleep-accept/v1"),
        root_kind: "object",
        top_level_keys: &[
            "schema_version",
            "cycle_id",
            "repo",
            "accepted_ids",
            "apply_target",
            "branch_name",
            "commit_sha",
            "run_receipt_sha256",
        ],
        optional_top_level_keys: &[],
        key_paths: &[
            CliFieldSpec {
                path: "schema_version",
                kind: "string",
                optional: false,
                description: "Sleep accept schema version ('2brain.sleep-accept/v1')",
            },
            CliFieldSpec {
                path: "accepted_ids",
                kind: "array",
                optional: false,
                description: "Accepted operation identifiers applied atomically",
            },
            CliFieldSpec {
                path: "commit_sha",
                kind: "string",
                optional: false,
                description: "Git commit SHA produced by atomic batch apply",
            },
            CliFieldSpec {
                path: "run_receipt_sha256",
                kind: "string",
                optional: false,
                description: "SHA-256 of persisted 2brain.run-receipt/v1",
            },
        ],
        example_jq: "2brain sleep accept . --cycle <id> --json | jq '{accepted_ids, commit_sha}'",
    },
    CliCommandSchema {
        command: "sleep reject",
        payload_schema_version: Some("2brain.sleep-reject/v1"),
        root_kind: "object",
        top_level_keys: &[
            "schema_version",
            "cycle_id",
            "repo",
            "rejected_ids",
            "r12_decisions_recorded",
            "delta_tombstones_recorded",
        ],
        optional_top_level_keys: &[],
        key_paths: &[
            CliFieldSpec {
                path: "schema_version",
                kind: "string",
                optional: false,
                description: "Sleep reject schema version ('2brain.sleep-reject/v1')",
            },
            CliFieldSpec {
                path: "rejected_ids",
                kind: "array",
                optional: false,
                description: "Rejected operation identifiers",
            },
            CliFieldSpec {
                path: "r12_decisions_recorded",
                kind: "integer",
                optional: false,
                description: "Count of vault-note R12 decisions written to review-decisions.jsonl",
            },
            CliFieldSpec {
                path: "delta_tombstones_recorded",
                kind: "integer",
                optional: false,
                description: "Count of unpromoted delta signatures written to sleep-tombstones.jsonl",
            },
        ],
        example_jq: "2brain sleep reject . --cycle <id> --only op-1 --reason noise --tombstone --json",
    },
    CliCommandSchema {
        command: "sleep rollback",
        payload_schema_version: Some("2brain.sleep-rollback/v1"),
        root_kind: "object",
        top_level_keys: &[
            "schema_version",
            "cycle_id",
            "repo",
            "method",
            "branch_deleted",
            "restoring_commit_sha",
        ],
        optional_top_level_keys: &[],
        key_paths: &[
            CliFieldSpec {
                path: "schema_version",
                kind: "string",
                optional: false,
                description: "Sleep rollback schema version ('2brain.sleep-rollback/v1')",
            },
            CliFieldSpec {
                path: "method",
                kind: "string",
                optional: false,
                description: "Rollback mechanism (delete_branch|path_scoped_restoring_commit)",
            },
        ],
        example_jq: "2brain sleep rollback . --cycle <id> --json | jq '{method, branch_deleted, restoring_commit_sha}'",
    },
];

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
    CLI_SCHEMAS.iter().find(|s| s.command == selector)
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

/// Extract non-hidden flags and positional arguments directly from a live `clap::Command`
/// (excluding synthetic `help` / `version` flags).
#[must_use]
pub fn extract_clap_args(cmd: &clap::Command) -> (Vec<CliFlagSpec>, Vec<CliPositionalSpec>) {
    let mut flags = Vec::new();
    let mut positionals = Vec::new();

    for arg in cmd.get_arguments() {
        let id = arg.get_id().as_str();
        if arg.is_hide_set() || id == "help" || id == "version" {
            continue;
        }
        let help = arg.get_help().map(ToString::to_string).unwrap_or_default();
        let required = arg.is_required_set();

        if arg.is_positional() {
            positionals.push(CliPositionalSpec {
                name: id.to_owned(),
                required,
                help,
            });
        } else {
            let long = arg.get_long().map(|l| format!("--{l}"));
            let short = arg.get_short().map(|s| format!("-{s}"));
            let mut aliases: Vec<String> = Vec::new();
            if let Some(long_aliases) = arg.get_all_aliases() {
                for alias in long_aliases {
                    let formatted = format!("--{alias}");
                    if long.as_deref() != Some(formatted.as_str()) && !aliases.contains(&formatted)
                    {
                        aliases.push(formatted);
                    }
                }
            }
            if let Some(short_aliases) = arg.get_all_short_aliases() {
                for alias in short_aliases {
                    let formatted = format!("-{alias}");
                    if short.as_deref() != Some(formatted.as_str()) && !aliases.contains(&formatted)
                    {
                        aliases.push(formatted);
                    }
                }
            }
            let takes_value = arg.get_action().takes_values();
            flags.push(CliFlagSpec {
                long,
                short,
                aliases,
                takes_value,
                required,
                help,
            });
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
        if as_fields {
            for s in CLI_SCHEMAS {
                for f in s.key_paths {
                    println!("{}\t{}", s.command, format_field_line(f));
                }
            }
            return;
        }
        if as_json {
            let views: Vec<CliCommandSchemaView> = CLI_SCHEMAS
                .iter()
                .map(|s| build_schema_view(&built_root, s))
                .collect();
            let payload = serde_json::json!({
                "schema_version": CLI_SCHEMA_VERSION,
                "commands": views,
            });
            println!(
                "{}",
                serde_json::to_string_pretty(&payload).expect("json serialization")
            );
        } else {
            println!("2brain CLI JSON schemas ({CLI_SCHEMA_VERSION})");
            println!(
                "  {:<28} {:<30} {:<8} TOP-LEVEL KEYS",
                "COMMAND", "PAYLOAD SCHEMA", "ROOT"
            );
            for s in CLI_SCHEMAS {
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
        return;
    }

    let normalized = normalize_command_selector(command);
    let Some(spec) = find_command_schema(&normalized) else {
        let available: Vec<&str> = CLI_SCHEMAS.iter().map(|s| s.command).collect();
        eprintln!(
            "error: unknown schema command '{normalized}'\navailable commands: {}",
            available.join(", ")
        );
        std::process::exit(2);
    };

    if as_fields {
        for f in spec.key_paths {
            println!("{}", format_field_line(f));
        }
        return;
    }

    let view = build_schema_view(&built_root, spec);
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
