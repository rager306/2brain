# Contributing to 2brain

Thank you for your interest in contributing to **2brain**, an independent **MIT-licensed** typed knowledge graph engine and MCP 2.0 server written in Rust (Edition 2024).

## Repository Boundaries

- **Clean-room MIT licensing:** Every third-party dependency must pass `deny.toml` (permissive licenses only: MIT, Apache-2.0, BSD, BSL-1.0, ISC, Zlib, Unicode-3.0, CDLA-Permissive-2.0). Never copy non-MIT source code into any crate.
- **17-crate hexagonal architecture:** Compile-time layer dependencies are enforced automatically by `python3 scripts/check_layer_deps.py` (see [`ARCHITECTURE.md`](ARCHITECTURE.md)):
  - `crates/domain/*` (8 crates): pure domain logic, zero I/O, zero `tokio`/`rmcp`/`notify`/`fs4`/`clap`, Miri-clean (`tb-contracts`, `tb-syntax`, `tb-schema`, `tb-graph`, `tb-search`, `tb-cognition`, `tb-gardener`, `tb-research`).
  - `crates/app/tb-app`: application orchestration depending only on `crates/domain/*`, exposing port traits.
  - `crates/adapters/*` (7 crates): concrete filesystem/Git, journal, skills, IPC, and MCP adapters, plus optional offline-only `--features gardener` (`tb-llm`) and `--features research` (`tb-web`) adapters strictly isolated from `daemon` and `mcp`.
  - `crates/bin/two-brain`: composition root producing the single `2brain` binary.
- **Standards & review:** Read [`CODING_STANDARDS.md`](CODING_STANDARDS.md) and [`REVIEW.md`](REVIEW.md) before opening a PR. Update them in the same change when establishing or retiring an invariant.

## Local Development Workflow

Requires Rust `1.99+` (pinned to `1.100.1` in `rust-toolchain.toml`), `just`, `cargo-nextest`, `cargo-deny`, and `cargo-shear`.

```bash
# Fast crate-scoped edit loop
just check two-brain
just test tb-app

# Pre-commit fast gate (<10s: rustfmt, hexagonal layer check, clippy -D warnings)
just gate-fast

# Full Tier-1 verification gate (required before opening a PR)
just gate

# Pure-domain undefined-behavior verification (Miri)
just miri tb-contracts
just miri tb-search
just miri tb-cognition
```

When adding or modifying CLI `--json` commands, update `crates/bin/two-brain/src/schema_cmd/` and verify `2brain schema <command>` matches live output. When adding or modifying MCP tools, update the single-source `TOOL_CATALOG` in `crates/adapters/tb-mcp/src/catalog.rs`.

## Commit & Pull Request Conventions

- Use **Conventional Commits** (`feat:`, `fix:`, `docs:`, `refactor:`, `test:`, `chore:`, with `!` or `BREAKING CHANGE:` for breaking changes).
- Keep pull requests focused, include tests covering both happy and fail-closed paths, and avoid unrelated formatting churn.

## AI-Assisted Contributions

AI coding tools are welcome under full author accountability: you must understand and take responsibility for every line you submit, run `just gate` locally before opening a PR, and disclose AI assistance in commit messages or PR descriptions with an `Assisted-by: <tool/model>` trailer. Unreviewed or uncomprehended AI-generated pull requests may be closed without review.
