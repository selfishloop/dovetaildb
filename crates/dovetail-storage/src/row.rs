use dovetail_common::{
    ColumnStorage, DataType, Decimal, DovetailError, Result, TableSchema, TxnId, Value, ValueRef,
};

/// Compact Row v2 header flags (stored at byte 0 of every row):
/// - Bit 0 (`0x01`): `LARGE_VARLEN` — varlen slots are 8B `[rel_off: u32, len: u32]` (rows > 64 KiB) instead of 4B `[u16, u16]`
/// - Bit 1 (`0x02`): `HAS_XMAX` — `xmax` follows `xmin` (0 bytes for live rows!)
/// - Bit 2 (`0x04`): `WIDE_TXN` — `xmin` (and optional `xmax`) are 8B `u64` instead of 4B `u32`
/// - Bit 3 (`0x08`): `HAS_NULLS` — null bitmap (`schema.null_bitmap_len` bytes) precedes `body_base`
pub const ROW_FLAG_LARGE_VARLEN: u8 = 0x01;
pub const ROW_FLAG_HAS_XMAX: u8 = 0x02;
pub const ROW_FLAG_WIDE_TXN: u8 = 0x04;
pub const ROW_FLAG_HAS_NULLS: u8 = 0x08;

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

/// Returns byte length of `[flags + xmin + optional xmax]` header (5, 9, or 17 bytes).
#[inline]
pub const fn row_mvcc_header_len(flags: u8) -> usize {
    if (flags & ROW_FLAG_WIDE_TXN) != 0 {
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

/// Ultra-fast O(1) reader for `(xmin, xmax)` from any Compact Row v2 byte slice.
#[inline]
pub fn row_xmin_xmax(data: &[u8]) -> Option<(TxnId, TxnId)> {
    if data.len() < 5 {
        return None;
    }
    let flags = data[0];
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

/// Rewrites `(xmin, xmax)` of an existing Compact Row v2 into `out` without decoding columns or
/// adjusting varlen offsets (all varlen offsets are relative to `body_base`!).
#[inline]
pub fn rewrite_row_mvcc(src: &[u8], new_xmin: TxnId, new_xmax: TxnId, out: &mut Vec<u8>) {
    let old_flags = src[0];
    let old_hdr_len = row_mvcc_header_len(old_flags);
    let tail = &src[old_hdr_len..]; // [optional null_bitmap | body]

    let wide = new_xmin > u32::MAX as u64 || new_xmax > u32::MAX as u64;
    let has_xmax = new_xmax != 0;
    let mut new_flags = old_flags & (ROW_FLAG_LARGE_VARLEN | ROW_FLAG_HAS_NULLS);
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

/// Zero-allocation in-place fixed `Int64` column patcher for Compact Row v2.
/// Returns `true` if patched in-place (preserving exact byte length), or `false` if header width
/// or null-bitmap presence must grow (caller falls back to full encode/upsert).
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
    // Cannot shrink/remove xmax in-place without changing length
    if (flags & ROW_FLAG_HAS_XMAX) != 0 {
        return false;
    }
    let wide = (flags & ROW_FLAG_WIDE_TXN) != 0;
    if !wide && new_xmin > u32::MAX as u64 {
        return false;
    }
    let has_nulls = (flags & ROW_FLAG_HAS_NULLS) != 0;
    if !has_nulls && patches.iter().any(|(_, _, v)| v.is_none()) {
        return false; // Would need to insert a null bitmap
    }
    let null_off = if wide { 9 } else { 5 };
    let body_base = null_off + if has_nulls { schema.null_bitmap_len } else { 0 };
    if row.len() < body_base + schema.fixed_area_len {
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
                let off = body_base + rel_off;
                row[off..off + 8].copy_from_slice(&v.to_le_bytes());
            }
            None => {
                let byte_idx = null_off + (ci >> 3);
                row[byte_idx] |= 1u8 << (ci & 7);
            }
        }
    }
    true
}

/// Encodes a row into `out` using DovetailDB Compact Row v2:
/// - `0`: `flags` (1B: `LARGE_VARLEN | HAS_XMAX | WIDE_TXN | HAS_NULLS`)
/// - `1..hdr_len`: `xmin` (4B or 8B) + optional `xmax` (0B when 0, else 4B or 8B)
/// - optional `null_bitmap` (0B when no NULLs!)
/// - `body_base..`: packed fixed columns (O(1) offset) + compact 4B/8B varlen slots + varlen payload arena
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
    let mut total_varlen_bytes = 0usize;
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
            Value::Text(s) => total_varlen_bytes += s.len(),
            Value::Blob(b) | Value::Jsonb(b) | Value::Array(b) => total_varlen_bytes += b.len(),
            _ => {}
        }
    }

    let large_varlen = schema.body_min_len + total_varlen_bytes > u16::MAX as usize;
    let wide_txn = xmin > u32::MAX as u64 || xmax > u32::MAX as u64;
    let has_xmax = xmax != 0;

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

    let mvcc_len = row_mvcc_header_len(flags);
    let null_off = mvcc_len;
    let body_base = null_off + if has_nulls { schema.null_bitmap_len } else { 0 };
    let body_hdr_len = if large_varlen {
        schema.body_min_len_large
    } else {
        schema.body_min_len
    };
    let prefix_len = body_base + body_hdr_len;

    out.clear();
    out.reserve(prefix_len + total_varlen_bytes);
    out.resize(prefix_len, 0);

    out[0] = flags;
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

    for (idx, (val, layout)) in values.iter().zip(&schema.layouts).enumerate() {
        if matches!(val, Value::Null) {
            let byte_idx = null_off + (idx >> 3);
            out[byte_idx] |= 1u8 << (idx & 7);
            continue;
        }

        match (layout.storage, layout.data_type, val) {
            (ColumnStorage::Fixed { offset, .. }, DataType::Bool, Value::Bool(b)) => {
                out[body_base + offset] = *b as u8;
            }
            (ColumnStorage::Fixed { offset, .. }, DataType::Int64, Value::Int64(v)) => {
                let off = body_base + offset;
                out[off..off + 8].copy_from_slice(&v.to_le_bytes());
            }
            (ColumnStorage::Fixed { offset, .. }, DataType::Float64, Value::Float64(v)) => {
                let off = body_base + offset;
                out[off..off + 8].copy_from_slice(&v.to_le_bytes());
            }
            (ColumnStorage::Fixed { offset, .. }, DataType::Timestamp, Value::Timestamp(v)) => {
                let off = body_base + offset;
                out[off..off + 8].copy_from_slice(&v.to_le_bytes());
            }
            (ColumnStorage::Fixed { offset, .. }, DataType::Decimal, Value::Decimal(d)) => {
                let off = body_base + offset;
                out[off..off + 16].copy_from_slice(&d.to_bytes_16());
            }
            (ColumnStorage::Fixed { offset, .. }, DataType::Date, Value::Date(d)) => {
                let off = body_base + offset;
                out[off..off + 4].copy_from_slice(&d.to_le_bytes());
            }
            (ColumnStorage::Fixed { offset, .. }, DataType::Time, Value::Time(t)) => {
                let off = body_base + offset;
                out[off..off + 8].copy_from_slice(&t.to_le_bytes());
            }
            (ColumnStorage::Fixed { offset, .. }, DataType::Uuid, Value::Uuid(u)) => {
                let off = body_base + offset;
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
                write_varlen(
                    out,
                    body_base,
                    schema.varlen_header_offset,
                    header_offset,
                    varlen_idx,
                    large_varlen,
                    s.as_bytes(),
                );
            }
            (
                ColumnStorage::Varlen {
                    header_offset,
                    varlen_idx,
                },
                DataType::Blob,
                Value::Blob(b),
            ) => {
                write_varlen(
                    out,
                    body_base,
                    schema.varlen_header_offset,
                    header_offset,
                    varlen_idx,
                    large_varlen,
                    b.as_slice(),
                );
            }
            (
                ColumnStorage::Varlen {
                    header_offset,
                    varlen_idx,
                },
                DataType::Jsonb,
                Value::Jsonb(b),
            ) => {
                write_varlen(
                    out,
                    body_base,
                    schema.varlen_header_offset,
                    header_offset,
                    varlen_idx,
                    large_varlen,
                    b.as_slice(),
                );
            }
            (
                ColumnStorage::Varlen {
                    header_offset,
                    varlen_idx,
                },
                DataType::Array,
                Value::Array(b),
            ) => {
                write_varlen(
                    out,
                    body_base,
                    schema.varlen_header_offset,
                    header_offset,
                    varlen_idx,
                    large_varlen,
                    b.as_slice(),
                );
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

/// Zero-copy row accessor providing O(1) column reads directly from Compact Row v2 bytes.
#[derive(Clone, Copy)]
pub struct RowView<'a> {
    data: &'a [u8],
    schema: &'a TableSchema,
    xmin: TxnId,
    xmax: TxnId,
    null_off: usize,
    body_base: usize,
    has_nulls: bool,
    large_varlen: bool,
}

impl<'a> RowView<'a> {
    #[inline]
    pub fn new(data: &'a [u8], schema: &'a TableSchema) -> Result<Self> {
        if data.len() < 5 {
            return Err(DovetailError::Corruption(format!(
                "Row buffer too small: {} < 5",
                data.len()
            )));
        }
        let flags = data[0];
        if flags == 0 {
            let min_len = 5 + schema.body_min_len;
            if data.len() < min_len {
                return Err(DovetailError::Corruption(format!(
                    "Row buffer too small: {} < {}",
                    data.len(),
                    min_len
                )));
            }
            let xmin = u32::from_le_bytes(data[1..5].try_into().unwrap()) as u64;
            return Ok(Self {
                data,
                schema,
                xmin,
                xmax: 0,
                null_off: 5,
                body_base: 5,
                has_nulls: false,
                large_varlen: false,
            });
        }

        let wide = (flags & ROW_FLAG_WIDE_TXN) != 0;
        let has_xmax = (flags & ROW_FLAG_HAS_XMAX) != 0;
        let has_nulls = (flags & ROW_FLAG_HAS_NULLS) != 0;
        let large_varlen = (flags & ROW_FLAG_LARGE_VARLEN) != 0;
        let mvcc_len = row_mvcc_header_len(flags);
        let body_base = mvcc_len + if has_nulls { schema.null_bitmap_len } else { 0 };
        let body_min = if large_varlen {
            schema.body_min_len_large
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
        let (xmin, xmax) = if !wide {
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
            has_nulls,
            large_varlen,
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
    pub fn get_i64(&self, col_idx: usize) -> Option<i64> {
        if self.is_null(col_idx) {
            return None;
        }
        if let ColumnStorage::Fixed { offset, .. } = self.schema.layouts[col_idx].storage {
            let off = self.body_base + offset;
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
            let off = self.body_base + offset;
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
            Some(self.data[self.body_base + offset] != 0)
        } else {
            None
        }
    }

    #[inline]
    fn resolve_varlen(&self, header_offset: usize, varlen_idx: usize) -> &'a [u8] {
        if !self.large_varlen {
            let slot = self.body_base + header_offset;
            let rel = u16::from_le_bytes(self.data[slot..slot + 2].try_into().unwrap()) as usize;
            let len = u16::from_le_bytes(self.data[slot + 2..slot + 4].try_into().unwrap()) as usize;
            let start = self.body_base + rel;
            &self.data[start..start + len]
        } else {
            let slot = self.body_base + self.schema.varlen_header_offset + varlen_idx * 8;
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
            Some(self.resolve_varlen(header_offset, varlen_idx))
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
            self.resolve_varlen(header_offset, varlen_idx) == probe.as_bytes()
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
                ValueRef::Bool(self.data[self.body_base + offset] != 0)
            }
            (DataType::Int64, ColumnStorage::Fixed { offset, .. }) => {
                let off = self.body_base + offset;
                ValueRef::Int64(i64::from_le_bytes(
                    self.data[off..off + 8].try_into().unwrap(),
                ))
            }
            (DataType::Float64, ColumnStorage::Fixed { offset, .. }) => {
                let off = self.body_base + offset;
                ValueRef::Float64(f64::from_le_bytes(
                    self.data[off..off + 8].try_into().unwrap(),
                ))
            }
            (DataType::Timestamp, ColumnStorage::Fixed { offset, .. }) => {
                let off = self.body_base + offset;
                ValueRef::Timestamp(i64::from_le_bytes(
                    self.data[off..off + 8].try_into().unwrap(),
                ))
            }
            (DataType::Decimal, ColumnStorage::Fixed { offset, .. }) => {
                let off = self.body_base + offset;
                ValueRef::Decimal(Decimal::from_bytes_16(&self.data[off..off + 16]))
            }
            (DataType::Date, ColumnStorage::Fixed { offset, .. }) => {
                let off = self.body_base + offset;
                ValueRef::Date(i32::from_le_bytes(
                    self.data[off..off + 4].try_into().unwrap(),
                ))
            }
            (DataType::Time, ColumnStorage::Fixed { offset, .. }) => {
                let off = self.body_base + offset;
                ValueRef::Time(i64::from_le_bytes(
                    self.data[off..off + 8].try_into().unwrap(),
                ))
            }
            (DataType::Uuid, ColumnStorage::Fixed { offset, .. }) => {
                let off = self.body_base + offset;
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
                let bytes = self.resolve_varlen(header_offset, varlen_idx);
                ValueRef::Text(std::str::from_utf8(bytes).unwrap_or(""))
            }
            (
                DataType::Blob,
                ColumnStorage::Varlen {
                    header_offset,
                    varlen_idx,
                },
            ) => ValueRef::Blob(self.resolve_varlen(header_offset, varlen_idx)),
            (
                DataType::Jsonb,
                ColumnStorage::Varlen {
                    header_offset,
                    varlen_idx,
                },
            ) => ValueRef::Jsonb(self.resolve_varlen(header_offset, varlen_idx)),
            (
                DataType::Array,
                ColumnStorage::Varlen {
                    header_offset,
                    varlen_idx,
                },
            ) => ValueRef::Array(self.resolve_varlen(header_offset, varlen_idx)),
            _ => ValueRef::Null,
        }
    }

    pub fn decode_all(&self) -> Vec<Value> {
        (0..self.schema.columns.len())
            .map(|i| self.get_value(i).to_owned())
            .collect()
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
}
