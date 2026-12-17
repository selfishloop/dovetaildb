/// Umbra-style 16-byte German String / Varlen Header stored inside rows and vectors.
///
/// Layout (16 bytes, little-endian, completely relocatable on disk & in memory):
/// - Bytes 0..4: `len: u32`
/// - Bytes 4..8: `prefix: [u8; 4]` (first 4 bytes, zero-padded if `len < 4`)
/// - Bytes 8..16:
///   - If `len <= 12`: `inline_tail: [u8; 8]` (bytes `4..len`, zero-padded) -> ZERO pointer indirection!
///   - If `len > 12`:  `offset: u32` (byte offset from start of row) + `reserved: u32` (0)
pub const GERMAN_HEADER_SIZE: usize = 16;
pub const GERMAN_INLINE_MAX: usize = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct GermanHeader {
    pub raw: [u8; GERMAN_HEADER_SIZE],
}

impl GermanHeader {
    #[inline]
    pub fn encode_inline(bytes: &[u8]) -> Self {
        debug_assert!(bytes.len() <= GERMAN_INLINE_MAX);
        let mut raw = [0u8; GERMAN_HEADER_SIZE];
        raw[0..4].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
        raw[4..4 + bytes.len()].copy_from_slice(bytes);
        Self { raw }
    }

    #[inline]
    pub fn encode_out_of_line(bytes: &[u8], row_offset: u32) -> Self {
        debug_assert!(bytes.len() > GERMAN_INLINE_MAX);
        let mut raw = [0u8; GERMAN_HEADER_SIZE];
        raw[0..4].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
        raw[4..8].copy_from_slice(&bytes[0..4]);
        raw[8..12].copy_from_slice(&row_offset.to_le_bytes());
        Self { raw }
    }

    #[inline]
    pub fn from_bytes(slice: &[u8]) -> Self {
        let mut raw = [0u8; GERMAN_HEADER_SIZE];
        raw.copy_from_slice(&slice[..GERMAN_HEADER_SIZE]);
        Self { raw }
    }

    #[inline]
    pub fn len(&self) -> usize {
        u32::from_le_bytes(self.raw[0..4].try_into().unwrap()) as usize
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub fn is_inline(&self) -> bool {
        self.len() <= GERMAN_INLINE_MAX
    }

    /// First 8 bytes packed as u64 (length + 4-byte prefix) for 1-instruction rejection.
    #[inline]
    pub fn len_and_prefix_u64(&self) -> u64 {
        u64::from_le_bytes(self.raw[0..8].try_into().unwrap())
    }

    #[inline]
    pub fn prefix(&self) -> &[u8; 4] {
        self.raw[4..8].try_into().unwrap()
    }

    #[inline]
    pub fn payload_offset(&self) -> usize {
        debug_assert!(!self.is_inline());
        u32::from_le_bytes(self.raw[8..12].try_into().unwrap()) as usize
    }

    /// Resolves the actual byte slice from a row buffer containing this header at `header_offset`.
    #[inline]
    pub fn resolve<'a>(row: &'a [u8], header_offset: usize) -> &'a [u8] {
        let len = u32::from_le_bytes(
            row[header_offset..header_offset + 4].try_into().unwrap(),
        ) as usize;
        if len <= GERMAN_INLINE_MAX {
            &row[header_offset + 4..header_offset + 4 + len]
        } else {
            let offset = u32::from_le_bytes(
                row[header_offset + 8..header_offset + 12]
                    .try_into()
                    .unwrap(),
            ) as usize;
            &row[offset..offset + len]
        }
    }

    /// Fast equality against a probe slice without touching the payload arena unless length & 4-byte prefix match.
    #[inline]
    pub fn equals_slice(&self, row: &[u8], probe: &[u8]) -> bool {
        let len = self.len();
        if len != probe.len() {
            return false;
        }
        if len <= GERMAN_INLINE_MAX {
            return &self.raw[4..4 + len] == probe;
        }
        if &self.raw[4..8] != &probe[0..4] {
            return false;
        }
        let offset = self.payload_offset();
        &row[offset..offset + len] == probe
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_and_out_of_line_roundtrip() {
        let short = b"ACTIVE";
        let h_short = GermanHeader::encode_inline(short);
        assert!(h_short.is_inline());
        assert_eq!(h_short.len(), 6);
        assert_eq!(GermanHeader::resolve(&h_short.raw, 0), short);
        assert!(h_short.equals_slice(&h_short.raw, b"ACTIVE"));
        assert!(!h_short.equals_slice(&h_short.raw, b"INACTIVE"));

        let long = b"dovetaildb_high_performance_storage";
        let mut row = vec![0u8; 16 + long.len()];
        let h_long = GermanHeader::encode_out_of_line(long, 16);
        row[0..16].copy_from_slice(&h_long.raw);
        row[16..].copy_from_slice(long);
        assert!(!h_long.is_inline());
        assert_eq!(GermanHeader::resolve(&row, 0), long);
        assert!(h_long.equals_slice(&row, long));
        assert!(!h_long.equals_slice(&row, b"dovetaildb_high_performance_storagX"));
    }
}
