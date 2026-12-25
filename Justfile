set shell := ["bash", "-euo", "pipefail", "-c"]

export CARGO_BUILD_JOBS := env("CARGO_BUILD_JOBS", "4")
export NEXTEST_TEST_THREADS := env("NEXTEST_TEST_THREADS", "4")
export COLUMNS := "120"

# Opt-in CLIF loop: portable defaults, override via env on any host
cargo_bin := env("CARGO", "cargo")
clif_toolchain := env("TB_CLIF_TOOLCHAIN", "nightly-2026-08-21")
clif_target := env("TB_CLIF_TARGET_DIR", ".cargo-target-clif")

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

# Opt-in WF-1 turbo test loop: Cranelift + parallel frontend + embed-metadata=no
test-clif crate="tb-app" filter="":
    KACHE_DISABLED=1 RUSTC_WRAPPER="" CARGO_BUILD_RUSTC_WRAPPER="" \
        CARGO_TARGET_DIR="{{clif_target}}" \
        RUSTFLAGS="-Zcodegen-backend=cranelift -Zthreads=4 -Zembed-metadata=no -C link-arg=-fuse-ld=mold" \
        {{cargo_bin}} +{{clif_toolchain}} nextest run -p {{crate}} --lib {{filter}}

# Fast local check (<10s)
gate-fast:
    cargo fmt --all -- --check
    @if command -v gitleaks >/dev/null 2>&1 && git rev-parse --is-inside-work-tree >/dev/null 2>&1; then \
        gitleaks protect --staged --no-banner --redact; \
    fi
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
    cargo nextest run --workspace --profile ci
    cargo test --workspace --doc
    RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps
    python3 tools/check_capabilities.py --selftest
    python3 tools/check_capabilities.py
    python3 tools/build_u13_lesson_bundle.py --selftest
    python3 tools/extract_transcript_corrections.py --selftest
    cargo build -p two-brain --bin 2brain
    python3 tools/semantic/run_semantic_suite.py --bin "$(cargo metadata --format-version=1 --no-deps | python3 -c 'import sys,json; print(json.load(sys.stdin)["target_directory"])')/debug/2brain"
    cargo deny --offline -L error check -D unsound advisories licenses bans sources
    @if command -v cargo-shear >/dev/null 2>&1; then cargo shear; fi

# Combined optional-features gate (`--all-features`: gardener + research + hybrid-rerank) + workflow lint
gate-all-features:
    cargo clippy --workspace --all-targets --all-features -- -D warnings
    cargo nextest run --workspace --all-features --profile ci
    just lint-workflows

# Miri UB check on pure domain crates (0 I/O); defaults to all 8 domain crates + hybrid-rerank
miri crate="":
    @if [ -n "{{crate}}" ]; then \
        if command -v rust-heavy-run >/dev/null 2>&1; then \
            rust-heavy-run --no-kache -- cargo +nightly-2026-08-21 miri test -p {{crate}}; \
        else \
            KACHE_DISABLED=1 RUSTC_WRAPPER="" cargo +nightly-2026-08-21 miri test -p {{crate}}; \
        fi; \
    else \
        if command -v rust-heavy-run >/dev/null 2>&1; then \
            rust-heavy-run --no-kache -- bash -euo pipefail -c 'cargo +nightly-2026-08-21 miri test -p tb-contracts -p tb-syntax -p tb-schema -p tb-graph -p tb-search -p tb-cognition -p tb-gardener -p tb-research && cargo +nightly-2026-08-21 miri test -p tb-search --features hybrid-rerank'; \
        else \
            KACHE_DISABLED=1 RUSTC_WRAPPER="" cargo +nightly-2026-08-21 miri test -p tb-contracts -p tb-syntax -p tb-schema -p tb-graph -p tb-search -p tb-cognition -p tb-gardener -p tb-research; \
            KACHE_DISABLED=1 RUSTC_WRAPPER="" cargo +nightly-2026-08-21 miri test -p tb-search --features hybrid-rerank; \
        fi; \
    fi

# Tier 2: architectural ratchet lint via deslop-please (serialized + cgroup-capped)
arch-lint:
    @command -v deslop-please >/dev/null || { echo "missing deslop-please@0.3.0"; exit 2; }
    @rust-analyzer --version >/dev/null || { echo "missing rust-analyzer component"; exit 2; }
    @if [ -f .deslop-please.allow ]; then \
        rust-heavy-run -- deslop-please --allow .deslop-please.allow; \
    else \
        rust-heavy-run -- deslop-please; \
    fi

# Guard against silently adding new debt to .deslop-please.allow
arch-lint-ratchet base="HEAD":
    @if [ -f .deslop-please.allow ] && git diff "{{base}}" -- .deslop-please.allow | /usr/bin/grep -Eq '^\+[^+#]'; then \
        echo "ERROR: new entries added to .deslop-please.allow require explicit human review"; \
        exit 1; \
    fi

# Tier 2: composite deep verification (arch-lint + 8-crate Miri)
verify: arch-lint miri

# Tier 2: monomorphization & compile-time diagnostics
llvm-lines crate="tb-search":
    KACHE_DISABLED=1 RUSTC_WRAPPER="" cargo llvm-lines -p {{crate}} --lib | head -n 25

# Opt-in full-DWARF debugging build with mold 3.1.0 compact debuginfo (-18..33% DWARF size)
build-debug-compact:
    RUSTFLAGS="-C link-arg=-fuse-ld=mold -C link-arg=-Wl,--compact-debug" \
        cargo build --profile debugging -p two-brain --bin 2brain

# Opt-in stable sample-based PGO release build (generate <prof> via perf record + llvm-profgen)
build-pgo-sample prof:
    KACHE_DISABLED=1 RUSTC_WRAPPER="" \
        RUSTFLAGS="-C profile-sample-use={{prof}}" \
        cargo build --release -p two-brain --bin 2brain

# Release build of the single `2brain` binary
build-release:
    cargo build --release -p two-brain --bin 2brain

# Tier 3: auditable release binary + binary audit + CycloneDX 1.5 SBOM + SHA-256 checksums
release-artifacts:
    cargo deny --offline -L error check -D unsound advisories licenses bans sources
    cargo auditable build --release --locked -p two-brain --bin 2brain
    cargo audit --no-fetch bin "$(cargo metadata --format-version=1 --no-deps | python3 -c 'import sys,json; print(json.load(sys.stdin)["target_directory"])')/release/2brain"
    mkdir -p dist
    cargo cyclonedx --manifest-path Cargo.toml --format json --spec-version 1.5 --describe binaries
    cp crates/bin/two-brain/*.cdx.json dist/2brain.cdx.json
    cp "$(cargo metadata --format-version=1 --no-deps | python3 -c 'import sys,json; print(json.load(sys.stdin)["target_directory"])')/release/2brain" dist/2brain
    (cd dist && sha256sum 2brain 2brain.cdx.json > SHA256SUMS.txt)
    cat dist/SHA256SUMS.txt
