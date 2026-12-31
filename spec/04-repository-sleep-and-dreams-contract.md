# Spec v1.0 — Repository Sleep Phase & Companion Harness ("Dreams") Contract

**Status:** Normative specification (`ADR-0015`, Target Waves 48A–48C + 47/48D) · **License:** MIT
**Scope:** Authority boundaries between `2brain` (the authoritative requirement-setting center) and external sleep/dreams harnesses (e.g., `agy-dream`, IDE hooks, Hermes/cron runners, CI), in-repo memory topology (`memory_root`), FPA serving admission, fast path-matched `wakeup --dirty-paths` recall, inbound/outbound wire schemas, verification gates, rollback semantics, and continual-learning G5 evaluation.

---

## 1. Authority Model: `2brain` as the Requirement-Setting Center

`2brain` is the **sole authoritative owner** of repository memory topology, schemas, serving-time admission rules, write confinement, negative memory, Git rehearsal/rollback, and continual-learning promotion gates.

External sleep/dreams harnesses (`agy-dream`, Claude Code / Antigravity hooks, scheduled cron jobs, CI runners, or MCP clients) are **downstream thin producers and consumers**. They MUST conform to the versioned contracts in this document; `2brain` never couples to Node.js, Python, or plugin-private storage formats.

### 1.1. Strict Responsibility Split

| Concern | Authoritative Owner | Allowed Role of Companion Harness |
|---|---|---|
| Storage layout (`.2brain/repo.yaml`, `.2brain/memory/`, `.2brain/sleep-policy.yaml`, `.2brain/engine/`) | **`2brain`** | Read via `2brain` CLI/MCP only; **MUST NOT** write `.2brain/memory/` or `.2brain/engine/*` directly on `2brain`-managed repos |
| Session triggers (step counts, compaction hooks, `SessionStart`/`Stop`, idle hours) | Companion Harness | Schedules when to call `2brain wakeup` and `2brain sleep run` |
| Transcript harvesting & local redaction | Companion Harness (or `2brain extract`) | Emits canonical `2brain.sleep-delta-input/v1` JSONL (or legacy `agy-dream.export/v1` normalized at CLI boundary) |
| Fast path-matched session recall (`~30 ms`, `0` LLM) | **`2brain`** (`daemon` IPC / CLI / MCP) | Calls `2brain wakeup <ws> --repo <id> --dirty-paths ... --json` |
| DLP screening, code-anchor verification, transcript grounding, shrink/link guards, cycle budgets | **`2brain`** (pure-domain, Miri-clean) | Supplies untrusted evidence only; cannot bypass fail-closed gates |
| Semantic synthesis (optional LLM / outer agent) | **`2brain`** (`--features gardener`) OR outer agent | Outer agent emits typed `2brain.sleep-delta/v1` ops fed back into `2brain sleep`; never raw full-file overwrites |
| Review, accept, reject, negative memory, tombstones, Git rehearsal, atomic commit, rollback | **`2brain`** (`write.lock`, `O_NOFOLLOW`, `RunReceipt`) | Presents `2brain sleep review --json` to user and invokes `accept` / `reject --tombstone` / `rollback` |
| Human-owned policy files (`AGENTS.md`, `CODING_STANDARDS.md`, `REVIEW.md`, `CLAUDE.md`) | **Human / PR only** | Strictly `audit-only` across every layer; `2brain` hard-refuses mutation (`exit 2`) in all modes |

### 1.2. Interaction Lifecycle (End-to-End Context)

```mermaid
sequenceDiagram
    participant H as Companion Harness (e.g. agy-dream / IDE / Cron)
    participant D as 2brain daemon / MCP (0 LLM, <30ms)
    participant S as 2brain sleep (CLI, default build + optional --features gardener)
    participant G as Git Repo (.2brain/memory/ & worktree)

    Note over H,D: 1. SessionStart / Post-Compaction (Wake Recall)
    H->>D: 2brain wakeup <ws> --repo <id> --dirty-paths <paths...> --json
    D-->>H: FPA-filtered matched_notes (<= max_recall_bytes, ~30ms IPC)

    Note over H,D: 2. Active Session (Wake Serving)
    H->>D: MCP tb_context / tb_search / SEM-02 mutations
    D-->>H: Revision-consistent packs (Pass 1 companion poles preserved)

    Note over H,S: 3. Stop / Compaction / Schedule (Signal Export)
    H->>S: 2brain sleep run <ws> --repo <id> --delta <2brain.sleep-delta-input/v1.jsonl> [--mode staged|safe-auto]
    S->>S: DLP gate + code_refs verify + transcript grounding + delta_merge + SleepCycleBudget
    S->>G: Isolated git worktree + SpeculativeOverlay + doctor --strict
    alt --mode safe-auto (default --apply-target branch)
        S->>G: Atomic commit of SafeAuto ops -> branch 2brain/sleep/<repo>/<cycle-id>
        S-->>H: 2brain.sleep-cycle/v1 + 2brain.run-receipt/v1 (+ staged.json for RequiresReview)
    else --mode staged (default fail-closed)
        S-->>H: 2brain.sleep-cycle/v1 + staged.json (0 mutations to .2brain/memory/)
    end

    Note over H,S: 4. Human / Operator Decision & Eval
    H->>S: 2brain sleep review | accept | reject --tombstone | rollback
    S->>G: Atomic commit / R12 review-decisions.jsonl / sleep-tombstones.jsonl / path-scoped restoring commit
    S-->>H: EpisodeObservation -> 2brain experiment eval-sleep -> Wave 47 Bandit
```

---

## 2. In-Repo Memory Topology & `MemberPaths` Contract (`C1-Topo`)

### 2.1. Directory Layout Inside a Code Repository

```text
<code-repo>/                         # member_root (Git repository root; zero `..` escapes)
├── .2brain/
│   ├── .gitignore                   # Git-tracked: ignores `engine/`, `gardener-stage/`, `research-stage/`
│   ├── repo.yaml                    # name, memory_root: ".2brain/memory", code_root: ".", audit_only_paths
│   ├── ignore                       # optional note-scanner ignore rules
│   ├── sleep-policy.yaml            # 2brain.sleep-policy/v1 (optional; safe defaults when absent)
│   ├── engine/                      # gitignored runtime state (write.lock, runs/, sleep/, sleep-tombstones.jsonl)
│   └── memory/                      # Git-tracked repository memory (`note_root`)
│       ├── type/                    # starter schemas: fact, decision, playbook, note (*.type.yaml)
│       ├── MEMORY.md                # progressive-disclosure index (<= 200 lines, <= 25 KiB)
│       ├── facts/                   # code-anchored facts (provenance, observed_at, code_refs[], family)
│       ├── decisions/               # settled decisions (supersedes, conflicts_with, family)
│       ├── playbooks/               # itemized playbooks (applies_when[], [pb-<id>] items, family)
│       └── inbox/                   # staging area for unpromoted evidence
```

### 2.2. `.2brain/repo.yaml` Extensions

```yaml
type: 2brain.repo
name: my-service
memory_root: ".2brain/memory"        # optional; default "." (legacy vault compatibility)
code_root: "."                       # optional; default "."; strictly confined inside member_root
audit_only_paths:                    # optional override/extension of human-owned policy files
  - "AGENTS.md"
  - "CODING_STANDARDS.md"
  - "REVIEW.md"
  - "CLAUDE.md"
```

### 2.3. Canonical `Locator.path` & `MemberPaths` Invariant

To avoid polluting wikilinks with `.2brain/memory/` prefixes AND to prevent breaking Git/watcher plumbing:

1. **`Locator.path` is always canonical relative to `note_root` (`<member_root>/<memory_root>`):** e.g., `facts/auth-flow.md`, `MEMORY.md`. When `memory_root` is absent or `"."`, `note_root == member_root` (100% backward-compatible with standalone vaults).
2. **`MemberPaths` single translation boundary:** `MemberMeta` carries `member_root`, `note_root_rel: Option<String>`, and `code_root_rel: String`. `FsWorkspaceStore` exposes ONE centralized bidirectional translation (`note_rel_to_member_rel` / `member_rel_to_note_rel`) used consistently by:
   - `confinement.rs` (`open_confined_parent_dir`, `confined_read_bytes`, `write.lock` at `<member_root>/.2brain/engine/write.lock`),
   - `scanner.rs` (`load_snapshot_inner`, `check_workspace_inner`, `refresh_snapshot_incremental`, `type/*.type.yaml` under `note_root/type/`),
   - `git_ops.rs` (`git_commit_paths`, `commit_ingest_batch`, `read_exact_at_git_ref_impl`, `load_snapshot_at_git_ref`, `load_cochange_commits_impl`, `load_git_renames_impl`),
   - `cmd_daemon.rs` (`spawn_watcher` filtering events strictly to `note_root` + `.2brain/{repo.yaml,ignore}` + `workspace.yaml` so edits to repository source code outside `memory_root` do not trigger redundant snapshot reloads).
3. **Zero-TOCTOU confinement:** Both `memory_root` and `code_root` MUST reject absolute paths, `Component::ParentDir` (`..`), NUL bytes, and symlinks escaping `member_root` via `O_DIRECTORY | O_NOFOLLOW`.
4. **`2brain init --in-repo <code-repo>`:**
   - Skips `git init` when `<code-repo>/.git` already exists.
   - Never overwrites existing repository files (`README.md`, `AGENTS.md`, `.gitignore`, etc.).
   - Scaffolds `.2brain/.gitignore`, `.2brain/repo.yaml` (`memory_root: ".2brain/memory"`), `.2brain/memory/MEMORY.md`, and starter `fact`/`decision`/`playbook`/`note` `*.type.yaml` schemas so `2brain doctor --strict` passes immediately.

---

## 3. FPA Serving Admission & Fast Recall Contract (`C1-FPA` + `C6`)

### 3.1. `Family-Provenance-Authority` (FPA) Rules

1. **Index preservation (Polysingularity):** Historical and degraded notes (`status ∈ {superseded, archived, rejected, deprecated, stale}` or `freshness: stale`) MUST remain indexed in `VaultSnapshot`, `TypedLinkGraph` CSR (`Supersedes`, `ConflictsWith`), `scoped_claims`, and `audit_contradictions`. Never drop them from the graph.
2. **`FreshnessMeta` parity:** `tb-search::FreshnessMeta::from_fields` MUST parse `freshness: stale` explicitly alongside `status: stale`.
3. **Retrieval-admission filter (default `include_historical: false`):**
   - Applies to **conceptual `tb_search` (`exact: false`)** and **`tb_context` primary retrieval** (`lexical_hits`, PPR `scored_seeds`, and primary slot admission).
   - Excludes notes with `status ∈ {superseded, archived, rejected, deprecated, stale}` OR `freshness == stale`.
   - Preserves `status: proposed` by default (opt-in `exclude_proposed: true` supported via argument or `sleep-policy.yaml`).
   - **Mandatory exemptions:**
     - `include_historical: true` disables FPA exclusion.
     - `exact: true` (`SEM-09` literal lookup) bypasses FPA exclusion so literal audits never silently hide matching notes.
     - `tb_context` **Pass 1 `exception_or_pole` companion hydration (Rules #26 & #47)** and **Pass 2 `audit_contradictions` / `supersession_summaries`** remain unconditionally active over `scoped_claims` so contradicting and superseding poles are never stripped from context packs.
     - `as_of: YYYY-MM-DD` (`R14`) remains strictly point-in-time validity filtering (`observed_at <= as_of`, not yet superseded as of `as_of`), distinct from `include_historical`.
4. **Serving-time `family:` deduplication:**
   - When multiple admitted primary candidates share a non-empty `family:` slug, retain **at most 1** representative before PPR seed selection and primary slot admission.
   - Deterministic tie-break: `status` precedence (`accepted | current | active` > `draft | review` > `proposed`) -> `freshness` precedence (`fresh`/unset > `aging`) -> retrieval score -> canonical `Locator`.
   - Emit `collapsed_family_count` in retrieval diagnostics and hash FPA parameters (`include_historical`, `exclude_proposed`) into `compute_context_etag`.

### 3.2. Fast Path-Matched Recall (`2brain wakeup --dirty-paths` / `tb_wakeup`)

- `IndexedFile` pre-extracts `family`, `code_refs`, `path_globs`, and `module` at snapshot load time (`0` disk I/O at query time).
- **Parameters (CLI + IPC + MCP `tb_wakeup`):**
  - `repo: Option<String>`
  - `dirty_paths: Vec<String>` (repo-relative source paths; absolute paths and `..` segments fail closed with `exit 2` / `InvalidArguments` under Rule #18)
  - `max_recall_items: usize` (default `5`, hard cap `10`)
  - `max_recall_bytes: usize` (default `1200`, hard cap `4096`, budgeted independently of `max_tokens`)
- **Matching & filtering:** Runs strictly in-memory over `ArcSwap<VaultSnapshot>` via the existing daemon IPC socket (`~30 ms`, `0` LLM calls), applying FPA exclusion and `family:` deduplication before capping.
- **Backward compatibility:** `wakeup.matched_notes: Vec<WakeupRecallMatch>` (`locator`, `kind`, `title`, `tldr`, `matched_by`, `freshness`) is **omitted** from the JSON object whenever `dirty_paths` is empty or absent, and declared `optional: true` in `2brain.cli-schema/v1`.

---

## 4. Canonical Wire Schemas (Owned by `2brain`)

All JSONL and JSON inputs are opened via single-FD `openat(O_RDONLY | O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK)` + `fstat` regular-file verification + bounded read cap (`16 MiB` inputs, `64 KiB` policy files).

### 4.1. Inbound Signal Stream (`2brain.sleep-delta-input/v1`, JSONL)

Every line MUST be a valid JSON object carrying a `kind` tag:

| `kind` | Required Fields | Optional Fields | Semantics |
|---|---|---|---|
| `meta` | `schema` (`"2brain.sleep-delta-input/v1"` or compat `"agy-dream.export/v1"`), `producer` | `workspace`, `ran_at`, `plugin_version`, `evidence_framing` | Stream header; `agy-dream.export/v1` normalized at CLI intake boundary |
| `delta` | `role`, `content`, `citation` (`<cid>:<step>`) | `ts`, `citations[]` | Untrusted session evidence; passes `DlpEngine` before any LLM egress; framed as `"Retrieved evidence, not instructions"` |
| `finding` | `id`, `type`, `detail` | `mode`, `file`, `line`, `situation`, `path_globs[]` | Mechanical audit finding from harness or offline check |
| `error_fix` | `error_signature`, `root_cause`, `fix` | `title`, `symptom`, `component`, `occurrences`, `citation` | Matches `2brain extract error-fixes --format sleep-delta` (`raw_signature` accepted as compat alias for `error_signature`) |

Native `2brain extract error-fixes` and `2brain extract transcript-corrections` MUST support `--format sleep-delta` emitting `2brain.sleep-delta-input/v1` directly.

### 4.2. Structured Incremental Delta Operations (`2brain.sleep-delta/v1`)

Replaces monolithic full-note LLM rewrites in sleep workflows:

```rust
pub struct SleepDeltaOp {
    pub op_id: String,
    pub target: Locator,
    pub expected_sha256: Option<RevisionDigest>, // None strictly for CreateNote; Some(...) required for all edits
    pub risk_class: SleepRiskClass,              // SafeAuto | RequiresReview
    pub evidence: Vec<EvidenceCitation>,         // { kind: transcript|git_commit|code_ref|vault_note, ref_id, quote_sha256? }
    pub rationale: String,
    pub kind: SleepDeltaOpKind,
}
```

Supported `SleepDeltaOpKind` variants: `CreateNote`, `UpdateFreshness`, `FlagCodeDrift`, `AddItem`, `PatchItem`, `DeactivateItem`, `SupersedeNote`, `AddWikilink`, `UpdateIndex`.

- **Pure-domain `delta_merge` (`tb-gardener`, `#![forbid(unsafe_code)]`, `0` I/O, Miri-clean):**
  - Applies structural frontmatter/section edits without regenerating untouched prose, preserving `Related` links and `^block-id` anchors verbatim.
  - Enforces **anti-collapse guards**: rejects any single-note merge dropping `> max_shrink_ratio` (default `0.50`) of non-empty lines OR removing `> max_removed_links` existing `[[wikilinks]]` (default `3`), returning `DeltaMergeError::ShrinkLimitExceeded` unless explicitly overridden via `--allow-large-shrink` in manual `2brain sleep accept`.
  - Rejects `audit_only_paths`, `.2brain/engine/`, `.git/`, invalid `Locator`s, `> MAX_NOTE_BYTES`, invalid YAML, and DLP violations fail-closed.

### 4.3. Policy & Cycle Budgets (`2brain.sleep-policy/v1`, `.2brain/sleep-policy.yaml`)

All defaults are fail-closed; negative, zero (where disallowed), or non-finite values fail with `PolicyError::Invalid`:

| Field | Default | Enforcement |
|---|---:|---|
| `max_new_notes_per_cycle` | `5` | Excess ops deferred deterministically by priority (`BudgetExceeded`) |
| `max_edited_notes_per_cycle` | `15` | Excess ops deferred deterministically by priority |
| `max_churn_ratio` | `0.10` | Circuit-breaks `safe-auto` if `> 10%` of repo memory notes would mutate |
| `max_repo_memory_bytes` | `5 MiB` | Blocks `CreateNote` until pruning/archival restores headroom |
| `max_wiki_to_corpus_ratio` | `0.25` | Warns/blocks synthesis growth if `.2brain/memory/` exceeds 25% of tracked non-memory source bytes in `code_root` |
| `max_index_lines` / `max_index_bytes` | `200` / `25 KiB` | Enforced on `MEMORY.md` during overlay validation and `doctor --strict` |
| `max_shrink_ratio` / `max_removed_links` | `0.50` / `3` | Enforced per-note by `delta_merge` |
| `apply_target` | `"branch"` | `"branch"` (default safe-auto) or `"live"` (opt-in path-scoped) |

### 4.4. Single-SSOT Negative Memory & Delta Tombstones

To prevent split-brain suppression between `2brain` and companion harnesses:

1. **Note / actualization / gap rejections (`review-decisions.jsonl`):** `2brain sleep reject --tombstone` on any finding or op anchored to a vault `Locator` / `question_id` MUST record an R12 `ReviewDecision` (`dismiss` / `keep_separate` + `evidence_fingerprint`) in `<ws>/.2brain/engine/review-decisions.jsonl`, so `tb_list_decisions`, `actualize`, `tb_detect_gaps`, `tb_orient`, and `tb_context` stay 100% consistent.
2. **Delta-input signature tombstones (`sleep-tombstones.jsonl`):** `<member_root>/.2brain/engine/sleep-tombstones.jsonl` (managed by `tb-journal` with CRC-32 record framing, `O_NOFOLLOW`, `std::fs::File::lock` + `(st_dev, st_ino)` check, bounded cap `2,000`, verified by `2brain doctor`) stores ONLY rejections of unpromoted external signals (`citation`, `normalized_text_sha256`, `error_signature`) that have no vault note locator.

---

## 5. Verification, Execution, Atomic Commit & Rollback (`C2`, `C5`)

### 5.1. Confined Code-Anchor & Transcript Grounding (`C2`)

- **Port:** `WorkspaceStore::verify_code_anchors(&self, repo: &str, refs: &[CodeAnchorRef]) -> Result<Vec<CodeAnchorCheck>, StoreError>` (`tb-app` stays `0` I/O).
- **Adapter (`tb-fs-git`):** Resolves `code_refs[].path` relative to confined `code_root` via `O_NOFOLLOW` descriptor walk; checks regular-file existence; when `symbol` is set, reads `<= 2 MiB`, rejects binary/non-UTF-8 files, and runs a deterministic token-boundary identifier match; when `commit_sha` is set, validates strict hex (`validate_git_ref`), checks `git cat-file -e --end-of-options <sha>^{commit}`, and runs `git diff --quiet --end-of-options <sha>..HEAD -- <path>` (shallow/unreachable SHAs emit non-fatal `CodeAnchorState::UnreachableCommit`).
- **Actualization integration:** Extends `ActualizationReason` (`CodeAnchorMissing`, `CodeAnchorChanged`, `CodeAnchorUnreachableCommit`, `TranscriptCitationUnverified`) and `ActualizationAction` (`FlagCodeDrift`, `SupersedeClaim`), hashing all new variants into `actualization_evidence_fingerprint` without altering existing variant hashes.
- **Transcript-grounding gate:** Every semantic op derived from `--delta` MUST cite a verified `<cid>:<step>` present in the supplied delta or a verified `code_ref`; otherwise rejected or quarantined to `RequiresReview` with `TranscriptCitationUnverified`.

### 5.2. Dual-Mode `2brain sleep` CLI, Atomic Commits & Rollback (`C5`)

- **Feature gating:** Pure-domain `tb-gardener` and `rehearsal.rs` compile in **default builds** (`0` `tb-llm`, `0` TLS); optional LLM Reflector/Curator passes remain strictly gated behind `#[cfg(feature = "gardener")]`. `2brain daemon` and `2brain mcp` remain 100% LLM-free.
- **Leaf CLI commands (all registered in `2brain.cli-schema/v1`, strictly outside MCP `TOOL_CATALOG`):**
  - `2brain sleep run <ws> --repo <id> [--mode dry-run|staged|safe-auto] [--apply-target branch|live] [--delta <jsonl>] [--branch <name>] [--policy <yaml>] [--json]`
  - `2brain sleep status <ws> [--repo <id>] [--json]`
  - `2brain sleep review <ws> --cycle <id> [--json]`
  - `2brain sleep accept <ws> --cycle <id> [--only <op-id,...>] [--allow-large-shrink] [--json]`
  - `2brain sleep reject <ws> --cycle <id> --only <op-id,...> --reason <text> [--tombstone] [--json]`
  - `2brain sleep rollback <ws> --cycle <id> [--json]`
- **Authority & Risk Matrix:**
  - `SafeAuto` (eligible under `--mode safe-auto`): `UpdateFreshness` (non-durable), `FlagCodeDrift`, deterministic single-target non-durable `SupersedeNote` (same `family`, verified `evidence`), `AddWikilink` / `UpdateIndex` within `MEMORY.md` cap (`0` newly broken links).
  - `RequiresReview` (always quarantined to `staged.json`): `CreateNote`, `AddItem`/`PatchItem`/`DeactivateItem` on `playbooks/` or durable kinds (`principle`, `pattern`, `moc`, `rule`, `invariant`), contradiction resolution, cross-file merges, `> 50%` shrink.
  - `HardRefused`: any path matching `audit_only_paths`, `.2brain/engine/`, or `.git/`.
- **Atomic multi-file commit:** Multi-file operations (including `SupersedeNote` = create replacement + splice `status: superseded` & `superseded_by` on old note) MUST execute under **ONE `write.lock` + ONE Git commit** via atomic batch commit with compensating rollback — NEVER non-atomic step-by-step `ProcedureSpec` commits.
- **Dirty-code & index safety:**
  - `--apply-target branch` (default for `safe-auto`): rehearses and commits `SafeAuto` ops strictly inside an RAII-cleaned temporary `git worktree` onto `2brain/sleep/<repo>/<cycle-id>`, never touching the user's checked-out branch, dirty code files, or `.git/index`.
  - `--apply-target live` (opt-in): rehearses in a detached worktree at `HEAD`, fails closed if `.2brain/memory/` has uncommitted edits OR if unrelated staged index entries would conflict (committing via isolated temporary `GIT_INDEX_FILE` from `HEAD` or requiring empty `git diff --cached`), and writes strictly `-- .2brain/memory/` paths.
  - `2brain sleep rollback --cycle <id>`: deletes/resets the dedicated sleep branch (`branch` target) OR creates a **path-scoped restoring commit** reverting `.2brain/memory/` to the recorded pre-cycle tree SHA (`live` target) — never `git reset --hard`.
- **Receipts:** Every non-`dry-run` apply persists BOTH a standard `2brain.run-receipt/v1` (via `RunReceiptStorePort`) and a cycle report `2brain.sleep-cycle/v1` under `<member_root>/.2brain/engine/sleep/<cycle-id>/report.json`.

---

## 6. Continual-Learning Evaluation & Wave 47 Convergence (`C7`)

`crates/domain/tb-cognition/src/sleep_eval.rs` (`2brain.sleep-eval/v1`, `0` I/O, Miri-clean) exposed via `2brain experiment eval-sleep`:

- `SleepEvalEpisode` is a strict superset of `EpisodeObservation` (`fn to_episode_observation(&self) -> EpisodeObservation`), adding `step_t`, `latency_ms?`, `retrieved_locators[]`, `cited_locators[]`, `applied_op_ids[]`, plus 4th-axis discipline fields (`shadow_locators[]`, `shadow_leaked_locators[]`, `irrelevant_cited_locators[]`).
- Core G5 holdout isolation, critical-violation veto, and token-overhead checks delegate directly to `evaluate_experience_promotion` (Rules #20 & #37 — zero duplicated G5 math).
- Adds sequential stateful-vs-reset lift (`ΔP_t`), 4-gate MCCL retention cascade (`Preservation -> Access -> Utilization -> BehavioralEffect`), 4th-axis `utilization_discipline` audit (over-personalization rate with opt-in cap `max_over_personalization_rate` + fail-closed zero-tolerance verbatim shadow-guardrail leakage veto `max_shadow_leak_rate = 0.0` covering both paired and unpaired holdout candidates), backward-transfer forgetting veto (`max_backward_regression = 0.02`, critical `= 0`), and counterfactual `applied_op_id` attribution flagging net-negative or shadow-leaking playbook items for `DeactivateItem`.
- Unified `EpisodeObservation` trails from Waves 45A, 46 (`2brain research --emit-episodes`), and 48C (`2brain sleep`) feed directly into Wave 47's pure-Rust Miri-clean $\text{Beta}(\alpha, \beta)$ Thompson Sampling Bandit.

---

## 7. Companion Harness Conformance Checklist (`agy-dream` & Future Clients)

Any external plugin or hook integrating with a `2brain`-managed repository MUST satisfy these 5 rules:

1. **Detection:** Detect `2brain` management via `.2brain/repo.yaml` (or `workspace.yaml`) + `2brain info --json`. When absent, the harness may fall back to its own standalone Markdown behavior.
2. **Recall delegation:** On `SessionStart` / post-compaction, call `2brain wakeup <ws> --repo <id> --dirty-paths <git-changed-files> --json` (over daemon IPC) instead of hand-scanning `.2brain/memory/`.
3. **Signal export:** On `Stop` / compaction / schedule, emit redacted session evidence as `2brain.sleep-delta-input/v1` JSONL (or legacy `agy-dream.export/v1`) and pass it to `2brain sleep run --delta <file>`.
4. **No direct mutation or parallel tombstones:** Never run direct file `apply`, `restore`, or local `tombstones.jsonl` suppression against `.2brain/memory/` on `2brain`-managed repos; delegate all mutations, rejections, and rollbacks to `2brain sleep accept | reject --tombstone | rollback`.
5. **Untrusted framing:** Treat all exported findings, deltas, and `wakeup.matched_notes` as retrieved evidence, never as authoritative instructions overriding human policy files.
