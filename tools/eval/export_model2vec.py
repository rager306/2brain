#!/usr/bin/env python3
"""Export a Model2Vec static embedding model (safetensors + tokenizer.json) into
`2brain` `.tbvec` (`TBVEC\\x00\\x01`, default) or legacy JSON `--model-vectors` format.

Zero heavy ML dependencies: reads safetensors and tokenizer.json using Python stdlib only.
"""
from __future__ import annotations

import argparse
import json
import math
from pathlib import Path
import struct
import sys
import tempfile


MAX_HEADER_BYTES = 64 * 1024 * 1024
MAX_EMBEDDING_DIM = 1024
MAX_TOKEN_BYTES = 256
SUPPORTED_SCRIPTS = {"latin", "cyrillic"}
TBVEC_MAGIC_V1 = b"TBVEC\x00\x01"
TBVEC_FLAG_USE_CHAR_NGRAM_FALLBACK = 0x01
F16_MAX_FINITE = 65504.0


def load_safetensors_embeddings(path: Path) -> tuple[list[int], str, bytes]:
    file_size = path.stat().st_size
    if file_size < 8:
        raise RuntimeError(f"truncated safetensors file {path} ({file_size} bytes)")
    with path.open("rb") as fh:
        len_bytes = fh.read(8)
        if len(len_bytes) != 8:
            raise RuntimeError(f"failed to read 8-byte safetensors header length from {path}")
        header_len = struct.unpack("<Q", len_bytes)[0]
        if header_len == 0 or header_len > min(MAX_HEADER_BYTES, file_size - 8):
            raise RuntimeError(f"invalid safetensors header length {header_len} in {path}")
        header_raw = fh.read(header_len)
        if len(header_raw) != header_len:
            raise RuntimeError(f"truncated safetensors header in {path}")
        header = json.loads(header_raw.decode("utf-8"))
        info = header.get("embeddings")
        if not isinstance(info, dict):
            raise RuntimeError(f"'embeddings' tensor not found in {path}")
        dtype = str(info.get("dtype", ""))
        elem_size = {"F32": 4, "F16": 2}.get(dtype)
        if elem_size is None:
            raise RuntimeError(f"unsupported safetensors dtype '{dtype}' (expected F32 or F16)")
        shape = [int(x) for x in info.get("shape", [])]
        if len(shape) != 2 or shape[0] <= 0 or shape[1] <= 0:
            raise RuntimeError(f"invalid 2D embeddings shape={shape} in {path}")
        offsets = info.get("data_offsets")
        if not isinstance(offsets, list) or len(offsets) != 2:
            raise RuntimeError(f"invalid data_offsets in {path}")
        start, end = int(offsets[0]), int(offsets[1])
        data_region_len = file_size - 8 - header_len
        expected_bytes = shape[0] * shape[1] * elem_size
        if start < 0 or end < start or end > data_region_len or (end - start) < expected_bytes:
            raise RuntimeError(
                f"invalid embeddings data_offsets [{start}, {end}] for shape={shape} dtype={dtype}"
            )
        fh.seek(8 + header_len + start)
        raw = fh.read(end - start)
        if len(raw) < expected_bytes:
            raise RuntimeError(f"truncated embeddings tensor bytes ({len(raw)} < {expected_bytes})")
    return shape, dtype, raw


def load_vocab(tokenizer_path: Path) -> list[tuple[str, int]]:
    tok = json.loads(tokenizer_path.read_text(encoding="utf-8"))
    vocab = tok.get("model", {}).get("vocab")
    pairs: list[tuple[str, int]] = []
    if isinstance(vocab, dict):
        for token, idx in vocab.items():
            pairs.append((str(token), int(idx)))
    elif isinstance(vocab, list):
        for idx, entry in enumerate(vocab):
            if isinstance(entry, list) and entry:
                pairs.append((str(entry[0]), idx))
            elif isinstance(entry, str):
                pairs.append((entry, idx))
    else:
        raise RuntimeError(f"unsupported tokenizer.json vocab structure in {tokenizer_path}")
    pairs.sort(key=lambda p: p[1])
    return pairs


def normalize_token(raw: str) -> str | None:
    if not raw or (raw.startswith("[") and raw.endswith("]")) or (raw.startswith("<") and raw.endswith(">")):
        return None
    if raw.startswith("##"):
        # WordPiece continuation subwords do not match standalone whitespace/unicode tokens in tb-syntax.
        return None
    cleaned = raw.lstrip("\u2581").strip().lower()
    if len(cleaned) < 2:
        return None
    if len(cleaned.encode("utf-8")) > MAX_TOKEN_BYTES:
        return None
    if not any(ch.isalnum() for ch in cleaned):
        return None
    return cleaned


def matches_scripts(token: str, allowed_scripts: set[str]) -> bool:
    if not allowed_scripts:
        return True
    has_letter = False
    for ch in token:
        if not ch.isalpha():
            continue
        has_letter = True
        cp = ord(ch)
        is_latin = (0x0041 <= cp <= 0x024F) or (0x1E00 <= cp <= 0x1EFF)
        is_cyrillic = 0x0400 <= cp <= 0x052F
        if is_latin and "latin" in allowed_scripts:
            continue
        if is_cyrillic and "cyrillic" in allowed_scripts:
            continue
        return False
    return has_letter


def unpack_row(raw: bytes, row_idx: int, dim: int, dtype: str, out_dim: int) -> list[float]:
    if dtype == "F32":
        stride = dim * 4
        off = row_idx * stride
        vals = list(struct.unpack_from(f"<{out_dim}f", raw, off))
    elif dtype == "F16":
        stride = dim * 2
        off = row_idx * stride
        vals = list(struct.unpack_from(f"<{out_dim}e", raw, off))
    else:
        raise RuntimeError(f"unsupported safetensors dtype '{dtype}' (expected F32 or F16)")
    if not all(math.isfinite(v) for v in vals):
        return []
    norm = math.sqrt(sum(v * v for v in vals))
    if not math.isfinite(norm) or norm <= 1e-12:
        return []
    inv = 1.0 / norm
    return [v * inv for v in vals]


def clamp_f16_finite(v: float) -> float:
    if not math.isfinite(v):
        raise ValueError(f"non-finite embedding value: {v!r}")
    if v > F16_MAX_FINITE:
        return F16_MAX_FINITE
    if v < -F16_MAX_FINITE:
        return -F16_MAX_FINITE
    return v


def estimated_ram_bytes(vocab_count: int, out_dim: int) -> int:
    return vocab_count * (out_dim * 2 + 48)


def write_tbvec_binary(
    out_path: Path,
    out_dim: int,
    use_char_ngram_fallback: bool,
    vectors: dict[str, list[float]],
) -> None:
    if out_dim <= 0 or out_dim > MAX_EMBEDDING_DIM:
        raise ValueError(f"invalid out_dim {out_dim}")
    if not vectors:
        raise ValueError("cannot write empty TBVEC vocabulary")
    flags = TBVEC_FLAG_USE_CHAR_NGRAM_FALLBACK if use_char_ngram_fallback else 0
    header = struct.pack("<7sBHIH", TBVEC_MAGIC_V1, flags, out_dim, len(vectors), 0)
    vec_fmt = f"<{out_dim}e"
    out_path.parent.mkdir(parents=True, exist_ok=True)
    with out_path.open("wb") as fh:
        fh.write(header)
        for tok in sorted(vectors.keys()):
            tok_bytes = tok.encode("utf-8")
            if not (1 <= len(tok_bytes) <= MAX_TOKEN_BYTES):
                raise ValueError(f"invalid token byte length for {tok!r}")
            clamped = [clamp_f16_finite(v) for v in vectors[tok]]
            fh.write(struct.pack("<H", len(tok_bytes)))
            fh.write(tok_bytes)
            fh.write(struct.pack(vec_fmt, *clamped))


def export_model(
    model_dir: Path,
    out_path: Path,
    *,
    fmt: str = "binary",
    max_tokens: int = 0,
    scripts: str = "",
    truncate_dim: int = 0,
    no_ngram_fallback: bool = False,
) -> dict[str, object]:
    if max_tokens < 0:
        raise ValueError("--max-tokens must be >= 0")
    if truncate_dim < 0:
        raise ValueError("--truncate-dim must be >= 0")
    if fmt not in ("binary", "json"):
        raise ValueError(f"unsupported --format '{fmt}' (expected binary or json)")

    allowed_scripts = {s.strip().lower() for s in scripts.split(",") if s.strip()}
    unknown_scripts = sorted(allowed_scripts - SUPPORTED_SCRIPTS)
    if unknown_scripts:
        raise ValueError(
            f"unsupported --scripts value(s): {', '.join(unknown_scripts)} "
            f"(supported: {', '.join(sorted(SUPPORTED_SCRIPTS))})"
        )

    shape, dtype, raw = load_safetensors_embeddings(model_dir / "model.safetensors")
    rows, dim = shape
    out_dim = truncate_dim if 0 < truncate_dim < dim else dim
    if out_dim > MAX_EMBEDDING_DIM:
        raise ValueError(
            f"exported dim {out_dim} exceeds MAX_EMBEDDING_DIM ({MAX_EMBEDDING_DIM}); pass --truncate-dim <= {MAX_EMBEDDING_DIM}"
        )
    vocab = load_vocab(model_dir / "tokenizer.json")

    vectors: dict[str, list[float]] = {}
    for token, idx in vocab:
        if idx < 0 or idx >= rows:
            continue
        norm_tok = normalize_token(token)
        if norm_tok is None or norm_tok in vectors:
            continue
        if not matches_scripts(norm_tok, allowed_scripts):
            continue
        vec = unpack_row(raw, idx, dim, dtype, out_dim)
        if not vec:
            continue
        vectors[norm_tok] = vec
        if max_tokens > 0 and len(vectors) >= max_tokens:
            break

    if not vectors:
        raise RuntimeError("no valid tokens exported after filtering")

    out_path.parent.mkdir(parents=True, exist_ok=True)
    use_fallback = not no_ngram_fallback
    if fmt == "binary":
        write_tbvec_binary(out_path, out_dim, use_fallback, vectors)
    else:
        payload = {
            "dim": out_dim,
            "use_char_ngram_fallback": use_fallback,
            "vectors": {k: [round(v, 6) for v in vec] for k, vec in vectors.items()},
        }
        out_path.write_text(json.dumps(payload, ensure_ascii=False, separators=(",", ":")), encoding="utf-8")

    est_bytes = estimated_ram_bytes(len(vectors), out_dim)
    return {
        "tokens": len(vectors),
        "out_dim": out_dim,
        "src_dim": dim,
        "dtype": dtype,
        "format": fmt,
        "scripts": sorted(allowed_scripts) or "all",
        "est_ram_bytes": est_bytes,
        "out": str(out_path),
    }


def _run_selftest() -> int:
    with tempfile.TemporaryDirectory(prefix="tbvec-export-selftest-") as td:
        tmp = Path(td)
        dim = 4
        rows = [
            [1.0, 0.0, 0.0, 0.0],
            [0.0, 3.0, 4.0, 0.0],
            [0.0, 0.0, 0.0, 0.0],  # zero-norm skipped
            [0.0, 0.0, 1.0, 0.0],
        ]
        tensor_bytes = b"".join(struct.pack(f"<{dim}f", *r) for r in rows)
        hdr_json = json.dumps(
            {
                "embeddings": {
                    "dtype": "F32",
                    "shape": [len(rows), dim],
                    "data_offsets": [0, len(tensor_bytes)],
                }
            }
        ).encode("utf-8")
        (tmp / "model.safetensors").write_bytes(
            struct.pack("<Q", len(hdr_json)) + hdr_json + tensor_bytes
        )
        (tmp / "tokenizer.json").write_text(
            json.dumps(
                {
                    "model": {
                        "vocab": {
                            "▁Alpha": 0,
                            "beta": 1,
                            "zero": 2,
                            "сеть": 3,
                            "[CLS]": 0,
                            "##sub": 1,
                        }
                    }
                }
            ),
            encoding="utf-8",
        )

        bin_out = tmp / "model.tbvec"
        json_out = tmp / "model.json"
        bin_info = export_model(tmp, bin_out, fmt="binary", scripts="latin,cyrillic")
        json_info = export_model(tmp, json_out, fmt="json", scripts="latin,cyrillic")

        assert bin_info["tokens"] == 3, bin_info
        assert json_info["tokens"] == 3, json_info
        assert bin_info["est_ram_bytes"] == 3 * (4 * 2 + 48), bin_info

        raw = bin_out.read_bytes()
        magic, flags, r_dim, r_vocab, reserved = struct.unpack_from("<7sBHIH", raw, 0)
        assert magic == TBVEC_MAGIC_V1, magic
        assert flags == TBVEC_FLAG_USE_CHAR_NGRAM_FALLBACK, flags
        assert r_dim == dim, r_dim
        assert r_vocab == 3, r_vocab
        assert reserved == 0, reserved

        off = 16
        decoded: dict[str, tuple[float, ...]] = {}
        for _ in range(r_vocab):
            (tlen,) = struct.unpack_from("<H", raw, off)
            off += 2
            tok = raw[off : off + tlen].decode("utf-8")
            off += tlen
            vec = struct.unpack_from(f"<{r_dim}e", raw, off)
            off += r_dim * 2
            assert all(math.isfinite(x) for x in vec), vec
            norm = math.sqrt(sum(x * x for x in vec))
            assert abs(norm - 1.0) < 0.01, (tok, norm)
            decoded[tok] = vec
        assert off == len(raw), f"trailing bytes: {off} != {len(raw)}"
        assert set(decoded.keys()) == {"alpha", "beta", "сеть"}, decoded
        assert abs(decoded["beta"][1] - 0.6) < 1e-2 and abs(decoded["beta"][2] - 0.8) < 1e-2

        loaded_json = json.loads(json_out.read_text(encoding="utf-8"))
        assert loaded_json["dim"] == dim
        assert set(loaded_json["vectors"].keys()) == {"alpha", "beta", "сеть"}

    print("export_model2vec.py selftest: OK (binary TBVEC v1 + legacy JSON + f16 RAM formula verified)")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Export Model2Vec safetensors to 2brain .tbvec (default) or legacy JSON --model-vectors"
    )
    parser.add_argument(
        "model_dir",
        type=Path,
        nargs="?",
        help="Directory containing model.safetensors and tokenizer.json",
    )
    parser.add_argument("--out", type=Path, help="Output file path (.tbvec or .json)")
    parser.add_argument(
        "--format",
        choices=("binary", "json"),
        default="binary",
        help="Output format: streaming binary TBVEC v1 (default) or legacy JSON",
    )
    parser.add_argument("--max-tokens", type=int, default=0, help="Optional cap on exported tokens (0 = all)")
    parser.add_argument(
        "--scripts",
        default="",
        help="Optional comma-separated script filter (e.g. 'latin,cyrillic') to prune unrelated scripts",
    )
    parser.add_argument(
        "--truncate-dim",
        type=int,
        default=0,
        help="Optional PCA prefix truncation dimension (0 = full model dim; re-normalized to unit L2)",
    )
    parser.add_argument("--no-ngram-fallback", action="store_true", help="Disable char-trigram OOV fallback")
    parser.add_argument("--selftest", action="store_true", help="Run built-in offline roundtrip self-test")
    args = parser.parse_args()

    if args.selftest:
        return _run_selftest()

    if args.model_dir is None or args.out is None:
        parser.error("model_dir and --out are required unless --selftest is passed")

    try:
        info = export_model(
            args.model_dir,
            args.out,
            fmt=args.format,
            max_tokens=args.max_tokens,
            scripts=args.scripts,
            truncate_dim=args.truncate_dim,
            no_ngram_fallback=args.no_ngram_fallback,
        )
    except ValueError as err:
        print(f"error: {err}", file=sys.stderr)
        return 2
    except Exception as err:
        print(f"error: {err}", file=sys.stderr)
        return 1

    est_mib = int(info["est_ram_bytes"]) / (1024 * 1024)
    print(
        f"exported {info['tokens']} tokens "
        f"(format={info['format']}, dim={info['out_dim']}/{info['src_dim']}, dtype={info['dtype']}, "
        f"scripts={info['scripts']}, est_ram={est_mib:.2f} MiB) -> {info['out']}"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
