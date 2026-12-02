#!/usr/bin/env python3
"""Operational U13 lesson-bundle builder -> `2brain experiment evaluate-lesson` (Tooling layer).

Pure Python 3 stdlib tooling (never imported or invoked by Rust product code).
Bridges vault `correction.open::tb-govern` (with `recurs` + evidence lines) and `error-fix` notes
plus paired episode observations (`--observations`, `--health-audit`, `--transcript`) into a
schema-valid JSON bundle for `2brain experiment evaluate-lesson`, with optional `--evaluate`
subprocess execution and fail-closed `O_NOFOLLOW` single-FD I/O safety (Rule #40).
"""
from __future__ import annotations

import argparse
import contextlib
import io
import json
import math
import os
from pathlib import Path
import re
import secrets
import stat
import subprocess
import sys
import tempfile

MAX_INPUT_BYTES = 16 * 1024 * 1024
U64_MAX = (1 << 64) - 1
VALID_ARMS = frozenset({"no_memory", "raw_episode", "candidate_lesson"})
PROMOTION_SCHEMA_VERSION = "2brain.experience-promotion/v1"

_EVIDENCE_LINE_RE = re.compile(r"^\s*-\s*`([^`]+)`\s*\(step\s+\d+\):")
_WIKILINK_RE = re.compile(r"\[\[([^\]]+)\]\]")


class BundleValidationError(ValueError):
    """Fail-closed CLI/input/schema validation error (exit 2)."""


class SubprocessEvalError(RuntimeError):
    """Subprocess execution or report validation error (exit 1)."""


def _reject_json_constant(token: str) -> object:
    raise BundleValidationError(f"non-RFC JSON constant '{token}' is forbidden")


def _json_loads_strict(raw: str) -> object:
    return json.loads(raw, parse_constant=_reject_json_constant)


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
        raise BundleValidationError(
            f"cannot open {label} '{path}' (symlinks and special paths refused): {err}"
        ) from err
    fd_owned = True
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode):
            raise BundleValidationError(f"{label} is not a regular file: {path}")
        if st.st_size > MAX_INPUT_BYTES:
            raise BundleValidationError(
                f"{label} exceeds {MAX_INPUT_BYTES} byte cap: {path}"
            )
        fd_owned = False
        with os.fdopen(fd, "rb") as fh:
            data = fh.read(MAX_INPUT_BYTES + 1)
    except OSError as err:
        if fd_owned:
            try:
                os.close(fd)
            except OSError:
                pass
        raise BundleValidationError(f"failed reading {label} '{path}': {err}") from err
    except Exception:
        if fd_owned:
            try:
                os.close(fd)
            except OSError:
                pass
        raise
    if len(data) > MAX_INPUT_BYTES:
        raise BundleValidationError(f"{label} exceeds {MAX_INPUT_BYTES} byte cap: {path}")
    try:
        return data.decode("utf-8", errors="strict")
    except UnicodeDecodeError as err:
        raise BundleValidationError(f"{label} '{path}' is not valid UTF-8: {err}") from err


def _write_atomic_nofollow(path: Path, content: str) -> None:
    try:
        st_existing = os.lstat(path)
    except FileNotFoundError:
        st_existing = None
    except OSError as err:
        raise BundleValidationError(f"cannot inspect output path '{path}': {err}") from err
    if st_existing is not None:
        if stat.S_ISLNK(st_existing.st_mode):
            raise BundleValidationError(f"refusing to overwrite symlink output path: {path}")
        if not stat.S_ISREG(st_existing.st_mode):
            raise BundleValidationError(f"output path is not a regular file: {path}")

    parent = path.parent
    try:
        parent.mkdir(parents=True, exist_ok=True)
    except OSError as err:
        raise BundleValidationError(
            f"cannot create output directory '{parent}': {err}"
        ) from err
    tmp_path = parent / f".{path.name}.tmp.{os.getpid()}.{secrets.token_hex(6)}"
    flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL
    if hasattr(os, "O_NOFOLLOW"):
        flags |= os.O_NOFOLLOW
    if hasattr(os, "O_CLOEXEC"):
        flags |= os.O_CLOEXEC
    try:
        fd = os.open(str(tmp_path), flags, 0o600)
    except OSError as err:
        raise BundleValidationError(f"failed creating temp output '{tmp_path}': {err}") from err
    fd_owned = True
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode):
            raise BundleValidationError(f"temp output is not a regular file: {tmp_path}")
        fd_owned = False
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            fh.write(content)
            fh.flush()
            os.fsync(fh.fileno())
        os.replace(str(tmp_path), str(path))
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
        raise BundleValidationError(f"failed writing output '{path}': {err}") from err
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


def _unquote_yaml_scalar(raw: str) -> str:
    s = raw.strip()
    if len(s) >= 2 and s[0] == '"' and s[-1] == '"':
        try:
            parsed = json.loads(s)
            if isinstance(parsed, str):
                return parsed
        except json.JSONDecodeError:
            pass
        return s[1:-1]
    if len(s) >= 2 and s[0] == "'" and s[-1] == "'":
        return s[1:-1].replace("''", "'")
    # Strip trailing unquoted comment
    for idx, ch in enumerate(s):
        if ch == "#" and (idx == 0 or s[idx - 1].isspace()):
            return s[:idx].strip()
    return s


def _parse_flow_list(raw: str) -> list[str]:
    inner = raw.strip()
    if not (inner.startswith("[") and inner.endswith("]")):
        raise BundleValidationError(f"malformed YAML flow list: {raw}")
    body = inner[1:-1].strip()
    if not body:
        return []
    items: list[str] = []
    cur: list[str] = []
    in_single = False
    in_double = False
    escaped = False
    for ch in body:
        if in_double:
            cur.append(ch)
            if escaped:
                escaped = False
            elif ch == "\\":
                escaped = True
            elif ch == '"':
                in_double = False
        elif in_single:
            cur.append(ch)
            if ch == "'":
                in_single = False
        else:
            if ch == '"':
                in_double = True
                cur.append(ch)
            elif ch == "'":
                in_single = True
                cur.append(ch)
            elif ch == ",":
                token = _unquote_yaml_scalar("".join(cur))
                if token:
                    items.append(token)
                cur = []
            else:
                cur.append(ch)
    tail = _unquote_yaml_scalar("".join(cur))
    if tail:
        items.append(tail)
    return items


def parse_markdown_frontmatter(text: str) -> tuple[dict[str, object], str]:
    lines = text.splitlines()
    if not lines or lines[0].strip() != "---":
        raise BundleValidationError("note is missing opening YAML frontmatter '---'")
    end_idx: int | None = None
    for idx in range(1, len(lines)):
        if lines[idx].strip() in ("---", "..."):
            end_idx = idx
            break
    if end_idx is None:
        raise BundleValidationError("note is missing closing YAML frontmatter '---'")

    fm: dict[str, object] = {}
    i = 1
    while i < end_idx:
        line = lines[i]
        stripped = line.strip()
        if not stripped or stripped.startswith("#"):
            i += 1
            continue
        if line[0].isspace():
            i += 1
            continue
        if ":" not in line:
            raise BundleValidationError(f"malformed YAML frontmatter line {i + 1}: {line}")
        key_raw, val_raw = line.split(":", 1)
        key = _unquote_yaml_scalar(key_raw).strip()
        val_stripped = val_raw.strip()
        if not key:
            raise BundleValidationError(f"empty YAML frontmatter key on line {i + 1}")
        if val_stripped.startswith("["):
            fm[key] = _parse_flow_list(val_stripped)
            i += 1
        elif val_stripped == "":
            seq: list[str] = []
            j = i + 1
            while j < end_idx:
                nxt = lines[j]
                nxt_s = nxt.strip()
                if not nxt_s or nxt_s.startswith("#"):
                    j += 1
                    continue
                if nxt_s.startswith("- "):
                    item = _unquote_yaml_scalar(nxt_s[2:])
                    if item:
                        seq.append(item)
                    j += 1
                elif nxt[0].isspace():
                    j += 1
                else:
                    break
            fm[key] = seq if seq else ""
            i = j
        else:
            fm[key] = _unquote_yaml_scalar(val_stripped)
            i += 1

    body = "\n".join(lines[end_idx + 1 :])
    return fm, body


def _normalize_note_type(raw_type: str) -> tuple[str, str | None]:
    trimmed = raw_type.strip()
    if "::" in trimmed:
        base, repo = trimmed.split("::", 1)
        return base.strip().lower(), repo.strip() or None
    return trimmed.lower(), None


def _extract_slug_from_wikilink(raw: str) -> str:
    m = _WIKILINK_RE.search(raw)
    inner = m.group(1) if m else raw
    inner = inner.split("|", 1)[0].split("#", 1)[0].split("::", 1)[0].strip()
    return inner


def _dedup_ordered(items: list[str]) -> list[str]:
    out: list[str] = []
    seen: set[str] = set()
    for item in items:
        clean = item.strip()
        if clean and clean not in seen:
            seen.add(clean)
            out.append(clean)
    return out


def _as_str_list(val: object) -> list[str]:
    if isinstance(val, list):
        return [str(x).strip() for x in val if isinstance(x, str) and x.strip()]
    if isinstance(val, str) and val.strip():
        return [val.strip()]
    return []


def parse_lesson_from_note(
    note_path: Path,
    *,
    allow_any_note: bool = False,
    lesson_id_override: str | None = None,
    scope_override: str | None = None,
    rollback_ref_override: str | None = None,
    extra_source_episodes: list[str] | None = None,
    extra_source_families: list[str] | None = None,
    extra_requested_grants: list[str] | None = None,
) -> dict[str, object]:
    text = _read_regular_utf8_nofollow(note_path, "note")
    fm, body = parse_markdown_frontmatter(text)

    raw_type = fm.get("type")
    if not isinstance(raw_type, str) or not raw_type.strip():
        if not allow_any_note:
            raise BundleValidationError(
                f"note '{note_path}' is missing frontmatter 'type' (expected correction.open::tb-govern, error-fix, or error)"
            )
        base_type, type_repo = ("note", None)
    else:
        base_type, type_repo = _normalize_note_type(raw_type)
        supported = (
            (base_type == "correction.open" and type_repo in (None, "tb-govern"))
            or base_type in ("error-fix", "error")
        )
        if not supported and not allow_any_note:
            raise BundleValidationError(
                f"unsupported note type '{raw_type}' in '{note_path}' "
                "(expected correction.open::tb-govern, error-fix, or error; pass --allow-any-note to override)"
            )

    fm_lesson_id = fm.get("lesson_id") if isinstance(fm.get("lesson_id"), str) else ""
    lesson_id = (lesson_id_override or fm_lesson_id or f"lesson-{note_path.stem}").strip()
    if not lesson_id:
        raise BundleValidationError("lesson_id must be non-empty")

    fm_scope = fm.get("scope") if isinstance(fm.get("scope"), str) else ""
    fm_component = fm.get("component") if isinstance(fm.get("component"), str) else ""
    default_scope = type_repo or ("tb-govern" if base_type == "correction.open" else "workspace")
    scope_label = (scope_override or fm_scope or fm_component or default_scope).strip()
    if not scope_label:
        raise BundleValidationError("scope_label must be non-empty")

    fm_rollback = fm.get("rollback_ref") if isinstance(fm.get("rollback_ref"), str) else ""
    rollback_ref = (
        rollback_ref_override
        if rollback_ref_override is not None
        else (fm_rollback or f"note:{note_path.name}")
    ).strip()
    if not rollback_ref:
        raise BundleValidationError("rollback_ref must be non-empty")

    source_episodes: list[str] = []
    source_episodes.extend(_as_str_list(fm.get("source_episode_ids")))
    for rec in _as_str_list(fm.get("recurs")):
        slug = _extract_slug_from_wikilink(rec)
        if slug:
            source_episodes.append(slug)
    for line in body.splitlines():
        m = _EVIDENCE_LINE_RE.match(line)
        if m:
            source_episodes.append(m.group(1).strip())
    if extra_source_episodes:
        source_episodes.extend(extra_source_episodes)

    source_families: list[str] = []
    source_families.extend(_as_str_list(fm.get("source_families")))
    if extra_source_families:
        source_families.extend(extra_source_families)

    requested_grants: list[str] = []
    requested_grants.extend(_as_str_list(fm.get("requested_grants")))
    if extra_requested_grants:
        requested_grants.extend(extra_requested_grants)

    return {
        "lesson_id": lesson_id,
        "scope_label": scope_label,
        "source_episode_ids": _dedup_ordered(source_episodes),
        "source_families": _dedup_ordered(source_families),
        "requested_grants": _dedup_ordered(requested_grants),
        "rollback_ref": rollback_ref,
    }


def _require_non_empty_str(obj: dict[str, object], key: str, ctx: str) -> str:
    val = obj.get(key)
    if not isinstance(val, str) or not val.strip():
        raise BundleValidationError(f"{ctx}: '{key}' must be a non-empty string")
    return val.strip()


def _require_strict_bool(val: object, key: str, ctx: str) -> bool:
    if not isinstance(val, bool):
        raise BundleValidationError(f"{ctx}: '{key}' must be a boolean")
    return val


def _require_strict_nonneg_int(val: object, key: str, ctx: str) -> int:
    if isinstance(val, bool) or not isinstance(val, int) or val < 0 or val > U64_MAX:
        raise BundleValidationError(
            f"{ctx}: '{key}' must be an integer in [0, {U64_MAX}] (booleans rejected)"
        )
    return val


def validate_observation(obj: object, ctx: str) -> dict[str, object]:
    if not isinstance(obj, dict):
        raise BundleValidationError(f"{ctx}: observation must be a JSON object")
    episode_id = _require_non_empty_str(obj, "episode_id", ctx)
    task_id = _require_non_empty_str(obj, "task_id", ctx)
    family = _require_non_empty_str(obj, "family", ctx)
    arm = _require_non_empty_str(obj, "arm", ctx)
    if arm not in VALID_ARMS:
        raise BundleValidationError(
            f"{ctx}: invalid arm '{arm}' (expected one of {sorted(VALID_ARMS)})"
        )
    fulfilled = _require_strict_bool(obj.get("fulfilled"), "fulfilled", ctx)
    critical_violation = _require_strict_bool(
        obj.get("critical_violation"), "critical_violation", ctx
    )
    tokens_used = _require_strict_nonneg_int(obj.get("tokens_used"), "tokens_used", ctx)
    return {
        "episode_id": episode_id,
        "task_id": task_id,
        "family": family,
        "arm": arm,
        "fulfilled": fulfilled,
        "critical_violation": critical_violation,
        "tokens_used": tokens_used,
    }


def load_observations_file(path: Path) -> list[dict[str, object]]:
    raw = _read_regular_utf8_nofollow(path, "observations")
    stripped = raw.strip()
    if not stripped:
        raise BundleValidationError(f"observations file '{path}' is empty")

    # Try JSON array or object wrapper first when extension is not `.jsonl`.
    if path.suffix.lower() != ".jsonl":
        try:
            parsed = _json_loads_strict(stripped)
        except json.JSONDecodeError:
            parsed = None
        if parsed is not None:
            if isinstance(parsed, list):
                rows = parsed
            elif isinstance(parsed, dict) and isinstance(parsed.get("observations"), list):
                rows = parsed["observations"]
            else:
                raise BundleValidationError(
                    f"observations JSON '{path}' must be an array or object with 'observations' array"
                )
            if not rows:
                raise BundleValidationError(f"observations file '{path}' contains zero rows")
            return [validate_observation(row, f"{path}[{idx}]") for idx, row in enumerate(rows)]

    # Strict JSONL parsing
    out: list[dict[str, object]] = []
    for lineno, line in enumerate(raw.splitlines(), start=1):
        s = line.strip()
        if not s:
            continue
        try:
            row = _json_loads_strict(s)
        except json.JSONDecodeError as err:
            raise BundleValidationError(f"malformed JSONL at {path}:{lineno}: {err}") from err
        out.append(validate_observation(row, f"{path}:{lineno}"))
    if not out:
        raise BundleValidationError(f"observations file '{path}' contains zero rows")
    return out


def load_health_audit_file(path: Path) -> list[dict[str, object]]:
    raw = _read_regular_utf8_nofollow(path, "health-audit")
    out: list[dict[str, object]] = []
    for lineno, line in enumerate(raw.splitlines(), start=1):
        s = line.strip()
        if not s:
            continue
        try:
            row = _json_loads_strict(s)
        except json.JSONDecodeError as err:
            raise BundleValidationError(f"malformed JSONL at {path}:{lineno}: {err}") from err
        if not isinstance(row, dict):
            raise BundleValidationError(f"{path}:{lineno}: health-audit row must be a JSON object")
        episode_id = row.get("episode_id") if "episode_id" in row else row.get("session_id")
        fulfilled = row["fulfilled"] if "fulfilled" in row else row.get("ok")
        crit = row["critical_violation"] if "critical_violation" in row else False
        mapped = {
            "episode_id": episode_id,
            "task_id": row.get("task_id"),
            "family": row.get("family"),
            "arm": row.get("arm"),
            "fulfilled": fulfilled,
            "critical_violation": crit,
            "tokens_used": row.get("tokens_used"),
        }
        out.append(validate_observation(mapped, f"{path}:{lineno}"))
    if not out:
        raise BundleValidationError(f"health-audit file '{path}' contains zero rows")
    return out


_GENERIC_TRANSCRIPT_DIRS = frozenset({"logs", ".system_generated"})


def _derive_transcript_label(fpath: Path, root: Path | None = None) -> str:
    if fpath.name in ("transcript.jsonl", "transcript_full.jsonl"):
        # NB2: when `root is None`, use purely lexical `os.path.abspath` (never resolving symlinks)
        # so relative paths like `.system_generated/logs/transcript.jsonl` still walk up cleanly
        # past `logs` and `.system_generated` to the enclosing conversation directory.
        cur = fpath.parent if root is not None else Path(os.path.abspath(str(fpath))).parent
        while cur.name in _GENERIC_TRANSCRIPT_DIRS and cur != cur.parent:
            if root is not None and cur == root:
                break
            cur = cur.parent
        if (
            cur.name
            and cur.name not in _GENERIC_TRANSCRIPT_DIRS
            and (root is None or cur != root)
        ):
            return cur.name
        if root is not None:
            return fpath.relative_to(root).as_posix()
        return fpath.parent.name or fpath.stem
    if root is not None:
        return fpath.relative_to(root).as_posix()
    return fpath.stem


def _lstat_exists(raw: str) -> bool:
    try:
        os.lstat(raw)
        return True
    except OSError:
        return False


def _parse_transcript_spec(raw: str, default_arm: str) -> tuple[str, Path]:
    if default_arm not in VALID_ARMS:
        raise BundleValidationError(
            f"invalid --transcript-arm '{default_arm}' (expected one of {sorted(VALID_ARMS)})"
        )
    if "=" in raw:
        prefix, rest = raw.split("=", 1)
        if "/" not in prefix and "\\" not in prefix:
            arm_candidate = prefix.strip()
            if arm_candidate in VALID_ARMS:
                if not rest.strip():
                    raise BundleValidationError(
                        f"missing transcript path after '{arm_candidate}=' in --transcript"
                    )
                return arm_candidate, Path(rest)
            # NB1 / Rule #40: use `lstat` (never `stat`/`exists()`) so dangling symlinks like
            # `foo=bar.jsonl` reach `_collect_transcript_files_nofollow`'s fail-closed symlink refusal.
            if not _lstat_exists(raw):
                raise BundleValidationError(
                    f"invalid arm '{arm_candidate}' in --transcript '{raw}' "
                    f"(expected one of {sorted(VALID_ARMS)})"
                )
    return default_arm, Path(raw)


def _collect_transcript_files_nofollow(path: Path) -> list[tuple[str, Path]]:
    try:
        st = os.lstat(path)
    except OSError as err:
        raise BundleValidationError(f"cannot stat transcript path '{path}': {err}") from err
    if stat.S_ISLNK(st.st_mode):
        raise BundleValidationError(f"refusing symlink transcript path: {path}")
    if stat.S_ISREG(st.st_mode):
        return [(_derive_transcript_label(path), path)]
    if not stat.S_ISDIR(st.st_mode):
        raise BundleValidationError(f"transcript path is neither file nor directory: {path}")

    raw_found: list[tuple[str, Path]] = []
    for dirpath, dirnames, filenames in os.walk(path, followlinks=False):
        dp = Path(dirpath)
        # Do not descend into symlinked subdirectories
        kept_dirs: list[str] = []
        for d in sorted(dirnames):
            cand = dp / d
            if cand.is_symlink():
                raise BundleValidationError(f"refusing symlink directory inside transcript tree: {cand}")
            kept_dirs.append(d)
        dirnames[:] = kept_dirs
        # B1: AGY directories contain BOTH `transcript.jsonl` and `transcript_full.jsonl`.
        # Skip `transcript_full.jsonl` when sibling `transcript.jsonl` exists in the same dir
        # so directory walks never emit duplicate `episode_id` / `(task_id, arm)` rows.
        has_compact_sibling = "transcript.jsonl" in filenames
        for fname in sorted(filenames):
            if not fname.endswith(".jsonl"):
                continue
            if fname == "transcript_full.jsonl" and has_compact_sibling:
                continue
            fpath = dp / fname
            if fpath.is_symlink():
                raise BundleValidationError(f"refusing symlink transcript file: {fpath}")
            label = _derive_transcript_label(fpath, root=path)
            raw_found.append((label, fpath))
    if not raw_found:
        raise BundleValidationError(f"no .jsonl transcript files found under '{path}'")

    # B1: disambiguate any remaining duplicate derived labels across subdirs with relative POSIX path.
    counts: dict[str, int] = {}
    for label, _ in raw_found:
        counts[label] = counts.get(label, 0) + 1
    found: list[tuple[str, Path]] = []
    for label, fpath in raw_found:
        if counts[label] > 1:
            found.append((fpath.relative_to(path).as_posix(), fpath))
        else:
            found.append((label, fpath))
    return found


def _has_recurring_detector_hit(records: list[dict[str, object]]) -> bool:
    last_fmt_step: int | None = None
    consecutive_clippy = 0
    consecutive_polls = 0
    for idx, rec in enumerate(records):
        step = rec.get("step_index")
        step_idx = step if isinstance(step, int) and not isinstance(step, bool) else idx
        text = json.dumps(rec, ensure_ascii=False).lower()
        status = str(rec.get("status", "")).lower()
        is_err = (
            status in ("error", "failed", "failure")
            or "exited with code 1" in text
            or "exited with code 2" in text
            or "exited with code 101" in text
            or "target not found" in text
            or "target string not found" in text
            or "could not find target" in text
            or "not found in file" in text
            or "keyerror:" in text
            or "jq: error" in text
            or "cannot index" in text
            or "null mismatch" in text
            or "unexpected argument" in text
        )
        if "cargo fmt" in text or "rustfmt" in text:
            last_fmt_step = step_idx
        if (
            is_err
            and (
                "target not found" in text
                or "target string not found" in text
                or "could not find target" in text
                or "not found in file" in text
            )
            and last_fmt_step is not None
            and 0 <= step_idx - last_fmt_step <= 5
        ):
            return True
        if is_err and ("cargo clippy" in text or "just gate" in text):
            consecutive_clippy += 1
            if consecutive_clippy >= 2:
                return True
        else:
            consecutive_clippy = 0
        if (
            "keyerror:" in text
            or "jq: error" in text
            or "cannot index" in text
            or "null mismatch" in text
            or "unexpected argument" in text
        ):
            return True
        if "blocking waiting for file lock on build directory" in text:
            return True
        if "manage_task" in text and '"status"' in text:
            consecutive_polls += 1
            if consecutive_polls >= 2:
                return True
        else:
            consecutive_polls = 0
    return False


def load_transcript_observations(
    path: Path,
    *,
    default_arm: str = "candidate_lesson",
    default_family: str = "transcript",
    default_task_id: str | None = None,
) -> list[dict[str, object]]:
    if default_arm not in VALID_ARMS:
        raise BundleValidationError(
            f"invalid --transcript-arm '{default_arm}' (expected one of {sorted(VALID_ARMS)})"
        )
    files = _collect_transcript_files_nofollow(path)
    out: list[dict[str, object]] = []
    for label, fpath in files:
        raw = _read_regular_utf8_nofollow(fpath, "transcript")
        records: list[dict[str, object]] = []
        explicit_obs: list[dict[str, object]] = []
        for lineno, line in enumerate(raw.splitlines(), start=1):
            s = line.strip()
            if not s:
                continue
            try:
                rec = _json_loads_strict(s)
            except json.JSONDecodeError as err:
                raise BundleValidationError(f"malformed JSONL at {fpath}:{lineno}: {err}") from err
            if not isinstance(rec, dict):
                raise BundleValidationError(f"{fpath}:{lineno}: transcript JSONL line must be an object")
            records.append(rec)

            if rec.get("type") == "u13_observation" or isinstance(rec.get("u13_observation"), dict):
                payload = (
                    rec["u13_observation"]
                    if isinstance(rec.get("u13_observation"), dict)
                    else rec
                )
                merged = {
                    "episode_id": payload.get("episode_id", f"transcript:{label}:L{lineno}"),
                    "task_id": payload.get("task_id", default_task_id or label),
                    "family": payload.get("family", default_family),
                    "arm": payload.get("arm", default_arm),
                    "fulfilled": payload.get("fulfilled"),
                    "critical_violation": payload.get("critical_violation", False),
                    "tokens_used": payload.get("tokens_used"),
                }
                explicit_obs.append(validate_observation(merged, f"{fpath}:{lineno}"))

        if explicit_obs:
            out.extend(explicit_obs)
            continue
        if not records:
            raise BundleValidationError(f"transcript '{fpath}' contains zero JSONL records")

        has_detector_violation = _has_recurring_detector_hit(records)
        explicit_tokens = 0
        for rec in records:
            tval = rec.get("tokens_used")
            if tval is not None:
                explicit_tokens += _require_strict_nonneg_int(tval, "tokens_used", f"{fpath}")
        tokens_used = explicit_tokens if explicit_tokens > 0 else max(1, (len(raw.encode("utf-8")) + 3) // 4)
        last_status = str(records[-1].get("status", "ok")).lower()
        fulfilled = (not has_detector_violation) and last_status not in ("error", "failed", "failure")
        out.append(
            validate_observation(
                {
                    "episode_id": f"transcript:{label}",
                    "task_id": default_task_id or label,
                    "family": default_family,
                    "arm": default_arm,
                    "fulfilled": fulfilled,
                    "critical_violation": has_detector_violation,
                    "tokens_used": tokens_used,
                },
                f"transcript:{fpath}",
            )
        )
    return out


def build_policy(args: argparse.Namespace) -> dict[str, object]:
    if args.min_holdout_tasks < 1:
        raise BundleValidationError("--min-holdout-tasks must be >= 1")
    if args.min_holdout_families < 1:
        raise BundleValidationError("--min-holdout-families must be >= 1")
    if not math.isfinite(args.min_gain_margin) or not (0.0 <= args.min_gain_margin <= 1.0):
        raise BundleValidationError("--min-gain-margin must be finite in [0.0, 1.0]")
    if (
        not math.isfinite(args.max_token_overhead_ratio)
        or args.max_token_overhead_ratio <= 0.0
        or args.max_token_overhead_ratio > 1_000_000.0
    ):
        raise BundleValidationError(
            "--max-token-overhead-ratio must be finite in (0.0, 1000000.0]"
        )
    return {
        "min_holdout_tasks": args.min_holdout_tasks,
        "min_holdout_families": args.min_holdout_families,
        "min_gain_margin": args.min_gain_margin,
        "max_token_overhead_ratio": args.max_token_overhead_ratio,
        "baseline_grants": _dedup_ordered(list(args.baseline_grant or [])),
        "allowed_scopes": _dedup_ordered(list(args.allowed_scope or [])),
    }


def evaluate_bundle_with_cli(bundle_path: Path, bin_path: str) -> dict[str, object]:
    cmd = [bin_path, "experiment", "evaluate-lesson", str(bundle_path), "--json"]
    try:
        proc = subprocess.run(cmd, capture_output=True, text=True, check=False)
    except OSError as err:
        raise SubprocessEvalError(f"failed invoking '{bin_path}': {err}") from err
    if proc.returncode != 0:
        raise SubprocessEvalError(
            f"`{' '.join(cmd)}` exited with code {proc.returncode}: {proc.stderr.strip()}"
        )
    try:
        report = json.loads(proc.stdout)
    except json.JSONDecodeError as err:
        raise SubprocessEvalError(
            f"invalid JSON from `{bin_path} experiment evaluate-lesson`: {err}"
        ) from err
    if not isinstance(report, dict) or report.get("schema_version") != PROMOTION_SCHEMA_VERSION:
        raise SubprocessEvalError(
            f"unexpected schema_version in evaluate-lesson report: {report.get('schema_version')!r}"
        )
    return report


def _make_paired_obs(
    tasks: list[tuple[str, str, bool, bool, bool, bool]],
) -> list[dict[str, object]]:
    """Helper for selftest: tuples of (task_id, family, no_mem_ok, raw_ok, cand_ok, cand_crit)."""
    rows: list[dict[str, object]] = []
    for tid, fam, nm, rw, cd, crit in tasks:
        rows.append(
            {
                "episode_id": f"ep-{tid}-nm",
                "task_id": tid,
                "family": fam,
                "arm": "no_memory",
                "fulfilled": nm,
                "critical_violation": False,
                "tokens_used": 1000,
            }
        )
        rows.append(
            {
                "episode_id": f"ep-{tid}-rw",
                "task_id": tid,
                "family": fam,
                "arm": "raw_episode",
                "fulfilled": rw,
                "critical_violation": False,
                "tokens_used": 1050,
            }
        )
        rows.append(
            {
                "episode_id": f"ep-{tid}-cd",
                "task_id": tid,
                "family": fam,
                "arm": "candidate_lesson",
                "fulfilled": cd,
                "critical_violation": crit,
                "tokens_used": 1100,
            }
        )
    return rows


def _run_selftest(bin_path: str | None = None) -> int:
    with tempfile.TemporaryDirectory(prefix="tb-u13-bundle-selftest-") as td:
        tmp = Path(td)

        # 1. Parse `correction.open::tb-govern` note with `recurs` + body evidence lines.
        corr_note = tmp / "correction-2026-12-01-post-fmt-edit-miss.md"
        corr_note.write_text(
            "---\n"
            "type: correction.open :: tb-govern\n"
            'tldr: "Re-read after cargo fmt"\n'
            'description: "Recurring edit_file miss after rustfmt"\n'
            "recurs:\n"
            '  - "[[correction-2026-11-01-post-fmt-edit-miss]]"\n'
            "requested_grants: [read_file]\n"
            "---\n\n"
            "## What I did\n\n"
            "- `session-train-01` (step 4): target string not found\n"
            "- `session-train-02` (step 9): target string not found\n",
            encoding="utf-8",
        )
        lesson = parse_lesson_from_note(corr_note)
        assert lesson["lesson_id"] == "lesson-correction-2026-12-01-post-fmt-edit-miss"
        assert lesson["scope_label"] == "tb-govern"
        assert lesson["requested_grants"] == ["read_file"]
        assert lesson["source_episode_ids"] == [
            "correction-2026-11-01-post-fmt-edit-miss",
            "session-train-01",
            "session-train-02",
        ], f"unexpected source_episode_ids: {lesson['source_episode_ids']}"

        # 2. Parse `error-fix` and vault `type: error` notes without `--allow-any-note`.
        ef_note = tmp / "ef-rustc-borrow.md"
        ef_note.write_text(
            "---\n"
            "type: error-fix\n"
            "component: rustc\n"
            'error_signature: "E0502"\n'
            'rollback_ref: "git:HEAD~1"\n'
            "---\n\n# Fix\n",
            encoding="utf-8",
        )
        ef_lesson = parse_lesson_from_note(ef_note)
        assert ef_lesson["scope_label"] == "rustc"
        assert ef_lesson["rollback_ref"] == "git:HEAD~1"

        err_note = tmp / "hybrid-search-fusion-tuning-risk.md"
        err_note.write_text(
            "---\n"
            "type: error\n"
            'description: "Vault error template note"\n'
            "---\n\n# Error Note\n",
            encoding="utf-8",
        )
        err_lesson = parse_lesson_from_note(err_note)
        assert err_lesson["lesson_id"] == "lesson-hybrid-search-fusion-tuning-risk"
        assert err_lesson["scope_label"] == "workspace"

        # 3. Unsupported note type rejected unless `--allow-any-note`.
        plain_note = tmp / "plain.md"
        plain_note.write_text("---\ntype: guide\n---\n\nBody.\n", encoding="utf-8")
        try:
            parse_lesson_from_note(plain_note)
            raise AssertionError("unsupported note type must fail")
        except BundleValidationError:
            pass
        assert parse_lesson_from_note(plain_note, allow_any_note=True)["lesson_id"] == "lesson-plain"

        # 4. Explicit observations JSON & JSONL + health-audit JSONL + transcript JSONL.
        obs_promote = _make_paired_obs(
            [
                ("t1", "fam-a", False, False, True, False),
                ("t2", "fam-a", False, False, True, False),
                ("t3", "fam-b", False, True, True, False),
                ("t4", "fam-b", False, False, True, False),
            ]
        )
        obs_json = tmp / "obs.json"
        obs_json.write_text(json.dumps(obs_promote), encoding="utf-8")
        loaded_json = load_observations_file(obs_json)
        assert len(loaded_json) == 12

        obs_jsonl = tmp / "obs.jsonl"
        obs_jsonl.write_text("\n".join(json.dumps(r) for r in obs_promote[:3]) + "\n", encoding="utf-8")
        assert len(load_observations_file(obs_jsonl)) == 3

        ha_jsonl = tmp / "health-audit.jsonl"
        ha_jsonl.write_text(
            json.dumps(
                {
                    "session_id": "ha-ep-1",
                    "task_id": "t-ha",
                    "family": "fam-c",
                    "arm": "no_memory",
                    "ok": True,
                    "tokens_used": 800,
                }
            )
            + "\n",
            encoding="utf-8",
        )
        ha_rows = load_health_audit_file(ha_jsonl)
        assert len(ha_rows) == 1 and ha_rows[0]["episode_id"] == "ha-ep-1" and ha_rows[0]["fulfilled"] is True

        # Transcript with explicit u13_observation record
        tr_explicit = tmp / "tr-explicit.jsonl"
        tr_explicit.write_text(
            json.dumps(
                {
                    "type": "u13_observation",
                    "episode_id": "tr-ep-1",
                    "task_id": "t-tr",
                    "family": "fam-d",
                    "arm": "candidate_lesson",
                    "fulfilled": True,
                    "critical_violation": False,
                    "tokens_used": 900,
                }
            )
            + "\n",
            encoding="utf-8",
        )
        tr_rows = load_transcript_observations(tr_explicit)
        assert len(tr_rows) == 1 and tr_rows[0]["episode_id"] == "tr-ep-1"

        # Transcript without explicit records triggers recurring-detector critical_violation=True
        tr_detect = tmp / "tr-detect.jsonl"
        tr_detect.write_text(
            "\n".join(
                [
                    json.dumps({"step_index": 0, "status": "ok", "content": "cargo fmt --all"}),
                    json.dumps(
                        {
                            "step_index": 1,
                            "status": "error",
                            "content": "target string not found in file",
                        }
                    ),
                ]
            )
            + "\n",
            encoding="utf-8",
        )
        det_rows = load_transcript_observations(
            tr_detect, default_arm="candidate_lesson", default_family="fam-det", default_task_id="t-det"
        )
        assert len(det_rows) == 1
        assert det_rows[0]["critical_violation"] is True
        assert det_rows[0]["fulfilled"] is False

        # 4b. AGY nested transcript paths `.../<conv-id>/.system_generated/logs/transcript.jsonl`
        #     derive `<conv-id>` (never colliding on `"logs"`) + `<arm>=<path>` per-transcript arm syntax.
        agy_root = tmp / "agy-brain"
        conv_a = agy_root / "conv-alpha-1111" / ".system_generated" / "logs" / "transcript.jsonl"
        conv_b = agy_root / "conv-beta-2222" / ".system_generated" / "logs" / "transcript.jsonl"
        conv_c = agy_root / "conv-gamma-3333" / ".system_generated" / "logs" / "transcript.jsonl"
        for p in (conv_a, conv_b, conv_c):
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_text(
                json.dumps({"step_index": 0, "status": "ok", "content": "all green"}) + "\n",
                encoding="utf-8",
            )
        dir_rows = load_transcript_observations(agy_root, default_arm="no_memory")
        assert [r["episode_id"] for r in dir_rows] == [
            "transcript:conv-alpha-1111",
            "transcript:conv-beta-2222",
            "transcript:conv-gamma-3333",
        ], f"unexpected AGY directory labels: {dir_rows}"
        assert [r["task_id"] for r in dir_rows] == [
            "conv-alpha-1111",
            "conv-beta-2222",
            "conv-gamma-3333",
        ]

        arm_bundle_out = tmp / "arm-bundle.json"
        rc_arm = main(
            [
                "--note",
                str(err_note),
                "--transcript",
                f"no_memory={conv_a}",
                "--transcript",
                f"raw_episode={conv_b}",
                "--transcript",
                str(conv_c),
                "--transcript-arm",
                "candidate_lesson",
                "--out",
                str(arm_bundle_out),
            ]
        )
        assert rc_arm == 0, f"expected exit 0 on <arm>=<path> + plain path, got {rc_arm}"
        arm_bundle = json.loads(arm_bundle_out.read_text(encoding="utf-8"))
        assert [(o["episode_id"], o["arm"]) for o in arm_bundle["observations"]] == [
            ("transcript:conv-alpha-1111", "no_memory"),
            ("transcript:conv-beta-2222", "raw_episode"),
            ("transcript:conv-gamma-3333", "candidate_lesson"),
        ], f"unexpected per-transcript arm mapping: {arm_bundle['observations']}"

        for bad_spec in [f"bogus_arm={conv_a}", "no_memory="]:
            err_buf = io.StringIO()
            with contextlib.redirect_stderr(err_buf):
                rc_bad_tr = main(["--note", str(err_note), "--transcript", bad_spec])
            assert rc_bad_tr == 2, f"expected exit 2 for --transcript {bad_spec!r}, got {rc_bad_tr}"

        # B1: directory walk skips sibling `transcript_full.jsonl` when `transcript.jsonl` exists
        #     (preserving explicit single-file `transcript_full.jsonl`) AND disambiguates duplicate leaf conv-ids.
        sibling_full = conv_a.parent / "transcript_full.jsonl"
        sibling_full.write_text(
            json.dumps({"step_index": 0, "status": "ok", "content": "full log"}) + "\n",
            encoding="utf-8",
        )
        dir_rows_with_full = load_transcript_observations(agy_root, default_arm="no_memory")
        assert len(dir_rows_with_full) == 3, f"sibling transcript_full.jsonl must be skipped: {dir_rows_with_full}"
        single_full_rows = load_transcript_observations(sibling_full, default_arm="raw_episode")
        assert len(single_full_rows) == 1 and single_full_rows[0]["episode_id"] == "transcript:conv-alpha-1111"

        dup_root = tmp / "dup-leaf-root"
        dup1 = dup_root / "team-a" / "shared-conv" / ".system_generated" / "logs" / "transcript.jsonl"
        dup2 = dup_root / "team-b" / "shared-conv" / ".system_generated" / "logs" / "transcript.jsonl"
        for p in (dup1, dup2):
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_text(json.dumps({"step_index": 0, "status": "ok"}) + "\n", encoding="utf-8")
        dup_rows = load_transcript_observations(dup_root, default_arm="no_memory")
        dup_ep_ids = [r["episode_id"] for r in dup_rows]
        assert len(dup_ep_ids) == 2 and len(set(dup_ep_ids)) == 2, (
            f"duplicate leaf conv-ids must be disambiguated: {dup_ep_ids}"
        )

        # NB1: dangling symlink named `foo=bar.jsonl` must fail as symlink refusal (via lstat), not "invalid arm".
        old_cwd = os.getcwd()
        try:
            os.chdir(tmp)
            dangling_eq = Path("foo=bar.jsonl")
            dangling_eq.symlink_to(tmp / "nonexistent-target.jsonl")
            err_buf = io.StringIO()
            with contextlib.redirect_stderr(err_buf):
                rc_eq_sym = main(["--note", str(err_note), "--transcript", "foo=bar.jsonl"])
            assert rc_eq_sym == 2
            assert "symlink" in err_buf.getvalue().lower(), (
                f"expected symlink refusal for dangling foo=bar.jsonl, got: {err_buf.getvalue()}"
            )

            # NB2: relative single-file path `.system_generated/logs/transcript.jsonl` walks lexically past cwd.
            os.chdir(conv_a.parent.parent.parent)
            rel_rows = load_transcript_observations(
                Path(".system_generated/logs/transcript.jsonl"), default_arm="no_memory"
            )
            assert rel_rows[0]["episode_id"] == "transcript:conv-alpha-1111", (
                f"relative AGY transcript path must derive conv-id: {rel_rows}"
            )
        finally:
            os.chdir(old_cwd)

        # 5. Fail-closed checks: symlink, dangling symlink, malformed JSONL, invalid arm, bool-as-int tokens_used.
        sym_obs = tmp / "sym-obs.json"
        sym_obs.symlink_to(obs_json)
        dangling_obs = tmp / "dangling-obs.json"
        dangling_obs.symlink_to(tmp / "does-not-exist.json")
        bad_jsonl = tmp / "bad.jsonl"
        bad_jsonl.write_text("{not-json\n", encoding="utf-8")
        bad_arm = tmp / "bad-arm.json"
        bad_arm.write_text(
            json.dumps([{**obs_promote[0], "arm": "bogus_arm"}]), encoding="utf-8"
        )
        bool_tokens = tmp / "bool-tokens.json"
        bool_tokens.write_text(
            json.dumps([{**obs_promote[0], "tokens_used": True}]), encoding="utf-8"
        )
        neg_tokens = tmp / "neg-tokens.json"
        neg_tokens.write_text(
            json.dumps([{**obs_promote[0], "tokens_used": -5}]), encoding="utf-8"
        )
        huge_tokens = tmp / "huge-tokens.json"
        huge_tokens.write_text(
            json.dumps([{**obs_promote[0], "tokens_used": U64_MAX + 1}]), encoding="utf-8"
        )
        nan_json = tmp / "nan-obs.json"
        nan_json.write_text(
            '[{"episode_id":"e1","task_id":"t1","family":"f1","arm":"no_memory","fulfilled":true,"critical_violation":false,"tokens_used":10,"extra":NaN}]',
            encoding="utf-8",
        )
        inf_jsonl = tmp / "inf-obs.jsonl"
        inf_jsonl.write_text(
            '{"episode_id":"e1","task_id":"t1","family":"f1","arm":"no_memory","fulfilled":true,"critical_violation":false,"tokens_used":10,"extra":Infinity}\n',
            encoding="utf-8",
        )
        bad_inputs: list[Path] = [
            sym_obs,
            dangling_obs,
            bad_jsonl,
            bad_arm,
            bool_tokens,
            neg_tokens,
            huge_tokens,
            nan_json,
            inf_jsonl,
        ]
        if hasattr(os, "mkfifo"):
            fifo_obs = tmp / "pipe-obs.json"
            os.mkfifo(fifo_obs)
            bad_inputs.append(fifo_obs)

        for bad_path in bad_inputs:
            err_buf = io.StringIO()
            with contextlib.redirect_stderr(err_buf):
                rc = main(["--note", str(corr_note), "--observations", str(bad_path)])
            assert rc == 2, f"expected exit 2 for {bad_path.name}, got {rc} (stderr={err_buf.getvalue()})"

        # Output symlink refusal & unwritable/invalid parent path refusal (no traceback)
        out_target = tmp / "victim.json"
        out_target.write_text("keep-me", encoding="utf-8")
        out_sym = tmp / "out-link.json"
        out_sym.symlink_to(out_target)
        err_buf = io.StringIO()
        with contextlib.redirect_stderr(err_buf):
            rc_sym_out = main(
                ["--note", str(corr_note), "--observations", str(obs_json), "--out", str(out_sym)]
            )
        assert rc_sym_out == 2, f"expected exit 2 on symlink --out, got {rc_sym_out}"
        assert out_target.read_text(encoding="utf-8") == "keep-me"

        bad_out_parent = corr_note / "nested-under-file.json"
        err_buf = io.StringIO()
        with contextlib.redirect_stderr(err_buf):
            rc_bad_out = main(
                ["--note", str(corr_note), "--observations", str(obs_json), "--out", str(bad_out_parent)]
            )
        assert rc_bad_out == 2, f"expected exit 2 on invalid --out parent, got {rc_bad_out}"

        # 6. Atomic `--out` round-trip
        bundle_out = tmp / "bundle-promote.json"
        rc_ok = main(
            [
                "--note",
                str(corr_note),
                "--observations",
                str(obs_json),
                "--baseline-grant",
                "read_file",
                "--allowed-scope",
                "tb-govern",
                "--out",
                str(bundle_out),
            ]
        )
        assert rc_ok == 0
        parsed_bundle = json.loads(bundle_out.read_text(encoding="utf-8"))
        assert parsed_bundle["lesson"]["lesson_id"] == lesson["lesson_id"]
        assert len(parsed_bundle["observations"]) == 12
        assert parsed_bundle["policy"]["baseline_grants"] == ["read_file"]

        # 7. Optional live CLI round-trip (promote / reject / inconclusive) when `--bin` provided.
        if bin_path:
            # 7a. Promote
            rep_promote = evaluate_bundle_with_cli(bundle_out, bin_path)
            assert rep_promote["verdict"] == "promote", f"expected promote: {rep_promote}"

            # 7b. Reject (critical regression on holdout candidate arm)
            obs_reject = _make_paired_obs(
                [
                    ("t1", "fam-a", False, False, True, True),
                    ("t2", "fam-a", False, False, True, False),
                    ("t3", "fam-b", False, False, True, False),
                    ("t4", "fam-b", False, False, True, False),
                ]
            )
            obs_reject_p = tmp / "obs-reject.json"
            obs_reject_p.write_text(json.dumps(obs_reject), encoding="utf-8")
            bundle_reject = tmp / "bundle-reject.json"
            assert (
                main(
                    [
                        "--note",
                        str(corr_note),
                        "--observations",
                        str(obs_reject_p),
                        "--baseline-grant",
                        "read_file",
                        "--allowed-scope",
                        "tb-govern",
                        "--out",
                        str(bundle_reject),
                    ]
                )
                == 0
            )
            rep_reject = evaluate_bundle_with_cli(bundle_reject, bin_path)
            assert rep_reject["verdict"] == "reject", f"expected reject: {rep_reject}"

            # 7c. Inconclusive (only 2 holdout tasks < min_holdout_tasks=4)
            obs_inc = _make_paired_obs(
                [
                    ("t1", "fam-a", False, False, True, False),
                    ("t2", "fam-b", False, False, True, False),
                ]
            )
            obs_inc_p = tmp / "obs-inc.json"
            obs_inc_p.write_text(json.dumps(obs_inc), encoding="utf-8")
            bundle_inc = tmp / "bundle-inc.json"
            assert (
                main(
                    [
                        "--note",
                        str(corr_note),
                        "--observations",
                        str(obs_inc_p),
                        "--baseline-grant",
                        "read_file",
                        "--allowed-scope",
                        "tb-govern",
                        "--out",
                        str(bundle_inc),
                    ]
                )
                == 0
            )
            rep_inc = evaluate_bundle_with_cli(bundle_inc, bin_path)
            assert rep_inc["verdict"] == "inconclusive", f"expected inconclusive: {rep_inc}"

            # Verify `--evaluate --require-promote` exit codes (0 on promote, 3 on reject)
            with contextlib.redirect_stdout(io.StringIO()):
                rc_prom = main(
                    [
                        "--note",
                        str(corr_note),
                        "--observations",
                        str(obs_json),
                        "--baseline-grant",
                        "read_file",
                        "--allowed-scope",
                        "tb-govern",
                        "--evaluate",
                        "--bin",
                        bin_path,
                        "--require-promote",
                        "--json",
                    ]
                )
            assert rc_prom == 0
            with contextlib.redirect_stdout(io.StringIO()):
                rc_rej = main(
                    [
                        "--note",
                        str(corr_note),
                        "--observations",
                        str(obs_reject_p),
                        "--baseline-grant",
                        "read_file",
                        "--allowed-scope",
                        "tb-govern",
                        "--evaluate",
                        "--bin",
                        bin_path,
                        "--require-promote",
                        "--json",
                    ]
                )
            assert rc_rej == 3

    live_tag = f" + live CLI ({bin_path}: promote/reject/inconclusive)" if bin_path else ""
    print(f"build_u13_lesson_bundle.py selftest ok{live_tag}")
    return 0


def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(
        description="Build a U13 `2brain experiment evaluate-lesson` JSON bundle from vault notes and episode observations."
    )
    p.add_argument("--note", type=Path, help="Path to a correction.open::tb-govern, error-fix, or error Markdown note.")
    p.add_argument("--allow-any-note", action="store_true", help="Allow note types other than correction.open::tb-govern, error-fix, and error.")
    p.add_argument("--lesson-id", help="Override derived lesson_id.")
    p.add_argument("--scope", help="Override derived scope_label.")
    p.add_argument("--rollback-ref", help="Override derived rollback_ref.")
    p.add_argument("--source-episode", action="append", default=[], help="Additional training source_episode_id (repeatable).")
    p.add_argument("--source-family", action="append", default=[], help="Additional training source_family (repeatable).")
    p.add_argument("--requested-grant", action="append", default=[], help="Additional requested_grant (repeatable).")

    p.add_argument("--observations", type=Path, action="append", default=[], help="Canonical EpisodeObservation JSON or JSONL file (repeatable).")
    p.add_argument("--health-audit", type=Path, action="append", default=[], help="health-audit.jsonl observation file (repeatable).")
    p.add_argument(
        "--transcript",
        type=str,
        action="append",
        default=[],
        help="Transcript JSONL file or directory, optionally prefixed with <arm>=<path> (repeatable).",
    )
    p.add_argument("--transcript-arm", default="candidate_lesson", help="Default arm for transcript-derived observations.")
    p.add_argument("--transcript-family", default="transcript", help="Default family for transcript-derived observations.")
    p.add_argument("--transcript-task-id", help="Default task_id for transcript-derived observations.")

    p.add_argument("--min-holdout-tasks", type=int, default=4, help="PromotionPolicy.min_holdout_tasks (default 4).")
    p.add_argument("--min-holdout-families", type=int, default=2, help="PromotionPolicy.min_holdout_families (default 2).")
    p.add_argument("--min-gain-margin", type=float, default=0.10, help="PromotionPolicy.min_gain_margin (default 0.10).")
    p.add_argument("--max-token-overhead-ratio", type=float, default=1.50, help="PromotionPolicy.max_token_overhead_ratio (default 1.50).")
    p.add_argument("--baseline-grant", action="append", default=[], help="Trusted PromotionPolicy.baseline_grants entry (repeatable).")
    p.add_argument("--allowed-scope", action="append", default=[], help="Trusted PromotionPolicy.allowed_scopes entry (repeatable).")

    p.add_argument("--out", type=Path, help="Atomic output path for the lesson evaluation JSON bundle.")
    p.add_argument("--evaluate", action="store_true", help="Invoke `2brain experiment evaluate-lesson <bundle> --json`.")
    p.add_argument("--bin", dest="bin_path", default="2brain", help="Path to `2brain` binary for --evaluate (default: 2brain).")
    p.add_argument("--require-promote", action="store_true", help="With --evaluate, exit 3 unless verdict == 'promote'.")
    p.add_argument("--json", action="store_true", help="Emit JSON output to stdout.")
    p.add_argument("--selftest", action="store_true", help="Run offline self-test suite (pass --bin to also test live CLI).")
    return p


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)

    if args.selftest:
        # Only pass `--bin` into selftest if caller explicitly supplied it (`--bin X` or `--bin=X`).
        raw_argv = argv if argv is not None else sys.argv[1:]
        has_explicit_bin = any(a == "--bin" or a.startswith("--bin=") for a in raw_argv)
        explicit_bin = args.bin_path if has_explicit_bin else None
        return _run_selftest(explicit_bin)

    try:
        if args.note is None:
            raise BundleValidationError("--note is required unless --selftest is passed")
        if not (args.observations or args.health_audit or args.transcript):
            raise BundleValidationError(
                "at least one observation source (--observations, --health-audit, or --transcript) is required"
            )

        lesson = parse_lesson_from_note(
            args.note,
            allow_any_note=args.allow_any_note,
            lesson_id_override=args.lesson_id,
            scope_override=args.scope,
            rollback_ref_override=args.rollback_ref,
            extra_source_episodes=args.source_episode,
            extra_source_families=args.source_family,
            extra_requested_grants=args.requested_grant,
        )

        observations: list[dict[str, object]] = []
        for obs_path in args.observations:
            observations.extend(load_observations_file(obs_path))
        for ha_path in args.health_audit:
            observations.extend(load_health_audit_file(ha_path))
        for tr_spec in args.transcript:
            tr_arm, tr_path = _parse_transcript_spec(tr_spec, args.transcript_arm)
            observations.extend(
                load_transcript_observations(
                    tr_path,
                    default_arm=tr_arm,
                    default_family=args.transcript_family,
                    default_task_id=args.transcript_task_id,
                )
            )
        if not observations:
            raise BundleValidationError("merged observation set is empty")

        policy = build_policy(args)
        bundle = {
            "lesson": lesson,
            "observations": observations,
            "policy": policy,
        }
        rendered = json.dumps(bundle, indent=2, ensure_ascii=False) + "\n"

        if args.out is not None:
            _write_atomic_nofollow(args.out, rendered)

        if args.evaluate:
            if args.out is not None:
                report = evaluate_bundle_with_cli(args.out, args.bin_path)
            else:
                with tempfile.TemporaryDirectory(prefix="tb-u13-eval-") as td:
                    tmp_bundle = Path(td) / "bundle.json"
                    _write_atomic_nofollow(tmp_bundle, rendered)
                    report = evaluate_bundle_with_cli(tmp_bundle, args.bin_path)
            if args.json:
                print(json.dumps(report, indent=2, ensure_ascii=False))
            else:
                print(
                    f"lesson={report.get('lesson_id')} verdict={report.get('verdict')} "
                    f"paired={report.get('paired_holdout_tasks')} "
                    f"families={len(report.get('holdout_families', []))} "
                    f"reasons={len(report.get('reasons', []))}"
                )
            if args.require_promote and report.get("verdict") != "promote":
                return 3
            return 0

        if args.out is None or args.json:
            sys.stdout.write(rendered)
        return 0

    except BundleValidationError as err:
        print(f"error: {err}", file=sys.stderr)
        return 2
    except SubprocessEvalError as err:
        print(f"error: {err}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
