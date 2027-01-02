# ADR-0005: `.2brain/` Runtime Directory Layout & `tb.*` Identity

- **Status:** Accepted (historical lineage record)
- **Date:** 2026-11-16
- **Scope:** Workspace layout (`.2brain/`), repository manifests, device-global `2BRAIN_HOME`, MCP/schema identity (`tb_*`, `io.2brain/*`, `2brain.*`)

## Context

`2brain` indexes ordinary Markdown repositories alongside multi-member workspaces without polluting authored notes or conflicting with Git history. Earlier prototypes mixed engine caches, manifests, and ignore rules into ad-hoc top-level dotfiles and inconsistent tool prefixes across CLI and MCP surfaces.

## Decision

1. **Per-repository `.2brain/` directory:** Consolidate repository-scoped metadata and engine state under `.2brain/` (specified normatively in [`spec/01-workspace-and-syntax.md`](../../spec/01-workspace-and-syntax.md)):
   - `.2brain/repo.yaml` — canonical repository manifest (`name`, optional `description`, `deps`, and optional `memory_root`).
   - `.2brain/ignore` — optional gitignore-style corpus exclusion patterns for operational dotfiles.
   - `.2brain/engine/` — runtime-only state (journals, locks, caches, receipts, outcome registry), always excluded from note indexing and graph nodes.
2. **Device-global `2BRAIN_HOME`:** Resolve device-level configuration (such as `engine/config/repos.yaml` for cross-repo `deps`) under `2BRAIN_HOME`, defaulting to `$HOME/.2brain` when unset.
3. **Canonical `2brain` / `tb.*` identity:** Standardize external identifiers across crates, protocols, and schemas:
   - Rust library crates use the `tb-*` prefix (`tb-contracts`, `tb-app`, `tb-mcp`, `tb-journal`, etc.), wired together by the `two-brain` binary crate (`crates/bin/two-brain`) producing the single `2brain` executable.
   - MCP tools use the `tb_*` namespace (`tb_search`, `tb_content`, `tb_context`, etc.), protocol metadata uses `io.2brain/*` (`_meta["io.2brain/generation"]`), and versioned JSON envelopes use `2brain.<contract>/v<N>`.

## Consequences

- **Positive:** Clean separation between authored Markdown knowledge and runtime artifacts, deterministic single-folder and multi-member discovery, and collision-free protocol identifiers across CLI, IPC, and MCP 2.0.
- **Maintenance:** Any new engine state file MUST live under `.2brain/engine/` (or `2BRAIN_HOME/engine/`) so corpus scanners, ignore boundaries, and symlink confinement rules apply uniformly.
