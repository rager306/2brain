# 2brain

[![CI](https://img.shields.io/github/actions/workflow/status/rager306/2brain/ci.yml?branch=main&label=CI)](https://github.com/rager306/2brain/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/rager306/2brain)](https://github.com/rager306/2brain/releases/latest)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Rust 1.99+](https://img.shields.io/badge/rust-1.99%2B-orange.svg)](rust-toolchain.toml)

Clean-room, **MIT-licensed**, single-binary typed knowledge graph engine and **MCP 2.0 (`2026-07-28`)** server written in Rust (Edition 2024).

Markdown files are the source of truth: notes declare YAML frontmatter schemas (`*.type.yaml`), connect through `[[wiki-links]]` and addressable `^block-ids`, and are served to humans and AI agents over a fail-closed, revision-pinned write gate.

## What it is — and is not

- **One binary, zero runtime dependencies:** bundles the Unix-socket daemon (`2brain daemon`), stdio & Streamable HTTP MCP 2.0 server (`2brain mcp`), offline enrichment/ingest/backup CLIs, graph & epistemic analytics, and a paired G5 experiment harness.
- **Fail-closed by default:** read-only MCP startup advertises 38 read tools and zero write tools. Mutations require `--allow-mutations`, a complete non-truncated `tb_content` read (`SEM-02`), CAS SHA-256 verification, and optional `--require-risk-ack` HMAC tokens for high blast-radius changes.
- **Not a database or note editor:** files live in Git; the CSR graph, 5-field BM25 index, and cognitive caches are derived in memory.
- **Not an LLM wrapper on the serving path:** serving (`daemon`, `mcp`, `crates/domain/*`) is pure deterministic Rust (`0` external API calls). Optional offline curation (`--features gardener`: `2brain enrich llm`, `2brain garden`), deep research (`--features research`: `2brain research`), and repository sleep consolidation (`2brain sleep`) run strictly outside the request path behind Git-rehearsed procedures and paired G5/continual-learning gates.

---

## Quick Start

### 1. Build

```bash
# Requires Rust 1.99+ (pinned to 1.100.1 in rust-toolchain.toml)
cargo build --release -p two-brain --bin 2brain
# Optional flat-slab F16 hybrid reranker + semantic recall:
cargo build --release -p two-brain --bin 2brain --features hybrid-rerank
```

### 2. Initialize & verify a vault in 30 seconds

```bash
2brain init ./my-vault && 2brain doctor ./my-vault --strict
```

Expected output:

```text
Initialized 2brain workspace '/abs/path/to/my-vault' (member: my-vault, files: 7, git: initialized)
Next: 2brain doctor /abs/path/to/my-vault --strict
2brain doctor [HEALTHY] '/abs/path/to/my-vault' (19.0 ms)
  summary      checks=13 pass=13 warn=0 error=0 skip=0 (safe_fixes=0 unsafe_fixes=0 manual=0)
  [PASS ] schema/types-and-frontmatter       Schema validation clean (2 registered type(s))
  [PASS ] graph/connectivity-and-fragility   Grade A (100.0/100): nodes=3 edges=6 isolated=0 overloaded_hubs=0 gini=0.000
```

Then start the shared Unix-socket daemon or run single-pass checks on any workspace:

```bash
2brain check ./my-vault                           # single-pass parse, schema, links, descriptions
2brain daemon start ./my-vault                    # shared hot graph over Unix socket
2brain daemon status ./my-vault
```

Release binaries from [GitHub Releases](https://github.com/rager306/2brain/releases/latest) include SLSA provenance attestations and CycloneDX 1.5 SBOMs (verify with `gh attestation verify 2brain-x86_64-unknown-linux-gnu.tar.gz --repo rager306/2brain`; see [`SECURITY.md`](SECURITY.md)).

### 3. Connect an MCP client

Choose the schema mode that matches your client (see [`docs/adr/ADR-0010-mcp-agent-friendliness.md`](docs/adr/ADR-0010-mcp-agent-friendliness.md)):

| Flag | Surface | Recommended for |
|---|---|---|
| `--tools full` *(default in `v0.6.9+` per `ADR-0010`)* | All enabled tools with complete JSON `inputSchema` + MCP `ToolAnnotations` (~13.6 KB RO / ~25.8 KB full) | Standard & deferred-loading MCP clients (**Hermes**, **Claude Code**, **Claude Desktop**, **Cursor**, **Codex CLI**) |
| `--tools facade` | 2–4 effect-partitioned routers (`tb_query`, `tb_mutate`, `tb_analyze`, `tb_help`) with dynamically folded `ToolAnnotations` (~1.5–2.7 KB) | Token-tight contexts and multi-MCP sessions, e.g. **Antigravity** |
| `--tools concise` | Compact typed schemas (strips nested prose `description` strings; `tb_describe_tool` & `tb_search_tools` keep full schemas) | Mid-size clients wanting typed parameters without prose descriptions |

```json
{
  "mcpServers": {
    "2brain": {
      "command": "/usr/local/bin/2brain",
      "args": [
        "mcp",
        "/path/to/vault",
        "--tools", "full",
        "--allow-mutations",
        "--allow-cognitive",
        "--principal", "my-agent"
      ]
    }
  }
}
```

- Omit `--allow-mutations` for a strict read-only launch (mutating tools are omitted from `tools/list`, not merely refused).
- Pass `--in-process /path/to/vault` to run without a background daemon, or `--http 127.0.0.1:8787` for Streamable HTTP (loopback-only by default; non-loopback requires `TWOBRAIN_HTTP_TOKEN` or `--http-token-file`; see [`deploy/systemd/2brain-http.service.example`](deploy/systemd/2brain-http.service.example)).

---

## For AI Agents & LLMs

Start here when operating or contributing to this repository:

| Entry point | Purpose |
|---|---|
| [`AGENTS.md`](AGENTS.md) | Repository boundaries, layer rules, build/test tiers, and workflow constraints |
| [`ARCHITECTURE.md`](ARCHITECTURE.md) | Bird's-eye 17-crate hexagonal codemap, negative invariants, and concurrency/storage boundaries |
| [`CONTRIBUTING.md`](CONTRIBUTING.md) | Contributor workflow, local CI gates, MIT `deny.toml` policy, and AI disclosure policy |
| [`SECURITY.md`](SECURITY.md) | Supported versions, Private Vulnerability Reporting, security invariants, and `gh attestation verify` |
| [`CHANGELOG.md`](CHANGELOG.md) | Versioned release history (`v0.10.0` and prior waves) |
| [`docs/llms.txt`](docs/llms.txt) | Compact agent reference (`2brain guide llms`) |
| [`skill/2brain/SKILL.md`](skill/2brain/SKILL.md) | `done-when` workflow checklist and `SEM-02`/`SEM-09` safety rules (`2brain guide`) |
| `2brain schema [cmd] [--fields]` | Authoritative `2brain.cli-schema/v1` JSON contracts, nested `key_paths`, and clap flags for all 48 JSON CLI commands |
| `2brain info --json` / `2brain mcp --info` | Live version, build features, and single-source MCP tool counts |
| [`CODING_STANDARDS.md`](CODING_STANDARDS.md) | Defect classes and structural invariants enforced during code review |
| [`REVIEW.md`](REVIEW.md) | Adversarial review policy and evidence requirements |
| [`docs/adr/`](docs/adr/README.md) | Architectural Decision Records (`ADR-0010`–`ADR-0015`) |
| [`spec/`](spec/) | Normative syntax, type-system, and MCP 2.0 specifications |
| [`tools/capabilities.json`](tools/capabilities.json) | Truthful capability evidence registry (`specified` → `enabled`, with explicit limits) |

### Minimal Read → Gate → Mutate Loop (MCP)

```text
1. tb_wakeup / tb_overview                              → scale, hubs, diagnostics, open governance
2. tb_search (BM25) or tb_grep (exact literal, SEM-09)  → locate candidate notes
3. tb_content {"repo": "vault", "path": "note.md"}      → full text (truncated=false) + sha256 + read_receipt
4. tb_preview_mutation {...}                            → zero-clone SpeculativeOverlay diff (+ risk_ack_token if required)
5. tb_edit_file {"repo": "...", "path": "...", "old_str": "...", "new_str": "...", "expected_hash": "<sha256>"}
```

---

## Architecture (17-Crate Hexagonal Monorepo)

Compile-time layer boundaries are enforced in CI by [`scripts/check_layer_deps.py`](scripts/check_layer_deps.py): `crates/domain/*` has **zero I/O, zero `tokio`, zero `clap`** and runs under Miri. See [`ARCHITECTURE.md`](ARCHITECTURE.md) for the full codemap, negative invariants, and concurrency boundaries.

```mermaid
flowchart LR
    BIN["crates/bin/two-brain — 2brain CLI & composition root"]
    subgraph ADAPTERS["Adapters (7 crates)"]
        direction TB
        FS["tb-fs-git (O_NOFOLLOW + Git)"]
        JRN["tb-journal (outcomes, tasks, runs, tombstones)"]
        SKL["tb-skills (SEP-2640)"]
        IPC["tb-ipc (Unix socket daemon)"]
        MCP["tb-mcp (MCP 2.0 stdio + HTTP)"]
        OFF["tb-llm (--features gardener) · tb-web (--features research)"]
    end
    APP["crates/app/tb-app — Ports, ArcSwap VaultSnapshot, AppDispatcher"]
    subgraph DOMAIN["Pure Domain (8 crates, 0 I/O, Miri-clean)"]
        direction TB
        D1["tb-contracts · tb-syntax · tb-schema · tb-graph"]
        D2["tb-search · tb-cognition · tb-gardener · tb-research"]
    end
    BIN --> ADAPTERS
    BIN --> APP
    ADAPTERS --> APP
    APP --> DOMAIN
```

| Layer | Crate | Responsibility |
|---|---|---|
| **Domain** *(0 I/O, Miri)* | `tb-contracts` | 5 distinct IDs (`NodeId`, `TermId`, `TypeId`, `Generation`, `RevisionDigest`), `Assessment<T>`, typestate `WriteIntent`, `TaskPacket`, `OutcomeState` |
| | `tb-syntax` | Strict UTF-8 (SEM-04), `saphyr` YAML 1.2 frontmatter, `memchr` `[[wikilink]]` scanner, headings + `^block-ids`, EN/RU tokenizer |
| | `tb-schema` | `*.type.yaml` parser, inheritance, cross-repo qualification, deterministic diagnostics |
| | `tb-graph` | `u32` CSR `TypedLinkGraph`, iterative Tarjan SCC/bridges/articulation points, triangles, bounded N-hop neighborhood |
| | `tb-search` | Configurable 5-field (`body`, `description`, `keywords`, `search_questions`, opt-in filename stem `title` default `0.0`) delta-varint BM25, sparse-field normalization, body proximity, type-aware freshness decay, EN+RU conservative stemming (`exact 1.0 > stem 0.85 > synonym 0.45`), declarative `search.synonyms`, `SEM-48` negation guards, optional `--features hybrid-rerank` flat-slab F16 `.tbvec` + RRF, literal `grep_text` (SEM-09) |
| | `tb-cognition` | CSR Brandes betweenness & gateways (`bc/deg`), Peel-the-Onion, 5-seed Leiden modularity + NMI + Maslov-Sneppen null Z-score, InfraNodus `(M, C, E)` top-4 BC entropy + `insightClusters` + cluster-level conductance gaps (`discourse`), ephemeral 4-token `optimize_reasoning` + `compare_with` (`reasoning`), unified `ReTree` actualization queue + code-anchor drift (`actualization`, `code_anchors`), Callon quadrants, Dual-Layer (`TypedLinkGraph ⊕ Rare-IDF`) gaps (`U7`/`R11`/`R12`), `D03`/`R14` claims & Polysingularity contradictions, `D08`/`U8` investigation controller, native Rust extractors (`extract_errors`, `extract_transcripts`), Git diff graph, hub fragility, `U13`/`U14` paired G5, continual-learning `sleep_eval`, and deterministic `Beta(α, β)` Thompson sampling `bandit` |
| | `tb-gardener` | Pure zero-I/O `#![forbid(unsafe_code)]` DLP scanner (`HardBlocked`/`LocalOnly`/`CloudEligible`), sans-IO meta-prompt `GardenerFsm` (with spread-aware escalation), fail-closed policy/budget loaders (`2brain.gardener-policy/v1`, `2brain.sleep-policy/v1`), ACE `delta_merge` & anti-collapse guards (`sleep_delta`, `sleep_delta_merge`), deterministic Unicode numeric `claim_grounding`, and frontmatter/`Related` sanitizers |
| | `tb-research` | Pure zero-I/O 5-phase SPARC deep-research controller (`ADR-0014`), `ReTree` bounded summaries, canonical two-sided log-space `EvidenceTree` e-process with conflict preservation, and grounded Evidence/Synthesis draft compiler |
| **Application** | `tb-app` | Hexagonal ports, `MemberPaths` in-repo `memory_root` topology, orthogonal FPA serving admission, immutable `VaultSnapshot` behind `ArcSwap`, zero-clone `SpeculativeOverlay`, atomic multi-file batch commits (`SupersedeNote`), generation-fenced caches, `tb_context` release-admission SHA-256 verification, offline enrichment, sleep planning, research, & ingest orchestration |
| **Adapters** | `tb-fs-git` | Zero-TOCTOU dirfd-relative (`openat`/`O_NOFOLLOW`) confinement (SEM-18), `MemberPaths` translation, `verify_code_anchors`, `std::fs::File::lock` `write.lock`, `O(1)`-FD atomic Git batch commits with rollback, Git object snapshot loader |
| | `tb-journal` | CRC-32 framed durable outcome journal (`ADR-0009`) & sleep delta tombstones (`sleep-tombstones.jsonl`), crash-safe `usage.json`, `feedback-events.jsonl`, workspace `registry.lock`, `TaskPacket` & `RunReceipt` stores |
| | `tb-skills` | **SEP-2640** `skill://` catalog (5 built-in + dynamic vault `mcp.skill`/`pattern` projection) with SHA-256 manifests |
| | `tb-ipc` | Big-endian `u32` Unix-socket daemon protocol, `O_NOFOLLOW` `<socket>.lock`, `0700`/`0600` permissions, resource-update push streaming |
| | `tb-mcp` | **MCP 2.0 (`2026-07-28` + legacy `2024-11-05..2025-11-25`)** over stdio & Streamable HTTP, SEP-2640 Skills, SEP-2663 Tasks + Elicitation, `completion/complete`, single-source `TOOL_CATALOG` (`38` RO / `54` core + `16` cognitive + `1` ingest + `5` workflows), stateful `ReadLedger` + stateless HMAC `read_receipt` (SEM-02) |
| | `tb-llm` *(opt-in `--features gardener`)* | Pure-Rust TLS (`hyper-rustls` + `webpki-roots`) multi-provider/multi-judge (`SystemOne`, `GeminiDecisions`, OpenAI, Anthropic) offline client, strictly isolated from `daemon`/`mcp` |
| | `tb-web` *(opt-in `--features research`)* | Pure-Rust TLS SSRF-hardened DNS-pinned HTTPS search/fetch adapter (port 443, zero redirects, `<= 2 MiB`) + offline fixture port, strictly isolated from `daemon`/`mcp` |
| **Binary** | `two-brain` | Composition root producing the single `2brain` binary |

---

## CLI Reference by Workflow

### Orient, Diagnose & Inspect
```bash
2brain init ./my-vault [--in-repo] [--name <slug>] [--no-git] [--force] [--json]
2brain info --json
2brain schema [command] [--json | --fields]
2brain guide [overview|llms|search|mutate|doctor|enrich|ingest|workflows|eval]
2brain wakeup /path/to/vault [--repo <slug>] [--dirty-paths src/foo.rs] --max-tokens 500
2brain doctor /path/to/vault [--only <cat|id>] [--fix --dry-run] --strict --json
2brain health /path/to/vault --json
2brain blast-radius /path/to/vault notes/hub.md --json
2brain surprising /path/to/vault --json
2brain mentions /path/to/vault --json
```

### Graph, Claims & Git Evolution
```bash
2brain check /path/to/vault [--audit-descriptions] [--json]
2brain analyze /path/to/vault --json
2brain actualize /path/to/vault [--repo <slug>] [--as-of 2026-12-01] [--from-ref HEAD~5] [--json]
2brain audit-claims /path/to/vault --as-of 2026-12-01 --json
2brain fragility /path/to/vault --json
2brain diff /path/to/vault HEAD~5 --json
2brain bench /path/to/vault --iterations 5
```

### Ingest, Offline Enrichment & Backup
```bash
2brain ingest /path/to/vault ./imports/ --dest inbox --type note --dry-run
2brain ingest /path/to/vault ./errors.log --format error-fix --dest errors --dry-run
2brain enrich plan /path/to/vault --cache cache.jsonl --model heuristic-v1 --keywords-only --json
2brain enrich heuristic /path/to/vault --cache cache.jsonl --keywords-only --json
2brain enrich evaluate /path/to/vault --cache cache.jsonl --model heuristic-v1 --prompt-version v1 --suite holdout.json --keywords-only --json
2brain enrich apply /path/to/vault --cache cache.jsonl --model heuristic-v1 --prompt-version v1 --keywords-only --dry-run --json
2brain extract error-fixes --input ./errors.log [--format sleep-delta] --json
2brain extract transcript-corrections ./transcript.jsonl [--format sleep-delta] --json
2brain sleep run /path/to/vault --repo <slug> [--mode staged|safe-auto] [--strict-grounding] [--idle-ms <ms>] [--cli-quota-protected] [--json]
2brain sleep status /path/to/vault [--repo <slug>] [--json]
2brain sleep review|accept|reject|rollback /path/to/vault --cycle <id> [--strict-grounding] [--json]
# Optional offline builds (`--features gardener` / `--features research`):
# 2brain enrich llm ... | 2brain garden dlp|hygiene|intake|resume|review|bench-judges ...
# 2brain research /path/to/vault --query "<question>" [--apply] [--emit-episodes out.jsonl] --json
2brain backup /path/to/vault --out /path/to/backup-dir
2brain restore /path/to/backup-dir --to /path/to/restored-vault
```

### Durable Workflows & G5 Paired Evaluation
```bash
2brain task create /path/to/vault --id release-prep --title "Audit release" --scope-repo vault --obligation publish=false
2brain task next-step /path/to/vault release-prep --candidates ./candidates.json --json
2brain procedure run /path/to/vault ./tools/procedures/release-wave-v1.json --dry-run --grant mutations --grant procedures
2brain experiment replay-ranker /path/to/vault --tasks ./suite.json --json
2brain experiment context-eval /path/to/vault --suite ./suite.json --json
2brain experiment evaluate-arm ./paired-arm.json --json
2brain experiment evaluate-lesson ./lesson-eval.json --baseline-grant read --json
2brain experiment eval-sleep ./sleep-eval.json --json
2brain experiment bandit ./bandit-input.json [--state prior.json] --json
2brain experiment ppr /path/to/vault --seed notes/seed.md --json
```

---

## Verification & Quality Gates

```bash
# Formatting, 17-crate layer boundaries, clippy -D warnings, workspace nextest, semantic suite, MIT license audit, capability & tooling selftests
just gate

# Fast pre-commit check (fmt, layer check, clippy -D warnings)
just gate-fast

# Miri UB verification across pure-domain crates
just miri tb-search

# Truthful capability registry validation & isolated black-box semantic suite (23 cases + SEM-48 control)
python3 tools/check_capabilities.py
python3 tools/semantic/run_semantic_suite.py --bin target/release/2brain
```

## License

Licensed under the [MIT License](LICENSE).
