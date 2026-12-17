use dovetail_common::{crc32c, DovetailError, Lsn, PageId, Result};

/// 16KB page size: aligns cleanly with modern NVMe SSDs and keeps B+Tree height <= 3 for 100M+ rows.
pub const PAGE_SIZE: usize = 16 * 1024;
pub const PAGE_HEADER_SIZE: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PageType {
    Free = 0,
    Meta = 1,
    BTreeInternal = 2,
    BTreeLeaf = 3,
    Overflow = 4,
}

impl PageType {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(PageType::Free),
            1 => Some(PageType::Meta),
            2 => Some(PageType::BTreeInternal),
            3 => Some(PageType::BTreeLeaf),
            4 => Some(PageType::Overflow),
            _ => None,
        }
    }
}

/// 64-byte cache-line aligned 16KB page buffer.
///
/// Standard Page Header layout (32 bytes, little-endian):
/// - `0..4`:   checksum (CRC32C over bytes `4..PAGE_SIZE`)
/// - `4..8`:   page_id (u32)
/// - `8..16`:  lsn (u64 — PageLSN for ARIES-lite crash recovery)
/// - `16`:     page_type (u8)
/// - `17`:     flags (u8)
/// - `18..20`: slot_count (u16)
/// - `20..22`: free_space_start (u16 — grows upward after slot directory)
/// - `22..24`: free_space_end (u16 — grows downward from PAGE_SIZE)
/// - `24..28`: next_page_id (u32 — right sibling or next free page)
/// - `28..32`: prev_page_id (u32 — left sibling)
#[repr(C, align(64))]
#[derive(Clone)]
pub struct Page {
    pub data: [u8; PAGE_SIZE],
}

impl Default for Page {
    fn default() -> Self {
        Self::new()
    }
}

impl Page {
    #[inline]
    pub fn new() -> Self {
        Self {
            data: [0u8; PAGE_SIZE],
        }
    }

    pub fn init(&mut self, page_id: PageId, page_type: PageType) {
        self.data.fill(0);
        self.set_page_id(page_id);
        self.set_lsn(0);
        self.set_page_type(page_type);
        self.set_flags(0);
        self.set_slot_count(0);
        self.set_free_space_start(PAGE_HEADER_SIZE as u16);
        self.set_free_space_end(PAGE_SIZE as u16);
        self.set_next_page_id(0);
        self.set_prev_page_id(0);
    }

    #[inline]
    pub fn checksum(&self) -> u32 {
        u32::from_le_bytes(self.data[0..4].try_into().unwrap())
    }

    #[inline]
    pub fn compute_checksum(&self) -> u32 {
        crc32c(&self.data[4..PAGE_SIZE])
    }

    #[inline]
    pub fn update_checksum(&mut self) {
        let crc = self.compute_checksum();
        self.data[0..4].copy_from_slice(&crc.to_le_bytes());
    }

    #[inline]
    pub fn verify_checksum(&self) -> Result<()> {
        let expected = self.checksum();
        let actual = self.compute_checksum();
        if expected != actual {
            return Err(DovetailError::Corruption(format!(
                "Page {} checksum mismatch: expected {:#010x}, computed {:#010x}",
                self.page_id(),
                expected,
                actual
            )));
        }
        Ok(())
    }

    #[inline]
    pub fn page_id(&self) -> PageId {
        u32::from_le_bytes(self.data[4..8].try_into().unwrap())
    }

    #[inline]
    pub fn set_page_id(&mut self, page_id: PageId) {
        self.data[4..8].copy_from_slice(&page_id.to_le_bytes());
    }

    #[inline]
    pub fn lsn(&self) -> Lsn {
        u64::from_le_bytes(self.data[8..16].try_into().unwrap())
    }

    #[inline]
    pub fn set_lsn(&mut self, lsn: Lsn) {
        self.data[8..16].copy_from_slice(&lsn.to_le_bytes());
    }

    #[inline]
    pub fn page_type(&self) -> Option<PageType> {
        PageType::from_u8(self.data[16])
    }

    #[inline]
    pub fn set_page_type(&mut self, page_type: PageType) {
        self.data[16] = page_type as u8;
    }

    #[inline]
    pub fn flags(&self) -> u8 {
        self.data[17]
    }

    #[inline]
    pub fn set_flags(&mut self, flags: u8) {
        self.data[17] = flags;
    }

    #[inline]
    pub fn slot_count(&self) -> u16 {
        u16::from_le_bytes(self.data[18..20].try_into().unwrap())
    }

    #[inline]
    pub fn set_slot_count(&mut self, count: u16) {
        self.data[18..20].copy_from_slice(&count.to_le_bytes());
    }

    #[inline]
    pub fn free_space_start(&self) -> u16 {
        u16::from_le_bytes(self.data[20..22].try_into().unwrap())
    }

    #[inline]
    pub fn set_free_space_start(&mut self, offset: u16) {
        self.data[20..22].copy_from_slice(&offset.to_le_bytes());
    }

    #[inline]
    pub fn free_space_end(&self) -> u16 {
        u16::from_le_bytes(self.data[22..24].try_into().unwrap())
    }

    #[inline]
    pub fn set_free_space_end(&mut self, offset: u16) {
        self.data[22..24].copy_from_slice(&offset.to_le_bytes());
    }

    #[inline]
    pub fn free_bytes(&self) -> usize {
        self.free_space_end()
            .saturating_sub(self.free_space_start()) as usize
    }

    #[inline]
    pub fn next_page_id(&self) -> PageId {
        u32::from_le_bytes(self.data[24..28].try_into().unwrap())
    }

    #[inline]
    pub fn set_next_page_id(&mut self, page_id: PageId) {
        self.data[24..28].copy_from_slice(&page_id.to_le_bytes());
    }

    #[inline]
    pub fn prev_page_id(&self) -> PageId {
        u32::from_le_bytes(self.data[28..32].try_into().unwrap())
    }

    #[inline]
    pub fn set_prev_page_id(&mut self, page_id: PageId) {
        self.data[28..32].copy_from_slice(&page_id.to_le_bytes());
    }
}
