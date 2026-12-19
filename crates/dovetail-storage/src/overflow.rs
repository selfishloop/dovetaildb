use dovetail_common::{
    lz_compress, lz_decompress, DovetailError, Lsn, PageId, Result, INVALID_PAGE_ID,
};

use crate::buffer_pool::BufferPool;
use crate::page::{PageType, PAGE_HEADER_SIZE, PAGE_SIZE};

/// Maximum usable payload bytes per 16KB overflow page (`16384 - 32 = 16352` bytes).
pub const OVERFLOW_PAGE_PAYLOAD: usize = PAGE_SIZE - PAGE_HEADER_SIZE;

/// Values larger than this threshold (4 KB) are stored out-of-line in chained Overflow pages
/// (unless LZ compression shrinks them <= 4 KB to fit inline inside the leaf).
pub const INLINE_VALUE_MAX: usize = 4096;

/// Values >= 1 KB are opportunistically LZ-compressed inline if compression saves >= 20%,
/// shrinking disk & BufferPool RAM for medium JSON/TEXT rows with zero overhead on <1 KB OLTP rows.
pub const INLINE_COMPRESS_THRESHOLD: usize = 1024;

/// Size of the inline overflow pointer stored inside a B+Tree leaf tuple:
/// `[ total_len: u32 | first_page_id: u32 ]` (8 bytes).
pub const OVERFLOW_PTR_SIZE: usize = 8;

/// High bit (bit 15) of the 16-bit `val_len` field in a B+Tree leaf tuple indicates an Overflow pointer!
pub const OVERFLOW_LEN_FLAG: u16 = 0x8000;

/// Bit 14 of the 16-bit `val_len` field indicates an inline LZ-compressed value stored directly
/// inside the B+Tree leaf (used when a >4KB value compresses down to <= 4KB, avoiding a 16KB overflow page!).
pub const INLINE_COMPRESSED_FLAG: u16 = 0x4000;

/// Mask extracting the raw stored byte length from a leaf tuple's 16-bit `val_len` header.
pub const LEAF_VAL_LEN_MASK: u16 = 0x3FFF;

/// Page flag on the first overflow page indicating the payload is LZ-compressed.
const OVERFLOW_FLAG_COMPRESSED: u8 = 0x01;

/// Writes `bytes` into a freshly allocated chain of `PageType::Overflow` pages and returns
/// the `first_page_id` of the chain. Automatically applies fast LZ block compression when
/// it meaningfully shrinks the payload (e.g. large JSON/TEXT documents).
pub fn write_overflow_chain(pool: &BufferPool, bytes: &[u8], lsn: Lsn) -> Result<PageId> {
    let compressed = lz_compress(bytes);
    write_overflow_chain_with_compressed(pool, bytes, Some(&compressed), lsn)
}

/// Same as `write_overflow_chain`, reusing an already-computed LZ buffer to avoid double compression.
pub fn write_overflow_chain_with_compressed(
    pool: &BufferPool,
    bytes: &[u8],
    precompressed: Option<&[u8]>,
    lsn: Lsn,
) -> Result<PageId> {
    if bytes.is_empty() {
        return Err(DovetailError::InvalidArgument(
            "Cannot create empty overflow chain".into(),
        ));
    }

    let owned_comp;
    let compressed: &[u8] = match precompressed {
        Some(c) => c,
        None => {
            owned_comp = lz_compress(bytes);
            &owned_comp
        }
    };
    let (payload, is_compressed): (&[u8], bool) = if compressed.len() + 64 < bytes.len() {
        (compressed, true)
    } else {
        (bytes, false)
    };

    let num_pages = (payload.len() + OVERFLOW_PAGE_PAYLOAD - 1) / OVERFLOW_PAGE_PAYLOAD;
    let mut page_ids = Vec::with_capacity(num_pages);

    // Allocate all pages in the chain first so we can link `next_page_id` cleanly in one pass.
    for _ in 0..num_pages {
        let (pid, _guard) = pool.new_page(PageType::Overflow)?;
        page_ids.push(pid);
    }

    let mut offset = 0usize;
    for (idx, &pid) in page_ids.iter().enumerate() {
        let next_pid = page_ids.get(idx + 1).copied().unwrap_or(INVALID_PAGE_ID);
        let chunk_len = (payload.len() - offset).min(OVERFLOW_PAGE_PAYLOAD);
        let mut page = pool.fetch_page_write(pid)?;
        page.set_page_type(PageType::Overflow);
        page.set_flags(if idx == 0 && is_compressed {
            OVERFLOW_FLAG_COMPRESSED
        } else {
            0
        });
        page.set_lsn(lsn);
        page.set_next_page_id(next_pid);
        page.set_slot_count(chunk_len as u16);
        page.data[PAGE_HEADER_SIZE..PAGE_HEADER_SIZE + chunk_len]
            .copy_from_slice(&payload[offset..offset + chunk_len]);
        offset += chunk_len;
    }

    Ok(page_ids[0])
}

/// Reads and reassembles (and transparently LZ-decompresses if compressed) an entire overflow
/// value starting at `first_page_id`.
pub fn read_overflow_chain(
    pool: &BufferPool,
    first_page_id: PageId,
    expected_total_len: usize,
) -> Result<Vec<u8>> {
    let mut raw = Vec::new();
    let mut cur_pid = first_page_id;
    let mut is_compressed = false;
    let mut first = true;

    while cur_pid != INVALID_PAGE_ID {
        let page = pool.fetch_page_read(cur_pid)?;
        if page.page_type() != Some(PageType::Overflow) {
            return Err(DovetailError::Corruption(format!(
                "Expected Overflow page at {}, found {:?}",
                cur_pid,
                page.page_type()
            )));
        }
        if first {
            is_compressed = (page.flags() & OVERFLOW_FLAG_COMPRESSED) != 0;
            if !is_compressed {
                raw.reserve(expected_total_len);
            }
            first = false;
        }
        let stored_len = (page.slot_count() as usize).min(OVERFLOW_PAGE_PAYLOAD);
        raw.extend_from_slice(&page.data[PAGE_HEADER_SIZE..PAGE_HEADER_SIZE + stored_len]);
        cur_pid = page.next_page_id();
        if !is_compressed && raw.len() >= expected_total_len {
            raw.truncate(expected_total_len);
            break;
        }
    }

    let out = if is_compressed {
        lz_decompress(&raw)?
    } else {
        raw
    };

    if out.len() != expected_total_len {
        return Err(DovetailError::Corruption(format!(
            "Truncated overflow chain at page {}: expected {} bytes, read {}",
            first_page_id,
            expected_total_len,
            out.len()
        )));
    }
    Ok(out)
}

/// Walks an overflow chain and returns every page in the chain to the pager's free list.
pub fn free_overflow_chain(pool: &BufferPool, first_page_id: PageId) -> Result<()> {
    let mut cur_pid = first_page_id;
    let mut to_free = Vec::new();
    while cur_pid != INVALID_PAGE_ID {
        let next_pid = {
            let page = pool.fetch_page_read(cur_pid)?;
            if page.page_type() != Some(PageType::Overflow) {
                break;
            }
            page.next_page_id()
        };
        to_free.push(cur_pid);
        cur_pid = next_pid;
    }
    for pid in to_free {
        pool.defer_free_page(pid);
    }
    Ok(())
}

#[inline]
pub fn encode_overflow_ptr(total_len: usize, first_page_id: PageId) -> [u8; OVERFLOW_PTR_SIZE] {
    let mut buf = [0u8; OVERFLOW_PTR_SIZE];
    buf[0..4].copy_from_slice(&(total_len as u32).to_le_bytes());
    buf[4..8].copy_from_slice(&first_page_id.to_le_bytes());
    buf
}

#[inline]
pub fn decode_overflow_ptr(ptr_bytes: &[u8]) -> (usize, PageId) {
    let total_len = u32::from_le_bytes(ptr_bytes[0..4].try_into().unwrap()) as usize;
    let first_page_id = u32::from_le_bytes(ptr_bytes[4..8].try_into().unwrap());
    (total_len, first_page_id)
}
