#!/usr/bin/env python3
"""Offline AGY transcript error-signature extractor -> tb-govern `correction.open` drafts.

Pure tooling layer (Python 3 stdlib only; never imported or invoked by Rust product code).
Reads one or more AGY `transcript.jsonl` files (or directories scanned for `**/transcript.jsonl`),
detects 6 deterministic recurring failure signatures, links returning frictions to existing
`correction.*.md` notes via `recurs: ["[[slug]]"]`, and optionally writes schema-valid
`correction.open::tb-govern` Markdown drafts.
"""
from __future__ import annotations

import argparse
from contextlib import redirect_stderr, redirect_stdout
from dataclasses import dataclass, field
from datetime import date
import io
import json
import os
from pathlib import Path
import re
import secrets
import stat
import sys
import tempfile

MAX_INPUT_BYTES = 16 * 1024 * 1024


@dataclass(frozen=True)
class DetectorSpec:
    slug: str
    tldr: str
    description: str
    what_i_did: str
    what_they_wanted: str


DETECTORS: dict[str, DetectorSpec] = {
    "post-fmt-edit-miss": DetectorSpec(
        slug="post-fmt-edit-miss",
        tldr="Re-read formatted files after cargo fmt before calling edit_file",
        description="Recurring edit_file target-not-found failure immediately after cargo fmt or rustfmt reformatted the file.",
        what_i_did="Ran `cargo fmt` / `rustfmt` and then called `edit_file` using stale pre-format context lines, triggering target-not-found misses.",
        what_they_wanted="Always re-read the affected line span after `cargo fmt` / `rustfmt` before issuing `edit_file` replacements.",
    ),
    "clippy-burst": DetectorSpec(
        slug="clippy-burst",
        tldr="Batch crate-scoped clippy fixes instead of repeated single-error clippy bursts",
        description="Consecutive cargo clippy or just gate failure bursts without fixing all reported diagnostics in one pass.",
        what_i_did="Ran consecutive `cargo clippy` / `just gate` invocations that failed repeatedly in bursts instead of resolving diagnostics cleanly in one batch.",
        what_they_wanted="Run fast crate-scoped `cargo clippy -p <crate>` in the inner loop, fix all reported warnings together, and reserve `just gate` for milestone boundaries.",
    ),
    "cli-json-schema-mismatch": DetectorSpec(
        slug="cli-json-schema-mismatch",
        tldr="Inspect `2brain schema <cmd>` before parsing `--json` output with Python or jq",
        description="KeyError or jq null mismatch when scripting against `2brain ... --json` output without checking the declared CLI schema.",
        what_i_did="Guessed nested JSON keys when parsing `2brain ... --json` output in shell/Python scripts, hitting `KeyError` or `jq` null mismatches.",
        what_they_wanted="Query `2brain schema <command>` first to verify exact top-level keys and nested key paths before scripting against `--json` payloads.",
    ),
    "cli-unknown-flag": DetectorSpec(
        slug="cli-unknown-flag",
        tldr="Verify CLI subcommand flags with `--help` or `2brain schema` before invoking",
        description="Repeated clap exit-2 unknown argument errors (such as unexpected `--json`) on `2brain` CLI subcommands.",
        what_i_did="Passed unsupported flags (such as `unexpected argument '--json'`) to `2brain` CLI commands, failing with clap exit code 2.",
        what_they_wanted="Check command flags via `--help` or `2brain schema` before running automated CLI commands.",
    ),
    "worktree-or-cargo-lock-leak": DetectorSpec(
        slug="worktree-or-cargo-lock-leak",
        tldr="Isolate per-worktree Cargo target directories and clean temporary `/tmp` worktrees",
        description="Uncleaned temporary git worktrees under `/tmp` or concurrent Cargo `.cargo-lock` contention on a shared target directory.",
        what_i_did="Left temporary `/tmp` git worktrees uncleaned or triggered Cargo target-dir lock contention across concurrent sessions.",
        what_they_wanted="Use isolated per-worktree target directories and always clean up temporary `/tmp` worktrees before finishing.",
    ),
    "premature-task-poll": DetectorSpec(
        slug="premature-task-poll",
        tldr="Rely on reactive wakeup notifications instead of polling manage_task(status)",
        description="Repeated `manage_task(status)` polling loop before a background task or subagent completed.",
        what_i_did="Polled `manage_task(status)` repeatedly in a loop while waiting for a background command or subagent.",
        what_they_wanted="Set `NotificationTimeoutSeconds` and end the turn to wait for reactive wakeup instead of polling `manage_task(status)`.",
    ),
}


@dataclass
class DetectionHit:
    detector: str
    transcript: str
    step_index: int
    evidence: str


@dataclass
class AggregatedCorrection:
    spec: DetectorSpec
    hits: list[DetectionHit] = field(default_factory=list)
    recurs_slugs: list[str] = field(default_factory=list)


def _stringify_record(rec: dict[str, object]) -> str:
    parts: list[str] = []
    for key in ("type", "status", "source", "content", "error", "message"):
        val = rec.get(key)
        if isinstance(val, str) and val:
            parts.append(val)
        elif val is not None and not isinstance(val, (bool, int, float)):
            parts.append(json.dumps(val, ensure_ascii=False))
    tool_calls = rec.get("tool_calls")
    if isinstance(tool_calls, list):
        for tc in tool_calls:
            parts.append(json.dumps(tc, ensure_ascii=False))
    elif isinstance(tool_calls, dict):
        parts.append(json.dumps(tool_calls, ensure_ascii=False))
    return "\n".join(parts)


def _tool_names(rec: dict[str, object]) -> list[str]:
    names: list[str] = []
    tool_calls = rec.get("tool_calls")
    if isinstance(tool_calls, list):
        for tc in tool_calls:
            if isinstance(tc, dict):
                n = tc.get("name") or tc.get("tool")
                if isinstance(n, str):
                    names.append(n)
    return names


def _is_error_record(rec: dict[str, object], text: str) -> bool:
    status = str(rec.get("status", "")).lower()
    if status in ("error", "failed", "failure"):
        return True
    lower = text.lower()
    return (
        "exited with code 1" in lower
        or "exited with code 2" in lower
        or "exited with code 101" in lower
        or "error[" in lower
        or "target not found" in lower
        or "target string not found" in lower
        or "keyerror:" in lower
        or "unexpected argument" in lower
    )


def _read_regular_utf8_nofollow(path: Path, label: str) -> str:
    flags = os.O_RDONLY
    if hasattr(os, "O_NOFOLLOW"):
        flags |= os.O_NOFOLLOW
    if hasattr(os, "O_CLOEXEC"):
        flags |= os.O_CLOEXEC
    if hasattr(os, "O_NONBLOCK"):
        flags |= os.O_NONBLOCK
    try:
        fd = os.open(str(path), flags)
    except OSError as err:
        raise RuntimeError(
            f"cannot open {label} '{path}' (symlinks and special paths refused): {err}"
        ) from err
    fd_owned = True
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode):
            raise RuntimeError(f"{label} is not a regular file: {path}")
        if st.st_size > MAX_INPUT_BYTES:
            raise RuntimeError(f"{label} exceeds {MAX_INPUT_BYTES} byte cap: {path}")
        fd_owned = False
        with os.fdopen(fd, "rb") as fh:
            data = fh.read(MAX_INPUT_BYTES + 1)
    except OSError as err:
        if fd_owned:
            try:
                os.close(fd)
            except OSError:
                pass
        raise RuntimeError(f"failed reading {label} '{path}': {err}") from err
    except Exception:
        if fd_owned:
            try:
                os.close(fd)
            except OSError:
                pass
        raise
    if len(data) > MAX_INPUT_BYTES:
        raise RuntimeError(f"{label} exceeds {MAX_INPUT_BYTES} byte cap: {path}")
    try:
        return data.decode("utf-8", errors="strict")
    except UnicodeDecodeError as err:
        raise RuntimeError(f"{label} '{path}' is not valid UTF-8: {err}") from err


def _ensure_dir_nofollow(out_dir: Path) -> None:
    try:
        st = os.lstat(out_dir)
    except FileNotFoundError:
        st = None
    except OSError as err:
        raise RuntimeError(f"cannot inspect output directory '{out_dir}': {err}") from err
    if st is not None:
        if stat.S_ISLNK(st.st_mode):
            raise RuntimeError(f"refusing symlink output directory: {out_dir}")
        if not stat.S_ISDIR(st.st_mode):
            raise RuntimeError(f"output directory path is not a directory: {out_dir}")
    else:
        try:
            out_dir.mkdir(parents=True, exist_ok=True)
        except OSError as err:
            raise RuntimeError(f"cannot create output directory '{out_dir}': {err}") from err


def _write_atomic_nofollow(out_dir: Path, filename: str, content: str) -> Path:
    _ensure_dir_nofollow(out_dir)
    out_file = out_dir / filename
    try:
        st_existing = os.lstat(out_file)
    except FileNotFoundError:
        st_existing = None
    except OSError as err:
        raise RuntimeError(f"cannot inspect output path '{out_file}': {err}") from err
    if st_existing is not None:
        if stat.S_ISLNK(st_existing.st_mode):
            raise RuntimeError(f"refusing to overwrite symlink output path: {out_file}")
        if not stat.S_ISREG(st_existing.st_mode):
            raise RuntimeError(f"output path is not a regular file: {out_file}")

    tmp_path = out_dir / f".{filename}.tmp.{os.getpid()}.{secrets.token_hex(6)}"
    flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL
    if hasattr(os, "O_NOFOLLOW"):
        flags |= os.O_NOFOLLOW
    if hasattr(os, "O_CLOEXEC"):
        flags |= os.O_CLOEXEC
    try:
        fd = os.open(str(tmp_path), flags, 0o600)
    except OSError as err:
        raise RuntimeError(f"failed creating temp output '{tmp_path}': {err}") from err
    fd_owned = True
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode):
            raise RuntimeError(f"temp output is not a regular file: {tmp_path}")
        fd_owned = False
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            fh.write(content)
            fh.flush()
            os.fsync(fh.fileno())
        os.replace(str(tmp_path), str(out_file))
    except OSError as err:
        if fd_owned:
            try:
                os.close(fd)
            except OSError:
                pass
        try:
            if tmp_path.exists() or tmp_path.is_symlink():
                tmp_path.unlink()
        except OSError:
            pass
        raise RuntimeError(f"failed writing output '{out_file}': {err}") from err
    except Exception:
        if fd_owned:
            try:
                os.close(fd)
            except OSError:
                pass
        try:
            if tmp_path.exists() or tmp_path.is_symlink():
                tmp_path.unlink()
        except OSError:
            pass
        raise
    return out_file


def load_transcript_records(path: Path, *, skip_malformed: bool = False) -> list[dict[str, object]]:
    raw_lines = _read_regular_utf8_nofollow(path, "transcript").splitlines()
    records: list[dict[str, object]] = []

    for lineno, line in enumerate(raw_lines, start=1):
        stripped = line.strip()
        if not stripped:
            continue
        try:
            obj = json.loads(stripped)
        except json.JSONDecodeError as err:
            if skip_malformed:
                continue
            raise RuntimeError(f"malformed JSONL at {path}:{lineno}: {err}") from err
        if not isinstance(obj, dict):
            if skip_malformed:
                continue
            raise RuntimeError(f"non-object JSONL record at {path}:{lineno}")
        records.append(obj)
    return records


def collect_transcript_files(paths: list[Path]) -> list[tuple[str, Path]]:
    files: list[tuple[str, Path]] = []
    for p in paths:
        try:
            st = os.lstat(p)
        except OSError as err:
            raise RuntimeError(f"transcript path does not exist or cannot be inspected: {p} ({err})") from err
        if stat.S_ISLNK(st.st_mode):
            raise RuntimeError(f"refusing symlink transcript path: {p}")
        if stat.S_ISREG(st.st_mode):
            label = f"{p.parent.name}/{p.name}" if p.parent.name else p.name
            files.append((label, p))
        elif stat.S_ISDIR(st.st_mode):
            for dirpath, dirnames, filenames in os.walk(p, followlinks=False):
                dp = Path(dirpath)
                kept_dirs: list[str] = []
                for d in sorted(dirnames):
                    cand = dp / d
                    if cand.is_symlink():
                        raise RuntimeError(f"refusing symlink directory inside transcript tree: {cand}")
                    kept_dirs.append(d)
                dirnames[:] = kept_dirs
                for fname in sorted(filenames):
                    if fname != "transcript.jsonl":
                        continue
                    fpath = dp / fname
                    if fpath.is_symlink():
                        raise RuntimeError(f"refusing symlink transcript file: {fpath}")
                    rel = fpath.relative_to(p).as_posix()
                    files.append((rel, fpath))
        else:
            raise RuntimeError(f"transcript path is neither regular file nor directory: {p}")
    if not files:
        raise RuntimeError("no transcript.jsonl files found in provided --transcript paths")
    return files


def scan_records(transcript_label: str, records: list[dict[str, object]]) -> list[DetectionHit]:
    hits: list[DetectionHit] = []
    last_fmt_step: int | None = None
    consecutive_clippy_errors = 0
    consecutive_task_polls = 0

    for idx, rec in enumerate(records):
        step_val = rec.get("step_index")
        step_idx = step_val if isinstance(step_val, int) else idx
        text = _stringify_record(rec)
        lower = text.lower()
        tools = _tool_names(rec)
        is_err = _is_error_record(rec, text)

        # 1. post-fmt-edit-miss: cargo fmt / rustfmt followed within 5 steps by edit_file target-not-found
        if "cargo fmt" in lower or "rustfmt" in lower:
            last_fmt_step = step_idx
        if (
            last_fmt_step is not None
            and 0 <= (step_idx - last_fmt_step) <= 5
            and ("edit_file" in tools or "edit_file" in lower)
            and (
                "target not found" in lower
                or "target string not found" in lower
                or "could not find target" in lower
                or "not found in file" in lower
            )
        ):
            hits.append(
                DetectionHit(
                    detector="post-fmt-edit-miss",
                    transcript=transcript_label,
                    step_index=step_idx,
                    evidence=f"edit_file target miss at step {step_idx} after fmt at step {last_fmt_step}",
                )
            )
            last_fmt_step = None

        # 2. clippy-burst: >= 2 consecutive cargo clippy / just gate error steps
        is_clippy_cmd = "cargo clippy" in lower or "just gate" in lower
        if is_clippy_cmd and is_err:
            consecutive_clippy_errors += 1
            if consecutive_clippy_errors == 2:
                hits.append(
                    DetectionHit(
                        detector="clippy-burst",
                        transcript=transcript_label,
                        step_index=step_idx,
                        evidence=f"consecutive clippy/gate error burst ending at step {step_idx}",
                    )
                )
        elif is_clippy_cmd or any(t in ("edit_file", "write_file") for t in tools):
            consecutive_clippy_errors = 0

        # 3. cli-json-schema-mismatch: KeyError / jq null mismatch parsing 2brain --json
        if (
            "2brain" in lower
            and "--json" in lower
            and (
                "keyerror:" in lower
                or "jq: error" in lower
                or "cannot index" in lower
                or "null mismatch" in lower
                or "missing expected json key" in lower
            )
        ):
            hits.append(
                DetectionHit(
                    detector="cli-json-schema-mismatch",
                    transcript=transcript_label,
                    step_index=step_idx,
                    evidence=f"JSON schema mismatch parsing `2brain --json` at step {step_idx}",
                )
            )

        # 4. cli-unknown-flag: clap exit 2 unexpected argument on 2brain
        if "2brain" in lower and (
            "unexpected argument" in lower
            or "unrecognized subcommand" in lower
            or "wasn't expected" in lower
        ):
            hits.append(
                DetectionHit(
                    detector="cli-unknown-flag",
                    transcript=transcript_label,
                    step_index=step_idx,
                    evidence=f"CLI unknown flag / clap exit-2 error at step {step_idx}",
                )
            )

        # 5. worktree-or-cargo-lock-leak
        if (
            "blocking waiting for file lock on build directory" in lower
            or "blocking waiting for file lock on package cache" in lower
            or ".cargo-lock" in lower
            or ("worktree" in lower and "/tmp/" in lower and ("left behind" in lower or "uncleaned" in lower or "already checked out" in lower or "stale" in lower))
        ):
            hits.append(
                DetectionHit(
                    detector="worktree-or-cargo-lock-leak",
                    transcript=transcript_label,
                    step_index=step_idx,
                    evidence=f"worktree leak or cargo target-dir lock contention at step {step_idx}",
                )
            )

        # 6. premature-task-poll: >= 2 consecutive manage_task(status) calls
        is_task_status_poll = ("manage_task" in tools or "manage_task" in lower) and (
            '"status"' in lower or "'status'" in lower or "action: status" in lower or "action\":\"status" in lower
        )
        if is_task_status_poll:
            consecutive_task_polls += 1
            if consecutive_task_polls == 2:
                hits.append(
                    DetectionHit(
                        detector="premature-task-poll",
                        transcript=transcript_label,
                        step_index=step_idx,
                        evidence=f"repeated manage_task(status) polling loop at step {step_idx}",
                    )
                )
        elif tools:
            consecutive_task_polls = 0

    return hits


def find_existing_recurs_slugs(existing_dir: Path | None, detector_slug: str) -> list[str]:
    if existing_dir is None:
        return []
    try:
        st = os.lstat(existing_dir)
    except OSError:
        return []
    if stat.S_ISLNK(st.st_mode) or not stat.S_ISDIR(st.st_mode):
        raise RuntimeError(f"refusing non-directory or symlink --existing-dir: {existing_dir}")
    matches: list[str] = []
    slug_re = re.compile(re.escape(detector_slug), re.IGNORECASE)
    for md_file in sorted(existing_dir.glob("*.md")):
        if md_file.is_symlink():
            continue
        stem = md_file.stem
        try:
            body = _read_regular_utf8_nofollow(md_file, "existing correction note")
        except RuntimeError:
            continue
        if slug_re.search(stem) or slug_re.search(body):
            matches.append(stem)
    return matches


def render_correction_markdown(agg: AggregatedCorrection, created_iso: str) -> str:
    spec = agg.spec
    lines = [
        "---",
        "type: correction.open::tb-govern",
        f"tldr: {json.dumps(spec.tldr, ensure_ascii=False)}",
        f"description: {json.dumps(spec.description, ensure_ascii=False)}",
        f"created: {created_iso}",
    ]
    if agg.recurs_slugs:
        lines.append("recurs:")
        for slug in agg.recurs_slugs:
            lines.append(f"  - {json.dumps(f'[[{slug}]]', ensure_ascii=False)}")
    lines.extend(
        [
            "---",
            "",
            "## What I did",
            "",
            spec.what_i_did,
            "",
            f"Observed **{len(agg.hits)}** occurrence(s) across transcript logs:",
        ]
    )
    for hit in agg.hits[:10]:
        lines.append(f"- `{hit.transcript}` (step {hit.step_index}): {hit.evidence}")
    if len(agg.hits) > 10:
        lines.append(f"- _… +{len(agg.hits) - 10} additional occurrence(s)_")
    lines.extend(
        [
            "",
            "## What they wanted",
            "",
            spec.what_they_wanted,
            "",
        ]
    )
    return "\n".join(lines)


def validate_iso_date(raw: str) -> str:
    if len(raw) != 10:
        raise ValueError(f"invalid --date '{raw}' (expected calendar YYYY-MM-DD)")
    try:
        date.fromisoformat(raw)
    except ValueError as err:
        raise ValueError(f"invalid --date '{raw}' (expected calendar YYYY-MM-DD)") from err
    return raw


def extract_corrections(
    transcript_paths: list[Path],
    *,
    existing_dir: Path | None = None,
    min_occurrences: int = 2,
    skip_malformed: bool = False,
) -> list[AggregatedCorrection]:
    if min_occurrences < 1:
        raise ValueError("--min-occurrences must be >= 1")
    files = collect_transcript_files(transcript_paths)
    by_detector: dict[str, list[DetectionHit]] = {}
    for label, fpath in files:
        recs = load_transcript_records(fpath, skip_malformed=skip_malformed)
        for hit in scan_records(label, recs):
            by_detector.setdefault(hit.detector, []).append(hit)

    out: list[AggregatedCorrection] = []
    for slug in sorted(DETECTORS.keys()):
        hits = by_detector.get(slug, [])
        if len(hits) < min_occurrences:
            continue
        recurs = find_existing_recurs_slugs(existing_dir, slug)
        out.append(AggregatedCorrection(spec=DETECTORS[slug], hits=hits, recurs_slugs=recurs))
    return out


def _run_selftest() -> int:
    with tempfile.TemporaryDirectory(prefix="tb-extract-selftest-") as td:
        tmp = Path(td)
        tr = tmp / "transcript.jsonl"
        # Build synthetic transcript triggering ALL 6 detectors twice (count >= 2).
        rows: list[dict[str, object]] = []
        step = 0
        for _cycle in range(2):
            # 1. post-fmt-edit-miss
            rows.append({"step_index": step, "type": "tool", "status": "ok", "content": "cargo fmt --all"})
            step += 1
            rows.append(
                {
                    "step_index": step,
                    "type": "tool",
                    "status": "error",
                    "tool_calls": [{"name": "edit_file"}],
                    "content": "target string not found in file",
                }
            )
            step += 1
            # 2. clippy-burst (2 consecutive clippy errors)
            rows.append({"step_index": step, "type": "tool", "status": "error", "content": "cargo clippy exited with code 101"})
            step += 1
            rows.append({"step_index": step, "type": "tool", "status": "error", "content": "cargo clippy exited with code 101"})
            step += 1
            rows.append({"step_index": step, "type": "tool", "status": "ok", "tool_calls": [{"name": "edit_file"}], "content": "fixed"})
            step += 1
            # 3. cli-json-schema-mismatch
            rows.append({"step_index": step, "type": "tool", "status": "error", "content": "2brain health --json -> KeyError: 'grade'"})
            step += 1
            # 4. cli-unknown-flag
            rows.append({"step_index": step, "type": "tool", "status": "error", "content": "2brain fragility --json -> error: unexpected argument '--json'"})
            step += 1
            # 5. worktree-or-cargo-lock-leak
            rows.append({"step_index": step, "type": "tool", "status": "ok", "content": "Blocking waiting for file lock on build directory"})
            step += 1
            # 6. premature-task-poll (2 consecutive manage_task(status))
            rows.append({"step_index": step, "type": "tool", "status": "ok", "tool_calls": [{"name": "manage_task"}], "content": '{"action":"status"}'})
            step += 1
            rows.append({"step_index": step, "type": "tool", "status": "ok", "tool_calls": [{"name": "manage_task"}], "content": '{"action":"status"}'})
            step += 1
            rows.append({"step_index": step, "type": "tool", "status": "ok", "tool_calls": [{"name": "read_file"}], "content": "reset"})
            step += 1

        tr.write_text("\n".join(json.dumps(r) for r in rows) + "\n", encoding="utf-8")

        existing = tmp / "existing"
        existing.mkdir()
        (existing / "correction-2026-11-01-post-fmt-edit-miss.md").write_text(
            "---\ntype: correction.forged::tb-govern\ntldr: old\n---\n",
            encoding="utf-8",
        )

        # Verify all 6 detectors trigger at min_occurrences=2
        aggs = extract_corrections([tr], existing_dir=existing, min_occurrences=2)
        found_slugs = {a.spec.slug for a in aggs}
        assert found_slugs == set(DETECTORS.keys()), f"missing detectors: {set(DETECTORS.keys()) - found_slugs}"

        # Verify recurs chaining on post-fmt-edit-miss
        fmt_agg = next(a for a in aggs if a.spec.slug == "post-fmt-edit-miss")
        assert fmt_agg.recurs_slugs == ["correction-2026-11-01-post-fmt-edit-miss"], fmt_agg.recurs_slugs

        # Verify directory scan preserves parent conversation ID in hit transcript labels
        conv_dir = tmp / "conv-abc-123"
        conv_dir.mkdir()
        (conv_dir / "transcript.jsonl").write_text(tr.read_text(encoding="utf-8"), encoding="utf-8")
        dir_aggs = extract_corrections([tmp], existing_dir=existing, min_occurrences=2)
        assert any("conv-abc-123/transcript.jsonl" in h.transcript for a in dir_aggs for h in a.hits)

        # Verify threshold filtering (min_occurrences=3 yields empty)
        high = extract_corrections([tr], existing_dir=existing, min_occurrences=3)
        assert high == [], f"expected empty at threshold 3, got {len(high)}"

        # Verify rendered Markdown has valid tb-govern frontmatter, YAML escaping & required body sections
        md = render_correction_markdown(fmt_agg, "2026-11-29")
        assert "type: correction.open::tb-govern" in md
        assert 'recurs:\n  - "[[correction-2026-11-01-post-fmt-edit-miss]]"' in md
        assert "## What I did" in md
        assert "## What they wanted" in md
        quoted_agg = AggregatedCorrection(
            spec=fmt_agg.spec,
            hits=fmt_agg.hits,
            recurs_slugs=['weird-"slug"\\name'],
        )
        quoted_md = render_correction_markdown(quoted_agg, "2026-11-29")
        assert '  - "[[weird-\\"slug\\"\\\\name]]"' in quoted_md

        # Verify invalid calendar dates fail closed
        assert validate_iso_date("2026-11-29") == "2026-11-29"
        for bad_date in ("2026-99-99", "2026-02-30", "20261129"):
            try:
                validate_iso_date(bad_date)
                raise AssertionError(f"invalid date {bad_date} must fail closed")
            except ValueError:
                pass

        # Verify malformed JSONL fails closed by default
        bad = tmp / "bad.jsonl"
        bad.write_text('{"step_index": 0}\n{not valid json\n', encoding="utf-8")
        try:
            load_transcript_records(bad, skip_malformed=False)
            raise AssertionError("malformed JSONL must fail closed")
        except RuntimeError as err:
            assert "malformed JSONL" in str(err)

        # Verify YAML escaping for quotes/backslashes in tldr/description
        special_spec = DetectorSpec(
            slug="yaml-escape",
            tldr='Quote "inside" and \\slash',
            description='Desc with "quotes" and \\backslash',
            what_i_did="did",
            what_they_wanted="wanted",
        )
        special_md = render_correction_markdown(
            AggregatedCorrection(spec=special_spec, hits=fmt_agg.hits), "2026-12-01"
        )
        assert 'tldr: "Quote \\"inside\\" and \\\\slash"' in special_md
        assert 'description: "Desc with \\"quotes\\" and \\\\backslash"' in special_md

        # Verify O_NOFOLLOW symlink refusal on --transcript (file + tree) and --out-dir
        sym_tr = tmp / "sym-transcript.jsonl"
        sym_tr.symlink_to(tr)
        try:
            collect_transcript_files([sym_tr])
            raise AssertionError("symlink --transcript file must fail closed")
        except RuntimeError as err:
            assert "symlink" in str(err)

        tree_with_sym = tmp / "tree-sym"
        tree_with_sym.mkdir()
        (tree_with_sym / "linked-sub").symlink_to(conv_dir)
        try:
            collect_transcript_files([tree_with_sym])
            raise AssertionError("symlink directory inside transcript tree must fail closed")
        except RuntimeError as err:
            assert "symlink" in str(err)

        real_out = tmp / "real-out"
        real_out.mkdir()
        sym_out_dir = tmp / "sym-out"
        sym_out_dir.symlink_to(real_out)
        try:
            _write_atomic_nofollow(sym_out_dir, "draft.md", "hello\n")
            raise AssertionError("symlink --out-dir must fail closed")
        except RuntimeError as err:
            assert "symlink" in str(err)

        sym_target = real_out / "existing-sym.md"
        sym_target.symlink_to(tr)
        try:
            _write_atomic_nofollow(real_out, "existing-sym.md", "hello\n")
            raise AssertionError("symlink output file must fail closed")
        except RuntimeError as err:
            assert "symlink" in str(err)

        written = _write_atomic_nofollow(real_out, "clean.md", special_md)
        assert written.read_text(encoding="utf-8") == special_md

        # Verify optional positional transcript_path fallback, empty-path refusal, & conflict with --transcript via main()
        out_buf = io.StringIO()
        with redirect_stdout(out_buf):
            rc_pos = main([str(tr), "--existing-dir", str(existing), "--json"])
        assert rc_pos == 0, f"positional CLI invocation failed with rc={rc_pos}"
        parsed_pos = json.loads(out_buf.getvalue())
        assert len(parsed_pos["detections"]) == len(DETECTORS)

        out_flag_buf = io.StringIO()
        with redirect_stdout(out_flag_buf):
            rc_flag = main(["--transcript", str(tr), "--existing-dir", str(existing), "--json"])
        assert rc_flag == 0, f"--transcript CLI invocation failed with rc={rc_flag}"
        parsed_flag = json.loads(out_flag_buf.getvalue())
        assert len(parsed_flag["detections"]) == len(DETECTORS)

        for bad_argv, expected_substr in (
            ([str(tr), "--transcript", str(tr)], "cannot specify both"),
            (["--selftest", str(tr), "--transcript", str(tr)], "cannot specify both"),
            ([""], "must not be empty"),
            (["   "], "must not be empty"),
            (["--transcript", ""], "must not be empty"),
            (["--transcript", "   "], "must not be empty"),
        ):
            err_buf = io.StringIO()
            try:
                with redirect_stderr(err_buf):
                    main(bad_argv)
                raise AssertionError(f"expected exit 2 for argv={bad_argv!r}")
            except SystemExit as exc:
                assert exc.code == 2, f"expected exit code 2 for {bad_argv!r}, got {exc.code}"
                assert expected_substr in err_buf.getvalue(), (
                    f"expected {expected_substr!r} in stderr for {bad_argv!r}, got {err_buf.getvalue()!r}"
                )

    print("extract_transcript_corrections.py selftest: OK (all 6 detectors, recurs chaining, threshold, fail-closed JSONL, O_NOFOLLOW symlink refusal, YAML escaping, positional fallback verified)")
    return 0


def _non_empty_path(raw: str) -> Path:
    if not raw or not raw.strip():
        raise argparse.ArgumentTypeError("transcript path must not be empty")
    return Path(raw)


def _build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Extract recurring failure signatures from AGY transcript.jsonl logs into tb-govern correction.open drafts"
    )
    parser.add_argument(
        "transcript_path",
        nargs="?",
        type=_non_empty_path,
        default=None,
        help="Optional positional path to a transcript.jsonl file or directory (alternative to --transcript)",
    )
    parser.add_argument(
        "--transcript",
        type=_non_empty_path,
        action="append",
        default=[],
        help="Path to a transcript.jsonl file or directory containing **/transcript.jsonl (repeatable)",
    )
    parser.add_argument(
        "--out-dir",
        type=Path,
        help="Optional output directory to write correction.open::tb-govern Markdown drafts (omitted = dry-run)",
    )
    parser.add_argument(
        "--existing-dir",
        type=Path,
        help="Optional directory of existing correction.*.md notes for automatic recurs: [['[[slug]]']] chaining",
    )
    parser.add_argument(
        "--min-occurrences",
        type=int,
        default=2,
        help="Minimum recurrence count required to emit a correction draft (default: 2)",
    )
    parser.add_argument(
        "--date",
        dest="created_date",
        default=date.today().isoformat(),
        help="ISO-8601 creation date YYYY-MM-DD (default: today)",
    )
    parser.add_argument(
        "--skip-malformed",
        action="store_true",
        help="Skip malformed JSONL lines instead of failing closed",
    )
    parser.add_argument("--json", action="store_true", help="Emit machine-readable JSON summary")
    parser.add_argument("--selftest", action="store_true", help="Run built-in offline self-test")
    return parser


def _resolve_transcript_paths(
    parser: argparse.ArgumentParser, args: argparse.Namespace
) -> list[Path]:
    if args.transcript_path is not None and args.transcript:
        parser.error("cannot specify both positional transcript_path and --transcript")
    if args.transcript_path is not None:
        return [args.transcript_path]
    if args.transcript:
        return list(args.transcript)
    parser.error(
        "provide a positional transcript_path or at least one --transcript path unless --selftest is passed"
    )


def main(argv: list[str] | None = None) -> int:
    parser = _build_parser()
    args = parser.parse_args(argv)

    if args.transcript_path is not None and args.transcript:
        parser.error("cannot specify both positional transcript_path and --transcript")

    if args.selftest:
        return _run_selftest()

    transcript_paths = _resolve_transcript_paths(parser, args)
    try:
        validate_iso_date(args.created_date)
    except ValueError as err:
        print(f"error: {err}", file=sys.stderr)
        return 2

    try:
        aggs = extract_corrections(
            transcript_paths,
            existing_dir=args.existing_dir,
            min_occurrences=args.min_occurrences,
            skip_malformed=args.skip_malformed,
        )
    except ValueError as err:
        print(f"error: {err}", file=sys.stderr)
        return 2
    except Exception as err:
        print(f"error: {err}", file=sys.stderr)
        return 1

    written_paths: list[str] = []
    if args.out_dir is not None:
        try:
            _ensure_dir_nofollow(args.out_dir)
            for agg in aggs:
                filename = f"correction-{args.created_date}-{agg.spec.slug}.md"
                out_file = _write_atomic_nofollow(
                    args.out_dir,
                    filename,
                    render_correction_markdown(agg, args.created_date),
                )
                written_paths.append(str(out_file))
        except Exception as err:
            print(f"error: {err}", file=sys.stderr)
            return 1

    summary = {
        "dry_run": args.out_dir is None,
        "date": args.created_date,
        "min_occurrences": args.min_occurrences,
        "detections": [
            {
                "detector": agg.spec.slug,
                "occurrences": len(agg.hits),
                "recurs": agg.recurs_slugs,
                "tldr": agg.spec.tldr,
            }
            for agg in aggs
        ],
        "written_files": written_paths,
    }
    if args.json:
        print(json.dumps(summary, indent=2, ensure_ascii=False))
    else:
        mode = "dry-run" if args.out_dir is None else f"wrote {len(written_paths)} file(s)"
        print(f"extract_transcript_corrections ({mode}): {len(aggs)} recurring signature(s)")
        for agg in aggs:
            rec_info = f" recurs={agg.recurs_slugs}" if agg.recurs_slugs else ""
            print(f"  - {agg.spec.slug}: {len(agg.hits)} hit(s){rec_info}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
