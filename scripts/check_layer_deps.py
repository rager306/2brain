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
import re
import subprocess
import sys

_WS_OR_LINE_COMMENT = re.compile(r"(?:\s+|//[^\n]*)*")
_QUOTED_STRING = re.compile(r'"(?:\\.|[^"\\])*"')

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

# All pure-domain, app, and safe adapter crates MUST carry crate-root
# `#![forbid(unsafe_code)]`. Only `tb-fs-git` and `two-brain` retain the two
# audited `pre_exec` `fchdir` calls.
UNSAFE_FORBIDDEN_CRATES = (
    DOMAIN_CRATES | APP_CRATES | (ADAPTER_CRATES - {"tb-fs-git"})
)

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

# Only these two files may call `std::env::var` / `std::env::var_os` in production code
# (`Slice G` EnvConfig SSOT).
ENV_VAR_SSOT_ALLOWLIST = {
    "crates/adapters/tb-ipc/src/lib.rs",
    "crates/bin/two-brain/src/env_config.rs",
}
_ENV_VAR_CALL = re.compile(r"\b(?:std::)?env::var(?:_os)?\s*\(")
_RAW_STR_START = re.compile(r'b?r(#*)"')
_CFG_TEST_ATTR = re.compile(r"#\s*\[\s*cfg\s*\(\s*test\s*\)\s*\]")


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


def _skip_block_comment(text: str, pos: int) -> int:
    """Advance `pos` past a nested Rust `/* ... */` block comment (or to EOF if unterminated)."""
    depth = 1
    pos += 2
    while depth > 0 and pos < len(text):
        next_open = text.find("/*", pos)
        next_close = text.find("*/", pos)
        if next_close == -1:
            return len(text)
        if next_open != -1 and next_open < next_close:
            depth += 1
            pos = next_open + 2
        else:
            depth -= 1
            pos = next_close + 2
    return pos


def _skip_ws_and_comments(text: str, pos: int) -> int:
    """Advance `pos` past whitespace, `//` line comments, and nested `/* ... */` comments."""
    while True:
        pos = _WS_OR_LINE_COMMENT.match(text, pos).end()
        if not text.startswith("/*", pos):
            return pos
        pos = _skip_block_comment(text, pos)


def _skip_quoted_string(text: str, pos: int) -> int:
    """Advance `pos` past a double-quoted Rust string literal starting at `text[pos] == '\"'`."""
    m = _QUOTED_STRING.match(text, pos)
    return m.end() if m else len(text)


def _consume_inner_attr(text: str, pos: int) -> tuple[str | None, int]:
    """Consume one `#![...]` inner attribute (handling nested brackets and quoted strings)."""
    start = pos
    pos += 3
    depth = 1
    while pos < len(text) and depth > 0:
        ch = text[pos]
        if ch == '"':
            pos = _skip_quoted_string(text, pos)
            continue
        depth += (ch == "[") - (ch == "]")
        pos += 1
    if depth != 0:
        return None, len(text)
    return text[start:pos], pos


def has_crate_root_forbid_unsafe(source: str) -> bool:
    """Return True iff `#![forbid(unsafe_code)]` appears in the crate-root inner-attribute prologue."""
    text = source.lstrip("\ufeff")
    pos = _skip_ws_and_comments(text, 0)
    while text.startswith("#![", pos):
        attr, pos = _consume_inner_attr(text, pos)
        if attr is None:
            return False
        if "".join(attr.split()) == "#![forbid(unsafe_code)]":
            return True
        pos = _skip_ws_and_comments(text, pos)
    return False


def check_forbid_unsafe(pkg: dict) -> list[str]:
    name = pkg["name"]
    if name not in UNSAFE_FORBIDDEN_CRATES:
        return []
    lib_targets = [
        t for t in pkg.get("targets", []) if "lib" in t.get("kind", [])
    ]
    if not lib_targets:
        return [f"crate `{name}` missing lib target for #![forbid(unsafe_code)] check"]
    src_path = Path(lib_targets[0]["src_path"])
    try:
        source = src_path.read_text(encoding="utf-8")
    except OSError as exc:
        return [f"crate `{name}` unreadable lib root `{src_path}`: {exc}"]
    if has_crate_root_forbid_unsafe(source):
        return []
    return [
        f"crate `{name}` ({src_path.name}) must declare crate-root `#![forbid(unsafe_code)]`"
    ]


def _skip_raw_string(text: str, pos: int) -> int | None:
    m = _RAW_STR_START.match(text, pos)
    if not m:
        return None
    end_delim = '"' + m.group(1)
    idx = text.find(end_delim, m.end())
    return len(text) if idx == -1 else idx + len(end_delim)


def _match_comment_or_string(source: str, pos: int) -> int | None:
    if source.startswith("//", pos):
        nl = source.find("\n", pos)
        return len(source) if nl == -1 else nl
    if source.startswith("/*", pos):
        return _skip_block_comment(source, pos)
    if source[pos] == '"':
        return _skip_quoted_string(source, pos)
    return _skip_raw_string(source, pos)


def _strip_comments_and_strings(source: str) -> str:
    """Replace comments and string literals with spaces so lexical scans ignore them."""
    out: list[str] = []
    pos = 0
    n = len(source)
    while pos < n:
        end = _match_comment_or_string(source, pos)
        if end is not None:
            out.append(" ")
            pos = end
        else:
            out.append(source[pos])
            pos += 1
    return "".join(out)


def _skip_brace_block(cleaned: str, pos: int) -> int:
    depth = 1
    n = len(cleaned)
    while pos < n and depth > 0:
        ch = cleaned[pos]
        depth += (ch == "{") - (ch == "}")
        pos += 1
    return pos


def _skip_one_item(cleaned: str, pos: int) -> int:
    """Skip one Rust item following `#[cfg(test)]` (outer attrs + `;` or `{ ... }` block)."""
    n = len(cleaned)
    while pos < n:
        ch = cleaned[pos]
        pos += 1
        if ch == "{":
            return _skip_brace_block(cleaned, pos)
        if ch == ";":
            return pos
    return n


def prod_source_without_tests(source: str) -> str:
    """Return production Rust source with comments, strings, and `#[cfg(test)]` items stripped."""
    cleaned = _strip_comments_and_strings(source)
    out: list[str] = []
    pos = 0
    for m in _CFG_TEST_ATTR.finditer(cleaned):
        if m.start() < pos:
            continue
        out.append(cleaned[pos : m.start()])
        pos = _skip_one_item(cleaned, m.end())
    out.append(cleaned[pos:])
    return "".join(out)


def _is_env_ssot_exempt(rel: str, parts: tuple[str, ...], file_name: str) -> bool:
    if rel in ENV_VAR_SSOT_ALLOWLIST or "tests" in parts:
        return True
    return file_name == "tests.rs" or file_name.endswith("_tests.rs")


def _check_one_env_file(root: Path, crates_dir: Path, rs_path: Path) -> str | None:
    rel = rs_path.relative_to(root).as_posix()
    parts = rs_path.relative_to(crates_dir).parts
    if _is_env_ssot_exempt(rel, parts, rs_path.name):
        return None
    try:
        text = rs_path.read_text(encoding="utf-8")
    except OSError as exc:
        return f"unreadable Rust source `{rel}`: {exc}"
    if _ENV_VAR_CALL.search(prod_source_without_tests(text)):
        return (
            f"production source `{rel}` calls env::var/var_os outside EnvConfig SSOT "
            f"({sorted(ENV_VAR_SSOT_ALLOWLIST)})"
        )
    return None


def check_env_var_ssot(root: Path) -> list[str]:
    crates_dir = root / "crates"
    if not crates_dir.is_dir():
        return []
    issues: list[str] = []
    for rs_path in sorted(crates_dir.rglob("*.rs")):
        err = _check_one_env_file(root, crates_dir, rs_path)
        if err:
            issues.append(err)
    return issues


def run_selftest() -> int:
    assert has_crate_root_forbid_unsafe("//! doc\n\n#![forbid(unsafe_code)]\npub mod a;\n")
    assert has_crate_root_forbid_unsafe("\ufeff//! bom\n#![forbid(unsafe_code)] // trailing\npub mod a;\n")
    assert has_crate_root_forbid_unsafe(
        '/* multi\n   /* nested */ */\n#![doc = "see [1]"]\n#![cfg_attr(\n  test,\n  allow(dead_code)\n)]\n#![forbid(unsafe_code)]\n'
    )
    assert not has_crate_root_forbid_unsafe("// #![forbid(unsafe_code)]\npub mod a;\n")
    assert not has_crate_root_forbid_unsafe('pub const S: &str = "#![forbid(unsafe_code)]";\n')
    assert not has_crate_root_forbid_unsafe("pub mod a;\n#![forbid(unsafe_code)]\n")
    assert _ENV_VAR_CALL.search(prod_source_without_tests('fn f() { let _ = std::env::var("X"); }\n'))
    assert _ENV_VAR_CALL.search(
        prod_source_without_tests(
            '#[cfg(test)]\n#[path = "t.rs"]\nmod t;\nfn prod() { let _ = std::env::var("X"); }\n'
        )
    )
    assert not _ENV_VAR_CALL.search(
        prod_source_without_tests(
            '/* #[cfg(test)] std::env::var("A") */\nconst S: &str = "std::env::var(X)";\n'
            '#[cfg(test)]\nmod t { fn g() { let _ = std::env::var("X"); } }\nfn ok() {}\n'
        )
    )
    print("check_layer_deps selftest ok")
    return 0


def _check_forbidden_deps(
    layer: str, name: str, normal_deps: set[str], forbidden: set[str]
) -> list[str]:
    bad = sorted(normal_deps & forbidden)
    return [f"{layer} crate `{name}` illegally depends on: {bad}"] if bad else []


def _load_workspace_metadata(root: Path) -> dict:
    proc = subprocess.run(
        ["cargo", "metadata", "--format-version", "1", "--no-deps"],
        cwd=root,
        capture_output=True,
        text=True,
        check=True,
    )
    return json.loads(proc.stdout)


def check_package_layer(pkg: dict) -> list[str]:
    name = pkg["name"]
    normal_deps = {
        dep["name"]
        for dep in pkg["dependencies"]
        if dep.get("kind") in (None, "normal")
    }
    issues = check_forbid_unsafe(pkg)
    if name in DOMAIN_CRATES:
        return issues + _check_forbidden_deps("domain", name, normal_deps, FORBIDDEN_IN_DOMAIN)
    if name in APP_CRATES:
        return issues + _check_forbidden_deps("app", name, normal_deps, FORBIDDEN_IN_APP)
    if name in ADAPTER_CRATES:
        return issues + check_adapter_package(name, normal_deps)
    if name in BIN_CRATES:
        return issues + check_bin_package(name, pkg)
    return issues


def main() -> int:
    if "--selftest" in sys.argv[1:]:
        return run_selftest()

    root = Path(__file__).resolve().parents[1]
    meta = _load_workspace_metadata(root)
    violations: list[str] = []
    seen = set()

    for pkg in meta["packages"]:
        seen.add(pkg["name"])
        violations.extend(check_package_layer(pkg))

    expected = DOMAIN_CRATES | APP_CRATES | ADAPTER_CRATES | BIN_CRATES
    missing = sorted(expected - seen)
    if missing:
        violations.append(f"missing expected workspace crates: {missing}")

    violations.extend(check_env_var_ssot(root))

    if violations:
        for line in violations:
            print(f"LAYER VIOLATION: {line}", file=sys.stderr)
        return 1
    print(
        f"layer boundaries ok: {len(expected)} crates verified "
        f"(domain={len(DOMAIN_CRATES)}, app={len(APP_CRATES)}, "
        f"adapters={len(ADAPTER_CRATES)}, bin={len(BIN_CRATES)}, "
        f"forbid_unsafe={len(UNSAFE_FORBIDDEN_CRATES)}/{len(expected)})"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
