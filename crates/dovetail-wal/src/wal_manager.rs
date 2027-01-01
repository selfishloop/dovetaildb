use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use dovetail_common::{crc32c, sync_file_data, DovetailError, Lsn, Result, TxnId};

use crate::record::{WalPayload, WalRecord};

pub const WAL_HEADER_SIZE: usize = 64;
const WAL_MAGIC: &[u8; 8] = b"DTWAL001";
/// Default pre-allocated WAL segment size (256 KiB): avoids tiny 4KB-by-4KB OS growth stalls
/// while keeping small databases compact (high-throughput workloads can raise via `DatabaseOptions`).
pub const DEFAULT_PREALLOC_BYTES: u64 = 256 * 1024;

/// So many bytes of a large commit are written at once.
const AT_ONCE: usize = 128 * 1024;

/// So much of the file is not given back before the database is closed.
const MOST_KEPT: u64 = 32 * 1024 * 1024;

/// A large transaction starts to bring its records to the disk each time that it has written so many.
const EARLY_SYNC_BYTES: u64 = 4 * 1024 * 1024;

/// The longest time that a flush leader waits for more commits.
const MAX_GATHER_TIME: Duration = Duration::from_millis(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncMode {
    /// Every Group Commit batch issues `sync_data()` (equivalent to SQLite `synchronous=FULL`).
    Full,
    /// Commits write sequentially to OS page cache; `sync_data()` runs at checkpoint
    /// (equivalent to SQLite `journal_mode=WAL; synchronous=NORMAL`).
    Normal,
}

#[derive(Debug, Clone, Copy)]
pub struct WalHeader {
    pub epoch: u64,
    pub base_lsn: Lsn,
    pub checkpoint_lsn: Lsn,
    /// Where the first record is. Those before it are in the pages of the database.
    pub start: u64,
}

/// The end of the log at the moment of a checkpoint.
#[derive(Debug, Clone, Copy)]
pub struct WalCut {
    pos: u64,
    pub lsn: Lsn,
}

impl WalHeader {
    pub fn encode(&self) -> [u8; WAL_HEADER_SIZE] {
        let mut buf = [0u8; WAL_HEADER_SIZE];
        buf[4..12].copy_from_slice(WAL_MAGIC);
        buf[12..20].copy_from_slice(&self.epoch.to_le_bytes());
        buf[20..28].copy_from_slice(&self.base_lsn.to_le_bytes());
        buf[28..36].copy_from_slice(&self.checkpoint_lsn.to_le_bytes());
        // Before version 0.2.0-beta.3 there was always 0 here.
        buf[36..44].copy_from_slice(&(self.start - WAL_HEADER_SIZE as u64).to_le_bytes());
        let crc = crc32c(&buf[4..WAL_HEADER_SIZE]);
        buf[0..4].copy_from_slice(&crc.to_le_bytes());
        buf
    }

    pub fn decode(buf: &[u8; WAL_HEADER_SIZE]) -> Result<Self> {
        let stored_crc = u32::from_le_bytes(buf[0..4].try_into().unwrap());
        let actual_crc = crc32c(&buf[4..WAL_HEADER_SIZE]);
        if stored_crc != actual_crc || &buf[4..12] != WAL_MAGIC {
            return Err(DovetailError::WalError("Corrupted or invalid WAL header".into()));
        }
        Ok(Self {
            epoch: u64::from_le_bytes(buf[12..20].try_into().unwrap()),
            base_lsn: u64::from_le_bytes(buf[20..28].try_into().unwrap()),
            checkpoint_lsn: u64::from_le_bytes(buf[28..36].try_into().unwrap()),
            start: u64::from_le_bytes(buf[36..44].try_into().unwrap()).saturating_add(WAL_HEADER_SIZE as u64),
        })
    }
}

struct GroupCommitState {
    staging: Vec<u8>,
    /// Pre-allocated double-buffer swapped with `staging` on flush so 32–256 concurrent writers
    /// never trigger `Vec::new()` -> repeated `realloc()` growth while holding `group_state`!
    spare_staging: Vec<u8>,
    staged_max_lsn: Lsn,
    flushing_max_lsn: Lsn,
    flushed_lsn: Lsn,
    /// Highest LSN whose flush batch failed on disk (e.g. ENOSPC / I/O error).
    /// Ensures followers in the failed batch NEVER falsely observe `flushed_lsn >= target_lsn`
    /// or re-enter as leader with an empty staging buffer!
    failed_up_to_lsn: Lsn,
    last_flush_err: Option<String>,
    flush_in_progress: bool,
    flush_gen: usize,
    chunked_waiters: usize,
    flushes_count: u64,
    batches_merged: u64,
    /// Commits staged for the next flush.
    staged_commits: usize,
    /// Commits of the last flush and commits staged while it ran: the writers that are likely to
    /// commit again soon.
    recent_writers: usize,
    last_flush_end: Instant,
    /// Duration of the last flush.
    last_flush_time: Duration,
    gather: GatherChoice,
}

/// Decides whether flush leaders wait for more commits. Waiting doubles the throughput of writers
/// that commit again at once, but slows down those that do other work first. So this measures: now
/// and then it tries the other way for some flushes, and keeps it if clearly more commits per
/// second were flushed.
struct GatherChoice {
    /// The way in use, or the one on trial.
    wait: bool,
    on_trial: bool,
    /// Commits per second of the way in use, before the trial.
    rate: f64,
    /// Flushes since the last change, and after how many of them the next one is due.
    flushes: u32,
    period: u32,
    /// Flushes between the last two trials.
    trial_distance: u32,
    commits: usize,
    since: Instant,
}

impl GatherChoice {
    /// Flushes whose rate is compared.
    const MEASURED: u32 = 16;
    /// Flushes after a change that are not measured.
    const SETTLE: u32 = 4;
    const MIN_DISTANCE: u32 = Self::SETTLE + Self::MEASURED;
    const MAX_DISTANCE: u32 = 640;

    fn new() -> Self {
        Self {
            wait: false,
            on_trial: false,
            rate: 0.0,
            flushes: 0,
            period: Self::MIN_DISTANCE,
            trial_distance: Self::MIN_DISTANCE,
            commits: 0,
            since: Instant::now(),
        }
    }

    fn flushed(&mut self, commits: usize, now: Instant) {
        self.flushes += 1;
        self.commits += commits;
        if self.flushes + Self::MEASURED == self.period {
            self.commits = 0;
            self.since = now;
        }
        if self.flushes < self.period {
            return;
        }
        let rate = self.commits as f64 / (now - self.since).as_secs_f64().max(1e-9);
        self.flushes = 0;
        if !self.on_trial {
            self.rate = rate;
            self.on_trial = true;
            self.wait = !self.wait;
            self.period = Self::MIN_DISTANCE;
            return;
        }
        self.on_trial = false;
        if rate > self.rate * 1.1 {
            self.trial_distance = Self::MIN_DISTANCE;
        } else {
            self.wait = !self.wait;
            self.trial_distance = (self.trial_distance * 2).min(Self::MAX_DISTANCE);
        }
        self.period = self.trial_distance;
    }
}

struct WalDiskState {
    file: Option<File>,
    write_pos: u64,
    prealloc_size: u64,
    initial_prealloc_size: u64,
    /// Everything before this offset has been written, so it has blocks on the disk.
    filled_to: u64,
    /// Nothing has been written since the log was opened.
    just_opened: bool,
    /// What stands behind the log is from before the last checkpoint. After a crash there may be parts of a
    /// transaction that was not finished, whose numbers could follow those of new records.
    is_rest_old: bool,
    header: WalHeader,
}

/// Copies the bytes from `from` to `end` to the place `to`, which is before them, and moves both on.
fn copy_down(file: &mut File, from: &mut u64, to: &mut u64, end: u64) -> Result<()> {
    let mut buf = vec![0u8; (end - *from).min(1024 * 1024) as usize];
    while *from < end {
        let part = &mut buf[..(end - *from).min(1024 * 1024) as usize];
        file.seek(SeekFrom::Start(*from))?;
        file.read_exact(part)?;
        file.seek(SeekFrom::Start(*to))?;
        file.write_all(part)?;
        *from += part.len() as u64;
        *to += part.len() as u64;
    }
    Ok(())
}

/// The thread of [`write_beside`], and the buffers that it has written.
type Writer<'s> = (std::thread::ScopedJoinHandle<'s, Result<()>>, Receiver<Vec<u8>>);

/// Starts a thread that writes what it is handed over, so that the next records are made meanwhile. Without
/// one, for which the caller must be prepared, there is only one processor or the system refuses.
fn write_beside<'s, W>(scope: &'s std::thread::Scope<'s, '_>, write: &'s Mutex<W>) -> (SyncSender<Vec<u8>>, Option<Writer<'s>>)
where
    W: FnMut(&[u8]) -> Result<()> + Send,
{
    static PROCESSORS: OnceLock<usize> = OnceLock::new();
    let (hand_over, buffers) = std::sync::mpsc::sync_channel::<Vec<u8>>(1);
    let (give_back, free) = std::sync::mpsc::channel();
    if *PROCESSORS.get_or_init(|| std::thread::available_parallelism().map_or(1, |n| n.get())) < 2 {
        return (hand_over, None);
    }
    let thread = std::thread::Builder::new().name("dovetail-log-write".into()).spawn_scoped(scope, move || {
        let mut write = write.lock().unwrap();
        for buf in buffers {
            write(&buf)?;
            let _ = give_back.send(buf);
        }
        Ok(())
    });
    (hand_over, thread.ok().map(|thread| (thread, free)))
}

impl WalDiskState {
    /// Leaves the position behind the header.
    fn write_header(&mut self) -> Result<()> {
        let Some(file) = &mut self.file else {
            return Err(DovetailError::InvalidArgument("Database is opened in read-only mode".into()));
        };
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&self.header.encode())?;
        Ok(())
    }

    /// Writes zeros ahead of the log, whose next record ends at `needed_end`. Syncing a record that
    /// reached a part of the file for the first time also has to write metadata of the file: on Linux
    /// that a hole was filled, on Windows how far the file has valid data. That takes about as long
    /// again as the record itself.
    fn fill_ahead(&mut self, needed_end: u64) {
        const MIN_STEP: u64 = 64 * 1024;
        const MAX_STEP: u64 = 1024 * 1024;
        static ZEROS: [u8; MIN_STEP as usize] = [0; MIN_STEP as usize];
        if needed_end <= self.filled_to {
            return;
        }
        // Large batches gain nothing: they would only write everything twice.
        let step = needed_end.clamp(MIN_STEP, MAX_STEP);
        let target = (needed_end + step).min(self.prealloc_size);
        self.filled_to = needed_end;
        // A program that opens the database for one commit would wait for zeros nobody uses, and
        // after an earlier run this part of the file often has its blocks already.
        if std::mem::take(&mut self.just_opened) {
            return;
        }
        if !cfg!(any(target_os = "linux", windows, test)) || needed_end - self.write_pos >= MIN_STEP {
            return;
        }
        let Some(file) = &mut self.file else { return };
        // Only makes syncs faster, so the log goes on without it if the disk is full.
        if file.seek(SeekFrom::Start(needed_end)).is_err() {
            return;
        }
        while self.filled_to < target {
            let n = (target - self.filled_to).min(MIN_STEP);
            if file.write_all(&ZEROS[..n as usize]).is_err() {
                return;
            }
            self.filled_to += n;
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct WalStats {
    pub current_lsn: Lsn,
    pub flushed_lsn: Lsn,
    pub flushes_count: u64,
    pub batches_merged: u64,
    pub wal_bytes_written: u64,
    pub total_wal_bytes_written: u64,
    pub sync_calls: u64,
}

/// High-throughput Pre-Allocated Physiological WAL with Leader-Follower Group Commit.
///
/// Multiple concurrent threads append compact physiological records into the staging buffer.
/// When committing, one thread becomes the Flush Leader and writes + fsyncs the entire accumulated
/// batch in a single sequential I/O while follower threads wait on a condvar.
pub struct WalManager {
    path: PathBuf,
    sync_mode: SyncMode,
    encryption_key: Option<[u8; 32]>,
    next_lsn: AtomicU64,
    group_state: Mutex<GroupCommitState>,
    /// Two-slot generation condvars: `group_cvs[flush_gen & 1]` holds waiters for the currently
    /// flushing batch (woken with `notify_all`), while `group_cvs[(flush_gen + 1) & 1]` holds
    /// waiters staged for the next batch (woken with `notify_one` to pick a single leader!).
    group_cvs: [Condvar; 2],
    disk: Mutex<WalDiskState>,
    /// Copy of `GroupCommitState::staged_commits` for the leader that waits for more commits.
    staged_commits: AtomicUsize,
    total_wal_bytes_written: AtomicU64,
    /// The bytes from the start of the log to `write_pos`, to be read without the locks.
    wal_bytes: AtomicU64,
    sync_calls: AtomicU64,
}

impl WalManager {
    pub fn open(
        path: impl AsRef<Path>,
        sync_mode: SyncMode,
        initial_next_lsn: Lsn,
        prealloc_bytes: u64,
    ) -> Result<Self> {
        Self::open_with_key(path, sync_mode, initial_next_lsn, prealloc_bytes, None)
    }

    /// Opens a lightweight read-only WAL handle (never creates or modifies `.dtwal`).
    pub fn open_read_only(path: impl AsRef<Path>, initial_next_lsn: Lsn) -> Self {
        let start_lsn = initial_next_lsn.max(1);
        let flushed = start_lsn.saturating_sub(1);
        Self {
            path: path.as_ref().to_path_buf(),
            sync_mode: SyncMode::Normal,
            encryption_key: None,
            next_lsn: AtomicU64::new(start_lsn),
            group_state: Mutex::new(GroupCommitState {
                staging: Vec::new(),
                spare_staging: Vec::new(),
                staged_max_lsn: flushed,
                flushing_max_lsn: flushed,
                flushed_lsn: flushed,
                failed_up_to_lsn: 0,
                last_flush_err: None,
                flush_in_progress: false,
                flush_gen: 0,
                chunked_waiters: 0,
                flushes_count: 0,
                batches_merged: 0,
                staged_commits: 0,
                recent_writers: 0,
                last_flush_end: Instant::now(),
                last_flush_time: Duration::ZERO,
                gather: GatherChoice::new(),
            }),
            group_cvs: [Condvar::new(), Condvar::new()],
            disk: Mutex::new(WalDiskState {
                file: None,
                write_pos: WAL_HEADER_SIZE as u64,
                prealloc_size: 0,
                initial_prealloc_size: 0,
                filled_to: 0,
                just_opened: true,
                is_rest_old: false,
                header: WalHeader {
                    epoch: 1,
                    base_lsn: start_lsn,
                    checkpoint_lsn: 0,
                    start: WAL_HEADER_SIZE as u64,
                },
            }),
            staged_commits: AtomicUsize::new(0),
            total_wal_bytes_written: AtomicU64::new(0),
            wal_bytes: AtomicU64::new(0),
            sync_calls: AtomicU64::new(0),
        }
    }

    pub fn open_with_key(
        path: impl AsRef<Path>,
        sync_mode: SyncMode,
        initial_next_lsn: Lsn,
        prealloc_bytes: u64,
        encryption_key: Option<[u8; 32]>,
    ) -> Result<Self> {
        Self::open_with_key_and_tail(path, sync_mode, initial_next_lsn, prealloc_bytes, encryption_key, None)
    }

    /// Opens the WAL using an already-scanned `(valid_end_offset, max_lsn)` from crash recovery
    /// so `.dtwal` is NEVER scanned twice on startup!
    pub fn open_with_key_and_tail(
        path: impl AsRef<Path>,
        sync_mode: SyncMode,
        initial_next_lsn: Lsn,
        prealloc_bytes: u64,
        encryption_key: Option<[u8; 32]>,
        known_tail: Option<(u64, Lsn)>,
    ) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let prealloc_size = prealloc_bytes.max(64 * 1024);

        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(&path)?;

        let mut file_len = file.metadata()?.len();
        let is_new = file_len < WAL_HEADER_SIZE as u64;
        let (header, write_pos, start_lsn) = if file_len < WAL_HEADER_SIZE as u64 {
            let hdr = WalHeader {
                epoch: 1,
                base_lsn: initial_next_lsn.max(1),
                checkpoint_lsn: 0,
                start: WAL_HEADER_SIZE as u64,
            };
            file.set_len(prealloc_size)?;
            file_len = prealloc_size;
            file.seek(SeekFrom::Start(0))?;
            file.write_all(&hdr.encode())?;
            // Write 8-byte zero sentinel at offset 64 to mark clean end-of-log
            file.write_all(&[0u8; 8])?;
            file.sync_data()?;
            (hdr, WAL_HEADER_SIZE as u64, hdr.base_lsn)
        } else {
            use std::io::Read;
            let mut hdr_buf = [0u8; WAL_HEADER_SIZE];
            file.seek(SeekFrom::Start(0))?;
            file.read_exact(&mut hdr_buf)?;
            let hdr = WalHeader::decode(&hdr_buf)?;

            let (valid_end_offset, max_lsn) = match known_tail {
                Some(t) => t,
                None => crate::recovery::scan_wal_tail_with_key(
                    &mut file,
                    hdr.start,
                    hdr.base_lsn,
                    encryption_key.as_ref(),
                )?,
            };
            let next_lsn = max_lsn.saturating_add(1).max(initial_next_lsn).max(hdr.base_lsn);
            (hdr, valid_end_offset, next_lsn)
        };

        let flushed = start_lsn.saturating_sub(1);

        Ok(Self {
            path,
            sync_mode,
            encryption_key,
            next_lsn: AtomicU64::new(start_lsn),
            group_state: Mutex::new(GroupCommitState {
                staging: Vec::with_capacity(64 * 1024),
                spare_staging: Vec::with_capacity(64 * 1024),
                staged_max_lsn: flushed,
                flushing_max_lsn: flushed,
                flushed_lsn: flushed,
                failed_up_to_lsn: 0,
                last_flush_err: None,
                flush_in_progress: false,
                flush_gen: 0,
                chunked_waiters: 0,
                flushes_count: 0,
                batches_merged: 0,
                staged_commits: 0,
                recent_writers: 0,
                last_flush_end: Instant::now(),
                last_flush_time: Duration::ZERO,
                gather: GatherChoice::new(),
            }),
            group_cvs: [Condvar::new(), Condvar::new()],
            disk: Mutex::new(WalDiskState {
                file: Some(file),
                write_pos,
                prealloc_size: file_len,
                initial_prealloc_size: prealloc_size,
                filled_to: write_pos,
                just_opened: true,
                is_rest_old: is_new,
                header,
            }),
            staged_commits: AtomicUsize::new(0),
            total_wal_bytes_written: AtomicU64::new(0),
            wal_bytes: AtomicU64::new(write_pos.saturating_sub(header.start)),
            sync_calls: AtomicU64::new(0),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn sync_mode(&self) -> SyncMode {
        self.sync_mode
    }

    pub fn current_lsn(&self) -> Lsn {
        self.next_lsn.load(Ordering::Acquire).saturating_sub(1)
    }

    /// The size of the log since the last checkpoint. Unlike `stats`, does not wait for a flush: every
    /// commit asks for it, and whoever waits with `group_state` locked keeps all others from joining the
    /// next flush.
    #[inline]
    pub fn wal_bytes(&self) -> u64 {
        self.wal_bytes.load(Ordering::Acquire)
    }

    fn set_wal_bytes(&self, disk: &WalDiskState) {
        self.wal_bytes.store(disk.write_pos.saturating_sub(disk.header.start), Ordering::Release);
    }

    pub fn stats(&self) -> WalStats {
        let g = self.group_state.lock().unwrap();
        let d = self.disk.lock().unwrap();
        WalStats {
            current_lsn: self.current_lsn(),
            flushed_lsn: g.flushed_lsn,
            flushes_count: g.flushes_count,
            batches_merged: g.batches_merged,
            wal_bytes_written: d.write_pos.saturating_sub(d.header.start),
            total_wal_bytes_written: self.total_wal_bytes_written.load(Ordering::Relaxed),
            sync_calls: self.sync_calls.load(Ordering::Relaxed),
        }
    }

    /// Appends a single WAL record into the staging buffer (without flushing yet) and returns its LSN.
    pub fn append(&self, txn_id: TxnId, prev_lsn: Lsn, payload: WalPayload) -> Lsn {
        let mut g = self.group_state.lock().unwrap();
        let lsn = self.next_lsn.fetch_add(1, Ordering::AcqRel);
        let rec = WalRecord {
            lsn,
            txn_id,
            prev_lsn,
            payload,
        };
        rec.encode_into(&mut g.staging);
        g.staged_max_lsn = lsn;
        lsn
    }

    /// Zero-allocation streaming batch commit: lets the caller encode PutRow records directly into
    /// the staging buffer using a contiguous pre-reserved LSN range, followed by CommitTxn + Group Commit
    /// under a SINGLE fused `group_state` lock acquisition!
    pub fn commit_streaming_batch<F>(&self, txn_id: TxnId, record_count: usize, encoder: F) -> Result<Lsn>
    where
        F: FnOnce(Lsn, &mut Vec<u8>) -> Result<()>,
    {
        let total_lsns = (record_count as u64) + 1; // records + CommitTxn
        let mut g = self.group_state.lock().unwrap();
        let first_lsn = self.next_lsn.fetch_add(total_lsns, Ordering::AcqRel);
        let commit_lsn = first_lsn + (record_count as u64);
        let prev_len = g.staging.len();
        if let Err(e) = encoder(first_lsn, &mut g.staging) {
            g.staging.truncate(prev_len);
            return Err(e);
        }
        let prev_lsn = if record_count > 0 { commit_lsn - 1 } else { 0 };
        WalRecord::encode_commit_into(commit_lsn, txn_id, prev_lsn, &mut g.staging);
        g.staged_max_lsn = commit_lsn;
        g.batches_merged += 1;
        g.staged_commits += 1;
        self.staged_commits.store(g.staged_commits, Ordering::Release);
        self.flush_to_lsn_locked(g, commit_lsn)?;
        Ok(commit_lsn)
    }

    /// Bounded-RAM chunked WAL commit for huge single transactions (e.g. > 2 MiB spilled WAL arena).
    /// Streams one `WalRecord` chunk at a time straight to `.dtwal` (never allocating a giant contiguous
    /// staging buffer), appends `CommitTxn` + zero sentinel, and calls `sync_data()` once at the end.
    pub fn commit_chunked_batch<F>(
        &self,
        txn_id: TxnId,
        record_count: usize,
        mut feed_chunk: F,
    ) -> Result<Lsn>
    where
        F: FnMut(usize, Lsn, Lsn, &mut Vec<u8>) -> Result<()>,
    {
        // Flush any previously staged group-commit records so LSN order in `.dtwal` stays monotonic.
        let pre_lsn = self.current_lsn();
        if pre_lsn > 0 {
            self.flush_to_lsn(pre_lsn)?;
        }

        // Wait for any active flush leader, then take exclusive flush ownership across our streamed chunks.
        let (first_lsn, commit_lsn) = {
            let mut g = self.group_state.lock().unwrap();
            g.chunked_waiters += 1;
            while g.flush_in_progress {
                let slot = g.flush_gen & 1;
                g = self.group_cvs[slot].wait(g).unwrap();
            }
            g.chunked_waiters -= 1;
            g.flush_in_progress = true;
            let total_lsns = (record_count as u64) + 1;
            let first = self.next_lsn.fetch_add(total_lsns, Ordering::AcqRel);
            let commit = first + (record_count as u64);
            if commit > g.staged_max_lsn {
                g.staged_max_lsn = commit;
            }
            g.flushing_max_lsn = commit;
            g.batches_merged += 1;
            (first, commit)
        };

        let io_res = (|| -> Result<()> {
            let mut disk_guard = self.disk.lock().unwrap();
            let disk = &mut *disk_guard;
            let Some(ref mut file) = disk.file else {
                return Err(DovetailError::InvalidArgument(
                    "Database is opened in read-only mode".into(),
                ));
            };

            let mut chunk_buf: Vec<u8> = vec![];
            let mut prev_lsn = 0u64;
            let mut cur_lsn = first_lsn;

            let start = disk.write_pos;
            let write_segment = |file: &mut File,
                                 disk_pos: &mut u64,
                                 prealloc: &mut u64,
                                 enc_key: Option<&[u8; 32]>,
                                 raw: &[u8],
                                 total_bytes: &AtomicU64|
             -> Result<()> {
                let enc_storage: Vec<u8>;
                let to_write: &[u8] = if let Some(k) = enc_key {
                    enc_storage = WalRecord::encrypt_batch(raw, k);
                    &enc_storage
                } else {
                    raw
                };
                let needed_end = *disk_pos + to_write.len() as u64 + 8;
                if needed_end > *prealloc {
                    // The longer it gets, the larger the steps: on Windows each of them makes the sync slower.
                    const GROW_STEP: u64 = 1024 * 1024;
                    let step = (needed_end - start).clamp(GROW_STEP, 16 * GROW_STEP) / GROW_STEP * GROW_STEP;
                    let rounded = needed_end.div_ceil(step) * step;
                    file.set_len(rounded)?;
                    *prealloc = rounded;
                }
                file.seek(SeekFrom::Start(*disk_pos))?;
                file.write_all(to_write)?;
                total_bytes.fetch_add(to_write.len() as u64, Ordering::Relaxed);
                *disk_pos += to_write.len() as u64;
                Ok(())
            };

            let written = AtomicU64::new(start);
            let write = Mutex::new(|bytes: &[u8]| {
                let (pos, size) = (&mut disk.write_pos, &mut disk.prealloc_size);
                write_segment(file, pos, size, self.encryption_key.as_ref(), bytes, &self.total_wal_bytes_written)?;
                written.store(*pos, Ordering::Relaxed);
                Ok(())
            });
            std::thread::scope(|scope| -> Result<()> {
                let mut early = None;
                let mut synced_to = start;
                let (hand_over, writer) = write_beside(scope, &write);
                let (mut buf, mut spare) = (Vec::with_capacity(AT_ONCE + AT_ONCE / 2), 2);
                for chunk_idx in 0..record_count {
                    feed_chunk(chunk_idx, cur_lsn, prev_lsn, &mut buf)?;
                    prev_lsn = cur_lsn;
                    cur_lsn += 1;
                    if buf.len() < AT_ONCE && chunk_idx + 1 < record_count {
                        continue;
                    }
                    match &writer {
                        Some((_, free)) => {
                            if hand_over.send(buf).is_err() {
                                // It tells why below.
                                break;
                            }
                            buf = if spare > 0 {
                                spare -= 1;
                                Vec::with_capacity(AT_ONCE + AT_ONCE / 2)
                            } else {
                                free.recv().unwrap_or_default()
                            };
                        }
                        None => (write.lock().unwrap())(&buf)?,
                    }
                    buf.clear();
                    // On Windows this made commits slower.
                    let written = written.load(Ordering::Relaxed);
                    if cfg!(not(windows)) && self.sync_mode == SyncMode::Full && written - synced_to >= EARLY_SYNC_BYTES {
                        synced_to = written;
                        // If it still syncs what came before, the next one takes this along.
                        let (tell, _) = early.get_or_insert_with(|| self.sync_early(scope));
                        let _ = tell.try_send(());
                    }
                }
                drop(hand_over);
                if let Some((thread, _)) = writer {
                    thread.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic))?;
                }
                if let Some((tell, thread)) = early {
                    drop(tell);
                    if let Some(thread) = thread {
                        thread.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic))?;
                    }
                }
                Ok(())
            })?;

            // Encode final CommitTxn record + 8-byte zero sentinel and sync once.
            chunk_buf.clear();
            WalRecord::encode_commit_into(commit_lsn, txn_id, prev_lsn, &mut chunk_buf);
            write_segment(
                file,
                &mut disk.write_pos,
                &mut disk.prealloc_size,
                self.encryption_key.as_ref(),
                &chunk_buf,
                &self.total_wal_bytes_written,
            )?;
            file.write_all(&[0u8; 8])?;
            self.total_wal_bytes_written.fetch_add(8, Ordering::Relaxed);
            if self.sync_mode == SyncMode::Full {
                sync_file_data(file)?;
                self.sync_calls.fetch_add(1, Ordering::Relaxed);
            }
            Ok(())
        })();
        self.set_wal_bytes(&self.disk.lock().unwrap());

        let mut g_post = self.group_state.lock().unwrap();
        g_post.flush_in_progress = false;
        let done_slot = g_post.flush_gen & 1;
        g_post.flush_gen = g_post.flush_gen.wrapping_add(1);
        let next_slot = g_post.flush_gen & 1;
        if io_res.is_ok() {
            if commit_lsn > g_post.flushed_lsn {
                g_post.flushed_lsn = commit_lsn;
            }
            g_post.flushes_count += 1;
        }
        self.group_cvs[done_slot].notify_all();
        self.group_cvs[next_slot].notify_all();
        drop(g_post);
        io_res?;
        Ok(commit_lsn)
    }

    /// Starts a thread that brings to the disk what is in the log, each time that it is told to. The
    /// sync at the end still covers everything and only gets shorter, so it does not matter if there
    /// is no thread. But an error of the thread has to fail the commit: the sync at the end may not
    /// report it again. The thread has a file handle of its own, so that it holds up no writes.
    #[allow(clippy::type_complexity)]
    fn sync_early<'s>(
        &'s self,
        scope: &'s std::thread::Scope<'s, '_>,
    ) -> (std::sync::mpsc::SyncSender<()>, Option<std::thread::ScopedJoinHandle<'s, std::io::Result<()>>>) {
        let (tell, told) = std::sync::mpsc::sync_channel(1);
        let thread = std::thread::Builder::new().name("dovetail-log-sync".into()).spawn_scoped(scope, move || {
            let Ok(file) = OpenOptions::new().write(true).open(&self.path) else { return Ok(()) };
            while told.recv().is_ok() {
                sync_file_data(&file)?;
            }
            Ok(())
        });
        (tell, thread.ok())
    }

    /// Appends a batch of payloads belonging to one transaction atomically into the WAL staging buffer
    /// (with monotonic LSNs) and flushes via Leader-Follower Group Commit (zero payload cloning!).
    /// Returns the commit LSN.
    pub fn append_batch_and_commit(
        &self,
        txn_id: TxnId,
        payloads: &[WalPayload],
    ) -> Result<Lsn> {
        let mut g = self.group_state.lock().unwrap();
        let mut prev_lsn = 0u64;
        for payload in payloads {
            let lsn = self.next_lsn.fetch_add(1, Ordering::AcqRel);
            WalRecord::encode_ref_into(lsn, txn_id, prev_lsn, payload, &mut g.staging);
            prev_lsn = lsn;
        }
        // Append CommitTxn record
        let commit_lsn = self.next_lsn.fetch_add(1, Ordering::AcqRel);
        WalRecord::encode_commit_into(commit_lsn, txn_id, prev_lsn, &mut g.staging);
        g.staged_max_lsn = commit_lsn;
        g.batches_merged += 1;
        g.staged_commits += 1;
        self.staged_commits.store(g.staged_commits, Ordering::Release);
        self.flush_to_lsn_locked(g, commit_lsn)?;
        Ok(commit_lsn)
    }

    /// Ensures all WAL records up to at least `target_lsn` are durably written via Group Commit.
    pub fn flush_to_lsn(&self, target_lsn: Lsn) -> Result<()> {
        let g = self.group_state.lock().unwrap();
        self.flush_to_lsn_locked(g, target_lsn)
    }

    fn flush_to_lsn_locked<'a>(
        &'a self,
        mut g: std::sync::MutexGuard<'a, GroupCommitState>,
        target_lsn: Lsn,
    ) -> Result<()> {
        loop {
            if g.flushed_lsn >= target_lsn {
                return Ok(());
            }
            if target_lsn <= g.failed_up_to_lsn {
                let msg = g
                    .last_flush_err
                    .clone()
                    .unwrap_or_else(|| "WAL group commit flush failed".into());
                return Err(DovetailError::WalError(msg));
            }
            if g.flush_in_progress {
                // Sleep on the generation slot matching whether our LSN is in the in-flight batch
                // or the next queued batch (eliminates thundering-herd wakeups on 32-256 writers!).
                let slot = if target_lsn <= g.flushing_max_lsn {
                    g.flush_gen & 1
                } else {
                    (g.flush_gen + 1) & 1
                };
                g = self.group_cvs[slot].wait(g).unwrap();
                continue;
            }
            // Become the Flush Leader! Swap with pre-allocated spare buffer (ZERO heap realloc!).
            g.flush_in_progress = true;
            g = self.gather_commits(g);
            let mut batch = std::mem::take(&mut g.spare_staging);
            batch.clear();
            std::mem::swap(&mut batch, &mut g.staging);
            let batch_max_lsn = g.staged_max_lsn;
            g.flushing_max_lsn = batch_max_lsn;
            let batch_commits = std::mem::take(&mut g.staged_commits);
            self.staged_commits.store(0, Ordering::Release);
            // Release group_state lock while doing disk I/O so incoming threads can stage concurrently!
            drop(g);

            let had_bytes = !batch.is_empty();
            let flush_start = Instant::now();
            let io_res = if had_bytes {
                self.write_batch_to_disk(&mut batch)
            } else {
                Ok(())
            };

            let mut g_post = self.group_state.lock().unwrap();
            g_post.flush_in_progress = false;
            g_post.recent_writers = batch_commits + g_post.staged_commits;
            let flush_end = Instant::now();
            g_post.last_flush_end = flush_end;
            g_post.last_flush_time = flush_end - flush_start;
            g_post.gather.flushed(batch_commits, flush_end);
            if batch.capacity() <= 4 * 1024 * 1024 {
                batch.clear();
                g_post.spare_staging = batch;
            } else {
                g_post.spare_staging = Vec::with_capacity(64 * 1024);
            }
            let done_slot = g_post.flush_gen & 1;
            g_post.flush_gen = g_post.flush_gen.wrapping_add(1);
            let next_slot = g_post.flush_gen & 1;
            let has_more_staged = g_post.staged_max_lsn > batch_max_lsn;
            let wake_all_next = g_post.chunked_waiters > 0 || io_res.is_err();
            match &io_res {
                Ok(()) => {
                    if had_bytes && batch_max_lsn > g_post.flushed_lsn {
                        g_post.flushed_lsn = batch_max_lsn;
                        g_post.flushes_count += 1;
                    }
                }
                Err(e) => {
                    if batch_max_lsn > g_post.failed_up_to_lsn {
                        g_post.failed_up_to_lsn = batch_max_lsn;
                        g_post.last_flush_err = Some(e.to_string());
                    }
                }
            }
            self.group_cvs[done_slot].notify_all();
            if wake_all_next {
                self.group_cvs[next_slot].notify_all();
            } else if has_more_staged {
                // Wake exactly ONE next Flush Leader instead of all 32-256 queued followers!
                self.group_cvs[next_slot].notify_one();
            }
            if let Err(e) = io_res {
                return Err(e);
            }
            if !had_bytes && g_post.flushed_lsn < target_lsn {
                let msg = g_post
                    .last_flush_err
                    .clone()
                    .unwrap_or_else(|| "WAL staging empty before target LSN was flushed".into());
                return Err(DovetailError::WalError(msg));
            }
            g = g_post;
        }
    }

    /// Called by the flush leader before it takes the staged commits. The writers of the last flush
    /// were released just now. If the leader leaves at once, their next commits miss this flush, so
    /// that every commit takes two of them. If `GatherChoice` found it faster, the leader waits for
    /// them, but at most half as long as a flush takes. A single writer never waits.
    fn gather_commits<'a>(
        &'a self,
        mut g: std::sync::MutexGuard<'a, GroupCommitState>,
    ) -> std::sync::MutexGuard<'a, GroupCommitState> {
        let expected = g.recent_writers;
        let max_wait = (g.last_flush_time / 2).min(MAX_GATHER_TIME);
        if !g.gather.wait
            || self.sync_mode != SyncMode::Full
            || g.staged_commits == 0
            || g.staged_commits >= expected
            || g.last_flush_end.elapsed() >= max_wait
        {
            return g;
        }
        // Commits staged from now on belong to this flush.
        g.flushing_max_lsn = Lsn::MAX;
        drop(g);
        let start = Instant::now();
        while self.staged_commits.load(Ordering::Acquire) < expected && start.elapsed() < max_wait {
            std::thread::yield_now();
        }
        self.group_state.lock().unwrap()
    }

    fn write_batch_to_disk(&self, batch: &mut Vec<u8>) -> Result<()> {
        let mut encrypted_storage: Vec<u8>;
        let payload_len: usize;
        let to_write_with_sentinel: &[u8] = if let Some(ref key) = self.encryption_key {
            encrypted_storage = WalRecord::encrypt_batch(batch, key);
            payload_len = encrypted_storage.len();
            // Append 8-byte zero sentinel so payload + sentinel flush in ONE single `write_all` syscall!
            encrypted_storage.extend_from_slice(&[0u8; 8]);
            &encrypted_storage
        } else {
            payload_len = batch.len();
            batch.extend_from_slice(&[0u8; 8]);
            batch.as_slice()
        };

        let mut disk_guard = self.disk.lock().unwrap();
        let disk = &mut *disk_guard;
        let Some(ref mut file) = disk.file else {
            return Err(DovetailError::InvalidArgument(
                "Database is opened in read-only mode".into(),
            ));
        };
        let needed_end = disk.write_pos + to_write_with_sentinel.len() as u64;
        if needed_end > disk.prealloc_size {
            // Grow linearly in 1 MiB steps (avoids exponential 2x bloat while minimizing OS metadata updates).
            const GROW_STEP: u64 = 1024 * 1024;
            let rounded = ((needed_end + GROW_STEP - 1) / GROW_STEP) * GROW_STEP;
            file.set_len(rounded)?;
            disk.prealloc_size = rounded;
        }
        if self.sync_mode == SyncMode::Full {
            disk.fill_ahead(needed_end);
        }
        let Some(ref mut file) = disk.file else {
            unreachable!("checked above");
        };

        let write_pos = disk.write_pos;
        file.seek(SeekFrom::Start(write_pos))?;
        #[cfg(feature = "failpoints")]
        if dovetail_common::failpoint::is_armed("wal_append_mid") && to_write_with_sentinel.len() > 8 {
            let half = (to_write_with_sentinel.len() / 2).max(4);
            let _ = file.write_all(&to_write_with_sentinel[..half]);
            let _ = sync_file_data(file);
            dovetail_common::failpoint::check("wal_append_mid");
        }
        if let Err(e) = file.write_all(to_write_with_sentinel) {
            // Best-effort cleanup of partial tail on ENOSPC/IO error so recovery & future writes
            // after disk space is restored never observe a half-written record at `write_pos`.
            let _ = file.seek(SeekFrom::Start(write_pos));
            let _ = file.write_all(&[0u8; 8]);
            return Err(e.into());
        }
        dovetail_common::failpoint::check("wal_before_sync");
        self.total_wal_bytes_written
            .fetch_add(to_write_with_sentinel.len() as u64, Ordering::Relaxed);
        if self.sync_mode == SyncMode::Full {
            if let Err(e) = sync_file_data(file) {
                let _ = file.seek(SeekFrom::Start(write_pos));
                let _ = file.write_all(&[0u8; 8]);
                return Err(e.into());
            }
            self.sync_calls.fetch_add(1, Ordering::Relaxed);
        }
        dovetail_common::failpoint::check("wal_after_sync_before_ack");
        disk.write_pos += payload_len as u64;
        self.set_wal_bytes(disk);
        Ok(())
    }
    /// Writes what is staged and returns the end of the log. Nobody may commit meanwhile.
    pub fn cut(&self) -> Result<WalCut> {
        let lsn = self.current_lsn();
        if lsn > 0 {
            self.flush_to_lsn(lsn)?;
        }
        Ok(WalCut { pos: self.disk.lock().unwrap().write_pos, lsn })
    }

    /// Forgets the records before `cut`, once the file of the database has them. Others may commit
    /// meanwhile: their records move to the front of the file, so that it does not grow forever.
    ///
    /// The header says where the log starts, and it fits into one sector. So after a crash the log is
    /// either still behind the cut or complete at the front, where nothing is needed until then.
    pub fn finish_checkpoint(&self, cut: WalCut) -> Result<()> {
        /// So much is copied while commits wait.
        const SMALL: u64 = 64 * 1024;
        const FRONT: u64 = WAL_HEADER_SIZE as u64;
        let mut disk = self.disk.lock().unwrap();
        if disk.write_pos == cut.pos {
            return self.start_at_front(&mut disk, cut.lsn, FRONT);
        }
        disk.header.epoch += 1;
        disk.header.checkpoint_lsn = cut.lsn;
        disk.header.base_lsn = cut.lsn + 1;
        disk.header.start = cut.pos;
        disk.write_header()?;
        self.set_wal_bytes(&disk);
        drop(disk);

        // With a position of its own, so that it does not disturb those who write.
        let mut file = OpenOptions::new().read(true).write(true).open(&self.path)?;
        self.sync(&file)?;
        dovetail_common::failpoint::check("wal_front_free");
        let (mut from, mut to) = (cut.pos, FRONT);
        let fits = |from: u64, to: u64, end: u64| to + (end - from) + 8 <= cut.pos;
        loop {
            let end = self.disk.lock().unwrap().write_pos;
            if !fits(from, to, end) {
                // The next checkpoint has more room.
                return Ok(());
            }
            if end - from <= SMALL {
                break;
            }
            // In small parts, because every commit syncs what is written here as well.
            let end = end.min(from + 1024 * 1024);
            copy_down(&mut file, &mut from, &mut to, end)?;
            self.sync(&file)?;
        }
        let mut disk = self.disk.lock().unwrap();
        let end = disk.write_pos;
        if !fits(from, to, end) {
            return Ok(());
        }
        copy_down(&mut file, &mut from, &mut to, end)?;
        file.seek(SeekFrom::Start(to))?;
        file.write_all(&[0u8; 8])?;
        self.sync(&file)?;
        dovetail_common::failpoint::check("wal_front_written");
        self.start_at_front(&mut disk, cut.lsn, to)?;
        dovetail_common::failpoint::check("wal_front_used");
        Ok(())
    }

    fn sync(&self, file: &File) -> Result<()> {
        if self.sync_mode == SyncMode::Full {
            sync_file_data(file)?;
            self.sync_calls.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }

    /// From now on the log is what is between the header and `end`.
    fn start_at_front(&self, disk: &mut WalDiskState, checkpoint_lsn: Lsn, end: u64) -> Result<()> {
        disk.header.epoch += 1;
        disk.header.checkpoint_lsn = checkpoint_lsn;
        disk.header.base_lsn = checkpoint_lsn + 1;
        disk.header.start = WAL_HEADER_SIZE as u64;
        disk.write_header()?;
        let Some(file) = &mut disk.file else { unreachable!("the header was written") };
        if end == WAL_HEADER_SIZE as u64 {
            file.write_all(&[0u8; 8])?;
        }
        // Syncing is faster where the file has its blocks already, so it keeps them while it is open.
        let kept = if std::mem::replace(&mut disk.is_rest_old, true) { disk.prealloc_size.min(MOST_KEPT) } else { 0 };
        disk.filled_to = disk.filled_to.max(disk.write_pos);
        let size = disk.initial_prealloc_size.max(end + 8).max(kept);
        if disk.prealloc_size > size && disk.initial_prealloc_size >= 64 * 1024 {
            file.set_len(size)?;
            disk.prealloc_size = size;
            disk.filled_to = disk.filled_to.min(size);
        }
        if self.sync_mode == SyncMode::Full {
            sync_file_data(file)?;
            self.sync_calls.fetch_add(1, Ordering::Relaxed);
        }
        disk.write_pos = end;
        self.set_wal_bytes(disk);
        Ok(())
    }

    /// Resets the WAL after a full `VACUUM` and truncates the `.dtwal` file to minimal size (72 bytes)
    /// so total on-disk footprint shrinks immediately (matching SQLite `VACUUM` + `wal_checkpoint(TRUNCATE)`).
    pub fn reset_and_truncate(&self, checkpoint_lsn: Lsn) -> Result<()> {
        let cur = self.current_lsn();
        if cur > 0 {
            self.flush_to_lsn(cur)?;
        }
        let mut disk_guard = self.disk.lock().unwrap();
        let disk = &mut *disk_guard;
        disk.header.epoch += 1;
        disk.header.checkpoint_lsn = checkpoint_lsn;
        disk.header.base_lsn = self.next_lsn.load(Ordering::Acquire);
        disk.header.start = WAL_HEADER_SIZE as u64;
        let encoded_hdr = disk.header.encode();
        let Some(ref mut file) = disk.file else {
            return Err(DovetailError::InvalidArgument(
                "Database is opened in read-only mode".into(),
            ));
        };
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&encoded_hdr)?;
        file.write_all(&[0u8; 8])?;
        let min_len = (WAL_HEADER_SIZE + 8) as u64;
        file.set_len(min_len)?;
        disk.prealloc_size = min_len;
        disk.filled_to = min_len;
        if self.sync_mode == SyncMode::Full {
            sync_file_data(file)?;
            self.sync_calls.fetch_add(1, Ordering::Relaxed);
        }
        disk.write_pos = WAL_HEADER_SIZE as u64;
        self.set_wal_bytes(disk);
        Ok(())
    }
}

impl Drop for WalManager {
    /// Gives back the part of the file that was reserved for more records.
    fn drop(&mut self) {
        /// The next program needs some room again.
        const KEEP: u64 = 64 * 1024;
        let Ok(disk) = self.disk.get_mut() else { return };
        let end = disk.write_pos.max(KEEP);
        if let Some(file) = disk.file.as_mut().filter(|_| disk.prealloc_size > end) {
            // Nothing is lost if this fails.
            let _ = file.set_len(end);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    /// Every commit asks for the size. While it waited for the running flush, nobody could join the next.
    #[test]
    fn the_log_size_is_known_during_a_flush() {
        let path = std::env::temp_dir().join(format!("dovetail_wal_size_{}.dtwal", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let wal = Arc::new(WalManager::open(&path, SyncMode::Full, 1, DEFAULT_PREALLOC_BYTES).unwrap());
        let put = |txn: TxnId, len: usize| {
            let payload = WalPayload::PutRow { table_id: 1, key: vec![1; 8], value: vec![0; len] };
            wal.append_batch_and_commit(txn, &[payload]).unwrap();
        };
        assert_eq!(wal.wal_bytes(), 0);
        for txn in 1..4 {
            put(txn, 100);
            assert_eq!(wal.wal_bytes(), wal.stats().wal_bytes_written);
        }
        let flush = wal.disk.lock().unwrap(); // held until the data is on the disk
        let (tx, rx) = std::sync::mpsc::channel();
        let other = wal.clone();
        std::thread::spawn(move || tx.send(other.wal_bytes()));
        assert!(rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap() > 300);
        drop(flush);
        wal.finish_checkpoint(wal.cut().unwrap()).unwrap();
        assert_eq!(wal.wal_bytes(), 0);
        put(9, 5000);
        let len = wal.wal_bytes();
        assert!(len > 5000);
        drop(wal);
        let wal = WalManager::open(&path, SyncMode::Full, 1, DEFAULT_PREALLOC_BYTES).unwrap();
        assert_eq!(wal.wal_bytes(), wal.stats().wal_bytes_written);
        drop(wal);
        let _ = std::fs::remove_file(&path);
    }

    /// What is committed after the cut stays, wherever it is in the file, and the file does not grow.
    #[test]
    fn commits_during_a_checkpoint_stay_in_the_log() {
        let path = std::env::temp_dir().join(format!("dovetail_wal_cut_{}.dtwal", std::process::id()));
        for key in [None, Some([7; 32])] {
            let _ = std::fs::remove_file(&path);
            let open = |tail| WalManager::open_with_key_and_tail(&path, SyncMode::Full, 1, 64 * 1024, key, tail).unwrap();
            let mut wal = open(None);
            let mut txn = 0;
            let mut put = |wal: &WalManager, len: usize| {
                txn += 1;
                let payload = WalPayload::PutRow { table_id: 1, key: vec![1; 8], value: vec![0; len] };
                wal.append_batch_and_commit(txn, &[payload]).unwrap();
                txn
            };
            // Bytes before and after the cut. In the second case the front has no room for the rest, and
            // the third starts behind the front.
            for (before, after, moves) in [(100_000, 1000, true), (100, 5000, false), (300_000, 100_000, true), (9000, 0, true)] {
                put(&wal, before);
                let cut = wal.cut().unwrap();
                let mut kept = vec![];
                if after > 0 {
                    kept.extend([put(&wal, after), put(&wal, 10)]);
                }
                wal.finish_checkpoint(cut).unwrap();
                assert_eq!(wal.disk.lock().unwrap().header.start == WAL_HEADER_SIZE as u64, moves);
                assert!(wal.wal_bytes() <= 2 * after as u64 + 500);
                kept.push(put(&wal, 20));
                drop(wal);
                let mut tail = None;
                for from in [0, cut.lsn] {
                    let mut found = vec![];
                    let summary = crate::recovery::replay_wal_batches_with_key(&path, from, key.as_ref(), |_, txn, _| {
                        found.push(txn);
                        Ok(())
                    })
                    .unwrap();
                    assert_eq!(found, kept);
                    tail = Some((summary.valid_end_offset, summary.max_lsn));
                    drop(open(tail));
                }
                wal = open(tail);
            }
        }
        let _ = std::fs::remove_file(&path);
    }

    /// The file keeps its blocks for the next records, and what stood in them never comes back.
    #[test]
    fn the_space_of_old_records_is_used_again() {
        let path = std::env::temp_dir().join(format!("dovetail_wal_again_{}.dtwal", std::process::id()));
        for key in [None, Some([7; 32])] {
            let _ = std::fs::remove_file(&path);
            let size = || std::fs::metadata(&path).unwrap().len();
            let found = || {
                let mut found = vec![];
                let summary = crate::recovery::replay_wal_batches_with_key(&path, 0, key.as_ref(), |_, txn, _| {
                    found.push(txn);
                    Ok(())
                });
                let summary = summary.unwrap();
                (found, (summary.valid_end_offset, summary.max_lsn))
            };
            let open = |tail| WalManager::open_with_key_and_tail(&path, SyncMode::Full, 1, 64 * 1024, key, tail).unwrap();
            // All have the same length, so that an old record begins where a new one ends.
            let put = |wal: &WalManager, txn: TxnId| {
                let payload = WalPayload::PutRow { table_id: 1, key: vec![1; 8], value: vec![txn as u8; 50_000] };
                wal.append_batch_and_commit(txn, &[payload]).unwrap();
            };
            // Without the last 8 bytes that end the log, as if the system had stopped in the middle of a large commit.
            let begin_large = |wal: &WalManager, txn: TxnId| {
                let result = wal.commit_chunked_batch(txn, 3, |i, lsn, previous, out| {
                    if i == 2 {
                        return Err(DovetailError::WalError("stopped".into()));
                    }
                    let payload = WalPayload::PutRow { table_id: 1, key: vec![1; 8], value: vec![txn as u8; 50_000] };
                    WalRecord::encode_ref_into(lsn, txn, previous, &payload, out);
                    Ok(())
                });
                result.unwrap_err();
            };
            let wal = open(None);
            (1..=40).for_each(|txn| put(&wal, txn));
            let full = size();
            assert!(full > 2_000_000);
            for first in [100, 110, 120] {
                wal.finish_checkpoint(wal.cut().unwrap()).unwrap();
                assert_eq!(size(), full);
                put(&wal, first);
                assert_eq!(found().0, [first]);
                begin_large(&wal, first + 1);
                assert_eq!(found().0, [first]);
                put(&wal, first + 2);
                assert_eq!(found().0, [first, first + 2]);
            }
            // A crash: nothing is cut off. Afterwards the first checkpoint gives the rest back.
            std::mem::forget(wal);
            assert_eq!(size(), full);
            let wal = open(Some(found().1));
            put(&wal, 130);
            assert_eq!(found().0, [120, 122, 130]);
            wal.finish_checkpoint(wal.cut().unwrap()).unwrap();
            assert_eq!(size(), 64 * 1024);
            put(&wal, 131);
            assert_eq!(found().0, [131]);
            drop(wal);
            assert!(size() < 200_000);
        }
        let _ = std::fs::remove_file(&path);
    }

    /// A commit that is so large that it goes to the disk while it is still written.
    #[test]
    fn large_commits_are_complete() {
        let path = std::env::temp_dir().join(format!("dovetail_wal_large_{}.dtwal", std::process::id()));
        const CHUNKS: usize = 3 * EARLY_SYNC_BYTES as usize / 100_000;
        for key in [None, Some([7; 32])] {
            let _ = std::fs::remove_file(&path);
            let wal = WalManager::open_with_key_and_tail(&path, SyncMode::Full, 1, 64 * 1024, key, None).unwrap();
            let put = |i: usize| WalPayload::PutRow { table_id: 1, key: (i as u64).to_be_bytes().to_vec(), value: vec![i as u8; 100_000] };
            wal.append_batch_and_commit(1, &[put(0)]).unwrap();
            let commit = |txn, fails_at| {
                wal.commit_chunked_batch(txn, CHUNKS, |i, lsn, previous, out| {
                    if i == fails_at {
                        return Err(DovetailError::WalError("no more rows".into()));
                    }
                    WalRecord::encode_ref_into(lsn, txn, previous, &put(i), out);
                    Ok(())
                })
            };
            commit(2, usize::MAX).unwrap();
            assert!(commit(3, CHUNKS - 1).is_err());
            drop(wal);
            let mut found = vec![];
            crate::recovery::replay_wal_batches_with_key(&path, 0, key.as_ref(), |_, txn, rows| {
                found.extend(rows.iter().map(|_| txn));
                Ok(())
            })
            .unwrap();
            assert_eq!(found, [vec![1], vec![2; CHUNKS]].concat());
        }
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn group_commit_32_threads_double_buffer_and_2cv_recovery() {
        let dir = std::env::temp_dir().join(format!(
            "dovetail_wal_gc32_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let wal_path = dir.join("test.dtwal");

        let wal = Arc::new(
            WalManager::open(&wal_path, SyncMode::Full, 1, DEFAULT_PREALLOC_BYTES).unwrap(),
        );
        const THREADS: usize = 32;
        const ITERS: usize = 25;
        let barrier = Arc::new(std::sync::Barrier::new(THREADS));
        let mut handles = Vec::with_capacity(THREADS);
        for t in 0..THREADS {
            let wal = wal.clone();
            let barrier = barrier.clone();
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                for i in 0..ITERS {
                    let txn_id = ((t * 1000) + i + 1) as u64;
                    let key = (txn_id).to_be_bytes();
                    let val = [t as u8; 32];
                    if i % 2 == 0 {
                        wal.commit_streaming_batch(txn_id, 1, |lsn, out| {
                            WalRecord::encode_put_row_into(lsn, txn_id, 0, 1, &key, &val, out);
                            Ok(())
                        })
                        .unwrap();
                    } else {
                        wal.append_batch_and_commit(
                            txn_id,
                            &[WalPayload::PutRow {
                                table_id: 1,
                                key: key.to_vec(),
                                value: val.to_vec(),
                            }],
                        )
                        .unwrap();
                    }
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let stats = wal.stats();
        assert_eq!(stats.batches_merged, (THREADS * ITERS) as u64);
        assert!(
            stats.flushes_count < stats.batches_merged,
            "expected group commit batching (flushes={} < batches={})",
            stats.flushes_count,
            stats.batches_merged
        );
        drop(wal);

        // Verify full WAL recovery decodes every single committed txn with valid CRC32C
        let rec = crate::recovery::analyze_wal_for_recovery(&wal_path, 0).unwrap();
        assert_eq!(rec.committed_txns.len(), THREADS * ITERS);
        assert_eq!(rec.redo_records.len(), THREADS * ITERS);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn filling_ahead_keeps_the_log_intact() {
        let dir = std::env::temp_dir().join(format!("dt_wal_fill_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("fill.dtwal");
        let commit = |wal: &WalManager, txn: u64, len: usize| {
            let put = WalPayload::PutRow {
                table_id: 1,
                key: txn.to_be_bytes().to_vec(),
                value: vec![txn as u8; len],
            };
            wal.append_batch_and_commit(txn, &[put]).unwrap();
        };
        let mut checkpoint_lsn = 0;
        let (mut first, mut next) = (1u64, 1u64);
        // Reopened once with a log and once after a checkpoint. Small and large records.
        for round in 0..3 {
            let wal = WalManager::open(&path, SyncMode::Full, 1, DEFAULT_PREALLOC_BYTES).unwrap();
            for i in 0..150 {
                commit(&wal, next, if i % 40 == 7 { 200_000 } else { 3000 });
                next += 1;
                let disk = wal.disk.lock().unwrap();
                assert!(disk.write_pos <= disk.filled_to && disk.filled_to <= disk.prealloc_size);
                assert_eq!(disk.file.as_ref().unwrap().metadata().unwrap().len(), disk.prealloc_size);
            }
            if round == 1 {
                checkpoint_lsn = wal.current_lsn();
                wal.finish_checkpoint(wal.cut().unwrap()).unwrap();
                first = next;
            }
            drop(wal);
            let mut seen = Vec::new();
            crate::recovery::replay_wal_streaming_borrowed_with_key(&path, checkpoint_lsn, None, |_, txn, op| {
                if let crate::record::BorrowedWalPayload::PutRow { value, .. } = op {
                    assert!(value.iter().all(|&b| b == txn as u8));
                    seen.push(txn);
                }
                Ok(())
            })
            .unwrap();
            assert_eq!(seen, (first..next).collect::<Vec<_>>(), "round {round}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn leaders_wait_for_commits_only_while_that_is_faster() {
        let mut choice = GatherChoice::new();
        let mut now = Instant::now();
        // Returns how many of `flushes` were made after waiting.
        let mut run = |choice: &mut GatherChoice, flushes: u32, rate_waiting: usize| {
            let mut waited = 0;
            for _ in 0..flushes {
                now += Duration::from_micros(500);
                waited += choice.wait as u32;
                let commits = if choice.wait { rate_waiting } else { 100 };
                choice.flushed(commits, now);
            }
            waited
        };
        assert!(run(&mut choice, 1000, 200) > 850);
        // The writers changed: waiting is slower now.
        run(&mut choice, 1000, 80);
        assert!(run(&mut choice, 6600, 80) < 330);
        // No clear difference: do not wait.
        assert!(run(&mut choice, 6600, 105) < 330);
        run(&mut choice, 1000, 200);
        assert!(run(&mut choice, 6600, 200) > 6270);
    }

    #[test]
    fn group_commit_flush_error_never_acknowledges_followers() {
        let dir = std::env::temp_dir().join(format!(
            "dovetail_wal_gc_err_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let wal_path = dir.join("err.dtwal");

        let wal = Arc::new(
            WalManager::open(&wal_path, SyncMode::Full, 1, DEFAULT_PREALLOC_BYTES).unwrap(),
        );
        // Simulate an I/O failure on flush by dropping the underlying file handle while holding disk lock,
        // then verify that BOTH leader and followers receive Err and flushed_lsn never advances!
        {
            let mut d = wal.disk.lock().unwrap();
            d.file = None;
        }
        let barrier = Arc::new(std::sync::Barrier::new(8));
        let mut handles = Vec::new();
        for t in 0..8u64 {
            let wal = wal.clone();
            let b = barrier.clone();
            handles.push(std::thread::spawn(move || {
                b.wait();
                let key = (t + 1).to_be_bytes();
                wal.append_batch_and_commit(
                    t + 1,
                    &[WalPayload::PutRow {
                        table_id: 1,
                        key: key.to_vec(),
                        value: vec![7u8; 16],
                    }],
                )
            }));
        }
        for h in handles {
            assert!(
                h.join().unwrap().is_err(),
                "follower must NEVER falsely succeed when group commit flush fails"
            );
        }
        assert_eq!(wal.stats().flushed_lsn, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
