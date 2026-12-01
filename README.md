# 2brain

Clean-room, **MIT-licensed**, single-binary typed knowledge graph and cognitive **MCP 2.0** server written in Rust (Edition 2024).

## Highlights

- **Single binary (`2brain`)**: combines the workspace daemon (`2brain daemon`), stdio & Streamable HTTP MCP 2.0 server (`2brain mcp` with `--policy`, `--payload`, `--tools concise|full|facade`, `--audit-log`, `--require-risk-ack`, `--allow-cognitive`, `--allow-ingest`, `--allow-workflows`, optional `--hybrid-model` supporting streaming binary `.tbvec`, legacy JSON, and opt-in `--semantic-recall` RRF fusion, and `resources/subscribe` push updates in both in-process and daemon socket modes), DAG workspace diagnostics & SpeculativeOverlay-verified auto-fixer (`2brain doctor`, including `env/stale-worktrees` and `governance/open-work`), multi-axis vault health (`2brain health`), epistemic blast radius (`2brain blast-radius`), surprising cross-community bridges (`2brain surprising`), repo-scoped cold-start digest with active governance surfacing (`2brain wakeup`), declarative CLI JSON schema & clap-derived flag/positional introspection (`2brain schema`), offline agent guides (`2brain guide`), clean-room fail-closed ingest pipeline (`2brain ingest`, including `--format error-fix`), offline note enrichment (`2brain enrich` + `scripts/enrich_llm.py`), SHA-256 verified backup/restore (`2brain backup` / `2brain restore`), durable outcome registry management (`2brain outcomes`), cross-client `TaskPacket` handoff & bounded investigation (`2brain task next-step`), granted procedures with independent postconditions (`2brain procedure`, including `tools/procedures/release-wave-v1.json`), strict G5 experiment harness (`2brain experiment evaluate-arm|evaluate-lesson|replay-ranker|context-eval|hybrid-eval|ppr`), read-only benchmark profiler (`2brain bench`), and standalone graph/epistemic analytics CLI (`check --audit-descriptions`, `analyze --json`, `audit-claims --json`, `fragility --json`, `diff --json`).
- **Hexagonal / Onion monorepo (13 crates)** with CI-enforced compile-time layer boundaries (`scripts/check_layer_deps.py`):
  - **`crates/domain/*`** (zero I/O, zero `tokio`, `miri`-verified):
    - `tb-contracts`: 5 distinct identities (`NodeId`, `TermId`, `TypeId`, `Generation`, `RevisionDigest`), `Assessment<T>`, typestate `WriteIntent<Unchecked -> ReadVerified -> CasVerified>`, `OutcomeState`.
    - `tb-syntax`: strict UTF-8 decoding (SEM-04), `saphyr` YAML 1.2 frontmatter, `memchr` `[[wikilink]]` scanner, headings + `^block-ids`, EN/RU tokenizer.
    - `tb-schema`: `*.type.yaml` schema parser, inheritance, cross-repo qualification, deterministic validation diagnostics.
    - `tb-graph`: `u32` Compressed Sparse Row (`TypedLinkGraph`), iterative Tarjan SCC/bridges/articulation points, exact triangles/transitivity, bounded N-hop neighborhood.
    - `tb-search`: configurable five-field (`body`, `description`, `keywords`/`aliases`, `search_questions`/`questions`, opt-in filename stem `title` defaulting to `0.0` with zero-weight posting gate) delta-varint BM25 with sparse-field non-empty-doc length normalization, body proximity, rare-IDF title lift, configurable type-aware `FreshnessPolicy` decay (`current=1.0`, `aging=0.7`, `stale=0.3`, `superseded=0.05`; durable notes exempt from age decay, transient notes configurable half-life), pure-domain EN+RU conservative suffix stemming (`exact 1.0 > stem 0.85 > declarative synonym 0.45`, `SEM-48` negation-safe, strict bypass on `exact`/`Locator`/`Symbol`), declarative workspace/repo `search.synonyms` with multi-word phrase support, slice-safe excerpts, optional feature-gated Model2Vec hybrid reranker (`--features hybrid-rerank` with `SEM-48` negation polarity guard), and separated literal `grep_text` (SEM-09).
    - `tb-cognition`: CSR Brandes betweenness & Conceptual Gateways (`bc/deg`), Peel-the-Onion hub masking, 5-seed Leiden-connected modularity + NMI + Maslov-Sneppen null-model Z-score, Callon quadrants, Dual-Layer (`TypedLinkGraph ⊕ Rare-IDF`) structural gaps with anti-tautology & negative memory, LLM Bias Audit, `D03`/`R14` Claim Layer & Polysingularity Contradiction Audit, Git Difference Graph + Change-Driven Decay, and Hub Fragility analysis.
  - **`crates/app/tb-app`**: hexagonal ports, immutable `VaultSnapshot` behind `ArcSwap`, generation-fenced cognitive caches, release-admission SHA-256 verification on `tb_context`, and idempotent mutation orchestration.
  - **`crates/adapters/*`**:
    - `tb-fs-git`: zero-TOCTOU dirfd-relative (`openat`/`O_NOFOLLOW`) filesystem confinement (SEM-18), interprocess `fs4` `write.lock`, atomic CAS/Git mutations with rollback, and read-only Git object snapshot loader (`ls-tree -z` + batched `cat-file --batch`).
    - `tb-journal`: CRC-32 framed durable outcome journal, crash-safe `usage.json` + `usage.dirty`, and workspace `registry.lock`.
    - `tb-skills`: **SEP-2640** `skill://` catalog (5 built-in skills + dynamic vault projection for `mcp.skill` and promoted `pattern` notes) with verified SHA-256 digests.
    - `tb-ipc`: big-endian `u32` framed Unix-socket daemon with exclusive `<socket>.lock`, `0700`/`0600` permissions, and push `{"subscribe": "resources"}` locator event streaming with reconnect and subscriber quotas.
    - `tb-mcp`: **MCP 2.0 (`2026-07-28` stateless core + legacy `2024-11-05..2025-11-25`)** over **stdio** and **Streamable HTTP** (`--http`, fail-closed non-loopback Bearer auth, DNS-rebinding `Host` & `Origin` guards, `/healthz`), **SEP-2640 Skills**, **SEP-2663 Tasks + Elicitation** (`io.modelcontextprotocol/tasks` via `rmcp::TaskManager` + atomic `Semaphore` concurrency cap), `resources/subscribe` & `subscriptions/listen` push notifications, single-source declarative fail-closed 38/54 core tool surface (+15 cognitive via `--allow-cognitive`, +1 inline ingest via `--allow-ingest`, +5 workflow via `--allow-workflows`, plus session `tb_response_ring`), progressive & compact router modes (`--tools concise|full|facade`), structured `reason_code`/`recovery_hint` errors, `--require-risk-ack` HMAC tokens, and stateful `ReadLedger` + stateless CSPRNG HMAC-SHA256 `read_receipt` write gate (SEM-02).
  - **`crates/bin/two-brain`**: composition root producing the single `2brain` binary.

## Quick Start

```bash
# Build release binary
cargo build --release -p two-brain --bin 2brain

# Inspect build, protocol surface, CLI JSON schemas (or compact field lines), and live MCP catalog counts
2brain info --json
2brain schema --json
2brain schema experiment replay-ranker --fields
2brain guide doctor

# Cold-start orientation (with active governance & optional --repo), DAG diagnostics, vault health, blast radius, and surprising bridges
2brain wakeup /path/to/vault --max-tokens 500
2brain doctor /path/to/vault --strict --json
2brain health /path/to/vault --json
2brain blast-radius /path/to/vault notes/hub.md --json
2brain surprising /path/to/vault --json

# Validate syntax, schemas, links, and CSR graph health
2brain check /path/to/vault

# Run topology, gateways, communities, Peel-the-Onion, and Dual-Layer gaps
2brain analyze /path/to/vault

# Audit D03 claims, R14 temporal validity, and contradictions
2brain audit-claims /path/to/vault --as-of 2026-11-28

# Analyze articulation-point hub fragility and overloaded MOC splits
2brain fragility /path/to/vault

# Compare historical Git snapshot against working tree (+ Change-Driven Decay)
2brain diff /path/to/vault HEAD~5

# Run the Unix-socket daemon
2brain daemon start /path/to/vault
2brain daemon status /path/to/vault

# Serve MCP 2.0 over stdio (connecting to daemon OR standalone --in-process)
2brain mcp /path/to/vault
2brain mcp --in-process /path/to/vault --allow-cognitive

# Serve MCP 2.0 over Streamable HTTP (loopback-only by default; non-loopback requires TWOBRAIN_HTTP_TOKEN or --http-token-file)
# See deploy/systemd/2brain-http.service.example for a hardened systemd unit template
2brain mcp /path/to/vault --http 127.0.0.1:8787 --allow-cognitive

# Ingest external sources (.md, .txt, .html, .csv, .json, .jsonl, error-fix logs) with fail-closed schema/link/dedup validation
2brain ingest /path/to/vault ./imports/ --dest inbox --type note --dry-run
2brain ingest /path/to/vault ./imports/article.html --dest inbox --date 2026-11-28
2brain ingest /path/to/vault ./errors.log --format error-fix --dest errors --dry-run

# Offline note enrichment (keywords + search_questions, bilingual RU/EN heuristic, default `templates/` exclusion, `--keywords-only`) with SHA-256 cache & G5 pre-apply gate
2brain enrich plan /path/to/vault --cache /path/to/cache.jsonl --model heuristic-v1 --keywords-only
python3 scripts/enrich_llm.py /path/to/vault --mode llm --suite ./holdout.json

# Verified SHA-256 workspace backup and atomic staged restore
2brain backup /path/to/vault --out /path/to/backup-dir
2brain restore /path/to/backup-dir --to /path/to/restored-vault

# Durable D08 TaskPacket handoff, bounded investigation controller (U8), and D09/D10 granted procedures
2brain task create /path/to/vault --id release-prep --title "Audit release" --scope-repo vault --obligation publish=false
2brain task next-step /path/to/vault release-prep --candidates ./candidates.json --json
2brain procedure run /path/to/vault ./procedure.json --dry-run --grant mutations --grant procedures

# G5 verified experience promotion (U13), ranker replay, context-eval, optional hybrid-eval & diagnostic PPR (U14)
2brain experiment evaluate-lesson ./lesson-eval.json --baseline-grant read --json
2brain experiment evaluate-arm ./paired-arm.json --json
2brain experiment replay-ranker /path/to/vault --tasks ./suite.json --json
2brain experiment context-eval /path/to/vault --suite ./suite.json --json
2brain experiment ppr /path/to/vault --seed notes/seed.md --json

# Run read-only workspace performance benchmark (cold load, incremental reload, BM25, cognitive suite, RSS)
2brain bench /path/to/vault --iterations 5
```

## Verification & Quality Gates

```bash
# Formatting, 13-crate layer boundaries, clippy -D warnings, tests, MIT license audit
just gate

# Miri UB check across pure-domain crates
just miri

# Truthful capability registry validation & isolated black-box semantic suite (23 cases + SEM-48 control)
python3 tools/check_capabilities.py
python3 tools/semantic/run_semantic_suite.py --bin target/release/2brain
```

Architecture and protocol specifications live in [`spec/`](spec/). Engineering invariants learned from adversarial review live in [`CODING_STANDARDS.md`](CODING_STANDARDS.md).

## License

Licensed under the [MIT License](LICENSE).
