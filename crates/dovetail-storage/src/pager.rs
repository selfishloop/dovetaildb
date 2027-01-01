use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use dovetail_common::{
    aead_poly1305_tag, chacha20_poly1305_decrypt_in_place, chacha20_poly1305_encrypt_in_place,
    crc32c, DovetailError, Lsn, PageId, Result, TableId, TxnId,
};

use crate::page::{Page, PageType, PAGE_SIZE};

const MAGIC: &[u8; 8] = b"DOVETAIL";
const FORMAT_VERSION_V1: u32 = 1;
const FORMAT_VERSION_V3: u32 = 3; // Compact Row v2 + LEAF_FLAG_KEY8_PREFIX + BatchOps WAL
/// Narrow rows. Everything that version 3 has can still be read. See [`MetaHeader::is_old`].
const FORMAT_VERSION_V4: u32 = 4;
/// Indexes may keep long values as their start and a hash.
const FORMAT_VERSION_V5: u32 = 5;
/// Page 0 (16KB) is divided into two independent 8KB A/B meta slots so a power failure
/// mid-write to the active slot leaves the previous valid meta generation intact.
pub const META_SLOT_SIZE: usize = PAGE_SIZE / 2;
/// Encrypted on-disk frame size for pages >= 1: 12B nonce + 16384B ciphertext + 16B Poly1305 tag.
const ENCRYPTED_PAGE_DISK_SIZE: usize = 12 + PAGE_SIZE + 16;

/// Commits wait behind what others have given to the disk, so that is never much more than 2 MiB.
const PAGES_PER_SYNC: usize = 128;

/// So many places of the file are written at the same time before a sync, on Windows.
const WRITERS: usize = 8;

const DWB_MAGIC: &[u8; 8] = b"DTDWB001";
const DWB_FOOTER: &[u8; 8] = b"DWB_DONE";
const DWB_HEADER_LEN: usize = 16; // 8B magic + 4B count + 4B hdr_crc32c
/// The used part of a meta slot, which each batch contains as a record for page 0. Without it, a crash
/// while the batch is applied would leave new pages with an old free list and an old catalog root.
const DWB_META_LEN: usize = 128;
const DWB_RECORD_HDR_LEN: usize = 20; // 4B page_id + 8B offset + 4B len + 4B payload_crc32c
/// Largest `.dtdwb` that keeps its size after a checkpoint (256 KiB).
/// Avoids NTFS truncate + reallocate metadata churn on steady-state auto-checkpoints while
/// shrinking larger ones back to 0 after `.dtdb` sync, as they would double the size of small databases.
const DWB_PERSIST_MAX_BYTES: u64 = 256 * 1024;

#[derive(Default)]
struct DwbState {
    file: Option<File>,
    /// To sync the file while others write to it.
    for_sync: Option<Arc<File>>,
    file_len: u64,
    /// True while a synced `.dtdwb` batch is actively being applied to `.dtdb`.
    /// Prevents `Pager::drop` from removing `.dtdwb` if a simulated crash hook aborted mid-flush!
    active_flush: bool,
}

#[derive(Debug, Clone)]
pub struct MetaHeader {
    pub page_count: u32,
    pub free_list_head: PageId,
    pub catalog_root_page: PageId,
    pub checkpoint_lsn: Lsn,
    pub next_txn_id: TxnId,
    pub next_table_id: TableId,
    pub encrypted: bool,
    pub nonce_counter: u64,
    /// Monotonic generation counter for A/B double-buffered Page 0 slots.
    pub meta_gen: u64,
}

impl Default for MetaHeader {
    fn default() -> Self {
        Self {
            page_count: 1, // page 0 is the meta page itself
            free_list_head: 0,
            catalog_root_page: 0,
            checkpoint_lsn: 0,
            next_txn_id: 1,
            next_table_id: 1,
            encrypted: false,
            nonce_counter: 1,
            meta_gen: 1,
        }
    }
}

impl MetaHeader {
    fn encode_slot(&self, key: Option<&[u8; 32]>) -> [u8; META_SLOT_SIZE] {
        let mut slot = [0u8; META_SLOT_SIZE];
        slot[4..12].copy_from_slice(MAGIC);
        slot[12..16].copy_from_slice(&FORMAT_VERSION_V5.to_le_bytes());
        slot[16..20].copy_from_slice(&(PAGE_SIZE as u32).to_le_bytes());
        slot[20..24].copy_from_slice(&self.page_count.to_le_bytes());
        slot[24..28].copy_from_slice(&self.free_list_head.to_le_bytes());
        slot[28..32].copy_from_slice(&self.catalog_root_page.to_le_bytes());
        slot[32..40].copy_from_slice(&self.checkpoint_lsn.to_le_bytes());
        slot[40..48].copy_from_slice(&self.next_txn_id.to_le_bytes());
        slot[48..52].copy_from_slice(&self.next_table_id.to_le_bytes());
        slot[52] = self.encrypted as u8;
        slot[53..61].copy_from_slice(&self.nonce_counter.to_le_bytes());
        if self.encrypted {
            if let Some(k) = key {
                let tag = aead_poly1305_tag(k, &[0u8; 12], &slot[4..61], b"DOVETAIL-KEY-CHECK");
                slot[61..77].copy_from_slice(&tag);
            }
        }
        slot[77..85].copy_from_slice(&self.meta_gen.to_le_bytes());
        let sum = crc32c(&slot[4..]);
        slot[0..4].copy_from_slice(&sum.to_le_bytes());
        slot
    }

    fn verify_key_slice(slice: &[u8], encrypted: bool, key: Option<&[u8; 32]>) -> Result<()> {
        match (encrypted, key) {
            (true, None) => Err(DovetailError::Corruption(
                "Database is encrypted; encryption_key is required".into(),
            )),
            (false, Some(_)) => Err(DovetailError::InvalidArgument(
                "Database is not encrypted, but an encryption_key was provided".into(),
            )),
            (true, Some(k)) => {
                let expected_tag =
                    aead_poly1305_tag(k, &[0u8; 12], &slice[4..61], b"DOVETAIL-KEY-CHECK");
                if !dovetail_common::crypto::constant_time_eq_16(
                    &expected_tag,
                    slice[61..77].try_into().unwrap(),
                ) {
                    return Err(DovetailError::Corruption(
                        "Invalid encryption key (key verification tag mismatch)".into(),
                    ));
                }
                Ok(())
            }
            (false, None) => Ok(()),
        }
    }

    /// Attempts to decode an 8KB v2 A/B meta slot (integrity only; key verified separately).
    fn decode_v2_slot_raw(slot: &[u8]) -> Option<Self> {
        if slot.len() != META_SLOT_SIZE {
            return None;
        }
        let stored_crc = u32::from_le_bytes(slot[0..4].try_into().ok()?);
        let computed_crc = crc32c(&slot[4..]);
        if stored_crc != computed_crc {
            return None;
        }
        if &slot[4..12] != MAGIC {
            return None;
        }
        let version = u32::from_le_bytes(slot[12..16].try_into().ok()?);
        if !(FORMAT_VERSION_V3..=FORMAT_VERSION_V5).contains(&version) {
            return None;
        }
        let page_size = u32::from_le_bytes(slot[16..20].try_into().ok()?) as usize;
        if page_size != PAGE_SIZE {
            return None;
        }
        let encrypted = slot[52] != 0;
        let nonce_counter = u64::from_le_bytes(slot[53..61].try_into().ok()?).max(1);
        let meta_gen = u64::from_le_bytes(slot[77..85].try_into().ok()?);
        Some(Self {
            page_count: u32::from_le_bytes(slot[20..24].try_into().ok()?),
            free_list_head: u32::from_le_bytes(slot[24..28].try_into().ok()?),
            catalog_root_page: u32::from_le_bytes(slot[28..32].try_into().ok()?),
            checkpoint_lsn: u64::from_le_bytes(slot[32..40].try_into().ok()?),
            next_txn_id: u64::from_le_bytes(slot[40..48].try_into().ok()?),
            next_table_id: u32::from_le_bytes(slot[48..52].try_into().ok()?),
            encrypted,
            nonce_counter,
            meta_gen,
        })
    }

    /// Legacy v1 16KB meta page decoder for full backward compatibility.
    fn decode_v1(page: &Page, key: Option<&[u8; 32]>) -> Result<Self> {
        page.verify_checksum()?;
        if &page.data[4..12] != MAGIC {
            return Err(DovetailError::Corruption(
                "Invalid database magic header (not a DovetailDB file)".into(),
            ));
        }
        let version = u32::from_le_bytes(page.data[12..16].try_into().unwrap());
        if version != FORMAT_VERSION_V1 {
            return Err(DovetailError::Corruption(format!(
                "Unsupported format version: {}",
                version
            )));
        }
        let page_size = u32::from_le_bytes(page.data[16..20].try_into().unwrap()) as usize;
        if page_size != PAGE_SIZE {
            return Err(DovetailError::Corruption(format!(
                "Page size mismatch: file has {}, engine expects {}",
                page_size, PAGE_SIZE
            )));
        }
        let encrypted = page.data[52] != 0;
        let nonce_counter = u64::from_le_bytes(page.data[53..61].try_into().unwrap()).max(1);
        Self::verify_key_slice(&page.data, encrypted, key)?;
        Ok(Self {
            page_count: u32::from_le_bytes(page.data[20..24].try_into().unwrap()),
            free_list_head: u32::from_le_bytes(page.data[24..28].try_into().unwrap()),
            catalog_root_page: u32::from_le_bytes(page.data[28..32].try_into().unwrap()),
            checkpoint_lsn: u64::from_le_bytes(page.data[32..40].try_into().unwrap()),
            next_txn_id: u64::from_le_bytes(page.data[40..48].try_into().unwrap()),
            next_table_id: u32::from_le_bytes(page.data[48..52].try_into().unwrap()),
            encrypted,
            nonce_counter,
            meta_gen: 1,
        })
    }

    fn decode(page: &Page, key: Option<&[u8; 32]>) -> Result<Self> {
        let slot_a = &page.data[0..META_SLOT_SIZE];
        let slot_b = &page.data[META_SLOT_SIZE..PAGE_SIZE];
        let parsed_a = Self::decode_v2_slot_raw(slot_a);
        let parsed_b = Self::decode_v2_slot_raw(slot_b);

        let winner = match (parsed_a, parsed_b) {
            (Some(a), Some(b)) => {
                if b.meta_gen >= a.meta_gen {
                    Some((b, slot_b))
                } else {
                    Some((a, slot_a))
                }
            }
            (Some(a), None) => Some((a, slot_a)),
            (None, Some(b)) => Some((b, slot_b)),
            (None, None) => None,
        };

        if let Some((meta, raw_slot)) = winner {
            Self::verify_key_slice(raw_slot, meta.encrypted, key)?;
            return Ok(meta);
        }

        // Fallback to legacy v1 16KB meta page.
        Self::decode_v1(page, key)
    }

    /// If an earlier version would accept the file. It must not: it would misread what this one writes.
    fn is_old(page: &Page) -> bool {
        let version = |slot: &[u8]| {
            MetaHeader::decode_v2_slot_raw(slot).map(|_| u32::from_le_bytes(slot[12..16].try_into().unwrap()))
        };
        match (version(&page.data[..META_SLOT_SIZE]), version(&page.data[META_SLOT_SIZE..])) {
            (None, None) => true,
            (a, b) => a.or(b) != Some(FORMAT_VERSION_V5) || b.or(a) != Some(FORMAT_VERSION_V5),
        }
    }
}

/// Lock-free positional file I/O (pread/pwrite on Unix, seek_read/seek_write on Windows).
fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> Result<()> {
    #[cfg(windows)]
    use std::os::windows::fs::FileExt;
    #[cfg(unix)]
    use std::os::unix::fs::FileExt;

    while !buf.is_empty() {
        #[cfg(windows)]
        let n = file.seek_read(buf, offset)?;
        #[cfg(unix)]
        let n = file.read_at(buf, offset)?;

        if n == 0 {
            return Err(DovetailError::Corruption(format!(
                "Unexpected EOF reading page at offset {}",
                offset
            )));
        }
        buf = &mut buf[n..];
        offset += n as u64;
    }
    Ok(())
}

fn write_all_at(file: &File, mut buf: &[u8], mut offset: u64) -> Result<()> {
    #[cfg(windows)]
    use std::os::windows::fs::FileExt;
    #[cfg(unix)]
    use std::os::unix::fs::FileExt;

    while !buf.is_empty() {
        #[cfg(windows)]
        let n = file.seek_write(buf, offset)?;
        #[cfg(unix)]
        let n = file.write_at(buf, offset)?;

        if n == 0 {
            return Err(DovetailError::Io(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "failed to write page bytes",
            )));
        }
        buf = &buf[n..];
        offset += n as u64;
    }
    Ok(())
}

/// Another handle to an open file that others can use while this one is synced.
///
/// Windows runs the calls on one opened file one after the other, also through `try_clone`. A read would
/// wait until the disk has everything that is being synced. So the file is opened again there.
pub(crate) fn independent_handle(file: &File, path: &Path) -> std::io::Result<File> {
    if cfg!(windows) {
        OpenOptions::new().read(true).write(true).open(path)
    } else {
        file.try_clone()
    }
}

/// Lightweight cumulative I/O counters for Write/Read Amplification and sync telemetry.
#[derive(Debug, Clone, Copy, Default)]
pub struct PagerIoStats {
    pub bytes_read: u64,
    pub bytes_written: u64,
    pub dwb_bytes_written: u64,
    pub sync_calls: u64,
}

/// Threads that start one after the other have numbers that follow each other.
fn thread_number() -> usize {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    thread_local!(static NUMBER: usize = NEXT.fetch_add(1, Ordering::Relaxed));
    NUMBER.try_with(|n| *n).unwrap_or(0)
}

/// 16KB File-backed Pager supporting concurrent lock-free positional page reads and writes,
/// double-buffered A/B meta page slots, InnoDB-style Doublewrite Buffer (`.dtdwb`) torn-page
/// protection, and optional transparent ChaCha20-Poly1305 AEAD encryption at rest.
pub struct Pager {
    path: PathBuf,
    read_only: bool,
    file: File,
    /// For reading pages. Windows does one thing after the other with a file that is opened once, so here
    /// threads wait neither for each other nor for a sync of `file`. Empty on other systems.
    page_reads: Vec<File>,
    /// For writing at several places at the same time, see `write_and_sync`. Opened when first needed.
    writers: OnceLock<Vec<File>>,
    meta: Mutex<MetaHeader>,
    dwb_lock: Mutex<DwbState>,
    encryption_key: Option<[u8; 32]>,
    nonce_gen: AtomicU64,
    bytes_read: AtomicU64,
    bytes_written: AtomicU64,
    #[cfg(test)]
    places_written: AtomicU64,
    dwb_bytes_written: AtomicU64,
    sync_calls: AtomicU64,
}

impl Pager {
    /// Returns the Doublewrite Buffer companion path (`<db>.dtdwb`) for a database file.
    pub fn doublewrite_path_for(db_path: &Path) -> PathBuf {
        let mut s = db_path.as_os_str().to_os_string();
        s.push(".dtdwb");
        PathBuf::from(s)
    }

    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_key(path, None)
    }

    pub fn open_with_key(
        path: impl AsRef<Path>,
        encryption_key: Option<[u8; 32]>,
    ) -> Result<Self> {
        Self::open_with_options(path, encryption_key, false)
    }

    pub fn open_with_options(
        path: impl AsRef<Path>,
        encryption_key: Option<[u8; 32]>,
        read_only: bool,
    ) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let file = if read_only {
            OpenOptions::new().read(true).open(&path)?
        } else {
            OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .open(&path)?
        };

        // Replay any complete Doublewrite Buffer before touching Page 0 or any data page,
        // repairing any 16KB torn pages left by a power loss mid-flush.
        if !read_only {
            let _ = Self::recover_doublewrite(&path, &file)?;
        }

        let file_len = file.metadata()?.len();
        let meta = if file_len == 0 {
            if read_only {
                return Err(DovetailError::Corruption(
                    "Cannot open empty database file in read-only mode".into(),
                ));
            }
            let mut meta = MetaHeader::default();
            meta.encrypted = encryption_key.is_some();
            meta.meta_gen = 1;
            let slot = meta.encode_slot(encryption_key.as_ref());
            // Initialize both Slot A (0..8192) and Slot B (8192..16384) with gen=1
            // so even the very first subsequent update has a valid surviving backup slot.
            let mut full_meta = [0u8; PAGE_SIZE];
            full_meta[0..META_SLOT_SIZE].copy_from_slice(&slot);
            full_meta[META_SLOT_SIZE..PAGE_SIZE].copy_from_slice(&slot);
            write_all_at(&file, &full_meta, 0)?;
            file.sync_data()?;
            meta
        } else {
            if file_len < PAGE_SIZE as u64 {
                return Err(DovetailError::Corruption(
                    "Database file is smaller than 1 page".into(),
                ));
            }
            let mut page = Page::new();
            read_exact_at(&file, &mut page.data, 0)?;
            let mut decoded = MetaHeader::decode(&page, encryption_key.as_ref())?;
            // Defense-in-depth: never let `meta.page_count` trail complete pages already on disk.
            let disk_pages = if decoded.encrypted {
                1u32.saturating_add(
                    (file_len.saturating_sub(PAGE_SIZE as u64)
                        / (ENCRYPTED_PAGE_DISK_SIZE as u64)) as u32,
                )
            } else {
                (file_len / (PAGE_SIZE as u64)) as u32
            };
            if disk_pages > decoded.page_count {
                decoded.page_count = disk_pages;
            }
            if !read_only && MetaHeader::is_old(&page) {
                // One after the other, so that there is a complete one at any time.
                for _ in 0..2 {
                    decoded.meta_gen += 1;
                    let slot = decoded.encode_slot(encryption_key.as_ref());
                    write_all_at(&file, &slot, (decoded.meta_gen & 1) * META_SLOT_SIZE as u64)?;
                    file.sync_data()?;
                }
            }
            decoded
        };

        let readers = if cfg!(windows) { std::thread::available_parallelism().map_or(1, |n| n.get()).min(16) } else { 0 };
        let page_reads = (0..readers).map(|_| File::open(&path)).collect::<std::io::Result<_>>()?;

        // Jump nonce counter forward across restarts to guarantee strict uniqueness even after uncheckpointed crashes.
        let initial_nonce = meta.nonce_counter.saturating_add(1_000_000);

        Ok(Self {
            path,
            read_only,
            file,
            page_reads,
            writers: OnceLock::new(),
            meta: Mutex::new(meta),
            dwb_lock: Mutex::new(DwbState {
                file: None,
                for_sync: None,
                file_len: 0,
                active_flush: false,
            }),
            encryption_key,
            nonce_gen: AtomicU64::new(initial_nonce),
            bytes_read: AtomicU64::new(0),
            bytes_written: AtomicU64::new(0),
            #[cfg(test)]
            places_written: AtomicU64::new(0),
            dwb_bytes_written: AtomicU64::new(0),
            sync_calls: AtomicU64::new(0),
        })
    }

    pub fn io_stats(&self) -> PagerIoStats {
        PagerIoStats {
            bytes_read: self.bytes_read.load(Ordering::Relaxed),
            bytes_written: self.bytes_written.load(Ordering::Relaxed),
            dwb_bytes_written: self.dwb_bytes_written.load(Ordering::Relaxed),
            sync_calls: self.sync_calls.load(Ordering::Relaxed),
        }
    }

    /// Walks the on-disk free list starting from `meta.free_list_head`, verifying:
    /// - every free page ID is within `1..page_count`
    /// - no cycle exists in the free list
    /// - every free page has `PageType::Free` and passes CRC32C/AEAD verification
    /// - NO free page overlaps with `live_owned` (no double-ownership between live trees and free list!)
    pub fn verify_free_list(&self, live_owned: &HashMap<PageId, String>) -> Vec<String> {
        let mut errors = Vec::new();
        let meta = self.meta_snapshot();
        let max_pages = meta.page_count;
        let mut seen = std::collections::HashSet::new();
        let mut cur = meta.free_list_head;
        let mut tmp = Page::new();
        while cur != 0 {
            if cur >= max_pages {
                errors.push(format!(
                    "free_list: page {} out of valid range (1..{})",
                    cur, max_pages
                ));
                break;
            }
            if !seen.insert(cur) {
                errors.push(format!("free_list: cycle detected at page {}", cur));
                break;
            }
            if let Some(owner) = live_owned.get(&cur) {
                errors.push(format!(
                    "free_list: page {} is BOTH on free list and owned by {}",
                    cur, owner
                ));
            }
            match self.read_page(cur, &mut tmp) {
                Ok(()) => {
                    if tmp.page_type() != Some(PageType::Free) {
                        errors.push(format!(
                            "free_list: page {} has unexpected type {:?}",
                            cur,
                            tmp.page_type()
                        ));
                    }
                    cur = tmp.next_page_id();
                }
                Err(e) => {
                    errors.push(format!("free_list: failed reading page {}: {}", cur, e));
                    break;
                }
            }
        }
        errors
    }

    /// Replays a complete, checksum-verified `.dtdwb` file into `db_file` on startup.
    /// If `.dtdwb` is truncated or lacks `DWB_DONE`, `.dtdb` was never touched so we simply
    /// remove the incomplete `.dtdwb` file and return `Ok(0)`.
    fn recover_doublewrite(db_path: &Path, db_file: &File) -> Result<usize> {
        let dwb_path = Self::doublewrite_path_for(db_path);
        if !dwb_path.exists() {
            return Ok(0);
        }
        let data = match std::fs::read(&dwb_path) {
            Ok(d) => d,
            Err(_) => {
                let _ = std::fs::remove_file(&dwb_path);
                return Ok(0);
            }
        };

        let valid_records = Self::parse_valid_dwb(&data);
        match valid_records {
            Some(records) => {
                for (offset, payload) in &records {
                    if *offset >= PAGE_SIZE as u64 {
                        write_all_at(db_file, payload, *offset)?;
                        continue;
                    }
                    // The slot may be newer than the batch, if its removal did not reach the disk.
                    let mut slot = [0u8; META_SLOT_SIZE];
                    slot[..DWB_META_LEN].copy_from_slice(payload);
                    let mut current = [0u8; META_SLOT_SIZE];
                    read_exact_at(db_file, &mut current, *offset)?;
                    let generation = |slot: &[u8]| MetaHeader::decode_v2_slot_raw(slot).map(|m| m.meta_gen);
                    if generation(&slot) > generation(&current) {
                        write_all_at(db_file, &slot, *offset)?;
                    }
                }
                if !records.is_empty() {
                    db_file.sync_data()?;
                }
                let _ = std::fs::remove_file(&dwb_path);
                Ok(records.len())
            }
            None => {
                // Incomplete/truncated DWB: crash occurred before DWB_DONE was synced,
                // so the main .dtdb file was never written to. Safe to discard.
                let _ = std::fs::remove_file(&dwb_path);
                Ok(0)
            }
        }
    }

    fn parse_valid_dwb(data: &[u8]) -> Option<Vec<(u64, &[u8])>> {
        if data.len() < DWB_HEADER_LEN + DWB_FOOTER.len() {
            return None;
        }
        if &data[0..8] != DWB_MAGIC {
            return None;
        }
        let hdr_crc = u32::from_le_bytes(data[12..16].try_into().ok()?);
        if crc32c(&data[0..12]) != hdr_crc {
            return None;
        }
        let count = u32::from_le_bytes(data[8..12].try_into().ok()?) as usize;
        let max_records_end = data.len() - DWB_FOOTER.len();
        let mut cursor = DWB_HEADER_LEN;
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            if cursor + DWB_RECORD_HDR_LEN > max_records_end {
                return None;
            }
            let pid = u32::from_le_bytes(data[cursor..cursor + 4].try_into().ok()?);
            let offset = u64::from_le_bytes(data[cursor + 4..cursor + 12].try_into().ok()?);
            let payload_len =
                u32::from_le_bytes(data[cursor + 12..cursor + 16].try_into().ok()?) as usize;
            let stored_crc = u32::from_le_bytes(data[cursor + 16..cursor + 20].try_into().ok()?);
            cursor += DWB_RECORD_HDR_LEN;

            let valid = if pid == 0 {
                payload_len == DWB_META_LEN && offset % META_SLOT_SIZE as u64 == 0 && offset < PAGE_SIZE as u64
            } else {
                offset >= PAGE_SIZE as u64
                    && (payload_len == PAGE_SIZE || payload_len == ENCRYPTED_PAGE_DISK_SIZE)
            };
            if !valid
                || cursor + payload_len > max_records_end
            {
                return None;
            }
            let payload = &data[cursor..cursor + payload_len];
            if crc32c(payload) != stored_crc {
                return None;
            }
            out.push((offset, payload));
            cursor += payload_len;
        }
        if &data[cursor..cursor + DWB_FOOTER.len()] != DWB_FOOTER {
            return None;
        }
        Some(out)
    }

    fn ensure_dwb_file_open(&self, state: &mut DwbState) -> Result<()> {
        if state.file.is_none() {
            let dwb_path = Self::doublewrite_path_for(&self.path);
            let f = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .open(&dwb_path)?;
            state.file_len = f.metadata().map(|m| m.len()).unwrap_or(0);
            state.for_sync = Some(Arc::new(independent_handle(&f, &dwb_path)?));
            state.file = Some(f);
        }
        Ok(())
    }

    fn invalidate_dwb_file(state: &mut DwbState, written_len: u64) {
        if written_len > state.file_len {
            state.file_len = written_len;
        }
        if let Some(ref mut f) = state.file {
            // Erase DWB_MAGIC at offset 0 so recovery treats the persistent file as clean
            // without paying NTFS file unlink + recreate + cluster allocation metadata overhead!
            let _ = f.seek(SeekFrom::Start(0));
            let _ = f.write_all(&[0u8; 8]);
            if state.file_len > DWB_PERSIST_MAX_BYTES {
                let _ = f.set_len(0);
                state.file_len = 0;
            }
        }
        state.active_flush = false;
    }

    /// Writes the next monotonic A/B meta slot into Page 0 without touching the previous slot.
    fn write_meta_slot_locked(&self, meta: &mut MetaHeader) -> Result<()> {
        meta.meta_gen = meta.meta_gen.saturating_add(1);
        meta.nonce_counter = self.nonce_gen.load(Ordering::Acquire);
        let slot = meta.encode_slot(self.encryption_key.as_ref());
        let slot_offset = (meta.meta_gen & 1) * (META_SLOT_SIZE as u64);
        write_all_at(&self.file, &slot, slot_offset)?;
        Ok(())
    }

    /// `meta` as the next generation.
    fn next_generation(&self, meta: &MetaHeader) -> MetaHeader {
        let meta_gen = self.meta.lock().unwrap().meta_gen.saturating_add(1);
        MetaHeader { meta_gen, nonce_counter: self.nonce_gen.load(Ordering::Acquire), ..meta.clone() }
    }

    /// Appends the slot of `meta` as a record of a doublewrite batch.
    fn push_meta_record(&self, meta: &MetaHeader, out: &mut Vec<u8>) {
        let slot = meta.encode_slot(self.encryption_key.as_ref());
        debug_assert!(slot[DWB_META_LEN..].iter().all(|&b| b == 0));
        let payload = &slot[..DWB_META_LEN];
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&((meta.meta_gen & 1) * META_SLOT_SIZE as u64).to_le_bytes());
        out.extend_from_slice(&(DWB_META_LEN as u32).to_le_bytes());
        out.extend_from_slice(&crc32c(payload).to_le_bytes());
        out.extend_from_slice(payload);
    }

    /// Writes `meta`, the next generation. Pages may have been allocated since it was made, so the one in
    /// memory keeps its own count and free list.
    fn install_meta(&self, meta: &MetaHeader) -> Result<()> {
        let slot = meta.encode_slot(self.encryption_key.as_ref());
        let mut current = self.meta.lock().unwrap();
        write_all_at(&self.file, &slot, (meta.meta_gen & 1) * META_SLOT_SIZE as u64)?;
        *current = MetaHeader { page_count: current.page_count, free_list_head: current.free_list_head, ..meta.clone() };
        Ok(())
    }

    /// Returns the byte offset (0 or 8192) of the currently active A/B meta slot in Page 0.
    pub fn active_meta_slot_offset(&self) -> u64 {
        let meta = self.meta.lock().unwrap();
        (meta.meta_gen & 1) * (META_SLOT_SIZE as u64)
    }

    #[inline]
    pub fn page_disk_offset(&self, page_id: PageId) -> u64 {
        if self.encryption_key.is_some() {
            (PAGE_SIZE as u64) + ((page_id - 1) as u64) * (ENCRYPTED_PAGE_DISK_SIZE as u64)
        } else {
            (page_id as u64) * (PAGE_SIZE as u64)
        }
    }

    pub fn is_encrypted(&self) -> bool {
        self.encryption_key.is_some()
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn meta_snapshot(&self) -> MetaHeader {
        self.meta.lock().unwrap().clone()
    }

    pub fn update_meta<F>(&self, f: F) -> Result<()>
    where
        F: FnOnce(&mut MetaHeader),
    {
        let mut meta = self.meta.lock().unwrap();
        f(&mut meta);
        self.write_meta_slot_locked(&mut meta)?;
        Ok(())
    }

    /// Reads a 16KB page directly via positional I/O, decrypting & authenticating with
    /// ChaCha20-Poly1305 when encrypted, and verifies its CRC32C checksum.
    pub fn read_page(&self, page_id: PageId, out: &mut Page) -> Result<()> {
        if page_id == 0 {
            return Err(DovetailError::InvalidArgument(
                "Cannot read page 0 (meta page) as a data page".into(),
            ));
        }
        let offset = self.page_disk_offset(page_id);
        let file = match self.page_reads.len() {
            0 => &self.file,
            n => &self.page_reads[thread_number() % n],
        };
        if let Some(ref key) = self.encryption_key {
            let mut disk = vec![0u8; ENCRYPTED_PAGE_DISK_SIZE];
            read_exact_at(file, &mut disk, offset)?;
            self.bytes_read
                .fetch_add(ENCRYPTED_PAGE_DISK_SIZE as u64, Ordering::Relaxed);
            let nonce: [u8; 12] = disk[0..12].try_into().unwrap();
            let stored_pid = u32::from_le_bytes(nonce[0..4].try_into().unwrap());
            if stored_pid != page_id {
                return Err(DovetailError::Corruption(format!(
                    "Encrypted page relocation detected: expected page {}, header has {}",
                    page_id, stored_pid
                )));
            }
            let tag: [u8; 16] = disk[12 + PAGE_SIZE..ENCRYPTED_PAGE_DISK_SIZE]
                .try_into()
                .unwrap();
            let ct = &mut disk[12..12 + PAGE_SIZE];
            chacha20_poly1305_decrypt_in_place(key, &nonce, &nonce, ct, &tag)?;
            out.data.copy_from_slice(ct);
        } else {
            read_exact_at(file, &mut out.data, offset)?;
            self.bytes_read
                .fetch_add(PAGE_SIZE as u64, Ordering::Relaxed);
        }
        out.verify_checksum()?;
        Ok(())
    }

    /// Prepares a checksummed (and optionally AEAD-encrypted) on-disk page image ready for
    /// writing either directly or through the Doublewrite Buffer.
    pub fn prepare_disk_frame(
        &self,
        page_id: PageId,
        page: &mut Page,
    ) -> Result<(PageId, u64, Vec<u8>)> {
        if page_id == 0 {
            return Err(DovetailError::InvalidArgument(
                "Cannot overwrite page 0 via write_page; use update_meta".into(),
            ));
        }
        page.update_checksum();
        let offset = self.page_disk_offset(page_id);
        if let Some(ref key) = self.encryption_key {
            let gen = self.nonce_gen.fetch_add(1, Ordering::AcqRel);
            let mut nonce = [0u8; 12];
            nonce[0..4].copy_from_slice(&page_id.to_le_bytes());
            nonce[4..12].copy_from_slice(&gen.to_le_bytes());

            let mut disk = vec![0u8; ENCRYPTED_PAGE_DISK_SIZE];
            disk[0..12].copy_from_slice(&nonce);
            disk[12..12 + PAGE_SIZE].copy_from_slice(&page.data);
            let tag = chacha20_poly1305_encrypt_in_place(
                key,
                &nonce,
                &nonce,
                &mut disk[12..12 + PAGE_SIZE],
            );
            disk[12 + PAGE_SIZE..ENCRYPTED_PAGE_DISK_SIZE].copy_from_slice(&tag);
            Ok((page_id, offset, disk))
        } else {
            Ok((page_id, offset, page.data.to_vec()))
        }
    }

    /// Opens a streaming Doublewrite Buffer session that keeps peak RAM bounded (<= 2 MiB)
    /// while reusing the persistent `.dtdwb` file handle across checkpoints (ZERO create/unlink churn!).
    /// There may be only one at a time.
    ///
    /// A crash at any point either leaves `.dtdb` untouched or replays the complete `.dtdwb` on reopen.
    pub fn begin_doublewrite_stream(self: &Arc<Self>) -> Result<DoublewriteStream> {
        let mut guard = self.dwb_lock.lock().unwrap();
        self.ensure_dwb_file_open(&mut guard)?;
        {
            let f = guard.file.as_mut().unwrap();
            f.seek(SeekFrom::Start(0))?;
            f.write_all(&[0u8; DWB_HEADER_LEN])?;
        }
        Ok(DoublewriteStream {
            pager: self.clone(),
            state: std::mem::take(&mut *guard),
            total_count: 0,
            written_len: DWB_HEADER_LEN as u64,
            places: Vec::new(),
            stage_buf: Vec::new(),
            committed: false,
        })
    }

    /// Writes prepared CRC32C/AEAD frames directly to `.dtdb` without intermediate doublewrite `fsync`.
    /// Used ONLY for buffer-pool eviction under `SyncMode::Normal` (where durability fsync happens at
    /// `checkpoint()`, matching SQLite `WAL + synchronous=NORMAL`).
    pub fn write_prepared_direct(&self, frames: &[(PageId, u64, Vec<u8>)]) -> Result<()> {
        if frames.is_empty() {
            return Ok(());
        }
        let _dwb = self.dwb_lock.lock().unwrap();
        let mut pages = PageRunWriter::new(self);
        for (pid, offset, payload) in frames {
            if *pid == 0 || *offset < PAGE_SIZE as u64 {
                return Err(DovetailError::InvalidArgument(
                    "Invalid page 0 target in direct batch write".into(),
                ));
            }
            pages.write(payload, *offset)?;
        }
        pages.finish()
    }

    /// Writes to places of the file and waits until the disk has everything.
    ///
    /// When Windows syncs a file, it brings one place after the other to the disk, and commits wait behind
    /// each of them. So all are written through to the disk at the same time there, which takes a sixth of
    /// the time for the pages of a checkpoint.
    fn write_and_sync(&self, places: &[(u64, Vec<u8>)]) -> Result<()> {
        let written = |bytes: &[u8]| _ = self.bytes_written.fetch_add(bytes.len() as u64, Ordering::Relaxed);
        #[cfg(test)]
        self.places_written.fetch_add(places.len() as u64, Ordering::Relaxed);
        let writers = if cfg!(windows) && places.len() > 1 { self.writers() } else { &[] };
        if writers.is_empty() {
            for (offset, bytes) in places {
                write_all_at(&self.file, bytes, *offset)?;
                written(bytes);
            }
            return self.sync();
        }
        std::thread::scope(|scope| {
            let mut threads = Vec::with_capacity(writers.len());
            for (i, file) in writers.iter().enumerate().take(places.len()) {
                let write = move || -> Result<()> {
                    for (offset, bytes) in places.iter().skip(i).step_by(writers.len()) {
                        write_all_at(file, bytes, *offset)?;
                        written(bytes);
                    }
                    Ok(())
                };
                threads.push(std::thread::Builder::new().spawn_scoped(scope, write)?);
            }
            threads.into_iter().try_for_each(|thread| thread.join().expect("does not panic"))
        })?;
        // The disk may still have some of it only in its own cache.
        self.sync()
    }

    /// None if the file cannot be opened that often.
    fn writers(&self) -> &[File] {
        self.writers.get_or_init(|| {
            let mut options = OpenOptions::new();
            options.read(true).write(true);
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                const FILE_FLAG_WRITE_THROUGH: u32 = 0x8000_0000;
                options.custom_flags(FILE_FLAG_WRITE_THROUGH);
            }
            (0..WRITERS).map(|_| options.open(&self.path)).collect::<std::io::Result<_>>().unwrap_or_default()
        })
    }

    /// Updates the page's CRC32C checksum, encrypts with ChaCha20-Poly1305 if enabled,
    /// and writes it via positional I/O.
    pub fn write_page(&self, page_id: PageId, page: &mut Page) -> Result<()> {
        let (_, offset, payload) = self.prepare_disk_frame(page_id, page)?;
        write_all_at(&self.file, &payload, offset)?;
        Ok(())
    }

    /// Allocates a new page ID (reusing the free list first, otherwise advancing page_count in memory).
    /// Zero disk I/O on fresh allocation; the page is initialized directly in the BufferPool and
    /// written on eviction or checkpoint.
    pub fn allocate_page(&self) -> Result<PageId> {
        let mut meta = self.meta.lock().unwrap();
        if meta.free_list_head != 0 {
            let reused_id = meta.free_list_head;
            let mut page = Page::new();
            match self.read_page(reused_id, &mut page) {
                Ok(()) if page.page_type() == Some(PageType::Free) => {
                    meta.free_list_head = page.next_page_id();
                    return Ok(reused_id);
                }
                Err(e @ DovetailError::Io(_)) => return Err(e),
                // Files of early versions can list pages that are in use, after a crash during a
                // checkpoint. The rest of such a list stays unused until the next `VACUUM`.
                _ => meta.free_list_head = 0,
            }
        }

        let new_id = meta.page_count;
        meta.page_count = meta
            .page_count
            .checked_add(1)
            .ok_or_else(|| DovetailError::OutOfBounds("Max page count reached".into()))?;
        Ok(new_id)
    }

    /// Persists the current MetaHeader to the next alternating A/B slot in Page 0.
    pub fn flush_meta(&self) -> Result<()> {
        let mut meta = self.meta.lock().unwrap();
        self.write_meta_slot_locked(&mut meta)?;
        Ok(())
    }

    /// Returns a page to the intrusive on-disk free list.
    pub fn free_page(&self, page_id: PageId) -> Result<()> {
        if page_id == 0 {
            return Err(DovetailError::InvalidArgument(
                "Cannot free meta page 0".into(),
            ));
        }
        let mut meta = self.meta.lock().unwrap();
        let mut page = Page::new();
        page.init(page_id, PageType::Free);
        page.set_next_page_id(meta.free_list_head);
        self.write_page(page_id, &mut page)?;

        meta.free_list_head = page_id;
        self.write_meta_slot_locked(&mut meta)?;
        Ok(())
    }

    /// Returns pages to the free list of the file. Nothing in the file may refer to them anymore.
    ///
    /// Others can take pages from the list meanwhile, so only the last step holds the lock. `pace` is called
    /// now and then with the number of pages that are written.
    pub fn free_pages(&self, ids: &[PageId], pace: &mut dyn FnMut(usize)) -> Result<()> {
        // Pages next to each other are one write, now and when they are used again.
        let mut ids = ids.to_vec();
        ids.sort_unstable();
        let Some((&last, rest)) = ids.split_last() else { return Ok(()) };
        let free_page = |id: PageId, next: PageId| {
            let mut page = Page::new();
            page.init(id, PageType::Free);
            page.set_next_page_id(next);
            page
        };
        let mut pages = PageRuns::default();
        for (i, (&id, &next)) in rest.iter().zip(&ids[1..]).enumerate() {
            let (_, offset, payload) = self.prepare_disk_frame(id, &mut free_page(id, next))?;
            pages.push(&payload, offset);
            if i % PAGES_PER_SYNC == PAGES_PER_SYNC - 1 {
                self.write_and_sync(&pages.take())?;
                pace(i + 1);
            }
        }
        self.write_and_sync(&pages.take())?;
        {
            let mut meta = self.meta.lock().unwrap();
            // If only the header reaches the disk, this page is not a free one and ends the list.
            self.write_page(last, &mut free_page(last, meta.free_list_head))?;
            meta.free_list_head = ids[0];
            self.write_meta_slot_locked(&mut meta)?;
        }
        self.sync()
    }

    /// Re-reads Page 0 directly from disk and verifies that at least one A/B meta slot
    /// passes CRC32C, magic, version, and (if encrypted) AEAD key verification.
    pub fn verify_meta_on_disk(&self) -> Result<()> {
        let mut page = Page::new();
        read_exact_at(&self.file, &mut page.data, 0)?;
        let _ = MetaHeader::decode(&page, self.encryption_key.as_ref())?;
        Ok(())
    }

    /// Another handle to the database file. It costs less than opening the file again, which on
    /// Windows can make a virus scanner read all of it.
    pub fn try_clone_file(&self) -> Result<File> {
        Ok(self.file.try_clone()?)
    }

    pub fn sync(&self) -> Result<()> {
        self.file.sync_data()?;
        self.sync_calls.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Replaces the open `.dtdb` file contents in-place from a freshly compacted database file,
    /// truncates `.dtdb` to the new smaller size (`set_len`), fsyncs, and reloads `MetaHeader`.
    /// Works seamlessly on both Windows (where open files cannot be unlinked/renamed over) and Linux!
    pub fn replace_with_compacted_file(&self, mut src: File) -> Result<MetaHeader> {
        let _dwb = self.dwb_lock.lock().unwrap();
        src.seek(SeekFrom::Start(0))?;
        let new_len = src.metadata()?.len();
        if new_len < PAGE_SIZE as u64 {
            return Err(DovetailError::Corruption(
                "Compacted database file is smaller than 1 page".into(),
            ));
        }

        let mut buf = vec![0u8; 256 * 1024]; // 256 KiB streaming copy buffer
        let mut offset = 0u64;
        loop {
            let n = src.read(&mut buf)?;
            if n == 0 {
                break;
            }
            write_all_at(&self.file, &buf[..n], offset)?;
            offset += n as u64;
            dovetail_common::failpoint::check("vacuum_mid_rebuild");
        }
        self.file.set_len(new_len)?;
        self.file.sync_data()?;

        let mut page0 = Page::new();
        read_exact_at(&self.file, &mut page0.data, 0)?;
        let new_meta = MetaHeader::decode(&page0, self.encryption_key.as_ref())?;
        *self.meta.lock().unwrap() = new_meta.clone();
        Ok(new_meta)
    }
}

impl Drop for Pager {
    fn drop(&mut self) {
        if self.read_only {
            return;
        }
        let mut dwb = self.dwb_lock.lock().unwrap();
        let active_flush = dwb.active_flush;
        // Close handle before removing on Windows; leave intact if a crash hook aborted mid-flush!
        dwb.for_sync = None;
        let had_file = dwb.file.take().is_some();
        drop(dwb);
        if had_file && !active_flush {
            let _ = std::fs::remove_file(Self::doublewrite_path_for(&self.path));
        }
    }
}

/// Collects pages for `Pager::write_and_sync`, those that lie next to each other as one place.
#[derive(Default)]
struct PageRuns(Vec<(u64, Vec<u8>)>);

impl PageRuns {
    fn push(&mut self, payload: &[u8], offset: u64) {
        match self.0.last_mut() {
            Some((start, run)) if *start + run.len() as u64 == offset && run.len() + payload.len() <= PageRunWriter::MAX_RUN => {
                run.extend_from_slice(payload);
            }
            _ => self.0.push((offset, payload.to_vec())),
        }
    }

    fn take(&mut self) -> Vec<(u64, Vec<u8>)> {
        std::mem::take(&mut self.0)
    }
}

/// Writes pages to the database file, those that lie next to each other with one call.
struct PageRunWriter<'a> {
    pager: &'a Pager,
    offset: u64,
    run: Vec<u8>,
}

impl<'a> PageRunWriter<'a> {
    const MAX_RUN: usize = 512 * 1024;

    fn new(pager: &'a Pager) -> Self {
        Self { pager, offset: 0, run: Vec::new() }
    }

    fn write(&mut self, payload: &[u8], offset: u64) -> Result<()> {
        if self.offset + self.run.len() as u64 != offset
            || self.run.len() + payload.len() > Self::MAX_RUN
        {
            self.finish()?;
            self.offset = offset;
        }
        self.run.extend_from_slice(payload);
        Ok(())
    }

    /// Has to be called after the last page.
    fn finish(&mut self) -> Result<()> {
        if !self.run.is_empty() {
            write_all_at(&self.pager.file, &self.run, self.offset)?;
            self.pager
                .bytes_written
                .fetch_add(self.run.len() as u64, Ordering::Relaxed);
            self.run.clear();
        }
        Ok(())
    }
}

/// Streaming Doublewrite Buffer batch writer keeping RAM bounded (<= 2 MiB) while reusing
/// the persistent `.dtdwb` file handle (ZERO create/unlink churn across checkpoints).
pub struct DoublewriteStream {
    pager: Arc<Pager>,
    /// Taken from the pager, and given back at the end.
    state: DwbState,
    total_count: u32,
    written_len: u64,
    /// Where each page belongs in `.dtdb`, and where its copy is in `.dtdwb`.
    places: Vec<(u64, u64)>,
    stage_buf: Vec<u8>,
    committed: bool,
}

impl DoublewriteStream {
    /// Another handle to `.dtdwb`, to sync it while others write.
    pub fn file(&self) -> Arc<File> {
        self.state.for_sync.clone().expect("opened at the start")
    }

    pub fn push_chunk(&mut self, frames: &[(PageId, u64, Vec<u8>)]) -> Result<()> {
        if frames.is_empty() {
            return Ok(());
        }
        let total_payload_bytes: usize = frames.iter().map(|(_, _, p)| p.len()).sum();
        let need = frames.len() * DWB_RECORD_HDR_LEN + total_payload_bytes;
        self.stage_buf.clear();
        self.stage_buf.reserve(need);

        for (pid, offset, payload) in frames {
            if *pid == 0 || *offset < PAGE_SIZE as u64 {
                return Err(DovetailError::InvalidArgument(
                    "Invalid page 0 target in doublewrite batch".into(),
                ));
            }
            self.stage_buf.extend_from_slice(&pid.to_le_bytes());
            self.stage_buf.extend_from_slice(&offset.to_le_bytes());
            self.stage_buf.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            self.stage_buf.extend_from_slice(&crc32c(payload).to_le_bytes());
            self.places.push((*offset, self.written_len + self.stage_buf.len() as u64));
            self.stage_buf.extend_from_slice(payload);
        }
        let f = self.state.file.as_mut().unwrap();
        f.write_all(&self.stage_buf)?;
        dovetail_common::failpoint::check("dwb_mid_write");
        self.written_len += self.stage_buf.len() as u64;
        self.pager
            .dwb_bytes_written
            .fetch_add(self.stage_buf.len() as u64, Ordering::Relaxed);
        self.total_count = self.total_count.saturating_add(frames.len() as u32);
        Ok(())
    }

    /// Writes the pages to `.dtdb`, and `meta` as part of the batch. `pace` is called now and then with the
    /// number of pages that are there.
    pub fn commit(mut self, meta: &MetaHeader, pace: &mut dyn FnMut(usize)) -> Result<()> {
        self.committed = true;
        let meta = self.pager.next_generation(meta);
        if self.total_count == 0 {
            Pager::invalidate_dwb_file(&mut self.state, self.written_len);
            self.pager.install_meta(&meta)?;
            self.pager.file.sync_data()?;
            self.pager.sync_calls.fetch_add(1, Ordering::Relaxed);
            return Ok(());
        }
        // Finalize `.dtdwb` with footer + real 16-byte header and ONE fsync!
        {
            let dwb_file = self.state.file.as_mut().unwrap();
            let mut end = Vec::new();
            self.pager.push_meta_record(&meta, &mut end);
            end.extend_from_slice(DWB_FOOTER);
            dwb_file.write_all(&end)?;
            self.written_len += end.len() as u64;
            let mut hdr = [0u8; DWB_HEADER_LEN];
            hdr[0..8].copy_from_slice(DWB_MAGIC);
            hdr[8..12].copy_from_slice(&(self.total_count + 1).to_le_bytes());
            let hdr_crc = crc32c(&hdr[0..12]);
            hdr[12..16].copy_from_slice(&hdr_crc.to_le_bytes());
            dwb_file.seek(SeekFrom::Start(0))?;
            dwb_file.write_all(&hdr)?;
            dwb_file.sync_data()?;
            self.pager.sync_calls.fetch_add(1, Ordering::Relaxed);
        }
        self.state.active_flush = true;

        // Copies of writers that changed a page meanwhile lie anywhere between the others. In the order of
        // `.dtdb`, neighbours are one write, and the number of writes is what most disks limit.
        let mut places = std::mem::take(&mut self.places);
        places.sort_unstable();
        {
            let dwb_file = self.state.file.as_ref().unwrap();
            let plen = if self.pager.encryption_key.is_some() { ENCRYPTED_PAGE_DISK_SIZE } else { PAGE_SIZE };
            let mut payload = vec![0; plen];
            let mut pages = PageRuns::default();
            for (i, &(offset, copy)) in places.iter().enumerate() {
                if i > 0 && i % PAGES_PER_SYNC == 0 {
                    self.pager.write_and_sync(&pages.take())?;
                    pace(i);
                }
                read_exact_at(dwb_file, &mut payload, copy)?;
                #[cfg(feature = "failpoints")]
                if dovetail_common::failpoint::is_armed("dwb_after_sync_mid_data_flush") && plen >= 4096 {
                    // Simulate a torn half-written data page in `.dtdb` while `.dtdwb` is synced!
                    let torn = vec![0xA5u8; 4096];
                    let _ = write_all_at(&self.pager.file, &torn, offset);
                    let _ = self.pager.file.sync_data();
                    dovetail_common::failpoint::check("dwb_after_sync_mid_data_flush");
                }
                pages.push(&payload, offset);
            }
            self.pager.write_and_sync(&pages.take())?;
        }
        self.pager.install_meta(&meta)?;
        self.pager.file.sync_data()?;
        self.pager.sync_calls.fetch_add(1, Ordering::Relaxed);
        Pager::invalidate_dwb_file(&mut self.state, self.written_len);
        Ok(())
    }
}

impl Drop for DoublewriteStream {
    fn drop(&mut self) {
        if !self.committed {
            // Uncommitted partial stream (no valid header/footer) — invalidate header cleanly.
            Pager::invalidate_dwb_file(&mut self.state, self.written_len);
        }
        *self.pager.dwb_lock.lock().unwrap_or_else(|e| e.into_inner()) = std::mem::take(&mut self.state);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Single pages, neighbours and more of them than fit in one run, in a file that grows.
    #[test]
    fn pages_written_at_the_same_time_arrive_at_their_places() {
        let path = std::env::temp_dir().join(format!("dovetail_places_{}.dtdb", std::process::id()));
        for key in [None, Some([7; 32])] {
            let _ = std::fs::remove_file(&path);
            let pager = Pager::open_with_key(&path, key).unwrap();
            let ids: Vec<PageId> = (1..400).filter(|id| id % 3 == 0 || (100..180).contains(id)).collect();
            let mut runs = PageRuns::default();
            for &id in &ids {
                let mut page = Page::new();
                page.init(id, PageType::BTreeLeaf);
                page.data[PAGE_SIZE - 4..].copy_from_slice(&id.to_le_bytes());
                let (_, offset, payload) = pager.prepare_disk_frame(id, &mut page).unwrap();
                runs.push(&payload, offset);
            }
            let runs = runs.take();
            assert!(runs.len() < ids.len() && runs.iter().all(|(_, run)| run.len() <= PageRunWriter::MAX_RUN));
            pager.write_and_sync(&runs).unwrap();
            assert_eq!(pager.writers.get().map_or(0, Vec::len), if cfg!(windows) { WRITERS } else { 0 });
            for &id in &ids {
                let mut page = Page::new();
                pager.read_page(id, &mut page).unwrap();
                assert_eq!(page.data[PAGE_SIZE - 4..], id.to_le_bytes());
            }
        }
        let _ = std::fs::remove_file(&path);
    }

    /// Writers save pages in any order, and they are given back in any order.
    #[test]
    fn neighbours_are_one_write_in_whatever_order_they_come() {
        let path = std::env::temp_dir().join(format!("dovetail_order_{}.dtdb", std::process::id()));
        for key in [None, Some([7; 32])] {
            let _ = std::fs::remove_file(&path);
            let pager = Arc::new(Pager::open_with_key(&path, key).unwrap());
            let count = 4 * PAGES_PER_SYNC as u32;
            let ids: Vec<PageId> = (0..count).map(|_| pager.allocate_page().unwrap()).collect();
            // Every place once, as 7 is no divisor of the count.
            let mixed: Vec<PageId> = (0..count).map(|i| ids[(i * 7 % count) as usize]).collect();
            let mut stream = pager.begin_doublewrite_stream().unwrap();
            for part in mixed.chunks(50) {
                let frames: Vec<_> = part.iter().map(|&id| {
                    let mut page = Page::new();
                    page.init(id, PageType::BTreeLeaf);
                    page.data[PAGE_SIZE - 4..].copy_from_slice(&id.to_le_bytes());
                    pager.prepare_disk_frame(id, &mut page).unwrap()
                }).collect();
                stream.push_chunk(&frames).unwrap();
            }
            stream.commit(&pager.meta_snapshot(), &mut |_| ()).unwrap();
            // A run has an end after so many bytes as well.
            assert!(pager.places_written.swap(0, Ordering::Relaxed) <= 5 * 4);
            for &id in &ids {
                let mut page = Page::new();
                pager.read_page(id, &mut page).unwrap();
                assert_eq!(page.data[PAGE_SIZE - 4..], id.to_le_bytes());
            }
            pager.free_pages(&mixed, &mut |_| ()).unwrap();
            assert!(pager.places_written.load(Ordering::Relaxed) <= 5 * 4);
            let again: Vec<PageId> = (0..count).map(|_| pager.allocate_page().unwrap()).collect();
            assert_eq!(again, ids);
        }
        let _ = std::fs::remove_file(&path);
    }

    /// Calls on one opened file run one after the other on Windows, so those that must not wait for a sync
    /// need their own. There, a read moves the position of the opened file it uses.
    #[cfg(windows)]
    #[test]
    fn reads_and_syncs_use_different_opened_files() {
        let path = std::env::temp_dir().join(format!("dovetail_handles_{}.dtdb", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let pager = Arc::new(Pager::open(&path).unwrap());
        let id = pager.allocate_page().unwrap();
        pager.write_page(id, &mut Page::new()).unwrap();
        (&pager.file).seek(SeekFrom::Start(0)).unwrap();
        pager.read_page(id, &mut Page::new()).unwrap();
        assert_eq!((&pager.file).stream_position().unwrap(), 0);

        let mut stream = pager.begin_doublewrite_stream().unwrap();
        let end = stream.state.file.as_mut().unwrap().stream_position().unwrap();
        (&*stream.file()).seek(SeekFrom::Start(end + 100)).unwrap();
        assert_eq!(stream.state.file.as_mut().unwrap().stream_position().unwrap(), end);
        drop(stream);
        drop(pager);
        assert!(!Pager::doublewrite_path_for(&path).exists());
        std::fs::remove_file(&path).unwrap();
    }
}
