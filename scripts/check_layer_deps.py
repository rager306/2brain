#!/usr/bin/env python3
"""Verify hexagonal/onion crate dependency boundaries via `cargo metadata`.

Rules:
1. Domain crates (`crates/domain/*`) may ONLY depend on other domain crates
   and pure std/data crates — NEVER on `tb-app`, `crates/adapters/*`, `two-brain`,
   `tokio`, `rmcp`, `gix`, `notify`, `fs4`, or `clap`.
2. Application crate (`tb-app`) may depend ONLY on `crates/domain/*` (never on
   concrete adapters or `two-brain`).
3. Driven/Driving adapters (`crates/adapters/*`) may depend on `crates/domain/*`
   and `tb-app`, never on `two-brain`.
4. Only `two-brain` (composition root) wires adapters into `tb-app`.
"""
from __future__ import annotations

import json
from pathlib import Path
import subprocess
import sys

DOMAIN_CRATES = {
    "tb-contracts",
    "tb-syntax",
    "tb-schema",
    "tb-graph",
    "tb-search",
    "tb-cognition",
    "tb-gardener",
    "tb-research",
}
APP_CRATES = {"tb-app"}
ADAPTER_CRATES = {
    "tb-fs-git",
    "tb-journal",
    "tb-skills",
    "tb-ipc",
    "tb-mcp",
    "tb-llm",
    "tb-web",
}
BIN_CRATES = {"two-brain"}

NETWORK_ADAPTER_CRATES = {"tb-llm", "tb-web"}
TLS_CRATES = {"hyper-rustls", "rustls", "tokio-rustls", "webpki-roots"}
FORBIDDEN_DEFAULT_BIN_FEATURES = {
    "gardener",
    "research",
    "tb-llm",
    "tb-web",
    "dep:tb-llm",
    "dep:tb-web",
}

FORBIDDEN_IN_DOMAIN = (
    APP_CRATES
    | ADAPTER_CRATES
    | BIN_CRATES
    | TLS_CRATES
    | {"tokio", "rmcp", "gix", "notify", "fs4", "clap", "hyper"}
)
FORBIDDEN_IN_APP = (
    ADAPTER_CRATES
    | BIN_CRATES
    | TLS_CRATES
    | {"rmcp", "gix", "notify", "fs4", "clap", "hyper"}
)
FORBIDDEN_IN_ADAPTERS = BIN_CRATES
FORBIDDEN_NETWORK_FOR_PLAIN_ADAPTERS = NETWORK_ADAPTER_CRATES | TLS_CRATES


def check_bin_package(name: str, pkg: dict) -> list[str]:
    issues: list[str] = []
    for dep in pkg["dependencies"]:
        is_normal = dep.get("kind") in (None, "normal")
        if not is_normal or dep["name"] not in NETWORK_ADAPTER_CRATES:
            continue
        if not dep.get("optional", False):
            issues.append(f"bin crate `{name}` must keep `{dep['name']}` optional = true")
    default_feats = set(pkg.get("features", {}).get("default", []))
    bad_feats = sorted(default_feats & FORBIDDEN_DEFAULT_BIN_FEATURES)
    if bad_feats:
        issues.append(
            f"bin crate `{name}` default features must not enable network features: {bad_feats}"
        )
    return issues


def check_adapter_package(name: str, normal_deps: set[str]) -> list[str]:
    if name in NETWORK_ADAPTER_CRATES:
        forbidden = FORBIDDEN_IN_ADAPTERS | (NETWORK_ADAPTER_CRATES - {name})
    else:
        forbidden = FORBIDDEN_IN_ADAPTERS | FORBIDDEN_NETWORK_FOR_PLAIN_ADAPTERS
    bad = sorted(normal_deps & forbidden)
    return [f"adapter crate `{name}` illegally depends on: {bad}"] if bad else []


def check_package_layer(pkg: dict) -> list[str]:
    name = pkg["name"]
    normal_deps = {
        dep["name"]
        for dep in pkg["dependencies"]
        if dep.get("kind") in (None, "normal")
    }
    if name in DOMAIN_CRATES:
        bad = sorted(normal_deps & FORBIDDEN_IN_DOMAIN)
        return [f"domain crate `{name}` illegally depends on: {bad}"] if bad else []
    if name in APP_CRATES:
        bad = sorted(normal_deps & FORBIDDEN_IN_APP)
        return [f"app crate `{name}` illegally depends on: {bad}"] if bad else []
    if name in ADAPTER_CRATES:
        return check_adapter_package(name, normal_deps)
    if name in BIN_CRATES:
        return check_bin_package(name, pkg)
    return []


def main() -> int:
    root = Path(__file__).resolve().parents[1]
    proc = subprocess.run(
        ["cargo", "metadata", "--format-version", "1", "--no-deps"],
        cwd=root,
        capture_output=True,
        text=True,
        check=True,
    )
    meta = json.loads(proc.stdout)
    violations: list[str] = []
    seen = set()

    for pkg in meta["packages"]:
        seen.add(pkg["name"])
        violations.extend(check_package_layer(pkg))

    expected = DOMAIN_CRATES | APP_CRATES | ADAPTER_CRATES | BIN_CRATES
    missing = sorted(expected - seen)
    if missing:
        violations.append(f"missing expected workspace crates: {missing}")

    if violations:
        for line in violations:
            print(f"LAYER VIOLATION: {line}", file=sys.stderr)
        return 1
    print(f"layer boundaries ok: {len(expected)} crates verified (domain={len(DOMAIN_CRATES)}, app={len(APP_CRATES)}, adapters={len(ADAPTER_CRATES)}, bin={len(BIN_CRATES)})")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
