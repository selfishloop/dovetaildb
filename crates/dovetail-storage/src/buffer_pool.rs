use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::hash::{BuildHasherDefault, Hasher};
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard};

#[cfg(unix)]
fn spill_write_all_at(file: &File, mut buf: &[u8], mut offset: u64) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    while !buf.is_empty() {
        let n = file.write_at(buf, offset)?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "failed to write spill page",
            ));
        }
        buf = &buf[n..];
        offset += n as u64;
    }
    Ok(())
}

#[cfg(windows)]
fn spill_write_all_at(file: &File, mut buf: &[u8], mut offset: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = file.seek_write(buf, offset)?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "failed to write spill page",
            ));
        }
        buf = &buf[n..];
        offset += n as u64;
    }
    Ok(())
}

#[cfg(unix)]
fn spill_read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    while !buf.is_empty() {
        let n = file.read_at(buf, offset)?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "unexpected EOF reading spill page",
            ));
        }
        let tmp = buf;
        buf = &mut tmp[n..];
        offset += n as u64;
    }
    Ok(())
}

#[cfg(windows)]
fn spill_read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = file.seek_read(buf, offset)?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "unexpected EOF reading spill page",
            ));
        }
        let tmp = buf;
        buf = &mut tmp[n..];
        offset += n as u64;
    }
    Ok(())
}

use dovetail_common::{DovetailError, PageId, Result, INVALID_PAGE_ID};

use crate::page::{Page, PageType, PAGE_SIZE};
use crate::pager::Pager;

const PAGE_TABLE_SHARDS: usize = 64;

#[derive(Default)]
struct PageIdHasher(u64);

impl Hasher for PageIdHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0.rotate_left(5) ^ (b as u64)).wrapping_mul(0x517C_C1B7_2722_0A95);
        }
    }
    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.0 = (i as u64).wrapping_mul(0x517C_C1B7_2722_0A95);
    }
}

type PageTableMap = HashMap<PageId, usize, BuildHasherDefault<PageIdHasher>>;

#[inline]
fn shard_index(page_id: PageId) -> usize {
    // Fibonacci hashing mix for uniform shard distribution.
    ((page_id.wrapping_mul(0x9E37_79B9)) as usize) & (PAGE_TABLE_SHARDS - 1)
}

const QUEUE_NONE: u8 = 0;
const QUEUE_SMALL: u8 = 1;
const QUEUE_MAIN: u8 = 2;

struct BufferFrame {
    page_id: AtomicU32,
    pin_count: AtomicU32,
    dirty: AtomicBool,
    /// S3-FIFO capped 2-bit access frequency (0..=3).
    freq: AtomicU8,
    queue: AtomicU8,
    /// Monotonically increasing version for Optimistic Lock Coupling (OLC) readers.
    version: AtomicU64,
    /// NO-STEAL guard: if equal to `BufferPool::committed_epoch` while `active_write_txns > 0`,
    /// this dirty page holds uncommitted modifications and MUST NOT be evicted or flushed to `.dtdb`.
    uncommitted_epoch: AtomicU64,
    /// Lazily heap-allocated 16KB page buffer (avoids reserving 64 MiB upfront for small databases).
    page: RwLock<Option<Box<Page>>>,
}

impl BufferFrame {
    fn new() -> Self {
        Self {
            page_id: AtomicU32::new(INVALID_PAGE_ID),
            pin_count: AtomicU32::new(0),
            dirty: AtomicBool::new(false),
            freq: AtomicU8::new(0),
            queue: AtomicU8::new(QUEUE_NONE),
            version: AtomicU64::new(0),
            uncommitted_epoch: AtomicU64::new(0),
            page: RwLock::new(None),
        }
    }

    #[inline]
    fn record_hit(&self) {
        // Relaxed CAS-free saturating increment up to 3 (standard S3-FIFO 2-bit counter).
        let f = self.freq.load(Ordering::Relaxed);
        if f < 3 {
            self.freq.store(f + 1, Ordering::Relaxed);
        }
    }
}

/// Private temporary spill file (`<db>.dtspill`) for uncommitted dirty pages when a single
/// explicit transaction dirties more pages than `buffer_pool_pages`.
///
/// Preserves strict NO-STEAL on `.dtdb` (zero uncommitted bytes ever reach `.dtdb` before COMMIT)
/// while keeping RAM strictly bounded and eliminating `BufferPoolFull` errors on large transactions!
struct UncommittedSpillStore {
    path: PathBuf,
    file: Option<File>,
    /// `page_id -> (slot_idx, uncommitted_epoch)`
    slots: HashMap<PageId, (u64, u64)>,
    free_slots: Vec<u64>,
    next_slot: u64,
}

impl UncommittedSpillStore {
    fn new(db_path: &Path) -> Self {
        let mut s = db_path.as_os_str().to_os_string();
        s.push(".dtspill");
        let path = PathBuf::from(s);
        // Crash recovery: discard any orphaned spill file from a crashed process.
        let _ = std::fs::remove_file(&path);
        Self {
            path,
            file: None,
            slots: HashMap::new(),
            free_slots: Vec::new(),
            next_slot: 0,
        }
    }

    fn ensure_file(&mut self) -> Result<&mut File> {
        if self.file.is_none() {
            let f = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(&self.path)?;
            self.file = Some(f);
        }
        Ok(self.file.as_mut().unwrap())
    }

    fn spill_page(&mut self, pid: PageId, epoch: u64, page: &Page) -> Result<()> {
        let slot = if let Some((existing_slot, _)) = self.slots.get(&pid).copied() {
            existing_slot
        } else if let Some(reused) = self.free_slots.pop() {
            reused
        } else {
            let s = self.next_slot;
            self.next_slot += 1;
            s
        };
        let offset = slot * (PAGE_SIZE as u64);
        let f = self.ensure_file()?;
        spill_write_all_at(f, &page.data, offset)?;
        self.slots.insert(pid, (slot, epoch));
        Ok(())
    }

    /// Reads and removes a spilled page from `.dtspill` if present, returning `Some(spill_epoch)`.
    fn take_page(&mut self, pid: PageId, page: &mut Page) -> Result<Option<u64>> {
        let Some((slot, epoch)) = self.slots.remove(&pid) else {
            return Ok(None);
        };
        let offset = slot * (PAGE_SIZE as u64);
        if let Some(ref f) = self.file {
            spill_read_exact_at(f, &mut page.data, offset)?;
        }
        self.free_slots.push(slot);
        if self.slots.is_empty() {
            self.reset_file();
        }
        Ok(Some(epoch))
    }

    fn remove_if_present(&mut self, pid: PageId) {
        if let Some((slot, _)) = self.slots.remove(&pid) {
            self.free_slots.push(slot);
            if self.slots.is_empty() {
                self.reset_file();
            }
        }
    }

    fn reset_file(&mut self) {
        self.file = None;
        self.slots.clear();
        self.free_slots.clear();
        self.next_slot = 0;
        let _ = std::fs::remove_file(&self.path);
    }
}

impl Drop for UncommittedSpillStore {
    fn drop(&mut self) {
        self.reset_file();
    }
}

/// Scan-resistant S3-FIFO Eviction State (SOSP '23).
///
/// - `small` (10% of frames): newly admitted pages enter here. One-hit scan pages are evicted
///   directly from `small` into `ghost` without polluting `main`.
/// - `main` (90% of frames): hot pages promoted from `small` (freq > 0) or re-admitted from `ghost`.
struct S3FifoState {
    free_frames: Vec<usize>,
    small: VecDeque<usize>,
    main: VecDeque<usize>,
    ghost_order: VecDeque<PageId>,
    ghost_set: HashSet<PageId>,
    small_target: usize,
    ghost_capacity: usize,
    spill: UncommittedSpillStore,
}

impl S3FifoState {
    fn new(capacity: usize, db_path: &Path) -> Self {
        let small_target = (capacity / 10).max(1);
        let ghost_capacity = capacity.max(16);
        let mut free_frames = Vec::with_capacity(capacity);
        for id in (0..capacity).rev() {
            free_frames.push(id);
        }
        Self {
            free_frames,
            small: VecDeque::with_capacity(small_target + 2),
            main: VecDeque::with_capacity(capacity),
            ghost_order: VecDeque::with_capacity(ghost_capacity),
            ghost_set: HashSet::with_capacity(ghost_capacity),
            small_target,
            ghost_capacity,
            spill: UncommittedSpillStore::new(db_path),
        }
    }

    /// Fallback victim selector used ONLY when every resident frame is uncommitted-dirty or pinned:
    /// selects a cold unpinned uncommitted frame to spill safely into `<db>.dtspill` (never `.dtdb`),
    /// respecting S3-FIFO frequency counters so hot B+Tree root/internal nodes stay resident in RAM!
    fn select_unpinned_for_spill(&mut self, frames: &[BufferFrame]) -> Option<usize> {
        let max_probes = ((self.small.len() + self.main.len()) * 4).max(16);
        let mut small_skips = 0usize;
        let mut main_skips = 0usize;
        for _ in 0..max_probes {
            if small_skips >= self.small.len() && main_skips >= self.main.len() {
                break;
            }
            let prefer_small = (self.small.len() >= self.small_target
                && small_skips < self.small.len())
                || self.main.is_empty();
            if prefer_small {
                if let Some(fid) = self.small.pop_front() {
                    let frame = &frames[fid];
                    if frame.pin_count.load(Ordering::Acquire) > 0 {
                        self.small.push_back(fid);
                        small_skips += 1;
                        continue;
                    }
                    small_skips = 0;
                    let freq = frame.freq.load(Ordering::Relaxed);
                    if freq > 0 {
                        frame.freq.store(0, Ordering::Relaxed);
                        frame.queue.store(QUEUE_MAIN, Ordering::Relaxed);
                        self.main.push_back(fid);
                    } else {
                        frame.queue.store(QUEUE_NONE, Ordering::Relaxed);
                        return Some(fid);
                    }
                }
            } else if let Some(fid) = self.main.pop_front() {
                let frame = &frames[fid];
                if frame.pin_count.load(Ordering::Acquire) > 0 {
                    self.main.push_back(fid);
                    main_skips += 1;
                    continue;
                }
                main_skips = 0;
                let freq = frame.freq.load(Ordering::Relaxed);
                if freq > 0 {
                    frame.freq.store(freq - 1, Ordering::Relaxed);
                    self.main.push_back(fid);
                } else {
                    frame.queue.store(QUEUE_NONE, Ordering::Relaxed);
                    return Some(fid);
                }
            } else {
                break;
            }
        }
        None
    }

    fn record_ghost(&mut self, page_id: PageId) {
        if self.ghost_set.insert(page_id) {
            self.ghost_order.push_back(page_id);
            while self.ghost_order.len() > self.ghost_capacity {
                if let Some(old) = self.ghost_order.pop_front() {
                    self.ghost_set.remove(&old);
                }
            }
        }
    }

    fn take_from_ghost(&mut self, page_id: PageId) -> bool {
        self.ghost_set.remove(&page_id)
    }

    fn admit(&mut self, frame_id: usize, page_id: PageId, frames: &[BufferFrame]) {
        frames[frame_id].freq.store(0, Ordering::Relaxed);
        if self.take_from_ghost(page_id) {
            frames[frame_id].queue.store(QUEUE_MAIN, Ordering::Relaxed);
            self.main.push_back(frame_id);
        } else {
            frames[frame_id].queue.store(QUEUE_SMALL, Ordering::Relaxed);
            self.small.push_back(frame_id);
        }
    }

    /// Returns a selected but still-in-use victim to the main queue.
    fn requeue(&mut self, frame_id: usize, frames: &[BufferFrame]) {
        frames[frame_id].queue.store(QUEUE_MAIN, Ordering::Relaxed);
        self.main.push_back(frame_id);
    }

    /// Selects a victim frame with pin_count == 0 using S3-FIFO rules,
    /// enforcing NO-STEAL by never evicting a dirty page modified in the active uncommitted epoch.
    fn select_victim(
        &mut self,
        frames: &[BufferFrame],
        uncommitted_epoch: Option<u64>,
    ) -> Option<usize> {
        if let Some(free) = self.free_frames.pop() {
            return Some(free);
        }

        let max_probes = (frames.len() * 4).max(16);
        let mut small_skips = 0usize;
        let mut main_skips = 0usize;
        for _ in 0..max_probes {
            if small_skips >= self.small.len() && main_skips >= self.main.len() {
                break;
            }
            let prefer_small = (self.small.len() >= self.small_target
                && small_skips < self.small.len())
                || (self.main.is_empty() && small_skips < self.small.len());
            if prefer_small {
                if let Some(fid) = self.small.pop_front() {
                    let frame = &frames[fid];
                    let is_uncommitted = uncommitted_epoch.map_or(false, |ep| {
                        frame.dirty.load(Ordering::Acquire)
                            && frame.uncommitted_epoch.load(Ordering::Acquire) == ep
                    });
                    if frame.pin_count.load(Ordering::Acquire) > 0 || is_uncommitted {
                        // Pinned or uncommitted (NO-STEAL): rotate back to tail of small
                        self.small.push_back(fid);
                        small_skips += 1;
                        continue;
                    }
                    small_skips = 0;
                    let freq = frame.freq.load(Ordering::Relaxed);
                    if freq > 0 {
                        // Promote to main!
                        frame.freq.store(0, Ordering::Relaxed);
                        frame.queue.store(QUEUE_MAIN, Ordering::Relaxed);
                        self.main.push_back(fid);
                    } else {
                        // One-hit scan page: evict immediately and remember in ghost!
                        let evicted_pid = frame.page_id.load(Ordering::Acquire);
                        if evicted_pid != INVALID_PAGE_ID {
                            self.record_ghost(evicted_pid);
                        }
                        frame.queue.store(QUEUE_NONE, Ordering::Relaxed);
                        return Some(fid);
                    }
                }
            } else if main_skips < self.main.len() {
                if let Some(fid) = self.main.pop_front() {
                    let frame = &frames[fid];
                    let is_uncommitted = uncommitted_epoch.map_or(false, |ep| {
                        frame.dirty.load(Ordering::Acquire)
                            && frame.uncommitted_epoch.load(Ordering::Acquire) == ep
                    });
                    if frame.pin_count.load(Ordering::Acquire) > 0 || is_uncommitted {
                        self.main.push_back(fid);
                        main_skips += 1;
                        continue;
                    }
                    main_skips = 0;
                    let freq = frame.freq.load(Ordering::Relaxed);
                    if freq > 0 {
                        frame.freq.store(freq - 1, Ordering::Relaxed);
                        self.main.push_back(fid);
                    } else {
                        frame.queue.store(QUEUE_NONE, Ordering::Relaxed);
                        return Some(fid);
                    }
                }
            } else {
                break;
            }
        }
        None
    }
}

pub struct BufferPool {
    pager: Arc<Pager>,
    frames: Vec<BufferFrame>,
    page_table: Vec<RwLock<PageTableMap>>,
    evictor: Mutex<S3FifoState>,
    pending_frees: Mutex<Vec<PageId>>,
    /// NO-STEAL tracking: number of explicit uncommitted write transactions currently open.
    active_write_txns: AtomicUsize,
    /// Monotonic epoch bumped whenever `active_write_txns` drops back to 0.
    committed_epoch: AtomicU64,
    /// When true (`SyncMode::Full`), dirty evictions flush via DoublewriteStream + 2x fsync.
    /// When false (`SyncMode::Normal`), dirty evictions write directly to OS cache and defer fsync to `checkpoint()`.
    sync_on_evict: AtomicBool,
    hits: AtomicU64,
    misses: AtomicU64,
}

#[derive(Debug, Clone, Copy)]
pub struct BufferPoolStats {
    pub capacity_frames: usize,
    pub hits: u64,
    pub misses: u64,
}

pub struct PageReadGuard<'a> {
    frame: &'a BufferFrame,
    guard: RwLockReadGuard<'a, Option<Box<Page>>>,
}

impl<'a> PageReadGuard<'a> {
    #[inline]
    pub fn version(&self) -> u64 {
        self.frame.version.load(Ordering::Acquire)
    }
}

impl<'a> Deref for PageReadGuard<'a> {
    type Target = Page;
    #[inline]
    fn deref(&self) -> &Self::Target {
        self.guard
            .as_deref()
            .expect("pinned BufferFrame must hold an initialized Page")
    }
}

impl<'a> Drop for PageReadGuard<'a> {
    fn drop(&mut self) {
        self.frame.pin_count.fetch_sub(1, Ordering::Release);
    }
}

pub struct PageWriteGuard<'a> {
    frame: &'a BufferFrame,
    guard: RwLockWriteGuard<'a, Option<Box<Page>>>,
}

impl<'a> PageWriteGuard<'a> {
    #[inline]
    pub fn mark_dirty(&self) {
        self.frame.dirty.store(true, Ordering::Release);
    }
}

impl<'a> Deref for PageWriteGuard<'a> {
    type Target = Page;
    #[inline]
    fn deref(&self) -> &Self::Target {
        self.guard
            .as_deref()
            .expect("pinned BufferFrame must hold an initialized Page")
    }
}

impl<'a> DerefMut for PageWriteGuard<'a> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.frame.dirty.store(true, Ordering::Release);
        self.guard
            .as_deref_mut()
            .expect("pinned BufferFrame must hold an initialized Page")
    }
}

impl<'a> Drop for PageWriteGuard<'a> {
    fn drop(&mut self) {
        self.frame.version.fetch_add(1, Ordering::Release);
        self.frame.pin_count.fetch_sub(1, Ordering::Release);
    }
}

impl BufferPool {
    /// Creates a new scan-resistant S3-FIFO Buffer Pool with `capacity_frames` 16KB frames.
    pub fn new(pager: Arc<Pager>, capacity_frames: usize) -> Self {
        let capacity = capacity_frames.max(4);
        let mut frames = Vec::with_capacity(capacity);
        for _ in 0..capacity {
            frames.push(BufferFrame::new());
        }
        let mut page_table = Vec::with_capacity(PAGE_TABLE_SHARDS);
        for _ in 0..PAGE_TABLE_SHARDS {
            page_table.push(RwLock::new(PageTableMap::default()));
        }
        let spill_base = pager.path().to_path_buf();
        Self {
            pager,
            frames,
            page_table,
            evictor: Mutex::new(S3FifoState::new(capacity, &spill_base)),
            pending_frees: Mutex::new(Vec::new()),
            active_write_txns: AtomicUsize::new(0),
            committed_epoch: AtomicU64::new(1),
            sync_on_evict: AtomicBool::new(true),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        }
    }

    /// Configures whether dirty-page evictions perform full doublewrite + fsync (`true` for `SyncMode::Full`)
    /// or write directly to OS page cache with fsync deferred to `checkpoint()` (`false` for `SyncMode::Normal`).
    pub fn set_sync_on_evict(&self, sync: bool) {
        self.sync_on_evict.store(sync, Ordering::Release);
    }

    /// Marks the start of an explicit uncommitted write transaction (enables NO-STEAL protection).
    #[inline]
    pub fn begin_write_txn(&self) {
        self.active_write_txns.fetch_add(1, Ordering::AcqRel);
    }

    /// Marks the end (commit or rollback) of an explicit write transaction.
    /// When the last active write transaction finishes, bumps `committed_epoch` so all dirty
    /// pages become eligible for checkpointing and eviction.
    #[inline]
    pub fn end_write_txn(&self) {
        let prev = self.active_write_txns.fetch_sub(1, Ordering::AcqRel);
        debug_assert!(
            prev > 0,
            "BufferPool::end_write_txn called without matching begin_write_txn"
        );
        if prev == 1 {
            self.committed_epoch.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// Returns true if any explicit uncommitted write transaction is currently active.
    #[inline]
    pub fn has_active_write_txns(&self) -> bool {
        self.active_write_txns.load(Ordering::Acquire) > 0
    }

    #[inline]
    fn current_uncommitted_epoch(&self) -> Option<u64> {
        if self.active_write_txns.load(Ordering::Acquire) > 0 {
            Some(self.committed_epoch.load(Ordering::Acquire))
        } else {
            None
        }
    }

    #[inline]
    fn mark_uncommitted_if_active(&self, frame: &BufferFrame) {
        if self.active_write_txns.load(Ordering::Acquire) > 0 {
            let ep = self.committed_epoch.load(Ordering::Acquire);
            frame.uncommitted_epoch.store(ep, Ordering::Release);
        }
    }

    pub fn pager(&self) -> &Arc<Pager> {
        &self.pager
    }

    pub fn stats(&self) -> BufferPoolStats {
        BufferPoolStats {
            capacity_frames: self.frames.len(),
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
        }
    }

    /// Counts buffer pool frames currently occupied by a valid page.
    pub fn used_frames(&self) -> usize {
        self.frames
            .iter()
            .filter(|f| f.page_id.load(Ordering::Relaxed) != INVALID_PAGE_ID)
            .count()
    }

    /// If `page_id` is NOT dirty in RAM, re-reads it directly from `.dtdb` on disk to detect
    /// silent bit-rot or tampering (CRC32C + ChaCha20-Poly1305 AEAD), even when cached warm in RAM.
    pub fn verify_page_on_disk_if_clean(&self, page_id: PageId) -> Result<()> {
        let shard = shard_index(page_id);
        let is_dirty = {
            let map = self.page_table[shard].read().unwrap();
            if let Some(&fid) = map.get(&page_id) {
                let frame = &self.frames[fid];
                frame.page_id.load(Ordering::Acquire) == page_id
                    && frame.dirty.load(Ordering::Acquire)
            } else {
                false
            }
        };
        if is_dirty {
            return Ok(());
        }
        let mut tmp = Page::new();
        self.pager.read_page(page_id, &mut tmp)
    }

    /// Selects a victim frame, saves its dirty contents to `.dtspill`, and returns it pinned and unmapped.
    ///
    /// `select_victim` only observes `pin_count == 0`; a page-table hit can still pin the frame before
    /// it is unmapped. Hits pin under the shard read lock, so re-checking the pin count under the shard
    /// WRITE lock and unmapping in that same critical section makes the claim atomic. Without this the
    /// late pinner would keep using a frame that is being refilled with a different page.
    fn claim_victim_frame(&self, evictor: &mut S3FifoState) -> Result<usize> {
        for _ in 0..self.frames.len().saturating_mul(4).max(16) {
            let uncommitted_ep = self.current_uncommitted_epoch();
            let fid = match evictor.select_victim(&self.frames, uncommitted_ep) {
                Some(f) => f,
                None => evictor
                    .select_unpinned_for_spill(&self.frames)
                    .ok_or(DovetailError::BufferPoolFull)?,
            };
            let frame = &self.frames[fid];
            let old_pid = frame.page_id.load(Ordering::Acquire);
            if old_pid == INVALID_PAGE_ID {
                frame.pin_count.fetch_add(1, Ordering::AcqRel);
                return Ok(fid);
            }

            let mut old_map = self.page_table[shard_index(old_pid)].write().unwrap();
            // `try_write` also excludes `try_fetch_frame_write`, which pins without the page table
            // and re-validates `page_id` once it owns the page latch.
            let latch = if frame.pin_count.load(Ordering::Acquire) == 0 {
                frame.page.try_write().ok()
            } else {
                None
            };
            let Some(page_guard) = latch else {
                drop(old_map);
                evictor.requeue(fid, &self.frames);
                continue;
            };
            if frame.dirty.load(Ordering::Acquire) {
                // Never write evicted dirty pages to `.dtdb` before an atomic checkpoint: spill them.
                // Spill BEFORE unmapping so a failed spill leaves the only current copy reachable.
                let old_ep = frame.uncommitted_epoch.load(Ordering::Acquire);
                if let Some(page) = page_guard.as_deref() {
                    if let Err(e) = evictor.spill.spill_page(old_pid, old_ep, page) {
                        drop(page_guard);
                        drop(old_map);
                        evictor.requeue(fid, &self.frames);
                        return Err(e);
                    }
                }
                frame.dirty.store(false, Ordering::Release);
            }
            old_map.remove(&old_pid);
            frame.page_id.store(INVALID_PAGE_ID, Ordering::Release);
            frame.pin_count.fetch_add(1, Ordering::AcqRel);
            return Ok(fid);
        }
        Err(DovetailError::BufferPoolFull)
    }

    /// Pins a page in the buffer pool (loading from disk on cache miss) and returns its frame id.
    fn pin_page(&self, page_id: PageId) -> Result<usize> {
        if page_id == INVALID_PAGE_ID {
            return Err(DovetailError::InvalidArgument(
                "Cannot fetch INVALID_PAGE_ID (0)".into(),
            ));
        }

        // Fast path: sharded read-lock lookup
        let shard = shard_index(page_id);
        {
            let map = self.page_table[shard].read().unwrap();
            if let Some(&fid) = map.get(&page_id) {
                let frame = &self.frames[fid];
                frame.pin_count.fetch_add(1, Ordering::AcqRel);
                if frame.page_id.load(Ordering::Acquire) == page_id {
                    frame.record_hit();
                    self.hits.fetch_add(1, Ordering::Relaxed);
                    return Ok(fid);
                }
                // Raced with eviction; unpin and fall through to slow path.
                frame.pin_count.fetch_sub(1, Ordering::Release);
            }
        }

        // Slow path: coordinate eviction and disk load.
        self.misses.fetch_add(1, Ordering::Relaxed);
        let mut evictor = self.evictor.lock().unwrap();

        // Double-check under evictor lock so two threads don't load the same page twice.
        {
            let map = self.page_table[shard].read().unwrap();
            if let Some(&fid) = map.get(&page_id) {
                let frame = &self.frames[fid];
                frame.pin_count.fetch_add(1, Ordering::AcqRel);
                frame.record_hit();
                return Ok(fid);
            }
        }

        let fid = self.claim_victim_frame(&mut evictor)?;
        let frame = &self.frames[fid];

        // Load requested page from private spill store (if spilled) or `.dtdb` on disk.
        let restored_spill_epoch = {
            let mut page_guard = frame.page.write().unwrap();
            let page = page_guard.get_or_insert_with(|| Box::new(Page::new()));
            match evictor.spill.take_page(page_id, page) {
                Ok(Some(ep)) => Some(ep),
                Ok(None) => {
                    if let Err(e) = self.pager.read_page(page_id, page) {
                        frame.page_id.store(INVALID_PAGE_ID, Ordering::Release);
                        frame.pin_count.fetch_sub(1, Ordering::Release);
                        evictor.free_frames.push(fid);
                        return Err(e);
                    }
                    None
                }
                Err(e) => {
                    frame.page_id.store(INVALID_PAGE_ID, Ordering::Release);
                    frame.pin_count.fetch_sub(1, Ordering::Release);
                    evictor.free_frames.push(fid);
                    return Err(e);
                }
            }
        };

        frame.page_id.store(page_id, Ordering::Release);
        if let Some(ep) = restored_spill_epoch {
            frame.dirty.store(true, Ordering::Release);
            frame.uncommitted_epoch.store(ep, Ordering::Release);
        } else {
            frame.dirty.store(false, Ordering::Release);
        }
        frame.version.fetch_add(1, Ordering::Release);
        evictor.admit(fid, page_id, &self.frames);

        {
            let mut map = self.page_table[shard].write().unwrap();
            map.insert(page_id, fid);
        }

        Ok(fid)
    }

    pub fn fetch_page_read(&self, page_id: PageId) -> Result<PageReadGuard<'_>> {
        let fid = self.pin_page(page_id)?;
        let frame = &self.frames[fid];
        let guard = frame.page.read().unwrap();
        Ok(PageReadGuard { frame, guard })
    }

    pub fn fetch_page_write(&self, page_id: PageId) -> Result<PageWriteGuard<'_>> {
        let fid = self.pin_page(page_id)?;
        let frame = &self.frames[fid];
        let guard = frame.page.write().unwrap();
        self.mark_uncommitted_if_active(frame);
        Ok(PageWriteGuard { frame, guard })
    }

    /// Direct O(1) frame-index write latch when caller caches `(page_id, frame_id)`.
    /// Verifies `frame.page_id == expected_page_id` under pin + write lock so eviction is 100% safe;
    /// returns `None` on cache miss / eviction so caller falls back to `fetch_page_write`.
    #[inline]
    pub fn try_fetch_frame_write(
        &self,
        frame_id: usize,
        expected_page_id: PageId,
    ) -> Option<PageWriteGuard<'_>> {
        let frame = self.frames.get(frame_id)?;
        if frame.page_id.load(Ordering::Acquire) != expected_page_id {
            return None;
        }
        frame.pin_count.fetch_add(1, Ordering::AcqRel);
        if frame.page_id.load(Ordering::Acquire) != expected_page_id {
            frame.pin_count.fetch_sub(1, Ordering::Release);
            return None;
        }
        let guard = frame.page.write().unwrap();
        if frame.page_id.load(Ordering::Acquire) != expected_page_id {
            drop(guard);
            frame.pin_count.fetch_sub(1, Ordering::Release);
            return None;
        }
        self.mark_uncommitted_if_active(frame);
        Some(PageWriteGuard { frame, guard })
    }

    /// Fetches a page with exclusive write latch and also returns its `frame_id` for O(1) hint caching.
    pub fn fetch_page_write_with_fid(&self, page_id: PageId) -> Result<(usize, PageWriteGuard<'_>)> {
        let fid = self.pin_page(page_id)?;
        let frame = &self.frames[fid];
        let guard = frame.page.write().unwrap();
        self.mark_uncommitted_if_active(frame);
        Ok((fid, PageWriteGuard { frame, guard }))
    }

    /// Allocates a brand new page directly in the buffer pool WITHOUT any disk read!
    pub fn new_page(&self, page_type: PageType) -> Result<(PageId, PageWriteGuard<'_>)> {
        let page_id = self.pager.allocate_page()?;
        let shard = shard_index(page_id);

        let fid = {
            let mut evictor = self.evictor.lock().unwrap();
            let fid = self.claim_victim_frame(&mut evictor)?;
            let frame = &self.frames[fid];

            {
                let mut page_guard = frame.page.write().unwrap();
                let page = page_guard.get_or_insert_with(|| Box::new(Page::new()));
                page.init(page_id, page_type);
            }
            frame.page_id.store(page_id, Ordering::Release);
            frame.dirty.store(true, Ordering::Release);
            self.mark_uncommitted_if_active(frame);
            frame.version.fetch_add(1, Ordering::Release);
            evictor.admit(fid, page_id, &self.frames);

            self.page_table[shard].write().unwrap().insert(page_id, fid);
            fid
        };

        let frame = &self.frames[fid];
        let guard = frame.page.write().unwrap();
        Ok((page_id, PageWriteGuard { frame, guard }))
    }

    /// Schedules a page to be returned to the on-disk free list ONLY AFTER the next safe
    /// checkpoint flushes all dirty parent B+Tree leaves (crash-safe & rollback-safe!).
    pub fn defer_free_page(&self, page_id: PageId) {
        if page_id != INVALID_PAGE_ID {
            self.pending_frees.lock().unwrap().push(page_id);
        }
    }

    /// Reclaims all deferred freed pages back to the pager's free list.
    /// Must only be called AFTER `flush_all()` has durably persisted all referencing B+Tree leaves!
    pub fn reclaim_deferred_frees(&self) -> Result<usize> {
        let to_free: Vec<PageId> = {
            let mut q = self.pending_frees.lock().unwrap();
            std::mem::take(&mut *q)
        };
        let count = to_free.len();
        for pid in to_free {
            self.free_page(pid)?;
        }
        if count > 0 {
            self.pager.sync()?;
        }
        Ok(count)
    }

    /// Removes a page from the buffer pool (if resident) without flushing it and returns it to
    /// the pager's on-disk free list for future reuse.
    pub fn free_page(&self, page_id: PageId) -> Result<()> {
        if page_id == INVALID_PAGE_ID {
            return Ok(());
        }
        let shard = shard_index(page_id);
        let removed_fid = self.page_table[shard].write().unwrap().remove(&page_id);
        if let Some(fid) = removed_fid {
            let frame = &self.frames[fid];
            if frame.page_id.load(Ordering::Acquire) == page_id {
                frame.dirty.store(false, Ordering::Release);
                frame.page_id.store(INVALID_PAGE_ID, Ordering::Release);
            }
        }
        self.evictor.lock().unwrap().spill.remove_if_present(page_id);
        self.pager.free_page(page_id)
    }

    /// Flushes an evicted dirty victim together with up to a bounded batch of the coldest
    /// unpinned committed dirty pages from S3-FIFO in a single `DoublewriteStream` cycle.
    ///
    /// Preserves full doublewrite torn-page safety, NO-STEAL semantics, and <= 2 MiB transient
    /// flush memory while amortizing NTFS/POSIX `.dtdwb` create+fsync+delete overhead by ~250-1000x
    /// when write working sets exceed the buffer pool capacity.
    #[allow(dead_code)]
    fn flush_victim_and_cold_dirty_batch(
        &self,
        evictor: &S3FifoState,
        victim_fid: usize,
        victim_pid: PageId,
    ) -> Result<()> {
        const DWB_CHUNK_PAGES: usize = 128; // <= 2 MiB transient flush RAM
        let batch_target = (self.frames.len() / 2).clamp(128, 1024);
        let uncommitted_ep = self.current_uncommitted_epoch();
        let use_doublewrite = self.sync_on_evict.load(Ordering::Acquire);

        let mut prepared = Vec::with_capacity(DWB_CHUNK_PAGES);
        let mut dwb_stream = if use_doublewrite {
            Some(self.pager.begin_doublewrite_stream()?)
        } else {
            None
        };

        // 1. Always include the evicted victim (already unmapped from page_table & exclusively pinned).
        {
            let vframe = &self.frames[victim_fid];
            let mut page_guard = vframe.page.write().unwrap();
            if let Some(page) = page_guard.as_deref_mut() {
                prepared.push(self.pager.prepare_disk_frame(victim_pid, page)?);
            }
        }

        // 2. Coalesce coldest unpinned committed dirty pages from the eviction queues.
        let mut flushed_siblings: Vec<(usize, PageId, u64)> =
            Vec::with_capacity(batch_target.saturating_sub(1));
        let mut total_queued = prepared.len();

        for &sib_fid in evictor.small.iter().chain(evictor.main.iter()) {
            if total_queued >= batch_target {
                break;
            }
            if sib_fid == victim_fid {
                continue;
            }
            let frame = &self.frames[sib_fid];
            if frame.pin_count.load(Ordering::Acquire) > 0
                || !frame.dirty.load(Ordering::Acquire)
            {
                continue;
            }
            let pid = frame.page_id.load(Ordering::Acquire);
            if pid == INVALID_PAGE_ID {
                continue;
            }
            if let Some(ep) = uncommitted_ep {
                if frame.uncommitted_epoch.load(Ordering::Acquire) == ep {
                    continue;
                }
            }
            // Non-blocking write lock so we never deadlock with concurrent page latches.
            let Ok(mut page_guard) = frame.page.try_write() else {
                continue;
            };
            if frame.page_id.load(Ordering::Acquire) != pid
                || !frame.dirty.load(Ordering::Acquire)
            {
                continue;
            }
            let ver = frame.version.load(Ordering::Acquire);
            if let Some(page) = page_guard.as_deref_mut() {
                prepared.push(self.pager.prepare_disk_frame(pid, page)?);
                flushed_siblings.push((sib_fid, pid, ver));
                total_queued += 1;
            }
            drop(page_guard);

            if prepared.len() >= DWB_CHUNK_PAGES {
                if let Some(ref mut stream) = dwb_stream {
                    stream.push_chunk(&prepared)?;
                } else {
                    self.pager.write_prepared_direct(&prepared)?;
                }
                prepared.clear();
            }
        }

        if !prepared.is_empty() {
            if let Some(ref mut stream) = dwb_stream {
                stream.push_chunk(&prepared)?;
            } else {
                self.pager.write_prepared_direct(&prepared)?;
            }
            prepared.clear();
        }
        if let Some(stream) = dwb_stream {
            stream.commit()?;
        }

        // 3. Durable on disk -> clear dirty bits (race-free via try_read + version check).
        self.frames[victim_fid]
            .dirty
            .store(false, Ordering::Release);
        for (sib_fid, pid, ver) in flushed_siblings {
            let frame = &self.frames[sib_fid];
            if let Ok(_rg) = frame.page.try_read() {
                if frame.page_id.load(Ordering::Acquire) == pid
                    && frame.version.load(Ordering::Acquire) == ver
                {
                    frame.dirty.store(false, Ordering::Release);
                }
            }
        }

        Ok(())
    }

    /// Flushes a single dirty page to disk through the Doublewrite Buffer if resident.
    pub fn flush_page(&self, page_id: PageId) -> Result<()> {
        let shard = shard_index(page_id);
        let fid = {
            let map = self.page_table[shard].read().unwrap();
            map.get(&page_id).copied()
        };
        if let Some(fid) = fid {
            let frame = &self.frames[fid];
            if frame.page_id.load(Ordering::Acquire) == page_id
                && frame.dirty.load(Ordering::Acquire)
            {
                let mut page = frame.page.write().unwrap();
                if frame.page_id.load(Ordering::Acquire) == page_id
                    && frame.dirty.load(Ordering::Acquire)
                {
                    if let Some(p) = page.as_deref_mut() {
                        self.pager.write_page_doublewritten(page_id, p)?;
                    }
                    frame.dirty.store(false, Ordering::Release);
                }
            }
        }
        Ok(())
    }

    /// Returns true if any resident frame is dirty or any spilled dirty pages are pending in `.dtspill`.
    pub fn has_dirty_pages(&self) -> bool {
        for frame in &self.frames {
            if frame.page_id.load(Ordering::Acquire) != INVALID_PAGE_ID
                && frame.dirty.load(Ordering::Acquire)
            {
                return true;
            }
        }
        !self.evictor.lock().unwrap().spill.slots.is_empty()
    }

    /// Counts currently dirty resident frames plus spilled dirty pages in `.dtspill`.
    pub fn dirty_page_count(&self) -> usize {
        let resident = self
            .frames
            .iter()
            .filter(|f| {
                f.page_id.load(Ordering::Acquire) != INVALID_PAGE_ID
                    && f.dirty.load(Ordering::Acquire)
            })
            .count();
        resident + self.evictor.lock().unwrap().spill.slots.len()
    }

    /// Returns true if deferred page frees are awaiting reclamation at checkpoint.
    pub fn has_deferred_frees(&self) -> bool {
        !self.pending_frees.lock().unwrap().is_empty()
    }

    /// Non-blocking Phase-1 pre-flush for checkpoints: flushes all currently committed dirty pages
    /// safely through `.dtdwb` -> `.dtdb` WITHOUT advancing `checkpoint_lsn` or resetting `.dtwal`,
    /// so callers do NOT need to hold `checkpoint_gate.write()` while bulk disk I/O runs!
    /// Strictly enforces NO-STEAL by re-checking `current_uncommitted_epoch()` under each page latch.
    pub fn pre_flush_committed_dirty_pages(&self) -> Result<usize> {
        const DWB_CHUNK_PAGES: usize = 128; // ~2 MiB peak flush buffer
        let mut prepared = Vec::with_capacity(DWB_CHUNK_PAGES);
        let mut dwb_stream: Option<crate::pager::DoublewriteStream<'_>> = None;
        let mut total_flushed = 0usize;

        for frame in &self.frames {
            let pid = frame.page_id.load(Ordering::Acquire);
            if pid == INVALID_PAGE_ID || !frame.dirty.load(Ordering::Acquire) {
                continue;
            }
            if let Some(ep) = self.current_uncommitted_epoch() {
                if frame.uncommitted_epoch.load(Ordering::Acquire) == ep {
                    continue;
                }
            }
            let mut page = frame.page.write().unwrap();
            if frame.page_id.load(Ordering::Acquire) == pid
                && frame.dirty.load(Ordering::Acquire)
            {
                // Re-check NO-STEAL guard under the exclusive page latch in case a concurrent
                // write transaction started and dirtied this page mid-pre-flush!
                if let Some(ep) = self.current_uncommitted_epoch() {
                    if frame.uncommitted_epoch.load(Ordering::Acquire) == ep {
                        continue;
                    }
                }
                if let Some(p) = page.as_deref_mut() {
                    let item = self.pager.prepare_disk_frame(pid, p)?;
                    frame.dirty.store(false, Ordering::Release);
                    prepared.push(item);
                    total_flushed += 1;
                }
            }
            drop(page);
            if prepared.len() >= DWB_CHUNK_PAGES {
                if dwb_stream.is_none() {
                    dwb_stream = Some(self.pager.begin_doublewrite_stream()?);
                }
                dwb_stream.as_mut().unwrap().push_chunk(&prepared)?;
                prepared.clear();
            }
        }

        // Also drain any committed spilled pages from `.dtspill`.
        {
            let mut evictor = self.evictor.lock().unwrap();
            let uncommitted_ep = self.current_uncommitted_epoch();
            let spill_pids: Vec<PageId> = evictor
                .spill
                .slots
                .iter()
                .filter(|(_, &(_, ep))| uncommitted_ep.map_or(true, |ue| ep != ue))
                .map(|(&pid, _)| pid)
                .collect();
            let mut tmp_page = Page::new();
            for pid in spill_pids {
                if evictor.spill.take_page(pid, &mut tmp_page)?.is_some() {
                    let item = self.pager.prepare_disk_frame(pid, &mut tmp_page)?;
                    prepared.push(item);
                    total_flushed += 1;
                    if prepared.len() >= DWB_CHUNK_PAGES {
                        if dwb_stream.is_none() {
                            dwb_stream = Some(self.pager.begin_doublewrite_stream()?);
                        }
                        dwb_stream.as_mut().unwrap().push_chunk(&prepared)?;
                        prepared.clear();
                    }
                }
            }
        }

        if total_flushed == 0 {
            return Ok(0);
        }
        if let Some(mut stream) = dwb_stream {
            if !prepared.is_empty() {
                stream.push_chunk(&prepared)?;
                prepared.clear();
            }
            stream.commit_with_hook(|| Ok(()))?;
        } else if !prepared.is_empty() {
            self.pager.write_prepared_doublewritten(&prepared)?;
        }
        Ok(total_flushed)
    }

    /// Flushes all committed dirty resident pages atomically in bounded chunks (~2 MiB per batch)
    /// through the Doublewrite Buffer (`.dtdwb`), invokes `after_data_before_sync` (e.g. writing
    /// the alternating A/B Meta Page slot), and issues ONE `.dtdb` `sync_data()` before removing `.dtdwb`.
    /// Respects NO-STEAL: any dirty page belonging to an active uncommitted write transaction is skipped.
    pub fn flush_all_with_meta_hook<F>(&self, after_data_before_sync: F) -> Result<()>
    where
        F: FnOnce() -> Result<()>,
    {
        const DWB_CHUNK_PAGES: usize = 128; // ~2 MiB peak flush buffer
        let uncommitted_ep = self.current_uncommitted_epoch();
        let mut prepared = Vec::with_capacity(DWB_CHUNK_PAGES);
        let mut dwb_stream: Option<crate::pager::DoublewriteStream<'_>> = None;
        for frame in &self.frames {
            let pid = frame.page_id.load(Ordering::Acquire);
            if pid == INVALID_PAGE_ID || !frame.dirty.load(Ordering::Acquire) {
                continue;
            }
            if let Some(ep) = uncommitted_ep {
                if frame.uncommitted_epoch.load(Ordering::Acquire) == ep {
                    continue;
                }
            }
            let mut page = frame.page.write().unwrap();
            if frame.page_id.load(Ordering::Acquire) == pid
                && frame.dirty.load(Ordering::Acquire)
            {
                if let Some(ep) = uncommitted_ep {
                    if frame.uncommitted_epoch.load(Ordering::Acquire) == ep {
                        continue;
                    }
                }
                if let Some(p) = page.as_deref_mut() {
                    let item = self.pager.prepare_disk_frame(pid, p)?;
                    frame.dirty.store(false, Ordering::Release);
                    prepared.push(item);
                }
            }
            drop(page);
            if prepared.len() >= DWB_CHUNK_PAGES {
                if dwb_stream.is_none() {
                    dwb_stream = Some(self.pager.begin_doublewrite_stream()?);
                }
                dwb_stream.as_mut().unwrap().push_chunk(&prepared)?;
                prepared.clear();
            }
        }
        // Also drain any committed spilled pages from `.dtspill` into the same DoublewriteStream!
        {
            let mut evictor = self.evictor.lock().unwrap();
            let spill_pids: Vec<PageId> = evictor
                .spill
                .slots
                .iter()
                .filter(|(_, &(_, ep))| uncommitted_ep.map_or(true, |ue| ep != ue))
                .map(|(&pid, _)| pid)
                .collect();
            let mut tmp_page = Page::new();
            for pid in spill_pids {
                if evictor.spill.take_page(pid, &mut tmp_page)?.is_some() {
                    let item = self.pager.prepare_disk_frame(pid, &mut tmp_page)?;
                    prepared.push(item);
                    if prepared.len() >= DWB_CHUNK_PAGES {
                        if dwb_stream.is_none() {
                            dwb_stream = Some(self.pager.begin_doublewrite_stream()?);
                        }
                        dwb_stream.as_mut().unwrap().push_chunk(&prepared)?;
                        prepared.clear();
                    }
                }
            }
        }
        if let Some(mut stream) = dwb_stream {
            if !prepared.is_empty() {
                stream.push_chunk(&prepared)?;
                prepared.clear();
            }
            stream.commit_with_hook(after_data_before_sync)?;
        } else {
            self.pager
                .write_prepared_doublewritten_with_hook(&prepared, after_data_before_sync)?;
        }
        Ok(())
    }

    /// Direct flush for brand-new compaction targets (`VACUUM` / `VACUUM INTO`):
    /// skips `.dtdwb` doublewrite (since target file is brand-new and never modified in-place),
    /// writes all dirty frames directly in bounded chunks, runs `after_data_before_sync`,
    /// and optionally issues ONE `sync()` (skipped for internal throwaway `VACUUM` temp files).
    pub fn flush_all_direct_with_meta_hook<F>(
        &self,
        do_sync: bool,
        after_data_before_sync: F,
    ) -> Result<()>
    where
        F: FnOnce() -> Result<()>,
    {
        const CHUNK_PAGES: usize = 128;
        let mut prepared = Vec::with_capacity(CHUNK_PAGES);
        for frame in &self.frames {
            let pid = frame.page_id.load(Ordering::Acquire);
            if pid == INVALID_PAGE_ID || !frame.dirty.load(Ordering::Acquire) {
                continue;
            }
            let mut page = frame.page.write().unwrap();
            if frame.page_id.load(Ordering::Acquire) == pid
                && frame.dirty.load(Ordering::Acquire)
            {
                if let Some(p) = page.as_deref_mut() {
                    let item = self.pager.prepare_disk_frame(pid, p)?;
                    frame.dirty.store(false, Ordering::Release);
                    prepared.push(item);
                }
            }
            drop(page);
            if prepared.len() >= CHUNK_PAGES {
                self.pager.write_prepared_direct(&prepared)?;
                prepared.clear();
            }
        }
        // Also drain any spilled dirty pages from `.dtspill` when compacting large DBs in a small pool.
        {
            let mut evictor = self.evictor.lock().unwrap();
            let spill_pids: Vec<PageId> = evictor.spill.slots.keys().copied().collect();
            let mut tmp_page = Page::new();
            for pid in spill_pids {
                if evictor.spill.take_page(pid, &mut tmp_page)?.is_some() {
                    let item = self.pager.prepare_disk_frame(pid, &mut tmp_page)?;
                    prepared.push(item);
                    if prepared.len() >= CHUNK_PAGES {
                        self.pager.write_prepared_direct(&prepared)?;
                        prepared.clear();
                    }
                }
            }
        }
        if !prepared.is_empty() {
            self.pager.write_prepared_direct(&prepared)?;
            prepared.clear();
        }
        after_data_before_sync()?;
        if do_sync {
            self.pager.sync()?;
        }
        Ok(())
    }

    pub fn flush_all(&self) -> Result<()> {
        self.flush_all_with_meta_hook(|| self.pager.flush_meta())
    }

    /// Invalidates all cached frames in the buffer pool (caller must hold exclusive checkpoint/vacuum gate
    /// and guarantee no pages are pinned). Used after `Pager::replace_with_compacted_file`.
    pub fn invalidate_all_clean(&self) {
        let mut evictor = self.evictor.lock().unwrap();
        for shard in &self.page_table {
            shard.write().unwrap().clear();
        }
        evictor.small.clear();
        evictor.main.clear();
        evictor.ghost_order.clear();
        evictor.ghost_set.clear();
        evictor.free_frames.clear();
        evictor.spill.reset_file();
        for (fid, frame) in self.frames.iter().enumerate().rev() {
            frame.page_id.store(INVALID_PAGE_ID, Ordering::Release);
            frame.dirty.store(false, Ordering::Release);
            frame.freq.store(0, Ordering::Relaxed);
            frame.queue.store(QUEUE_NONE, Ordering::Relaxed);
            frame.version.fetch_add(1, Ordering::Release);
            evictor.free_frames.push(fid);
        }
        self.pending_frees.lock().unwrap().clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn s3_fifo_resists_scan_pollution() {
        let dir = std::env::temp_dir().join("dovetail_test_s3fifo.dtdb");
        let _ = std::fs::remove_file(&dir);
        let pager = Arc::new(Pager::open(&dir).unwrap());
        let pool = BufferPool::new(pager, 20);

        // Allocate 6 hot pages and touch them multiple times so they promote to Main.
        let mut hot_ids = Vec::new();
        for i in 0..6u32 {
            let (pid, mut g) = pool.new_page(PageType::BTreeLeaf).unwrap();
            g.data[32..36].copy_from_slice(&i.to_le_bytes());
            hot_ids.push(pid);
        }
        // Repeated hits on hot pages
        for _ in 0..3 {
            for &pid in &hot_ids {
                let g = pool.fetch_page_read(pid).unwrap();
                assert_eq!(g.page_id(), pid);
            }
        }

        // Now perform a cold sequential scan over 40 brand-new pages (2x pool capacity!)
        let mut cold_ids = Vec::new();
        for _ in 0..40 {
            let (pid, _g) = pool.new_page(PageType::BTreeLeaf).unwrap();
            cold_ids.push(pid);
        }
        pool.flush_all().unwrap();

        // Check misses before re-accessing hot pages: S3-FIFO should have retained hot pages in Main!
        let misses_before = pool.stats().misses;
        for &pid in &hot_ids {
            let g = pool.fetch_page_read(pid).unwrap();
            assert_eq!(g.page_id(), pid);
        }
        let misses_after = pool.stats().misses;
        assert_eq!(
            misses_after - misses_before,
            0,
            "Hot pages should survive sequential scan in S3-FIFO Main queue"
        );

        let _ = std::fs::remove_file(&dir);
    }

    /// Deterministic regression: pins a frame through the page table at the exact moment the evictor
    /// has already selected it as a victim, and checks that the frame is not reused underneath the pin.
    #[test]
    fn frame_pinned_after_victim_selection_is_not_reused() {
        let dir = std::env::temp_dir().join(format!(
            "dovetail_test_late_pin_{}.dtdb",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&dir);
        let pool = BufferPool::new(Arc::new(Pager::open(&dir).unwrap()), 4);
        let pids: Vec<PageId> = (0..5)
            .map(|_| pool.new_page(PageType::BTreeLeaf).unwrap().0)
            .collect();
        let is_mapped =
            |pid: PageId| pool.page_table[shard_index(pid)].read().unwrap().contains_key(&pid);
        let evicted = *pids.iter().find(|&&pid| !is_mapped(pid)).unwrap();

        std::thread::scope(|sc| {
            // Holding every shard read lock stops the evictor right before it unmaps its victim.
            let maps: Vec<_> = pool.page_table.iter().map(|m| m.read().unwrap()).collect();
            let miss = sc.spawn(|| pool.fetch_page_read(evicted).map(|g| g.page_id()));

            // Selection detaches the victim from its queue.
            let victim = loop {
                let selected = pool
                    .frames
                    .iter()
                    .position(|f| f.queue.load(Ordering::Acquire) == QUEUE_NONE);
                match selected {
                    Some(fid) => break fid,
                    None => std::thread::yield_now(),
                }
            };
            let frame = &pool.frames[victim];
            let victim_pid = frame.page_id.load(Ordering::Acquire);
            assert_eq!(maps[shard_index(victim_pid)].get(&victim_pid), Some(&victim));
            frame.pin_count.fetch_add(1, Ordering::AcqRel);
            drop(maps);

            assert_eq!(miss.join().unwrap().unwrap(), evicted);
            assert_eq!(
                frame.page.read().unwrap().as_deref().unwrap().page_id(),
                victim_pid,
                "pinned frame was refilled with another page"
            );
            frame.pin_count.fetch_sub(1, Ordering::Release);
        });

        drop(pool);
        let _ = std::fs::remove_file(&dir);
    }

    /// Regression: a page-table hit racing with eviction must never end up with a guard on a frame
    /// that was refilled with another page (lost updates / writes to the wrong page).
    #[test]
    fn concurrent_writers_under_eviction_never_lose_updates() {
        const PAGES: usize = 48;
        const FRAMES: usize = 16;
        const THREADS: u32 = 8;
        const OPS: u32 = 10_000;

        let dir = std::env::temp_dir().join(format!(
            "dovetail_test_evict_race_{}.dtdb",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&dir);
        let pool = BufferPool::new(Arc::new(Pager::open(&dir).unwrap()), FRAMES);
        let pids: Vec<PageId> = (0..PAGES)
            .map(|_| pool.new_page(PageType::BTreeLeaf).unwrap().0)
            .collect();

        let wrong_page = AtomicU64::new(0);
        std::thread::scope(|sc| {
            for t in 0..THREADS {
                let (pool, pids, wrong_page) = (&pool, &pids, &wrong_page);
                sc.spawn(move || {
                    let mut hints = [None; PAGES];
                    let mut x = 0x9E37_79B9u32.wrapping_mul(t + 1);
                    for _ in 0..OPS {
                        x ^= x << 13;
                        x ^= x >> 17;
                        x ^= x << 5;
                        let i = x as usize % PAGES;
                        // Even threads also exercise the cached-frame path used by B+Tree hints.
                        let hinted = hints[i]
                            .filter(|_| t % 2 == 0)
                            .and_then(|fid| pool.try_fetch_frame_write(fid, pids[i]));
                        let mut g = match hinted {
                            Some(g) => g,
                            None => {
                                let (fid, g) = pool.fetch_page_write_with_fid(pids[i]).unwrap();
                                hints[i] = Some(fid);
                                g
                            }
                        };
                        if g.page_id() != pids[i] {
                            wrong_page.fetch_add(1, Ordering::Relaxed);
                        }
                        let n = u32::from_le_bytes(g.data[64..68].try_into().unwrap());
                        g.data[64..68].copy_from_slice(&(n + 1).to_le_bytes());
                    }
                });
            }
        });

        let total: u64 = pids
            .iter()
            .map(|&pid| {
                let g = pool.fetch_page_read(pid).unwrap();
                u32::from_le_bytes(g.data[64..68].try_into().unwrap()) as u64
            })
            .sum();
        drop(pool);
        let _ = std::fs::remove_file(&dir);
        assert_eq!(wrong_page.into_inner(), 0, "guards returned for the wrong page");
        assert_eq!(total, THREADS as u64 * OPS as u64, "updates were lost");
    }
}
