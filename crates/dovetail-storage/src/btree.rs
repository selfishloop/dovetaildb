use std::cmp::Ordering;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, RwLock};

use dovetail_common::{
    lz_compress, lz_decompress, DovetailError, Lsn, PageId, Result, INVALID_PAGE_ID,
};

use crate::buffer_pool::{BufferPool, PageReadGuard, PageWriteGuard};
use crate::overflow::{
    decode_overflow_ptr, encode_overflow_ptr, free_overflow_chain, read_overflow_chain,
    write_overflow_chain_with_compressed, INLINE_COMPRESSED_FLAG, INLINE_COMPRESS_THRESHOLD,
    INLINE_VALUE_MAX, LEAF_VAL_LEN_MASK, OVERFLOW_LEN_FLAG, OVERFLOW_PTR_SIZE,
};
use crate::page::{Page, PageType, PAGE_HEADER_SIZE, PAGE_SIZE};

/// 8-byte slotted directory entry with a 4-byte big-endian key prefix hint.
///
/// Layout: `[ offset: u16 | key_len: u16 | hint: u32 ]`
/// Comparing `hint` first eliminates >95% of tuple payload cache misses during binary search.
const SLOT_SIZE: usize = 8;
const LEAF_SLOTS_START: usize = PAGE_HEADER_SIZE; // 32
/// Compact 8-byte-key leaf flag (bit 0 of `page.flags()`):
/// - `bytes 32..36` store the shared 4-byte big-endian key prefix (`key[0..4]`) ONCE per page.
/// - Slot directory starts at byte 36 (`LEAF_KEY8_SLOTS_START`), each 8B slot stores:
///   `[ offset: u16 | raw_val_len: u16 | key_lo: u32 ]`
/// - Tuple at `offset` stores ONLY the raw value bytes (0B key + 0B len overhead -> 10B saved/row!).
const LEAF_FLAG_KEY8_PREFIX: u8 = 0x01;
const LEAF_KEY8_PREFIX_OFFSET: usize = PAGE_HEADER_SIZE; // 32..36
const LEAF_KEY8_SLOTS_START: usize = PAGE_HEADER_SIZE + 4; // 36
/// Compact 17-byte empty-value secondary index leaf flag (bit 1 of `page.flags()`):
/// - `bytes 32..37` store the shared 5-byte big-endian prefix (`key[0..5]`) ONCE per page.
/// - `bytes 37..37 + count * 12` store a flat packed sorted array of 12-byte suffixes (`key[5..17]`).
/// - ZERO slot directory, ZERO value-length header -> 12 B/entry (1,362 entries/16 KiB leaf, -55% disk!).
const LEAF_FLAG_KEY17_PREFIX: u8 = 0x02;
const LEAF_KEY17_PREFIX_OFFSET: usize = PAGE_HEADER_SIZE; // 32..37
const LEAF_KEY17_DATA_START: usize = PAGE_HEADER_SIZE + 5; // 37
const LEAF_KEY17_ENTRY_SIZE: usize = 12;
const INTERNAL_LEFTMOST_OFFSET: usize = PAGE_HEADER_SIZE; // 32..36
const INTERNAL_SLOTS_START: usize = PAGE_HEADER_SIZE + 4; // 36

#[inline]
fn is_key8_leaf(page: &Page) -> bool {
    (page.flags() & LEAF_FLAG_KEY8_PREFIX) != 0
}

#[inline]
fn is_key17_leaf(page: &Page) -> bool {
    (page.flags() & LEAF_FLAG_KEY17_PREFIX) != 0
}

#[inline]
fn leaf_key8_prefix(page: &Page) -> [u8; 4] {
    page.data[LEAF_KEY8_PREFIX_OFFSET..LEAF_KEY8_PREFIX_OFFSET + 4]
        .try_into()
        .unwrap()
}

#[inline]
fn leaf_key17_prefix(page: &Page) -> [u8; 5] {
    page.data[LEAF_KEY17_PREFIX_OFFSET..LEAF_KEY17_PREFIX_OFFSET + 5]
        .try_into()
        .unwrap()
}

/// The order of two keys, whose first bytes are mostly compared as numbers.
#[inline]
fn compare_keys(a: &[u8], b: &[u8]) -> Ordering {
    let (mut a, mut b) = (a, b);
    // Most keys are not longer than two or three numbers.
    for _ in 0..3 {
        let (Some((first_a, rest_a)), Some((first_b, rest_b))) = (a.split_first_chunk::<8>(), b.split_first_chunk::<8>()) else { break };
        match u64::from_be_bytes(*first_a).cmp(&u64::from_be_bytes(*first_b)) {
            Ordering::Equal => (a, b) = (rest_a, rest_b),
            order => return order,
        }
    }
    a.cmp(b)
}

/// The bytes of a [`leaf_key17_suffix`] as a number.
#[inline]
fn suffix_number(suffix: &[u8]) -> u128 {
    let mut bytes = [0; 16];
    bytes[4..].copy_from_slice(suffix);
    u128::from_be_bytes(bytes)
}

#[inline]
fn leaf_key17_suffix(page: &Page, idx: usize) -> &[u8] {
    let pos = LEAF_KEY17_DATA_START + idx * LEAF_KEY17_ENTRY_SIZE;
    &page.data[pos..pos + LEAF_KEY17_ENTRY_SIZE]
}

enum LeafKeyRef<'a> {
    Borrowed(&'a [u8]),
    Key8([u8; 8]),
    Key17([u8; 17]),
}

impl<'a> LeafKeyRef<'a> {
    #[inline]
    fn as_slice(&self) -> &[u8] {
        match self {
            LeafKeyRef::Borrowed(s) => s,
            LeafKeyRef::Key8(arr) => arr.as_slice(),
            LeafKeyRef::Key17(arr) => arr.as_slice(),
        }
    }
}

/// Computes a 4-byte big-endian prefix hint from a key slice.
#[inline]
pub fn key_hint(key: &[u8]) -> u32 {
    let mut b = [0u8; 4];
    let n = key.len().min(4);
    b[..n].copy_from_slice(&key[..n]);
    u32::from_be_bytes(b)
}

#[derive(Clone, Copy, Debug)]
struct Slot {
    offset: u16,
    key_len: u16,
    hint: u32,
}

impl Slot {
    #[inline]
    fn read(page: &Page, slots_start: usize, idx: usize) -> Self {
        let pos = slots_start + idx * SLOT_SIZE;
        Self {
            offset: u16::from_le_bytes(page.data[pos..pos + 2].try_into().unwrap()),
            key_len: u16::from_le_bytes(page.data[pos + 2..pos + 4].try_into().unwrap()),
            hint: u32::from_le_bytes(page.data[pos + 4..pos + 8].try_into().unwrap()),
        }
    }

    #[inline]
    fn write(&self, page: &mut Page, slots_start: usize, idx: usize) {
        let pos = slots_start + idx * SLOT_SIZE;
        page.data[pos..pos + 2].copy_from_slice(&self.offset.to_le_bytes());
        page.data[pos + 2..pos + 4].copy_from_slice(&self.key_len.to_le_bytes());
        page.data[pos + 4..pos + 8].copy_from_slice(&self.hint.to_le_bytes());
    }
}

// ---------- Leaf Page Helpers ----------
// Leaf tuple at `slot.offset`: [ raw_val_len: u16 | key_bytes (key_len) | stored_val_bytes ]
// Bit 15 (`OVERFLOW_LEN_FLAG`): `stored_val_bytes` is an 8-byte Overflow pointer.
// Bit 14 (`INLINE_COMPRESSED_FLAG`): `stored_val_bytes` is inline LZ-compressed bytes.

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum LeafValKind {
    Inline,
    InlineCompressed,
    Overflow,
}

impl LeafValKind {
    /// Length field of a value of this kind.
    fn len_field(self, stored_value: &[u8]) -> u16 {
        let len = stored_value.len() as u16;
        match self {
            LeafValKind::Overflow => OVERFLOW_LEN_FLAG | len,
            LeafValKind::InlineCompressed => INLINE_COMPRESSED_FLAG | len,
            LeafValKind::Inline => len,
        }
    }
}

/// What the slots of a `LEAF_FLAG_KEY8_PREFIX` leaf hold of an 8-byte key.
fn key_low_bytes(key: &[u8]) -> u32 {
    u32::from_be_bytes(key[4..8].try_into().unwrap())
}

enum PreparedVal<'a> {
    Inline(&'a [u8]),
    InlineCompressed(Vec<u8>),
    Overflow([u8; OVERFLOW_PTR_SIZE]),
}

impl<'a> PreparedVal<'a> {
    #[inline]
    fn as_parts(&self) -> (&[u8], LeafValKind) {
        match self {
            PreparedVal::Inline(b) => (b, LeafValKind::Inline),
            PreparedVal::InlineCompressed(v) => (v.as_slice(), LeafValKind::InlineCompressed),
            PreparedVal::Overflow(ptr) => (ptr.as_slice(), LeafValKind::Overflow),
        }
    }
}

#[inline]
fn leaf_raw_val_len(page: &Page, slot: Slot) -> u16 {
    let off = slot.offset as usize;
    u16::from_le_bytes(page.data[off..off + 2].try_into().unwrap())
}

#[inline]
fn leaf_stored_val_len(raw_val_len: u16) -> usize {
    if (raw_val_len & OVERFLOW_LEN_FLAG) != 0 {
        OVERFLOW_PTR_SIZE
    } else {
        (raw_val_len & LEAF_VAL_LEN_MASK) as usize
    }
}

#[inline]
fn leaf_key(page: &Page, slot: Slot) -> &[u8] {
    let start = slot.offset as usize + 2;
    &page.data[start..start + slot.key_len as usize]
}

#[inline]
fn leaf_val_kind(raw: u16) -> LeafValKind {
    if (raw & OVERFLOW_LEN_FLAG) != 0 {
        LeafValKind::Overflow
    } else if (raw & INLINE_COMPRESSED_FLAG) != 0 {
        LeafValKind::InlineCompressed
    } else {
        LeafValKind::Inline
    }
}

#[inline]
fn leaf_val_raw(page: &Page, slot: Slot) -> (LeafValKind, &[u8]) {
    let off = slot.offset as usize;
    let raw = u16::from_le_bytes(page.data[off..off + 2].try_into().unwrap());
    let kind = leaf_val_kind(raw);
    let stored_len = leaf_stored_val_len(raw);
    let start = off + 2 + slot.key_len as usize;
    (kind, &page.data[start..start + stored_len])
}

#[inline]
fn leaf_entry_key(page: &Page, idx: usize) -> LeafKeyRef<'_> {
    if is_key8_leaf(page) {
        let hi = leaf_key8_prefix(page);
        let slot = Slot::read(page, LEAF_KEY8_SLOTS_START, idx);
        let lo = slot.hint.to_be_bytes();
        LeafKeyRef::Key8([hi[0], hi[1], hi[2], hi[3], lo[0], lo[1], lo[2], lo[3]])
    } else if is_key17_leaf(page) {
        let mut out = [0u8; 17];
        out[0..5].copy_from_slice(&page.data[LEAF_KEY17_PREFIX_OFFSET..LEAF_KEY17_PREFIX_OFFSET + 5]);
        out[5..17].copy_from_slice(leaf_key17_suffix(page, idx));
        LeafKeyRef::Key17(out)
    } else {
        let slot = Slot::read(page, LEAF_SLOTS_START, idx);
        LeafKeyRef::Borrowed(leaf_key(page, slot))
    }
}

#[inline]
fn leaf_entry_val(page: &Page, idx: usize) -> (LeafValKind, &[u8]) {
    if is_key8_leaf(page) {
        let slot = Slot::read(page, LEAF_KEY8_SLOTS_START, idx);
        let raw = slot.key_len;
        let kind = leaf_val_kind(raw);
        let stored_len = leaf_stored_val_len(raw);
        let off = slot.offset as usize;
        (kind, &page.data[off..off + stored_len])
    } else if is_key17_leaf(page) {
        (LeafValKind::Inline, &[])
    } else {
        let slot = Slot::read(page, LEAF_SLOTS_START, idx);
        leaf_val_raw(page, slot)
    }
}

/// Binary search on a leaf page (zero tuple dereferences on `LEAF_FLAG_KEY8_PREFIX` & `LEAF_FLAG_KEY17_PREFIX`!).
/// Returns `Ok(idx)` on exact match or `Err(insert_idx)` where the key belongs.
#[inline]
fn leaf_search(page: &Page, key: &[u8]) -> std::result::Result<usize, usize> {
    let count = page.slot_count() as usize;
    if is_key17_leaf(page) {
        if count == 0 {
            return Err(0);
        }
        let page_hi = leaf_key17_prefix(page);
        if key.len() == 17 {
            match key[0..5].cmp(&page_hi) {
                Ordering::Less => return Err(0),
                Ordering::Greater => return Err(count),
                Ordering::Equal => {
                    let target_lo = suffix_number(&key[5..17]);
                    let mut lo = 0usize;
                    let mut hi = count;
                    while lo < hi {
                        let mid = lo + ((hi - lo) >> 1);
                        match suffix_number(leaf_key17_suffix(page, mid)).cmp(&target_lo) {
                            Ordering::Less => lo = mid + 1,
                            Ordering::Greater => hi = mid,
                            Ordering::Equal => return Ok(mid),
                        }
                    }
                    return Err(lo);
                }
            }
        }
        // Probe key with different length (e.g. 9-byte secondary-index range-scan bound)
        let mut lo = 0usize;
        let mut hi = count;
        while lo < hi {
            let mid = lo + ((hi - lo) >> 1);
            let kref = leaf_entry_key(page, mid);
            match kref.as_slice().cmp(key) {
                Ordering::Less => lo = mid + 1,
                Ordering::Greater => hi = mid,
                Ordering::Equal => return Ok(mid),
            }
        }
        return Err(lo);
    }
    if is_key8_leaf(page) {
        if count == 0 {
            return Err(0);
        }
        let page_hi = leaf_key8_prefix(page);
        if key.len() == 8 {
            match key[0..4].cmp(&page_hi) {
                Ordering::Less => return Err(0),
                Ordering::Greater => return Err(count),
                Ordering::Equal => {
                    let target_lo = u32::from_be_bytes(key[4..8].try_into().unwrap());
                    let hint = |i| Slot::read(page, LEAF_KEY8_SLOTS_START, i).hint;
                    let (first, last) = (hint(0), hint(count - 1));
                    if target_lo < first {
                        return Err(0);
                    }
                    if target_lo > last {
                        return Err(count);
                    }
                    // Without gaps between the keys the first look finds it.
                    let guess = ((target_lo - first) as u64 * (count - 1) as u64 / (last - first).max(1) as u64) as usize;
                    let (mut lo, mut hi) = match hint(guess).cmp(&target_lo) {
                        Ordering::Less => (guess + 1, count),
                        Ordering::Greater => (0, guess),
                        Ordering::Equal => return Ok(guess),
                    };
                    while lo < hi {
                        let mid = lo + ((hi - lo) >> 1);
                        let slot = Slot::read(page, LEAF_KEY8_SLOTS_START, mid);
                        match slot.hint.cmp(&target_lo) {
                            Ordering::Less => lo = mid + 1,
                            Ordering::Greater => hi = mid,
                            Ordering::Equal => return Ok(mid),
                        }
                    }
                    return Err(lo);
                }
            }
        }
        // Fallback for non-8B probe key on a key8 leaf
        let mut lo = 0usize;
        let mut hi = count;
        while lo < hi {
            let mid = lo + ((hi - lo) >> 1);
            let kref = leaf_entry_key(page, mid);
            match kref.as_slice().cmp(key) {
                Ordering::Less => lo = mid + 1,
                Ordering::Greater => hi = mid,
                Ordering::Equal => return Ok(mid),
            }
        }
        return Err(lo);
    }

    let target_hint = key_hint(key);
    let mut lo = 0usize;
    let mut hi = count;
    while lo < hi {
        let mid = lo + ((hi - lo) >> 1);
        let slot = Slot::read(page, LEAF_SLOTS_START, mid);
        let ord = match slot.hint.cmp(&target_hint) {
            Ordering::Equal => compare_keys(leaf_key(page, slot), key),
            non_eq => non_eq,
        };
        match ord {
            Ordering::Less => lo = mid + 1,
            Ordering::Greater => hi = mid,
            Ordering::Equal => return Ok(mid),
        }
    }
    Err(lo)
}

fn leaf_compact(page: &mut Page) {
    leaf_compact_excluding(page, None);
}

fn leaf_compact_excluding(page: &mut Page, skip_idx: Option<usize>) {
    if is_key17_leaf(page) {
        // Packed sorted 12-byte suffix array has zero fragmentation.
        return;
    }
    let count = page.slot_count() as usize;
    let mut temp = [0u8; PAGE_SIZE];
    let mut write_end = PAGE_SIZE;

    if is_key8_leaf(page) {
        for idx in 0..count {
            if skip_idx == Some(idx) {
                continue;
            }
            let mut slot = Slot::read(page, LEAF_KEY8_SLOTS_START, idx);
            let off = slot.offset as usize;
            let stored_len = leaf_stored_val_len(slot.key_len);
            write_end -= stored_len;
            temp[write_end..write_end + stored_len]
                .copy_from_slice(&page.data[off..off + stored_len]);
            slot.offset = write_end as u16;
            slot.write(page, LEAF_KEY8_SLOTS_START, idx);
        }
        page.data[write_end..PAGE_SIZE].copy_from_slice(&temp[write_end..PAGE_SIZE]);
        page.set_free_space_start((LEAF_KEY8_SLOTS_START + count * SLOT_SIZE) as u16);
        page.set_free_space_end(write_end as u16);
        return;
    }

    for idx in 0..count {
        if skip_idx == Some(idx) {
            continue;
        }
        let mut slot = Slot::read(page, LEAF_SLOTS_START, idx);
        let off = slot.offset as usize;
        let raw_len = leaf_raw_val_len(page, slot);
        let stored_len = leaf_stored_val_len(raw_len);
        let total = 2 + slot.key_len as usize + stored_len;
        write_end -= total;
        temp[write_end..write_end + total].copy_from_slice(&page.data[off..off + total]);
        slot.offset = write_end as u16;
        slot.write(page, LEAF_SLOTS_START, idx);
    }
    page.data[write_end..PAGE_SIZE].copy_from_slice(&temp[write_end..PAGE_SIZE]);
    page.set_free_space_start((LEAF_SLOTS_START + count * SLOT_SIZE) as u16);
    page.set_free_space_end(write_end as u16);
}

fn leaf_live_bytes(page: &Page) -> usize {
    let count = page.slot_count() as usize;
    if is_key17_leaf(page) {
        return LEAF_KEY17_DATA_START + count * LEAF_KEY17_ENTRY_SIZE;
    }
    if is_key8_leaf(page) {
        let mut total = LEAF_KEY8_SLOTS_START + count * SLOT_SIZE;
        for idx in 0..count {
            let slot = Slot::read(page, LEAF_KEY8_SLOTS_START, idx);
            total += leaf_stored_val_len(slot.key_len);
        }
        return total;
    }
    let mut total = LEAF_SLOTS_START + count * SLOT_SIZE;
    for idx in 0..count {
        let slot = Slot::read(page, LEAF_SLOTS_START, idx);
        let stored_len = leaf_stored_val_len(leaf_raw_val_len(page, slot));
        total += 2 + slot.key_len as usize + stored_len;
    }
    total
}

/// Attempts to convert a `LEAF_FLAG_KEY8_PREFIX` leaf back to general-key format in-place when a key
/// with a different 4-byte prefix (e.g. crossing 0 or 2^31) is inserted. Returns `false` if the
/// expanded entries exceed `PAGE_SIZE` (caller then triggers a clean leaf split).
fn leaf_downgrade_key8_to_general(page: &mut Page) -> bool {
    let count = page.slot_count() as usize;
    let hi = leaf_key8_prefix(page);
    let mut needed = LEAF_SLOTS_START + count * SLOT_SIZE;
    for idx in 0..count {
        let slot = Slot::read(page, LEAF_KEY8_SLOTS_START, idx);
        needed += 2 + 8 + leaf_stored_val_len(slot.key_len);
    }
    if needed > PAGE_SIZE {
        return false;
    }
    let pid = page.page_id();
    let lsn = page.lsn();
    let prev = page.prev_page_id();
    let next = page.next_page_id();

    let mut entries: Vec<([u8; 8], u16, Vec<u8>)> = Vec::with_capacity(count);
    for idx in 0..count {
        let slot = Slot::read(page, LEAF_KEY8_SLOTS_START, idx);
        let lo = slot.hint.to_be_bytes();
        let k = [hi[0], hi[1], hi[2], hi[3], lo[0], lo[1], lo[2], lo[3]];
        let raw = slot.key_len;
        let stored_len = leaf_stored_val_len(raw);
        let off = slot.offset as usize;
        entries.push((k, raw, page.data[off..off + stored_len].to_vec()));
    }

    page.init(pid, PageType::BTreeLeaf);
    page.set_lsn(lsn);
    page.set_prev_page_id(prev);
    page.set_next_page_id(next);

    let mut write_end = PAGE_SIZE;
    for (idx, (k, raw, val)) in entries.iter().enumerate() {
        let tuple_size = 2 + 8 + val.len();
        write_end -= tuple_size;
        page.data[write_end..write_end + 2].copy_from_slice(&raw.to_le_bytes());
        page.data[write_end + 2..write_end + 10].copy_from_slice(k);
        page.data[write_end + 10..write_end + tuple_size].copy_from_slice(val);
        let slot = Slot {
            offset: write_end as u16,
            key_len: 8,
            hint: key_hint(k),
        };
        slot.write(page, LEAF_SLOTS_START, idx);
    }
    page.set_slot_count(count as u16);
    page.set_free_space_start((LEAF_SLOTS_START + count * SLOT_SIZE) as u16);
    page.set_free_space_end(write_end as u16);
    true
}

/// Converts a `LEAF_FLAG_KEY17_PREFIX` leaf back to general-key format in-place when a key
/// with a different 5-byte prefix or non-empty value arrives. Returns `false` if expanded
/// entries exceed `PAGE_SIZE` (caller then triggers a clean leaf split).
fn leaf_downgrade_key17_to_general(page: &mut Page) -> bool {
    let count = page.slot_count() as usize;
    let needed = LEAF_SLOTS_START + count * (SLOT_SIZE + 2 + 17);
    if needed > PAGE_SIZE {
        return false;
    }
    let pid = page.page_id();
    let lsn = page.lsn();
    let prev = page.prev_page_id();
    let next = page.next_page_id();
    let hi = leaf_key17_prefix(page);

    let mut keys: Vec<[u8; 17]> = Vec::with_capacity(count);
    for idx in 0..count {
        let mut k = [0u8; 17];
        k[0..5].copy_from_slice(&hi);
        k[5..17].copy_from_slice(leaf_key17_suffix(page, idx));
        keys.push(k);
    }

    page.init(pid, PageType::BTreeLeaf);
    page.set_lsn(lsn);
    page.set_prev_page_id(prev);
    page.set_next_page_id(next);

    let mut write_end = PAGE_SIZE;
    for (idx, k) in keys.iter().enumerate() {
        let tuple_size = 2 + 17;
        write_end -= tuple_size;
        page.data[write_end..write_end + 2].copy_from_slice(&0u16.to_le_bytes());
        page.data[write_end + 2..write_end + 19].copy_from_slice(k);
        let slot = Slot {
            offset: write_end as u16,
            key_len: 17,
            hint: key_hint(k),
        };
        slot.write(page, LEAF_SLOTS_START, idx);
    }
    page.set_slot_count(count as u16);
    page.set_free_space_start((LEAF_SLOTS_START + count * SLOT_SIZE) as u16);
    page.set_free_space_end(write_end as u16);
    true
}

/// Attempts to insert/update a key-value pair on a leaf page (inline, inline-LZ, or 8-byte overflow pointer).
/// Returns `Ok((inserted_bool, Option<replaced_overflow_first_page_id>))`.
/// Replaces the value at `idx` of a leaf with 8-byte keys. The result is that of `leaf_try_insert`.
fn leaf_key8_replace(
    page: &mut Page,
    idx: usize,
    stored_value: &[u8],
    kind: LeafValKind,
) -> (bool, Option<PageId>) {
    let raw_len_field = kind.len_field(stored_value);
    let tuple_size = stored_value.len();
    let mut slot = Slot::read(page, LEAF_KEY8_SLOTS_START, idx);
    let off = slot.offset as usize;
    let old_raw = slot.key_len;
    let old_kind = leaf_val_kind(old_raw);
    let old_stored_len = leaf_stored_val_len(old_raw);
    let old_ovf_pid = if old_kind == LeafValKind::Overflow {
        Some(decode_overflow_ptr(&page.data[off..off + old_stored_len]).1)
    } else {
        None
    };

    // Fast path: in-place overwrite when new stored bytes fit inside existing allocation!
    if tuple_size <= old_stored_len {
        page.data[off..off + tuple_size].copy_from_slice(stored_value);
        slot.key_len = raw_len_field;
        slot.write(page, LEAF_KEY8_SLOTS_START, idx);
        return (true, old_ovf_pid);
    }

    if page.free_bytes() < tuple_size {
        if leaf_live_bytes(page) - old_stored_len + tuple_size > PAGE_SIZE {
            return (false, None); // Must split!
        }
        leaf_compact_excluding(page, Some(idx));
        slot = Slot::read(page, LEAF_KEY8_SLOTS_START, idx);
    }
    let new_end = page.free_space_end() as usize - tuple_size;
    debug_assert!(new_end >= page.free_space_start() as usize);
    page.data[new_end..new_end + tuple_size].copy_from_slice(stored_value);
    page.set_free_space_end(new_end as u16);

    slot.offset = new_end as u16;
    slot.key_len = raw_len_field;
    slot.write(page, LEAF_KEY8_SLOTS_START, idx);
    (true, old_ovf_pid)
}

/// The place of `key` on a leaf with 8-byte keys if it is `idx` or one of the next few entries.
#[inline]
fn leaf_key8_near(page: &Page, idx: usize, key: &[u8]) -> Option<usize> {
    const FEW: usize = 8;
    if !is_key8_leaf(page) || key.len() != 8 || key[0..4] != leaf_key8_prefix(page) {
        return None;
    }
    let wanted = key_low_bytes(key);
    let end = (page.slot_count() as usize).min(idx + FEW);
    let hint = |i| Slot::read(page, LEAF_KEY8_SLOTS_START, i).hint;
    (idx..end).find(|&i| hint(i) >= wanted).filter(|&i| hint(i) == wanted)
}

fn leaf_try_insert(
    page: &mut Page,
    key: &[u8],
    stored_value: &[u8],
    kind: LeafValKind,
    upsert: bool,
) -> Result<(bool, Option<PageId>)> {
    let raw_len_field = kind.len_field(stored_value);

    // Auto-promote empty leaf pages to compact `LEAF_FLAG_KEY8_PREFIX` (8B keys)
    // or `LEAF_FLAG_KEY17_PREFIX` (17B empty-value secondary index keys)!
    if page.slot_count() == 0 {
        if key.len() == 8 {
            page.set_flags(LEAF_FLAG_KEY8_PREFIX);
            page.data[LEAF_KEY8_PREFIX_OFFSET..LEAF_KEY8_PREFIX_OFFSET + 4]
                .copy_from_slice(&key[0..4]);
            page.set_free_space_start(LEAF_KEY8_SLOTS_START as u16);
            page.set_free_space_end(PAGE_SIZE as u16);
        } else if key.len() == 17 && stored_value.is_empty() && kind == LeafValKind::Inline {
            page.set_flags(LEAF_FLAG_KEY17_PREFIX);
            page.data[LEAF_KEY17_PREFIX_OFFSET..LEAF_KEY17_PREFIX_OFFSET + 5]
                .copy_from_slice(&key[0..5]);
            page.set_free_space_start(LEAF_KEY17_DATA_START as u16);
            page.set_free_space_end(PAGE_SIZE as u16);
        } else if page.flags() != 0 {
            page.set_flags(0);
            page.set_free_space_start(LEAF_SLOTS_START as u16);
            page.set_free_space_end(PAGE_SIZE as u16);
        }
    }

    if is_key17_leaf(page) {
        if key.len() != 17
            || !stored_value.is_empty()
            || kind != LeafValKind::Inline
            || key[0..5] != leaf_key17_prefix(page)
        {
            if !leaf_downgrade_key17_to_general(page) {
                return Ok((false, None)); // Must split!
            }
        } else {
            match leaf_search(page, key) {
                Ok(_idx) => {
                    if !upsert {
                        return Err(DovetailError::DuplicateKey);
                    }
                    // Identical 17-byte key with empty value -> no-op!
                    return Ok((true, None));
                }
                Err(insert_idx) => {
                    if page.free_bytes() < LEAF_KEY17_ENTRY_SIZE {
                        return Ok((false, None)); // Must split!
                    }
                    let count = page.slot_count() as usize;
                    let dst = LEAF_KEY17_DATA_START + insert_idx * LEAF_KEY17_ENTRY_SIZE;
                    if insert_idx < count {
                        let src_end = LEAF_KEY17_DATA_START + count * LEAF_KEY17_ENTRY_SIZE;
                        page.data
                            .copy_within(dst..src_end, dst + LEAF_KEY17_ENTRY_SIZE);
                    }
                    page.data[dst..dst + LEAF_KEY17_ENTRY_SIZE].copy_from_slice(&key[5..17]);
                    page.set_slot_count((count + 1) as u16);
                    page.set_free_space_start(
                        (LEAF_KEY17_DATA_START + (count + 1) * LEAF_KEY17_ENTRY_SIZE) as u16,
                    );
                    return Ok((true, None));
                }
            }
        }
    }

    if is_key8_leaf(page) {
        if key.len() != 8 || key[0..4] != leaf_key8_prefix(page) {
            if !leaf_downgrade_key8_to_general(page) {
                return Ok((false, None)); // Must split!
            }
        } else {
            let key_lo = key_low_bytes(key);
            let tuple_size = stored_value.len();
            let count = page.slot_count() as usize;
            // Keys often arrive in order.
            let after_last =
                count > 0 && Slot::read(page, LEAF_KEY8_SLOTS_START, count - 1).hint < key_lo;
            match if after_last { Err(count) } else { leaf_search(page, key) } {
                Ok(idx) => {
                    if !upsert {
                        return Err(DovetailError::DuplicateKey);
                    }
                    return Ok(leaf_key8_replace(page, idx, stored_value, kind));
                }
                Err(insert_idx) => {
                    let needed = SLOT_SIZE + tuple_size;
                    if page.free_bytes() < needed {
                        if leaf_live_bytes(page) + needed > PAGE_SIZE {
                            return Ok((false, None)); // Must split!
                        }
                        leaf_compact(page);
                    }
                    let count = page.slot_count() as usize;
                    let new_end = page.free_space_end() as usize - tuple_size;
                    page.data[new_end..new_end + tuple_size].copy_from_slice(stored_value);

                    if insert_idx < count {
                        let src_start = LEAF_KEY8_SLOTS_START + insert_idx * SLOT_SIZE;
                        let src_end = LEAF_KEY8_SLOTS_START + count * SLOT_SIZE;
                        page.data
                            .copy_within(src_start..src_end, src_start + SLOT_SIZE);
                    }
                    let new_slot = Slot {
                        offset: new_end as u16,
                        key_len: raw_len_field,
                        hint: key_lo,
                    };
                    new_slot.write(page, LEAF_KEY8_SLOTS_START, insert_idx);
                    page.set_slot_count((count + 1) as u16);
                    page.set_free_space_start(
                        (LEAF_KEY8_SLOTS_START + (count + 1) * SLOT_SIZE) as u16,
                    );
                    page.set_free_space_end(new_end as u16);
                    return Ok((true, None));
                }
            }
        }
    }

    let tuple_size = 2 + key.len() + stored_value.len();
    match leaf_search(page, key) {
        Ok(idx) => {
            if !upsert {
                return Err(DovetailError::DuplicateKey);
            }
            let mut slot = Slot::read(page, LEAF_SLOTS_START, idx);
            let off = slot.offset as usize;
            let (old_kind, old_val_slice) = leaf_val_raw(page, slot);
            let old_ovf_pid = if old_kind == LeafValKind::Overflow {
                Some(decode_overflow_ptr(old_val_slice).1)
            } else {
                None
            };
            let old_stored_len = old_val_slice.len();

            // Fast path: in-place overwrite when new stored bytes fit inside existing allocation!
            if stored_value.len() <= old_stored_len {
                page.data[off..off + 2].copy_from_slice(&raw_len_field.to_le_bytes());
                let val_start = off + 2 + key.len();
                page.data[val_start..val_start + stored_value.len()].copy_from_slice(stored_value);
                return Ok((true, old_ovf_pid));
            }

            if page.free_bytes() < tuple_size {
                let old_tuple_size = 2 + slot.key_len as usize + old_stored_len;
                if leaf_live_bytes(page) - old_tuple_size + tuple_size > PAGE_SIZE {
                    return Ok((false, None)); // Must split!
                }
                leaf_compact_excluding(page, Some(idx));
                slot = Slot::read(page, LEAF_SLOTS_START, idx);
            }
            let new_end = page.free_space_end() as usize - tuple_size;
            debug_assert!(new_end >= page.free_space_start() as usize);
            page.data[new_end..new_end + 2].copy_from_slice(&raw_len_field.to_le_bytes());
            page.data[new_end + 2..new_end + 2 + key.len()].copy_from_slice(key);
            page.data[new_end + 2 + key.len()..new_end + tuple_size].copy_from_slice(stored_value);
            page.set_free_space_end(new_end as u16);

            slot.offset = new_end as u16;
            slot.write(page, LEAF_SLOTS_START, idx);
            Ok((true, old_ovf_pid))
        }
        Err(insert_idx) => {
            let needed = SLOT_SIZE + tuple_size;
            if page.free_bytes() < needed {
                if leaf_live_bytes(page) + needed > PAGE_SIZE {
                    return Ok((false, None)); // Must split!
                }
                leaf_compact(page);
            }

            let count = page.slot_count() as usize;
            let new_end = page.free_space_end() as usize - tuple_size;
            page.data[new_end..new_end + 2].copy_from_slice(&raw_len_field.to_le_bytes());
            page.data[new_end + 2..new_end + 2 + key.len()].copy_from_slice(key);
            page.data[new_end + 2 + key.len()..new_end + tuple_size].copy_from_slice(stored_value);

            if insert_idx < count {
                let src_start = LEAF_SLOTS_START + insert_idx * SLOT_SIZE;
                let src_end = LEAF_SLOTS_START + count * SLOT_SIZE;
                page.data
                    .copy_within(src_start..src_end, src_start + SLOT_SIZE);
            }

            let new_slot = Slot {
                offset: new_end as u16,
                key_len: key.len() as u16,
                hint: key_hint(key),
            };
            new_slot.write(page, LEAF_SLOTS_START, insert_idx);

            page.set_slot_count((count + 1) as u16);
            page.set_free_space_start((LEAF_SLOTS_START + (count + 1) * SLOT_SIZE) as u16);
            page.set_free_space_end(new_end as u16);
            Ok((true, None))
        }
    }
}

/// Deletes `key` from leaf. Returns `(deleted, Option<freed_overflow_first_page_id>)`.
fn leaf_delete(page: &mut Page, key: &[u8]) -> (bool, Option<PageId>) {
    if let Ok(idx) = leaf_search(page, key) {
        let count = page.slot_count() as usize;
        if is_key17_leaf(page) {
            if idx + 1 < count {
                let src_start = LEAF_KEY17_DATA_START + (idx + 1) * LEAF_KEY17_ENTRY_SIZE;
                let src_end = LEAF_KEY17_DATA_START + count * LEAF_KEY17_ENTRY_SIZE;
                page.data
                    .copy_within(src_start..src_end, src_start - LEAF_KEY17_ENTRY_SIZE);
            }
            page.set_slot_count((count - 1) as u16);
            page.set_free_space_start(
                (LEAF_KEY17_DATA_START + (count - 1) * LEAF_KEY17_ENTRY_SIZE) as u16,
            );
            return (true, None);
        }
        let (kind, val_slice) = leaf_entry_val(page, idx);
        let ovf_pid = if kind == LeafValKind::Overflow {
            Some(decode_overflow_ptr(val_slice).1)
        } else {
            None
        };
        let slots_start = if is_key8_leaf(page) {
            LEAF_KEY8_SLOTS_START
        } else {
            LEAF_SLOTS_START
        };
        if idx + 1 < count {
            let src_start = slots_start + (idx + 1) * SLOT_SIZE;
            let src_end = slots_start + count * SLOT_SIZE;
            page.data
                .copy_within(src_start..src_end, src_start - SLOT_SIZE);
        }
        page.set_slot_count((count - 1) as u16);
        page.set_free_space_start((slots_start + (count - 1) * SLOT_SIZE) as u16);
        (true, ovf_pid)
    } else {
        (false, None)
    }
}

/// Splits a full leaf page into `left` and `right`, inserting `(key, stored_value, kind)`.
/// Returns `(separator_key, Option<replaced_overflow_first_page_id>)`.
fn leaf_split_and_insert(
    left: &mut Page,
    right: &mut Page,
    key: &[u8],
    stored_value: &[u8],
    kind: LeafValKind,
    upsert: bool,
) -> Result<(Vec<u8>, Option<PageId>)> {
    dovetail_common::failpoint::check("btree_mid_split");
    let count = left.slot_count() as usize;
    let left_id = left.page_id();
    let right_id = right.page_id();
    let old_next = left.next_page_id();
    let lsn = left.lsn();

    // Rightmost-Append Fast Path (PostgreSQL/InnoDB/SQLite style)
    if old_next == INVALID_PAGE_ID && count > 0 {
        let is_greater = key > leaf_entry_key(left, count - 1).as_slice();
        if is_greater {
            left.set_next_page_id(right_id);
            right.init(right_id, PageType::BTreeLeaf);
            right.set_lsn(lsn);
            right.set_prev_page_id(left_id);
            right.set_next_page_id(INVALID_PAGE_ID);
            let (ok, _) = leaf_try_insert(right, key, stored_value, kind, true)?;
            if !ok {
                return Err(DovetailError::PageFull { page_id: right_id });
            }
            return Ok((key.to_vec(), None));
        }
    }

    if is_key8_leaf(left) && count > 0 && key.len() == 8 && key[0..4] == leaf_key8_prefix(left) {
        return leaf_split_key8(left, right, key, stored_value, kind, upsert);
    }
    if is_key17_leaf(left) && key.len() == 17 && stored_value.is_empty() && kind == LeafValKind::Inline && key[..5] == leaf_key17_prefix(left) {
        if let Err(position) = leaf_search(left, key) {
            return Ok((leaf_split_key17(left, right, Some((key, position))), None));
        }
    }
    leaf_split_general(left, right, key, stored_value, kind, upsert)
}

/// Materializes the sorted entries and the new one, and splits them 50/50 by byte weight.
fn leaf_split_general(
    left: &mut Page,
    right: &mut Page,
    key: &[u8],
    stored_value: &[u8],
    kind: LeafValKind,
    upsert: bool,
) -> Result<(Vec<u8>, Option<PageId>)> {
    let count = left.slot_count() as usize;
    let left_id = left.page_id();
    let right_id = right.page_id();
    let old_next = left.next_page_id();
    let lsn = left.lsn();
    let mut entries: Vec<(Vec<u8>, Vec<u8>, LeafValKind)> = Vec::with_capacity(count + 1);
    for idx in 0..count {
        let k = leaf_entry_key(left, idx).as_slice().to_vec();
        let (ekind, val_bytes) = leaf_entry_val(left, idx);
        entries.push((k, val_bytes.to_vec(), ekind));
    }

    let mut replaced_ovf_pid = None;
    match entries.binary_search_by(|(k, _, _)| k.as_slice().cmp(key)) {
        Ok(pos) => {
            if !upsert {
                return Err(DovetailError::DuplicateKey);
            }
            if entries[pos].2 == LeafValKind::Overflow {
                replaced_ovf_pid = Some(decode_overflow_ptr(&entries[pos].1).1);
            }
            entries[pos].1 = stored_value.to_vec();
            entries[pos].2 = kind;
        }
        Err(pos) => {
            entries.insert(pos, (key.to_vec(), stored_value.to_vec(), kind));
        }
    }

    let all_key8 = entries.iter().all(|(k, _, _)| k.len() == 8);
    let all_key17 = entries
        .iter()
        .all(|(k, v, kd)| k.len() == 17 && v.is_empty() && *kd == LeafValKind::Inline);

    // If a full KEY17 leaf splits because a second 5-byte prefix entered, split directly at the
    // 5-byte prefix boundary so BOTH halves stay in compact LEAF_FLAG_KEY17_PREFIX format
    // (guaranteeing zero downgrade bloat and zero PageFull even when count > 605)!
    let mut split_idx = entries.len() / 2;
    let mut split_at_prefix_boundary = false;
    // The entries of a full KEY17 leaf only fit in that format, so another key gets a page of its own. See
    // `is_within_key17`.
    let position = entries.partition_point(|(k, _, _)| k.as_slice() < key);
    if is_key17_leaf(left) && !all_key17 && (position == 0 || position == count) {
        split_idx = position.max(1);
        split_at_prefix_boundary = true;
    }
    if all_key17 && entries.len() >= 2 && entries[0].0[0..5] != entries[entries.len() - 1].0[0..5] {
        let first_pref = &entries[0].0[0..5];
        if let Some(boundary) = entries.iter().position(|(k, _, _)| &k[0..5] != first_pref) {
            let right_uniform = entries[boundary..]
                .iter()
                .all(|(k, _, _)| &k[0..5] == &entries[boundary].0[0..5]);
            let max_key17 = (PAGE_SIZE - LEAF_KEY17_DATA_START) / LEAF_KEY17_ENTRY_SIZE;
            if boundary >= 1
                && boundary <= max_key17
                && (entries.len() - boundary) <= max_key17
                && right_uniform
            {
                split_idx = boundary;
                split_at_prefix_boundary = true;
            }
        }
    }

    if !split_at_prefix_boundary {
        let entry_weight = |k: &[u8], v: &[u8]| -> usize {
            if all_key8 {
                SLOT_SIZE + v.len()
            } else if all_key17 {
                LEAF_KEY17_ENTRY_SIZE
            } else {
                SLOT_SIZE + 2 + k.len() + v.len()
            }
        };
        let total_bytes: usize = entries.iter().map(|(k, v, _)| entry_weight(k, v)).sum();
        let mut acc = 0usize;
        for (i, (k, v, _)) in entries.iter().enumerate() {
            acc += entry_weight(k, v);
            if acc >= total_bytes / 2 && i > 0 {
                split_idx = i;
                break;
            }
        }
        split_idx = split_idx.clamp(1, entries.len() - 1);
    }

    let old_prev = left.prev_page_id();

    left.init(left_id, PageType::BTreeLeaf);
    left.set_lsn(lsn);
    left.set_prev_page_id(old_prev);
    left.set_next_page_id(right_id);

    right.init(right_id, PageType::BTreeLeaf);
    right.set_lsn(lsn);
    right.set_prev_page_id(left_id);
    right.set_next_page_id(old_next);

    for (k, v, ovf) in &entries[..split_idx] {
        let (ok, _) = leaf_try_insert(left, k, v, *ovf, true)?;
        if !ok {
            return Err(DovetailError::PageFull { page_id: left_id });
        }
    }
    for (k, v, ovf) in &entries[split_idx..] {
        let (ok, _) = leaf_try_insert(right, k, v, *ovf, true)?;
        if !ok {
            return Err(DovetailError::PageFull { page_id: right_id });
        }
    }

    Ok((entries[split_idx].0.clone(), replaced_ovf_pid))
}

/// Splits a `LEAF_FLAG_KEY8_PREFIX` leaf and adds an entry with the same key prefix, without
/// allocating memory for every entry. Same result as the general split.
fn leaf_split_key8(
    left: &mut Page,
    right: &mut Page,
    key: &[u8],
    stored_value: &[u8],
    kind: LeafValKind,
    upsert: bool,
) -> Result<(Vec<u8>, Option<PageId>)> {
    let old = left.clone();
    let count = old.slot_count() as usize;
    let new_slot = Slot { offset: 0, key_len: kind.len_field(stored_value), hint: key_low_bytes(key) };
    let (pos, replaces) = match leaf_search(&old, key) {
        Ok(_) if !upsert => return Err(DovetailError::DuplicateKey),
        Ok(idx) => (idx, true),
        Err(idx) => (idx, false),
    };
    let entry = |i: usize| -> (Slot, &[u8]) {
        if i == pos {
            return (new_slot, stored_value);
        }
        let idx = if i > pos && !replaces { i - 1 } else { i };
        let slot = Slot::read(&old, LEAF_KEY8_SLOTS_START, idx);
        let start = slot.offset as usize;
        (slot, &old.data[start..start + leaf_stored_val_len(slot.key_len)])
    };
    let total = if replaces { count } else { count + 1 };

    let total_bytes: usize = (0..total).map(|i| SLOT_SIZE + entry(i).1.len()).sum();
    let mut split_idx = total / 2;
    let mut acc = 0usize;
    for i in 0..total {
        acc += SLOT_SIZE + entry(i).1.len();
        if acc >= total_bytes / 2 && i > 0 {
            split_idx = i;
            break;
        }
    }
    let split_idx = split_idx.clamp(1, total - 1);

    let fill = |page: &mut Page, page_id: PageId, prev: PageId, next: PageId, range: std::ops::Range<usize>| {
        page.init(page_id, PageType::BTreeLeaf);
        page.set_lsn(old.lsn());
        page.set_prev_page_id(prev);
        page.set_next_page_id(next);
        page.set_flags(LEAF_FLAG_KEY8_PREFIX);
        page.data[LEAF_KEY8_PREFIX_OFFSET..LEAF_KEY8_SLOTS_START].copy_from_slice(&key[0..4]);
        let slots_end = LEAF_KEY8_SLOTS_START + range.len() * SLOT_SIZE;
        let mut end = PAGE_SIZE;
        for (idx, i) in range.clone().enumerate() {
            let (mut slot, value) = entry(i);
            if slots_end + value.len() > end {
                return Err(DovetailError::PageFull { page_id });
            }
            end -= value.len();
            page.data[end..end + value.len()].copy_from_slice(value);
            slot.offset = end as u16;
            slot.write(page, LEAF_KEY8_SLOTS_START, idx);
        }
        page.set_slot_count(range.len() as u16);
        page.set_free_space_start(slots_end as u16);
        page.set_free_space_end(end as u16);
        Ok(())
    };
    let (left_id, right_id) = (old.page_id(), right.page_id());
    fill(left, left_id, old.prev_page_id(), right_id, 0..split_idx)?;
    fill(right, right_id, left_id, old.next_page_id(), split_idx..total)?;

    let replaced = replaces.then(|| leaf_entry_val(&old, pos));
    let replaced_ovf_pid = match replaced {
        Some((LeafValKind::Overflow, pointer)) => Some(decode_overflow_ptr(pointer).1),
        _ => None,
    };
    Ok((leaf_entry_key(right, 0).as_slice().to_vec(), replaced_ovf_pid))
}

/// If a key of another length belongs between the entries of a `LEAF_FLAG_KEY17_PREFIX` leaf. The entries on
/// its side of a split take more than twice the space then, so they may not fit even if they are only half
/// of a full leaf.
fn is_within_key17(page: &Page, key: &[u8]) -> bool {
    is_key17_leaf(page) && key.len() != 17 && matches!(leaf_search(page, key), Err(i) if i > 0 && i < page.slot_count() as usize)
}

/// Splits a `LEAF_FLAG_KEY17_PREFIX` leaf and adds a new key with the same prefix at a position, if any. Same
/// result as the general split. An index that was just built has only full leaves, so many of the first
/// inserts split one while all others wait for the tree. Returns the first key of `right`.
fn leaf_split_key17(left: &mut Page, right: &mut Page, added: Option<(&[u8], usize)>) -> Vec<u8> {
    let count = left.slot_count() as usize;
    let total = count + added.is_some() as usize;
    let prefix = leaf_key17_prefix(left);
    let place = |i: usize| i * LEAF_KEY17_ENTRY_SIZE;
    let mut all = [0u8; PAGE_SIZE + LEAF_KEY17_ENTRY_SIZE];
    let old = &left.data[LEAF_KEY17_DATA_START..][..place(count)];
    match added {
        Some((key, position)) => {
            all[..place(position)].copy_from_slice(&old[..place(position)]);
            all[place(position)..place(position + 1)].copy_from_slice(&key[5..]);
            all[place(position + 1)..place(total)].copy_from_slice(&old[place(position)..]);
        }
        None => all[..place(count)].copy_from_slice(old),
    }

    let split = (total.div_ceil(2) - 1).clamp(1, total - 1);
    let (left_id, right_id, lsn) = (left.page_id(), right.page_id(), left.lsn());
    let (before, after) = (left.prev_page_id(), left.next_page_id());
    let fill = |page: &mut Page, page_id: PageId, prev: PageId, next: PageId, range: std::ops::Range<usize>| {
        page.init(page_id, PageType::BTreeLeaf);
        page.set_lsn(lsn);
        page.set_prev_page_id(prev);
        page.set_next_page_id(next);
        page.set_flags(LEAF_FLAG_KEY17_PREFIX);
        page.data[LEAF_KEY17_PREFIX_OFFSET..LEAF_KEY17_DATA_START].copy_from_slice(&prefix);
        let end = LEAF_KEY17_DATA_START + place(range.len());
        page.data[LEAF_KEY17_DATA_START..end].copy_from_slice(&all[place(range.start)..place(range.end)]);
        page.set_slot_count(range.len() as u16);
        page.set_free_space_start(end as u16);
        page.set_free_space_end(PAGE_SIZE as u16);
    };
    fill(left, left_id, before, right_id, 0..split);
    fill(right, right_id, left_id, after, split..total);
    leaf_entry_key(right, 0).as_slice().to_vec()
}

// ---------- Internal Page Helpers ----------
// Header extra: bytes 32..36 = leftmost_child (PageId)
/// Shortens the first key of a page as far as it still lies behind the last one of the page before. An inner
/// page then has room for many more long keys, so that the tree has fewer levels.
#[cold]
#[inline(never)]
fn shorten_separator(separator: &mut Vec<u8>, before: &Page) {
    /// Shorter keys are not worth it.
    const LONG: usize = 24;
    let count = before.slot_count() as usize;
    if separator.len() <= LONG || count == 0 {
        return;
    }
    let last = leaf_entry_key(before, count - 1);
    let same = last.as_slice().iter().zip(&*separator).take_while(|(a, b)| a == b).count();
    separator.truncate(same + 1);
}

// Internal tuple at `slot.offset`: [ child_page_id: u32 | sep_key_bytes (key_len) ]

#[inline]
fn internal_leftmost(page: &Page) -> PageId {
    u32::from_le_bytes(
        page.data[INTERNAL_LEFTMOST_OFFSET..INTERNAL_LEFTMOST_OFFSET + 4]
            .try_into()
            .unwrap(),
    )
}

#[inline]
fn internal_set_leftmost(page: &mut Page, child: PageId) {
    page.data[INTERNAL_LEFTMOST_OFFSET..INTERNAL_LEFTMOST_OFFSET + 4]
        .copy_from_slice(&child.to_le_bytes());
}

#[inline]
fn internal_child(page: &Page, slot: Slot) -> PageId {
    let off = slot.offset as usize;
    u32::from_le_bytes(page.data[off..off + 4].try_into().unwrap())
}

#[inline]
fn internal_key(page: &Page, slot: Slot) -> &[u8] {
    let start = slot.offset as usize + 4;
    &page.data[start..start + slot.key_len as usize]
}

fn internal_init(page: &mut Page, page_id: PageId, leftmost_child: PageId) {
    page.init(page_id, PageType::BTreeInternal);
    page.set_free_space_start(INTERNAL_SLOTS_START as u16);
    internal_set_leftmost(page, leftmost_child);
}

/// Finds the child page for `key` using prefix-hinted binary search.
/// Child semantics: leftmost handles `< sep[0]`; slot `i` handles `>= sep[i]` and `< sep[i+1]`.
#[inline]
fn internal_find_child(page: &Page, key: &[u8]) -> PageId {
    let count = page.slot_count() as usize;
    if count == 0 {
        return internal_leftmost(page);
    }
    let target_hint = key_hint(key);
    let mut lo = 0usize;
    let mut hi = count;
    // Upper bound: first index where sep[idx] > key
    while lo < hi {
        let mid = lo + ((hi - lo) >> 1);
        let slot = Slot::read(page, INTERNAL_SLOTS_START, mid);
        let ord = match slot.hint.cmp(&target_hint) {
            Ordering::Equal => compare_keys(internal_key(page, slot), key),
            non_eq => non_eq,
        };
        if ord == Ordering::Greater {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    if lo == 0 {
        internal_leftmost(page)
    } else {
        let slot = Slot::read(page, INTERNAL_SLOTS_START, lo - 1);
        internal_child(page, slot)
    }
}

fn internal_try_insert(page: &mut Page, sep_key: &[u8], right_child: PageId) -> bool {
    let tuple_size = 4 + sep_key.len();
    let needed = SLOT_SIZE + tuple_size;
    if page.free_bytes() < needed {
        return false;
    }

    let count = page.slot_count() as usize;
    let target_hint = key_hint(sep_key);
    let mut lo = 0usize;
    let mut hi = count;
    while lo < hi {
        let mid = lo + ((hi - lo) >> 1);
        let slot = Slot::read(page, INTERNAL_SLOTS_START, mid);
        let ord = match slot.hint.cmp(&target_hint) {
            Ordering::Equal => internal_key(page, slot).cmp(sep_key),
            non_eq => non_eq,
        };
        if ord == Ordering::Less {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    let insert_idx = lo;

    let new_end = page.free_space_end() as usize - tuple_size;
    page.data[new_end..new_end + 4].copy_from_slice(&right_child.to_le_bytes());
    page.data[new_end + 4..new_end + tuple_size].copy_from_slice(sep_key);

    if insert_idx < count {
        let src_start = INTERNAL_SLOTS_START + insert_idx * SLOT_SIZE;
        let src_end = INTERNAL_SLOTS_START + count * SLOT_SIZE;
        page.data
            .copy_within(src_start..src_end, src_start + SLOT_SIZE);
    }

    let new_slot = Slot {
        offset: new_end as u16,
        key_len: sep_key.len() as u16,
        hint: target_hint,
    };
    new_slot.write(page, INTERNAL_SLOTS_START, insert_idx);
    page.set_slot_count((count + 1) as u16);
    page.set_free_space_start((INTERNAL_SLOTS_START + (count + 1) * SLOT_SIZE) as u16);
    page.set_free_space_end(new_end as u16);
    true
}

/// Splits a full internal page, promoting the middle separator key to the parent.
fn internal_split_and_insert(
    left: &mut Page,
    right: &mut Page,
    sep_key: &[u8],
    right_child: PageId,
) -> Result<Vec<u8>> {
    let count = left.slot_count() as usize;
    let leftmost = internal_leftmost(left);
    let mut entries: Vec<(Vec<u8>, PageId)> = Vec::with_capacity(count + 1);
    for idx in 0..count {
        let slot = Slot::read(left, INTERNAL_SLOTS_START, idx);
        entries.push((
            internal_key(left, slot).to_vec(),
            internal_child(left, slot),
        ));
    }

    let pos = entries
        .binary_search_by(|(k, _)| k.as_slice().cmp(sep_key))
        .unwrap_or_else(|p| p);
    entries.insert(pos, (sep_key.to_vec(), right_child));

    // In the middle of the bytes. With keys of very different lengths, half of the keys may not fit on a page.
    let weight = |key: &[u8]| SLOT_SIZE + 4 + key.len();
    let total: usize = entries.iter().map(|(k, _)| weight(k)).sum();
    let mut before = 0;
    let mid = entries.iter().position(|(k, _)| {
        before += weight(k);
        before * 2 > total
    });
    let mid = mid.unwrap_or(entries.len() / 2);
    let (promoted_key, right_leftmost) = entries[mid].clone();

    let left_id = left.page_id();
    let right_id = right.page_id();
    let lsn = left.lsn();

    internal_init(left, left_id, leftmost);
    left.set_lsn(lsn);
    internal_init(right, right_id, right_leftmost);
    right.set_lsn(lsn);

    for (k, child) in &entries[..mid] {
        if !internal_try_insert(left, k, *child) {
            return Err(DovetailError::PageFull { page_id: left_id });
        }
    }
    for (k, child) in &entries[mid + 1..] {
        if !internal_try_insert(right, k, *child) {
            return Err(DovetailError::PageFull { page_id: right_id });
        }
    }

    Ok(promoted_key)
}

/// Concurrent 4-byte Prefix-Hinted B+Tree backed by DovetailDB's 16KB S3-FIFO Buffer Pool.
///
/// Concurrency model:
/// - Reads and non-splitting leaf mutations take a shared `tree_latch.read()`, so multi-core reads
///   and inserts into distinct leaf pages proceed in parallel via per-page latches!
/// - Only page splits (~0.5% of inserts on 16KB pages) acquire `tree_latch.write()` briefly.
/// Resumable state for `BTree::scan_next_chunk` (holds zero page latches between chunks).
#[derive(Debug, Clone)]
pub struct BTreeScanCursor {
    pub prev_page_id: PageId,
    pub next_page_hint: PageId,
    pub last_key: Option<Vec<u8>>,
    /// Optional inclusive lower bound for range scans (seeked once on first chunk).
    pub start_key: Option<Vec<u8>>,
    /// Optional exclusive upper bound for range scans (stops immediately once `k >= end_key`).
    pub end_key: Option<Vec<u8>>,
    pub done: bool,
}

impl Default for BTreeScanCursor {
    fn default() -> Self {
        Self {
            prev_page_id: INVALID_PAGE_ID,
            next_page_hint: INVALID_PAGE_ID,
            last_key: None,
            start_key: None,
            end_key: None,
            done: false,
        }
    }
}

impl BTreeScanCursor {
    pub fn with_range(start_inclusive: Option<&[u8]>, end_exclusive: Option<&[u8]>) -> Self {
        let done = match (start_inclusive, end_exclusive) {
            (Some(s), Some(e)) => s >= e,
            _ => false,
        };
        Self {
            prev_page_id: INVALID_PAGE_ID,
            next_page_hint: INVALID_PAGE_ID,
            last_key: None,
            start_key: start_inclusive.map(|k| k.to_vec()),
            end_key: end_exclusive.map(|k| k.to_vec()),
            done,
        }
    }
}

pub struct BTree {
    pool: Arc<BufferPool>,
    root_page_id: AtomicU32,
    /// Packed `(page_id: u32) << 32 | (frame_id: u32)` hint (`0` = unset, `u32::MAX` = unknown frame_id).
    rightmost_leaf_hint: AtomicU64,
    tree_latch: RwLock<()>,
    /// Changes whenever `tree_latch` is held exclusively.
    structure: AtomicU64,
    /// See `lock_for_update`.
    update_lock: std::sync::Mutex<()>,
}

/// Where a caller has changed a tree last, so that the next change nearby finds its leaf without a way
/// down from the root. Useless, but never wrong, once pages have been split or removed.
#[derive(Debug, Clone, Copy, Default)]
pub struct LeafHint {
    page: PageId,
    structure: u64,
    /// The entry behind the last one.
    next: usize,
}

/// Whether `key` belongs on this leaf because it lies between two of its entries or is one.
fn leaf_covers(page: &Page, key: &[u8]) -> bool {
    let count = page.slot_count() as usize;
    page.page_type() == Some(PageType::BTreeLeaf)
        && count > 0
        && leaf_entry_key(page, 0).as_slice() <= key
        && key <= leaf_entry_key(page, count - 1).as_slice()
}

#[inline]
fn pack_hint(page_id: PageId, frame_id: u32) -> u64 {
    ((page_id as u64) << 32) | (frame_id as u64)
}

fn key_too_long(key: &[u8]) -> DovetailError {
    DovetailError::sql("54000", format!("index row size {} exceeds maximum 2048", key.len()))
}

/// Adds an entry behind all others of the last leaf, if its key is larger, it is stored as it is, and there is
/// room for it.
fn leaf_append(leaf: &mut PageWriteGuard, key: &[u8], value: &[u8]) -> bool {
    let count = leaf.slot_count() as usize;
    if value.len() >= INLINE_COMPRESS_THRESHOLD || key.len() > 2048 || count == 0 {
        return false;
    }
    if is_key17_leaf(leaf) {
        let is_next = key.len() == 17
            && value.is_empty()
            && key[0..5] == leaf_key17_prefix(leaf)
            && &key[5..17] > leaf_key17_suffix(leaf, count - 1)
            && leaf.free_bytes() >= LEAF_KEY17_ENTRY_SIZE;
        if is_next {
            let start = LEAF_KEY17_DATA_START + count * LEAF_KEY17_ENTRY_SIZE;
            leaf.data[start..start + LEAF_KEY17_ENTRY_SIZE].copy_from_slice(&key[5..17]);
            leaf.set_slot_count((count + 1) as u16);
            leaf.set_free_space_start((start + LEAF_KEY17_ENTRY_SIZE) as u16);
        }
        return is_next;
    }
    let is_key8 = is_key8_leaf(leaf);
    let (slots, hint, size) = if is_key8 {
        if key.len() != 8 || key[0..4] != leaf_key8_prefix(leaf) {
            return false;
        }
        let low = key_low_bytes(key);
        if low <= Slot::read(leaf, LEAF_KEY8_SLOTS_START, count - 1).hint {
            return false;
        }
        (LEAF_KEY8_SLOTS_START, low, value.len())
    } else {
        if key <= leaf_key(leaf, Slot::read(leaf, LEAF_SLOTS_START, count - 1)) {
            return false;
        }
        (LEAF_SLOTS_START, key_hint(key), 2 + key.len() + value.len())
    };
    if leaf.free_bytes() < SLOT_SIZE + size {
        return false;
    }
    let end = leaf.free_space_end() as usize;
    let start = end - size;
    if !is_key8 {
        leaf.data[start..start + 2].copy_from_slice(&(value.len() as u16).to_le_bytes());
        leaf.data[start + 2..start + 2 + key.len()].copy_from_slice(key);
    }
    leaf.data[end - value.len()..end].copy_from_slice(value);
    let key_len = if is_key8 { value.len() } else { key.len() } as u16;
    Slot { offset: start as u16, key_len, hint }.write(leaf, slots, count);
    leaf.set_slot_count((count + 1) as u16);
    leaf.set_free_space_start((slots + (count + 1) * SLOT_SIZE) as u16);
    leaf.set_free_space_end(start as u16);
    true
}

impl BTree {
    pub fn create(pool: Arc<BufferPool>) -> Result<Self> {
        let root_id = {
            let (id, _guard) = pool.new_page(PageType::BTreeLeaf)?;
            id
        };
        Ok(Self {
            pool,
            root_page_id: AtomicU32::new(root_id),
            rightmost_leaf_hint: AtomicU64::new(pack_hint(root_id, u32::MAX)),
            tree_latch: RwLock::new(()),
            structure: AtomicU64::new(0),
            update_lock: std::sync::Mutex::new(()),
        })
    }

    pub fn open(pool: Arc<BufferPool>, root_page_id: PageId) -> Self {
        Self {
            pool,
            root_page_id: AtomicU32::new(root_page_id),
            rightmost_leaf_hint: AtomicU64::new(0),
            tree_latch: RwLock::new(()),
            structure: AtomicU64::new(0),
            update_lock: std::sync::Mutex::new(()),
        }
    }

    #[inline]
    pub fn root_page_id(&self) -> PageId {
        self.root_page_id.load(AtomicOrdering::Acquire)
    }

    fn lock_structure(&self) -> std::sync::RwLockWriteGuard<'_, ()> {
        let guard = self.tree_latch.write().unwrap();
        self.structure.fetch_add(1, AtomicOrdering::Relaxed);
        guard
    }

    pub fn set_root_page_id(&self, new_root: PageId) {
        let _guard = self.lock_structure();
        self.root_page_id.store(new_root, AtomicOrdering::Release);
    }

    /// Prepares a value for leaf storage:
    /// - `< 1KB`: stored directly inline (zero compression overhead on hot OLTP rows)
    /// - `1KB..=4KB`: opportunistically LZ-compressed inline if compression saves >= 20%
    /// - `> 4KB`: LZ-compressed first; if compressed payload fits `<= 4KB`, stored INLINE right
    ///   inside the B+Tree leaf (saving an entire 16KB Overflow page + extra disk read!),
    ///   otherwise spilled to chained `PageType::Overflow` pages.
    fn prepare_leaf_value<'a>(&self, value: &'a [u8], lsn: Lsn) -> Result<PreparedVal<'a>> {
        if value.len() < INLINE_COMPRESS_THRESHOLD {
            return Ok(PreparedVal::Inline(value));
        }
        let compressed = lz_compress(value);
        if value.len() <= INLINE_VALUE_MAX {
            // Only compress medium rows when savings are at least 20%.
            if compressed.len() + (value.len() / 5) <= value.len() {
                return Ok(PreparedVal::InlineCompressed(compressed));
            }
            return Ok(PreparedVal::Inline(value));
        }
        if compressed.len() <= INLINE_VALUE_MAX {
            return Ok(PreparedVal::InlineCompressed(compressed));
        }
        let first_pid =
            write_overflow_chain_with_compressed(&self.pool, value, Some(&compressed), lsn)?;
        Ok(PreparedVal::Overflow(encode_overflow_ptr(
            value.len(),
            first_pid,
        )))
    }

    /// Zero-allocation OLTP Fast-Path lookup: passes the borrowed value slice directly to `f`
    /// for inline rows (<= 4KB), transparently LZ-decompresses inline-compressed values, or
    /// reassembles chained Overflow pages for huge incompressible rows!
    pub fn get_with<R>(&self, key: &[u8], f: impl FnOnce(&[u8]) -> R) -> Result<Option<R>> {
        let _tree_guard = self.tree_latch.read().unwrap();
        let mut page_id = self.root_page_id.load(AtomicOrdering::Acquire);
        loop {
            let page = self.pool.fetch_page_read(page_id)?;
            match page.page_type() {
                Some(PageType::BTreeLeaf) => {
                    return match leaf_search(&page, key) {
                        Ok(idx) => {
                            let (kind, raw_val) = leaf_entry_val(&page, idx);
                            match kind {
                                LeafValKind::Inline => Ok(Some(f(raw_val))),
                                LeafValKind::InlineCompressed => {
                                    let decomp = lz_decompress(raw_val)?;
                                    drop(page);
                                    Ok(Some(f(&decomp)))
                                }
                                LeafValKind::Overflow => {
                                    let (total_len, first_pid) = decode_overflow_ptr(raw_val);
                                    drop(page);
                                    let assembled =
                                        read_overflow_chain(&self.pool, first_pid, total_len)?;
                                    Ok(Some(f(&assembled)))
                                }
                            }
                        }
                        Err(_) => Ok(None),
                    };
                }
                Some(PageType::BTreeInternal) => {
                    page_id = internal_find_child(&page, key);
                }
                other => {
                    return Err(DovetailError::Corruption(format!(
                        "Unexpected page type {:?} in B+Tree page {}",
                        other, page_id
                    )));
                }
            }
        }
    }

    /// Looks up many keys. Calls `f` for each, in the given order, with its position and value, until it
    /// returns `false`. Pages shared with the previous key are not fetched again, so this is faster than
    /// single lookups, most of all for sorted keys. `f` must not use this tree.
    pub fn get_many<K: AsRef<[u8]>>(
        &self,
        keys: impl IntoIterator<Item = K>,
        mut f: impl FnMut(usize, Option<&[u8]>) -> bool,
    ) -> Result<()> {
        let _tree_guard = self.tree_latch.read().unwrap();
        let root = self.root_page_id.load(AtomicOrdering::Acquire);
        // Internal pages from the root down to the parent of `leaf`. Holding them blocks no other user of
        // the tree: they only change under `tree_latch.write()`.
        let mut path: Vec<(PageId, PageReadGuard<'_>)> = Vec::new();
        let mut leaf: Option<(PageId, PageReadGuard<'_>)> = None;
        for (i, key) in keys.into_iter().enumerate() {
            let key = key.as_ref();
            let mut page_id = root;
            let mut depth = 0;
            loop {
                if let Some((id, page)) = path.get(depth) {
                    if *id == page_id {
                        page_id = internal_find_child(page, key);
                        depth += 1;
                        continue;
                    }
                }
                if leaf.as_ref().is_some_and(|(id, _)| *id == page_id) {
                    break;
                }
                // Never wait for a page while holding a leaf.
                leaf = None;
                path.truncate(depth);
                let page = self.pool.fetch_page_read(page_id)?;
                match page.page_type() {
                    Some(PageType::BTreeLeaf) => {
                        leaf = Some((page_id, page));
                        break;
                    }
                    Some(PageType::BTreeInternal) => path.push((page_id, page)),
                    other => {
                        return Err(DovetailError::Corruption(format!(
                            "Unexpected page type {:?} in B+Tree page {}",
                            other, page_id
                        )));
                    }
                }
            }
            let Some((_, page)) = &leaf else { unreachable!() };
            let go_on = match leaf_search(page, key) {
                Err(_) => f(i, None),
                Ok(idx) => match leaf_entry_val(page, idx) {
                    (LeafValKind::Inline, raw) => f(i, Some(raw)),
                    (LeafValKind::InlineCompressed, raw) => f(i, Some(&lz_decompress(raw)?)),
                    (LeafValKind::Overflow, raw) => {
                        let (total_len, first_pid) = decode_overflow_ptr(raw);
                        leaf = None;
                        f(i, Some(&read_overflow_chain(&self.pool, first_pid, total_len)?))
                    }
                },
            };
            if !go_on {
                break;
            }
        }
        Ok(())
    }

    /// Changes the values of many keys. Calls `f` for each, in the given order, with its position, its
    /// value, and an empty buffer; if `f` returns `true`, the buffer becomes the new value. Keys on the same
    /// leaf share one visit, so sorted keys are much faster than single changes. `f` must not use this tree.
    /// If a value does not fit in its leaf, `f` is called a second time for it, whose result counts.
    /// After an error the keys before it stay changed.
    pub fn update_many<K: AsRef<[u8]>>(
        &self,
        keys: &[K],
        lsn: Lsn,
        f: impl FnMut(usize, Option<&[u8]>, &mut Vec<u8>) -> Result<bool>,
    ) -> Result<()> {
        self.update_near(&mut LeafHint::default(), keys, lsn, f)
    }

    /// [`Self::update_many`] that calls `leave` each time before others can see the changes made so far. It
    /// may be called without any change since the last time, and must not use this tree.
    pub fn update_many_by_leaf<K: AsRef<[u8]>>(
        &self,
        keys: &[K],
        lsn: Lsn,
        f: impl FnMut(usize, Option<&[u8]>, &mut Vec<u8>) -> Result<bool>,
        leave: impl FnMut(),
    ) -> Result<()> {
        self.update_near_by_leaf(&mut LeafHint::default(), keys, lsn, f, leave)
    }

    /// [`Self::update_many`] for a caller that comes back with keys near the last ones. The hint must be
    /// used for this tree only.
    pub fn update_near<K: AsRef<[u8]>>(
        &self,
        hint: &mut LeafHint,
        keys: &[K],
        lsn: Lsn,
        f: impl FnMut(usize, Option<&[u8]>, &mut Vec<u8>) -> Result<bool>,
    ) -> Result<()> {
        self.update_near_by_leaf(hint, keys, lsn, f, || {})
    }

    fn update_near_by_leaf<K: AsRef<[u8]>>(
        &self,
        hint: &mut LeafHint,
        keys: &[K],
        lsn: Lsn,
        mut f: impl FnMut(usize, Option<&[u8]>, &mut Vec<u8>) -> Result<bool>,
        mut leave: impl FnMut(),
    ) -> Result<()> {
        let mut replaced = Vec::new();
        let mut done = 0;
        let result = loop {
            let changed = {
                let _tree_guard = self.tree_latch.read().unwrap();
                let mut leaf = None;
                let changed = self.update_many_in_leaves(hint, &mut leaf, keys, &mut done, lsn, &mut f, &mut leave, &mut replaced);
                leave();
                changed
            };
            match changed {
                Ok(()) if done < keys.len() => {}
                result => break result,
            }
            if let Err(e) = self.update_with_split(keys[done].as_ref(), done, lsn, &mut f, &mut leave) {
                break Err(e);
            }
            done += 1;
        };
        for first_pid in replaced {
            let _ = free_overflow_chain(&self.pool, first_pid);
        }
        result
    }

    /// `update_near` from position `done` on, until a value does not fit in its leaf. The caller has locked
    /// the tree for reading, and calls `leave` before it gives up `leaf`.
    #[allow(clippy::too_many_arguments)]
    fn update_many_in_leaves<'t, K: AsRef<[u8]>>(
        &'t self,
        hint: &mut LeafHint,
        leaf: &mut Option<(PageId, crate::buffer_pool::PageWriteGuard<'t>)>,
        keys: &[K],
        done: &mut usize,
        lsn: Lsn,
        f: &mut impl FnMut(usize, Option<&[u8]>, &mut Vec<u8>) -> Result<bool>,
        leave: &mut impl FnMut(),
        replaced: &mut Vec<PageId>,
    ) -> Result<()> {
        let root = self.root_page_id.load(AtomicOrdering::Acquire);
        // As in `get_many`.
        let mut path: Vec<(PageId, PageReadGuard<'_>)> = Vec::new();
        let mut value = Vec::new();
        // The entry after the last one, often that of the next key.
        let mut next = 0;
        // Pages of the tree only change their place in it under `lock_structure`.
        let structure = self.structure.load(AtomicOrdering::Relaxed);
        let last = std::mem::take(hint);
        if let Some(key) = keys.get(*done).filter(|_| last.page != INVALID_PAGE_ID && last.structure == structure) {
            let page = self.pool.fetch_page_write(last.page)?;
            if leaf_covers(&page, key.as_ref()) {
                *leaf = Some((last.page, page));
                next = last.next;
            }
        }
        let mut is_found = leaf.is_some();
        while let Some(key) = keys.get(*done) {
            let key = key.as_ref();
            let mut page_id = root;
            let mut depth = 0;
            let near = leaf.as_ref().and_then(|(_, page)| leaf_key8_near(page, next, key));
            while near.is_none() && !std::mem::take(&mut is_found) {
                if let Some((id, page)) = path.get(depth) {
                    if *id == page_id {
                        page_id = internal_find_child(page, key);
                        depth += 1;
                        continue;
                    }
                }
                if leaf.as_ref().is_some_and(|(id, _)| *id == page_id) {
                    break;
                }
                // Never wait for a page while holding a leaf.
                if leaf.is_some() {
                    leave();
                    *leaf = None;
                }
                path.truncate(depth);
                let page = self.pool.fetch_page_read(page_id)?;
                match page.page_type() {
                    Some(PageType::BTreeLeaf) => {
                        drop(page);
                        *leaf = Some((page_id, self.pool.fetch_page_write(page_id)?));
                        break;
                    }
                    Some(PageType::BTreeInternal) => path.push((page_id, page)),
                    other => {
                        return Err(DovetailError::Corruption(format!(
                            "Unexpected page type {:?} in B+Tree page {}",
                            other, page_id
                        )));
                    }
                }
            }
            let Some((_, page)) = leaf else { unreachable!() };
            value.clear();
            let position = near.map_or_else(|| leaf_search(page, key), Ok);
            next = position.map_or(0, |idx| idx + 1);
            let change = match position {
                Err(_) => f(*done, None, &mut value)?,
                Ok(idx) => match leaf_entry_val(page, idx) {
                    (LeafValKind::Inline, raw) => f(*done, Some(raw), &mut value)?,
                    (LeafValKind::InlineCompressed, raw) => {
                        f(*done, Some(&lz_decompress(raw)?), &mut value)?
                    }
                    // Reads other pages.
                    (LeafValKind::Overflow, _) => return Ok(()),
                },
            };
            if change {
                if value.len() > INLINE_VALUE_MAX {
                    // May need pages of its own.
                    return Ok(());
                }
                let prepared;
                let (stored_value, kind) = if value.len() < INLINE_COMPRESS_THRESHOLD {
                    (&value[..], LeafValKind::Inline)
                } else {
                    prepared = self.prepare_leaf_value(&value, lsn)?;
                    prepared.as_parts()
                };
                let (fits, overflow) = match position {
                    Ok(idx) if is_key8_leaf(page) => leaf_key8_replace(page, idx, stored_value, kind),
                    _ => leaf_try_insert(page, key, stored_value, kind, true)?,
                };
                if !fits {
                    return Ok(());
                }
                replaced.extend(overflow);
                if lsn > page.lsn() {
                    page.set_lsn(lsn);
                }
            }
            *done += 1;
        }
        if let Some((page, _)) = leaf {
            *hint = LeafHint { page: *page, structure, next };
        }
        Ok(())
    }

    /// `update_many` for one key whose leaf may have to be split.
    fn update_with_split(
        &self,
        key: &[u8],
        position: usize,
        lsn: Lsn,
        f: &mut impl FnMut(usize, Option<&[u8]>, &mut Vec<u8>) -> Result<bool>,
        leave: &mut impl FnMut(),
    ) -> Result<()> {
        let _tree_guard = self.lock_structure();
        let old = self.get_under_lock(key)?;
        let mut value = Vec::new();
        let is_changed = f(position, old.as_deref(), &mut value);
        leave();
        if !is_changed? {
            return Ok(());
        }
        let prepared = self.prepare_leaf_value(&value, lsn)?;
        let (stored_value, kind) = prepared.as_parts();
        if let Some(pid) = self.insert_stored_under_write_lock(key, stored_value, kind, lsn, true)? {
            self.rightmost_leaf_hint.store(pack_hint(pid, u32::MAX), AtomicOrdering::Relaxed);
        }
        Ok(())
    }

    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.get_with(key, |v| v.to_vec())
    }

    /// Returns `true` if the tree is empty OR `min_key` is strictly greater than the rightmost
    /// (maximum) key currently in the B+Tree, proving in O(log N) (O(1) with hint) that NO key
    /// `>= min_key` exists in the tree. Conservatively returns `false` if unsure.
    pub fn is_strictly_after_max(&self, min_key: &[u8]) -> Result<bool> {
        let _tree_guard = self.tree_latch.read().unwrap();
        let root_pid = self.root_page_id.load(AtomicOrdering::Acquire);
        let packed = self.rightmost_leaf_hint.load(AtomicOrdering::Relaxed);
        let hint_pid = (packed >> 32) as PageId;

        let leaf = if hint_pid != INVALID_PAGE_ID {
            let p = self.pool.fetch_page_read(hint_pid)?;
            if p.page_type() == Some(PageType::BTreeLeaf) && p.next_page_id() == INVALID_PAGE_ID {
                (hint_pid, p)
            } else {
                drop(p);
                let mut pid = root_pid;
                loop {
                    let page = self.pool.fetch_page_read(pid)?;
                    match page.page_type() {
                        Some(PageType::BTreeLeaf) => break (pid, page),
                        Some(PageType::BTreeInternal) => {
                            let c = page.slot_count() as usize;
                            pid = if c == 0 {
                                internal_leftmost(&page)
                            } else {
                                internal_child(&page, Slot::read(&page, INTERNAL_SLOTS_START, c - 1))
                            };
                        }
                        _ => return Ok(false),
                    }
                }
            }
        } else {
            let mut pid = root_pid;
            loop {
                let page = self.pool.fetch_page_read(pid)?;
                match page.page_type() {
                    Some(PageType::BTreeLeaf) => break (pid, page),
                    Some(PageType::BTreeInternal) => {
                        let c = page.slot_count() as usize;
                        pid = if c == 0 {
                            internal_leftmost(&page)
                        } else {
                            internal_child(&page, Slot::read(&page, INTERNAL_SLOTS_START, c - 1))
                        };
                    }
                    _ => return Ok(false),
                }
            }
        };

        let (leaf_pid, leaf_page) = leaf;
        if leaf_page.next_page_id() != INVALID_PAGE_ID {
            return Ok(false);
        }
        let count = leaf_page.slot_count() as usize;
        if count == 0 {
            return Ok(leaf_pid == root_pid);
        }
        if is_key17_leaf(&leaf_page) {
            let mut last = [0u8; 17];
            last[0..5].copy_from_slice(&leaf_key17_prefix(&leaf_page));
            last[5..17].copy_from_slice(leaf_key17_suffix(&leaf_page, count - 1));
            Ok(min_key > last.as_slice())
        } else if is_key8_leaf(&leaf_page) {
            let mut last = [0u8; 8];
            last[0..4].copy_from_slice(&leaf_key8_prefix(&leaf_page));
            let lo = Slot::read(&leaf_page, LEAF_KEY8_SLOTS_START, count - 1).hint;
            last[4..8].copy_from_slice(&lo.to_be_bytes());
            Ok(min_key > last.as_slice())
        } else {
            let last = leaf_key(&leaf_page, Slot::read(&leaf_page, LEAF_SLOTS_START, count - 1));
            Ok(min_key > last)
        }
    }

    /// The last leaf, if it is known which one that is. `tree_latch` must be held.
    fn rightmost_leaf(&self) -> Result<Option<PageWriteGuard<'_>>> {
        let packed = self.rightmost_leaf_hint.load(AtomicOrdering::Relaxed);
        let (page_id, frame) = ((packed >> 32) as PageId, packed as u32);
        if page_id == INVALID_PAGE_ID {
            return Ok(None);
        }
        let known = if frame == u32::MAX { None } else { self.pool.try_fetch_frame_write(frame as usize, page_id) };
        let leaf = match known {
            Some(leaf) => leaf,
            None => {
                let (frame, leaf) = self.pool.fetch_page_write_with_fid(page_id)?;
                self.rightmost_leaf_hint.store(pack_hint(page_id, frame as u32), AtomicOrdering::Relaxed);
                leaf
            }
        };
        let is_last = leaf.page_type() == Some(PageType::BTreeLeaf) && leaf.next_page_id() == INVALID_PAGE_ID;
        Ok(Some(leaf).filter(|_| is_last))
    }

    /// Adds a row whose key is larger than all others, without a way down from the root. Returns false, and
    /// does nothing, if the key is not or if there is no room for it in the last leaf.
    #[inline]
    pub fn try_append_rightmost(&self, key: &[u8], value: &[u8], lsn: Lsn) -> Result<bool> {
        Ok(self.append_many(&[key], |_| value, lsn)? == 1)
    }

    /// [`Self::try_append_rightmost`] for many ascending keys. Returns how many of them have been added.
    pub fn append_many<'v, K: AsRef<[u8]>>(&self, keys: &[K], value: impl Fn(usize) -> &'v [u8], lsn: Lsn) -> Result<usize> {
        let _tree_guard = self.tree_latch.read().unwrap();
        let Some(mut leaf) = self.rightmost_leaf()? else { return Ok(0) };
        let mut added = 0;
        while added < keys.len() && leaf_append(&mut leaf, keys[added].as_ref(), value(added)) {
            added += 1;
        }
        if added > 0 && lsn > leaf.lsn() {
            leaf.set_lsn(lsn);
        }
        Ok(added)
    }

    /// Inserts ascending keys without values. Some may be there already.
    pub fn insert_keys<K: AsRef<[u8]>>(&self, keys: &[K], lsn: Lsn) -> Result<()> {
        let mut rest = keys;
        while !rest.is_empty() {
            let added = self.append_many(rest, |_| &[], lsn)?;
            rest = &rest[added..];
            let Some((next, others)) = rest.split_first() else { break };
            self.insert(next.as_ref(), &[], lsn, true)?;
            rest = others;
            if added == 0 {
                break;
            }
        }
        if let Some(long) = rest.iter().find(|key| key.as_ref().len() > 2048) {
            return Err(key_too_long(long.as_ref()));
        }
        self.update_many(rest, lsn, |_, _, _| Ok(true))
    }

    /// Single-traversal in-place fixed-size update for inline (uncompressed, non-overflow) rows.
    ///
    /// - Traverses root->leaf ONCE under `tree_latch.read()`.
    /// - If `key` exists AND is stored as uncompressed `LeafValKind::Inline`, invokes `check_and_mutate`:
    ///   - Returning `Ok(Some(res))` writes the mutated bytes in-place (zero cell relocation/splitting!),
    ///     updates the leaf LSN, and returns `Ok(Some(res))`.
    ///   - Returning `Ok(None)` leaves the page clean and tells caller to fall back.
    /// - Returns `Ok(None)` if key is absent or stored compressed/overflow.
    pub fn update_inline_in_place<T, F>(
        &self,
        key: &[u8],
        lsn: Lsn,
        mut check_and_mutate: F,
    ) -> Result<Option<T>>
    where
        F: FnMut(&mut [u8]) -> Result<Option<T>>,
    {
        let _tree_guard = self.tree_latch.read().unwrap();
        let mut page_id = self.root_page_id.load(AtomicOrdering::Acquire);
        loop {
            let page = self.pool.fetch_page_read(page_id)?;
            match page.page_type() {
                Some(PageType::BTreeLeaf) => {
                    drop(page);
                    let mut leaf = self.pool.fetch_page_write(page_id)?;
                    let Ok(idx) = leaf_search(&leaf, key) else {
                        return Ok(None);
                    };
                    let (start, stored_len) = if is_key17_leaf(&leaf) {
                        return Ok(None);
                    } else if is_key8_leaf(&leaf) {
                        let slot = Slot::read(&leaf, LEAF_KEY8_SLOTS_START, idx);
                        let raw = slot.key_len;
                        if (raw & (OVERFLOW_LEN_FLAG | INLINE_COMPRESSED_FLAG)) != 0 {
                            return Ok(None);
                        }
                        (slot.offset as usize, leaf_stored_val_len(raw))
                    } else {
                        let slot = Slot::read(&leaf, LEAF_SLOTS_START, idx);
                        let off = slot.offset as usize;
                        let raw = u16::from_le_bytes(leaf.data[off..off + 2].try_into().unwrap());
                        if (raw & (OVERFLOW_LEN_FLAG | INLINE_COMPRESSED_FLAG)) != 0 {
                            return Ok(None);
                        }
                        (off + 2 + slot.key_len as usize, leaf_stored_val_len(raw))
                    };
                    let res = check_and_mutate(&mut leaf.data[start..start + stored_len])?;
                    if let Some(val) = res {
                        if lsn > leaf.lsn() {
                            leaf.set_lsn(lsn);
                        }
                        return Ok(Some(val));
                    }
                    return Ok(None);
                }
                Some(PageType::BTreeInternal) => {
                    page_id = internal_find_child(&page, key);
                }
                other => {
                    return Err(DovetailError::Corruption(format!(
                        "Unexpected page type {:?} in B+Tree page {}",
                        other, page_id
                    )));
                }
            }
        }
    }

    /// Single-traversal MVCC-friendly upsert:
    /// - Fast-path O(1) rightmost-leaf append when inserting monotonically increasing keys (ZERO root/internal traversal!).
    /// - If `key` already exists, invokes `check_old(existing_bytes)?` BEFORE mutating the page and returns its result.
    ///   If the leaf must be split, `check_old` is called a second time, whose result counts.
    /// - If `key` is new, inserts in a SINGLE leaf lookup and returns `Ok(None)` with ZERO extra `get()` traversal!
    pub fn upsert_checked<T, F>(
        &self,
        key: &[u8],
        value: &[u8],
        lsn: Lsn,
        mut check_old: F,
    ) -> Result<Option<T>>
    where
        F: FnMut(&[u8]) -> Result<T>,
    {
        if key.len() > 2048 {
            return Err(key_too_long(key));
        }

        if self.try_append_rightmost(key, value, lsn)? {
            return Ok(None);
        }

        let prepared = self.prepare_leaf_value(value, lsn)?;
        let (stored_value, val_kind) = prepared.as_parts();

        // Fast-path B: Single-traversal optimistic root->leaf lookup + in-place check & upsert
        {
            let _tree_guard = self.tree_latch.read().unwrap();
            let mut page_id = self.root_page_id.load(AtomicOrdering::Acquire);
            loop {
                let page = self.pool.fetch_page_read(page_id)?;
                match page.page_type() {
                    Some(PageType::BTreeLeaf) => {
                        drop(page);
                        let mut leaf = self.pool.fetch_page_write(page_id)?;
                        let old = match leaf_search(&leaf, key) {
                            Ok(idx) => {
                                let (old_kind, raw_val) = leaf_entry_val(&leaf, idx);
                                Some(match old_kind {
                                    LeafValKind::Inline => check_old(raw_val)?,
                                    LeafValKind::InlineCompressed => {
                                        check_old(&lz_decompress(raw_val)?)?
                                    }
                                    LeafValKind::Overflow => {
                                        let (total_len, first_pid) = decode_overflow_ptr(raw_val);
                                        check_old(&read_overflow_chain(
                                            &self.pool, first_pid, total_len,
                                        )?)?
                                    }
                                })
                            }
                            Err(_) => None,
                        };
                        let (inserted, replaced_ovf) =
                            leaf_try_insert(&mut leaf, key, stored_value, val_kind, true)?;
                        if inserted {
                            if lsn > leaf.lsn() {
                                leaf.set_lsn(lsn);
                            }
                            if leaf.next_page_id() == INVALID_PAGE_ID {
                                self.rightmost_leaf_hint
                                    .store(pack_hint(page_id, u32::MAX), AtomicOrdering::Relaxed);
                            }
                            drop(leaf);
                            if let Some(old_pid) = replaced_ovf {
                                let _ = free_overflow_chain(&self.pool, old_pid);
                            }
                            return Ok(old);
                        }
                        break; // Leaf needs split -> slow path below
                    }
                    Some(PageType::BTreeInternal) => {
                        page_id = internal_find_child(&page, key);
                    }
                    other => {
                        return Err(DovetailError::Corruption(format!(
                            "Unexpected page type {:?} in B+Tree page {}",
                            other, page_id
                        )));
                    }
                }
            }
        }

        // Slow path: exclusive tree lock for leaf split
        let _tree_guard = self.lock_structure();
        let old = match self.get_under_lock(key)? {
            Some(old_bytes) => Some(check_old(&old_bytes)?),
            None => None,
        };
        let target_rightmost =
            self.insert_stored_under_write_lock(key, stored_value, val_kind, lsn, true)?;
        if let Some(rm_pid) = target_rightmost {
            self.rightmost_leaf_hint
                .store(pack_hint(rm_pid, u32::MAX), AtomicOrdering::Relaxed);
        }
        Ok(old)
    }

    fn get_under_lock(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let mut page_id = self.root_page_id.load(AtomicOrdering::Acquire);
        loop {
            let page = self.pool.fetch_page_read(page_id)?;
            match page.page_type() {
                Some(PageType::BTreeLeaf) => {
                    return match leaf_search(&page, key) {
                        Ok(idx) => {
                            let (kind, raw_val) = leaf_entry_val(&page, idx);
                            match kind {
                                LeafValKind::Inline => Ok(Some(raw_val.to_vec())),
                                LeafValKind::InlineCompressed => Ok(Some(lz_decompress(raw_val)?)),
                                LeafValKind::Overflow => {
                                    let (total_len, first_pid) = decode_overflow_ptr(raw_val);
                                    drop(page);
                                    Ok(Some(read_overflow_chain(&self.pool, first_pid, total_len)?))
                                }
                            }
                        }
                        Err(_) => Ok(None),
                    };
                }
                Some(PageType::BTreeInternal) => {
                    page_id = internal_find_child(&page, key);
                }
                other => {
                    return Err(DovetailError::Corruption(format!(
                        "Unexpected page type {:?} in B+Tree page {}",
                        other, page_id
                    )));
                }
            }
        }
    }

    /// Inserts or upserts `(key, value)` into the B+Tree, automatically spilling values > 4KB
    /// into chained `PageType::Overflow` pages and freeing any replaced overflow chain.
    pub fn insert(&self, key: &[u8], value: &[u8], lsn: Lsn, upsert: bool) -> Result<()> {
        if key.len() > 2048 {
            return Err(key_too_long(key));
        }

        let prepared = self.prepare_leaf_value(value, lsn)?;
        let (stored_value, val_kind) = prepared.as_parts();

        // Optimistic fast path: shared tree lock + per-leaf write latch (parallel across distinct leaves!)
        {
            let _tree_guard = self.tree_latch.read().unwrap();
            let mut page_id = self.root_page_id.load(AtomicOrdering::Acquire);
            loop {
                let page = self.pool.fetch_page_read(page_id)?;
                match page.page_type() {
                    Some(PageType::BTreeLeaf) => {
                        drop(page);
                        let mut leaf = self.pool.fetch_page_write(page_id)?;
                        let (inserted, replaced_ovf) =
                            leaf_try_insert(&mut leaf, key, stored_value, val_kind, upsert)?;
                        if inserted {
                            if lsn > leaf.lsn() {
                                leaf.set_lsn(lsn);
                            }
                            drop(leaf);
                            if let Some(old_pid) = replaced_ovf {
                                let _ = free_overflow_chain(&self.pool, old_pid);
                            }
                            return Ok(());
                        }
                        // Leaf needs split -> drop shared lock and enter split path below.
                        break;
                    }
                    Some(PageType::BTreeInternal) => {
                        page_id = internal_find_child(&page, key);
                    }
                    other => {
                        return Err(DovetailError::Corruption(format!(
                            "Unexpected page type {:?} in B+Tree page {}",
                            other, page_id
                        )));
                    }
                }
            }
        }

        // Slow path: exclusive tree lock to perform split(s) safely up the ancestor stack.
        let _tree_guard = self.lock_structure();
        if let Some(rm_pid) =
            self.insert_stored_under_write_lock(key, stored_value, val_kind, lsn, upsert)?
        {
            self.rightmost_leaf_hint
                .store(pack_hint(rm_pid, u32::MAX), AtomicOrdering::Relaxed);
        }
        Ok(())
    }

    /// High-throughput batch insert with cached rightmost-leaf fast path + inline LZ & overflow support.
    pub fn insert_batch<'a, I>(&self, items: I, lsn: Lsn, upsert: bool) -> Result<()>
    where
        I: IntoIterator<Item = (&'a [u8], &'a [u8])>,
    {
        let _tree_guard = self.lock_structure();
        // The rightmost leaf, if it received the previous key: larger keys belong there too. It stays
        // latched as long as they fit.
        let mut rightmost: Option<PageWriteGuard<'_>> = None;
        let mut rightmost_id: Option<PageId> = None;
        let mut previous_key: &[u8] = &[];

        for (key, value) in items {
            // Most keys come behind all others.
            if let Some(leaf) = &mut rightmost {
                if leaf_append(leaf, key, value) {
                    if lsn > leaf.lsn() {
                        leaf.set_lsn(lsn);
                    }
                    previous_key = key;
                    continue;
                }
            }
            if key.len() > 2048 {
                return Err(key_too_long(key));
            }

            if value.len() >= INLINE_COMPRESS_THRESHOLD {
                // May need new pages for the value.
                rightmost = None;
            }
            let prepared = self.prepare_leaf_value(value, lsn)?;
            let (stored_value, val_kind) = prepared.as_parts();

            if key <= previous_key {
                rightmost_id = None;
            }
            if let Some(leaf_id) = rightmost_id {
                let leaf = match &mut rightmost {
                    Some(leaf) => leaf,
                    None => rightmost.insert(self.pool.fetch_page_write(leaf_id)?),
                };
                let (ok, replaced_ovf) = leaf_try_insert(leaf, key, stored_value, val_kind, upsert)?;
                if ok {
                    if lsn > leaf.lsn() {
                        leaf.set_lsn(lsn);
                    }
                    if let Some(old_pid) = replaced_ovf {
                        rightmost = None;
                        let _ = free_overflow_chain(&self.pool, old_pid);
                    }
                    previous_key = key;
                    continue;
                }
            }

            rightmost = None;
            rightmost_id =
                self.insert_stored_under_write_lock(key, stored_value, val_kind, lsn, upsert)?;
            previous_key = key;
        }
        Ok(())
    }

    /// Internal helper: inserts while `tree_latch.write()` is already held.
    /// Returns the leaf that received `key` if it is the rightmost leaf of the tree.
    fn insert_stored_under_write_lock(
        &self,
        key: &[u8],
        stored_value: &[u8],
        val_kind: LeafValKind,
        lsn: Lsn,
        upsert: bool,
    ) -> Result<Option<PageId>> {
        let mut path: Vec<PageId> = Vec::with_capacity(6);
        let mut page_id = self.root_page_id.load(AtomicOrdering::Acquire);
        loop {
            path.push(page_id);
            let page = self.pool.fetch_page_read(page_id)?;
            match page.page_type() {
                Some(PageType::BTreeLeaf) => break,
                Some(PageType::BTreeInternal) => {
                    page_id = internal_find_child(&page, key);
                }
                other => {
                    return Err(DovetailError::Corruption(format!(
                        "Unexpected page type {:?} in B+Tree page {}",
                        other, page_id
                    )));
                }
            }
        }

        let leaf_id = path.pop().unwrap();
        let mut leaf = self.pool.fetch_page_write(leaf_id)?;
        let (ok, replaced_ovf) =
            leaf_try_insert(&mut leaf, key, stored_value, val_kind, upsert)?;
        if ok {
            if lsn > leaf.lsn() {
                leaf.set_lsn(lsn);
            }
            let is_rightmost = leaf.next_page_id() == INVALID_PAGE_ID;
            drop(leaf);
            if let Some(old_pid) = replaced_ovf {
                let _ = free_overflow_chain(&self.pool, old_pid);
            }
            return Ok(if is_rightmost { Some(leaf_id) } else { None });
        }

        let old_next = leaf.next_page_id();
        let (right_id, mut right_leaf) = self.pool.new_page(PageType::BTreeLeaf)?;
        // Then the leaf is only split, and there is room at the next try.
        let is_only_split = is_within_key17(&leaf, key);
        let (mut promoted_key, split_replaced_ovf) = if is_only_split {
            (leaf_split_key17(&mut leaf, &mut right_leaf, None), None)
        } else {
            leaf_split_and_insert(&mut leaf, &mut right_leaf, key, stored_value, val_kind, upsert)?
        };
        shorten_separator(&mut promoted_key, &leaf);
        if lsn > leaf.lsn() {
            leaf.set_lsn(lsn);
        }
        if lsn > right_leaf.lsn() {
            right_leaf.set_lsn(lsn);
        }
        // Callers continue appending after `key` in the returned leaf, so it must be the leaf that
        // actually received `key`: only the right half when `key` is not below the separator.
        let key_in_rightmost =
            right_leaf.next_page_id() == INVALID_PAGE_ID && key >= promoted_key.as_slice();
        drop(leaf);
        drop(right_leaf);

        if let Some(old_pid) = split_replaced_ovf {
            let _ = free_overflow_chain(&self.pool, old_pid);
        }

        if old_next != INVALID_PAGE_ID {
            let mut next_page = self.pool.fetch_page_write(old_next)?;
            next_page.set_prev_page_id(right_id);
        }

        self.add_to_parents(path, promoted_key, right_id, lsn)?;
        if is_only_split {
            return self.insert_stored_under_write_lock(key, stored_value, val_kind, lsn, upsert);
        }
        Ok(if key_in_rightmost { Some(right_id) } else { None })
    }

    /// Adds a new page to the inner pages on `path`, which are split if they are full.
    fn add_to_parents(&self, mut path: Vec<PageId>, mut promoted_key: Vec<u8>, mut new_right_child: PageId, lsn: Lsn) -> Result<()> {
        while let Some(parent_id) = path.pop() {
            let mut parent = self.pool.fetch_page_write(parent_id)?;
            if internal_try_insert(&mut parent, &promoted_key, new_right_child) {
                if lsn > parent.lsn() {
                    parent.set_lsn(lsn);
                }
                return Ok(());
            }

            let (new_internal_id, mut right_internal) =
                self.pool.new_page(PageType::BTreeInternal)?;
            promoted_key = internal_split_and_insert(
                &mut parent,
                &mut right_internal,
                &promoted_key,
                new_right_child,
            )?;
            if lsn > parent.lsn() {
                parent.set_lsn(lsn);
            }
            if lsn > right_internal.lsn() {
                right_internal.set_lsn(lsn);
            }
            new_right_child = new_internal_id;
        }

        let old_root = self.root_page_id.load(AtomicOrdering::Acquire);
        let (new_root_id, mut new_root) = self.pool.new_page(PageType::BTreeInternal)?;
        internal_init(&mut new_root, new_root_id, old_root);
        let ok = internal_try_insert(&mut new_root, &promoted_key, new_right_child);
        debug_assert!(ok);
        new_root.set_lsn(lsn);
        drop(new_root);

        self.root_page_id.store(new_root_id, AtomicOrdering::Release);
        Ok(())
    }

    /// Deletes a key from the B+Tree and frees any associated Overflow page chain.
    pub fn delete(&self, key: &[u8], lsn: Lsn) -> Result<bool> {
        let _tree_guard = self.tree_latch.read().unwrap();
        let mut page_id = self.root_page_id.load(AtomicOrdering::Acquire);
        loop {
            let page = self.pool.fetch_page_read(page_id)?;
            match page.page_type() {
                Some(PageType::BTreeLeaf) => {
                    drop(page);
                    let mut leaf = self.pool.fetch_page_write(page_id)?;
                    let (deleted, freed_ovf) = leaf_delete(&mut leaf, key);
                    if deleted && lsn > leaf.lsn() {
                        leaf.set_lsn(lsn);
                    }
                    drop(leaf);
                    if let Some(ovf_pid) = freed_ovf {
                        let _ = free_overflow_chain(&self.pool, ovf_pid);
                    }
                    return Ok(deleted);
                }
                Some(PageType::BTreeInternal) => {
                    page_id = internal_find_child(&page, key);
                }
                other => {
                    return Err(DovetailError::Corruption(format!(
                        "Unexpected page type {:?} in B+Tree page {}",
                        other, page_id
                    )));
                }
            }
        }
    }

    /// Deletes a batch of keys, fastest in their order, with leaf-latch locality caching (e.g. transaction `ROLLBACK`!).
    /// Consecutive keys on the same leaf page are deleted under a SINGLE leaf latch without re-traversing
    /// the B+Tree root/internal pages.
    pub fn delete_batch<K: AsRef<[u8]>>(&self, keys: &[K], lsn: Lsn) -> Result<usize> {
        if keys.is_empty() {
            return Ok(0);
        }
        let _tree_guard = self.tree_latch.read().unwrap();
        let mut deleted_cnt = 0usize;
        let mut freed_ovfs: Vec<PageId> = Vec::new();
        let mut cached_leaf: Option<(PageId, crate::buffer_pool::PageWriteGuard<'_>)> = None;

        for k in keys {
            let k = k.as_ref();
            // Fast path: check if key is already on our currently latched leaf page!
            if let Some((_, ref mut leaf)) = cached_leaf {
                let (del, ovf) = leaf_delete(leaf, k);
                if del {
                    if lsn > leaf.lsn() {
                        leaf.set_lsn(lsn);
                    }
                    if let Some(pid) = ovf {
                        freed_ovfs.push(pid);
                    }
                    deleted_cnt += 1;
                    continue;
                }
                // Check if key could still belong to this leaf (if not, drop latch and locate target leaf)
                let cnt = leaf.slot_count() as usize;
                let in_leaf_bounds = cnt > 0
                    && k >= leaf_entry_key(leaf, 0).as_slice()
                    && k <= leaf_entry_key(leaf, cnt - 1).as_slice();
                if in_leaf_bounds {
                    continue; // Key genuinely doesn't exist in tree
                }
            }
            drop(cached_leaf.take());

            let mut page_id = self.root_page_id.load(AtomicOrdering::Acquire);
            loop {
                let page = self.pool.fetch_page_read(page_id)?;
                match page.page_type() {
                    Some(PageType::BTreeLeaf) => {
                        drop(page);
                        let mut leaf = self.pool.fetch_page_write(page_id)?;
                        let (del, ovf) = leaf_delete(&mut leaf, k);
                        if del {
                            if lsn > leaf.lsn() {
                                leaf.set_lsn(lsn);
                            }
                            if let Some(pid) = ovf {
                                freed_ovfs.push(pid);
                            }
                            deleted_cnt += 1;
                        }
                        cached_leaf = Some((page_id, leaf));
                        break;
                    }
                    Some(PageType::BTreeInternal) => {
                        page_id = internal_find_child(&page, k);
                    }
                    other => {
                        return Err(DovetailError::Corruption(format!(
                            "Unexpected page type {:?} in B+Tree page {}",
                            other, page_id
                        )));
                    }
                }
            }
        }
        drop(cached_leaf);
        for ovf_pid in freed_ovfs {
            let _ = free_overflow_chain(&self.pool, ovf_pid);
        }
        Ok(deleted_cnt)
    }

    /// Reclaims fragmented space inside leaves and unlinks completely empty leaf pages back to the
    /// pager's on-disk free list (`VACUUM`), shrinking B+Tree height when appropriate.
    /// Returns the number of reclaimed pages.
    pub fn vacuum_empty_leaves(&self) -> Result<usize> {
        let _tree_guard = self.lock_structure();
        self.rightmost_leaf_hint
            .store(0, AtomicOrdering::Relaxed);
        let root_id = self.root_page_id.load(AtomicOrdering::Acquire);

        // Collect all live (key, stored_val, is_ovf) and all currently allocated tree pages.
        // If there are empty leaves, compact non-empty leaves in-place and free empty ones!
        let mut old_pages = Vec::new();
        let mut empty_leaf_count = 0usize;
        self.collect_tree_pages(root_id, &mut old_pages, &mut empty_leaf_count)?;
        if empty_leaf_count == 0 {
            // Still compact fragmented live leaves in-place
            for &pid in &old_pages {
                let mut page = self.pool.fetch_page_write(pid)?;
                if page.page_type() == Some(PageType::BTreeLeaf) && page.slot_count() > 0 {
                    leaf_compact(&mut page);
                }
            }
            return Ok(0);
        }

        // Rebuild a densely packed B+Tree preserving existing inline-LZ & overflow pointers (ZERO re-copy!)
        let mut entries: Vec<(Vec<u8>, Vec<u8>, LeafValKind)> = Vec::new();
        let mut leaf_pid = root_id;
        loop {
            let page = self.pool.fetch_page_read(leaf_pid)?;
            match page.page_type() {
                Some(PageType::BTreeLeaf) => break,
                Some(PageType::BTreeInternal) => leaf_pid = internal_leftmost(&page),
                _ => return Ok(0),
            }
        }
        while leaf_pid != INVALID_PAGE_ID {
            let page = self.pool.fetch_page_read(leaf_pid)?;
            let cnt = page.slot_count() as usize;
            for idx in 0..cnt {
                let k = leaf_entry_key(&page, idx).as_slice().to_vec();
                let (vkind, raw) = leaf_entry_val(&page, idx);
                entries.push((k, raw.to_vec(), vkind));
            }
            leaf_pid = page.next_page_id();
        }

        // Allocate fresh root leaf and bulk-load densely via rightmost-append!
        let new_root = {
            let (id, _g) = self.pool.new_page(PageType::BTreeLeaf)?;
            id
        };
        let old_page_count = old_pages.len();
        self.root_page_id.store(new_root, AtomicOrdering::Release);

        for (k, stored_val, vkind) in &entries {
            let _ = self.insert_stored_under_write_lock(k, stored_val, *vkind, 0, true)?;
        }

        // The last checkpoint on disk still references these pages, so they may only be reused after
        // the next one.
        for pid in old_pages {
            self.pool.defer_free_page(pid);
        }

        let mut new_pages = Vec::new();
        let mut _dummy = 0;
        let final_root = self.root_page_id.load(AtomicOrdering::Acquire);
        self.collect_tree_pages(final_root, &mut new_pages, &mut _dummy)?;
        Ok(old_page_count.saturating_sub(new_pages.len()))
    }

    /// Serializes callers that read a value, change it and write it back, for example a list shared by
    /// many rows. Single operations do not need it and are not blocked by it.
    pub fn lock_for_update(&self) -> std::sync::MutexGuard<'_, ()> {
        self.update_lock.lock().unwrap()
    }

    /// About how many entries there are, from one path to a page in the middle.
    pub fn estimated_len(&self) -> Result<u64> {
        let _tree_guard = self.tree_latch.read().unwrap();
        let mut page_id = self.root_page_id.load(AtomicOrdering::Acquire);
        let mut pages = 1;
        loop {
            let page = self.pool.fetch_page_read(page_id)?;
            let count = page.slot_count() as usize;
            if page.page_type() != Some(PageType::BTreeInternal) {
                return Ok(pages * count as u64);
            }
            pages *= count as u64 + 1;
            page_id = match count / 2 {
                0 => internal_leftmost(&page),
                n => internal_child(&page, Slot::read(&page, INTERNAL_SLOTS_START, n - 1)),
            };
        }
    }

    /// Returns every page of this tree, including overflow chains.
    pub fn all_pages(&self) -> Result<Vec<PageId>> {
        let _tree_guard = self.tree_latch.read().unwrap();
        let mut pages = Vec::new();
        self.collect_tree_pages(self.root_page_id.load(AtomicOrdering::Acquire), &mut pages, &mut 0)?;
        let mut overflow = Vec::new();
        for &pid in &pages {
            let page = self.pool.fetch_page_read(pid)?;
            if page.page_type() != Some(PageType::BTreeLeaf) {
                continue;
            }
            for idx in 0..page.slot_count() as usize {
                if let (LeafValKind::Overflow, raw) = leaf_entry_val(&page, idx) {
                    overflow.push(decode_overflow_ptr(raw).1);
                }
            }
        }
        for mut pid in overflow {
            while pid != INVALID_PAGE_ID {
                pages.push(pid);
                pid = self.pool.fetch_page_read(pid)?.next_page_id();
            }
        }
        Ok(pages)
    }

    fn collect_tree_pages(
        &self,
        page_id: PageId,
        out_pages: &mut Vec<PageId>,
        empty_leaves: &mut usize,
    ) -> Result<()> {
        out_pages.push(page_id);
        let children: Vec<PageId> = {
            let page = self.pool.fetch_page_read(page_id)?;
            match page.page_type() {
                Some(PageType::BTreeLeaf) => {
                    if page.slot_count() == 0 {
                        *empty_leaves += 1;
                    }
                    Vec::new()
                }
                Some(PageType::BTreeInternal) => {
                    let count = page.slot_count() as usize;
                    let mut c = Vec::with_capacity(count + 1);
                    c.push(internal_leftmost(&page));
                    for i in 0..count {
                        let slot = Slot::read(&page, INTERNAL_SLOTS_START, i);
                        c.push(internal_child(&page, slot));
                    }
                    c
                }
                _ => Vec::new(),
            }
        };
        for child in children {
            self.collect_tree_pages(child, out_pages, empty_leaves)?;
        }
        Ok(())
    }

    /// Fast forward range scan following leaf `next_page_id` sibling pointers directly.
    /// Transparently reassembles any Overflow values while staying zero-copy for inline rows.
    pub fn scan_range<F>(
        &self,
        start_key: Option<&[u8]>,
        end_key_exclusive: Option<&[u8]>,
        mut visitor: F,
    ) -> Result<()>
    where
        F: FnMut(&[u8], &[u8]) -> bool,
    {
        // A split waits for the tree latch, and everyone else waits for the split. A long scan therefore
        // releases the latch from time to time.
        const LEAVES_PER_LATCH: usize = 32;
        let mut tree_guard = self.tree_latch.read().unwrap();
        let mut page_id = self.find_leaf(start_key)?;
        let mut leaves = 0;
        let mut last_key: Vec<u8> = Vec::new();

        let mut is_first_leaf = true;
        let mut resume = false;
        while page_id != INVALID_PAGE_ID {
            let page = self.pool.fetch_page_read(page_id)?;
            let count = page.slot_count() as usize;
            let start_idx = if is_first_leaf {
                is_first_leaf = false;
                match start_key {
                    Some(k) => match leaf_search(&page, k) {
                        Ok(i) | Err(i) => i,
                    },
                    None => 0,
                }
            } else if resume {
                resume = false;
                match leaf_search(&page, &last_key) {
                    Ok(i) => i + 1,
                    Err(i) => i,
                }
            } else {
                0
            };

            for idx in start_idx..count {
                let kref = leaf_entry_key(&page, idx);
                let k = kref.as_slice();
                if let Some(end_k) = end_key_exclusive {
                    if k >= end_k {
                        return Ok(());
                    }
                }
                let (vkind, raw_val) = leaf_entry_val(&page, idx);
                let keep_going = match vkind {
                    LeafValKind::Inline => visitor(k, raw_val),
                    LeafValKind::InlineCompressed => {
                        let decomp = lz_decompress(raw_val)?;
                        visitor(k, &decomp)
                    }
                    LeafValKind::Overflow => {
                        let (total_len, first_pid) = decode_overflow_ptr(raw_val);
                        let assembled = read_overflow_chain(&self.pool, first_pid, total_len)?;
                        visitor(k, &assembled)
                    }
                };
                if !keep_going {
                    return Ok(());
                }
            }
            page_id = page.next_page_id();
            leaves += 1;
            if leaves % LEAVES_PER_LATCH == 0 && count > 0 && page_id != INVALID_PAGE_ID {
                last_key.clear();
                last_key.extend_from_slice(leaf_entry_key(&page, count - 1).as_slice());
                drop(page);
                let structure = self.structure.load(AtomicOrdering::Relaxed);
                drop(tree_guard);
                tree_guard = self.tree_latch.read().unwrap();
                if self.structure.load(AtomicOrdering::Relaxed) != structure {
                    // The pages may have moved: go on after the last key.
                    page_id = self.find_leaf(Some(&last_key))?;
                    resume = true;
                }
            }
        }
        drop(tree_guard);
        Ok(())
    }

    /// Some keys in a range, in order, that lie about the same number of pages apart. There are few if
    /// the range has few pages.
    pub fn split_points(&self, start: Option<&[u8]>, end: Option<&[u8]>) -> Result<Vec<Vec<u8>>> {
        const ENOUGH: usize = 256;
        let _tree_guard = self.tree_latch.read().unwrap();
        let mut level = vec![self.root_page_id.load(AtomicOrdering::Acquire)];
        let mut found = vec![];
        loop {
            let mut below = vec![];
            for page_id in &level {
                let page = self.pool.fetch_page_read(*page_id)?;
                if page.page_type() != Some(PageType::BTreeInternal) {
                    return Ok(found);
                }
                if below.is_empty() {
                    found.clear();
                }
                let mut child = internal_leftmost(&page);
                for idx in 0..page.slot_count() as usize {
                    let slot = Slot::read(&page, INTERNAL_SLOTS_START, idx);
                    let key = internal_key(&page, slot);
                    // The child in front of this key holds only smaller ones.
                    if start.is_none_or(|start| key > start) {
                        below.push(child);
                        if end.is_some_and(|end| key >= end) {
                            child = INVALID_PAGE_ID;
                            break;
                        }
                        found.push(key.to_vec());
                    }
                    child = internal_child(&page, slot);
                }
                if child != INVALID_PAGE_ID {
                    below.push(child);
                }
            }
            if found.len() >= ENOUGH {
                return Ok(found);
            }
            level = below;
        }
    }

    /// The caller holds `tree_latch`.
    fn find_leaf(&self, key: Option<&[u8]>) -> Result<PageId> {
        let mut page_id = self.root_page_id.load(AtomicOrdering::Acquire);
        loop {
            let page = self.pool.fetch_page_read(page_id)?;
            match page.page_type() {
                Some(PageType::BTreeLeaf) => return Ok(page_id),
                Some(PageType::BTreeInternal) => {
                    page_id = match key {
                        Some(k) => internal_find_child(&page, k),
                        None => internal_leftmost(&page),
                    };
                }
                other => {
                    return Err(DovetailError::Corruption(format!(
                        "Unexpected page type {:?} in B+Tree page {}",
                        other, page_id
                    )));
                }
            }
        }
    }

    /// Calls `visitor` for the entries below `end`, from the highest key down, on up to `max_leaves` pages.
    /// Returns where the next call must end, or `None` after the first entry of the tree.
    pub fn scan_chunk_back<F>(
        &self,
        end_exclusive: Option<&[u8]>,
        max_leaves: usize,
        mut visitor: F,
    ) -> Result<Option<Vec<u8>>>
    where
        F: FnMut(&[u8], &[u8]) -> bool,
    {
        let _tree_guard = self.tree_latch.read().unwrap();
        let mut page_id = match end_exclusive {
            Some(_) => self.find_leaf(end_exclusive)?,
            None => self.find_last_leaf()?,
        };
        let mut last: Option<Vec<u8>> = None;
        let mut leaves = 0;
        while page_id != INVALID_PAGE_ID {
            let page = self.pool.fetch_page_read(page_id)?;
            let count = match end_exclusive {
                Some(end) if leaves == 0 => match leaf_search(&page, end) {
                    Ok(i) | Err(i) => i,
                },
                _ => page.slot_count() as usize,
            };
            for idx in (0..count).rev() {
                let kref = leaf_entry_key(&page, idx);
                let k = kref.as_slice();
                let (vkind, raw_val) = leaf_entry_val(&page, idx);
                let keep_going = match vkind {
                    LeafValKind::Inline => visitor(k, raw_val),
                    LeafValKind::InlineCompressed => visitor(k, &lz_decompress(raw_val)?),
                    LeafValKind::Overflow => {
                        let (total_len, first_pid) = decode_overflow_ptr(raw_val);
                        visitor(k, &read_overflow_chain(&self.pool, first_pid, total_len)?)
                    }
                };
                if !keep_going {
                    return Ok(Some(k.to_vec()));
                }
                if idx == 0 {
                    last = Some(k.to_vec());
                }
            }
            page_id = page.prev_page_id();
            leaves += 1;
            // Empty pages do not say where to go on.
            if leaves >= max_leaves && last.is_some() && page_id != INVALID_PAGE_ID {
                return Ok(last);
            }
        }
        Ok(None)
    }

    /// The caller holds `tree_latch`.
    fn find_last_leaf(&self) -> Result<PageId> {
        let mut page_id = self.root_page_id.load(AtomicOrdering::Acquire);
        loop {
            let page = self.pool.fetch_page_read(page_id)?;
            match page.page_type() {
                Some(PageType::BTreeLeaf) => return Ok(page_id),
                Some(PageType::BTreeInternal) => {
                    page_id = match page.slot_count() as usize {
                        0 => internal_leftmost(&page),
                        n => internal_child(&page, Slot::read(&page, INTERNAL_SLOTS_START, n - 1)),
                    };
                }
                other => {
                    return Err(DovetailError::Corruption(format!(
                        "Unexpected page type {:?} in B+Tree page {}",
                        other, page_id
                    )));
                }
            }
        }
    }

    /// Resumable, latch-free-between-chunks leaf scanner for streaming large result sets
    /// in bounded memory (~1-4 leaf pages per call, O(1) sibling advancement, split-safe).
    pub fn scan_next_chunk<F>(
        &self,
        cursor: &mut BTreeScanCursor,
        max_leaves: usize,
        mut visitor: F,
    ) -> Result<()>
    where
        F: FnMut(&[u8], &[u8]) -> bool,
    {
        if cursor.done {
            return Ok(());
        }
        let _tree_guard = self.tree_latch.read().unwrap();
        let leaves_budget = max_leaves.max(1);

        // 1. Locate starting leaf (O(1) hint when sibling link is unchanged; seek fallback on split or start_key).
        let mut page_id = INVALID_PAGE_ID;
        if cursor.next_page_hint != INVALID_PAGE_ID {
            let candidate = self.pool.fetch_page_read(cursor.next_page_hint)?;
            if candidate.page_type() == Some(PageType::BTreeLeaf)
                && candidate.prev_page_id() == cursor.prev_page_id
            {
                page_id = cursor.next_page_hint;
            }
        }
        if page_id == INVALID_PAGE_ID {
            let seek_target = cursor
                .last_key
                .as_deref()
                .or(cursor.start_key.as_deref());
            let mut pid = self.root_page_id.load(AtomicOrdering::Acquire);
            loop {
                let page = self.pool.fetch_page_read(pid)?;
                match page.page_type() {
                    Some(PageType::BTreeLeaf) => {
                        page_id = pid;
                        break;
                    }
                    Some(PageType::BTreeInternal) => {
                        pid = match seek_target {
                            Some(k) => internal_find_child(&page, k),
                            None => internal_leftmost(&page),
                        };
                    }
                    other => {
                        return Err(DovetailError::Corruption(format!(
                            "Unexpected page type {:?} in B+Tree page {}",
                            other, pid
                        )));
                    }
                }
            }
        }

        // 2. Scan up to `leaves_budget` leaf pages without buffering the whole table.
        let mut leaves_read = 0usize;
        while page_id != INVALID_PAGE_ID && leaves_read < leaves_budget {
            let page = self.pool.fetch_page_read(page_id)?;
            let count = page.slot_count() as usize;
            // The keys of a page are sorted, so the ends of the range are looked up once for all of them.
            let start_idx = match (cursor.last_key.as_deref(), cursor.start_key.as_deref()) {
                (Some(last), _) => match leaf_search(&page, last) {
                    Ok(i) => i + 1,
                    Err(i) => i,
                },
                (None, Some(start)) => match leaf_search(&page, start) {
                    Ok(i) | Err(i) => i,
                },
                (None, None) => 0,
            };
            let end_idx = match cursor.end_key.as_deref() {
                Some(end) => match leaf_search(&page, end) {
                    Ok(i) | Err(i) => i,
                },
                None => count,
            };

            let mut stopped_early = false;
            let prefix = is_key8_leaf(&page).then(|| leaf_key8_prefix(&page));
            for idx in start_idx..end_idx {
                let (kref, (vkind, raw_val)) = match prefix {
                    Some(hi) => {
                        let slot = Slot::read(&page, LEAF_KEY8_SLOTS_START, idx);
                        let lo = slot.hint.to_be_bytes();
                        let off = slot.offset as usize;
                        let raw = &page.data[off..off + leaf_stored_val_len(slot.key_len)];
                        (LeafKeyRef::Key8([hi[0], hi[1], hi[2], hi[3], lo[0], lo[1], lo[2], lo[3]]), (leaf_val_kind(slot.key_len), raw))
                    }
                    None => (leaf_entry_key(&page, idx), leaf_entry_val(&page, idx)),
                };
                let k = kref.as_slice();
                let keep_going = match vkind {
                    LeafValKind::Inline => visitor(k, raw_val),
                    LeafValKind::InlineCompressed => {
                        let decomp = lz_decompress(raw_val)?;
                        visitor(k, &decomp)
                    }
                    LeafValKind::Overflow => {
                        let (total_len, first_pid) = decode_overflow_ptr(raw_val);
                        let assembled = read_overflow_chain(&self.pool, first_pid, total_len)?;
                        visitor(k, &assembled)
                    }
                };
                if !keep_going || idx + 1 == end_idx {
                    let last = cursor.last_key.get_or_insert_with(Vec::new);
                    last.clear();
                    last.extend_from_slice(k);
                }
                if !keep_going {
                    stopped_early = true;
                    break;
                }
            }
            // Whoever stops in the last page of the range still wants the rest of it.
            if end_idx < count && !stopped_early {
                cursor.done = true;
                return Ok(());
            }

            if stopped_early {
                // Next call will seek strictly after `cursor.last_key`.
                cursor.next_page_hint = INVALID_PAGE_ID;
                cursor.prev_page_id = INVALID_PAGE_ID;
                return Ok(());
            }

            let next_pid = page.next_page_id();
            cursor.prev_page_id = page_id;
            cursor.next_page_hint = next_pid;
            page_id = next_pid;
            leaves_read += 1;
        }

        if page_id == INVALID_PAGE_ID {
            cursor.done = true;
        }
        Ok(())
    }

    /// Verifies structural and cryptographic/CRC32C integrity of this B+Tree:
    /// - Page-level CRC32C + AEAD verification on disk (for clean pages) & page_id consistency
    /// - Cycle freedom across all internal & leaf nodes
    /// - Slot bounds & 4-byte key prefix hint consistency
    /// - Strict ascending key order within every node AND across separator bounds
    /// - Doubly-linked leaf sibling chain (`next_page_id` / `prev_page_id`) exact match
    /// - Overflow page chain verification when `check_overflows` is true
    /// Returns a list of human-readable corruption diagnostics (empty = healthy).
    pub fn verify_integrity(&self, label: &str, check_overflows: bool) -> Vec<String> {
        let mut ignored = std::collections::HashMap::new();
        self.verify_integrity_with_owned(label, check_overflows, &mut ignored)
    }

    /// Same as `verify_integrity`, additionally registering every visited B+Tree & overflow page into
    /// `global_owned` so the caller can detect cross-tree page collisions AND free-list intersections.
    pub fn verify_integrity_with_owned(
        &self,
        label: &str,
        check_overflows: bool,
        global_owned: &mut std::collections::HashMap<PageId, String>,
    ) -> Vec<String> {
        let _tree_guard = self.tree_latch.read().unwrap();
        let root_id = self.root_page_id.load(AtomicOrdering::Acquire);
        let mut errors = Vec::new();
        let mut visited = std::collections::HashSet::new();
        let mut leaves = Vec::new();
        let max_pages = self.pool.pager().meta_snapshot().page_count;

        self.verify_node(
            label,
            root_id,
            None,
            None,
            max_pages,
            check_overflows,
            &mut visited,
            &mut leaves,
            &mut errors,
        );

        for pid in &visited {
            if let Some(prev_owner) = global_owned.insert(*pid, label.to_owned()) {
                errors.push(format!(
                    "{}: page {} is ALSO owned by {} (multi-owner corruption)",
                    label, pid, prev_owner
                ));
            }
        }

        // Verify leaf doubly-linked sibling chain matches tree traversal order
        if !leaves.is_empty() && errors.is_empty() {
            let mut chain_pid = leaves[0];
            let mut prev_expected = INVALID_PAGE_ID;
            let mut idx = 0usize;
            let mut chain_seen = std::collections::HashSet::new();
            while chain_pid != INVALID_PAGE_ID {
                if !chain_seen.insert(chain_pid) {
                    errors.push(format!(
                        "{}: cycle detected in leaf sibling chain at page {}",
                        label, chain_pid
                    ));
                    break;
                }
                if idx >= leaves.len() || leaves[idx] != chain_pid {
                    errors.push(format!(
                        "{}: leaf sibling chain mismatch at position {} (got page {}, expected {:?})",
                        label,
                        idx,
                        chain_pid,
                        leaves.get(idx)
                    ));
                    break;
                }
                match self.pool.fetch_page_read(chain_pid) {
                    Ok(page) => {
                        if page.prev_page_id() != prev_expected {
                            errors.push(format!(
                                "{}: leaf page {} prev_page_id mismatch (stored {}, expected {})",
                                label,
                                chain_pid,
                                page.prev_page_id(),
                                prev_expected
                            ));
                        }
                        prev_expected = chain_pid;
                        chain_pid = page.next_page_id();
                    }
                    Err(e) => {
                        errors.push(format!(
                            "{}: failed reading leaf page {} in sibling chain: {}",
                            label, chain_pid, e
                        ));
                        break;
                    }
                }
                idx += 1;
            }
            if idx != leaves.len() && errors.is_empty() {
                errors.push(format!(
                    "{}: leaf sibling chain ended early after {} of {} leaves",
                    label,
                    idx,
                    leaves.len()
                ));
            }
        }

        errors
    }

    #[allow(clippy::too_many_arguments)]
    fn verify_node(
        &self,
        label: &str,
        pid: PageId,
        min_bound: Option<&[u8]>,
        max_bound: Option<&[u8]>,
        max_pages: u32,
        check_overflows: bool,
        visited: &mut std::collections::HashSet<PageId>,
        leaves: &mut Vec<PageId>,
        errors: &mut Vec<String>,
    ) {
        if pid == INVALID_PAGE_ID || pid >= max_pages {
            errors.push(format!(
                "{}: page id {} out of valid range (1..{})",
                label, pid, max_pages
            ));
            return;
        }
        if !visited.insert(pid) {
            errors.push(format!(
                "{}: duplicate reference or cycle at page {}",
                label, pid
            ));
            return;
        }
        if let Err(e) = self.pool.verify_page_on_disk_if_clean(pid) {
            errors.push(format!(
                "{}: page {} failed on-disk CRC32C/AEAD verification: {}",
                label, pid, e
            ));
            return;
        }
        let page = match self.pool.fetch_page_read(pid) {
            Ok(p) => p,
            Err(e) => {
                errors.push(format!("{}: failed to read page {}: {}", label, pid, e));
                return;
            }
        };
        if page.page_id() != pid {
            errors.push(format!(
                "{}: page {} header reports mismatched page_id {}",
                label,
                pid,
                page.page_id()
            ));
            return;
        }

        match page.page_type() {
            Some(PageType::BTreeLeaf) => {
                leaves.push(pid);
                let count = page.slot_count() as usize;
                let key17_mode = is_key17_leaf(&page);
                if key17_mode {
                    let data_end = LEAF_KEY17_DATA_START + count * LEAF_KEY17_ENTRY_SIZE;
                    if data_end > PAGE_SIZE {
                        errors.push(format!(
                            "{}: key17 leaf page {} has invalid slot_count {}",
                            label, pid, count
                        ));
                        return;
                    }
                    let mut prev_key: Option<[u8; 17]> = None;
                    for i in 0..count {
                        let kref = leaf_entry_key(&page, i);
                        let k = kref.as_slice();
                        if let Some(ref pk) = prev_key {
                            if k <= pk.as_slice() {
                                errors.push(format!(
                                    "{}: key17 leaf page {} slot {} keys out of strict ascending order",
                                    label, pid, i
                                ));
                            }
                        }
                        if let Some(lo) = min_bound {
                            if k < lo {
                                errors.push(format!(
                                    "{}: key17 leaf page {} slot {} key violates parent lower bound",
                                    label, pid, i
                                ));
                            }
                        }
                        if let Some(hi) = max_bound {
                            if k >= hi {
                                errors.push(format!(
                                    "{}: key17 leaf page {} slot {} key violates parent upper bound",
                                    label, pid, i
                                ));
                            }
                        }
                        let mut arr = [0u8; 17];
                        arr.copy_from_slice(k);
                        prev_key = Some(arr);
                    }
                    return;
                }
                let key8_mode = is_key8_leaf(&page);
                let slots_start = if key8_mode {
                    LEAF_KEY8_SLOTS_START
                } else {
                    LEAF_SLOTS_START
                };
                let dir_end = slots_start + count * SLOT_SIZE;
                if dir_end > PAGE_SIZE {
                    errors.push(format!(
                        "{}: leaf page {} has invalid slot_count {}",
                        label, pid, count
                    ));
                    return;
                }
                let mut prev_key: Option<Vec<u8>> = None;
                let mut overflow_checks: Vec<(PageId, usize)> = Vec::new();
                for i in 0..count {
                    let slot = Slot::read(&page, slots_start, i);
                    let off = slot.offset as usize;
                    let (raw_vlen, is_ovf) = if key8_mode {
                        let rv = slot.key_len;
                        let stored_len = leaf_stored_val_len(rv);
                        if off < dir_end || off + stored_len > PAGE_SIZE {
                            errors.push(format!(
                                "{}: key8 leaf page {} slot {} out-of-bounds offset={} len={}",
                                label, pid, i, off, stored_len
                            ));
                            return;
                        }
                        (rv, (rv & OVERFLOW_LEN_FLAG) != 0)
                    } else {
                        let klen = slot.key_len as usize;
                        if off < dir_end || off + 2 + klen > PAGE_SIZE {
                            errors.push(format!(
                                "{}: leaf page {} slot {} out-of-bounds offset={} key_len={}",
                                label, pid, i, off, klen
                            ));
                            return;
                        }
                        let rv = leaf_raw_val_len(&page, slot);
                        let stored_len = leaf_stored_val_len(rv);
                        if off + 2 + klen + stored_len > PAGE_SIZE {
                            errors.push(format!(
                                "{}: leaf page {} slot {} value exceeds page bounds",
                                label, pid, i
                            ));
                            return;
                        }
                        (rv, (rv & OVERFLOW_LEN_FLAG) != 0)
                    };
                    let _ = raw_vlen;
                    let kref = leaf_entry_key(&page, i);
                    let k = kref.as_slice();
                    if !key8_mode && slot.hint != key_hint(k) {
                        errors.push(format!(
                            "{}: leaf page {} slot {} key prefix hint mismatch",
                            label, pid, i
                        ));
                    }
                    if let Some(ref pk) = prev_key {
                        if k <= pk.as_slice() {
                            errors.push(format!(
                                "{}: leaf page {} slot {} keys out of strict ascending order",
                                label, pid, i
                            ));
                        }
                    }
                    if let Some(lo) = min_bound {
                        if k < lo {
                            errors.push(format!(
                                "{}: leaf page {} slot {} key violates parent lower bound",
                                label, pid, i
                            ));
                        }
                    }
                    if let Some(hi) = max_bound {
                        if k >= hi {
                            errors.push(format!(
                                "{}: leaf page {} slot {} key violates parent upper bound",
                                label, pid, i
                            ));
                        }
                    }
                    if check_overflows && is_ovf {
                        let (_, raw_ptr) = leaf_entry_val(&page, i);
                        let (total_len, first_ovf) = decode_overflow_ptr(raw_ptr);
                        overflow_checks.push((first_ovf, total_len));
                    }
                    prev_key = Some(k.to_vec());
                }
                drop(page);
                for (first_ovf, total_len) in overflow_checks {
                    if let Err(e) = self.verify_overflow_chain_integrity(
                        first_ovf,
                        total_len,
                        max_pages,
                        visited,
                    ) {
                        errors.push(format!(
                            "{}: leaf page {} broken overflow chain starting at page {}: {}",
                            label, pid, first_ovf, e
                        ));
                    }
                }
            }
            Some(PageType::BTreeInternal) => {
                let count = page.slot_count() as usize;
                let dir_end = INTERNAL_SLOTS_START + count * SLOT_SIZE;
                if dir_end > PAGE_SIZE {
                    errors.push(format!(
                        "{}: internal page {} has invalid slot_count {}",
                        label, pid, count
                    ));
                    return;
                }
                let leftmost = internal_leftmost(&page);
                let mut sep_keys: Vec<Vec<u8>> = Vec::with_capacity(count);
                let mut children: Vec<PageId> = Vec::with_capacity(count + 1);
                children.push(leftmost);
                for i in 0..count {
                    let slot = Slot::read(&page, INTERNAL_SLOTS_START, i);
                    let off = slot.offset as usize;
                    let klen = slot.key_len as usize;
                    if off < dir_end || off + 4 + klen > PAGE_SIZE {
                        errors.push(format!(
                            "{}: internal page {} slot {} out-of-bounds offset={} key_len={}",
                            label, pid, i, off, klen
                        ));
                        return;
                    }
                    let k = internal_key(&page, slot);
                    if slot.hint != key_hint(k) {
                        errors.push(format!(
                            "{}: internal page {} slot {} key prefix hint mismatch",
                            label, pid, i
                        ));
                    }
                    if let Some(prev) = sep_keys.last() {
                        if k <= prev.as_slice() {
                            errors.push(format!(
                                "{}: internal page {} separator keys not strictly ascending",
                                label, pid
                            ));
                        }
                    }
                    if let Some(lo) = min_bound {
                        if k < lo {
                            errors.push(format!(
                                "{}: internal page {} separator violates parent lower bound",
                                label, pid
                            ));
                        }
                    }
                    if let Some(hi) = max_bound {
                        if k >= hi {
                            errors.push(format!(
                                "{}: internal page {} separator violates parent upper bound",
                                label, pid
                            ));
                        }
                    }
                    sep_keys.push(k.to_vec());
                    children.push(internal_child(&page, slot));
                }
                drop(page);

                for (ci, &child_pid) in children.iter().enumerate() {
                    let child_lo = if ci == 0 {
                        min_bound
                    } else {
                        Some(sep_keys[ci - 1].as_slice())
                    };
                    let child_hi = if ci < sep_keys.len() {
                        Some(sep_keys[ci].as_slice())
                    } else {
                        max_bound
                    };
                    self.verify_node(
                        label,
                        child_pid,
                        child_lo,
                        child_hi,
                        max_pages,
                        check_overflows,
                        visited,
                        leaves,
                        errors,
                    );
                }
            }
            other => {
                errors.push(format!(
                    "{}: unexpected page type {:?} on page {}",
                    label, other, pid
                ));
            }
        }
    }

    fn verify_overflow_chain_integrity(
        &self,
        first_pid: PageId,
        expected_len: usize,
        max_pages: u32,
        visited: &mut std::collections::HashSet<PageId>,
    ) -> Result<()> {
        let mut cur = first_pid;
        let mut hops = 0usize;
        while cur != INVALID_PAGE_ID {
            if cur >= max_pages {
                return Err(DovetailError::Corruption(format!(
                    "overflow page {} out of range (page_count={})",
                    cur, max_pages
                )));
            }
            if !visited.insert(cur) {
                return Err(DovetailError::Corruption(format!(
                    "cycle or duplicate overflow page {}",
                    cur
                )));
            }
            self.pool.verify_page_on_disk_if_clean(cur)?;
            let page = self.pool.fetch_page_read(cur)?;
            if page.page_type() != Some(PageType::Overflow) {
                return Err(DovetailError::Corruption(format!(
                    "expected Overflow page type on page {}, found {:?}",
                    cur,
                    page.page_type()
                )));
            }
            cur = page.next_page_id();
            hops += 1;
            if hops > max_pages as usize {
                return Err(DovetailError::Corruption("overflow chain too long".into()));
            }
        }
        // Also verify full reassembly matches exact expected length
        let data = read_overflow_chain(&self.pool, first_pid, expected_len)?;
        if data.len() != expected_len {
            return Err(DovetailError::Corruption(format!(
                "overflow chain length mismatch: got {}, expected {}",
                data.len(),
                expected_len
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pager::Pager;
    use crate::row::{decode_i64_key, encode_i64_key};

    /// Long keys that differ early, late, or only in their length, added and deleted in any order.
    #[test]
    fn long_keys_have_short_separators() {
        let path = std::env::temp_dir().join(format!("dovetail_btree_separators_{}.dtdb", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let pool = Arc::new(BufferPool::new(Arc::new(Pager::open(&path).unwrap()), 4096));
        let mut random = 7u64;
        let mut next = || {
            random ^= random << 13;
            random ^= random >> 7;
            random ^= random << 17;
            random
        };
        for shape in 0..4 {
            for in_order in [true, false] {
                let make = |n: u64| -> Vec<u8> {
                    let digits = format!("{:016x}", n.wrapping_mul(0x9E37_79B9_7F4A_7C15));
                    match shape {
                        0 => digits.repeat(50).into_bytes(),
                        1 => ["the same ".repeat(80), digits].concat().into_bytes(),
                        2 => vec![b'x'; n as usize % 2000 + 1],
                        _ => [&digits.as_bytes()[..n as usize % 16 + 1], &[0xFF; 900][..n as usize % 900]].concat(),
                    }
                };
                let mut keys: Vec<Vec<u8>> = (0..3000).map(|_| make(next() % 100_000)).collect();
                if in_order {
                    keys.sort();
                }
                let tree = BTree::create(pool.clone()).unwrap();
                let mut expected = std::collections::BTreeMap::new();
                for (i, key) in keys.iter().enumerate() {
                    let value = format!("value {i}").into_bytes();
                    tree.insert(key, &value, 1, true).unwrap();
                    expected.insert(key.clone(), value);
                    if i % 5 == 4 {
                        let gone = &keys[next() as usize % i];
                        assert_eq!(tree.delete(gone, 1).unwrap(), expected.remove(gone).is_some());
                    }
                }
                assert_eq!(tree.verify_integrity("separators", true), Vec::<String>::new(), "{shape} {in_order}");
                for key in &keys {
                    assert_eq!(tree.get(key).unwrap(), expected.get(key).cloned(), "{shape} {in_order}");
                    for near in [&key[..key.len() - 1], &[&key[..], b"0"].concat()] {
                        assert_eq!(tree.get(near).unwrap(), expected.get(near).cloned(), "{shape} {in_order}");
                    }
                }
                for _ in 0..100 {
                    let (a, b) = (make(next() % 100_000), make(next() % 100_000));
                    let mut found = vec![];
                    tree.scan_range(Some(&a), Some(&b), |k, v| {
                        found.push((k.to_vec(), v.to_vec()));
                        true
                    })
                    .unwrap();
                    let wanted: Vec<_> = expected.iter().filter(|(k, _)| **k >= a && **k < b).map(|(k, v)| (k.clone(), v.clone())).collect();
                    assert!(found == wanted, "{shape} {in_order}");
                }
                if shape == 0 {
                    // Not one inner page for about every 16 leaves.
                    let is_inner = |id: &PageId| pool.fetch_page_read(*id).unwrap().page_type() == Some(PageType::BTreeInternal);
                    let (pages, inner) = (tree.all_pages().unwrap(), tree.all_pages().unwrap().iter().filter(|id| is_inner(id)).count());
                    assert!(pages.len() > 100 && inner == 1, "{inner} of {}", pages.len());
                }
            }
        }
        drop(pool);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn keys_are_found_with_gaps_and_without() {
        let path = std::env::temp_dir().join(format!("dovetail_btree_gaps_{}.dtdb", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let pool = Arc::new(BufferPool::new(Arc::new(Pager::open(&path).unwrap()), 4096));
        // Numbers without gaps, with even and uneven ones, over the ends of 32 bits, and a single one.
        let lists: [Vec<i64>; 5] = [
            (0..5000).collect(),
            (0..5000).map(|i| i * 1000).collect(),
            (0..1500).map(|i| i * i * i).collect(),
            (-3000..3000).map(|i| (1i64 << 32) + i).collect(),
            vec![7],
        ];
        for (i, numbers) in lists.iter().enumerate() {
            // Keys of 8 bytes, of 17, and others that differ only behind the first bytes.
            for shape in 0..3 {
                let make = |n: i64| match shape {
                    0 => encode_i64_key(n).to_vec(),
                    1 => [&[1][..], &encode_i64_key(n), &encode_i64_key(n / 3)].concat(),
                    _ => [&b"the same start of all "[..], &encode_i64_key(n), &b"end"[..(n % 4).unsigned_abs() as usize]].concat(),
                };
                let tree = BTree::create(pool.clone()).unwrap();
                for n in numbers {
                    tree.insert(&make(*n), b"", 1, true).unwrap();
                }
                let known: std::collections::HashSet<i64> = numbers.iter().copied().collect();
                for n in numbers {
                    for near in [n - 1, *n, n + 1] {
                        assert_eq!(tree.get(&make(near)).unwrap().is_some(), known.contains(&near), "list {i}, shape {shape}, {near}");
                    }
                }
                let mut count = 0;
                tree.scan_range(Some(&make(numbers[numbers.len() / 2])), None, |_, _| {
                    count += 1;
                    true
                })
                .unwrap();
                assert_eq!(count, numbers.len() - numbers.len() / 2, "list {i}, shape {shape}");
            }
        }
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn keys_are_compared_byte_by_byte() {
        for a in 0..40usize {
            for b in 0..40usize {
                for place in [0, 7, 8, 15, 23, 24, 31, 39] {
                    let (mut x, y) = (vec![5u8; a], vec![5u8; b]);
                    for byte in [0, 5, 200] {
                        if let Some(at) = x.get_mut(place) {
                            *at = byte;
                        }
                        assert_eq!(compare_keys(&x, &y), x.cmp(&y));
                    }
                }
            }
        }
    }

    #[test]
    fn pages_with_short_and_long_keys_can_be_split() {
        let path = std::env::temp_dir().join(format!("dovetail_btree_mixed_{}.dtdb", std::process::id()));
        let mut state = 0x2545_F491_4F6C_DD1Du64;
        for (round, share) in [2u64, 5, 9, 40].into_iter().cycle().take(12).enumerate() {
            let _ = std::fs::remove_file(&path);
            let pool = Arc::new(BufferPool::new(Arc::new(Pager::open(&path).unwrap()), 4096));
            let tree = BTree::create(pool).unwrap();
            let mut keys = std::collections::BTreeSet::new();
            let mut list = vec![];
            for n in 0..30_000u64 {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                // The long ones are neighbours, or anywhere.
                let mut key = if round % 2 == 0 { vec![] } else { state.to_be_bytes().to_vec() };
                key.resize(key.len() + if state % share == 0 { 1000 + round % 3 * 450 } else { 1 + state as usize % 5 }, b'x');
                key.extend_from_slice(&(state >> 40).to_be_bytes());
                key.extend_from_slice(&n.to_be_bytes());
                keys.insert(key.clone());
                list.push(key);
            }
            if round % 4 != 3 {
                list.sort();
            }
            for key in &list {
                tree.insert(key, b"", 1, true).unwrap();
            }
            let mut found = vec![];
            tree.scan_range(None, None, |k, _| {
                found.push(k.to_vec());
                true
            })
            .unwrap();
            assert!(found.iter().eq(keys.iter()), "round {round}");
            assert!(list.iter().all(|key| tree.get(key).unwrap().is_some()), "round {round}");
        }
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_full_page_of_17_byte_keys_takes_keys_of_other_lengths() {
        let path = std::env::temp_dir().join(format!("dovetail_btree_other_{}.dtdb", std::process::id()));
        let key = |n: u64, len: usize| {
            let mut key = [&[1u8, 0, 0, 0, 0, 0][..], &n.to_be_bytes()[5..], &[7; 20]].concat();
            key.truncate(len);
            key
        };
        for (round, len) in [9, 16, 18, 26].into_iter().cycle().take(12).enumerate() {
            let _ = std::fs::remove_file(&path);
            let pool = Arc::new(BufferPool::new(Arc::new(Pager::open(&path).unwrap()), 4096));
            let tree = BTree::create(pool).unwrap();
            let mut keys: std::collections::BTreeSet<Vec<u8>> = (1..=20_000).map(|n| key(n, 17)).collect();
            // Every leaf is full.
            tree.insert_batch(keys.iter().map(|k| (&k[..], &[][..])), 1, true).unwrap();
            // Before all others, behind them, at the ends of leaves and between them.
            let mut others = vec![vec![0; len], vec![9; len]];
            others.extend((0..20_000).step_by([1, 97, 700][round / 4]).map(|n| key(n, len)));
            for (n, other) in others.into_iter().enumerate() {
                if n % 2 == 0 {
                    tree.insert(&other, &[], 2, true).unwrap();
                } else {
                    tree.insert_batch([(&other[..], &[][..])], 2, true).unwrap();
                }
                keys.insert(other);
            }
            let mut found = vec![];
            tree.scan_range(None, None, |k, _| {
                found.push(k.to_vec());
                true
            })
            .unwrap();
            assert!(found.iter().eq(keys.iter()), "round {round}");
            assert!(keys.iter().all(|key| tree.get(key).unwrap().is_some()), "round {round}");
            let issues = tree.verify_integrity("t", true);
            assert!(issues.is_empty(), "{issues:?}");
        }
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn scan_chunk_back_returns_all_keys_in_descending_order() {
        let path = std::env::temp_dir().join(format!("dovetail_btree_back_{}.dtdb", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let pool = Arc::new(BufferPool::new(Arc::new(Pager::open(&path).unwrap()), 256));
        let tree = BTree::create(pool).unwrap();
        let read = |end: Option<i64>, stop: usize| {
            let mut end = end.map(|k| encode_i64_key(k).to_vec());
            let mut found = Vec::new();
            loop {
                let mut n = 0;
                end = tree
                    .scan_chunk_back(end.as_deref(), 2, |k, _| {
                        found.push(decode_i64_key(k));
                        n += 1;
                        n < stop
                    })
                    .unwrap();
                if end.is_none() {
                    return found;
                }
            }
        };
        assert!(read(None, usize::MAX).is_empty());
        let keys: Vec<_> = (0..20_000i64).map(encode_i64_key).collect();
        tree.insert_batch(keys.iter().map(|k| (&k[..], &b"some value"[..])), 1, true).unwrap();
        let expected: Vec<i64> = (0..20_000).rev().collect();
        assert_eq!(read(None, usize::MAX), expected);
        assert_eq!(read(None, 7), expected);
        assert_eq!(read(Some(12_345), 100), expected[20_000 - 12_345..]);
        assert_eq!(read(Some(0), 100), Vec::<i64>::new());
        drop(tree);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_scan_that_stops_goes_on_with_the_next_key() {
        let path = std::env::temp_dir().join(format!("dovetail_btree_stops_{}.dtdb", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let pool = Arc::new(BufferPool::new(Arc::new(Pager::open(&path).unwrap()), 256));
        let tree = BTree::create(pool).unwrap();
        let keys: Vec<_> = (0..20_000i64).map(encode_i64_key).collect();
        tree.insert_batch(keys.iter().map(|k| (&k[..], &b"some value"[..])), 1, true).unwrap();
        for (from, to) in [(0, 20_000), (0, 1), (5, 40), (3, 5_000), (12_345, 19_999), (19_000, 30_000), (7, 7)] {
            for stop in [1, 2, 7, 100, 4096] {
                let (start, end) = (encode_i64_key(from), encode_i64_key(to));
                let mut cursor = BTreeScanCursor::with_range(Some(&start), Some(&end));
                let mut found = Vec::new();
                while !cursor.done {
                    let mut n = 0;
                    tree.scan_next_chunk(&mut cursor, 16, |k, _| {
                        found.push(decode_i64_key(k));
                        n += 1;
                        n < stop
                    })
                    .unwrap();
                }
                assert!(found == (from..to.min(20_000)).collect::<Vec<_>>(), "{from}..{to}, {stop} at once: {}", found.len());
            }
        }
        drop(tree);
        let _ = std::fs::remove_file(&path);
    }

    /// Regression: when a key splits the rightmost leaf but lands in the LEFT half, `insert_batch` must
    /// not send the next larger key to the right half. WAL recovery replays interleaved keys this way.
    #[test]
    fn insert_batch_with_interleaved_ranges_keeps_keys_in_the_right_leaf() {
        for value_len in 1..=8usize {
            let path = std::env::temp_dir().join(format!(
                "dovetail_btree_batch_interleaved_{}_{}.dtdb",
                std::process::id(),
                value_len
            ));
            let _ = std::fs::remove_file(&path);
            let pool = Arc::new(BufferPool::new(Arc::new(Pager::open(&path).unwrap()), 256));
            let tree = BTree::create(pool).unwrap();
            let keys: Vec<[u8; 8]> = (0..4_000u64)
                .flat_map(|k| [1_000_000 + k, 2 * k, 2 * k + 1])
                .map(|k| k.to_be_bytes())
                .collect();
            let value = vec![7u8; value_len];
            tree.insert_batch(keys.iter().map(|k| (&k[..], &value[..])), 1, true)
                .unwrap();
            let issues = tree.verify_integrity("t", true);
            assert!(issues.is_empty(), "{issues:?}");
            for k in &keys {
                assert!(tree.get(k).unwrap().is_some(), "key {k:?} is unreachable");
            }
            drop(tree);
            let _ = std::fs::remove_file(&path);
        }
    }

    #[test]
    fn split_of_8_byte_keys_equals_the_general_split() {
        type Entry = (Vec<u8>, LeafValKind, Vec<u8>);
        let entries = |page: &Page| -> Vec<Entry> {
            (0..page.slot_count() as usize)
                .map(|i| {
                    let (kind, value) = leaf_entry_val(page, i);
                    (leaf_entry_key(page, i).as_slice().to_vec(), kind, value.to_vec())
                })
                .collect()
        };
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut random = |below: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % below
        };
        let (mut replaced, mut inserted, mut freed) = (0, 0, 0);
        for round in 0..3_000 {
            let max_len = [1, 60, 700, 4096][round % 4];
            let value = |random: &mut dyn FnMut(u64) -> u64| match random(8) {
                0 => (LeafValKind::Overflow, encode_overflow_ptr(9_000, 1 + random(99) as PageId).to_vec()),
                1 => (LeafValKind::InlineCompressed, vec![random(256) as u8; random(max_len) as usize]),
                _ => (LeafValKind::Inline, vec![random(256) as u8; random(max_len) as usize]),
            };
            let mut left = Page::new();
            left.init(5, PageType::BTreeLeaf);
            left.set_prev_page_id(4);
            left.set_next_page_id(6);
            left.set_lsn(77);
            // Fill the page until an entry does not fit.
            let (key, kind, new_value) = loop {
                let key = (7_000_000_000 + random(4_000)).to_be_bytes();
                let (kind, value) = value(&mut random);
                if !leaf_try_insert(&mut left, &key, &value, kind, true).unwrap().0 {
                    break (key, kind, value);
                }
            };
            assert!(is_key8_leaf(&left));
            let (mut general, mut right, mut general_right) = (left.clone(), Page::new(), Page::new());
            right.init(9, PageType::BTreeLeaf);
            general_right.init(9, PageType::BTreeLeaf);
            let is_new = leaf_search(&left, &key).is_err();
            let same = leaf_split_key8(&mut left, &mut right, &key, &new_value, kind, true).unwrap();
            let expected =
                leaf_split_general(&mut general, &mut general_right, &key, &new_value, kind, true).unwrap();
            assert_eq!(same, expected);
            for (page, expected) in [(&left, &general), (&right, &general_right)] {
                assert_eq!(entries(page), entries(expected));
                assert!(is_key8_leaf(page));
                assert_eq!(
                    (page.page_id(), page.prev_page_id(), page.next_page_id(), page.lsn(), page.free_bytes()),
                    (
                        expected.page_id(),
                        expected.prev_page_id(),
                        expected.next_page_id(),
                        expected.lsn(),
                        expected.free_bytes()
                    )
                );
            }
            *(if is_new { &mut inserted } else { &mut replaced }) += 1;
            freed += expected.1.is_some() as u32;
        }
        assert!(replaced > 50 && inserted > 50 && freed > 5, "{replaced} {inserted} {freed}");
    }

    #[test]
    fn split_of_17_byte_keys_equals_the_general_split() {
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut random = |below: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % below
        };
        for round in 0..200 {
            let mut left = Page::new();
            left.init(5, PageType::BTreeLeaf);
            left.set_prev_page_id(4);
            left.set_next_page_id(6);
            left.set_lsn(77);
            let mut next = || {
                // In some rounds the new key comes first or last.
                let value = match (round % 4, left.slot_count()) {
                    (1, 1300..) => 0,
                    (2, 1300..) => 9_999,
                    _ => 1 + random(9_000),
                };
                let mut key = [3u8; 17];
                key[1..9].copy_from_slice(&value.to_be_bytes());
                key[9..].copy_from_slice(&random(1 << 40).to_be_bytes());
                (leaf_try_insert(&mut left, &key, &[], LeafValKind::Inline, true).unwrap().0, key)
            };
            let key = loop {
                if let (false, key) = next() {
                    break key;
                }
            };
            assert!(is_key17_leaf(&left));
            let (mut general, mut right, mut general_right) = (left.clone(), Page::new(), Page::new());
            right.init(9, PageType::BTreeLeaf);
            general_right.init(9, PageType::BTreeLeaf);
            let position = leaf_search(&left, &key).unwrap_err();
            let same = leaf_split_key17(&mut left, &mut right, Some((&key, position)));
            let expected = leaf_split_general(&mut general, &mut general_right, &key, &[], LeafValKind::Inline, true).unwrap();
            assert_eq!((same, None), expected);
            for (page, expected) in [(&left, &general), (&right, &general_right)] {
                let used = LEAF_KEY17_DATA_START + page.slot_count() as usize * LEAF_KEY17_ENTRY_SIZE;
                assert!(page.data[..used] == expected.data[..used], "round {round}");
            }
        }
    }

    #[test]
    fn btree_splits_point_lookups_range_scan_and_delete() {
        let path = std::env::temp_dir().join("dovetail_test_btree.dtdb");
        let _ = std::fs::remove_file(&path);
        let pager = Arc::new(Pager::open(&path).unwrap());
        let pool = Arc::new(BufferPool::new(pager, 256));
        let tree = BTree::create(pool.clone()).unwrap();

        // Insert 20,000 keys in scrambled order to trigger multi-level internal & leaf splits!
        let n = 20_000i64;
        for step in 0..n {
            // Simple coprime permutation so inserts are genuinely out-of-order
            let k = (step * 7919) % n;
            let key = encode_i64_key(k);
            let val = format!("payload_row_{:08}_with_extra_data_for_splits", k);
            tree.insert(&key, val.as_bytes(), (step + 1) as u64, false)
                .unwrap();
        }

        // Verify all 20,000 point lookups
        for k in 0..n {
            let key = encode_i64_key(k);
            let expected = format!("payload_row_{:08}_with_extra_data_for_splits", k);
            let got = tree.get(&key).unwrap().expect("key must exist");
            assert_eq!(got, expected.as_bytes());
        }

        // Verify in-place & expanding upserts
        let k42 = encode_i64_key(42);
        tree.insert(&k42, b"short", 99999, true).unwrap();
        assert_eq!(tree.get(&k42).unwrap().unwrap(), b"short");
        let long_val = vec![b'X'; 300];
        tree.insert(&k42, &long_val, 100000, true).unwrap();
        assert_eq!(tree.get(&k42).unwrap().unwrap(), long_val);

        // Verify sorted range scan [5000, 5200)
        let mut scanned = Vec::new();
        tree.scan_range(
            Some(&encode_i64_key(5000)),
            Some(&encode_i64_key(5200)),
            |k, _| {
                scanned.push(decode_i64_key(k));
                true
            },
        )
        .unwrap();
        let expected_range: Vec<i64> = (5000..5200).collect();
        assert_eq!(scanned, expected_range);

        // Verify deletes
        assert!(tree.delete(&k42, 100001).unwrap());
        assert_eq!(tree.get(&k42).unwrap(), None);
        assert!(!tree.delete(&k42, 100002).unwrap());

        // Flush, reopen from disk, and verify persistence!
        let root_id = tree.root_page_id();
        pool.flush_all().unwrap();
        drop(tree);
        drop(pool);

        let pager2 = Arc::new(Pager::open(&path).unwrap());
        let pool2 = Arc::new(BufferPool::new(pager2, 64));
        let tree2 = BTree::open(pool2, root_id);
        assert_eq!(tree2.get(&k42).unwrap(), None);
        assert_eq!(
            tree2.get(&encode_i64_key(12345)).unwrap().unwrap(),
            b"payload_row_00012345_with_extra_data_for_splits"
        );

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn overflow_large_values_and_vacuum_reclamation() {
        let path = std::env::temp_dir().join("dovetail_test_overflow_vacuum.dtdb");
        let _ = std::fs::remove_file(&path);
        let pager = Arc::new(Pager::open(&path).unwrap());
        let pool = Arc::new(BufferPool::new(pager.clone(), 128));
        let tree = BTree::create(pool.clone()).unwrap();

        // Insert a 100 KB incompressible value (genuinely spanning ~7 overflow pages!) and a 250 KB
        // repetitive value (compressed inline/overflow) alongside inline rows!
        let mut s: u64 = 0x9E37_79B9_7F4A_7C15;
        let big1: Vec<u8> = (0..100_000usize)
            .map(|_| {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                (s & 0xFF) as u8
            })
            .collect();
        let big2: Vec<u8> = (0..250_000usize).map(|i| ((i * 17 + 5) & 0xFF) as u8).collect();
        tree.insert(&encode_i64_key(1), &big1, 1, false).unwrap();
        tree.insert(&encode_i64_key(2), b"small_inline", 2, false).unwrap();
        tree.insert(&encode_i64_key(3), &big2, 3, false).unwrap();

        assert_eq!(tree.get(&encode_i64_key(1)).unwrap().unwrap(), big1);
        assert_eq!(tree.get(&encode_i64_key(2)).unwrap().unwrap(), b"small_inline");
        assert_eq!(tree.get(&encode_i64_key(3)).unwrap().unwrap(), big2);

        // Verify scan_range transparently reassembles overflow values
        let mut scan_lens = Vec::new();
        tree.scan_range(None, None, |_k, v| {
            scan_lens.push(v.len());
            true
        })
        .unwrap();
        assert_eq!(scan_lens, vec![100_000, 12, 250_000]);

        // Overwrite big1 with a smaller value -> old overflow pages safely reclaimed after checkpoint flush!
        tree.insert(&encode_i64_key(1), b"shrunk", 4, true).unwrap();
        assert_eq!(tree.get(&encode_i64_key(1)).unwrap().unwrap(), b"shrunk");
        pool.flush_all().unwrap();
        assert!(pool.reclaim_deferred_frees().unwrap() > 0);
        assert_ne!(pager.meta_snapshot().free_list_head, 0);

        // Persist, reopen, verify 250KB overflow value survived on disk!
        let root_id = tree.root_page_id();
        drop(tree);
        drop(pool);

        let pager2 = Arc::new(Pager::open(&path).unwrap());
        let pool2 = Arc::new(BufferPool::new(pager2, 128));
        let tree2 = BTree::open(pool2.clone(), root_id);
        assert_eq!(tree2.get(&encode_i64_key(3)).unwrap().unwrap(), big2);

        // Insert 3,000 rows, delete 2,950 rows, then VACUUM -> must reclaim empty leaf pages!
        for i in 10..3010i64 {
            tree2
                .insert(&encode_i64_key(i), &[b'A'; 128], i as u64, true)
                .unwrap();
        }
        for i in 60..3010i64 {
            assert!(tree2.delete(&encode_i64_key(i), 99999).unwrap());
        }
        let reclaimed = tree2.vacuum_empty_leaves().unwrap();
        assert!(reclaimed > 0, "VACUUM should reclaim empty leaf pages");
        // Surviving rows (including 250KB overflow row!) must still be intact after VACUUM!
        assert_eq!(tree2.get(&encode_i64_key(3)).unwrap().unwrap(), big2);
        assert_eq!(tree2.get(&encode_i64_key(59)).unwrap().unwrap(), vec![b'A'; 128]);
        assert_eq!(tree2.get(&encode_i64_key(60)).unwrap(), None);

        drop(tree2);
        drop(pool2);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn get_many_equals_single_lookups() {
        let path = std::env::temp_dir().join(format!("dovetail_get_many_{}.dtdb", std::process::id()));
        let _ = std::fs::remove_file(&path);
        // Fewer pages than the tree has.
        let pool = Arc::new(BufferPool::new(Arc::new(Pager::open(&path).unwrap()), 32));
        let tree = BTree::create(pool).unwrap();
        // Long keys make the tree more than two levels deep.
        let key = |i: usize| format!("{:0>900}", i * 2).into_bytes();
        let value = |i: usize| match i % 50 {
            0 => (0..40_000).map(|n| ((n * n + i) % 251) as u8).collect(),
            1 => vec![b'x'; 5000],
            _ => format!("value {i}").into_bytes(),
        };
        for i in 0..1500 {
            tree.insert(&key(i), &value(i), 1, true).unwrap();
        }
        let missing = format!("{:0>900}", 777).into_bytes();
        let sorted: Vec<Vec<u8>> = (0..1500).map(key).collect();
        let mixed: Vec<Vec<u8>> = (0..3000)
            .map(|i| if i % 9 == 0 { missing.clone() } else { key(i * 7919 % 1600) })
            .collect();
        for keys in [sorted, mixed, Vec::new()] {
            let mut found = Vec::new();
            tree.get_many(&keys, |i, value| {
                assert_eq!(i, found.len());
                found.push(value.map(<[u8]>::to_vec));
                true
            })
            .unwrap();
            let single: Vec<_> = keys.iter().map(|k| tree.get(k).unwrap()).collect();
            assert!(found == single);
        }
        let mut calls = 0;
        tree.get_many((0..100).map(key), |i, _| {
            calls += 1;
            i < 9
        })
        .unwrap();
        assert_eq!(calls, 10);
        drop(tree);
        let _ = std::fs::remove_file(&path);
    }
}
