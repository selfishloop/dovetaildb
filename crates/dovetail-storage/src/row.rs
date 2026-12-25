use dovetail_common::{
    decimal, ColumnStorage, DataType, Decimal, DovetailError, Interval, NarrowPlace, Result, TableSchema, TxnId, Value, ValueRef,
};

use crate::narrow::{self, Parts};

/// Compact Row v3 header flags (stored at byte 0 of every row):
/// - Bit 0 (`0x01`): `LARGE_VARLEN` — varlen slots are 8B `[rel_off: u32, len: u32]` (rows > 64 KiB) instead of 4B `[u16, u16]`
/// - Bit 1 (`0x02`): `HAS_XMAX` — `xmax` follows `xmin` (0 bytes for live rows!)
/// - Bit 2 (`0x04`): `WIDE_TXN` — `xmin` (and optional `xmax`) are 8B `u64` instead of 4B `u32`
/// - Bit 3 (`0x08`): `HAS_NULLS` — null bitmap (`schema.null_bitmap_len` bytes) precedes `body_base`
/// - Bit 4 (`0x10`): `COMPACT_I32` — all `Int64` columns fit in `i32` and use 4B fixed offsets (`schema.compact_offsets`)
/// - Bit 5 (`0x20`): `IMPLICIT_VARLEN` — single-varlen schema omits the 4B `[rel_off, len]` slot (bytes live at `body_base + eff_fixed_area_len..`)
/// - Bit 6 (`0x40`): `FROZEN` — everybody sees that the row was created: `xmin` is 0 and has no bytes
/// - Bit 7 (`0x80`): `NARROW` — the body is that of the module `narrow`, where bit 0 means that the ends of
///   columns have 2 bytes and bits 4 and 5 are not used
pub const ROW_FLAG_LARGE_VARLEN: u8 = 0x01;
pub const ROW_FLAG_HAS_XMAX: u8 = 0x02;
pub const ROW_FLAG_WIDE_TXN: u8 = 0x04;
pub const ROW_FLAG_HAS_NULLS: u8 = 0x08;
pub const ROW_FLAG_COMPACT_I32: u8 = 0x10;
pub const ROW_FLAG_IMPLICIT_VARLEN: u8 = 0x20;
pub const ROW_FLAG_FROZEN: u8 = 0x40;
pub const ROW_FLAG_NARROW: u8 = 0x80;

const ROW_BODY_PRESERVE_MASK: u8 =
    ROW_FLAG_LARGE_VARLEN | ROW_FLAG_HAS_NULLS | ROW_FLAG_COMPACT_I32 | ROW_FLAG_IMPLICIT_VARLEN | ROW_FLAG_NARROW;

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

/// Returns byte length of `[flags + optional xmin + optional xmax]` header.
#[inline]
pub const fn row_mvcc_header_len(flags: u8) -> usize {
    if (flags & ROW_FLAG_FROZEN) != 0 {
        match flags & (ROW_FLAG_HAS_XMAX | ROW_FLAG_WIDE_TXN) {
            0 => 1,
            ROW_FLAG_HAS_XMAX => 5,
            _ => 9,
        }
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
        return match row_mvcc_header_len(flags) {
            1 => Some((0, 0)),
            5 => Some((0, u32::from_le_bytes(data.get(1..5)?.try_into().unwrap()) as u64)),
            _ => Some((0, u64::from_le_bytes(data.get(1..9)?.try_into().unwrap()))),
        };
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
    let has_xmin = new_xmin != 0;
    if has_xmax {
        new_flags |= ROW_FLAG_HAS_XMAX;
    }
    if !has_xmin {
        new_flags |= ROW_FLAG_FROZEN;
    }
    if wide {
        new_flags |= ROW_FLAG_WIDE_TXN;
    }

    let new_hdr_len = row_mvcc_header_len(new_flags);
    out.clear();
    out.reserve(new_hdr_len + tail.len());
    out.push(new_flags);
    if wide {
        if has_xmin {
            out.extend_from_slice(&new_xmin.to_le_bytes());
        }
        if has_xmax {
            out.extend_from_slice(&new_xmax.to_le_bytes());
        }
    } else {
        if has_xmin {
            out.extend_from_slice(&(new_xmin as u32).to_le_bytes());
        }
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

/// Encodes a row into `out`: narrow if possible, else in the wide form.
pub fn encode_row(schema: &TableSchema, xmin: TxnId, xmax: TxnId, values: &[Value], out: &mut Vec<u8>) -> Result<()> {
    if xmax == 0 && values.len() == schema.columns.len() {
        out.clear();
        // Enough for most rows, so that the buffer does not have to grow.
        out.reserve(48 + 16 * values.len());
        if xmin == 0 {
            out.push(ROW_FLAG_FROZEN);
        } else if let Ok(xmin) = u32::try_from(xmin) {
            out.push(0);
            out.extend_from_slice(&xmin.to_le_bytes());
        } else {
            out.push(ROW_FLAG_WIDE_TXN);
            out.extend_from_slice(&xmin.to_le_bytes());
        }
        if narrow::encode(schema, values, out)? {
            return Ok(());
        }
    }
    encode_wide(schema, xmin, xmax, values, out)
}

/// The form of rows in files of earlier versions, and still of rows with more than 64 KiB or very long
/// numbers. DovetailDB Compact Row v3:
/// - `0`: `flags` (1B: `LARGE_VARLEN | HAS_XMAX | WIDE_TXN | HAS_NULLS | COMPACT_I32 | IMPLICIT_VARLEN | FROZEN`)
/// - `1..hdr_len`: optional `xmin` (0B frozen, 4B or 8B) + optional `xmax` (0B when 0, else 4B or 8B)
/// - optional `null_bitmap` (0B when no NULLs!)
/// - `body_base..`: tightly packed fixed columns (4B `i32` when `COMPACT_I32`!) + optional varlen slots (0B when single-varlen `IMPLICIT_VARLEN`!) + varlen payload arena
pub(crate) fn encode_wide(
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

/// Reads the columns of an encoded row where they are.
#[derive(Clone, Copy)]
pub struct RowView<'a> {
    data: &'a [u8],
    schema: &'a TableSchema,
    xmin: TxnId,
    xmax: TxnId,
    flags: u8,
    /// Where the bitmap of NULLs begins, if there is one, and what follows it.
    null_off: u32,
    body_base: u32,
    /// The size of the fixed area of rows that are not narrow.
    eff_fixed_len: u32,
    /// Only for narrow rows.
    parts: Parts,
}

#[cold]
fn too_small(len: usize) -> DovetailError {
    DovetailError::Corruption(format!("Row buffer too small: {len}"))
}

impl<'a> RowView<'a> {
    #[inline(always)]
    pub fn new(data: &'a [u8], schema: &'a TableSchema) -> Result<Self> {
        // Nearly all rows: narrow, not deleted and without NULLs.
        if data.len() >= 5 && data[0] & !ROW_FLAG_LARGE_VARLEN == ROW_FLAG_NARROW {
            let xmin = u32::from_le_bytes([data[1], data[2], data[3], data[4]]) as u64;
            let parts = Parts::new(data, schema, 5)?;
            return Ok(Self { data, schema, xmin, xmax: 0, flags: data[0], null_off: 5, body_base: 5, eff_fixed_len: 0, parts });
        }
        Self::with_more(data, schema)
    }

    #[inline(never)]
    fn with_more(data: &'a [u8], schema: &'a TableSchema) -> Result<Self> {
        let (Some(&flags), Some((xmin, xmax))) = (data.first(), row_xmin_xmax(data)) else {
            return Err(too_small(data.len()));
        };
        let null_off = row_mvcc_header_len(flags);
        let body_base = null_off + if (flags & ROW_FLAG_HAS_NULLS) != 0 { schema.null_bitmap_len } else { 0 };
        let mut view = Self {
            data,
            schema,
            xmin,
            xmax,
            flags,
            null_off: null_off as u32,
            body_base: body_base as u32,
            eff_fixed_len: 0,
            parts: Parts::default(),
        };
        if view.is_narrow() {
            view.parts = Parts::new(data, schema, body_base)?;
            return Ok(view);
        }
        let (fixed_len, body_min, body_min_large) = if view.compact_i32() {
            (schema.compact_fixed_area_len, schema.compact_body_min_len, schema.compact_body_min_len_large)
        } else {
            (schema.fixed_area_len, schema.body_min_len, schema.body_min_len_large)
        };
        view.eff_fixed_len = fixed_len as u32;
        let body_min = match () {
            _ if view.implicit_varlen() => fixed_len,
            _ if view.large_varlen() => body_min_large,
            _ => body_min,
        };
        if data.len() < body_base + body_min { Err(too_small(data.len())) } else { Ok(view) }
    }

    /// Adds this row as a new version by `xmin` to `out`, with other values in some columns. Returns false
    /// and adds nothing if that is not simple: only numbers that keep their size can be replaced.
    pub fn push_changed<'v>(&self, xmin: TxnId, changes: impl Iterator<Item = (usize, &'v Value)>, out: &mut Vec<u8>) -> bool {
        let Ok(xmin) = u32::try_from(xmin) else { return false };
        if !self.is_narrow() || xmin == 0 {
            return false;
        }
        let start = out.len();
        out.push(self.flags & (ROW_FLAG_NARROW | ROW_FLAG_HAS_NULLS | ROW_FLAG_LARGE_VARLEN));
        out.extend_from_slice(&xmin.to_le_bytes());
        out.extend_from_slice(&self.data[self.null_off as usize..]);
        let sizes_at = 5 + self.body_base() - self.null_off as usize;
        for (column, value) in changes {
            let is_done = match (self.schema.narrow[column], value, self.schema.layouts[column].data_type) {
                (NarrowPlace::Number(n), Value::Int64(_), DataType::Int64) | (NarrowPlace::Number(n), Value::Float64(_), DataType::Float64) => {
                    !self.is_null(column) && narrow::replace_number(&mut out[start..], self.schema, sizes_at, n, value)
                }
                _ => false,
            };
            if !is_done {
                out.truncate(start);
                return false;
            }
        }
        true
    }

    #[inline]
    fn is_narrow(&self) -> bool {
        (self.flags & ROW_FLAG_NARROW) != 0
    }

    fn compact_i32(&self) -> bool {
        (self.flags & ROW_FLAG_COMPACT_I32) != 0
    }

    fn implicit_varlen(&self) -> bool {
        (self.flags & ROW_FLAG_IMPLICIT_VARLEN) != 0
    }

    fn large_varlen(&self) -> bool {
        (self.flags & ROW_FLAG_LARGE_VARLEN) != 0
    }

    #[inline]
    fn body_base(&self) -> usize {
        self.body_base as usize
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
        if (self.flags & ROW_FLAG_HAS_NULLS) == 0 {
            return false;
        }
        let byte_idx = self.null_off as usize + (col_idx >> 3);
        (self.data[byte_idx] & (1u8 << (col_idx & 7))) != 0
    }

    #[inline]
    fn fixed_offset(&self, col_idx: usize, std_offset: usize) -> usize {
        if let (true, NarrowPlace::Fixed(offset)) = (self.is_narrow(), self.schema.narrow[col_idx]) {
            return self.parts.fixed(self.schema) + offset;
        }
        self.body_base()
            + if self.compact_i32() {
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
        if let (true, NarrowPlace::Number(n)) = (self.is_narrow(), self.schema.narrow[col_idx]) {
            return (self.schema.layouts[col_idx].data_type == DataType::Int64).then(|| self.parts.int(self.data, self.body_base(), n));
        }
        let layout = self.schema.layouts[col_idx];
        if let ColumnStorage::Fixed { offset, .. } = layout.storage {
            if self.compact_i32() && layout.data_type == DataType::Int64 {
                let off = self.body_base() + self.schema.compact_offsets[col_idx];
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
        if let (true, NarrowPlace::Number(n)) = (self.is_narrow(), self.schema.narrow[col_idx]) {
            return (self.schema.layouts[col_idx].data_type == DataType::Float64).then(|| self.parts.float(self.data, self.body_base(), n));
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
        if self.is_narrow() {
            return self.parts.varlen(self.data, varlen_idx, self.schema.varlen_count);
        }
        if self.implicit_varlen() {
            return &self.data[self.body_base() + self.eff_fixed_len as usize..];
        }
        if !self.large_varlen() {
            let rel_hdr = if self.compact_i32() {
                self.schema.compact_offsets[col_idx]
            } else {
                header_offset
            };
            let slot = self.body_base() + rel_hdr;
            let rel = u16::from_le_bytes(self.data[slot..slot + 2].try_into().unwrap()) as usize;
            let len = u16::from_le_bytes(self.data[slot + 2..slot + 4].try_into().unwrap()) as usize;
            let start = self.body_base() + rel;
            &self.data[start..start + len]
        } else {
            let slot = self.body_base() + self.eff_fixed_len as usize + varlen_idx * 8;
            let rel = u32::from_le_bytes(self.data[slot..slot + 4].try_into().unwrap()) as usize;
            let len = u32::from_le_bytes(self.data[slot + 4..slot + 8].try_into().unwrap()) as usize;
            let start = self.body_base() + rel;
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

    #[inline(always)]
    pub fn get_value(&self, col_idx: usize) -> ValueRef<'a> {
        if self.is_null(col_idx) {
            return ValueRef::Null;
        }
        if self.is_narrow() {
            match self.schema.narrow[col_idx] {
                NarrowPlace::Number(n) if self.schema.layouts[col_idx].data_type == DataType::Int64 => {
                    return ValueRef::Int64(self.parts.int(self.data, self.body_base(), n));
                }
                NarrowPlace::Number(n) => return ValueRef::Float64(self.parts.float(self.data, self.body_base(), n)),
                NarrowPlace::Decimal(n) => {
                    let sizes_at = self.body_base() + self.schema.narrow_decimal_sizes_at;
                    return ValueRef::Decimal(self.parts.decimal(self.data, sizes_at, n));
                }
                _ => {}
            }
        }
        self.get_other(col_idx)
    }

    /// The value of a column that is not NULL, and not a number in a narrow row.
    #[inline(never)]
    fn get_other(&self, col_idx: usize) -> ValueRef<'a> {
        let layout = self.schema.layouts[col_idx];
        match (layout.data_type, layout.storage) {
            (DataType::Bool, ColumnStorage::Fixed { offset, .. }) => {
                ValueRef::Bool(self.data[self.fixed_offset(col_idx, offset)] != 0)
            }
            (DataType::Int64, ColumnStorage::Fixed { offset, .. }) => {
                if self.compact_i32() {
                    let off = self.body_base() + self.schema.compact_offsets[col_idx];
                    ValueRef::Int64(i32::from_le_bytes(
                        self.data[off..off + 4].try_into().unwrap(),
                    ) as i64)
                } else {
                    let off = self.body_base() + offset;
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
                let start = self.body_base() + number(4);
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
    use dovetail_common::{ColumnDef, Decimal};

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
    fn a_changed_row_has_the_bytes_of_a_new_one() {
        let types = [DataType::Int64, DataType::Float64, DataType::Text, DataType::Int64, DataType::Bool, DataType::Decimal, DataType::Int64];
        let types = types.into_iter().chain([DataType::Float64, DataType::Int64, DataType::Text]);
        let columns: Vec<_> = types.enumerate().map(|(i, ty)| ColumnDef::new(format!("c{i}"), ty, i > 0)).collect();
        let schema = TableSchema::new(1, "t", columns, 0).unwrap();
        let ints = [0, -1, 0x7FFF, 0x8000, -0x8001, 0x7F_FFFF, 0x80_0000, i32::MAX as i64, 1 << 31, i64::MIN];
        let floats = [0.0, -0.0, 1.0, 40_000.0, 0.5, 0.1, 1e300, f64::NAN, f64::INFINITY, 9e6];
        let mut seed = 7u32;
        let mut pick = |n: usize| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (seed >> 16) as usize % n
        };
        let (mut done, mut left) = (0, 0);
        for _ in 0..20_000 {
            let mut value = |i: usize| match i {
                _ if i > 0 && pick(12) == 0 => Value::Null,
                0 | 3 | 6 | 8 => {
                    let most = [3, 10][pick(2)];
                    Value::Int64(ints[pick(most)])
                }
                1 | 7 => {
                    let most = [3, 10][pick(2)];
                    Value::Float64(floats[pick(most)])
                }
                4 => Value::Bool(pick(2) == 1),
                5 => Value::Decimal(Decimal::parse_str(["0", "1.5", "-70000.25", "123456789012.5"][pick(4)]).unwrap()),
                _ => Value::Text("x".repeat([0, 3, 40, 300][pick(4)])),
            };
            let mut row: Vec<Value> = (0..10).map(&mut value).collect();
            let columns = [[3, 7], [6, 1], [8, 0], [1, 2]][pick(4)];
            // Mostly of the right type, and often small like the old ones.
            let new = columns.map(|c| {
                let most = [3, 10][pick(2)];
                let (is_float, n) = (matches!(c, 1 | 7) != (pick(20) == 0), pick(most));
                (c, if pick(20) == 0 { Value::Null } else if is_float { Value::Float64(floats[n]) } else { Value::Int64(ints[n]) })
            });
            let xmin = [0, 5, 1 << 33][pick(3)];
            let xmax = [0, 0, 9][pick(3)];
            let (mut old, mut out, mut expected) = (vec![], vec![7, 7, 7], vec![]);
            encode_row(&schema, xmin, 0, &row, &mut old).unwrap();
            if xmax != 0 {
                let mut deleted = vec![];
                rewrite_row_mvcc(&old, xmin, xmax, &mut deleted);
                old = deleted;
            }
            let view = RowView::new(&old, &schema).unwrap();
            if view.push_changed(77, new.iter().map(|(c, v)| (*c, v)), &mut out) {
                new.into_iter().for_each(|(c, v)| row[c] = v);
                encode_row(&schema, 77, 0, &row, &mut expected).unwrap();
                assert_eq!(out[3..], expected, "{row:?}");
                done += 1;
            } else {
                assert_eq!(out, [7, 7, 7]);
                left += 1;
            }
        }
        assert!(done > 1000 && left > 1000, "{done} {left}");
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
    fn compact_row_v3_i32_implicit_varlen_and_frozen() {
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
        encode_wide(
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

        // 2. Frozen rewrite shrinks 22B -> 18B (1B MVCC header!) and tombstoning expands back cleanly
        let mut frozen = Vec::new();
        rewrite_row_mvcc(&buf, 0, 0, &mut frozen);
        assert_eq!(frozen.len(), 18);
        assert_eq!(row_xmin_xmax(&frozen), Some((0, 0)));
        let fv = RowView::new(&frozen, &schema).unwrap();
        assert_eq!(fv.xmin(), 0);
        assert_eq!(fv.get_i64(2), Some(-999));
        assert_eq!(fv.get_str(3), Some("hello"));

        let tomb = tombstone_row_bytes(&frozen, 55);
        let tv = RowView::new(&tomb, &schema).unwrap();
        assert_eq!(tv.xmin(), 0);
        assert_eq!(tv.xmax(), 55);
        assert_eq!(tv.get_str(3), Some("hello"));

        // 3. Huge i64 (> i32::MAX) + NULL single varlen column roundtrip cleanly
        encode_wide(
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
