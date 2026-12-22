# ADR-0010: Agent-Friendly MCP 2.0 Surface, Progressive Schema Discovery & Self-Healing Validation

- **Status:** Implemented in `v0.6.9` (Wave 35A)
- **Date:** 2026-12-01
- **Scope:** `crates/adapters/tb-mcp`, `crates/adapters/tb-ipc`, `crates/app/tb-app`, `crates/bin/two-brain`

## Context & Measurements

Through `v0.6.8`, `2brain mcp` defaulted to `--tools concise` (`LaunchPolicy { full_schemas: false, facade_mode: false }`). Measuring the live binary against a 1,524-note vault shows why this default harms external users and autonomous MCP clients:

| Surface | `concise` (`v0.6.8` empty `{}`) | `compact` (typed, no prop desc) | **`full`** | **`facade`** |
|---|---:|---:|---:|---:|
| Read-only default (38 tools) | 5,449 B (~1,362 tok) | 11,063 B (~2,765 tok) | **13,680 B (~3,420 tok)** | **1,514 B (~378 tok)** |
| Mutations + Cognitive (64 tools) | 10,152 B (~2,538 tok) | 21,249 B (~5,312 tok) | **25,820 B (~6,455 tok)** | **2,715 B (~678 tok)** |

Four defects compounded in real client sessions (observed in Hermes agent logs):

1. **Broken zero-config default for external MCP clients:** Launching `2brain mcp /path/to/vault` emitted `"inputSchema": {"type": "object", "properties": {}}` for **all 64 tools — including `tb_describe_tool` and `tb_search_tools`**. Modern MCP clients (Claude Code, Hermes, Antigravity, Cursor) already implement client-side deferred tool loading by reading `tools/list` once into their own registry and injecting a single tool's `inputSchema` on demand. Empty `properties: {}` breaks deferred `tool_describe` and forces the model to guess argument names blind (even failing `tb_describe_tool` with `'name' is required`). Meanwhile, `--tools full` in read-only mode is only 13.6 KB (~3,420 tokens, <1.7% of a 200K window), and token-constrained clients already have `--tools facade` at 1.5–2.7 KB (4× smaller than `concise` and 10× smaller than `full`, with complete schemas).
2. **Hidden `recovery_hint` on `isError: true`:** `tb-mcp/src/lib.rs::err_text()` placed `reason_code` and `recovery_hint` only in `structured_content`, while `content[0].text` carried only the bare error string. Clients that read `content[0].text` on tool errors never saw the recovery hint.
3. **One-field-at-a-time rejections + bogus `io_error:` IPC wrapping:** Missing arguments were rejected one field per round-trip (`'type' is required` → `'field' is required`; `'repo' is required` → `'expected_hash' is required`), tripping 3-strike client circuit breakers (60-second server lockouts). Daemon `AppError::InvalidArguments` responses also fell through `tb-ipc::decode_ipc_error` into `AppError::Io`, emitting misleading `io_error: invalid_arguments:` prefixes.
4. **Missing MCP `ToolAnnotations` & `tb_diagnostics.severity`:** `rmcp 3.9` supports standard MCP `ToolAnnotations` (`readOnlyHint`, `destructiveHint`, `idempotentHint`, `openWorldHint`), yet `build_tool_catalog` emitted `annotations: None`. Note that `tb_record_decision` and `tb_record_feedback` live on `FacadeRouter::Analyze` while mutating state, so annotations must be declared explicitly per tool and folded dynamically for facade routers. Additionally, `tb_diagnostics` lacked an optional `severity` filter.

## Decision

1. **Promote `--tools full` to the out-of-the-box default (Pit of Success):**
   - Replace `(full_schemas: bool, facade_mode: bool)` on `LaunchPolicy` with an algebraic enum `ToolsMode::{Full, Concise, Facade}` (`#[default] Full`), making invalid flag combinations unrepresentable at compile time.
   - Default CLI `--tools` to `full` so zero-config `2brain mcp <vault>` works on call #1 in Claude Desktop, Claude Code, Cursor, Codex CLI, Hermes, and Antigravity.
   - Keep `--tools facade` as the recommended opt-in for ultra-compact contexts (~378–678 tokens, 2–4 effect-partitioned routers).
   - Keep `--tools concise` as a repaired opt-in: `tb_describe_tool` and `tb_search_tools` ALWAYS emit their full `inputSchema`, and all other tools emit compact typed schemas (`type`, `required`, typed `properties` with prose `description` fields stripped) — never empty `{}`.
   - Omit `additionalProperties: false` from advertised `inputSchema` so strict client validators do not reject supported legacy aliases (`member`, `query`/`name`).
2. **Self-healing single-round argument validation & visible text hints:**
   - Add one schema-driven pre-dispatch validator in `tb-mcp` backed directly by `schemas::full_schema_for(tool_name)` (zero hardcoded per-tool parameter lists): check all `required` keys and top-level JSON types in one pass and return ALL missing/mismatched fields + compact parameter signature in one `policy/arguments:` error.
   - Include `| hint: <recovery_hint>` directly inside `content[0].text` in `err_text()` while preserving the `structured_content` JSON envelope (`error`, `reason_code`, `recovery_hint`).
   - Fix `tb-ipc::decode_ipc_error` so `invalid_arguments:` decodes back into `AppError::InvalidArguments` (never `AppError::Io`).
3. **Single-source MCP `ToolAnnotations`:**
   - Declare explicit `read_only`, `destructive`, and `idempotent` booleans on `ToolSpec` in `crates/adapters/tb-mcp/src/catalog.rs` (marking `tb_record_decision` and `tb_record_feedback` accurately as `read_only: false, destructive: false`; destructive overwrites/deletes/renames as `destructive: true`; setting `open_world_hint: Some(false)` across all workspace-confined tools).
   - For `--tools facade`, compute each router's `ToolAnnotations` dynamically by folding over its enabled `ToolSpec`s (`read_only = all`, `destructive = any`, `idempotent = all`, `open_world = false`). Verify parity in unit tests.
4. **Additive `tb_diagnostics.severity` filter:**
   - Accept optional `severity: "error" | "warning" | "drift" | "info"` (`"info"` aliasing `tb_schema::Severity::Drift`, case-insensitive trim) on `tb_diagnostics` across `tb-app`, `tb-ipc`, `tb-mcp`, and `schemas.rs`, failing closed with `policy/arguments` / `invalid_arguments` on empty or unknown values.

## Consequences

- **Positive:** Zero-config `2brain mcp <vault>` works reliably on call #1 across standard MCP clients; deferred-loading clients pay ~0 upfront tokens; any argument error self-heals on attempt #2 instead of tripping 3-strike circuit breakers; `ToolAnnotations` improve client safety UX without replacing server-side `SEM-02` / `--allow-mutations` enforcement.
- **Tradeoff:** Clients without deferred tool loading running default read-only mode receive ~3.4K tokens instead of ~1.4K tokens (<1.7% of a 200K window), and can opt into `--tools facade` (~378 tokens) whenever needed.
- **Reversibility:** Tier 1–2; preserved the Wave 35A tool counts (`38` RO / `54` core / `15` cognitive / `1` ingest / `5` workflows; cognitive expanded to `16` in Wave 44 with `tb_actualization_queue`) and passes the full `23 cases + SEM-48` semantic suite.
