use std::fs::{File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};

use dovetail_common::{crc32c, DovetailError, Lsn, Result, TxnId};

use crate::record::{WalPayload, WalRecord};

pub const WAL_HEADER_SIZE: usize = 64;
const WAL_MAGIC: &[u8; 8] = b"DTWAL001";
/// Default pre-allocated WAL segment size (256 KiB): avoids tiny 4KB-by-4KB OS growth stalls
/// while keeping small databases compact (high-throughput workloads can raise via `DatabaseOptions`).
pub const DEFAULT_PREALLOC_BYTES: u64 = 256 * 1024;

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
}

impl WalHeader {
    pub fn encode(&self) -> [u8; WAL_HEADER_SIZE] {
        let mut buf = [0u8; WAL_HEADER_SIZE];
        buf[4..12].copy_from_slice(WAL_MAGIC);
        buf[12..20].copy_from_slice(&self.epoch.to_le_bytes());
        buf[20..28].copy_from_slice(&self.base_lsn.to_le_bytes());
        buf[28..36].copy_from_slice(&self.checkpoint_lsn.to_le_bytes());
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
        })
    }
}

struct GroupCommitState {
    staging: Vec<u8>,
    staged_max_lsn: Lsn,
    flushed_lsn: Lsn,
    flush_in_progress: bool,
    flushes_count: u64,
    batches_merged: u64,
}

struct WalDiskState {
    file: Option<File>,
    write_pos: u64,
    prealloc_size: u64,
    initial_prealloc_size: u64,
    header: WalHeader,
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
    group_cv: Condvar,
    disk: Mutex<WalDiskState>,
    total_wal_bytes_written: AtomicU64,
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
                staged_max_lsn: flushed,
                flushed_lsn: flushed,
                flush_in_progress: false,
                flushes_count: 0,
                batches_merged: 0,
            }),
            group_cv: Condvar::new(),
            disk: Mutex::new(WalDiskState {
                file: None,
                write_pos: WAL_HEADER_SIZE as u64,
                prealloc_size: 0,
                initial_prealloc_size: 0,
                header: WalHeader {
                    epoch: 1,
                    base_lsn: start_lsn,
                    checkpoint_lsn: 0,
                },
            }),
            total_wal_bytes_written: AtomicU64::new(0),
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

        let file_len = file.metadata()?.len();
        let (header, write_pos, start_lsn) = if file_len < WAL_HEADER_SIZE as u64 {
            let hdr = WalHeader {
                epoch: 1,
                base_lsn: initial_next_lsn.max(1),
                checkpoint_lsn: 0,
            };
            file.set_len(prealloc_size)?;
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
                staged_max_lsn: flushed,
                flushed_lsn: flushed,
                flush_in_progress: false,
                flushes_count: 0,
                batches_merged: 0,
            }),
            group_cv: Condvar::new(),
            disk: Mutex::new(WalDiskState {
                file: Some(file),
                write_pos,
                prealloc_size: prealloc_size.max(file_len),
                initial_prealloc_size: prealloc_size,
                header,
            }),
            total_wal_bytes_written: AtomicU64::new(0),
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

    pub fn stats(&self) -> WalStats {
        let g = self.group_state.lock().unwrap();
        let d = self.disk.lock().unwrap();
        WalStats {
            current_lsn: self.current_lsn(),
            flushed_lsn: g.flushed_lsn,
            flushes_count: g.flushes_count,
            batches_merged: g.batches_merged,
            wal_bytes_written: d.write_pos.saturating_sub(WAL_HEADER_SIZE as u64),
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
    /// the staging buffer using a contiguous pre-reserved LSN range, followed by CommitTxn + Group Commit!
    pub fn commit_streaming_batch<F>(&self, txn_id: TxnId, record_count: usize, encoder: F) -> Result<Lsn>
    where
        F: FnOnce(Lsn, &mut Vec<u8>) -> Result<()>,
    {
        let total_lsns = (record_count as u64) + 1; // records + CommitTxn
        let commit_lsn = {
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
            commit_lsn
        };
        self.flush_to_lsn(commit_lsn)?;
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
            while g.flush_in_progress {
                g = self.group_cv.wait(g).unwrap();
            }
            g.flush_in_progress = true;
            let total_lsns = (record_count as u64) + 1;
            let first = self.next_lsn.fetch_add(total_lsns, Ordering::AcqRel);
            let commit = first + (record_count as u64);
            if commit > g.staged_max_lsn {
                g.staged_max_lsn = commit;
            }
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

            let mut chunk_buf: Vec<u8> = Vec::with_capacity(256 * 1024);
            let mut prev_lsn = 0u64;
            let mut cur_lsn = first_lsn;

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
                    const GROW_STEP: u64 = 1024 * 1024;
                    let rounded = ((needed_end + GROW_STEP - 1) / GROW_STEP) * GROW_STEP;
                    file.set_len(rounded)?;
                    *prealloc = rounded;
                }
                file.seek(SeekFrom::Start(*disk_pos))?;
                file.write_all(to_write)?;
                total_bytes.fetch_add(to_write.len() as u64, Ordering::Relaxed);
                *disk_pos += to_write.len() as u64;
                Ok(())
            };

            for chunk_idx in 0..record_count {
                chunk_buf.clear();
                feed_chunk(chunk_idx, cur_lsn, prev_lsn, &mut chunk_buf)?;
                if !chunk_buf.is_empty() {
                    write_segment(
                        file,
                        &mut disk.write_pos,
                        &mut disk.prealloc_size,
                        self.encryption_key.as_ref(),
                        &chunk_buf,
                        &self.total_wal_bytes_written,
                    )?;
                }
                prev_lsn = cur_lsn;
                cur_lsn += 1;
            }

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
                file.sync_data()?;
                self.sync_calls.fetch_add(1, Ordering::Relaxed);
            }
            Ok(())
        })();

        let mut g_post = self.group_state.lock().unwrap();
        g_post.flush_in_progress = false;
        if io_res.is_ok() {
            if commit_lsn > g_post.flushed_lsn {
                g_post.flushed_lsn = commit_lsn;
            }
            g_post.flushes_count += 1;
        }
        self.group_cv.notify_all();
        drop(g_post);
        io_res?;
        Ok(commit_lsn)
    }

    /// Appends a batch of payloads belonging to one transaction atomically into the WAL staging buffer
    /// (with monotonic LSNs) and flushes via Leader-Follower Group Commit.
    /// Returns the commit LSN.
    pub fn append_batch_and_commit(
        &self,
        txn_id: TxnId,
        payloads: &[WalPayload],
    ) -> Result<Lsn> {
        let commit_lsn = {
            let mut g = self.group_state.lock().unwrap();
            let mut prev_lsn = 0u64;
            for payload in payloads {
                let lsn = self.next_lsn.fetch_add(1, Ordering::AcqRel);
                let rec = WalRecord {
                    lsn,
                    txn_id,
                    prev_lsn,
                    payload: payload.clone(),
                };
                rec.encode_into(&mut g.staging);
                prev_lsn = lsn;
            }
            // Append CommitTxn record
            let commit_lsn = self.next_lsn.fetch_add(1, Ordering::AcqRel);
            let commit_rec = WalRecord {
                lsn: commit_lsn,
                txn_id,
                prev_lsn,
                payload: WalPayload::CommitTxn,
            };
            commit_rec.encode_into(&mut g.staging);
            g.staged_max_lsn = commit_lsn;
            g.batches_merged += 1;
            commit_lsn
        };

        self.flush_to_lsn(commit_lsn)?;
        Ok(commit_lsn)
    }

    /// Ensures all WAL records up to at least `target_lsn` are durably written via Group Commit.
    pub fn flush_to_lsn(&self, target_lsn: Lsn) -> Result<()> {
        let mut g = self.group_state.lock().unwrap();
        loop {
            if g.flushed_lsn >= target_lsn {
                return Ok(());
            }
            if g.flush_in_progress {
                // Another thread is actively flushing; sleep until it finishes.
                g = self.group_cv.wait(g).unwrap();
                continue;
            }
            // Become the Flush Leader!
            g.flush_in_progress = true;
            let mut batch = Vec::new();
            std::mem::swap(&mut batch, &mut g.staging);
            let batch_max_lsn = g.staged_max_lsn;
            // Release group_state lock while doing disk I/O so incoming threads can stage concurrently!
            drop(g);

            let io_res = if !batch.is_empty() {
                self.write_batch_to_disk(&batch)
            } else {
                Ok(())
            };

            let mut g_post = self.group_state.lock().unwrap();
            g_post.flush_in_progress = false;
            if g_post.staging.is_empty() && batch.capacity() <= 4 * 1024 * 1024 {
                batch.clear();
                g_post.staging = batch;
            }
            if io_res.is_ok() {
                if batch_max_lsn > g_post.flushed_lsn {
                    g_post.flushed_lsn = batch_max_lsn;
                }
                g_post.flushes_count += 1;
            }
            self.group_cv.notify_all();
            g = g_post;
            io_res?;
        }
    }

    fn write_batch_to_disk(&self, batch: &[u8]) -> Result<()> {
        let encrypted_storage: Vec<u8>;
        let to_write: &[u8] = if let Some(ref key) = self.encryption_key {
            encrypted_storage = WalRecord::encrypt_batch(batch, key);
            &encrypted_storage
        } else {
            batch
        };

        let mut disk_guard = self.disk.lock().unwrap();
        let disk = &mut *disk_guard;
        let Some(ref mut file) = disk.file else {
            return Err(DovetailError::InvalidArgument(
                "Database is opened in read-only mode".into(),
            ));
        };
        let needed_end = disk.write_pos + to_write.len() as u64 + 8;
        if needed_end > disk.prealloc_size {
            // Grow linearly in 1 MiB steps (avoids exponential 2x bloat while minimizing OS metadata updates).
            const GROW_STEP: u64 = 1024 * 1024;
            let rounded = ((needed_end + GROW_STEP - 1) / GROW_STEP) * GROW_STEP;
            file.set_len(rounded)?;
            disk.prealloc_size = rounded;
        }

        let write_pos = disk.write_pos;
        file.seek(SeekFrom::Start(write_pos))?;
        file.write_all(to_write)?;
        // Write 8-byte zero sentinel right after this batch so torn/stale tails never decode.
        file.write_all(&[0u8; 8])?;
        self.total_wal_bytes_written
            .fetch_add(to_write.len() as u64 + 8, Ordering::Relaxed);
        if self.sync_mode == SyncMode::Full {
            file.sync_data()?;
            self.sync_calls.fetch_add(1, Ordering::Relaxed);
        }
        disk.write_pos += to_write.len() as u64;
        Ok(())
    }

    /// Resets and recycles the pre-allocated WAL file after all dirty data pages up to
    /// `checkpoint_lsn` have been flushed and synced to the main `.dtdb` file.
    pub fn reset_after_checkpoint(&self, checkpoint_lsn: Lsn) -> Result<()> {
        // First flush any pending staged records before resetting.
        let cur = self.current_lsn();
        if cur > 0 {
            self.flush_to_lsn(cur)?;
        }
        let mut disk_guard = self.disk.lock().unwrap();
        let disk = &mut *disk_guard;
        disk.header.epoch += 1;
        disk.header.checkpoint_lsn = checkpoint_lsn;
        disk.header.base_lsn = self.next_lsn.load(Ordering::Acquire);
        let encoded_hdr = disk.header.encode();
        let Some(ref mut file) = disk.file else {
            return Err(DovetailError::InvalidArgument(
                "Database is opened in read-only mode".into(),
            ));
        };
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&encoded_hdr)?;
        file.write_all(&[0u8; 8])?;
        if disk.prealloc_size > disk.initial_prealloc_size && disk.initial_prealloc_size >= 64 * 1024 {
            file.set_len(disk.initial_prealloc_size)?;
            disk.prealloc_size = disk.initial_prealloc_size;
        }
        if self.sync_mode == SyncMode::Full {
            file.sync_data()?;
            self.sync_calls.fetch_add(1, Ordering::Relaxed);
        }
        disk.write_pos = WAL_HEADER_SIZE as u64;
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
        if self.sync_mode == SyncMode::Full {
            file.sync_data()?;
            self.sync_calls.fetch_add(1, Ordering::Relaxed);
        }
        disk.write_pos = WAL_HEADER_SIZE as u64;
        Ok(())
    }
}
