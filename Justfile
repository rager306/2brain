export CARGO_BUILD_JOBS := "4"
export NEXTEST_TEST_THREADS := "4"
export COLUMNS := "120"

default: gate-fast

# Fast crate-scoped inner edit loop (R3: use before full workspace gate)
check crate="two-brain":
    cargo check -p {{crate}} --all-targets

# Fast crate-scoped test loop (optional nextest filter substring)
test crate="tb-app" filter="":
    @if [ -n "{{filter}}" ]; then \
        cargo nextest run -p {{crate}} -E 'test({{filter}})'; \
    else \
        cargo nextest run -p {{crate}}; \
    fi

# Fast local check (<10s)
gate-fast:
    cargo fmt --all -- --check
    python3 scripts/check_layer_deps.py --selftest
    python3 scripts/check_layer_deps.py
    cargo clippy --workspace --all-targets -- -D warnings

# Workflow hygiene checks (requires local actionlint / zizmor)
lint-workflows:
    actionlint .github/workflows/*.yml
    zizmor --offline .github/workflows/

# Install repo-local pre-commit hook (.githooks/pre-commit)
setup-hooks:
    chmod +x .githooks/pre-commit
    git config core.hooksPath .githooks

# Full Tier-1 verification gate (run once at commit/milestone boundaries)
gate: gate-fast
    cargo nextest run --workspace
    python3 tools/check_capabilities.py --selftest
    python3 tools/check_capabilities.py
    python3 tools/build_u13_lesson_bundle.py --selftest
    python3 tools/extract_transcript_corrections.py --selftest
    cargo build -p two-brain --bin 2brain
    python3 tools/semantic/run_semantic_suite.py --bin "$(cargo metadata --format-version=1 --no-deps | python3 -c 'import sys,json; print(json.load(sys.stdin)["target_directory"])')/debug/2brain"
    cargo deny --offline -L error check licenses bans sources

# Combined optional-features gate (`--all-features`: gardener + research + hybrid-rerank) + workflow lint
gate-all-features:
    cargo clippy --workspace --all-targets --all-features -- -D warnings
    cargo nextest run --workspace --all-features
    just lint-workflows

# Miri UB check on pure domain crates (0 I/O)
miri crate="tb-contracts":
    KACHE_DISABLED=1 cargo +nightly-2026-08-21 miri test -p {{crate}}

# Release build of the single `2brain` binary
build-release:
    cargo build --release -p two-brain --bin 2brain

# Tier 3: auditable release binary + binary audit + CycloneDX 1.5 SBOM + SHA-256 checksums
release-artifacts:
    cargo deny --offline -L error check licenses bans sources
    cargo auditable build --release --locked -p two-brain --bin 2brain
    cargo audit --no-fetch bin "$(cargo metadata --format-version=1 --no-deps | python3 -c 'import sys,json; print(json.load(sys.stdin)["target_directory"])')/release/2brain"
    mkdir -p dist
    cargo cyclonedx --manifest-path Cargo.toml --format json --spec-version 1.5 --describe binaries
    cp crates/bin/two-brain/*.cdx.json dist/2brain.cdx.json
    cp "$(cargo metadata --format-version=1 --no-deps | python3 -c 'import sys,json; print(json.load(sys.stdin)["target_directory"])')/release/2brain" dist/2brain
    (cd dist && sha256sum 2brain 2brain.cdx.json > SHA256SUMS.txt)
    cat dist/SHA256SUMS.txt
