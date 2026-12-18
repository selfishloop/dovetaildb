use dovetail_common::{
    ColumnStorage, DataType, Decimal, DovetailError, GermanHeader, Result, TableSchema, TxnId,
    Value, ValueRef, GERMAN_INLINE_MAX,
};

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

/// Encodes a row into `out` using DovetailDB's Schema-Aware Fixed-Offset + GermanString format.
///
/// Layout:
/// - `0..8`:   xmin (TxnId)
/// - `8..16`:  xmax (TxnId, 0 = live)
/// - `16..`:   Null bitmap
/// - aligned:  Fixed-width columns (O(1) offset)
/// - aligned:  16-byte GermanHeader slots (inline <= 12B, offset > 12B)
/// - tail:     Variable-length payload arena (for varlen values > 12B)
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

    out.clear();
    out.resize(schema.payload_arena_offset, 0);

    // Txn Header
    out[0..8].copy_from_slice(&xmin.to_le_bytes());
    out[8..16].copy_from_slice(&xmax.to_le_bytes());

    for (idx, (val, layout)) in values.iter().zip(&schema.layouts).enumerate() {
        if matches!(val, Value::Null) {
            if !layout.nullable {
                return Err(DovetailError::InvalidArgument(format!(
                    "NULL value not allowed in NOT NULL column '{}'",
                    schema.columns[idx].name
                )));
            }
            let byte_idx = schema.null_bitmap_offset + (idx >> 3);
            out[byte_idx] |= 1u8 << (idx & 7);
            continue;
        }

        match (layout.storage, layout.data_type, val) {
            (ColumnStorage::Fixed { offset, .. }, DataType::Bool, Value::Bool(b)) => {
                out[offset] = *b as u8;
            }
            (ColumnStorage::Fixed { offset, .. }, DataType::Int64, Value::Int64(v)) => {
                out[offset..offset + 8].copy_from_slice(&v.to_le_bytes());
            }
            (ColumnStorage::Fixed { offset, .. }, DataType::Float64, Value::Float64(v)) => {
                out[offset..offset + 8].copy_from_slice(&v.to_le_bytes());
            }
            (ColumnStorage::Fixed { offset, .. }, DataType::Timestamp, Value::Timestamp(v)) => {
                out[offset..offset + 8].copy_from_slice(&v.to_le_bytes());
            }
            (ColumnStorage::Fixed { offset, .. }, DataType::Decimal, Value::Decimal(d)) => {
                out[offset..offset + 16].copy_from_slice(&d.to_bytes_16());
            }
            (ColumnStorage::Fixed { offset, .. }, DataType::Date, Value::Date(d)) => {
                out[offset..offset + 4].copy_from_slice(&d.to_le_bytes());
            }
            (ColumnStorage::Fixed { offset, .. }, DataType::Time, Value::Time(t)) => {
                out[offset..offset + 8].copy_from_slice(&t.to_le_bytes());
            }
            (ColumnStorage::Fixed { offset, .. }, DataType::Uuid, Value::Uuid(u)) => {
                out[offset..offset + 16].copy_from_slice(u);
            }
            (ColumnStorage::Varlen { header_offset }, DataType::Text, Value::Text(s)) => {
                write_varlen(out, header_offset, s.as_bytes());
            }
            (ColumnStorage::Varlen { header_offset }, DataType::Blob, Value::Blob(b)) => {
                write_varlen(out, header_offset, b.as_slice());
            }
            (ColumnStorage::Varlen { header_offset }, DataType::Jsonb, Value::Jsonb(b)) => {
                write_varlen(out, header_offset, b.as_slice());
            }
            (ColumnStorage::Varlen { header_offset }, DataType::Array, Value::Array(b)) => {
                write_varlen(out, header_offset, b.as_slice());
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
fn write_varlen(out: &mut Vec<u8>, header_offset: usize, bytes: &[u8]) {
    let header = if bytes.len() <= GERMAN_INLINE_MAX {
        GermanHeader::encode_inline(bytes)
    } else {
        let payload_offset = out.len() as u32;
        out.extend_from_slice(bytes);
        GermanHeader::encode_out_of_line(bytes, payload_offset)
    };
    out[header_offset..header_offset + 16].copy_from_slice(&header.raw);
}

/// Zero-copy row accessor providing O(1) column reads directly from a slotted page byte slice.
#[derive(Clone, Copy)]
pub struct RowView<'a> {
    data: &'a [u8],
    schema: &'a TableSchema,
}

impl<'a> RowView<'a> {
    #[inline]
    pub fn new(data: &'a [u8], schema: &'a TableSchema) -> Result<Self> {
        if data.len() < schema.payload_arena_offset {
            return Err(DovetailError::Corruption(format!(
                "Row buffer too small: {} < {}",
                data.len(),
                schema.payload_arena_offset
            )));
        }
        Ok(Self { data, schema })
    }

    #[inline]
    pub fn xmin(&self) -> TxnId {
        u64::from_le_bytes(self.data[0..8].try_into().unwrap())
    }

    #[inline]
    pub fn xmax(&self) -> TxnId {
        u64::from_le_bytes(self.data[8..16].try_into().unwrap())
    }

    #[inline]
    pub fn is_null(&self, col_idx: usize) -> bool {
        let byte_idx = self.schema.null_bitmap_offset + (col_idx >> 3);
        (self.data[byte_idx] & (1u8 << (col_idx & 7))) != 0
    }

    #[inline]
    pub fn get_i64(&self, col_idx: usize) -> Option<i64> {
        if self.is_null(col_idx) {
            return None;
        }
        if let ColumnStorage::Fixed { offset, .. } = self.schema.layouts[col_idx].storage {
            Some(i64::from_le_bytes(
                self.data[offset..offset + 8].try_into().unwrap(),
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
            Some(f64::from_le_bytes(
                self.data[offset..offset + 8].try_into().unwrap(),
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
            Some(self.data[offset] != 0)
        } else {
            None
        }
    }

    #[inline]
    pub fn get_bytes(&self, col_idx: usize) -> Option<&'a [u8]> {
        if self.is_null(col_idx) {
            return None;
        }
        if let ColumnStorage::Varlen { header_offset } = self.schema.layouts[col_idx].storage {
            Some(GermanHeader::resolve(self.data, header_offset))
        } else {
            None
        }
    }

    #[inline]
    pub fn get_str(&self, col_idx: usize) -> Option<&'a str> {
        self.get_bytes(col_idx)
            .and_then(|b| std::str::from_utf8(b).ok())
    }

    /// Ultra-fast GermanString equality predicate avoiding arena dereference on len/prefix mismatch.
    #[inline]
    pub fn eq_str(&self, col_idx: usize, probe: &str) -> bool {
        if self.is_null(col_idx) {
            return false;
        }
        if let ColumnStorage::Varlen { header_offset } = self.schema.layouts[col_idx].storage {
            let hdr = GermanHeader::from_bytes(&self.data[header_offset..header_offset + 16]);
            hdr.equals_slice(self.data, probe.as_bytes())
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
                ValueRef::Bool(self.data[offset] != 0)
            }
            (DataType::Int64, ColumnStorage::Fixed { offset, .. }) => {
                ValueRef::Int64(i64::from_le_bytes(
                    self.data[offset..offset + 8].try_into().unwrap(),
                ))
            }
            (DataType::Float64, ColumnStorage::Fixed { offset, .. }) => {
                ValueRef::Float64(f64::from_le_bytes(
                    self.data[offset..offset + 8].try_into().unwrap(),
                ))
            }
            (DataType::Timestamp, ColumnStorage::Fixed { offset, .. }) => {
                ValueRef::Timestamp(i64::from_le_bytes(
                    self.data[offset..offset + 8].try_into().unwrap(),
                ))
            }
            (DataType::Decimal, ColumnStorage::Fixed { offset, .. }) => {
                ValueRef::Decimal(Decimal::from_bytes_16(&self.data[offset..offset + 16]))
            }
            (DataType::Date, ColumnStorage::Fixed { offset, .. }) => {
                ValueRef::Date(i32::from_le_bytes(
                    self.data[offset..offset + 4].try_into().unwrap(),
                ))
            }
            (DataType::Time, ColumnStorage::Fixed { offset, .. }) => {
                ValueRef::Time(i64::from_le_bytes(
                    self.data[offset..offset + 8].try_into().unwrap(),
                ))
            }
            (DataType::Uuid, ColumnStorage::Fixed { offset, .. }) => {
                let mut u = [0u8; 16];
                u.copy_from_slice(&self.data[offset..offset + 16]);
                ValueRef::Uuid(u)
            }
            (DataType::Text, ColumnStorage::Varlen { header_offset }) => {
                let bytes = GermanHeader::resolve(self.data, header_offset);
                ValueRef::Text(std::str::from_utf8(bytes).unwrap_or(""))
            }
            (DataType::Blob, ColumnStorage::Varlen { header_offset }) => {
                ValueRef::Blob(GermanHeader::resolve(self.data, header_offset))
            }
            (DataType::Jsonb, ColumnStorage::Varlen { header_offset }) => {
                ValueRef::Jsonb(GermanHeader::resolve(self.data, header_offset))
            }
            (DataType::Array, ColumnStorage::Varlen { header_offset }) => {
                ValueRef::Array(GermanHeader::resolve(self.data, header_offset))
            }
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
    fn encode_decode_row_with_inline_and_out_of_line_german_strings() {
        let schema = TableSchema::new(
            1,
            "orders",
            vec![
                ColumnDef::new("id", DataType::Int64, false),
                ColumnDef::new("status", DataType::Text, false),
                ColumnDef::new("notes", DataType::Text, true),
                ColumnDef::new("amount", DataType::Float64, false),
                ColumnDef::new("payload", DataType::Jsonb, true),
            ],
            0,
        )
        .unwrap();

        let vals = vec![
            Value::Int64(42),
            Value::Text("PAID".into()), // <= 12B -> inline!
            Value::Text("Express shipping requested by VIP customer".into()), // > 12B -> arena
            Value::Float64(199.95),
            Value::Null,
        ];

        let mut buf = Vec::new();
        encode_row(&schema, 10, 0, &vals, &mut buf).unwrap();

        let view = RowView::new(&buf, &schema).unwrap();
        assert_eq!(view.xmin(), 10);
        assert_eq!(view.xmax(), 0);
        assert_eq!(view.get_i64(0), Some(42));
        assert_eq!(view.get_str(1), Some("PAID"));
        assert!(view.eq_str(1, "PAID"));
        assert!(!view.eq_str(1, "PENDING"));
        assert_eq!(
            view.get_str(2),
            Some("Express shipping requested by VIP customer")
        );
        assert_eq!(view.get_f64(3), Some(199.95));
        assert!(view.is_null(4));
        assert_eq!(view.decode_all(), vals);
    }

    #[test]
    fn i64_key_preserves_signed_order() {
        let samples = [i64::MIN, -1_000_000, -1, 0, 1, 42, 1_000_000, i64::MAX];
        for w in samples.windows(2) {
            let k1 = encode_i64_key(w[0]);
            let k2 = encode_i64_key(w[1]);
            assert!(k1 < k2, "{} should sort before {}", w[0], w[1]);
            assert_eq!(decode_i64_key(&k1), w[0]);
            assert_eq!(decode_i64_key(&k2), w[1]);
        }
    }
}
