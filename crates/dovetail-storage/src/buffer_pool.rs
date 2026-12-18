use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{BuildHasherDefault, Hasher};
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard};

use dovetail_common::{DovetailError, PageId, Result, INVALID_PAGE_ID};

use crate::page::{Page, PageType};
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
    page: RwLock<Page>,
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
            page: RwLock::new(Page::new()),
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
}

impl S3FifoState {
    fn new(capacity: usize) -> Self {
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
        }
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

    /// Selects a victim frame with pin_count == 0 using S3-FIFO rules.
    fn select_victim(&mut self, frames: &[BufferFrame]) -> Option<usize> {
        if let Some(free) = self.free_frames.pop() {
            return Some(free);
        }

        let max_probes = (frames.len() * 4).max(16);
        for _ in 0..max_probes {
            let prefer_small = self.small.len() >= self.small_target || self.main.is_empty();
            if prefer_small {
                if let Some(fid) = self.small.pop_front() {
                    let frame = &frames[fid];
                    if frame.pin_count.load(Ordering::Acquire) > 0 {
                        // Pinned: rotate back to tail of small
                        self.small.push_back(fid);
                        continue;
                    }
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
            } else if let Some(fid) = self.main.pop_front() {
                let frame = &frames[fid];
                if frame.pin_count.load(Ordering::Acquire) > 0 {
                    self.main.push_back(fid);
                    continue;
                }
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
}

pub struct BufferPool {
    pager: Arc<Pager>,
    frames: Vec<BufferFrame>,
    page_table: Vec<RwLock<PageTableMap>>,
    evictor: Mutex<S3FifoState>,
    pending_frees: Mutex<Vec<PageId>>,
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
    guard: RwLockReadGuard<'a, Page>,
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
        &self.guard
    }
}

impl<'a> Drop for PageReadGuard<'a> {
    fn drop(&mut self) {
        self.frame.pin_count.fetch_sub(1, Ordering::Release);
    }
}

pub struct PageWriteGuard<'a> {
    frame: &'a BufferFrame,
    guard: RwLockWriteGuard<'a, Page>,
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
        &self.guard
    }
}

impl<'a> DerefMut for PageWriteGuard<'a> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.frame.dirty.store(true, Ordering::Release);
        &mut self.guard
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
        Self {
            pager,
            frames,
            page_table,
            evictor: Mutex::new(S3FifoState::new(capacity)),
            pending_frees: Mutex::new(Vec::new()),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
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

        let fid = evictor
            .select_victim(&self.frames)
            .ok_or(DovetailError::BufferPoolFull)?;

        let frame = &self.frames[fid];
        // Pin immediately so no concurrent thread can touch this victim.
        frame.pin_count.fetch_add(1, Ordering::AcqRel);

        let old_pid = frame.page_id.load(Ordering::Acquire);
        if old_pid != INVALID_PAGE_ID {
            let old_shard = shard_index(old_pid);
            let mut old_map = self.page_table[old_shard].write().unwrap();
            old_map.remove(&old_pid);
            drop(old_map);

            if frame.dirty.swap(false, Ordering::AcqRel) {
                let mut page_guard = frame.page.write().unwrap();
                self.pager.write_page(old_pid, &mut page_guard)?;
            }
        }

        // Load requested page from disk into the frame.
        {
            let mut page_guard = frame.page.write().unwrap();
            if let Err(e) = self.pager.read_page(page_id, &mut page_guard) {
                frame.page_id.store(INVALID_PAGE_ID, Ordering::Release);
                frame.pin_count.fetch_sub(1, Ordering::Release);
                evictor.free_frames.push(fid);
                return Err(e);
            }
        }

        frame.page_id.store(page_id, Ordering::Release);
        frame.dirty.store(false, Ordering::Release);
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
        Some(PageWriteGuard { frame, guard })
    }

    /// Fetches a page with exclusive write latch and also returns its `frame_id` for O(1) hint caching.
    pub fn fetch_page_write_with_fid(&self, page_id: PageId) -> Result<(usize, PageWriteGuard<'_>)> {
        let fid = self.pin_page(page_id)?;
        let frame = &self.frames[fid];
        let guard = frame.page.write().unwrap();
        Ok((fid, PageWriteGuard { frame, guard }))
    }

    /// Allocates a brand new page directly in the buffer pool WITHOUT any disk read!
    pub fn new_page(&self, page_type: PageType) -> Result<(PageId, PageWriteGuard<'_>)> {
        let page_id = self.pager.allocate_page()?;
        let shard = shard_index(page_id);

        let fid = {
            let mut evictor = self.evictor.lock().unwrap();
            let fid = evictor
                .select_victim(&self.frames)
                .ok_or(DovetailError::BufferPoolFull)?;
            let frame = &self.frames[fid];
            frame.pin_count.fetch_add(1, Ordering::AcqRel);

            let old_pid = frame.page_id.load(Ordering::Acquire);
            if old_pid != INVALID_PAGE_ID {
                let old_shard = shard_index(old_pid);
                self.page_table[old_shard].write().unwrap().remove(&old_pid);
                if frame.dirty.swap(false, Ordering::AcqRel) {
                    let mut page_guard = frame.page.write().unwrap();
                    self.pager.write_page(old_pid, &mut page_guard)?;
                }
            }

            {
                let mut page_guard = frame.page.write().unwrap();
                page_guard.init(page_id, page_type);
            }
            frame.page_id.store(page_id, Ordering::Release);
            frame.dirty.store(true, Ordering::Release);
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
        self.pager.free_page(page_id)
    }

    /// Flushes a single dirty page to disk if resident in the buffer pool.
    pub fn flush_page(&self, page_id: PageId) -> Result<()> {
        let shard = shard_index(page_id);
        let fid = {
            let map = self.page_table[shard].read().unwrap();
            map.get(&page_id).copied()
        };
        if let Some(fid) = fid {
            let frame = &self.frames[fid];
            if frame.page_id.load(Ordering::Acquire) == page_id
                && frame.dirty.swap(false, Ordering::AcqRel)
            {
                let mut page = frame.page.write().unwrap();
                if frame.page_id.load(Ordering::Acquire) == page_id {
                    self.pager.write_page(page_id, &mut page)?;
                }
            }
        }
        Ok(())
    }

    /// Flushes all dirty resident pages and fsyncs the data file (used at checkpoint/close).
    pub fn flush_all(&self) -> Result<()> {
        for frame in &self.frames {
            let pid = frame.page_id.load(Ordering::Acquire);
            if pid != INVALID_PAGE_ID && frame.dirty.swap(false, Ordering::AcqRel) {
                let mut page = frame.page.write().unwrap();
                if frame.page_id.load(Ordering::Acquire) == pid {
                    self.pager.write_page(pid, &mut page)?;
                }
            }
        }
        self.pager.flush_meta()?;
        self.pager.sync()?;
        Ok(())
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
}
