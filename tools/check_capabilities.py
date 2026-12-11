#!/usr/bin/env python3
"""Truthful capability registry validator (Issue #7 U1/R23/AE23, clean-room MIT).

Validates `tools/capabilities.json`:
1. Schema integrity and monotonicity (`enabled => rehearsed => tested => wired => implemented => specified`).
2. Every referenced implementation/doc path actually exists in the repository.
3. Every claimed Rust/Python test name actually exists in the repository test tree.
4. No unit may claim `implemented: true` without concrete `paths`, or `tested: true` without concrete `tests`.
"""

from __future__ import annotations

import argparse
import ast
import json
import re
import sys
import tempfile
import tomllib
from pathlib import Path

STAGES = ("specified", "implemented", "wired", "tested", "rehearsed", "enabled")


def collect_test_symbols(repo_root: Path) -> set[str]:
    symbols: set[str] = set()
    # Require an active #[test] or #[tokio::test(...)] attribute without #[ignore]
    # so ignored or non-test functions never satisfy capability test claims (R23).
    rust_test_re = re.compile(
        r"#\[(?:tokio::)?test(?:\([^)]*\))?\](?:(?!#\[ignore\b)\s*#\[[^\]]*\])*\s*(?:pub\s+)?(?:async\s+)?fn\s+([a-zA-Z_][a-zA-Z0-9_]*)\s*\(",
        re.MULTILINE,
    )
    py_fn_re = re.compile(r"\bdef\s+(test_[a-zA-Z0-9_]*)\s*\(")
    case_id_re = re.compile(r'"case_id"\s*:\s*"((?:SEM-\d+|AE\d+(?:-\d+)?|ADR-\d+))"|CaseAssessment\(\s*"((?:SEM-\d+|AE\d+(?:-\d+)?|ADR-\d+))"')

    for rs_path in (repo_root / "crates").rglob("*.rs"):
        text = rs_path.read_text(encoding="utf-8", errors="ignore")
        for m in rust_test_re.finditer(text):
            symbols.add(m.group(1))

    tools_dir = repo_root / "tools"
    if tools_dir.exists():
        for py_path in tools_dir.rglob("*.py"):
            text = py_path.read_text(encoding="utf-8", errors="ignore")
            for m in py_fn_re.finditer(text):
                symbols.add(m.group(1))
            for m in case_id_re.finditer(text):
                symbols.add(m.group(1) or m.group(2))

    return symbols


def validate_capabilities(repo_root: Path, cap_file: Path) -> list[str]:
    errors: list[str] = []
    try:
        data = json.loads(cap_file.read_text(encoding="utf-8"))
    except Exception as exc:
        return [f"failed to parse {cap_file}: {exc}"]

    if data.get("schema_version") != "2brain.capabilities/v1":
        errors.append(
            f"unexpected schema_version: {data.get('schema_version')!r} (expected '2brain.capabilities/v1')"
        )

    units = data.get("units")
    if not isinstance(units, list) or not units:
        return errors + ["'units' must be a non-empty list"]

    known_symbols = collect_test_symbols(repo_root)
    seen_ids: set[str] = set()

    for idx, unit in enumerate(units):
        uid = unit.get("id", f"<index {idx}>")
        if not isinstance(uid, str) or not uid:
            errors.append(f"unit[{idx}] missing non-empty string 'id'")
            continue
        if uid in seen_ids:
            errors.append(f"duplicate unit id '{uid}'")
        seen_ids.add(uid)

        states = unit.get("states")
        if not isinstance(states, dict):
            errors.append(f"{uid}: missing 'states' object")
            continue

        for st in STAGES:
            if not isinstance(states.get(st), bool):
                errors.append(f"{uid}: state '{st}' must be boolean")

        # Monotonicity: a later stage cannot be true while an earlier stage is false.
        for i in range(len(STAGES) - 1):
            earlier, later = STAGES[i], STAGES[i + 1]
            if states.get(later) and not states.get(earlier):
                errors.append(
                    f"{uid}: monotonic violation — '{later}=true' requires '{earlier}=true'"
                )

        paths = unit.get("paths", [])
        if not isinstance(paths, list):
            errors.append(f"{uid}: 'paths' must be a list")
            paths = []
        if states.get("implemented") and not paths:
            errors.append(f"{uid}: 'implemented=true' requires at least one existing path")
        for rel in paths:
            full = repo_root / rel
            if not full.exists():
                errors.append(f"{uid}: missing referenced path '{rel}'")

        tests = unit.get("tests", [])
        if not isinstance(tests, list):
            errors.append(f"{uid}: 'tests' must be a list")
            tests = []
        if states.get("tested") and not tests:
            errors.append(f"{uid}: 'tested=true' requires at least one verified test reference")
        for sym in tests:
            if sym not in known_symbols:
                errors.append(f"{uid}: claimed test symbol '{sym}' not found in repository")

        # Issue #7 R23/AE23: every capability record must explicitly declare its known limits.
        limits = unit.get("limits")
        if not isinstance(limits, list) or not limits or not all(
            isinstance(item, str) and item.strip() for item in limits
        ):
            errors.append(f"{uid}: 'limits' must be a non-empty list of non-empty strings (R23)")

    return errors


def extract_semantic_case_ids(repo_root: Path) -> tuple[list[str] | None, list[str]]:
    """Extract ordered case_ids from `tools/semantic/capture.py`'s `CASES` list via AST,
    failing closed on duplicate function entries, missing literal case_ids, or duplicate case_ids."""
    capture_py = repo_root / "tools" / "semantic" / "capture.py"
    if not capture_py.exists():
        return None, ["missing tools/semantic/capture.py"]

    tree = ast.parse(capture_py.read_text(encoding="utf-8"), filename=str(capture_py))
    cases_elts: list[ast.expr] | None = None
    fn_defs: dict[str, ast.FunctionDef] = {}
    for node in tree.body:
        if isinstance(node, ast.FunctionDef):
            fn_defs[node.name] = node
        elif isinstance(node, ast.Assign):
            for target in node.targets:
                if isinstance(target, ast.Name) and target.id == "CASES":
                    if isinstance(node.value, (ast.List, ast.Tuple)):
                        cases_elts = list(node.value.elts)
        elif (
            isinstance(node, ast.AnnAssign)
            and isinstance(node.target, ast.Name)
            and node.target.id == "CASES"
            and isinstance(node.value, (ast.List, ast.Tuple))
        ):
            cases_elts = list(node.value.elts)

    if cases_elts is None:
        return None, ["failed to parse CASES list from tools/semantic/capture.py"]

    errors: list[str] = []
    seen_fns: set[str] = set()
    seen_case_ids: set[str] = set()
    case_ids: list[str] = []

    for elt in cases_elts:
        if not isinstance(elt, ast.Name):
            errors.append("tools/semantic/capture.py: CASES must contain function references")
            continue
        fn_name = elt.id
        if fn_name in seen_fns:
            errors.append(f"tools/semantic/capture.py: duplicate CASES entry '{fn_name}'")
            continue
        seen_fns.add(fn_name)
        fn_node = fn_defs.get(fn_name)
        if fn_node is None:
            errors.append(f"tools/semantic/capture.py: CASES function '{fn_name}' not defined")
            continue

        found_ids: list[str] = []
        for sub in ast.walk(fn_node):
            if isinstance(sub, ast.Return) and isinstance(sub.value, ast.Dict):
                for k, v in zip(sub.value.keys, sub.value.values):
                    if (
                        isinstance(k, ast.Constant)
                        and k.value == "case_id"
                        and isinstance(v, ast.Constant)
                        and isinstance(v.value, str)
                        and v.value.strip()
                    ):
                        found_ids.append(v.value)
        distinct_fn_ids = sorted(set(found_ids))
        if len(distinct_fn_ids) != 1:
            errors.append(
                f"tools/semantic/capture.py: function '{fn_name}' must declare exactly one literal case_id (found {distinct_fn_ids!r})"
            )
            continue
        cid = distinct_fn_ids[0]
        if cid in seen_case_ids:
            errors.append(f"tools/semantic/capture.py: duplicate semantic case_id '{cid}' in CASES")
            continue
        seen_case_ids.add(cid)
        case_ids.append(cid)

    return case_ids, errors


def count_semantic_scenarios(repo_root: Path) -> int | None:
    case_ids, errors = extract_semantic_case_ids(repo_root)
    if case_ids is None or errors:
        return None
    return len(case_ids)


def validate_ci_workflow_semantic_step(repo_root: Path, expected: int) -> list[str]:
    """Locate the exact `.github/workflows/ci.yml` step invoking `run_semantic_suite.py`
    and validate that step's `name:` field carries precisely `<expected> cases + SEM-48`."""
    rel = ".github/workflows/ci.yml"
    ci_path = repo_root / rel
    if not ci_path.exists():
        return [f"missing doc parity target '{rel}'"]

    lines = ci_path.read_text(encoding="utf-8").splitlines()
    steps: list[tuple[int, str | None, list[str]]] = []
    cur_indent: int | None = None
    cur_name: str | None = None
    cur_body: list[str] = []

    step_start_re = re.compile(r"^(\s*)-\s+(.*)$")
    name_re = re.compile(r"^\s*name:\s*(.+?)\s*$")

    for line in lines:
        stripped = line.strip()
        if not stripped or stripped.startswith("#"):
            if cur_indent is not None:
                cur_body.append(line)
            continue
        indent = len(line) - len(line.lstrip(" "))
        if cur_indent is not None and indent <= cur_indent:
            steps.append((cur_indent, cur_name, cur_body))
            cur_indent = None
            cur_name = None
            cur_body = []
        m_step = step_start_re.match(line)
        if m_step and (cur_indent is None):
            rest = m_step.group(2)
            # Only track mapping-style step entries (`- name:` or `- uses:` or `- run:`)
            if rest.startswith(("name:", "uses:", "run:", "id:")):
                cur_indent = len(m_step.group(1))
                cur_body = [line]
                if rest.startswith("name:"):
                    cur_name = rest[len("name:"):].strip().strip("\"'")
                else:
                    cur_name = None
                continue
        if cur_indent is not None:
            cur_body.append(line)
            if cur_name is None and indent > cur_indent:
                m_name = name_re.match(line)
                if m_name:
                    cur_name = m_name.group(1).strip().strip("\"'")

    if cur_indent is not None:
        steps.append((cur_indent, cur_name, cur_body))

    semantic_steps = [
        (name, "\n".join(body))
        for _indent, name, body in steps
        if "tools/semantic/run_semantic_suite.py" in "\n".join(body)
    ]
    if not semantic_steps:
        return [f"{rel}: no workflow step invokes tools/semantic/run_semantic_suite.py"]

    errors: list[str] = []
    case_re = re.compile(r"\b(\d+)\s+cases\s*\+\s*SEM-48\b")
    for step_name, _body in semantic_steps:
        if not step_name:
            errors.append(
                f"{rel}: workflow step invoking run_semantic_suite.py is missing a `name:` field"
            )
            continue
        matches = [int(m.group(1)) for m in case_re.finditer(step_name)]
        if not matches:
            errors.append(
                f"{rel}: run_semantic_suite.py step name {step_name!r} missing '<N> cases + SEM-48' (expected {expected})"
            )
        elif any(n != expected for n in matches):
            errors.append(
                f"{rel}: run_semantic_suite.py step name {step_name!r} count mismatch {matches} != {expected}"
            )
    return errors


def validate_doc_semantic_parity(repo_root: Path) -> list[str]:
    case_ids, errors = extract_semantic_case_ids(repo_root)
    if case_ids is None:
        return errors
    expected = len(case_ids)

    case_re = re.compile(r"\b(\d+)\s+cases\s*\+\s*SEM-48\b")
    for rel in (
        "README.md",
        "crates/bin/two-brain/src/guide.rs",
    ):
        doc_path = repo_root / rel
        if not doc_path.exists():
            errors.append(f"missing doc parity target '{rel}'")
            continue
        text = doc_path.read_text(encoding="utf-8")
        matches = [int(m.group(1)) for m in case_re.finditer(text)]
        if not matches:
            errors.append(
                f"{rel}: expected '<N> cases + SEM-48' semantic suite count reference (expected {expected})"
            )
        elif any(n != expected for n in matches):
            errors.append(
                f"{rel}: semantic suite count mismatch {matches} != {expected} (ground truth in tools/semantic/capture.py)"
            )
    errors.extend(validate_ci_workflow_semantic_step(repo_root, expected))
    return errors


def load_workspace_crate_count(repo_root: Path) -> tuple[int | None, list[str]]:
    cargo_toml = repo_root / "Cargo.toml"
    if not cargo_toml.exists():
        return None, ["missing Cargo.toml"]
    try:
        parsed = tomllib.loads(cargo_toml.read_text(encoding="utf-8"))
    except Exception as exc:
        return None, [f"failed to parse Cargo.toml: {exc}"]
    workspace = parsed.get("workspace")
    members = workspace.get("members") if isinstance(workspace, dict) else None
    if not isinstance(members, list) or not members:
        return None, ["Cargo.toml missing non-empty [workspace].members"]
    return len(members), []


def validate_crate_count_parity(repo_root: Path) -> list[str]:
    """Verify crate count in Cargo.toml matches `<N>-crate` references across top-level docs."""
    expected, errors = load_workspace_crate_count(repo_root)
    if expected is None:
        return errors

    crate_re = re.compile(r"\b(\d+)-crate\b", re.IGNORECASE)
    for rel in ("AGENTS.md", "README.md", "ARCHITECTURE.md", "CONTRIBUTING.md"):
        doc_path = repo_root / rel
        if not doc_path.exists():
            errors.append(f"missing crate-count parity target '{rel}'")
            continue
        text = doc_path.read_text(encoding="utf-8")
        matches = [int(m.group(1)) for m in crate_re.finditer(text)]
        if not matches:
            errors.append(
                f"{rel}: expected '<N>-crate' workspace crate count reference (expected {expected})"
            )
        elif any(n != expected for n in matches):
            errors.append(
                f"{rel}: workspace crate count mismatch {matches} != {expected} (ground truth in Cargo.toml)"
            )
    return errors


_PENDING_WORD_RE = re.compile(r"\b(?:planned|proposed|pending)\b", re.IGNORECASE)
_ADR_ROW_RE = re.compile(
    r"^\|\s*\[`?(ADR-\d{4})`?\]\(([^)]+)\)\s*\|\s*([^|]+?)\s*\|",
    re.MULTILINE,
)
_ADR_RANGE_RE = re.compile(r"ADR-\d{4}`?\s*[–-]\s*`?(ADR-(\d{4}))")


def _extract_adr_header_status(adr_path: Path) -> str | None:
    status_re = re.compile(r"^\s*-\s+\*\*Status:\*\*\s*(.+?)\s*$", re.MULTILINE)
    m = status_re.search(adr_path.read_text(encoding="utf-8"))
    return m.group(1).strip() if m else None


def _leading_status_word(status: str) -> str:
    m = re.match(r"([A-Za-z]+)", status.strip())
    return m.group(1).lower() if m else ""


def _parse_adr_index(index_text: str) -> tuple[dict[str, tuple[str, str]], list[str]]:
    indexed: dict[str, tuple[str, str]] = {}
    errors: list[str] = []
    for m in _ADR_ROW_RE.finditer(index_text):
        adr_id = m.group(1)
        if adr_id in indexed:
            errors.append(f"docs/adr/README.md: duplicate index row for {adr_id}")
            continue
        indexed[adr_id] = (m.group(2).strip(), m.group(3).strip())
    return indexed, errors


def _validate_adr_row(
    adr_id: str,
    adr_path: Path,
    indexed: dict[str, tuple[str, str]],
) -> list[str]:
    entry = indexed.get(adr_id)
    if entry is None:
        return [f"docs/adr/README.md: missing index row for {adr_id} ({adr_path.name})"]
    target_link, table_status = entry
    if target_link != adr_path.name:
        return [
            f"docs/adr/README.md: {adr_id} links to {target_link!r}, expected {adr_path.name!r}"
        ]
    header_status = _extract_adr_header_status(adr_path)
    if header_status is None:
        return [f"docs/adr/{adr_path.name}: missing '- **Status:** ...' metadata line"]
    hdr_word = _leading_status_word(header_status)
    tbl_word = _leading_status_word(table_status)
    if hdr_word != tbl_word:
        return [
            f"docs/adr/README.md: {adr_id} status {table_status!r} disagrees with "
            f"{adr_path.name} header {header_status!r}"
        ]
    if (
        hdr_word == "implemented"
        and _PENDING_WORD_RE.search(table_status)
        and not _PENDING_WORD_RE.search(header_status)
    ):
        return [
            f"docs/adr/README.md: {adr_id} table status {table_status!r} still says "
            f"Planned/Proposed/Pending despite Implemented header"
        ]
    return []


def _validate_adr_ranges(repo_root: Path, max_adr_num: int) -> list[str]:
    expected_max_adr = f"ADR-{max_adr_num:04d}"
    errors: list[str] = []
    for rel in ("AGENTS.md", "README.md"):
        doc_path = repo_root / rel
        if not doc_path.exists():
            errors.append(f"missing ADR-range parity target '{rel}'")
            continue
        uppers = [int(m.group(2)) for m in _ADR_RANGE_RE.finditer(doc_path.read_text(encoding="utf-8"))]
        if not uppers:
            errors.append(
                f"{rel}: expected 'ADR-XXXX–{expected_max_adr}' range reference"
            )
        elif max(uppers) != max_adr_num:
            errors.append(
                f"{rel}: highest ADR range ends at ADR-{max(uppers):04d}, expected {expected_max_adr} "
                f"(highest ADR in docs/adr/)"
            )
    return errors


def validate_adr_index_parity(repo_root: Path) -> list[str]:
    """Verify every docs/adr/ADR-*.md is indexed in docs/adr/README.md with matching status,
    reject duplicate/orphan rows, and keep top-level ADR ranges aligned with the highest ADR."""
    adr_dir = repo_root / "docs" / "adr"
    index_path = adr_dir / "README.md"
    if not index_path.exists():
        return ["missing docs/adr/README.md"]

    adr_files = sorted(adr_dir.glob("ADR-[0-9][0-9][0-9][0-9]-*.md"))
    if not adr_files:
        return ["no docs/adr/ADR-*.md files found"]

    indexed, errors = _parse_adr_index(index_path.read_text(encoding="utf-8"))
    actual_ids: set[str] = set()
    max_adr_num = 0
    for adr_path in adr_files:
        m_id = re.match(r"^(ADR-(\d{4}))-", adr_path.name)
        if not m_id:
            continue
        adr_id = m_id.group(1)
        actual_ids.add(adr_id)
        max_adr_num = max(max_adr_num, int(m_id.group(2)))
        errors.extend(_validate_adr_row(adr_id, adr_path, indexed))

    for orphan_id in sorted(set(indexed) - actual_ids):
        errors.append(
            f"docs/adr/README.md: orphan index row {orphan_id} points to missing ADR file"
        )
    errors.extend(_validate_adr_ranges(repo_root, max_adr_num))
    return errors


def run_selftest() -> int:
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        (root / "Cargo.toml").write_text(
            '[workspace]\nmembers = ["crates/a", "crates/b"]\n', encoding="utf-8"
        )
        for rel in ("AGENTS.md", "README.md", "ARCHITECTURE.md", "CONTRIBUTING.md"):
            (root / rel).write_text("Uses a 2-crate layout (`ADR-0010`–`ADR-0011`).\n", encoding="utf-8")
        adr_dir = root / "docs" / "adr"
        adr_dir.mkdir(parents=True)
        (adr_dir / "ADR-0010-alpha.md").write_text("# ADR-0010\n\n- **Status:** Implemented\n", encoding="utf-8")
        (adr_dir / "ADR-0011-beta.md").write_text("# ADR-0011\n\n- **Status:** Implemented\n", encoding="utf-8")
        (adr_dir / "README.md").write_text(
            "| ADR | Status | Date | Title | Scope |\n"
            "|---|---|---|---|---|\n"
            "| [`ADR-0010`](ADR-0010-alpha.md) | Implemented | 2026-12-01 | Alpha | x |\n"
            "| [`ADR-0011`](ADR-0011-beta.md) | Implemented | 2026-12-09 | Beta | y |\n",
            encoding="utf-8",
        )
        assert validate_crate_count_parity(root) == []
        assert validate_adr_index_parity(root) == []

        # Drift 1: stale crate count and lagging ADR range
        (root / "README.md").write_text("Uses a 1-crate layout (`ADR-0010`–`ADR-0010`).\n", encoding="utf-8")
        crate_errs = validate_crate_count_parity(root)
        assert any("README.md" in e and "mismatch" in e for e in crate_errs), crate_errs
        range_errs = validate_adr_index_parity(root)
        assert any("README.md" in e and "ADR-0010" in e for e in range_errs), range_errs

        # Drift 2: stale Planned/Proposed status, duplicate row, orphan row, wrong target link
        (root / "README.md").write_text("Uses a 2-crate layout (`ADR-0010`–`ADR-0011`).\n", encoding="utf-8")
        (adr_dir / "README.md").write_text(
            "| ADR | Status | Date | Title | Scope |\n"
            "|---|---|---|---|---|\n"
            "| [`ADR-0010`](ADR-0010-alpha.md) | Implemented; Wave 2 Planned | 2026-12-01 | Alpha | x |\n"
            "| [`ADR-0010`](ADR-0010-alpha.md) | Implemented | 2026-12-01 | Dup | x |\n"
            "| [`ADR-0011`](ADR-0011-wrong.md) | Implemented | 2026-12-09 | Beta | y |\n"
            "| [`ADR-0099`](ADR-0099-ghost.md) | Proposed | 2026-12-09 | Ghost | z |\n",
            encoding="utf-8",
        )
        adr_errs = validate_adr_index_parity(root)
        assert len(adr_errs) == 4, adr_errs

        # Drift 3: missing Status header
        (adr_dir / "ADR-0011-beta.md").write_text("# ADR-0011\n\nNo status line.\n", encoding="utf-8")
        (adr_dir / "README.md").write_text(
            "| ADR | Status | Date | Title | Scope |\n"
            "|---|---|---|---|---|\n"
            "| [`ADR-0010`](ADR-0010-alpha.md) | Implemented | 2026-12-01 | Alpha | x |\n"
            "| [`ADR-0011`](ADR-0011-beta.md) | Implemented | 2026-12-09 | Beta | y |\n",
            encoding="utf-8",
        )
        missing_status_errs = validate_adr_index_parity(root)
        assert any("missing '- **Status:**" in e for e in missing_status_errs), missing_status_errs
    print("check_capabilities.py selftest: OK")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description="Validate 2brain capabilities.json evidence")
    parser.add_argument(
        "--file",
        default="tools/capabilities.json",
        help="Path to capabilities JSON relative to repo root",
    )
    parser.add_argument(
        "--selftest",
        action="store_true",
        help="Run built-in parity validator self-tests and exit",
    )
    args = parser.parse_args()
    if args.selftest:
        return run_selftest()

    repo_root = Path(__file__).resolve().parent.parent
    cap_file = repo_root / args.file
    errors = validate_capabilities(repo_root, cap_file)
    errors.extend(validate_doc_semantic_parity(repo_root))
    errors.extend(validate_crate_count_parity(repo_root))
    errors.extend(validate_adr_index_parity(repo_root))
    if errors:
        print(f"capabilities check FAILED ({len(errors)} error(s)):", file=sys.stderr)
        for err in errors:
            print(f"  - {err}", file=sys.stderr)
        return 1

    data = json.loads(cap_file.read_text(encoding="utf-8"))
    units = data["units"]
    impl_count = sum(1 for u in units if u["states"]["implemented"])
    tested_count = sum(1 for u in units if u["states"]["tested"])
    enabled_count = sum(1 for u in units if u["states"]["enabled"])
    scenarios = count_semantic_scenarios(repo_root)
    crate_count, _ = load_workspace_crate_count(repo_root)
    print(
        f"capabilities ok: {len(units)} units validated "
        f"(implemented={impl_count}, tested={tested_count}, enabled={enabled_count}, "
        f"semantic_cases={scenarios}, crates={crate_count})"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
