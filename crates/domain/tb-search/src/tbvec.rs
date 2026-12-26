//! Streaming binary `TBVEC\x00\x01` codec and IEEE-754 binary16 utilities for static token
//! embedding tables (pure domain, 0 filesystem I/O, Miri-clean).
//!
//! Wire layout (little-endian):
//! - Header (16 bytes):
//!   - `[0..7]`: `TBVEC_MAGIC_V1` (`b"TBVEC\x00\x01"`)
//!   - `[7]`: `flags: u8` (`0x01` char-ngram fallback, `0x02` explicit trigram table; bits 2..7 = 0)
//!   - `[8..10]`: `dim: u16` LE (`1..=MAX_EMBEDDING_DIM`)
//!   - `[10..14]`: `vocab_count: u32` LE (`>= 1`)
//!   - `[14..16]`: `reserved: u16` LE (`== 0`)
//! - Token stream (`vocab_count` records):
//!   - `tok_len: u16` LE (`1..=256`)
//!   - `tok_bytes: [u8; tok_len]` (valid UTF-8; unique after ASCII-lowercasing)
//!   - `vec_f16: [u16; dim]` LE (finite non-zero norm; no NaN/Inf lanes)
//! - Optional char-trigram section (when `flags & 0x02 != 0`):
//!   - `trigram_count: u32` LE (`>= 1`)
//!   - `trigram_count` records: `len: u16` LE (`1..=12`, valid UTF-8, 3 chars, unique) + `bytes` + `[u16; dim]` LE
//! - Strict EOF (zero trailing bytes).

#[cfg(feature = "hybrid-rerank")]
use std::collections::HashMap;
use std::collections::HashSet;
#[cfg(feature = "hybrid-rerank")]
use std::io::Write;
use std::io::{ErrorKind, Read};

pub const MAX_EMBEDDING_DIM: usize = 1024;
pub const TBVEC_MAGIC_V1: &[u8; 7] = b"TBVEC\x00\x01";
pub const TBVEC_FLAG_USE_CHAR_NGRAM_FALLBACK: u8 = 0x01;
pub const TBVEC_FLAG_HAS_TRIGRAM_TABLE: u8 = 0x02;

const TBVEC_KNOWN_FLAGS: u8 = TBVEC_FLAG_USE_CHAR_NGRAM_FALLBACK | TBVEC_FLAG_HAS_TRIGRAM_TABLE;
const MAX_TOKEN_BYTES: usize = 256;
const MAX_TRIGRAM_BYTES: usize = 12;

/// Encode an IEEE-754 `f32` into IEEE-754 binary16 (`u16`) with round-to-nearest-even.
#[must_use]
pub fn f32_to_f16(value: f32) -> u16 {
    let bits = value.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exp = ((bits >> 23) & 0xff) as i32;
    let mant = bits & 0x007f_ffff;

    if exp == 255 {
        // Inf or NaN
        return if mant == 0 {
            sign | 0x7c00
        } else {
            sign | 0x7e00 | ((mant >> 13) as u16)
        };
    }

    let unbiased = exp - 127 + 15;
    if unbiased >= 31 {
        // Clamp finite overflow to max finite f16 (65504.0) to avoid introducing Inf into dot products.
        return sign | 0x7bff;
    }
    if unbiased <= 0 {
        if unbiased < -10 {
            return sign;
        }
        // Subnormal f16
        let full_mant = mant | 0x0080_0000;
        let shift = (14 - unbiased).cast_unsigned();
        let half_mant = full_mant >> shift;
        let remainder = full_mant & ((1u32 << shift) - 1);
        let halfway = 1u32 << (shift - 1);
        let rounded = if remainder > halfway || (remainder == halfway && (half_mant & 1) != 0) {
            half_mant + 1
        } else {
            half_mant
        };
        let rounded_u16 = u16::try_from(rounded).unwrap_or(0x0400);
        return sign | rounded_u16;
    }

    let half_mant = mant >> 13;
    let remainder = mant & 0x1fff;
    let unbiased_u16 = u16::try_from(unbiased).unwrap_or(0);
    let mut result = sign | (unbiased_u16 << 10) | (half_mant as u16);
    if remainder > 0x1000 || (remainder == 0x1000 && (half_mant & 1) != 0) {
        result = result.wrapping_add(1);
    }
    // Guard against mantissa carry from max finite f16 (`0x7bff`) overflowing into +/-Inf (`0x7c00`).
    if (result & 0x7fff) >= 0x7c00 {
        return sign | 0x7bff;
    }
    result
}

/// Decode an IEEE-754 binary16 (`u16`) back to `f32`.
#[must_use]
pub fn f16_to_f32(bits: u16) -> f32 {
    let sign = u32::from(bits & 0x8000) << 16;
    let exp = u32::from((bits >> 10) & 0x1f);
    let mant = u32::from(bits & 0x03ff);

    let f32_bits = if exp == 0 {
        if mant == 0 {
            sign
        } else {
            // Subnormal binary16 -> normal f32
            let mut m = mant;
            let mut e: i32 = -14;
            while (m & 0x0400) == 0 {
                m <<= 1;
                e -= 1;
            }
            m &= 0x03ff;
            let f_exp = (e + 127).cast_unsigned() << 23;
            sign | f_exp | (m << 13)
        }
    } else if exp == 31 {
        sign | 0x7f80_0000 | (mant << 13)
    } else {
        let f_exp = (exp + 127 - 15) << 23;
        sign | f_exp | (mant << 13)
    };
    f32::from_bits(f32_bits)
}

#[cfg(feature = "hybrid-rerank")]
pub(crate) struct ParsedTbvec {
    pub(crate) dim: usize,
    pub(crate) use_char_ngram_fallback: bool,
    pub(crate) vocab: HashMap<String, u32>,
    pub(crate) data: Vec<u16>,
    pub(crate) trigrams: Option<(HashMap<String, u32>, Vec<u16>)>,
}

struct TbvecHeader {
    dim: usize,
    vocab_count: usize,
    flags: u8,
    per_row: usize,
}

fn read_exact_labeled<R: Read>(reader: &mut R, buf: &mut [u8], what: &str) -> Result<(), String> {
    reader
        .read_exact(buf)
        .map_err(|err| format!("truncated or unreadable TBVEC {what}: {err}"))
}

fn read_u16_le<R: Read>(reader: &mut R, what: &str) -> Result<u16, String> {
    let mut b = [0u8; 2];
    read_exact_labeled(reader, &mut b, what)?;
    Ok(u16::from_le_bytes(b))
}

fn read_u32_le<R: Read>(reader: &mut R, what: &str) -> Result<u32, String> {
    let mut b = [0u8; 4];
    read_exact_labeled(reader, &mut b, what)?;
    Ok(u32::from_le_bytes(b))
}

fn assert_strict_eof<R: Read>(reader: &mut R) -> Result<(), String> {
    let mut trailing = [0u8; 1];
    loop {
        match reader.read(&mut trailing) {
            Ok(0) => return Ok(()),
            Ok(_) => return Err("trailing bytes after TBVEC payload".to_owned()),
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(format!("error checking TBVEC EOF: {err}")),
        }
    }
}

fn parse_tbvec_header<R: Read>(
    reader: &mut R,
    max_ram_bytes: usize,
) -> Result<TbvecHeader, String> {
    let mut header = [0u8; 16];
    read_exact_labeled(reader, &mut header, "header")?;

    if &header[0..7] != TBVEC_MAGIC_V1 {
        if header.starts_with(b"TBVEC") {
            return Err(format!(
                "unsupported TBVEC format version (header magic bytes {:02x} {:02x})",
                header[5], header[6]
            ));
        }
        return Err("invalid TBVEC magic header".to_owned());
    }

    let flags = header[7];
    if (flags & !TBVEC_KNOWN_FLAGS) != 0 {
        return Err(format!(
            "unsupported TBVEC flags byte {flags:#04x} (reserved bits must be 0)"
        ));
    }

    let dim = usize::from(u16::from_le_bytes([header[8], header[9]]));
    if dim == 0 || dim > MAX_EMBEDDING_DIM {
        return Err(format!(
            "invalid TBVEC embedding dim {dim} (expected 1..={MAX_EMBEDDING_DIM})"
        ));
    }

    let vocab_count_u32 = u32::from_le_bytes([header[10], header[11], header[12], header[13]]);
    if vocab_count_u32 == 0 {
        return Err("TBVEC vocab_count must be >= 1".to_owned());
    }
    let reserved = u16::from_le_bytes([header[14], header[15]]);
    if reserved != 0 {
        return Err(format!(
            "TBVEC reserved header field must be 0 (got {reserved:#06x})"
        ));
    }

    let vocab_count = usize::try_from(vocab_count_u32)
        .map_err(|_| "TBVEC vocab_count overflows usize".to_owned())?;
    let per_row = dim
        .checked_mul(std::mem::size_of::<u16>())
        .and_then(|v| v.checked_add(48))
        .ok_or_else(|| "TBVEC per-row RAM calculation overflow".to_owned())?;
    let est = vocab_count
        .checked_mul(per_row)
        .ok_or_else(|| "TBVEC RAM estimate overflow".to_owned())?;
    let _data_elems = vocab_count
        .checked_mul(dim)
        .ok_or_else(|| "TBVEC slab element count overflow".to_owned())?;
    if est > max_ram_bytes {
        return Err(format!(
            "TBVEC static embedding table ({est} bytes) exceeds RAM budget ({max_ram_bytes} bytes)"
        ));
    }

    Ok(TbvecHeader {
        dim,
        vocab_count,
        flags,
        per_row,
    })
}

fn validate_and_decode_f16_row(
    raw: &[u8],
    dim: usize,
    f32_scratch: &mut [f32],
    out_slab: Option<&mut Vec<u16>>,
    record_label: &str,
) -> Result<(), String> {
    let mut norm_sq = 0.0f64;
    for j in 0..dim {
        let bits = u16::from_le_bytes([raw[j * 2], raw[j * 2 + 1]]);
        if (bits & 0x7c00) == 0x7c00 {
            return Err(format!(
                "TBVEC {record_label} contains NaN or Inf f16 lane (bits={bits:#06x})"
            ));
        }
        let val = f16_to_f32(bits);
        f32_scratch[j] = val;
        norm_sq += f64::from(val) * f64::from(val);
    }
    if !norm_sq.is_finite() || norm_sq <= 1e-12 {
        return Err(format!("TBVEC {record_label} has zero or non-finite norm"));
    }
    if let Some(slab) = out_slab {
        if (norm_sq - 1.0).abs() <= 0.02 {
            // Preserve pre-normalized f16 bits directly without double-rounding.
            for j in 0..dim {
                slab.push(u16::from_le_bytes([raw[j * 2], raw[j * 2 + 1]]));
            }
        } else {
            let inv = 1.0 / norm_sq.sqrt();
            for &val in f32_scratch.iter().take(dim) {
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "unit-normalized f64 component in [-1.0, 1.0] rounds cleanly to f32 before f16 packing"
                )]
                let lane = (f64::from(val) * inv) as f32;
                slab.push(f32_to_f16(lane));
            }
        }
    }
    Ok(())
}

/// Validate a streaming `TBVEC\x00\x01` payload (header, RAM/overflow bounds, UTF-8 tokens,
/// uniqueness, NaN/Inf & zero-norm guards, optional char-trigram section, and strict EOF)
/// without allocating the full f16 slab. Returns `(dim, vocab_count)`.
pub fn validate_tbvec_header_and_stream<R: Read>(
    mut reader: R,
    max_ram_bytes: usize,
) -> Result<(usize, usize), String> {
    let hdr = parse_tbvec_header(&mut reader, max_ram_bytes)?;
    let mut seen_tokens: HashSet<String> = HashSet::new();
    let mut tok_buf = [0u8; MAX_TOKEN_BYTES];
    let mut vec_raw = vec![0u8; hdr.dim * 2];
    let mut f32_scratch = vec![0.0f32; hdr.dim];

    for idx in 0..hdr.vocab_count {
        let tok_len = usize::from(read_u16_le(&mut reader, "token length")?);
        if tok_len == 0 || tok_len > MAX_TOKEN_BYTES {
            return Err(format!(
                "invalid TBVEC token length {tok_len} at record {idx} (expected 1..={MAX_TOKEN_BYTES})"
            ));
        }
        read_exact_labeled(&mut reader, &mut tok_buf[..tok_len], "token bytes")?;
        let tok_raw = std::str::from_utf8(&tok_buf[..tok_len])
            .map_err(|err| format!("invalid UTF-8 TBVEC token at record {idx}: {err}"))?;
        let normalized = tok_raw.to_ascii_lowercase();
        if !seen_tokens.insert(normalized.clone()) {
            return Err(format!("duplicate normalized TBVEC token '{normalized}'"));
        }
        read_exact_labeled(&mut reader, &mut vec_raw, "token vector")?;
        validate_and_decode_f16_row(
            &vec_raw,
            hdr.dim,
            &mut f32_scratch,
            None,
            &format!("token '{normalized}'"),
        )?;
    }

    if (hdr.flags & TBVEC_FLAG_HAS_TRIGRAM_TABLE) != 0 {
        let tri_count_u32 = read_u32_le(&mut reader, "trigram_count")?;
        if tri_count_u32 == 0 {
            return Err("TBVEC trigram_count must be >= 1 when trigram flag is set".to_owned());
        }
        let tri_count = usize::try_from(tri_count_u32)
            .map_err(|_| "TBVEC trigram_count overflows usize".to_owned())?;
        let total_rows = hdr
            .vocab_count
            .checked_add(tri_count)
            .ok_or_else(|| "TBVEC total row count overflow".to_owned())?;
        let total_est = total_rows
            .checked_mul(hdr.per_row)
            .ok_or_else(|| "TBVEC total RAM estimate overflow".to_owned())?;
        let _tri_elems = tri_count
            .checked_mul(hdr.dim)
            .ok_or_else(|| "TBVEC trigram slab element count overflow".to_owned())?;
        if total_est > max_ram_bytes {
            return Err(format!(
                "TBVEC table with trigrams ({total_est} bytes) exceeds RAM budget ({max_ram_bytes} bytes)"
            ));
        }

        let mut seen_tris: HashSet<String> = HashSet::new();
        for idx in 0..tri_count {
            let tri_len = usize::from(read_u16_le(&mut reader, "trigram length")?);
            if tri_len == 0 || tri_len > MAX_TRIGRAM_BYTES {
                return Err(format!(
                    "invalid TBVEC trigram byte length {tri_len} at record {idx} (expected 1..={MAX_TRIGRAM_BYTES})"
                ));
            }
            read_exact_labeled(&mut reader, &mut tok_buf[..tri_len], "trigram bytes")?;
            let tri_raw = std::str::from_utf8(&tok_buf[..tri_len])
                .map_err(|err| format!("invalid UTF-8 TBVEC trigram at record {idx}: {err}"))?;
            let normalized = tri_raw.to_ascii_lowercase();
            if normalized.chars().count() != 3 {
                return Err(format!(
                    "invalid TBVEC trigram '{normalized}': expected exactly 3 characters"
                ));
            }
            if !seen_tris.insert(normalized.clone()) {
                return Err(format!("duplicate normalized TBVEC trigram '{normalized}'"));
            }
            read_exact_labeled(&mut reader, &mut vec_raw, "trigram vector")?;
            validate_and_decode_f16_row(
                &vec_raw,
                hdr.dim,
                &mut f32_scratch,
                None,
                &format!("trigram '{normalized}'"),
            )?;
        }
    }

    assert_strict_eof(&mut reader)?;
    Ok((hdr.dim, hdr.vocab_count))
}

#[cfg(feature = "hybrid-rerank")]
pub(crate) fn parse_tbvec_reader<R: Read>(
    mut reader: R,
    max_ram_bytes: usize,
) -> Result<ParsedTbvec, String> {
    let hdr = parse_tbvec_header(&mut reader, max_ram_bytes)?;

    let init_rows = hdr.vocab_count.min(65_536);
    let mut vocab: HashMap<String, u32> = HashMap::with_capacity(init_rows);
    let mut data: Vec<u16> = Vec::with_capacity(init_rows.saturating_mul(hdr.dim));
    let mut tok_buf = [0u8; MAX_TOKEN_BYTES];
    let mut vec_raw = vec![0u8; hdr.dim * 2];
    let mut f32_scratch = vec![0.0f32; hdr.dim];

    for idx in 0..hdr.vocab_count {
        let tok_len = usize::from(read_u16_le(&mut reader, "token length")?);
        if tok_len == 0 || tok_len > MAX_TOKEN_BYTES {
            return Err(format!(
                "invalid TBVEC token length {tok_len} at record {idx} (expected 1..={MAX_TOKEN_BYTES})"
            ));
        }
        read_exact_labeled(&mut reader, &mut tok_buf[..tok_len], "token bytes")?;
        let tok_raw = std::str::from_utf8(&tok_buf[..tok_len])
            .map_err(|err| format!("invalid UTF-8 TBVEC token at record {idx}: {err}"))?;
        let normalized = tok_raw.to_ascii_lowercase();
        if vocab.contains_key(&normalized) {
            return Err(format!("duplicate normalized TBVEC token '{normalized}'"));
        }
        read_exact_labeled(&mut reader, &mut vec_raw, "token vector")?;
        validate_and_decode_f16_row(
            &vec_raw,
            hdr.dim,
            &mut f32_scratch,
            Some(&mut data),
            &format!("token '{normalized}'"),
        )?;
        let row_idx =
            u32::try_from(idx).map_err(|_| "TBVEC row index exceeds u32::MAX".to_owned())?;
        vocab.insert(normalized, row_idx);
    }

    let trigrams = if (hdr.flags & TBVEC_FLAG_HAS_TRIGRAM_TABLE) != 0 {
        let tri_count_u32 = read_u32_le(&mut reader, "trigram_count")?;
        if tri_count_u32 == 0 {
            return Err("TBVEC trigram_count must be >= 1 when trigram flag is set".to_owned());
        }
        let tri_count = usize::try_from(tri_count_u32)
            .map_err(|_| "TBVEC trigram_count overflows usize".to_owned())?;
        let total_rows = hdr
            .vocab_count
            .checked_add(tri_count)
            .ok_or_else(|| "TBVEC total row count overflow".to_owned())?;
        let total_est = total_rows
            .checked_mul(hdr.per_row)
            .ok_or_else(|| "TBVEC total RAM estimate overflow".to_owned())?;
        let _tri_elems = tri_count
            .checked_mul(hdr.dim)
            .ok_or_else(|| "TBVEC trigram slab element count overflow".to_owned())?;
        if total_est > max_ram_bytes {
            return Err(format!(
                "TBVEC table with trigrams ({total_est} bytes) exceeds RAM budget ({max_ram_bytes} bytes)"
            ));
        }

        let init_tri_rows = tri_count.min(65_536);
        let mut tri_map: HashMap<String, u32> = HashMap::with_capacity(init_tri_rows);
        let mut tri_data: Vec<u16> = Vec::with_capacity(init_tri_rows.saturating_mul(hdr.dim));
        for idx in 0..tri_count {
            let tri_len = usize::from(read_u16_le(&mut reader, "trigram length")?);
            if tri_len == 0 || tri_len > MAX_TRIGRAM_BYTES {
                return Err(format!(
                    "invalid TBVEC trigram byte length {tri_len} at record {idx} (expected 1..={MAX_TRIGRAM_BYTES})"
                ));
            }
            read_exact_labeled(&mut reader, &mut tok_buf[..tri_len], "trigram bytes")?;
            let tri_raw = std::str::from_utf8(&tok_buf[..tri_len])
                .map_err(|err| format!("invalid UTF-8 TBVEC trigram at record {idx}: {err}"))?;
            let normalized = tri_raw.to_ascii_lowercase();
            if normalized.chars().count() != 3 {
                return Err(format!(
                    "invalid TBVEC trigram '{normalized}': expected exactly 3 characters"
                ));
            }
            if tri_map.contains_key(&normalized) {
                return Err(format!("duplicate normalized TBVEC trigram '{normalized}'"));
            }
            read_exact_labeled(&mut reader, &mut vec_raw, "trigram vector")?;
            validate_and_decode_f16_row(
                &vec_raw,
                hdr.dim,
                &mut f32_scratch,
                Some(&mut tri_data),
                &format!("trigram '{normalized}'"),
            )?;
            let row_idx = u32::try_from(idx)
                .map_err(|_| "TBVEC trigram row index exceeds u32::MAX".to_owned())?;
            tri_map.insert(normalized, row_idx);
        }
        Some((tri_map, tri_data))
    } else {
        None
    };

    assert_strict_eof(&mut reader)?;

    Ok(ParsedTbvec {
        dim: hdr.dim,
        use_char_ngram_fallback: (hdr.flags & TBVEC_FLAG_USE_CHAR_NGRAM_FALLBACK) != 0,
        vocab,
        data,
        trigrams,
    })
}

#[cfg(feature = "hybrid-rerank")]
fn write_u16_len_and_bytes<W: Write>(
    writer: &mut W,
    bytes: &[u8],
    kind: &str,
) -> Result<(), String> {
    let len =
        u16::try_from(bytes.len()).map_err(|_| format!("TBVEC {kind} length overflows u16"))?;
    writer
        .write_all(&len.to_le_bytes())
        .map_err(|err| format!("error writing TBVEC {kind} length: {err}"))?;
    writer
        .write_all(bytes)
        .map_err(|err| format!("error writing TBVEC {kind} bytes: {err}"))
}

#[cfg(feature = "hybrid-rerank")]
pub(crate) fn write_tbvec_impl<W: Write>(
    dim: usize,
    use_char_ngram_fallback: bool,
    vocab: &HashMap<String, u32>,
    data: &[u16],
    trigrams: Option<&(HashMap<String, u32>, Vec<u16>)>,
    mut writer: W,
) -> Result<(), String> {
    if dim == 0 || dim > MAX_EMBEDDING_DIM {
        return Err(format!(
            "cannot serialize TBVEC with dim {dim} (expected 1..={MAX_EMBEDDING_DIM})"
        ));
    }
    if vocab.is_empty() {
        return Err("cannot serialize empty StaticEmbeddingModel to TBVEC".to_owned());
    }
    if data.len() != vocab.len().saturating_mul(dim) {
        return Err("internal slab invariant violated while serializing TBVEC".to_owned());
    }
    let has_trigrams = match trigrams {
        Some((tm, td)) => {
            if tm.is_empty() {
                return Err("cannot serialize empty trigram table to TBVEC".to_owned());
            }
            if td.len() != tm.len().saturating_mul(dim) {
                return Err(
                    "internal trigram slab invariant violated while serializing TBVEC".to_owned(),
                );
            }
            true
        }
        None => false,
    };

    let mut flags = 0u8;
    if use_char_ngram_fallback {
        flags |= TBVEC_FLAG_USE_CHAR_NGRAM_FALLBACK;
    }
    if has_trigrams {
        flags |= TBVEC_FLAG_HAS_TRIGRAM_TABLE;
    }
    let dim_u16 = u16::try_from(dim).map_err(|_| "dim exceeds u16::MAX".to_owned())?;
    let vocab_u32 =
        u32::try_from(vocab.len()).map_err(|_| "vocab_count exceeds u32::MAX".to_owned())?;

    let mut header = [0u8; 16];
    header[0..7].copy_from_slice(TBVEC_MAGIC_V1);
    header[7] = flags;
    header[8..10].copy_from_slice(&dim_u16.to_le_bytes());
    header[10..14].copy_from_slice(&vocab_u32.to_le_bytes());
    header[14..16].copy_from_slice(&0u16.to_le_bytes());
    writer
        .write_all(&header)
        .map_err(|err| format!("error writing TBVEC header: {err}"))?;

    let mut sorted_vocab: Vec<(&str, u32)> = vocab.iter().map(|(k, &v)| (k.as_str(), v)).collect();
    sorted_vocab.sort_unstable_by(|a, b| a.0.cmp(b.0));

    let mut row_bytes = vec![0u8; dim * 2];
    for (tok, row_idx) in sorted_vocab {
        let tok_bytes = tok.as_bytes();
        if tok_bytes.is_empty() || tok_bytes.len() > MAX_TOKEN_BYTES {
            return Err(format!(
                "token '{tok}' byte length {} outside 1..={MAX_TOKEN_BYTES}",
                tok_bytes.len()
            ));
        }
        write_u16_len_and_bytes(&mut writer, tok_bytes, "token")?;
        let start = (row_idx as usize) * dim;
        for (j, &bits) in data[start..start + dim].iter().enumerate() {
            if (bits & 0x7c00) == 0x7c00 {
                return Err(format!("token '{tok}' contains NaN/Inf f16 lane"));
            }
            let le = bits.to_le_bytes();
            row_bytes[j * 2] = le[0];
            row_bytes[j * 2 + 1] = le[1];
        }
        writer
            .write_all(&row_bytes)
            .map_err(|err| format!("error writing TBVEC token vector: {err}"))?;
    }

    if let Some((tri_map, tri_data)) = trigrams {
        let tri_u32 = u32::try_from(tri_map.len())
            .map_err(|_| "trigram_count exceeds u32::MAX".to_owned())?;
        writer
            .write_all(&tri_u32.to_le_bytes())
            .map_err(|err| format!("error writing TBVEC trigram_count: {err}"))?;

        let mut sorted_tris: Vec<(&str, u32)> =
            tri_map.iter().map(|(k, &v)| (k.as_str(), v)).collect();
        sorted_tris.sort_unstable_by(|a, b| a.0.cmp(b.0));

        for (tri, row_idx) in sorted_tris {
            let tri_bytes = tri.as_bytes();
            if tri_bytes.is_empty()
                || tri_bytes.len() > MAX_TRIGRAM_BYTES
                || tri.chars().count() != 3
            {
                return Err(format!("invalid trigram '{tri}' while serializing TBVEC"));
            }
            write_u16_len_and_bytes(&mut writer, tri_bytes, "trigram")?;
            let start = (row_idx as usize) * dim;
            for (j, &bits) in tri_data[start..start + dim].iter().enumerate() {
                if (bits & 0x7c00) == 0x7c00 {
                    return Err(format!("trigram '{tri}' contains NaN/Inf f16 lane"));
                }
                let le = bits.to_le_bytes();
                row_bytes[j * 2] = le[0];
                row_bytes[j * 2 + 1] = le[1];
            }
            writer
                .write_all(&row_bytes)
                .map_err(|err| format!("error writing TBVEC trigram vector: {err}"))?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_valid_tbvec_bytes(dim: u16, flags: u8) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(TBVEC_MAGIC_V1);
        out.push(flags);
        out.extend_from_slice(&dim.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        let tok = b"alpha";
        let tok_len = u16::try_from(tok.len()).expect("test token fits u16");
        out.extend_from_slice(&tok_len.to_le_bytes());
        out.extend_from_slice(tok);
        for i in 0..dim {
            let val = if i == 0 { 1.0f32 } else { 0.0f32 };
            out.extend_from_slice(&f32_to_f16(val).to_le_bytes());
        }
        out
    }

    #[test]
    fn validate_tbvec_stream_accepts_valid_and_rejects_corrupt_inputs() {
        let good = sample_valid_tbvec_bytes(4, TBVEC_FLAG_USE_CHAR_NGRAM_FALLBACK);
        assert_eq!(
            validate_tbvec_header_and_stream(good.as_slice(), 1024 * 1024).unwrap(),
            (4, 1)
        );

        // Trailing byte rejected.
        let mut with_trailing = good.clone();
        with_trailing.push(0x00);
        assert!(validate_tbvec_header_and_stream(with_trailing.as_slice(), 1024 * 1024).is_err());

        // Crafted vocab_count = u32::MAX rejected BEFORE allocation.
        let mut oom = good.clone();
        oom[10..14].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(validate_tbvec_header_and_stream(oom.as_slice(), 64 * 1024 * 1024).is_err());

        // Unsupported version 2 rejected.
        let mut bad_ver = good;
        bad_ver[6] = 2;
        assert!(validate_tbvec_header_and_stream(bad_ver.as_slice(), 1024 * 1024).is_err());
    }
}
