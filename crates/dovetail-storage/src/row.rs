use dovetail_common::{
    decimal, ColumnStorage, DataType, Decimal, DovetailError, Interval, Result, TableSchema, TxnId, Value, ValueRef,
};

/// Compact Row v3 header flags (stored at byte 0 of every row):
/// - Bit 0 (`0x01`): `LARGE_VARLEN` — varlen slots are 8B `[rel_off: u32, len: u32]` (rows > 64 KiB) instead of 4B `[u16, u16]`
/// - Bit 1 (`0x02`): `HAS_XMAX` — `xmax` follows `xmin` (0 bytes for live rows!)
/// - Bit 2 (`0x04`): `WIDE_TXN` — `xmin` (and optional `xmax`) are 8B `u64` instead of 4B `u32`
/// - Bit 3 (`0x08`): `HAS_NULLS` — null bitmap (`schema.null_bitmap_len` bytes) precedes `body_base`
/// - Bit 4 (`0x10`): `COMPACT_I32` — all `Int64` columns fit in `i32` and use 4B fixed offsets (`schema.compact_offsets`)
/// - Bit 5 (`0x20`): `IMPLICIT_VARLEN` — single-varlen schema omits the 4B `[rel_off, len]` slot (bytes live at `body_base + eff_fixed_area_len..`)
/// - Bit 6 (`0x40`): `FROZEN` — MVCC-frozen row (`xmin = 0, xmax = 0`, 1-byte MVCC header!)
pub const ROW_FLAG_LARGE_VARLEN: u8 = 0x01;
pub const ROW_FLAG_HAS_XMAX: u8 = 0x02;
pub const ROW_FLAG_WIDE_TXN: u8 = 0x04;
pub const ROW_FLAG_HAS_NULLS: u8 = 0x08;
pub const ROW_FLAG_COMPACT_I32: u8 = 0x10;
pub const ROW_FLAG_IMPLICIT_VARLEN: u8 = 0x20;
pub const ROW_FLAG_FROZEN: u8 = 0x40;

const ROW_BODY_PRESERVE_MASK: u8 =
    ROW_FLAG_LARGE_VARLEN | ROW_FLAG_HAS_NULLS | ROW_FLAG_COMPACT_I32 | ROW_FLAG_IMPLICIT_VARLEN;

/// Order-preserving 8-byte big-endian key encoding for signed `i64`.
/// Flipping the sign bit ensures raw lexicographical byte order == numeric `i64` order.
#[inline]
pub fn encode_i64_key(v: i64) -> [u8; 8] {
    ((v as u64) ^ (1u64 << 63)).to_be_bytes()
}

#[inline]
pub fn decode_i64_key(bytes: &[u8]) -> i64 {
    let raw = u64::from_be_bytes(bytes[0..8].try_into().unwrap());
    (raw ^ (1u64 << 63)) as i64
}

/// Returns byte length of `[flags + optional xmin + optional xmax]` header (1, 5, 9, or 17 bytes).
#[inline]
pub const fn row_mvcc_header_len(flags: u8) -> usize {
    if (flags & ROW_FLAG_FROZEN) != 0 {
        1
    } else if (flags & ROW_FLAG_WIDE_TXN) != 0 {
        if (flags & ROW_FLAG_HAS_XMAX) != 0 {
            17
        } else {
            9
        }
    } else if (flags & ROW_FLAG_HAS_XMAX) != 0 {
        9
    } else {
        5
    }
}

/// Ultra-fast O(1) reader for `(xmin, xmax)` from any Compact Row v3 byte slice.
#[inline]
pub fn row_xmin_xmax(data: &[u8]) -> Option<(TxnId, TxnId)> {
    if data.is_empty() {
        return None;
    }
    let flags = data[0];
    if (flags & ROW_FLAG_FROZEN) != 0 {
        return Some((0, 0));
    }
    if data.len() < 5 {
        return None;
    }
    if (flags & (ROW_FLAG_HAS_XMAX | ROW_FLAG_WIDE_TXN)) == 0 {
        return Some((u32::from_le_bytes(data[1..5].try_into().unwrap()) as u64, 0));
    }
    let hdr_len = row_mvcc_header_len(flags);
    if data.len() < hdr_len {
        return None;
    }
    if (flags & ROW_FLAG_WIDE_TXN) == 0 {
        let xmin = u32::from_le_bytes(data[1..5].try_into().unwrap()) as u64;
        let xmax = u32::from_le_bytes(data[5..9].try_into().unwrap()) as u64;
        Some((xmin, xmax))
    } else if (flags & ROW_FLAG_HAS_XMAX) == 0 {
        let xmin = u64::from_le_bytes(data[1..9].try_into().unwrap());
        Some((xmin, 0))
    } else {
        let xmin = u64::from_le_bytes(data[1..9].try_into().unwrap());
        let xmax = u64::from_le_bytes(data[9..17].try_into().unwrap());
        Some((xmin, xmax))
    }
}

/// Rewrites `(xmin, xmax)` of an existing Compact Row v3 into `out` without decoding columns or
/// adjusting varlen offsets (all varlen offsets are relative to `body_base`!).
/// Passing `(0, 0)` automatically compacts the MVCC header to 1 byte (`ROW_FLAG_FROZEN`).
#[inline]
pub fn rewrite_row_mvcc(src: &[u8], new_xmin: TxnId, new_xmax: TxnId, out: &mut Vec<u8>) {
    let old_flags = src[0];
    let old_hdr_len = row_mvcc_header_len(old_flags);
    let tail = &src[old_hdr_len..]; // [optional null_bitmap | body]

    let mut new_flags = old_flags & ROW_BODY_PRESERVE_MASK;
    if new_xmin == 0 && new_xmax == 0 {
        new_flags |= ROW_FLAG_FROZEN;
        out.clear();
        out.reserve(1 + tail.len());
        out.push(new_flags);
        out.extend_from_slice(tail);
        return;
    }

    let wide = new_xmin > u32::MAX as u64 || new_xmax > u32::MAX as u64;
    let has_xmax = new_xmax != 0;
    if has_xmax {
        new_flags |= ROW_FLAG_HAS_XMAX;
    }
    if wide {
        new_flags |= ROW_FLAG_WIDE_TXN;
    }

    let new_hdr_len = row_mvcc_header_len(new_flags);
    out.clear();
    out.reserve(new_hdr_len + tail.len());
    out.push(new_flags);
    if wide {
        out.extend_from_slice(&new_xmin.to_le_bytes());
        if has_xmax {
            out.extend_from_slice(&new_xmax.to_le_bytes());
        }
    } else {
        out.extend_from_slice(&(new_xmin as u32).to_le_bytes());
        if has_xmax {
            out.extend_from_slice(&(new_xmax as u32).to_le_bytes());
        }
    }
    out.extend_from_slice(tail);
}

/// Produces a tombstoned copy of `src` with `xmax = delete_txn_id` (preserving `xmin` and body verbatim).
#[inline]
pub fn tombstone_row_bytes(src: &[u8], delete_txn_id: TxnId) -> Vec<u8> {
    let (xmin, _) = row_xmin_xmax(src).unwrap_or((0, 0));
    let mut out = Vec::with_capacity(src.len() + 8);
    rewrite_row_mvcc(src, xmin, delete_txn_id, &mut out);
    out
}

/// Zero-allocation in-place fixed `Int64` column patcher for Compact Row v3.
/// Supports both standard 8B `Int64` rows and 4B `ROW_FLAG_COMPACT_I32` rows (automatically
/// falling back to full encode if a new value exceeds `i32` range or header width must grow).
#[inline]
pub fn try_patch_fixed_i64_in_place(
    row: &mut [u8],
    schema: &TableSchema,
    new_xmin: TxnId,
    patches: &[(usize, usize, Option<i64>)], // (col_idx, rel_fixed_offset, new_val)
) -> bool {
    if row.len() < 5 {
        return false;
    }
    let flags = row[0];
    // Cannot remove xmax or expand FROZEN 1B header in-place without changing byte length
    if (flags & (ROW_FLAG_HAS_XMAX | ROW_FLAG_FROZEN)) != 0 {
        return false;
    }
    let wide = (flags & ROW_FLAG_WIDE_TXN) != 0;
    if !wide && new_xmin > u32::MAX as u64 {
        return false;
    }
    let compact_i32 = (flags & ROW_FLAG_COMPACT_I32) != 0;
    if compact_i32 {
        for &(_, _, val_opt) in patches {
            if let Some(v) = val_opt {
                if v < i32::MIN as i64 || v > i32::MAX as i64 {
                    return false; // Upgrade row to 8B Int64 via fallback path
                }
            }
        }
    }
    let has_nulls = (flags & ROW_FLAG_HAS_NULLS) != 0;
    if !has_nulls && patches.iter().any(|(_, _, v)| v.is_none()) {
        return false; // Would need to insert a null bitmap
    }
    let null_off = if wide { 9 } else { 5 };
    let body_base = null_off + if has_nulls { schema.null_bitmap_len } else { 0 };
    let eff_fixed = if compact_i32 {
        schema.compact_fixed_area_len
    } else {
        schema.fixed_area_len
    };
    if row.len() < body_base + eff_fixed {
        return false;
    }

    if wide {
        row[1..9].copy_from_slice(&new_xmin.to_le_bytes());
    } else {
        row[1..5].copy_from_slice(&(new_xmin as u32).to_le_bytes());
    }
    for &(ci, rel_off, val_opt) in patches {
        match val_opt {
            Some(v) => {
                if has_nulls {
                    let byte_idx = null_off + (ci >> 3);
                    row[byte_idx] &= !(1u8 << (ci & 7));
                }
                if compact_i32 {
                    let off = body_base + schema.compact_offsets[ci];
                    row[off..off + 4].copy_from_slice(&(v as i32).to_le_bytes());
                } else {
                    let off = body_base + rel_off;
                    row[off..off + 8].copy_from_slice(&v.to_le_bytes());
                }
            }
            None => {
                let byte_idx = null_off + (ci >> 3);
                row[byte_idx] |= 1u8 << (ci & 7);
            }
        }
    }
    true
}

/// Encodes a row into `out` using DovetailDB Compact Row v3:
/// - `0`: `flags` (1B: `LARGE_VARLEN | HAS_XMAX | WIDE_TXN | HAS_NULLS | COMPACT_I32 | IMPLICIT_VARLEN | FROZEN`)
/// - `1..hdr_len`: optional `xmin` (0B frozen, 4B or 8B) + optional `xmax` (0B when 0, else 4B or 8B)
/// - optional `null_bitmap` (0B when no NULLs!)
/// - `body_base..`: tightly packed fixed columns (4B `i32` when `COMPACT_I32`!) + optional varlen slots (0B when single-varlen `IMPLICIT_VARLEN`!) + varlen payload arena
pub fn encode_row(
    schema: &TableSchema,
    xmin: TxnId,
    xmax: TxnId,
    values: &[Value],
    out: &mut Vec<u8>,
) -> Result<()> {
    if values.len() != schema.columns.len() {
        return Err(DovetailError::InvalidArgument(format!(
            "Column count mismatch: expected {}, got {}",
            schema.columns.len(),
            values.len()
        )));
    }

    let mut has_nulls = false;
    let mut all_i64_fit_i32 = schema.has_i64_cols;
    let mut total_varlen_bytes = 0usize;
    let mut has_long_number = false;
    for (idx, (val, layout)) in values.iter().zip(&schema.layouts).enumerate() {
        if matches!(val, Value::Null) {
            if !layout.nullable {
                return Err(DovetailError::InvalidArgument(format!(
                    "NULL value not allowed in NOT NULL column '{}'",
                    schema.columns[idx].name
                )));
            }
            has_nulls = true;
            continue;
        }
        match val {
            Value::Int64(v) if layout.data_type == DataType::Int64 => {
                if all_i64_fit_i32 && (*v < i32::MIN as i64 || *v > i32::MAX as i64) {
                    all_i64_fit_i32 = false;
                }
            }
            Value::Text(s) => total_varlen_bytes += s.len(),
            Value::Blob(b) | Value::Jsonb(b) | Value::Array(b) => total_varlen_bytes += b.len(),
            Value::Decimal(d) if d.to_bytes_16().is_none() => {
                has_long_number = true;
                total_varlen_bytes += d.to_bytes().len();
            }
            _ => {}
        }
    }

    let compact_i32 = all_i64_fit_i32;
    let eff_fixed_len = if compact_i32 {
        schema.compact_fixed_area_len
    } else {
        schema.fixed_area_len
    };
    let eff_body_min = if compact_i32 {
        schema.compact_body_min_len
    } else {
        schema.body_min_len
    };
    let eff_body_min_large = if compact_i32 {
        schema.compact_body_min_len_large
    } else {
        schema.body_min_len_large
    };

    // Then the text is everything after the other columns, where long numbers would be too.
    let implicit_varlen = schema.varlen_count == 1 && !has_long_number;
    let large_varlen = !implicit_varlen && (eff_body_min + total_varlen_bytes > u16::MAX as usize);
    let frozen = xmin == 0 && xmax == 0;
    let wide_txn = !frozen && (xmin > u32::MAX as u64 || xmax > u32::MAX as u64);
    let has_xmax = !frozen && xmax != 0;

    let mut flags = 0u8;
    if large_varlen {
        flags |= ROW_FLAG_LARGE_VARLEN;
    }
    if has_xmax {
        flags |= ROW_FLAG_HAS_XMAX;
    }
    if wide_txn {
        flags |= ROW_FLAG_WIDE_TXN;
    }
    if has_nulls {
        flags |= ROW_FLAG_HAS_NULLS;
    }
    if compact_i32 {
        flags |= ROW_FLAG_COMPACT_I32;
    }
    if implicit_varlen {
        flags |= ROW_FLAG_IMPLICIT_VARLEN;
    }
    if frozen {
        flags |= ROW_FLAG_FROZEN;
    }

    let mvcc_len = row_mvcc_header_len(flags);
    let null_off = mvcc_len;
    let body_base = null_off + if has_nulls { schema.null_bitmap_len } else { 0 };
    let body_hdr_len = if implicit_varlen {
        eff_fixed_len
    } else if large_varlen {
        eff_body_min_large
    } else {
        eff_body_min
    };
    let prefix_len = body_base + body_hdr_len;

    out.clear();
    out.reserve(prefix_len + total_varlen_bytes);
    out.resize(prefix_len, 0);

    out[0] = flags;
    if !frozen {
        if wide_txn {
            out[1..9].copy_from_slice(&xmin.to_le_bytes());
            if has_xmax {
                out[9..17].copy_from_slice(&xmax.to_le_bytes());
            }
        } else {
            out[1..5].copy_from_slice(&(xmin as u32).to_le_bytes());
            if has_xmax {
                out[5..9].copy_from_slice(&(xmax as u32).to_le_bytes());
            }
        }
    }

    for (idx, (val, layout)) in values.iter().zip(&schema.layouts).enumerate() {
        if matches!(val, Value::Null) {
            let byte_idx = null_off + (idx >> 3);
            out[byte_idx] |= 1u8 << (idx & 7);
            continue;
        }

        match (layout.storage, layout.data_type, val) {
            (ColumnStorage::Fixed { offset, .. }, DataType::Bool, Value::Bool(b)) => {
                let rel = if compact_i32 { schema.compact_offsets[idx] } else { offset };
                out[body_base + rel] = *b as u8;
            }
            (ColumnStorage::Fixed { offset, .. }, DataType::Int64, Value::Int64(v)) => {
                if compact_i32 {
                    let off = body_base + schema.compact_offsets[idx];
                    out[off..off + 4].copy_from_slice(&(*v as i32).to_le_bytes());
                } else {
                    let off = body_base + offset;
                    out[off..off + 8].copy_from_slice(&v.to_le_bytes());
                }
            }
            (ColumnStorage::Fixed { offset, .. }, DataType::Float64, Value::Float64(v)) => {
                let rel = if compact_i32 { schema.compact_offsets[idx] } else { offset };
                let off = body_base + rel;
                out[off..off + 8].copy_from_slice(&v.to_le_bytes());
            }
            (ColumnStorage::Fixed { offset, .. }, DataType::Timestamp, Value::Timestamp(v)) => {
                let rel = if compact_i32 { schema.compact_offsets[idx] } else { offset };
                let off = body_base + rel;
                out[off..off + 8].copy_from_slice(&v.to_le_bytes());
            }
            (ColumnStorage::Fixed { offset, .. }, DataType::TimestampTz, Value::TimestampTz(v)) => {
                let rel = if compact_i32 { schema.compact_offsets[idx] } else { offset };
                let off = body_base + rel;
                out[off..off + 8].copy_from_slice(&v.to_le_bytes());
            }
            (ColumnStorage::Fixed { offset, .. }, DataType::TimestampSecs, Value::Timestamp(v)) => {
                let rel = if compact_i32 { schema.compact_offsets[idx] } else { offset };
                let off = body_base + rel;
                out[off..off + 8].copy_from_slice(&v.div_euclid(1_000_000).to_le_bytes());
            }
            (ColumnStorage::Fixed { offset, .. }, DataType::TimestampTzSecs, Value::TimestampTz(v)) => {
                let rel = if compact_i32 { schema.compact_offsets[idx] } else { offset };
                let off = body_base + rel;
                out[off..off + 8].copy_from_slice(&v.div_euclid(1_000_000).to_le_bytes());
            }
            (ColumnStorage::Fixed { offset, .. }, DataType::Interval, Value::Interval(v)) => {
                let rel = if compact_i32 { schema.compact_offsets[idx] } else { offset };
                let off = body_base + rel;
                out[off..off + 16].copy_from_slice(&v.to_bytes());
            }
            (ColumnStorage::Fixed { offset, .. }, DataType::Decimal, Value::Decimal(d)) => {
                let rel = if compact_i32 { schema.compact_offsets[idx] } else { offset };
                let off = body_base + rel;
                match d.to_bytes_16() {
                    Some(bytes) => out[off..off + 16].copy_from_slice(&bytes),
                    None => {
                        let (at, bytes) = ((out.len() - body_base) as u32, d.to_bytes());
                        out[off] = decimal::ELSEWHERE;
                        out[off + 4..off + 8].copy_from_slice(&at.to_le_bytes());
                        out[off + 8..off + 12].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
                        out.extend(bytes);
                    }
                }
            }
            (ColumnStorage::Fixed { offset, .. }, DataType::Date, Value::Date(d)) => {
                let rel = if compact_i32 { schema.compact_offsets[idx] } else { offset };
                let off = body_base + rel;
                out[off..off + 4].copy_from_slice(&d.to_le_bytes());
            }
            (ColumnStorage::Fixed { offset, .. }, DataType::Time, Value::Time(t)) => {
                let rel = if compact_i32 { schema.compact_offsets[idx] } else { offset };
                let off = body_base + rel;
                out[off..off + 8].copy_from_slice(&t.to_le_bytes());
            }
            (ColumnStorage::Fixed { offset, .. }, DataType::Uuid, Value::Uuid(u)) => {
                let rel = if compact_i32 { schema.compact_offsets[idx] } else { offset };
                let off = body_base + rel;
                out[off..off + 16].copy_from_slice(u);
            }
            (
                ColumnStorage::Varlen {
                    header_offset,
                    varlen_idx,
                },
                DataType::Text,
                Value::Text(s),
            ) => {
                if implicit_varlen {
                    out.extend_from_slice(s.as_bytes());
                } else {
                    let hdr_rel = if compact_i32 {
                        schema.compact_offsets[idx]
                    } else {
                        header_offset
                    };
                    write_varlen(
                        out,
                        body_base,
                        eff_fixed_len,
                        hdr_rel,
                        varlen_idx,
                        large_varlen,
                        s.as_bytes(),
                    );
                }
            }
            (
                ColumnStorage::Varlen {
                    header_offset,
                    varlen_idx,
                },
                DataType::Blob,
                Value::Blob(b),
            ) => {
                if implicit_varlen {
                    out.extend_from_slice(b.as_slice());
                } else {
                    let hdr_rel = if compact_i32 {
                        schema.compact_offsets[idx]
                    } else {
                        header_offset
                    };
                    write_varlen(
                        out,
                        body_base,
                        eff_fixed_len,
                        hdr_rel,
                        varlen_idx,
                        large_varlen,
                        b.as_slice(),
                    );
                }
            }
            (
                ColumnStorage::Varlen {
                    header_offset,
                    varlen_idx,
                },
                DataType::Jsonb,
                Value::Jsonb(b),
            ) => {
                if implicit_varlen {
                    out.extend_from_slice(b.as_slice());
                } else {
                    let hdr_rel = if compact_i32 {
                        schema.compact_offsets[idx]
                    } else {
                        header_offset
                    };
                    write_varlen(
                        out,
                        body_base,
                        eff_fixed_len,
                        hdr_rel,
                        varlen_idx,
                        large_varlen,
                        b.as_slice(),
                    );
                }
            }
            (
                ColumnStorage::Varlen {
                    header_offset,
                    varlen_idx,
                },
                DataType::Array,
                Value::Array(b),
            ) => {
                if implicit_varlen {
                    out.extend_from_slice(b.as_slice());
                } else {
                    let hdr_rel = if compact_i32 {
                        schema.compact_offsets[idx]
                    } else {
                        header_offset
                    };
                    write_varlen(
                        out,
                        body_base,
                        eff_fixed_len,
                        hdr_rel,
                        varlen_idx,
                        large_varlen,
                        b.as_slice(),
                    );
                }
            }
            (_, expected, actual) => {
                return Err(DovetailError::TypeMismatch {
                    expected: expected.to_string(),
                    actual: format!("{:?}", actual.data_type()),
                });
            }
        }
    }

    Ok(())
}

#[inline]
fn write_varlen(
    out: &mut Vec<u8>,
    body_base: usize,
    varlen_area_rel: usize,
    small_header_rel: usize,
    varlen_idx: usize,
    large_varlen: bool,
    bytes: &[u8],
) {
    let rel_off = out.len() - body_base;
    out.extend_from_slice(bytes);
    if !large_varlen {
        let slot = body_base + small_header_rel;
        out[slot..slot + 2].copy_from_slice(&(rel_off as u16).to_le_bytes());
        out[slot + 2..slot + 4].copy_from_slice(&(bytes.len() as u16).to_le_bytes());
    } else {
        let slot = body_base + varlen_area_rel + varlen_idx * 8;
        out[slot..slot + 4].copy_from_slice(&(rel_off as u32).to_le_bytes());
        out[slot + 4..slot + 8].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
    }
}

/// Zero-copy row accessor providing O(1) column reads directly from Compact Row v3 bytes.
#[derive(Clone, Copy)]
pub struct RowView<'a> {
    data: &'a [u8],
    schema: &'a TableSchema,
    xmin: TxnId,
    xmax: TxnId,
    null_off: usize,
    body_base: usize,
    eff_fixed_len: usize,
    has_nulls: bool,
    large_varlen: bool,
    compact_i32: bool,
    implicit_varlen: bool,
}

impl<'a> RowView<'a> {
    #[inline]
    pub fn new(data: &'a [u8], schema: &'a TableSchema) -> Result<Self> {
        if data.is_empty() {
            return Err(DovetailError::Corruption("Row buffer is empty".into()));
        }
        let flags = data[0];
        let compact_i32 = (flags & ROW_FLAG_COMPACT_I32) != 0;
        let implicit_varlen = (flags & ROW_FLAG_IMPLICIT_VARLEN) != 0;
        let frozen = (flags & ROW_FLAG_FROZEN) != 0;
        let eff_fixed_len = if compact_i32 {
            schema.compact_fixed_area_len
        } else {
            schema.fixed_area_len
        };

        // Fast path: live or frozen row with no NULLs, no xmax, no wide txn, no large varlen!
        if (flags & (ROW_FLAG_LARGE_VARLEN | ROW_FLAG_HAS_XMAX | ROW_FLAG_WIDE_TXN | ROW_FLAG_HAS_NULLS)) == 0 {
            let mvcc_len = if frozen { 1 } else { 5 };
            let body_min = if implicit_varlen {
                eff_fixed_len
            } else if compact_i32 {
                schema.compact_body_min_len
            } else {
                schema.body_min_len
            };
            if data.len() < mvcc_len + body_min {
                return Err(DovetailError::Corruption(format!(
                    "Row buffer too small: {} < {}",
                    data.len(),
                    mvcc_len + body_min
                )));
            }
            let xmin = if frozen {
                0
            } else {
                u32::from_le_bytes(data[1..5].try_into().unwrap()) as u64
            };
            return Ok(Self {
                data,
                schema,
                xmin,
                xmax: 0,
                null_off: mvcc_len,
                body_base: mvcc_len,
                eff_fixed_len,
                has_nulls: false,
                large_varlen: false,
                compact_i32,
                implicit_varlen,
            });
        }

        Self::with_more(data, schema)
    }

    /// Rows with NULLs, with an `xmax` or with long headers.
    fn with_more(data: &'a [u8], schema: &'a TableSchema) -> Result<Self> {
        let flags = data[0];
        let compact_i32 = (flags & ROW_FLAG_COMPACT_I32) != 0;
        let implicit_varlen = (flags & ROW_FLAG_IMPLICIT_VARLEN) != 0;
        let frozen = (flags & ROW_FLAG_FROZEN) != 0;
        let eff_fixed_len = if compact_i32 { schema.compact_fixed_area_len } else { schema.fixed_area_len };
        let wide = !frozen && (flags & ROW_FLAG_WIDE_TXN) != 0;
        let has_xmax = !frozen && (flags & ROW_FLAG_HAS_XMAX) != 0;
        let has_nulls = (flags & ROW_FLAG_HAS_NULLS) != 0;
        let large_varlen = !implicit_varlen && (flags & ROW_FLAG_LARGE_VARLEN) != 0;
        let mvcc_len = row_mvcc_header_len(flags);
        let body_base = mvcc_len + if has_nulls { schema.null_bitmap_len } else { 0 };
        let body_min = if implicit_varlen {
            eff_fixed_len
        } else if large_varlen {
            if compact_i32 {
                schema.compact_body_min_len_large
            } else {
                schema.body_min_len_large
            }
        } else if compact_i32 {
            schema.compact_body_min_len
        } else {
            schema.body_min_len
        };
        if data.len() < body_base + body_min {
            return Err(DovetailError::Corruption(format!(
                "Row buffer too small: {} < {}",
                data.len(),
                body_base + body_min
            )));
        }
        let (xmin, xmax) = if frozen {
            (0, 0)
        } else if !wide {
            let x1 = u32::from_le_bytes(data[1..5].try_into().unwrap()) as u64;
            let x2 = if has_xmax {
                u32::from_le_bytes(data[5..9].try_into().unwrap()) as u64
            } else {
                0
            };
            (x1, x2)
        } else {
            let x1 = u64::from_le_bytes(data[1..9].try_into().unwrap());
            let x2 = if has_xmax {
                u64::from_le_bytes(data[9..17].try_into().unwrap())
            } else {
                0
            };
            (x1, x2)
        };
        Ok(Self {
            data,
            schema,
            xmin,
            xmax,
            null_off: mvcc_len,
            body_base,
            eff_fixed_len,
            has_nulls,
            large_varlen,
            compact_i32,
            implicit_varlen,
        })
    }

    #[inline]
    pub fn xmin(&self) -> TxnId {
        self.xmin
    }

    #[inline]
    pub fn xmax(&self) -> TxnId {
        self.xmax
    }

    #[inline]
    pub fn is_null(&self, col_idx: usize) -> bool {
        if !self.has_nulls {
            return false;
        }
        let byte_idx = self.null_off + (col_idx >> 3);
        (self.data[byte_idx] & (1u8 << (col_idx & 7))) != 0
    }

    #[inline]
    fn fixed_offset(&self, col_idx: usize, std_offset: usize) -> usize {
        self.body_base
            + if self.compact_i32 {
                self.schema.compact_offsets[col_idx]
            } else {
                std_offset
            }
    }

    #[inline]
    pub fn get_i64(&self, col_idx: usize) -> Option<i64> {
        if self.is_null(col_idx) {
            return None;
        }
        let layout = self.schema.layouts[col_idx];
        if let ColumnStorage::Fixed { offset, .. } = layout.storage {
            if self.compact_i32 && layout.data_type == DataType::Int64 {
                let off = self.body_base + self.schema.compact_offsets[col_idx];
                return Some(i32::from_le_bytes(
                    self.data[off..off + 4].try_into().unwrap(),
                ) as i64);
            }
            let off = self.fixed_offset(col_idx, offset);
            Some(i64::from_le_bytes(
                self.data[off..off + 8].try_into().unwrap(),
            ))
        } else {
            None
        }
    }

    #[inline]
    pub fn get_f64(&self, col_idx: usize) -> Option<f64> {
        if self.is_null(col_idx) {
            return None;
        }
        if let ColumnStorage::Fixed { offset, .. } = self.schema.layouts[col_idx].storage {
            let off = self.fixed_offset(col_idx, offset);
            Some(f64::from_le_bytes(
                self.data[off..off + 8].try_into().unwrap(),
            ))
        } else {
            None
        }
    }

    #[inline]
    pub fn get_bool(&self, col_idx: usize) -> Option<bool> {
        if self.is_null(col_idx) {
            return None;
        }
        if let ColumnStorage::Fixed { offset, .. } = self.schema.layouts[col_idx].storage {
            let off = self.fixed_offset(col_idx, offset);
            Some(self.data[off] != 0)
        } else {
            None
        }
    }

    #[inline]
    fn resolve_varlen(&self, col_idx: usize, header_offset: usize, varlen_idx: usize) -> &'a [u8] {
        if self.implicit_varlen {
            return &self.data[self.body_base + self.eff_fixed_len..];
        }
        if !self.large_varlen {
            let rel_hdr = if self.compact_i32 {
                self.schema.compact_offsets[col_idx]
            } else {
                header_offset
            };
            let slot = self.body_base + rel_hdr;
            let rel = u16::from_le_bytes(self.data[slot..slot + 2].try_into().unwrap()) as usize;
            let len = u16::from_le_bytes(self.data[slot + 2..slot + 4].try_into().unwrap()) as usize;
            let start = self.body_base + rel;
            &self.data[start..start + len]
        } else {
            let slot = self.body_base + self.eff_fixed_len + varlen_idx * 8;
            let rel = u32::from_le_bytes(self.data[slot..slot + 4].try_into().unwrap()) as usize;
            let len = u32::from_le_bytes(self.data[slot + 4..slot + 8].try_into().unwrap()) as usize;
            let start = self.body_base + rel;
            &self.data[start..start + len]
        }
    }

    #[inline]
    pub fn get_bytes(&self, col_idx: usize) -> Option<&'a [u8]> {
        if self.is_null(col_idx) {
            return None;
        }
        if let ColumnStorage::Varlen {
            header_offset,
            varlen_idx,
        } = self.schema.layouts[col_idx].storage
        {
            Some(self.resolve_varlen(col_idx, header_offset, varlen_idx))
        } else {
            None
        }
    }

    #[inline]
    pub fn get_str(&self, col_idx: usize) -> Option<&'a str> {
        self.get_bytes(col_idx)
            .and_then(|b| std::str::from_utf8(b).ok())
    }

    #[inline]
    pub fn eq_str(&self, col_idx: usize, probe: &str) -> bool {
        if self.is_null(col_idx) {
            return false;
        }
        if let ColumnStorage::Varlen {
            header_offset,
            varlen_idx,
        } = self.schema.layouts[col_idx].storage
        {
            self.resolve_varlen(col_idx, header_offset, varlen_idx) == probe.as_bytes()
        } else {
            false
        }
    }

    #[inline]
    pub fn get_value(&self, col_idx: usize) -> ValueRef<'a> {
        if self.is_null(col_idx) {
            return ValueRef::Null;
        }
        let layout = self.schema.layouts[col_idx];
        match (layout.data_type, layout.storage) {
            (DataType::Bool, ColumnStorage::Fixed { offset, .. }) => {
                ValueRef::Bool(self.data[self.fixed_offset(col_idx, offset)] != 0)
            }
            (DataType::Int64, ColumnStorage::Fixed { offset, .. }) => {
                if self.compact_i32 {
                    let off = self.body_base + self.schema.compact_offsets[col_idx];
                    ValueRef::Int64(i32::from_le_bytes(
                        self.data[off..off + 4].try_into().unwrap(),
                    ) as i64)
                } else {
                    let off = self.body_base + offset;
                    ValueRef::Int64(i64::from_le_bytes(
                        self.data[off..off + 8].try_into().unwrap(),
                    ))
                }
            }
            (DataType::Float64, ColumnStorage::Fixed { offset, .. }) => {
                let off = self.fixed_offset(col_idx, offset);
                ValueRef::Float64(f64::from_le_bytes(
                    self.data[off..off + 8].try_into().unwrap(),
                ))
            }
            (DataType::Timestamp, ColumnStorage::Fixed { offset, .. }) => {
                let off = self.fixed_offset(col_idx, offset);
                ValueRef::Timestamp(i64::from_le_bytes(
                    self.data[off..off + 8].try_into().unwrap(),
                ))
            }
            (DataType::TimestampTz, ColumnStorage::Fixed { offset, .. }) => {
                let off = self.fixed_offset(col_idx, offset);
                ValueRef::TimestampTz(i64::from_le_bytes(
                    self.data[off..off + 8].try_into().unwrap(),
                ))
            }
            (DataType::TimestampSecs, ColumnStorage::Fixed { offset, .. }) => {
                let off = self.fixed_offset(col_idx, offset);
                let seconds = i64::from_le_bytes(self.data[off..off + 8].try_into().unwrap());
                ValueRef::Timestamp(seconds.saturating_mul(1_000_000))
            }
            (DataType::TimestampTzSecs, ColumnStorage::Fixed { offset, .. }) => {
                let off = self.fixed_offset(col_idx, offset);
                let seconds = i64::from_le_bytes(self.data[off..off + 8].try_into().unwrap());
                ValueRef::TimestampTz(seconds.saturating_mul(1_000_000))
            }
            (DataType::Interval, ColumnStorage::Fixed { offset, .. }) => {
                let off = self.fixed_offset(col_idx, offset);
                ValueRef::Interval(Interval::from_bytes(self.data[off..off + 16].try_into().unwrap()))
            }
            (DataType::Decimal, ColumnStorage::Fixed { offset, .. }) => {
                let off = self.fixed_offset(col_idx, offset);
                let slot: &[u8; 16] = self.data[off..off + 16].try_into().unwrap();
                if slot[0] != decimal::ELSEWHERE {
                    return ValueRef::Decimal(Decimal::from_bytes_16(slot));
                }
                let number = |at: usize| u32::from_le_bytes(slot[at..at + 4].try_into().unwrap()) as usize;
                let start = self.body_base + number(4);
                // Only a broken page can hold something that is not a number.
                ValueRef::Decimal(Decimal::from_bytes(&self.data[start..start + number(8)]).unwrap_or(Decimal::NAN))
            }
            (DataType::Date, ColumnStorage::Fixed { offset, .. }) => {
                let off = self.fixed_offset(col_idx, offset);
                ValueRef::Date(i32::from_le_bytes(
                    self.data[off..off + 4].try_into().unwrap(),
                ))
            }
            (DataType::Time, ColumnStorage::Fixed { offset, .. }) => {
                let off = self.fixed_offset(col_idx, offset);
                ValueRef::Time(i64::from_le_bytes(
                    self.data[off..off + 8].try_into().unwrap(),
                ))
            }
            (DataType::Uuid, ColumnStorage::Fixed { offset, .. }) => {
                let off = self.fixed_offset(col_idx, offset);
                let mut u = [0u8; 16];
                u.copy_from_slice(&self.data[off..off + 16]);
                ValueRef::Uuid(u)
            }
            (
                DataType::Text,
                ColumnStorage::Varlen {
                    header_offset,
                    varlen_idx,
                },
            ) => {
                let bytes = self.resolve_varlen(col_idx, header_offset, varlen_idx);
                ValueRef::Text(std::str::from_utf8(bytes).unwrap_or(""))
            }
            (
                DataType::Blob,
                ColumnStorage::Varlen {
                    header_offset,
                    varlen_idx,
                },
            ) => ValueRef::Blob(self.resolve_varlen(col_idx, header_offset, varlen_idx)),
            (
                DataType::Jsonb,
                ColumnStorage::Varlen {
                    header_offset,
                    varlen_idx,
                },
            ) => ValueRef::Jsonb(self.resolve_varlen(col_idx, header_offset, varlen_idx)),
            (
                DataType::Array,
                ColumnStorage::Varlen {
                    header_offset,
                    varlen_idx,
                },
            ) => ValueRef::Array(self.resolve_varlen(col_idx, header_offset, varlen_idx)),
            _ => ValueRef::Null,
        }
    }

    pub fn decode_all(&self) -> Vec<Value> {
        (0..self.schema.columns.len())
            .map(|i| self.get_value(i).to_owned())
            .collect()
    }

    /// `decode_all` into the values of another row of the table, whose memory is used again. Columns
    /// marked in `keep` stay as they are, unless `row` is empty.
    pub fn decode_into(&self, row: &mut Vec<Value>, keep: &[bool]) {
        if row.len() != self.schema.columns.len() {
            *row = self.decode_all();
            return;
        }
        for (i, value) in row.iter_mut().enumerate().filter(|(i, _)| !keep[*i]) {
            match (value, self.get_value(i)) {
                (Value::Text(old), ValueRef::Text(new)) => new.clone_into(old),
                (Value::Blob(old), ValueRef::Blob(new))
                | (Value::Jsonb(old), ValueRef::Jsonb(new))
                | (Value::Array(old), ValueRef::Array(new)) => new.clone_into(old),
                (value, new) => *value = new.to_owned(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dovetail_common::ColumnDef;

    #[test]
    fn i64_key_preserves_signed_order() {
        let vals = [i64::MIN, -1_000_000, -1, 0, 1, 42, i64::MAX];
        let encoded: Vec<[u8; 8]> = vals.iter().map(|&v| encode_i64_key(v)).collect();
        for w in encoded.windows(2) {
            assert!(w[0] < w[1]);
        }
        for (&orig, enc) in vals.iter().zip(&encoded) {
            assert_eq!(decode_i64_key(enc), orig);
        }
    }

    #[test]
    fn encode_decode_row_with_inline_and_out_of_line_german_strings() {
        let schema = TableSchema::new(
            1,
            "users",
            vec![
                ColumnDef::new("id", DataType::Int64, false),
                ColumnDef::new("name", DataType::Text, false),
                ColumnDef::new("bio", DataType::Text, true),
                ColumnDef::new("score", DataType::Float64, true),
            ],
            0,
        )
        .unwrap();

        let mut buf = Vec::new();
        encode_row(
            &schema,
            10,
            0,
            &[
                Value::Int64(99),
                Value::Text("Ada".into()),
                Value::Text("A significantly longer biography exceeding twelve bytes".into()),
                Value::Null,
            ],
            &mut buf,
        )
        .unwrap();

        let view = RowView::new(&buf, &schema).unwrap();
        assert_eq!(view.xmin(), 10);
        assert_eq!(view.xmax(), 0);
        assert_eq!(view.get_i64(0), Some(99));
        assert_eq!(view.get_str(1), Some("Ada"));
        assert!(view.eq_str(1, "Ada"));
        assert!(!view.eq_str(1, "Bob"));
        assert_eq!(
            view.get_str(2),
            Some("A significantly longer biography exceeding twelve bytes")
        );
        assert!(view.eq_str(
            2,
            "A significantly longer biography exceeding twelve bytes"
        ));
        assert!(view.is_null(3));
        assert_eq!(view.get_f64(3), None);

        // Verify tombstone rewrite preserves body and sets xmax cleanly!
        let tomb = tombstone_row_bytes(&buf, 42);
        let tv = RowView::new(&tomb, &schema).unwrap();
        assert_eq!(tv.xmin(), 10);
        assert_eq!(tv.xmax(), 42);
        assert_eq!(tv.get_i64(0), Some(99));
        assert_eq!(tv.get_str(1), Some("Ada"));
        assert_eq!(
            tv.get_str(2),
            Some("A significantly longer biography exceeding twelve bytes")
        );
        assert!(tv.is_null(3));
    }

    #[test]
    fn compact_row_v3_i32_implicit_varlen_frozen_and_patch() {
        let schema = TableSchema::new(
            2,
            "items",
            vec![
                ColumnDef::new("id", DataType::Int64, false),
                ColumnDef::new("user_id", DataType::Int64, false),
                ColumnDef::new("score", DataType::Int64, true),
                ColumnDef::new("payload", DataType::Text, true),
            ],
            0,
        )
        .unwrap();

        // 1. Live compact row: 5B MVCC + 3*4B compact i32 + 0B implicit varlen slot + 5B payload = 22B!
        let mut buf = Vec::new();
        encode_row(
            &schema,
            7,
            0,
            &[
                Value::Int64(100),
                Value::Int64(42),
                Value::Int64(-999),
                Value::Text("hello".into()),
            ],
            &mut buf,
        )
        .unwrap();
        assert_eq!(buf.len(), 22);
        assert_ne!(buf[0] & ROW_FLAG_COMPACT_I32, 0);
        assert_ne!(buf[0] & ROW_FLAG_IMPLICIT_VARLEN, 0);

        let v = RowView::new(&buf, &schema).unwrap();
        assert_eq!(v.get_i64(0), Some(100));
        assert_eq!(v.get_i64(1), Some(42));
        assert_eq!(v.get_i64(2), Some(-999));
        assert_eq!(v.get_str(3), Some("hello"));

        // 2. In-place patch works on compact i32 rows when new value fits in i32,
        //    and declines gracefully when value exceeds i32!
        assert!(try_patch_fixed_i64_in_place(&mut buf, &schema, 9, &[(2, 16, Some(777))]));
        assert_eq!(RowView::new(&buf, &schema).unwrap().get_i64(2), Some(777));
        assert!(!try_patch_fixed_i64_in_place(
            &mut buf,
            &schema,
            10,
            &[(2, 16, Some(5_000_000_000))]
        ));

        // 3. Frozen rewrite shrinks 22B -> 18B (1B MVCC header!) and tombstoning expands back cleanly
        let mut frozen = Vec::new();
        rewrite_row_mvcc(&buf, 0, 0, &mut frozen);
        assert_eq!(frozen.len(), 18);
        assert_eq!(row_xmin_xmax(&frozen), Some((0, 0)));
        let fv = RowView::new(&frozen, &schema).unwrap();
        assert_eq!(fv.xmin(), 0);
        assert_eq!(fv.get_i64(2), Some(777));
        assert_eq!(fv.get_str(3), Some("hello"));

        let tomb = tombstone_row_bytes(&frozen, 55);
        let tv = RowView::new(&tomb, &schema).unwrap();
        assert_eq!(tv.xmin(), 0);
        assert_eq!(tv.xmax(), 55);
        assert_eq!(tv.get_str(3), Some("hello"));

        // 4. Huge i64 (> i32::MAX) + NULL single varlen column roundtrip cleanly
        encode_row(
            &schema,
            11,
            0,
            &[
                Value::Int64(101),
                Value::Int64(9_000_000_000),
                Value::Null,
                Value::Null,
            ],
            &mut buf,
        )
        .unwrap();
        assert_eq!(buf[0] & ROW_FLAG_COMPACT_I32, 0);
        let hv = RowView::new(&buf, &schema).unwrap();
        assert_eq!(hv.get_i64(1), Some(9_000_000_000));
        assert!(hv.is_null(2));
        assert!(hv.is_null(3));
        assert_eq!(hv.get_str(3), None);
    }
}
