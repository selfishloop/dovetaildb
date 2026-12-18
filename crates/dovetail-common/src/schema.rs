use crate::error::{DovetailError, Result};
use crate::german_string::GERMAN_HEADER_SIZE;
use crate::types::{DataType, TableId, TXN_HEADER_SIZE};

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
    /// Fixed-width column stored at exact byte offset from row start.
    Fixed { offset: usize, size: usize },
    /// Variable-length column whose 16-byte GermanHeader sits at `header_offset`.
    Varlen { header_offset: usize },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColumnLayout {
    pub col_idx: usize,
    pub data_type: DataType,
    pub nullable: bool,
    pub storage: ColumnStorage,
}

/// Precomputed schema layout enabling O(1) column access without scanning preceding columns.
#[derive(Debug, Clone)]
pub struct TableSchema {
    pub table_id: TableId,
    pub name: String,
    pub columns: Vec<ColumnDef>,
    pub layouts: Vec<ColumnLayout>,
    pub primary_key_col: usize,
    pub null_bitmap_offset: usize,
    pub null_bitmap_len: usize,
    pub fixed_area_offset: usize,
    pub varlen_header_offset: usize,
    /// Exact byte offset where variable-length payload arena starts (also minimum row size).
    pub payload_arena_offset: usize,
}

#[inline]
const fn align_up(offset: usize, align: usize) -> usize {
    (offset + align - 1) & !(align - 1)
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

        let null_bitmap_offset = TXN_HEADER_SIZE;
        let null_bitmap_len = (columns.len() + 7) / 8;

        // Place 8-byte aligned fixed columns first, then 1-byte fixed columns to avoid internal padding.
        let fixed_area_offset = align_up(null_bitmap_offset + null_bitmap_len, 8);
        let mut cursor = fixed_area_offset;

        let mut storage_slots = vec![
            ColumnStorage::Fixed { offset: 0, size: 0 };
            columns.len()
        ];

        // Pass 1: 8-byte & 16-byte fixed columns (Int64, Float64, Timestamp, Time, Decimal, Uuid)
        for (idx, col) in columns.iter().enumerate() {
            if let Some(size) = col.data_type.fixed_size() {
                if size >= 8 {
                    cursor = align_up(cursor, 8);
                    storage_slots[idx] = ColumnStorage::Fixed {
                        offset: cursor,
                        size,
                    };
                    cursor += size;
                }
            }
        }
        // Pass 2: 4-byte fixed columns (Date)
        for (idx, col) in columns.iter().enumerate() {
            if let Some(size) = col.data_type.fixed_size() {
                if size == 4 {
                    cursor = align_up(cursor, 4);
                    storage_slots[idx] = ColumnStorage::Fixed {
                        offset: cursor,
                        size,
                    };
                    cursor += size;
                }
            }
        }
        // Pass 3: 1-byte fixed columns (Bool)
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

        // Pass 3: 16-byte GermanHeader slots for variable-length columns
        let varlen_header_offset = align_up(cursor, 8);
        cursor = varlen_header_offset;
        for (idx, col) in columns.iter().enumerate() {
            if col.data_type.is_varlen() {
                storage_slots[idx] = ColumnStorage::Varlen {
                    header_offset: cursor,
                };
                cursor += GERMAN_HEADER_SIZE;
            }
        }

        let payload_arena_offset = cursor;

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
            null_bitmap_offset,
            null_bitmap_len,
            fixed_area_offset,
            varlen_header_offset,
            payload_arena_offset,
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

        // id (8B) and score (8B) packed before active (1B), then aligned varlen headers
        assert_eq!(schema.null_bitmap_offset, 16);
        assert_eq!(schema.null_bitmap_len, 1);
        assert_eq!(schema.fixed_area_offset, 24);
        assert_eq!(
            schema.layouts[0].storage,
            ColumnStorage::Fixed { offset: 24, size: 8 }
        );
        assert_eq!(
            schema.layouts[3].storage,
            ColumnStorage::Fixed { offset: 32, size: 8 }
        );
        assert_eq!(
            schema.layouts[1].storage,
            ColumnStorage::Fixed { offset: 40, size: 1 }
        );
        assert_eq!(schema.varlen_header_offset, 48);
        assert_eq!(
            schema.layouts[2].storage,
            ColumnStorage::Varlen { header_offset: 48 }
        );
        assert_eq!(
            schema.layouts[4].storage,
            ColumnStorage::Varlen { header_offset: 64 }
        );
        assert_eq!(schema.payload_arena_offset, 80);
    }
}
