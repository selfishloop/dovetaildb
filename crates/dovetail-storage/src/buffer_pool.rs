use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::hash::{BuildHasherDefault, Hasher};
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};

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

use dovetail_common::spill::Cipher;
use dovetail_common::sync::{Turn, TurnGuard};
use dovetail_common::{DovetailError, PageId, Result, INVALID_PAGE_ID};

use crate::frame_memory::{FrameMemory, PageBuffer};
use crate::page::{Page, PageType, PAGE_SIZE};
use crate::pager::{independent_handle, DoublewriteStream, MetaHeader, Pager};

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

/// The most evictors, and how many frames each has at least if there are several.
const MAX_EVICTORS: usize = 16;
const MIN_EVICTOR_FRAMES: usize = 512;

/// The frames of one of `evictors`.
fn evictor_frames(frames: usize, evictors: usize, i: usize) -> std::ops::Range<usize> {
    frames * i / evictors..frames * (i + 1) / evictors
}

const QUEUE_NONE: u8 = 0;
const QUEUE_SMALL: u8 = 1;
const QUEUE_MAIN: u8 = 2;

/// Aligned so that pages used by different threads do not share a cache line.
#[repr(align(64))]
struct BufferFrame {
    page_id: AtomicU32,
    pin_count: AtomicU32,
    dirty: AtomicBool,
    /// The spill file has the page as it is here, so it can leave memory without being written there again.
    /// Changed with the latch of the page.
    in_spill: AtomicBool,
    /// S3-FIFO capped 2-bit access frequency (0..=3).
    freq: AtomicU8,
    queue: AtomicU8,
    /// Monotonically increasing version for Optimistic Lock Coupling (OLC) readers.
    version: AtomicU64,
    /// NO-STEAL guard: if equal to `BufferPool::committed_epoch` while `active_write_txns > 0`,
    /// this dirty page holds uncommitted modifications and MUST NOT be evicted or flushed to `.dtdb`.
    uncommitted_epoch: AtomicU64,
    /// Requests for a page in this frame that were served from memory.
    hits: AtomicU64,
    /// The 16 KB of the page, from the first time that the frame is used.
    /// Latched for writing while the page is read from the file. `None` afterwards if that failed.
    page: RwLock<Option<PageBuffer>>,
}

impl BufferFrame {
    fn new() -> Self {
        Self {
            page_id: AtomicU32::new(INVALID_PAGE_ID),
            pin_count: AtomicU32::new(0),
            dirty: AtomicBool::new(false),
            in_spill: AtomicBool::new(false),
            freq: AtomicU8::new(0),
            queue: AtomicU8::new(QUEUE_NONE),
            version: AtomicU64::new(0),
            uncommitted_epoch: AtomicU64::new(0),
            hits: AtomicU64::new(0),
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
        self.hits.fetch_add(1, Ordering::Relaxed);
    }
}

/// Private temporary spill file (`<db>.dtspill`) for uncommitted dirty pages when a single
/// explicit transaction dirties more pages than `buffer_pool_pages`.
///
/// Preserves strict NO-STEAL on `.dtdb` (zero uncommitted bytes ever reach `.dtdb` before COMMIT)
/// while keeping RAM strictly bounded and eliminating `BufferPoolFull` errors on large transactions!
///
/// Every flush begins a new file and leaves nothing in the one before. So that one is deleted, mostly
/// before the system has written it to the disk. A file that stays is written there again and again, all
/// at once, and commits wait behind it.
///
/// A page stays there when it comes back to memory, until it is changed. So pages that are only read are not
/// written again and again, which matters most on Windows: it brings the file to the disk all the time.
///
/// What is known about a page only changes while the evictor of that page is locked, or its latch is held if it
/// is in memory. The files are read and written without the lock of the store.
struct UncommittedSpillStore {
    state: Mutex<SpillState>,
    /// If the pages of the database are encrypted.
    cipher: Option<Cipher>,
    /// How often each file is opened, see `SpillFile`.
    handles: usize,
}

struct SpillState {
    paths: [PathBuf; 2],
    files: [Option<SpillFile>; 2],
    /// Which of the files takes new pages.
    current: usize,
    slots: HashMap<PageId, SpillSlot>,
    next_gen: u64,
}

struct SpillFile {
    // Closed before it is deleted: whoever uses it has a slot in it, and lets go of the file before the slot.
    //
    // Windows runs the calls on one opened file one after the other. There it is opened once for every
    // evictor, so that they do not wait for each other here.
    file: Arc<Vec<File>>,
    _path: DeletedPath,
    /// Slots that are taken, also by pages that are still being written.
    used: usize,
    free_slots: Vec<u64>,
    next_slot: u64,
}

struct DeletedPath(PathBuf);

impl Drop for DeletedPath {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[derive(Clone, Copy)]
struct SpillSlot {
    file: usize,
    slot: u64,
    epoch: u64,
    /// Unique per spill, so a flush can tell whether the copy it wrote is still the current one.
    gen: u64,
}

/// So many pages are copied and synced at once, about 2 MiB.
const CHUNK_PAGES: usize = 128;

/// Where a flush copied a dirty page from; used to mark exactly that version clean afterwards.
enum FlushedCopy {
    Frame { fid: usize, version: u64 },
    Spill { gen: u64 },
}

impl UncommittedSpillStore {
    fn new(db_path: &Path, is_encrypted: bool, evictors: usize) -> Self {
        let paths = [".dtspill", ".dtspill2"].map(|end| {
            let mut s = db_path.as_os_str().to_os_string();
            s.push(end);
            PathBuf::from(s)
        });
        // Crash recovery: discard any orphaned spill files from a crashed process.
        for path in &paths {
            let _ = std::fs::remove_file(path);
        }
        let state = SpillState { paths, files: [None, None], current: 0, slots: HashMap::new(), next_gen: 0 };
        Self { state: Mutex::new(state), cipher: is_encrypted.then(Cipher::new), handles: if cfg!(windows) { evictors } else { 1 } }
    }

    /// From now on pages go to another file, unless both are in use.
    fn begin_file(&self) {
        let mut state = self.state.lock().unwrap();
        let other = 1 - state.current;
        if state.files[other].is_none() {
            state.current = other;
        }
    }

    fn spill_page(&self, pid: PageId, epoch: u64, page: &Page) -> Result<()> {
        let (file, at) = self.state.lock().unwrap().take_slot(epoch, self.handles)?;
        let file_of_page = &file[shard_index(pid) % file.len()];
        let offset = at.slot * (PAGE_SIZE as u64);
        let written = match &self.cipher {
            Some(cipher) => {
                let mut data = page.data.to_vec();
                cipher.apply(at.gen, 0, &mut data);
                spill_write_all_at(file_of_page, &data, offset)
            }
            None => spill_write_all_at(file_of_page, &page.data, offset),
        };
        drop(file);
        // Deleted after the lock is given back.
        let _unused;
        let mut state = self.state.lock().unwrap();
        if let Err(e) = written {
            _unused = state.release(at);
            return Err(e.into());
        }
        let old = state.slots.insert(pid, at);
        _unused = old.and_then(|old| state.release(old));
        Ok(())
    }

    /// Reads a spilled page. It stays there, as the current version until it is changed or flushed.
    fn peek_page(&self, pid: PageId, page: &mut Page) -> Result<Option<SpillSlot>> {
        let (file, at) = {
            let state = self.state.lock().unwrap();
            let Some(at) = state.slots.get(&pid).copied() else {
                return Ok(None);
            };
            (state.files[at.file].as_ref().expect("a file with pages is open").file.clone(), at)
        };
        spill_read_exact_at(&file[shard_index(pid) % file.len()], &mut page.data, at.slot * (PAGE_SIZE as u64))?;
        if let Some(cipher) = &self.cipher {
            cipher.apply(at.gen, 0, &mut page.data[..]);
        }
        Ok(Some(at))
    }

    /// Returns the file if it is not needed anymore. Deleting a large one takes a while.
    fn remove_if_present(&self, pid: PageId) -> Option<SpillFile> {
        let mut state = self.state.lock().unwrap();
        let at = state.slots.remove(&pid)?;
        state.release(at)
    }

    fn get(&self, pid: PageId) -> Option<SpillSlot> {
        self.state.lock().unwrap().slots.get(&pid).copied()
    }

    fn page_count(&self) -> usize {
        self.state.lock().unwrap().slots.len()
    }

    fn reset(&self) {
        let mut state = self.state.lock().unwrap();
        state.slots.clear();
        state.files = [None, None];
    }
}

impl SpillState {
    /// Takes a place in the current file, and a number that no other page gets, also if this one cannot be
    /// written.
    fn take_slot(&mut self, epoch: u64, handles: usize) -> Result<(Arc<Vec<File>>, SpillSlot)> {
        let to = &mut self.files[self.current];
        if to.is_none() {
            let path = &self.paths[self.current];
            let file = OpenOptions::new().read(true).write(true).create(true).truncate(true).open(path)?;
            let _path = DeletedPath(path.clone());
            let mut files = vec![file];
            while files.len() < handles {
                files.push(independent_handle(&files[0], path)?);
            }
            *to = Some(SpillFile { file: Arc::new(files), _path, used: 0, free_slots: Vec::new(), next_slot: 0 });
        }
        let to = to.as_mut().expect("just opened");
        let slot = to.free_slots.pop().unwrap_or_else(|| {
            to.next_slot += 1;
            to.next_slot - 1
        });
        to.used += 1;
        let gen = self.next_gen;
        self.next_gen += 1;
        Ok((to.file.clone(), SpillSlot { file: self.current, slot, epoch, gen }))
    }

    /// Returns the file if it is not needed anymore.
    fn release(&mut self, at: SpillSlot) -> Option<SpillFile> {
        let file = self.files[at.file].as_mut().expect("a file with pages is open");
        file.used -= 1;
        if file.used == 0 {
            return self.files[at.file].take();
        }
        file.free_slots.push(at.slot);
        None
    }
}

/// Scan-resistant S3-FIFO Eviction State (SOSP '23).
///
/// - `small` (10% of frames): newly admitted pages enter here. One-hit scan pages are evicted
///   directly from `small` into `ghost` without polluting `main`.
/// - `main` (90% of frames): hot pages promoted from `small` (freq > 0) or re-admitted from `ghost`.
///
/// There are several, each for some of the pages and with frames of its own, because every page that is not in
/// memory needs one of them for a moment.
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
    fn new(frames: std::ops::Range<usize>) -> Self {
        let capacity = frames.len();
        let small_target = (capacity / 10).max(1);
        let ghost_capacity = capacity.max(16);
        let mut free_frames = Vec::with_capacity(capacity);
        for id in frames.rev() {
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

        /// Pages of open transactions that are passed before one of them is spilled. If a transaction has
        /// changed more pages than there are frames, there may be no other pages to find.
        const MAX_UNCOMMITTED: usize = 64;
        let mut uncommitted = 0;
        let max_probes = ((self.small.len() + self.main.len()) * 4).max(16);
        let mut small_skips = 0usize;
        let mut main_skips = 0usize;
        for _ in 0..max_probes {
            if small_skips >= self.small.len() && main_skips >= self.main.len() || uncommitted > MAX_UNCOMMITTED {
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
                    uncommitted += is_uncommitted as usize;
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
                    uncommitted += is_uncommitted as usize;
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

/// Brings the pages of a checkpoint to the file, as they were when it began. Others can change them
/// meanwhile.
///
/// If it is dropped before its end, nothing has happened.
pub struct PendingFlush {
    pool: Arc<BufferPool>,
    _turn: TurnGuard,
    pids: Vec<PageId>,
    meta: MetaHeader,
    /// Pages to give back once nothing in the file refers to them.
    frees: Vec<PageId>,
}

/// What a running flush still has to copy. Whoever wants to change such a page copies it first.
#[derive(Default)]
struct FlushSnapshot {
    /// Spares writers the lock while there is no flush.
    is_active: AtomicBool,
    waiting: Mutex<HashSet<PageId, BuildHasherDefault<PageIdHasher>>>,
    /// Copies by writers that are not in the stream yet.
    saving: AtomicUsize,
    stream: Mutex<Option<DoublewriteStream>>,
    /// Pages from here on need no doublewrite.
    direct_from: AtomicU32,
    /// Why a writer could not save a page. The writer itself goes on.
    error: Mutex<Option<DovetailError>>,
}

impl PendingFlush {
    /// Also gives back the pages that are not used anymore.
    pub fn with_deferred_frees(mut self) -> Self {
        self.frees.append(&mut self.pool.pending_frees.lock().unwrap());
        self
    }

    pub fn finish(self) -> Result<()> {
        self.finish_with(&mut |_| ())
    }

    /// Calls `pace` after each part, which may wait there for the sake of others who use the disk. It is
    /// told how much of the work is done, from 0 to 1.
    pub fn finish_with(mut self, pace: &mut dyn FnMut(f64)) -> Result<()> {
        let pool = self.pool.clone();
        let snapshot = &pool.snapshot;
        let mut flushed = Vec::with_capacity(self.pids.len());
        let direct_from = snapshot.direct_from.load(Ordering::Acquire);
        let (rest, fresh) = self.pids.split_at(self.pids.partition_point(|&pid| pid < direct_from));
        // Those in the doublewrite buffer are written twice, and unused pages get a link to the next one.
        let all = (fresh.len() + 2 * rest.len() + self.frees.len()).max(1) as f64;
        let mut done = 0;
        // Syncing small parts keeps the queue of the disk short, in which commits wait as well.
        for part in fresh.chunks(CHUNK_PAGES) {
            pool.save_pages(pool.copy_pages(part, &mut flushed)?)?;
            pool.pager.sync()?;
            done += part.len();
            pace(done as f64 / all);
        }
        for (i, part) in rest.chunks(CHUNK_PAGES).enumerate() {
            if i > 0 {
                let file = snapshot.stream.lock().unwrap().as_ref().expect("until the end").file();
                file.sync_data()?;
                pace(done as f64 / all);
            }
            pool.save_pages(pool.copy_pages(part, &mut flushed)?)?;
            done += part.len();
        }
        while snapshot.saving.load(Ordering::Acquire) > 0 {
            std::thread::yield_now();
        }
        snapshot.is_active.store(false, Ordering::Release);
        if let Some(e) = snapshot.error.lock().unwrap().take() {
            return Err(e);
        }
        if !fresh.is_empty() {
            // Those that writers have saved.
            pool.pager.sync()?;
            dovetail_common::failpoint::check("flush_after_fresh_pages");
        }
        let stream = snapshot.stream.lock().unwrap().take().expect("only taken here");
        stream.commit(&self.meta, &mut |pages| pace((done + pages) as f64 / all))?;
        pool.fresh_from.store(self.meta.page_count, Ordering::Release);
        flushed.iter().for_each(|(pid, source)| pool.mark_clean_if_unchanged(*pid, source));
        let done = done + rest.len();
        pool.free_pages(&std::mem::take(&mut self.frees), &mut |pages| pace((done + pages) as f64 / all))
    }
}

impl Drop for PendingFlush {
    fn drop(&mut self) {
        let snapshot = &self.pool.snapshot;
        snapshot.is_active.store(false, Ordering::Release);
        snapshot.waiting.lock().unwrap_or_else(|e| e.into_inner()).clear();
        while snapshot.saving.load(Ordering::Acquire) > 0 {
            std::thread::yield_now();
        }
        snapshot.stream.lock().unwrap_or_else(|e| e.into_inner()).take();
        snapshot.error.lock().unwrap_or_else(|e| e.into_inner()).take();
        self.pool.pending_frees.lock().unwrap_or_else(|e| e.into_inner()).append(&mut self.frees);
    }
}

/// One shard of the page table, on its own cache lines.
#[derive(Default)]
#[repr(align(64))]
struct PageTableShard {
    map: RwLock<PageTableMap>,
}

impl Deref for PageTableShard {
    type Target = RwLock<PageTableMap>;
    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.map
    }
}

pub struct BufferPool {
    pager: Arc<Pager>,
    frames: Vec<BufferFrame>,
    /// Must come after `frames`, whose pages are there.
    memory: FrameMemory,
    page_table: Vec<PageTableShard>,
    /// The frame each page was last found in, by hash of the page id. Entries may be wrong, so the frame
    /// must be checked. Spares readers the locks of the page table.
    frame_hints: Vec<AtomicU32>,
    /// By hash of the page id, see `evictor`. Whoever locks several does it in their order.
    evictors: Vec<Mutex<S3FifoState>>,
    /// Locked after an evictor.
    spill: UncommittedSpillStore,
    pending_frees: Mutex<Vec<PageId>>,
    /// Serialises flushes so an older copy of a page can never overwrite a newer one on disk.
    flush_turn: Arc<Turn>,
    snapshot: FlushSnapshot,
    /// From this page on, nothing that is on disk refers to a page.
    fresh_from: AtomicU32,
    /// NO-STEAL tracking: number of explicit uncommitted write transactions currently open.
    active_write_txns: AtomicUsize,
    /// Monotonic epoch bumped whenever `active_write_txns` drops back to 0.
    committed_epoch: AtomicU64,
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
    pinned: bool,
    guard: RwLockReadGuard<'a, Option<PageBuffer>>,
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
        if self.pinned {
            self.frame.pin_count.fetch_sub(1, Ordering::Release);
        }
    }
}

pub struct PageWriteGuard<'a> {
    frame: &'a BufferFrame,
    guard: RwLockWriteGuard<'a, Option<PageBuffer>>,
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
            page_table.push(PageTableShard::default());
        }
        let spill_base = pager.path().to_path_buf();
        let is_encrypted = pager.is_encrypted();
        let evictors = (capacity / MIN_EVICTOR_FRAMES).clamp(1, MAX_EVICTORS);
        let fresh_from = AtomicU32::new(pager.meta_snapshot().page_count);
        Self {
            pager,
            frames,
            memory: FrameMemory::new(capacity),
            page_table,
            frame_hints: (0..2 * capacity.next_power_of_two()).map(|_| AtomicU32::new(0)).collect(),
            evictors: (0..evictors).map(|i| Mutex::new(S3FifoState::new(evictor_frames(capacity, evictors, i)))).collect(),
            spill: UncommittedSpillStore::new(&spill_base, is_encrypted, evictors),
            pending_frees: Mutex::new(Vec::new()),
            flush_turn: Arc::default(),
            snapshot: FlushSnapshot::default(),
            fresh_from,
            active_write_txns: AtomicUsize::new(0),
            committed_epoch: AtomicU64::new(1),
            misses: AtomicU64::new(0),
        }
    }

    /// Locks what decides where a page is. While it is locked, the page neither gets nor loses a frame, and
    /// does not go to the spill file or come back.
    fn evictor(&self, page_id: PageId) -> MutexGuard<'_, S3FifoState> {
        self.evictors[shard_index(page_id) % self.evictors.len()].lock().unwrap()
    }

    /// Configures whether dirty-page evictions perform full doublewrite + fsync (`true` for `SyncMode::Full`)
    /// or write directly to OS page cache with fsync deferred to `checkpoint()` (`false` for `SyncMode::Normal`).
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
            hits: self.frames.iter().map(|frame| frame.hits.load(Ordering::Relaxed)).sum(),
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

    /// If `page_id` has no newer version in RAM or in the spill file, re-reads it directly from `.dtdb` on disk to detect
    /// silent bit-rot or tampering (CRC32C + ChaCha20-Poly1305 AEAD), even when cached warm in RAM.
    pub fn verify_page_on_disk_if_clean(&self, page_id: PageId) -> Result<()> {
        let shard = shard_index(page_id);
        let is_dirty = {
            // Without the lock, the page could be spilled between the two checks.
            let _evictor = self.evictor(page_id);
            let map = self.page_table[shard].read().unwrap();
            if let Some(&fid) = map.get(&page_id) {
                let frame = &self.frames[fid];
                frame.page_id.load(Ordering::Acquire) == page_id
                    && frame.dirty.load(Ordering::Acquire)
            } else {
                self.spill.get(page_id).is_some()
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
        // The preferred frame may be in use by someone who waits for the evictor, and it can be the only
        // one that needs no spilling: then selecting it again never succeeds, but any other frame will do.
        let mut preferred_is_busy = false;
        for _ in 0..(self.frames.len() / self.evictors.len()).saturating_mul(4).max(16) {
            let uncommitted_ep = self.current_uncommitted_epoch();
            let preferred = if preferred_is_busy {
                evictor.free_frames.pop()
            } else {
                evictor.select_victim(&self.frames, uncommitted_ep)
            };
            let fid = match preferred {
                Some(f) => f,
                None => evictor
                    .select_unpinned_for_spill(&self.frames)
                    .ok_or(DovetailError::BufferPoolFull)?,
            };
            let frame = &self.frames[fid];
            let old_pid = frame.page_id.load(Ordering::Acquire);
            if old_pid == INVALID_PAGE_ID {
                // A reader without a pin may still hold the latch of the page that was freed here.
                if frame.page.try_write().is_err() {
                    evictor.requeue(fid, &self.frames);
                    preferred_is_busy = true;
                    continue;
                }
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
                preferred_is_busy = true;
                continue;
            };
            if frame.dirty.load(Ordering::Acquire) && !frame.in_spill.load(Ordering::Acquire) {
                // Never write evicted dirty pages to `.dtdb` before an atomic checkpoint: spill them.
                // Spill BEFORE unmapping so a failed spill leaves the only current copy reachable.
                let old_ep = frame.uncommitted_epoch.load(Ordering::Acquire);
                if let Some(page) = page_guard.as_deref() {
                    if let Err(e) = self.spill.spill_page(old_pid, old_ep, page) {
                        drop(page_guard);
                        drop(old_map);
                        evictor.requeue(fid, &self.frames);
                        return Err(e);
                    }
                }
            }
            frame.dirty.store(false, Ordering::Release);
            frame.in_spill.store(false, Ordering::Release);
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
                    self.frame_hint(page_id).store(fid as u32, Ordering::Relaxed);
                    return Ok(fid);
                }
                // Raced with eviction; unpin and fall through to slow path.
                frame.pin_count.fetch_sub(1, Ordering::Release);
            }
        }

        // Slow path: coordinate eviction and disk load.
        self.misses.fetch_add(1, Ordering::Relaxed);
        let mut evictor = self.evictor(page_id);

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
        let mut page_guard = frame.page.write().unwrap();
        let page = self.buffer_of(fid, &mut page_guard);
        let restored_spill_epoch = match self.spill.peek_page(page_id, page) {
            Ok(at) => at.map(|at| at.epoch),
            Err(e) => {
                frame.pin_count.fetch_sub(1, Ordering::Release);
                evictor.free_frames.push(fid);
                return Err(e);
            }
        };
        if let Some(ep) = restored_spill_epoch {
            frame.dirty.store(true, Ordering::Release);
            frame.uncommitted_epoch.store(ep, Ordering::Release);
        } else {
            frame.dirty.store(false, Ordering::Release);
        }
        frame.in_spill.store(restored_spill_epoch.is_some(), Ordering::Release);
        frame.page_id.store(page_id, Ordering::Release);
        frame.version.fetch_add(1, Ordering::Release);
        evictor.admit(fid, page_id, &self.frames);
        self.page_table[shard].write().unwrap().insert(page_id, fid);
        drop(evictor);

        // The file is read without the lock, so that others get their pages meanwhile. Whoever wants this
        // one finds the frame and waits for its latch.
        if restored_spill_epoch.is_none() {
            if let Err(e) = self.pager.read_page(page_id, page) {
                *page_guard = None;
                let mut map = self.page_table[shard].write().unwrap();
                if map.get(&page_id) == Some(&fid) {
                    map.remove(&page_id);
                }
                frame.page_id.store(INVALID_PAGE_ID, Ordering::Release);
                frame.pin_count.fetch_sub(1, Ordering::Release);
                return Err(e);
            }
        }
        Ok(fid)
    }

    /// The memory for the page of a frame, which `page` belongs to.
    fn buffer_of<'p>(&self, fid: usize, page: &'p mut Option<PageBuffer>) -> &'p mut PageBuffer {
        // SAFETY: The frame has none, and `frames` is dropped before `memory`.
        page.get_or_insert_with(|| unsafe { self.memory.buffer(fid) })
    }

    /// Lets go of a frame if its page could not be read. The next attempt gets the error itself.
    fn is_loaded(frame: &BufferFrame, page: &Option<PageBuffer>) -> bool {
        if page.is_none() {
            frame.pin_count.fetch_sub(1, Ordering::Release);
        }
        page.is_some()
    }

    #[inline]
    fn frame_hint(&self, page_id: PageId) -> &AtomicU32 {
        let hash = page_id.wrapping_mul(0x9E37_79B9) as usize;
        &self.frame_hints[hash & (self.frame_hints.len() - 1)]
    }

    pub fn fetch_page_read(&self, page_id: PageId) -> Result<PageReadGuard<'_>> {
        let frame = &self.frames[self.frame_hint(page_id).load(Ordering::Relaxed) as usize];
        if page_id != INVALID_PAGE_ID && frame.page_id.load(Ordering::Acquire) == page_id {
            let guard = frame.page.read().unwrap();
            // The latch alone keeps the page in its frame: eviction needs it for writing.
            if frame.page_id.load(Ordering::Acquire) == page_id && guard.is_some() {
                frame.record_hit();
                return Ok(PageReadGuard { frame, pinned: false, guard });
            }
        }
        loop {
            let frame = &self.frames[self.pin_page(page_id)?];
            let guard = frame.page.read().unwrap();
            if Self::is_loaded(frame, &guard) {
                return Ok(PageReadGuard { frame, pinned: true, guard });
            }
        }
    }

    pub fn fetch_page_write(&self, page_id: PageId) -> Result<PageWriteGuard<'_>> {
        Ok(self.fetch_page_write_with_fid(page_id)?.1)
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
        if frame.page_id.load(Ordering::Acquire) != expected_page_id || guard.is_none() {
            drop(guard);
            frame.pin_count.fetch_sub(1, Ordering::Release);
            return None;
        }
        self.before_change(frame, &guard);
        Some(PageWriteGuard { frame, guard })
    }

    /// Fetches a page with exclusive write latch and also returns its `frame_id` for O(1) hint caching.
    pub fn fetch_page_write_with_fid(&self, page_id: PageId) -> Result<(usize, PageWriteGuard<'_>)> {
        loop {
            let fid = self.pin_page(page_id)?;
            let frame = &self.frames[fid];
            let guard = frame.page.write().unwrap();
            if Self::is_loaded(frame, &guard) {
                self.before_change(frame, &guard);
                return Ok((fid, PageWriteGuard { frame, guard }));
            }
        }
    }

    /// Allocates a brand new page directly in the buffer pool WITHOUT any disk read!
    pub fn new_page(&self, page_type: PageType) -> Result<(PageId, PageWriteGuard<'_>)> {
        let page_id = self.pager.allocate_page()?;
        let shard = shard_index(page_id);

        let fid = {
            let mut evictor = self.evictor(page_id);
            let fid = self.claim_victim_frame(&mut evictor)?;
            let frame = &self.frames[fid];

            {
                let mut page_guard = frame.page.write().unwrap();
                let page = self.buffer_of(fid, &mut page_guard);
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
        let pages = std::mem::take(&mut *self.pending_frees.lock().unwrap());
        self.free_pages(&pages, &mut |_| ())?;
        Ok(pages.len())
    }

    fn free_pages(&self, pages: &[PageId], pace: &mut dyn FnMut(usize)) -> Result<()> {
        pages.iter().for_each(|&page| self.forget_page(page));
        self.pager.free_pages(pages, pace)
    }

    /// Removes a page from the buffer pool (if resident) without flushing it and returns it to
    /// the pager's on-disk free list for future reuse.
    pub fn free_page(&self, page_id: PageId) -> Result<()> {
        if page_id == INVALID_PAGE_ID {
            return Ok(());
        }
        self.forget_page(page_id);
        self.pager.free_page(page_id)
    }

    fn forget_page(&self, page_id: PageId) {
        let shard = shard_index(page_id);
        let removed_fid = self.page_table[shard].write().unwrap().remove(&page_id);
        if let Some(fid) = removed_fid {
            let frame = &self.frames[fid];
            if frame.page_id.load(Ordering::Acquire) == page_id {
                frame.dirty.store(false, Ordering::Release);
                frame.in_spill.store(false, Ordering::Release);
                frame.page_id.store(INVALID_PAGE_ID, Ordering::Release);
            }
        }
        // Deleted after the lock is given back.
        let _unused;
        let _evictor = self.evictor(page_id);
        _unused = self.spill.remove_if_present(page_id);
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
        self.spill.page_count() > 0
    }

    /// Counts currently dirty resident frames plus spilled dirty pages in `.dtspill`.
    pub fn dirty_page_count(&self) -> usize {
        let resident = self
            .frames
            .iter()
            .filter(|f| {
                f.page_id.load(Ordering::Acquire) != INVALID_PAGE_ID
                    && f.dirty.load(Ordering::Acquire)
                    && !f.in_spill.load(Ordering::Acquire)
            })
            .count();
        resident + self.spill.page_count()
    }

    /// Returns true if deferred page frees are awaiting reclamation at checkpoint.
    pub fn has_deferred_frees(&self) -> bool {
        !self.pending_frees.lock().unwrap().is_empty()
    }

    /// Flushes all committed dirty pages and the changed meta header, see `begin_flush`.
    pub fn flush_all_with_meta(self: &Arc<Self>, change_meta: impl FnOnce(&mut MetaHeader)) -> Result<()> {
        self.begin_flush(change_meta)?.finish()
    }

    /// Decides which pages belong to the flush: all committed dirty ones (resident and spilled), as they are
    /// now. `PendingFlush::finish` copies them to the Doublewrite Buffer (`.dtdwb`) and then to `.dtdb`.
    /// Respects NO-STEAL: any dirty page belonging to an active uncommitted write transaction is skipped.
    ///
    /// Nobody may change pages during this call, but as soon as it has returned. Pages stay dirty until the
    /// end, so they leave memory only for `.dtspill`, and nobody reads them from `.dtdb` while they are
    /// written there.
    pub fn begin_flush(self: &Arc<Self>, change_meta: impl FnOnce(&mut MetaHeader)) -> Result<PendingFlush> {
        // For fewer pages, a sync of their own costs more than writing them twice.
        const MIN_FRESH: usize = 64;
        let turn = self.flush_turn.take();
        let mut meta = self.pager.meta_snapshot();
        change_meta(&mut meta);
        self.spill.begin_file();
        let pids = self.dirty_pages(self.current_uncommitted_epoch());
        // Nothing in the file refers to pages behind those of the last flush, so a crash may leave
        // them torn. They need no copy, but have to be there before the meta header that knows them.
        let fresh_from = self.fresh_from.load(Ordering::Acquire);
        let fresh = pids.len() - pids.partition_point(|&pid| pid < fresh_from);
        let snapshot = &self.snapshot;
        snapshot.direct_from.store(if fresh < MIN_FRESH { PageId::MAX } else { fresh_from }, Ordering::Release);
        *snapshot.stream.lock().unwrap() = Some(self.pager.begin_doublewrite_stream()?);
        snapshot.waiting.lock().unwrap().extend(&pids);
        snapshot.is_active.store(true, Ordering::Release);
        Ok(PendingFlush { pool: self.clone(), _turn: turn, pids, meta, frees: vec![] })
    }

    /// Copies those of the pages that no writer has saved yet.
    fn copy_pages(&self, pids: &[PageId], flushed: &mut Vec<(PageId, FlushedCopy)>) -> Result<Vec<(PageId, u64, Vec<u8>)>> {
        let mut copy = Page::new();
        let mut prepared = Vec::with_capacity(pids.len());
        for &pid in pids {
            let is_waiting = || self.snapshot.waiting.lock().unwrap().remove(&pid);
            if let Some(source) = self.copy_dirty_page(pid, is_waiting, &mut copy)? {
                prepared.push(self.pager.prepare_disk_frame(pid, &mut copy)?);
                flushed.push((pid, source));
            }
        }
        Ok(prepared)
    }

    /// Writes copies of pages to where the running flush has them.
    fn save_pages(&self, mut prepared: Vec<(PageId, u64, Vec<u8>)>) -> Result<()> {
        let Some(&(first, ..)) = prepared.first() else { return Ok(()) };
        if first < self.snapshot.direct_from.load(Ordering::Acquire) {
            let mut stream = self.snapshot.stream.lock().unwrap();
            return stream.as_mut().expect("until all pages are saved").push_chunk(&prepared);
        }
        self.pager.write_prepared_direct(&prepared)?;
        if dovetail_common::failpoint::is_armed("flush_torn_fresh_pages") {
            for (_, _, payload) in &mut prepared {
                payload.truncate(4096);
                payload.fill(0xA5);
            }
            self.pager.write_prepared_direct(&prepared)?;
            self.pager.sync()?;
            dovetail_common::failpoint::check("flush_torn_fresh_pages");
        }
        Ok(())
    }

    /// Has to be called with the latch of a page before it is changed.
    #[inline]
    fn before_change(&self, frame: &BufferFrame, page: &Option<PageBuffer>) {
        if self.snapshot.is_active.load(Ordering::Acquire) {
            self.save_for_flush(frame.page_id.load(Ordering::Acquire), page);
        }
        if frame.in_spill.load(Ordering::Acquire) {
            self.leave_spill(frame);
        }
        self.mark_uncommitted_if_active(frame);
    }

    /// Forgets the copy in the spill file. Has to be called with the latch of the page.
    #[cold]
    fn leave_spill(&self, frame: &BufferFrame) {
        if frame.in_spill.swap(false, Ordering::AcqRel) {
            self.spill.remove_if_present(frame.page_id.load(Ordering::Acquire));
        }
    }

    #[cold]
    fn save_for_flush(&self, pid: PageId, page: &Option<PageBuffer>) {
        let snapshot = &self.snapshot;
        let Some(page) = page else { return };
        {
            let mut waiting = snapshot.waiting.lock().unwrap();
            if !waiting.remove(&pid) {
                return;
            }
            snapshot.saving.fetch_add(1, Ordering::AcqRel);
        }
        let mut copy = Page::new();
        copy.data.copy_from_slice(&page.data);
        let saved = self.pager.prepare_disk_frame(pid, &mut copy).and_then(|prepared| {
            // Not to its place, even if the page is new: that may lie far behind the end of the file, and
            // Windows fills everything before it with zeros at once.
            snapshot.stream.lock().unwrap().as_mut().expect("until all pages are saved").push_chunk(&[prepared])
        });
        if let Err(e) = saved {
            *snapshot.error.lock().unwrap() = Some(e);
        }
        snapshot.saving.fetch_sub(1, Ordering::AcqRel);
    }

    /// Readers may evict and reload pages at any point during a flush, so pages move between frames
    /// and `.dtspill`. The set of dirty pages is therefore fixed up front by page id, only copies are
    /// written, and pages stay dirty until the write has succeeded. That way a moved page is never
    /// skipped, nobody reloads an outdated version from `.dtdb`, and a failed flush loses nothing.
    fn dirty_pages(&self, uncommitted: Option<u64>) -> Vec<PageId> {
        // Pages only move while their evictor is locked.
        let _evictors: Vec<_> = self.evictors.iter().map(|evictor| evictor.lock().unwrap()).collect();
        let spill = self.spill.state.lock().unwrap();
        let is_committed = |epoch: u64| uncommitted != Some(epoch);
        let resident = self.frames.iter().filter(|f| f.dirty.load(Ordering::Acquire) && is_committed(f.uncommitted_epoch.load(Ordering::Acquire)));
        let resident = resident.map(|f| f.page_id.load(Ordering::Acquire)).filter(|&pid| pid != INVALID_PAGE_ID);
        let spilled = spill.slots.iter().filter(|(_, slot)| is_committed(slot.epoch)).map(|(&pid, _)| pid);
        let mut pids: Vec<PageId> = resident.chain(spilled).collect();
        pids.sort_unstable();
        // Those in memory that the spill file has as well.
        pids.dedup();
        pids
    }

    /// Direct flush for brand-new compaction targets (`VACUUM` / `VACUUM INTO`):
    /// skips `.dtdwb` doublewrite (since target file is brand-new and never modified in-place),
    /// writes all dirty pages directly in bounded chunks, runs `change_meta`,
    /// and optionally issues ONE `sync()` (skipped for internal throwaway `VACUUM` temp files).
    pub fn flush_all_direct_with_meta(&self, do_sync: bool, change_meta: impl FnOnce(&mut MetaHeader)) -> Result<()> {
        let _turn = self.flush_turn.take();
        let mut flushed = vec![];
        let mut copy = Page::new();
        for part in self.dirty_pages(None).chunks(CHUNK_PAGES) {
            let mut prepared = Vec::with_capacity(part.len());
            for &pid in part {
                if let Some(source) = self.copy_dirty_page(pid, || true, &mut copy)? {
                    prepared.push(self.pager.prepare_disk_frame(pid, &mut copy)?);
                    flushed.push((pid, source));
                }
            }
            self.pager.write_prepared_direct(&prepared)?;
        }
        self.pager.update_meta(change_meta)?;
        if do_sync {
            self.pager.sync()?;
        }
        flushed.iter().for_each(|(pid, source)| self.mark_clean_if_unchanged(*pid, source));
        Ok(())
    }

    /// Pins `page_id` if it is resident. The pin keeps it in its frame until released.
    fn pin_resident(&self, page_id: PageId) -> Option<(usize, PageReadGuard<'_>)> {
        let fid = {
            let map = self.page_table[shard_index(page_id)].read().unwrap();
            let fid = *map.get(&page_id)?;
            self.frames[fid].pin_count.fetch_add(1, Ordering::AcqRel);
            fid
        };
        let frame = &self.frames[fid];
        let guard = frame.page.read().unwrap();
        Some((fid, PageReadGuard { frame, pinned: true, guard }))
    }

    /// Copies the current version of a dirty page from its frame or from `.dtspill`.
    /// Returns `None` if it is no longer dirty or if `is_wanted`, called while nobody can change the page,
    /// says so.
    fn copy_dirty_page(
        &self,
        pid: PageId,
        is_wanted: impl Fn() -> bool,
        out: &mut Page,
    ) -> Result<Option<FlushedCopy>> {
        loop {
            if let Some((fid, page)) = self.pin_resident(pid) {
                let frame = &self.frames[fid];
                if frame.page_id.load(Ordering::Acquire) != pid
                    || !frame.dirty.load(Ordering::Acquire)
                    || !is_wanted()
                {
                    return Ok(None);
                }
                out.data.copy_from_slice(&page.data);
                // Then it can leave memory and come back meanwhile, and still is the same.
                if frame.in_spill.load(Ordering::Acquire) {
                    if let Some(at) = self.spill.get(pid) {
                        return Ok(Some(FlushedCopy::Spill { gen: at.gen }));
                    }
                }
                return Ok(Some(FlushedCopy::Frame { fid, version: page.version() }));
            }
            let _evictor = self.evictor(pid);
            if self.page_table[shard_index(pid)].read().unwrap().contains_key(&pid) {
                continue; // Reloaded into a frame in the meantime.
            }
            return Ok(match self.spill.peek_page(pid, out)? {
                Some(s) if is_wanted() => Some(FlushedCopy::Spill { gen: s.gen }),
                _ => None,
            });
        }
    }

    /// Marks a page clean only if the version that was just written is still the current one.
    /// A page that moved meanwhile stays dirty, which merely causes one redundant write later.
    fn mark_clean_if_unchanged(&self, pid: PageId, source: &FlushedCopy) {
        match *source {
            FlushedCopy::Frame { fid, version } => {
                if let Some((cur_fid, page)) = self.pin_resident(pid) {
                    if cur_fid == fid && page.version() == version {
                        self.frames[fid].dirty.store(false, Ordering::Release);
                    }
                }
            }
            FlushedCopy::Spill { gen } => {
                // It may have come back to memory. Nobody can change it there while it is latched.
                if let Some((fid, _page)) = self.pin_resident(pid) {
                    let frame = &self.frames[fid];
                    let is_same = || self.spill.get(pid).is_some_and(|s| s.gen == gen);
                    if frame.page_id.load(Ordering::Acquire) == pid && frame.in_spill.load(Ordering::Acquire) && is_same() {
                        frame.dirty.store(false, Ordering::Release);
                        self.leave_spill(frame);
                    }
                    return;
                }
                // Deleted after the lock is given back.
                let _unused;
                let _evictor = self.evictor(pid);
                // In memory again just now: then it stays dirty, and its copy is needed.
                let is_resident = self.page_table[shard_index(pid)].read().unwrap().contains_key(&pid);
                if !is_resident && self.spill.get(pid).is_some_and(|s| s.gen == gen) {
                    _unused = self.spill.remove_if_present(pid);
                }
            }
        }
    }

    pub fn flush_all(self: &Arc<Self>) -> Result<()> {
        self.flush_all_with_meta(|_| ())
    }

    /// Invalidates all cached frames in the buffer pool (caller must hold exclusive checkpoint/vacuum gate
    /// and guarantee no pages are pinned). Used after `Pager::replace_with_compacted_file`.
    pub fn invalidate_all_clean(&self) {
        let mut evictors: Vec<_> = self.evictors.iter().map(|evictor| evictor.lock().unwrap()).collect();
        for shard in &self.page_table {
            shard.write().unwrap().clear();
        }
        self.spill.reset();
        for (i, evictor) in evictors.iter_mut().enumerate() {
            **evictor = S3FifoState::new(evictor_frames(self.frames.len(), self.evictors.len(), i));
        }
        for frame in &self.frames {
            frame.page_id.store(INVALID_PAGE_ID, Ordering::Release);
            frame.dirty.store(false, Ordering::Release);
            frame.in_spill.store(false, Ordering::Release);
            frame.freq.store(0, Ordering::Relaxed);
            frame.queue.store(QUEUE_NONE, Ordering::Relaxed);
            frame.version.fetch_add(1, Ordering::Release);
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
        let pool = Arc::new(BufferPool::new(pager, 20));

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
        let pool = Arc::new(BufferPool::new(Arc::new(Pager::open(&dir).unwrap()), 4));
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

    fn pool_with_pages_in_the_file(tag: &str, frames: usize, pages: usize) -> (PathBuf, Arc<BufferPool>, Vec<PageId>) {
        let path = std::env::temp_dir().join(format!("dovetail_test_{tag}_{}.dtdb", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let pool = Arc::new(BufferPool::new(Arc::new(Pager::open(&path).unwrap()), frames));
        let pids: Vec<PageId> = (0..pages).map(|_| pool.new_page(PageType::BTreeLeaf).unwrap().0).collect();
        pool.flush_all().unwrap();
        pool.invalidate_all_clean();
        (path, pool, pids)
    }

    /// While a page is read from the file, others must get theirs, and those who want the same one wait.
    #[test]
    fn a_page_that_is_being_read_does_not_keep_others_waiting() {
        let (path, pool, pids) = pool_with_pages_in_the_file("slow_read", 8, 8);
        let (slow, others) = pids.split_first().unwrap();
        // Stands for the thread that reads: it has the latch, but not the evictor.
        pool.fetch_page_read(*slow).unwrap();
        let fid = pool.page_table[shard_index(*slow)].read().unwrap()[slow];
        let frame = &pool.frames[fid];
        frame.pin_count.fetch_add(1, Ordering::AcqRel);
        let latch = frame.page.write().unwrap();
        std::thread::scope(|sc| {
            let same = sc.spawn(|| pool.fetch_page_read(*slow).unwrap().page_id());
            let (done, finished) = std::sync::mpsc::channel();
            let pool = &pool;
            sc.spawn(move || {
                others.iter().for_each(|&pid| assert_eq!(pool.fetch_page_read(pid).unwrap().page_id(), pid));
                done.send(()).unwrap();
            });
            let all = finished.recv_timeout(std::time::Duration::from_secs(20));
            assert!(!same.is_finished());
            drop(latch);
            all.expect("the others wait");
            assert_eq!(same.join().unwrap(), *slow);
        });
        frame.pin_count.fetch_sub(1, Ordering::Release);
        drop(pool);
        let _ = std::fs::remove_file(&path);
    }

    /// Everybody who wants a page that cannot be read gets the error, and the frames stay usable.
    #[test]
    fn a_page_that_cannot_be_read_is_an_error_for_everybody() {
        let (path, pool, pids) = pool_with_pages_in_the_file("bad_read", 16, 40);
        let bad = pids[3];
        let mut torn = vec![0x5A; PAGE_SIZE];
        torn[..4].copy_from_slice(&bad.to_le_bytes());
        pool.pager.write_prepared_direct(&[(bad, pool.pager.page_disk_offset(bad), torn)]).unwrap();
        std::thread::scope(|sc| {
            for thread in 0..8 {
                let (pool, pids) = (&pool, &pids);
                sc.spawn(move || {
                    for round in 0..500 {
                        let pid = pids[(thread + round) % pids.len()];
                        let is_ok = if round % 2 == 0 { pool.fetch_page_read(pid).is_ok() } else { pool.fetch_page_write(pid).is_ok() };
                        assert_eq!(is_ok, pid != bad);
                        assert!(pool.fetch_page_read(bad).is_err());
                    }
                });
            }
        });
        assert!(pool.frames.iter().all(|frame| frame.pin_count.load(Ordering::Acquire) == 0));
        drop(pool);
        let _ = std::fs::remove_file(&path);
    }

    /// With several evictors, each page has to stay with its own.
    #[test]
    fn pages_survive_with_several_evictors() {
        let frames = 2 * MIN_EVICTOR_FRAMES;
        let (path, pool, pids) = pool_with_pages_in_the_file("evictors", frames, 3 * MIN_EVICTOR_FRAMES);
        assert_eq!(pool.evictors.len(), 2);
        std::thread::scope(|sc| {
            for thread in 0..4usize {
                let (pool, pids) = (&pool, &pids);
                sc.spawn(move || {
                    for round in 0..3 {
                        for i in 0..pids.len() {
                            let at = (i * 7 + thread * 311) % pids.len();
                            let mut page = pool.fetch_page_write(pids[at]).unwrap();
                            assert_eq!(page.page_id(), pids[at]);
                            page.data[1000 + thread] += 1;
                        }
                        if thread == 0 && round == 1 {
                            pool.flush_all().unwrap();
                        }
                    }
                });
            }
        });
        for (i, evictor) in pool.evictors.iter().enumerate() {
            let evictor = evictor.lock().unwrap();
            let own = evictor_frames(frames, 2, i);
            assert!(evictor.free_frames.iter().chain(&evictor.small).chain(&evictor.main).all(|fid| own.contains(fid)));
        }
        pool.flush_all().unwrap();
        pool.invalidate_all_clean();
        for &pid in &pids {
            assert_eq!(pool.fetch_page_read(pid).unwrap().data[1000..1004], [3; 4]);
        }
        drop(pool);
        let _ = std::fs::remove_file(&path);
    }

    /// The file does not have the pages yet, or only an old version.
    #[test]
    fn spilled_pages_are_not_checked_on_disk() {
        let dir = std::env::temp_dir().join(format!("dovetail_test_spilled_{}.dtdb", std::process::id()));
        let _ = std::fs::remove_file(&dir);
        let pool = Arc::new(BufferPool::new(Arc::new(Pager::open(&dir).unwrap()), 4));
        let pids: Vec<PageId> = (0..12).map(|_| pool.new_page(PageType::BTreeLeaf).unwrap().0).collect();
        assert!(!pool.spill.state.lock().unwrap().slots.is_empty());
        for &pid in &pids {
            pool.verify_page_on_disk_if_clean(pid).unwrap();
        }
        drop(pool);
        let _ = std::fs::remove_file(&dir);
    }

    /// Between the two parts of a checkpoint.
    #[test]
    fn pages_can_change_during_a_flush() {
        let dir = std::env::temp_dir().join(format!("dovetail_test_during_flush_{}.dtdb", std::process::id()));
        let _ = std::fs::remove_file(&dir);
        let pool = Arc::new(BufferPool::new(Arc::new(Pager::open(&dir).unwrap()), 8));
        let set = |pid: PageId, to: u8| pool.fetch_page_write(pid).unwrap().data[PAGE_SIZE - 1] = to;
        let on_disk = |pid: PageId| {
            let mut page = Page::new();
            pool.pager.read_page(pid, &mut page).map(|_| page.data[PAGE_SIZE - 1])
        };
        // More than the pool holds, and enough of them for both ways to write new pages.
        for count in [20, 200] {
            let pids: Vec<PageId> = (0..count).map(|_| pool.new_page(PageType::BTreeLeaf).unwrap().0).collect();
            pids.iter().for_each(|&pid| set(pid, 1));
            let flush = pool.begin_flush(|_| ()).unwrap();
            pids.iter().step_by(2).for_each(|&pid| set(pid, 2));
            let later = pool.new_page(PageType::BTreeLeaf).unwrap().0;
            set(later, 3);
            flush.finish().unwrap();
            assert!(pids.iter().all(|&pid| on_disk(pid).unwrap() == 1));
            for (i, &pid) in pids.iter().enumerate() {
                assert_eq!(pool.fetch_page_read(pid).unwrap().data[PAGE_SIZE - 1], if i % 2 == 0 { 2 } else { 1 });
            }
            // Those that moved meanwhile stay dirty as well.
            let dirty = pool.dirty_pages(None);
            assert!(dirty.contains(&later) && pids.iter().step_by(2).all(|pid| dirty.contains(pid)));

            // Given up: everything is still to be written.
            drop(pool.begin_flush(|_| ()).unwrap());
            assert_eq!(pool.dirty_pages(None), dirty);
            pool.flush_all().unwrap();
            assert!(pool.dirty_pages(None).is_empty());
            assert!(pids.iter().step_by(2).all(|&pid| on_disk(pid).unwrap() == 2));
            assert_eq!(on_disk(later).unwrap(), 3);
        }
        drop(pool);
        let _ = std::fs::remove_file(&dir);
    }

    #[test]
    fn a_change_during_a_flush_does_not_write_far_behind_the_end_of_the_file() {
        let path = std::env::temp_dir().join(format!("dovetail_test_flush_end_{}.dtdb", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let pager = Arc::new(Pager::open(&path).unwrap());
        let pool = Arc::new(BufferPool::new(pager.clone(), 512));
        pool.flush_all().unwrap();
        let pids: Vec<PageId> = (0..300).map(|_| pool.new_page(PageType::BTreeLeaf).unwrap().0).collect();
        let set = |pid: PageId, to: u8| pool.fetch_page_write(pid).unwrap().data[PAGE_SIZE - 1] = to;
        pids.iter().for_each(|&pid| set(pid, 1));
        let size = || std::fs::metadata(&path).unwrap().len();
        let before = size();
        let flush = pool.begin_flush(|_| ()).unwrap();
        let changed = [pids[299], pids[150], pids[0]];
        changed.iter().for_each(|&pid| set(pid, 2));
        assert_eq!(size(), before);
        flush.finish().unwrap();
        let on_disk = |pid: PageId| {
            let mut page = Page::new();
            pager.read_page(pid, &mut page).unwrap();
            page.data[PAGE_SIZE - 1]
        };
        assert!(pids.iter().all(|&pid| on_disk(pid) == 1));
        pool.flush_all().unwrap();
        assert!(changed.iter().all(|&pid| on_disk(pid) == 2));
        drop((pool, pager));
        let _ = std::fs::remove_file(&path);
    }

    /// Otherwise the system writes it to the disk every now and then, all at once.
    #[test]
    fn a_flush_leaves_nothing_in_the_spill_file_before_it() {
        let dir = std::env::temp_dir().join(format!("dovetail_test_spill_files_{}.dtdb", std::process::id()));
        let _ = std::fs::remove_file(&dir);
        let pool = Arc::new(BufferPool::new(Arc::new(Pager::open(&dir).unwrap()), 4));
        let set = |pid: PageId, to: u8| pool.fetch_page_write(pid).unwrap().data[PAGE_SIZE - 1] = to;
        let in_use = || pool.spill.state.lock().unwrap().files.each_ref().map(|f| f.is_some());
        let exist = || pool.spill.state.lock().unwrap().paths.each_ref().map(|p| p.exists());
        let pids: Vec<PageId> = (0..30).map(|_| pool.new_page(PageType::BTreeLeaf).unwrap().0).collect();
        for round in 1..=6u8 {
            pids.iter().for_each(|&pid| set(pid, round));
            let before = pool.spill.state.lock().unwrap().current;
            assert!(in_use()[before]);
            let flush = pool.begin_flush(|_| ()).unwrap();
            // Some change again and some are only read, so both move meanwhile.
            pids.iter().step_by(3).for_each(|&pid| set(pid, 100 + round));
            pids.iter().skip(1).step_by(3).for_each(|&pid| drop(pool.fetch_page_read(pid).unwrap()));
            assert_eq!(in_use(), [true, true]);
            flush.finish().unwrap();
            assert!(!in_use()[before] && !exist()[before] && in_use() == exist());
            for (i, &pid) in pids.iter().enumerate() {
                let expected = if i % 3 == 0 { 100 + round } else { round };
                assert_eq!(pool.fetch_page_read(pid).unwrap().data[PAGE_SIZE - 1], expected);
            }
        }
        // A flush that is given up leaves both, and the next one gets along with that.
        pids.iter().for_each(|&pid| set(pid, 50));
        for _ in 0..3 {
            drop(pool.begin_flush(|_| ()).unwrap());
            pids.iter().step_by(2).for_each(|&pid| set(pid, 51));
        }
        pool.flush_all().unwrap();
        assert_eq!((in_use(), exist()), ([false; 2], [false; 2]));
        for (i, &pid) in pids.iter().enumerate() {
            assert_eq!(pool.fetch_page_read(pid).unwrap().data[PAGE_SIZE - 1], if i % 2 == 0 { 51 } else { 50 });
        }
        drop(pool);
        let _ = std::fs::remove_file(&dir);
    }

    /// A page that is only read stays where it is in the spill file, and a changed one gets a new place.
    #[test]
    fn spilled_pages_are_written_again_only_after_a_change() {
        let dir = std::env::temp_dir().join(format!("dovetail_test_spill_once_{}.dtdb", std::process::id()));
        let _ = std::fs::remove_file(&dir);
        let pool = Arc::new(BufferPool::new(Arc::new(Pager::open(&dir).unwrap()), 4));
        let pids: Vec<PageId> = (0..30).map(|_| pool.new_page(PageType::BTreeLeaf).unwrap().0).collect();
        let value = |pid: PageId| pool.fetch_page_read(pid).unwrap().data[PAGE_SIZE - 1];
        let set = |pid: PageId, to: u8| pool.fetch_page_write(pid).unwrap().data[PAGE_SIZE - 1] = to;
        let written = || pool.spill.state.lock().unwrap().next_gen;
        pids.iter().for_each(|&pid| set(pid, 1));
        // Those that are still in memory go there as well, for the first time.
        pids.iter().for_each(|&pid| assert_eq!(value(pid), 1));
        let before = written();
        for _ in 0..5 {
            pids.iter().for_each(|&pid| assert_eq!(value(pid), 1));
        }
        assert!(written() - before <= 4, "{} pages were written", written() - before);
        assert_eq!((pool.dirty_pages(None), pool.dirty_page_count()), (pids.clone(), pids.len()));

        // One that is changed after it was read, during a flush and without one.
        for round in 2..6u8 {
            let flush = (round % 2 == 0).then(|| pool.begin_flush(|_| ()).unwrap());
            for (i, &pid) in pids.iter().enumerate() {
                value(pid);
                if i % 3 == 0 {
                    set(pid, round);
                }
            }
            flush.into_iter().for_each(|flush| flush.finish().unwrap());
            for (i, &pid) in pids.iter().enumerate() {
                assert_eq!(value(pid), if i % 3 == 0 { round } else { 1 });
            }
        }
        pool.flush_all().unwrap();
        assert_eq!((pool.dirty_page_count(), pool.spill.page_count()), (0, 0));
        assert!(pool.frames.iter().all(|f| !f.in_spill.load(Ordering::Acquire)));
        for (i, &pid) in pids.iter().enumerate() {
            let mut page = Page::new();
            pool.pager.read_page(pid, &mut page).unwrap();
            assert_eq!(page.data[PAGE_SIZE - 1], if i % 3 == 0 { 5 } else { 1 });
        }
        drop(pool);
        let _ = std::fs::remove_file(&dir);
    }

    /// The only clean page is latched, and all others belong to an open transaction.
    #[test]
    fn a_latched_clean_page_does_not_prevent_eviction() {
        let dir = std::env::temp_dir().join(format!("dovetail_test_latched_{}.dtdb", std::process::id()));
        let _ = std::fs::remove_file(&dir);
        let pool = Arc::new(BufferPool::new(Arc::new(Pager::open(&dir).unwrap()), 16));
        let pids: Vec<PageId> = (0..32).map(|_| pool.new_page(PageType::BTreeLeaf).unwrap().0).collect();
        pool.flush_all().unwrap();
        pool.begin_write_txn();
        for &pid in &pids[..15] {
            pool.fetch_page_write(pid).unwrap().mark_dirty();
        }
        drop(pool.fetch_page_read(pids[15]).unwrap());
        let clean: Vec<_> = pool.frames.iter().filter(|f| !f.dirty.load(Ordering::Acquire)).collect();
        assert_eq!(clean.len(), 1);
        let latch = clean[0].page.read().unwrap();
        for &pid in &pids[16..] {
            assert_eq!(pool.fetch_page_read(pid).unwrap().page_id(), pid);
        }
        drop(latch);
        pool.end_write_txn();
        drop(pool);
        let _ = std::fs::remove_file(&dir);
    }

    /// Fills a 4-frame pool with 8 dirty pages (4 resident, 4 spilled), starts a flush that stalls on
    /// the page held in the highest-numbered frame, runs `during` while it is stalled, then lets it finish.
    fn with_stalled_flush(tag: &str, during: impl FnOnce(&BufferPool, &[PageId])) {
        const VALUE_AT: usize = 64;
        let dir = std::env::temp_dir().join(format!(
            "dovetail_test_flush_{}_{}.dtdb",
            tag,
            std::process::id()
        ));
        let _ = std::fs::remove_file(&dir);
        let pool = Arc::new(BufferPool::new(Arc::new(Pager::open(&dir).unwrap()), 4));
        let pids: Vec<PageId> = (0..8)
            .map(|_| pool.new_page(PageType::BTreeLeaf).unwrap().0)
            .collect();
        // Persist an old version of every page, then dirty them all with the new version.
        for value in [1u8, 2] {
            for &pid in &pids {
                pool.fetch_page_write(pid).unwrap().data[VALUE_AT] = value;
            }
            if value == 1 {
                pool.flush_all().unwrap();
            }
        }

        let last = &pool.frames[3];
        std::thread::scope(|sc| {
            last.pin_count.fetch_add(1, Ordering::AcqRel);
            let latch = last.page.write().unwrap();
            let flush = sc.spawn(|| pool.flush_all());
            // Everything the flush can process before the stalled page is done well within this time.
            std::thread::sleep(std::time::Duration::from_millis(200));
            during(&pool, &pids);
            drop(latch);
            last.pin_count.fetch_sub(1, Ordering::Release);
            flush.join().unwrap().unwrap();
        });

        for &pid in &pids {
            let mut on_disk = Page::new();
            pool.pager.read_page(pid, &mut on_disk).unwrap();
            assert_eq!(on_disk.data[VALUE_AT], 2, "flush skipped dirty page {pid}");
            assert_eq!(pool.fetch_page_read(pid).unwrap().data[VALUE_AT], 2);
        }
        drop(pool);
        let _ = std::fs::remove_file(&dir);
    }

    /// Regression: a reader that reloads a spilled dirty page during a flush must not hide it from
    /// that flush; the WAL is reset afterwards, so a skipped page would be lost on crash.
    #[test]
    fn flush_does_not_skip_pages_reloaded_by_readers() {
        with_stalled_flush("skip", |pool, pids| {
            let spilled: Vec<PageId> =
                pool.spill.state.lock().unwrap().slots.keys().copied().collect();
            assert!(!spilled.is_empty() && spilled.iter().all(|p| pids.contains(p)));
            for pid in spilled {
                drop(pool.fetch_page_read(pid).unwrap());
            }
        });
    }

    /// Regression: while a flush is in flight, readers that evict and reload a page must still see its
    /// latest contents instead of the old version in `.dtdb`.
    #[test]
    fn readers_never_see_stale_pages_during_flush() {
        with_stalled_flush("stale", |pool, pids| {
            let held = pool.frames[3].page_id.load(Ordering::Acquire);
            for _ in 0..3 {
                for &pid in pids.iter().filter(|&&pid| pid != held) {
                    let seen = pool.fetch_page_read(pid).unwrap().data[64];
                    assert_eq!(seen, 2, "stale read of page {pid} during flush");
                }
            }
        });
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
        let pool = Arc::new(BufferPool::new(Arc::new(Pager::open(&dir).unwrap()), FRAMES));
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

    /// Readers find frames without the page table while pages are constantly evicted and reloaded.
    #[test]
    fn readers_get_the_right_page_while_frames_are_reused() {
        const PAGES: u32 = 40;
        let path = std::env::temp_dir().join(format!("dovetail_hints_{}.dtdb", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let pool = Arc::new(BufferPool::new(Arc::new(Pager::open(&path).unwrap()), 8));
        // Every page holds its own id and a counter, twice.
        let write = |page: &mut Page, pid: PageId, n: u32| {
            for at in [1000, 15_000] {
                page.data[at..at + 4].copy_from_slice(&pid.to_le_bytes());
                page.data[at + 4..at + 8].copy_from_slice(&n.to_le_bytes());
            }
        };
        let read = |page: &Page, at: usize| {
            let number = |at: usize| u32::from_le_bytes(page.data[at..at + 4].try_into().unwrap());
            (number(at), number(at + 4))
        };
        let pids: Vec<PageId> = (0..PAGES)
            .map(|_| {
                let (pid, mut page) = pool.new_page(PageType::BTreeLeaf).unwrap();
                write(&mut page, pid, 0);
                pid
            })
            .collect();
        let stop = AtomicBool::new(false);
        std::thread::scope(|s| {
            for r in 0..4usize {
                let (pool, pids, stop, read) = (&pool, &pids, &stop, &read);
                s.spawn(move || {
                    let mut last = vec![0; pids.len()];
                    let mut x = r + 1;
                    while !stop.load(Ordering::Relaxed) {
                        x = x.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                        // Some pages are read much more often than others.
                        let i = (x >> 8) % if x & 1 == 0 { 4 } else { pids.len() };
                        let page = pool.fetch_page_read(pids[i]).unwrap();
                        let (pid, n) = read(&page, 1000);
                        assert_eq!((pid, n), read(&page, 15_000));
                        assert_eq!(pid, pids[i]);
                        assert!(n >= last[i], "page {pid} went back from {} to {n}", last[i]);
                        last[i] = n;
                    }
                });
            }
            for n in 1..=20_000u32 {
                let pid = pids[(n.wrapping_mul(2_654_435_761) >> 16) as usize % pids.len()];
                write(&mut pool.fetch_page_write(pid).unwrap(), pid, n);
                if n % 1000 == 0 {
                    pool.flush_all().unwrap();
                }
            }
            stop.store(true, Ordering::Relaxed);
        });
        let stats = pool.stats();
        assert!(stats.hits > 1000 && stats.misses > 1000, "{stats:?}");
        assert!(pool.frames.iter().all(|f| f.pin_count.load(Ordering::Relaxed) == 0));
        drop(pool);
        let _ = std::fs::remove_file(&path);
    }

    /// A reader may still hold the latch of a page that was freed meanwhile. Its frame must not be
    /// waited for, because the reader itself may need another frame before it lets go.
    #[test]
    fn frame_of_a_freed_page_is_not_reused_while_it_is_read() {
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let path = std::env::temp_dir().join(format!("dovetail_freed_{}.dtdb", std::process::id()));
            let _ = std::fs::remove_file(&path);
            let pool = Arc::new(BufferPool::new(Arc::new(Pager::open(&path).unwrap()), 4));
            let pid = pool.new_page(PageType::BTreeLeaf).unwrap().0;
            drop(pool.fetch_page_read(pid).unwrap()); // remembers the frame
            let page = pool.fetch_page_read(pid).unwrap();
            assert!(!page.pinned);
            pool.free_page(pid).unwrap();
            let fid = pool.frames.iter().position(|f| std::ptr::eq(f, page.frame)).unwrap();
            {
                // Makes it the next victim.
                let mut evictor = pool.evictors[0].lock().unwrap();
                evictor.small.retain(|&f| f != fid);
                evictor.main.retain(|&f| f != fid);
                evictor.free_frames.push(fid);
            }
            let other = pool.new_page(PageType::BTreeLeaf).unwrap().0;
            assert_ne!(pool.page_table[shard_index(other)].read().unwrap()[&other], fid);
            drop(page);
            drop(pool);
            let _ = std::fs::remove_file(&path);
            done.send(()).unwrap();
        });
        finished
            .recv_timeout(std::time::Duration::from_secs(20))
            .expect("waits for a frame that is still being read");
    }
}
