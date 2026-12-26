//! Single-source declarative MCP tool catalog (`Wave 24` / Rule #36).
//!
//! Drives:
//! - `build_tool_catalog` (preserving exact 38 default RO / 54 core / 16 cognitive / 5 workflow counts)
//! - `facade.rs` router action lists (`tb_query`, `tb_mutate`, `tb_analyze`, `tb_help`)
//! - `is_mutating_tool`, `is_cognitive_tool`, `is_budget_exempt_tool`
//! - Rule #18 workspace-wide blocklist, explicit-repo exemptions, and `scope_repo` injection
//! - Dynamic CLI introspection (`2brain mcp --info`, `2brain info --json`)

use rmcp::model::ToolAnnotations;
use serde::{Deserialize, Serialize};

/// Launch-grant tier governing when a tool is advertised in `tools/list`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ToolTier {
    /// Default read-only baseline (exact 38 tools).
    ReadOnly,
    /// Core file/graph/batch mutations behind `--allow-mutations` (11 tools).
    Mutation,
    /// Repository dependency mutations behind `--allow-mutations --allow-composition` (2 tools).
    Composition,
    /// Workspace member mutations behind `--allow-mutations --allow-workspace-shape` (3 tools).
    WorkspaceShape,
    /// Inline ingest pipeline behind `--allow-mutations --allow-ingest` (1 tool).
    Ingest,
    /// Cognitive analytics & review decisions behind `--allow-cognitive` (16 tools).
    Cognitive,
    /// Durable TaskPacket / ProcedureSpec / Investigation workflow tools behind `--allow-workflows` (5 tools).
    Workflow,
    /// Session-scoped utility not advertised in the 38-tool default RO baseline,
    /// yet searchable via `tb_search_tools`, describable via `tb_describe_tool`,
    /// and routable via `tb_query(action="response_ring")`.
    SessionInternal,
}

/// Facade router owning this tool under `--tools facade`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum FacadeRouter {
    Query,
    Mutate,
    Analyze,
    Help,
}

/// Declarative single-source specification for one MCP tool.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ToolSpec {
    pub name: &'static str,
    pub action: &'static str,
    pub description: &'static str,
    pub tier: ToolTier,
    pub facade_router: FacadeRouter,
    pub is_mutating: bool,
    pub read_only: bool,
    pub destructive: bool,
    pub idempotent: bool,
    pub budget_exempt: bool,
    pub blocked_under_repo_policy: bool,
    pub exempt_from_explicit_repo_arg: bool,
    pub inject_scope_repo: bool,
}

/// Pure capability-grant flags controlling which [`ToolTier`]s are enabled in the catalog.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct CapabilityGrants {
    pub allow_mutations: bool,
    pub allow_composition: bool,
    pub allow_workspace_shape: bool,
    pub allow_ingest: bool,
    pub allow_cognitive: bool,
    pub allow_workflows: bool,
}

impl ToolSpec {
    #[must_use]
    pub const fn is_enabled_for(&self, grants: CapabilityGrants) -> bool {
        match self.tier {
            ToolTier::ReadOnly => true,
            ToolTier::Mutation => grants.allow_mutations,
            ToolTier::Composition => grants.allow_mutations && grants.allow_composition,
            ToolTier::WorkspaceShape => grants.allow_mutations && grants.allow_workspace_shape,
            ToolTier::Ingest => grants.allow_mutations && grants.allow_ingest,
            ToolTier::Cognitive => grants.allow_cognitive,
            ToolTier::Workflow => grants.allow_workflows,
            ToolTier::SessionInternal => false,
        }
    }

    #[must_use]
    pub const fn is_searchable_for(&self, grants: CapabilityGrants) -> bool {
        matches!(self.tier, ToolTier::SessionInternal) || self.is_enabled_for(grants)
    }

    /// Build standard MCP `ToolAnnotations` (`openWorldHint = false` across all workspace-confined tools).
    #[must_use]
    pub fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations::new()
            .read_only(self.read_only)
            .destructive(self.destructive)
            .idempotent(self.idempotent)
            .open_world(false)
    }
}

/// Dynamic tool-surface counts derived directly from [`TOOL_CATALOG`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CatalogSummary {
    pub readonly: usize,
    pub mutations: usize,
    pub composition: usize,
    pub workspace_shape: usize,
    pub core_total: usize,
    pub ingest: usize,
    pub cognitive: usize,
    pub workflows: usize,
    pub session_internal: usize,
    pub advertised_max: usize,
    pub total_specs: usize,
}

const fn ro(name: &'static str, action: &'static str, description: &'static str) -> ToolSpec {
    ToolSpec {
        name,
        action,
        description,
        tier: ToolTier::ReadOnly,
        facade_router: FacadeRouter::Query,
        is_mutating: false,
        read_only: true,
        destructive: false,
        idempotent: true,
        budget_exempt: false,
        blocked_under_repo_policy: false,
        exempt_from_explicit_repo_arg: false,
        inject_scope_repo: false,
    }
}

const fn mut_spec(
    name: &'static str,
    action: &'static str,
    description: &'static str,
    tier: ToolTier,
) -> ToolSpec {
    ToolSpec {
        name,
        action,
        description,
        tier,
        facade_router: FacadeRouter::Mutate,
        is_mutating: true,
        read_only: false,
        destructive: true,
        idempotent: false,
        budget_exempt: false,
        blocked_under_repo_policy: false,
        exempt_from_explicit_repo_arg: false,
        inject_scope_repo: false,
    }
}

const fn cog(name: &'static str, action: &'static str, description: &'static str) -> ToolSpec {
    ToolSpec {
        name,
        action,
        description,
        tier: ToolTier::Cognitive,
        facade_router: FacadeRouter::Analyze,
        is_mutating: false,
        read_only: true,
        destructive: false,
        idempotent: true,
        budget_exempt: false,
        blocked_under_repo_policy: false,
        exempt_from_explicit_repo_arg: false,
        inject_scope_repo: false,
    }
}

/// Canonical single-source table of every 2brain MCP tool.
pub const TOOL_CATALOG: &[ToolSpec] = &[
    // ── Read-Only Baseline (exact 38 tools) ──────────────────────────────────
    ro(
        "tb_anchors",
        "anchors",
        "List heading and ^block-id anchors in a note.",
    ),
    ro(
        "tb_block_ids",
        "block_ids",
        "List ^block-id anchors in a note.",
    ),
    ToolSpec {
        inject_scope_repo: true,
        ..ro(
            "tb_candidates",
            "candidates",
            "Find untyped notes whose fields satisfy a type.",
        )
    },
    ToolSpec {
        inject_scope_repo: true,
        ..ro(
            "tb_children",
            "children",
            "List outgoing references of a note.",
        )
    },
    ToolSpec {
        budget_exempt: true,
        ..ro(
            "tb_content",
            "content",
            "Read a note's exact UTF-8 content, SHA-256, and hash.",
        )
    },
    ToolSpec {
        budget_exempt: true,
        ..ro(
            "tb_context",
            "context",
            "Assemble a bounded, revision-consistent evidence pack.",
        )
    },
    ToolSpec {
        facade_router: FacadeRouter::Help,
        budget_exempt: true,
        ..ro(
            "tb_describe_tool",
            "describe_tool",
            "Return the full schema of one tool.",
        )
    },
    ro(
        "tb_diagnostics",
        "diagnostics",
        "List schema, UTF-8, and link diagnostics.",
    ),
    ro(
        "tb_files",
        "files",
        "List indexed markdown files with paging.",
    ),
    ToolSpec {
        inject_scope_repo: true,
        ..ro(
            "tb_follow",
            "follow",
            "Resolve a wikilink target from a member.",
        )
    },
    ro(
        "tb_frontmatter",
        "frontmatter",
        "Read parsed YAML frontmatter fields of a note.",
    ),
    ToolSpec {
        blocked_under_repo_policy: true,
        ..ro(
            "tb_graph_health",
            "graph_health",
            "Report cycles, bridges, articulation points, and triangles.",
        )
    },
    ro(
        "tb_grep",
        "grep",
        "Literal substring search across notes (distinct from BM25).",
    ),
    ToolSpec {
        blocked_under_repo_policy: true,
        ..ro(
            "tb_hubs",
            "hubs",
            "Rank notes by inbound references (structural vs navigational).",
        )
    },
    ro(
        "tb_imports",
        "imports",
        "List declared repository dependencies.",
    ),
    ro(
        "tb_instances",
        "instances",
        "List typed notes across the workspace.",
    ),
    ToolSpec {
        inject_scope_repo: true,
        ..ro(
            "tb_instances_of",
            "instances_of",
            "List notes declaring a specific type.",
        )
    },
    ToolSpec {
        blocked_under_repo_policy: true,
        ..ro(
            "tb_members",
            "members",
            "List workspace members and their roots.",
        )
    },
    ToolSpec {
        budget_exempt: true,
        blocked_under_repo_policy: true,
        ..ro(
            "tb_mutation_outcome",
            "mutation_outcome",
            "Query durable outcome state for a request_id.",
        )
    },
    ToolSpec {
        inject_scope_repo: true,
        ..ro(
            "tb_neighborhood",
            "neighborhood",
            "Walk a bounded typed neighborhood around a note.",
        )
    },
    ro(
        "tb_overview",
        "overview",
        "Summarize corpus counts, diagnostics, and graph shape.",
    ),
    ToolSpec {
        inject_scope_repo: true,
        ..ro(
            "tb_preview_mutation",
            "preview_mutation",
            "Preview a planned mutation without applying it.",
        )
    },
    ToolSpec {
        budget_exempt: true,
        blocked_under_repo_policy: true,
        ..ro(
            "tb_reconcile",
            "reconcile",
            "Compare current file state after an outcome_unknown mutation.",
        )
    },
    ToolSpec {
        inject_scope_repo: true,
        ..ro(
            "tb_references",
            "references",
            "List incoming and outgoing edges for a note.",
        )
    },
    ToolSpec {
        blocked_under_repo_policy: true,
        ..ro(
            "tb_resolve_member",
            "resolve_member",
            "Map an absolute path to its workspace member.",
        )
    },
    ToolSpec {
        inject_scope_repo: true,
        ..ro(
            "tb_resolved",
            "resolved",
            "List wikilink resolution outcomes for a note.",
        )
    },
    ToolSpec {
        blocked_under_repo_policy: true,
        ..ro(
            "tb_rollback_preview",
            "rollback_preview",
            "Preview paths affected by rolling back a commit.",
        )
    },
    ro(
        "tb_search",
        "search",
        "Rank notes by BM25 + body proximity + rare-term title lift.",
    ),
    ToolSpec {
        facade_router: FacadeRouter::Help,
        ..ro(
            "tb_search_tools",
            "search_tools",
            "Search available tools by name or description.",
        )
    },
    ro(
        "tb_semantic_tokens",
        "semantic_tokens",
        "Return parsed wikilink spans for a note.",
    ),
    ToolSpec {
        inject_scope_repo: true,
        ..ro("tb_subtypes", "subtypes", "List direct subtypes of a type.")
    },
    ro(
        "tb_top_level_dirs",
        "top_level_dirs",
        "List top-level directories and file counts.",
    ),
    ToolSpec {
        inject_scope_repo: true,
        ..ro(
            "tb_type",
            "type",
            "Inspect one type definition and its effective fields.",
        )
    },
    ToolSpec {
        inject_scope_repo: true,
        ..ro(
            "tb_type_tree",
            "type_tree",
            "Inspect the type inheritance hierarchy.",
        )
    },
    ro(
        "tb_typed",
        "typed",
        "List typed notes across the workspace.",
    ),
    ro("tb_types", "types", "List all loaded type definitions."),
    ToolSpec {
        inject_scope_repo: true,
        ..ro(
            "tb_validate_value",
            "validate_value",
            "Validate a single field value against a type definition.",
        )
    },
    ToolSpec {
        blocked_under_repo_policy: true,
        ..ro("tb_watch", "watch", "Wait for workspace snapshot changes.")
    },
    // ── Session-Internal Utility (outside 38-tool default baseline) ──────────
    ToolSpec {
        name: "tb_response_ring",
        action: "response_ring",
        description: "Inspect, slice, or grep live-verified session ResponseRing entries.",
        tier: ToolTier::SessionInternal,
        facade_router: FacadeRouter::Query,
        is_mutating: false,
        read_only: true,
        destructive: false,
        idempotent: true,
        budget_exempt: false,
        blocked_under_repo_policy: false,
        exempt_from_explicit_repo_arg: true,
        inject_scope_repo: false,
    },
    // ── Core Mutations (11) ──────────────────────────────────────────────────
    ToolSpec {
        destructive: false,
        ..mut_spec(
            "tb_assign_block_id",
            "assign_block_id",
            "Assign a ^block-id to a block in a note.",
            ToolTier::Mutation,
        )
    },
    ToolSpec {
        exempt_from_explicit_repo_arg: true,
        ..mut_spec(
            "tb_batch",
            "batch",
            "Apply a batch of mutations atomically.",
            ToolTier::Mutation,
        )
    },
    ToolSpec {
        destructive: false,
        ..mut_spec(
            "tb_create_file",
            "create_file",
            "Create a new note (refuses existing paths).",
            ToolTier::Mutation,
        )
    },
    mut_spec(
        "tb_delete_file",
        "delete_file",
        "Delete a note after full tb_content read and CAS check.",
        ToolTier::Mutation,
    ),
    mut_spec(
        "tb_edit_file",
        "edit_file",
        "Edit a note after full tb_content read and CAS check.",
        ToolTier::Mutation,
    ),
    mut_spec(
        "tb_inline",
        "inline",
        "Inline a target note into a caller note.",
        ToolTier::Mutation,
    ),
    mut_spec(
        "tb_promote",
        "promote",
        "Promote a block or record to its own note.",
        ToolTier::Mutation,
    ),
    mut_spec(
        "tb_rename",
        "rename",
        "Rename a note and update inbound wikilinks.",
        ToolTier::Mutation,
    ),
    mut_spec(
        "tb_rename_block_id",
        "rename_block_id",
        "Rename a ^block-id and update references.",
        ToolTier::Mutation,
    ),
    mut_spec(
        "tb_rename_type",
        "rename_type",
        "Rename a type definition and update instances.",
        ToolTier::Mutation,
    ),
    mut_spec(
        "tb_write_file",
        "write_file",
        "Replace a note after full tb_content read and CAS check.",
        ToolTier::Mutation,
    ),
    // ── Composition Mutations (2) ────────────────────────────────────────────
    ToolSpec {
        destructive: false,
        idempotent: true,
        ..mut_spec(
            "tb_add_dep",
            "add_dep",
            "Add a repository dependency.",
            ToolTier::Composition,
        )
    },
    ToolSpec {
        idempotent: true,
        ..mut_spec(
            "tb_remove_dep",
            "remove_dep",
            "Remove a repository dependency.",
            ToolTier::Composition,
        )
    },
    // ── Workspace Shape Mutations (3) ────────────────────────────────────────
    ToolSpec {
        destructive: false,
        blocked_under_repo_policy: true,
        ..mut_spec(
            "tb_add_workspace_member",
            "add_workspace_member",
            "Add a member to the workspace.",
            ToolTier::WorkspaceShape,
        )
    },
    ToolSpec {
        blocked_under_repo_policy: true,
        ..mut_spec(
            "tb_remove_workspace_member",
            "remove_workspace_member",
            "Remove a member from the workspace.",
            ToolTier::WorkspaceShape,
        )
    },
    ToolSpec {
        destructive: false,
        idempotent: true,
        blocked_under_repo_policy: true,
        ..mut_spec(
            "tb_set_workspace_member_role",
            "set_workspace_member_role",
            "Change a workspace member's role.",
            ToolTier::WorkspaceShape,
        )
    },
    // ── Ingest Mutation (1) ──────────────────────────────────────────────────
    mut_spec(
        "tb_ingest",
        "ingest",
        "Convert inline md/txt/html/csv/json/jsonl payloads into typed notes with fail-closed schema/link/dedup/description gates.",
        ToolTier::Ingest,
    ),
    // ── Cognitive Analytics & Review Decisions (16) ──────────────────────────
    ToolSpec {
        blocked_under_repo_policy: true,
        ..cog(
            "tb_orient",
            "orient",
            "Return a compact ~400-token structural contextual hint (communities, gateways, peel bridges, gaps).",
        )
    },
    cog(
        "tb_wakeup",
        "wakeup",
        "Return a deterministic ~500-token cold-start Markdown digest (scale, active governance, fast top communities, hubs, diagnostics; Rule #18 repo-isolated).",
    ),
    ToolSpec {
        blocked_under_repo_policy: true,
        ..cog(
            "tb_analyze_topology",
            "analyze_topology",
            "Run CSR Brandes betweenness, conceptual gateways, Leiden+NMI+Null Callon communities, and Peel-the-Onion.",
        )
    },
    ToolSpec {
        blocked_under_repo_policy: true,
        ..cog(
            "tb_detect_gaps",
            "detect_gaps",
            "Detect Dual-Layer (Link ⊕ Rare-IDF) structural gaps with template & anti-tautology filters.",
        )
    },
    ToolSpec {
        blocked_under_repo_policy: true,
        ..cog(
            "tb_audit_bias",
            "audit_bias",
            "Audit a draft answer against source notes to surface omitted blind-spot clusters.",
        )
    },
    ToolSpec {
        blocked_under_repo_policy: true,
        ..cog(
            "tb_audit_contradictions",
            "audit_contradictions",
            "Audit D03 claims, R14 temporal validity, and Polysingularity contradictions (preserves both poles).",
        )
    },
    ToolSpec {
        blocked_under_repo_policy: true,
        ..cog(
            "tb_fragility_report",
            "fragility_report",
            "Analyze articulation-point hub fragility and recommend overloaded MOC map+satellite splits.",
        )
    },
    ToolSpec {
        inject_scope_repo: true,
        ..cog(
            "tb_blast_radius",
            "blast_radius",
            "Compute Epistemic Blast Radius and risk level for a target note (Rule #18 repo-isolated).",
        )
    },
    cog(
        "tb_health_grade",
        "health_grade",
        "Compute multi-axis Vault Health Grade (A-F, Gini degree inequality, K-Core depth, HITS authorities).",
    ),
    cog(
        "tb_doctor",
        "doctor",
        "Run read-only DAG workspace diagnostics (config, schema, 6-class broken-link root causes, anchor drift, descriptions, graph health, governance) with 2brain.doctor/v1 schema.",
    ),
    cog(
        "tb_surprising_connections",
        "surprising_connections",
        "Surface unexpected rare cross-community bridges and low-degree 2-hop connectors (2brain.surprising/v1, Rule #18 repo-isolated).",
    ),
    ToolSpec {
        blocked_under_repo_policy: true,
        ..cog(
            "tb_diff_graphs",
            "diff_graphs",
            "Compare two Git snapshots (G(T1) -> G(T2)) for topological drift and Change-Driven Decay.",
        )
    },
    cog(
        "tb_actualization_queue",
        "actualization_queue",
        "Build prioritized knowledge actualization queue combining source-hash drift, change-driven decay, contradictions, feedback-reinforced half-life, and ReTree downstream cascade invalidation (2brain.actualization/v1, Rule #18 repo-isolated).",
    ),
    ToolSpec {
        is_mutating: true,
        read_only: false,
        destructive: false,
        idempotent: false,
        blocked_under_repo_policy: true,
        ..cog(
            "tb_record_decision",
            "record_decision",
            "Persist a D07/D11 review decision (accept/dismiss/defer/keep_separate) into workspace Negative Memory (supports SEP-2663 elicitation).",
        )
    },
    ToolSpec {
        blocked_under_repo_policy: true,
        ..cog(
            "tb_list_decisions",
            "list_decisions",
            "List persisted D07/D11 review decisions from workspace Negative Memory.",
        )
    },
    ToolSpec {
        read_only: false,
        destructive: false,
        idempotent: false,
        ..cog(
            "tb_record_feedback",
            "record_feedback",
            "Record a retrieval selection feedback event (query, selected note, skipped_above) for adaptive re-ranking.",
        )
    },
    // ── Durable Workflows & Procedures (5) ───────────────────────────────────
    ToolSpec {
        name: "tb_task_checkpoint",
        action: "task_checkpoint",
        description: "Create or CAS-update a durable D08 TaskPacket preserving critical obligations and spent budget.",
        tier: ToolTier::Workflow,
        facade_router: FacadeRouter::Mutate,
        is_mutating: true,
        read_only: false,
        destructive: false,
        idempotent: false,
        budget_exempt: true,
        blocked_under_repo_policy: false,
        exempt_from_explicit_repo_arg: true,
        inject_scope_repo: false,
    },
    ToolSpec {
        name: "tb_task_resume",
        action: "task_resume",
        description: "Resume a durable D08 TaskPacket by task_id with repository revocation re-checks.",
        tier: ToolTier::Workflow,
        facade_router: FacadeRouter::Query,
        is_mutating: false,
        read_only: true,
        destructive: false,
        idempotent: true,
        budget_exempt: true,
        blocked_under_repo_policy: false,
        exempt_from_explicit_repo_arg: true,
        inject_scope_repo: false,
    },
    ToolSpec {
        name: "tb_task_list",
        action: "task_list",
        description: "List persisted D08 TaskPackets visible under current repository access policy.",
        tier: ToolTier::Workflow,
        facade_router: FacadeRouter::Query,
        is_mutating: false,
        read_only: true,
        destructive: false,
        idempotent: true,
        budget_exempt: true,
        blocked_under_repo_policy: false,
        exempt_from_explicit_repo_arg: true,
        inject_scope_repo: false,
    },
    ToolSpec {
        name: "tb_task_next_step",
        action: "task_next_step",
        description: "Evaluate the next bounded InvestigationSession step (U8/R13) for a persisted D08 TaskPacket.",
        tier: ToolTier::Workflow,
        facade_router: FacadeRouter::Query,
        is_mutating: false,
        read_only: true,
        destructive: false,
        idempotent: true,
        budget_exempt: true,
        blocked_under_repo_policy: false,
        exempt_from_explicit_repo_arg: true,
        inject_scope_repo: false,
    },
    ToolSpec {
        name: "tb_run_procedure",
        action: "run_procedure",
        description: "Run or dry-run a granted D09 ProcedureSpec with independent postcondition checks and D10 RunReceipt.",
        tier: ToolTier::Workflow,
        facade_router: FacadeRouter::Mutate,
        is_mutating: true,
        read_only: false,
        destructive: true,
        idempotent: false,
        budget_exempt: true,
        blocked_under_repo_policy: false,
        exempt_from_explicit_repo_arg: true,
        inject_scope_repo: false,
    },
];

/// Look up a single tool specification by exact MCP tool name (`tb_*`).
#[must_use]
pub fn find_tool_spec(name: &str) -> Option<&'static ToolSpec> {
    TOOL_CATALOG.iter().find(|s| s.name == name)
}

/// Look up a single tool specification by action suffix (without `tb_` prefix).
#[must_use]
pub fn find_tool_by_action(action: &str) -> Option<&'static ToolSpec> {
    TOOL_CATALOG.iter().find(|s| s.action == action)
}

/// Compute live summary counts directly from [`TOOL_CATALOG`].
#[must_use]
pub fn catalog_summary() -> CatalogSummary {
    let mut readonly = 0usize;
    let mut mutations = 0usize;
    let mut composition = 0usize;
    let mut workspace_shape = 0usize;
    let mut ingest = 0usize;
    let mut cognitive = 0usize;
    let mut workflows = 0usize;
    let mut session_internal = 0usize;

    for spec in TOOL_CATALOG {
        match spec.tier {
            ToolTier::ReadOnly => readonly += 1,
            ToolTier::Mutation => mutations += 1,
            ToolTier::Composition => composition += 1,
            ToolTier::WorkspaceShape => workspace_shape += 1,
            ToolTier::Ingest => ingest += 1,
            ToolTier::Cognitive => cognitive += 1,
            ToolTier::Workflow => workflows += 1,
            ToolTier::SessionInternal => session_internal += 1,
        }
    }
    let core_total = readonly + mutations + composition + workspace_shape;
    let advertised_max = core_total + ingest + cognitive + workflows;
    CatalogSummary {
        readonly,
        mutations,
        composition,
        workspace_shape,
        core_total,
        ingest,
        cognitive,
        workflows,
        session_internal,
        advertised_max,
        total_specs: TOOL_CATALOG.len(),
    }
}

#[must_use]
pub fn is_mutating_tool(name: &str) -> bool {
    find_tool_spec(name).is_some_and(|s| s.is_mutating)
}

#[must_use]
pub fn is_cognitive_tool(name: &str) -> bool {
    find_tool_spec(name).is_some_and(|s| s.tier == ToolTier::Cognitive)
}

#[must_use]
pub fn is_budget_exempt_tool(name: &str) -> bool {
    find_tool_spec(name).is_some_and(|s| s.budget_exempt)
}

#[must_use]
pub fn is_blocked_under_repo_policy(name: &str) -> bool {
    find_tool_spec(name).is_some_and(|s| s.blocked_under_repo_policy)
}

#[must_use]
pub fn is_exempt_from_explicit_repo_arg(name: &str) -> bool {
    find_tool_spec(name).is_some_and(|s| s.exempt_from_explicit_repo_arg)
}

#[must_use]
pub fn should_inject_scope_repo(name: &str) -> bool {
    find_tool_spec(name).is_some_and(|s| s.inject_scope_repo)
}
