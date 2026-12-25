use crate::error::{DovetailError, Result};
use crate::types::{DataType, TableId};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnDef {
    pub name: String,
    pub data_type: DataType,
    pub nullable: bool,
}

impl ColumnDef {
    pub fn new(name: impl Into<String>, data_type: DataType, nullable: bool) -> Self {
        Self {
            name: name.into(),
            data_type,
            nullable,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColumnStorage {
    /// Fixed-width column stored at exact relative byte offset from row `body_base`.
    Fixed { offset: usize, size: usize },
    /// Variable-length column:
    /// - Small rows (<= 64 KiB): 4-byte `[rel_off: u16, len: u16]` at `body_base + header_offset`
    /// - Large rows (> 64 KiB):  8-byte `[rel_off: u32, len: u32]` at `body_base + varlen_header_offset + varlen_idx * 8`
    Varlen {
        header_offset: usize,
        varlen_idx: usize,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColumnLayout {
    pub col_idx: usize,
    pub data_type: DataType,
    pub nullable: bool,
    pub storage: ColumnStorage,
}

/// Where a narrow row has a column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NarrowPlace {
    /// At this offset of the area whose size is the same in every row.
    Fixed(usize),
    /// An integer or a float: the number of those before it.
    Number(usize),
    /// The number of NUMERIC columns before it.
    Decimal(usize),
    /// The number of columns of variable length before it.
    Varlen(usize),
}

/// Compact Row v2 precomputed schema layout enabling O(1) column access with zero alignment padding.
#[derive(Debug, Clone)]
pub struct TableSchema {
    pub table_id: TableId,
    pub name: String,
    pub columns: Vec<ColumnDef>,
    pub layouts: Vec<ColumnLayout>,
    pub primary_key_col: usize,
    pub null_bitmap_len: usize,
    /// Fixed columns begin at relative offset 0 inside the row body (`body_base`).
    pub fixed_area_len: usize,
    /// Relative offset inside the row body where varlen slot headers start (`== fixed_area_len`).
    pub varlen_header_offset: usize,
    /// Number of variable-length columns in the schema.
    pub varlen_count: usize,
    /// Minimum body size for small rows (`fixed_area_len + varlen_count * 4`).
    pub body_min_len: usize,
    /// Minimum body size for large (>64 KiB) rows (`fixed_area_len + varlen_count * 8`).
    pub body_min_len_large: usize,
    /// Estimated minimum total row size (used for Vec capacity hints: `5 + body_min_len`).
    pub payload_arena_offset: usize,
    /// True if at least one column is `DataType::Int64` (enables `ROW_FLAG_COMPACT_I32`).
    pub has_i64_cols: bool,
    /// Fixed area byte length when `ROW_FLAG_COMPACT_I32` is set (`Int64` = 4B instead of 8B).
    pub compact_fixed_area_len: usize,
    /// Precomputed per-column relative offsets from `body_base` under `ROW_FLAG_COMPACT_I32`:
    /// fixed column byte offset, or small 4B varlen header offset (`compact_fixed_area_len + varlen_idx * 4`).
    pub compact_offsets: Vec<usize>,
    /// Minimum body size for small rows under `ROW_FLAG_COMPACT_I32`.
    pub compact_body_min_len: usize,
    /// Minimum body size for large (>64 KiB) rows under `ROW_FLAG_COMPACT_I32`.
    pub compact_body_min_len_large: usize,
    /// Where narrow rows have the columns.
    pub narrow: Vec<NarrowPlace>,
    /// The size of the fixed area of narrow rows.
    pub narrow_fixed_len: usize,
    /// In narrow rows, where the sizes of the NUMERICs and the numbers begin, seen from the sizes of the numbers.
    pub narrow_decimal_sizes_at: usize,
    pub narrow_numbers_at: usize,
    /// How many integers and floats there are,
    pub number_count: usize,
    /// and how many NUMERIC columns.
    pub decimal_count: usize,
}

impl TableSchema {
    pub fn new(
        table_id: TableId,
        name: impl Into<String>,
        columns: Vec<ColumnDef>,
        primary_key_col: usize,
    ) -> Result<Self> {
        if columns.is_empty() {
            return Err(DovetailError::InvalidSchema(
                "Table must have at least one column".into(),
            ));
        }
        if primary_key_col >= columns.len() {
            return Err(DovetailError::InvalidSchema(
                "Primary key column index out of bounds".into(),
            ));
        }

        let null_bitmap_len = (columns.len() + 7) / 8;
        let mut cursor = 0usize;

        let mut storage_slots = vec![
            ColumnStorage::Fixed { offset: 0, size: 0 };
            columns.len()
        ];

        // Pack fixed columns tightly (8B/16B, then 4B, then 1B) with ZERO padding waste.
        for (idx, col) in columns.iter().enumerate() {
            if let Some(size) = col.data_type.fixed_size() {
                if size >= 8 {
                    storage_slots[idx] = ColumnStorage::Fixed {
                        offset: cursor,
                        size,
                    };
                    cursor += size;
                }
            }
        }
        for (idx, col) in columns.iter().enumerate() {
            if let Some(size) = col.data_type.fixed_size() {
                if size == 4 {
                    storage_slots[idx] = ColumnStorage::Fixed {
                        offset: cursor,
                        size,
                    };
                    cursor += size;
                }
            }
        }
        for (idx, col) in columns.iter().enumerate() {
            if let Some(size) = col.data_type.fixed_size() {
                if size < 4 {
                    storage_slots[idx] = ColumnStorage::Fixed {
                        offset: cursor,
                        size,
                    };
                    cursor += size;
                }
            }
        }

        let fixed_area_len = cursor;
        let varlen_header_offset = cursor;
        let mut varlen_count = 0usize;
        for (idx, col) in columns.iter().enumerate() {
            if col.data_type.is_varlen() {
                storage_slots[idx] = ColumnStorage::Varlen {
                    header_offset: varlen_header_offset + varlen_count * 4,
                    varlen_idx: varlen_count,
                };
                varlen_count += 1;
            }
        }

        let body_min_len = fixed_area_len + varlen_count * 4;
        let body_min_len_large = fixed_area_len + varlen_count * 8;
        let payload_arena_offset = 5 + body_min_len;

        // Precompute compact-i32 layout (DataType::Int64 = 4B instead of 8B; zero alignment padding!)
        let has_i64_cols = columns.iter().any(|c| c.data_type == DataType::Int64);
        let mut compact_offsets = vec![0usize; columns.len()];
        let mut c_cursor = 0usize;
        let compact_fixed_size = |dt: DataType| -> Option<usize> {
            if dt == DataType::Int64 {
                Some(4)
            } else {
                dt.fixed_size()
            }
        };
        for (idx, col) in columns.iter().enumerate() {
            if let Some(size) = compact_fixed_size(col.data_type) {
                if size >= 8 {
                    compact_offsets[idx] = c_cursor;
                    c_cursor += size;
                }
            }
        }
        for (idx, col) in columns.iter().enumerate() {
            if let Some(size) = compact_fixed_size(col.data_type) {
                if size == 4 {
                    compact_offsets[idx] = c_cursor;
                    c_cursor += size;
                }
            }
        }
        for (idx, col) in columns.iter().enumerate() {
            if let Some(size) = compact_fixed_size(col.data_type) {
                if size < 4 {
                    compact_offsets[idx] = c_cursor;
                    c_cursor += size;
                }
            }
        }
        let compact_fixed_area_len = c_cursor;
        let mut c_vidx = 0usize;
        for (idx, col) in columns.iter().enumerate() {
            if col.data_type.is_varlen() {
                compact_offsets[idx] = compact_fixed_area_len + c_vidx * 4;
                c_vidx += 1;
            }
        }
        let compact_body_min_len = compact_fixed_area_len + varlen_count * 4;
        let compact_body_min_len_large = compact_fixed_area_len + varlen_count * 8;

        let (mut narrow_fixed_len, mut number_count, mut decimal_count, mut varlens) = (0, 0, 0, 0);
        let next = |counter: &mut usize, step: usize| {
            *counter += step;
            *counter - step
        };
        let narrow = columns.iter().map(|c| match c.data_type {
            DataType::Int64 | DataType::Float64 => NarrowPlace::Number(next(&mut number_count, 1)),
            DataType::Decimal => NarrowPlace::Decimal(next(&mut decimal_count, 1)),
            other => match other.fixed_size() {
                Some(size) => NarrowPlace::Fixed(next(&mut narrow_fixed_len, size)),
                None => NarrowPlace::Varlen(next(&mut varlens, 1)),
            },
        });
        let narrow = narrow.collect();
        let narrow_decimal_sizes_at = number_count.div_ceil(4);
        let narrow_numbers_at = narrow_decimal_sizes_at + decimal_count.div_ceil(4) + narrow_fixed_len;

        let layouts = columns
            .iter()
            .enumerate()
            .map(|(col_idx, col)| ColumnLayout {
                col_idx,
                data_type: col.data_type,
                nullable: col.nullable,
                storage: storage_slots[col_idx],
            })
            .collect();

        Ok(Self {
            table_id,
            name: name.into(),
            columns,
            layouts,
            primary_key_col,
            null_bitmap_len,
            fixed_area_len,
            varlen_header_offset,
            varlen_count,
            body_min_len,
            body_min_len_large,
            payload_arena_offset,
            has_i64_cols,
            compact_fixed_area_len,
            compact_offsets,
            compact_body_min_len,
            compact_body_min_len_large,
            narrow,
            narrow_fixed_len,
            narrow_decimal_sizes_at,
            narrow_numbers_at,
            number_count,
            decimal_count,
        })
    }

    pub fn column_index(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|c| c.name == name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_o1_fixed_and_varlen_offsets() {
        let schema = TableSchema::new(
            1,
            "users",
            vec![
                ColumnDef::new("id", DataType::Int64, false),
                ColumnDef::new("active", DataType::Bool, false),
                ColumnDef::new("name", DataType::Text, false),
                ColumnDef::new("score", DataType::Float64, true),
                ColumnDef::new("profile", DataType::Jsonb, true),
            ],
            0,
        )
        .unwrap();

        // Compact Row v2: zero alignment padding! id(8) + score(8) + active(1) = 17, then 2x4B varlen headers = 25
        assert_eq!(schema.null_bitmap_len, 1);
        assert_eq!(schema.fixed_area_len, 17);
        assert_eq!(
            schema.layouts[0].storage,
            ColumnStorage::Fixed { offset: 0, size: 8 }
        );
        assert_eq!(
            schema.layouts[3].storage,
            ColumnStorage::Fixed { offset: 8, size: 8 }
        );
        assert_eq!(
            schema.layouts[1].storage,
            ColumnStorage::Fixed { offset: 16, size: 1 }
        );
        assert_eq!(schema.varlen_header_offset, 17);
        assert_eq!(
            schema.layouts[2].storage,
            ColumnStorage::Varlen {
                header_offset: 17,
                varlen_idx: 0
            }
        );
        assert_eq!(
            schema.layouts[4].storage,
            ColumnStorage::Varlen {
                header_offset: 21,
                varlen_idx: 1
            }
        );
        assert_eq!(schema.body_min_len, 25);
        assert_eq!(schema.payload_arena_offset, 30);
    }
}
