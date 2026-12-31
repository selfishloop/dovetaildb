use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{BuildHasherDefault, Hash, Hasher};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use std::borrow::Cow;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::io;

use dovetail_common::{TableId, TxnId};

use crate::cold_versions::{hash_of, ColdFile, Segment, Source, Version};
use crate::lock_manager::FxHasher;
use crate::snapshot::{Snapshot, Timestamp, TxnManager};

const VERSION_SHARDS: usize = 64;

#[inline]
fn version_shard(table_id: TableId, key: &[u8]) -> usize {
    let mut h = (table_id as u64).wrapping_mul(0x517C_C1B7_2722_0A95);
    for &b in key.iter().take(8) {
        h = h.wrapping_mul(0x100000001b3) ^ (b as u64);
    }
    (h as usize) & (VERSION_SHARDS - 1)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum VersionKey {
    Key8(TableId, [u8; 8]),
    Var(TableId, Box<[u8]>),
}

impl Hash for VersionKey {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        match self {
            VersionKey::Key8(table_id, key) => {
                state.write_u32(*table_id);
                state.write_u64(u64::from_be_bytes(*key));
            }
            VersionKey::Var(table_id, key) => {
                state.write_u32(*table_id);
                state.write(key);
            }
        }
    }
}

impl VersionKey {
    fn parts(&self) -> (TableId, &[u8]) {
        match self {
            VersionKey::Key8(table_id, key) => (*table_id, key),
            VersionKey::Var(table_id, key) => (*table_id, key),
        }
    }

    #[inline]
    fn from_slice(table_id: TableId, key: &[u8]) -> Self {
        if key.len() == 8 {
            let mut arr = [0u8; 8];
            arr.copy_from_slice(key);
            VersionKey::Key8(table_id, arr)
        } else {
            VersionKey::Var(table_id, key.into())
        }
    }
}

/// Historical row version stored out-of-line in RAM (HyPer / Umbra style) so the B+Tree always
/// keeps the latest version in-place for zero-overhead fast-path reads.
#[derive(Debug, Clone)]
pub struct OldVersion {
    pub xmin: TxnId,
    /// Transaction that superseded (updated or deleted) this version.
    pub xmax: TxnId,
    /// Complete encoded row bytes (with xmin/xmax header intact).
    pub row_bytes: Arc<[u8]>,
    /// Position in the shard's `added` list.
    seq: u64,
}

impl OldVersion {
    /// About the memory it takes, with its place in the hash table and in the list.
    fn bytes(&self) -> usize {
        160 + self.row_bytes.len()
    }
}

/// The versions of a row, oldest first. Most rows have only one, which needs no memory of its own.
enum Chain {
    One(OldVersion),
    Many(Vec<OldVersion>),
}

impl Chain {
    fn as_slice(&self) -> &[OldVersion] {
        match self {
            Chain::One(version) => std::slice::from_ref(version),
            Chain::Many(versions) => versions,
        }
    }

    fn push(&mut self, version: OldVersion) {
        *self = match std::mem::replace(self, Chain::Many(Vec::new())) {
            Chain::One(first) => Chain::Many(vec![first, version]),
            Chain::Many(mut versions) => {
                versions.push(version);
                Chain::Many(versions)
            }
        };
    }

    /// Returns how many versions were removed. The chain may be empty afterwards.
    fn retain(&mut self, keep: impl FnMut(&OldVersion) -> bool) -> usize {
        let before = self.as_slice().len();
        let mut keep = keep;
        match self {
            Chain::One(version) => {
                if !keep(version) {
                    *self = Chain::Many(Vec::new());
                }
            }
            Chain::Many(versions) => {
                versions.retain(keep);
                if versions.len() == 1 {
                    *self = Chain::One(versions.remove(0));
                }
            }
        }
        before - self.as_slice().len()
    }

    fn is_empty(&self) -> bool {
        self.as_slice().is_empty()
    }
}

#[derive(Default)]
struct Shard {
    chains: HashMap<VersionKey, Chain, BuildHasherDefault<FxHasher>>,
    /// Number of versions in `chains`.
    versions: usize,
    /// Versions of rows with 8-byte keys in the order they were added. May still list removed ones.
    added: VecDeque<(u64, TableId, [u8; 8])>,
}

/// Tables with at most this capacity keep their memory when they become empty.
const KEEP_CAPACITY: usize = 128;

impl Shard {
    /// Gives back the memory of a large transaction whose versions are gone.
    fn release_unused(&mut self) {
        if self.chains.capacity() > KEEP_CAPACITY && self.chains.len() < self.chains.capacity() / 8 {
            self.chains.shrink_to(2 * self.chains.len());
        }
        if self.added.capacity() > KEEP_CAPACITY && self.added.len() < self.added.capacity() / 8 {
            self.added.shrink_to(2 * self.added.len());
        }
    }

    fn forget_removed(&mut self) {
        let chains = &self.chains;
        self.added.retain(|&(seq, table_id, key)| {
            chains
                .get(&VersionKey::Key8(table_id, key))
                .is_some_and(|chain| chain.as_slice().iter().any(|v| v.seq == seq))
        });
    }
}

/// The rows of a run.
enum RunRows {
    Here(Vec<u8>),
    /// Behind each other in a temporary file, from a place on. The transaction may still be open.
    File(Arc<ColdFile>, u64),
}

/// Rows of one table that one transaction changed in key order. Takes the row and 20 bytes for each
/// version, and is dropped as a whole.
struct Run {
    id: u64,
    table_id: TableId,
    xmax: TxnId,
    /// Ascending.
    keys: Vec<[u8; 8]>,
    /// `REMOVED` if a rollback took the version back.
    xmins: Vec<TxnId>,
    /// Where each row ends in `rows`.
    ends: Vec<u32>,
    rows: RunRows,
    /// Versions that are not removed.
    left: usize,
    /// How many entries there are up to the last one that is not removed.
    end: usize,
}

const REMOVED: TxnId = TxnId::MAX;

/// Versions for [`VersionStore::push_many_to_run`].
pub struct OldRows<'a> {
    pub keys: &'a [[u8; 8]],
    pub xmins: &'a [TxnId],
    /// Where each row ends in `rows`.
    pub ends: &'a [usize],
    pub rows: &'a [u8],
}

impl Run {
    const MAX_VERSIONS: usize = if cfg!(test) { 100 } else { 16 * 1024 };
    const MAX_BYTES: usize = 2 * 1024 * 1024;

    /// In memory
    fn bytes(&self) -> usize {
        let rows = if let RunRows::Here(rows) = &self.rows { rows.len() } else { 0 };
        rows + self.keys.len() * 20
    }

    fn row_bytes(&self) -> usize {
        self.ends.last().map_or(0, |end| *end as usize)
    }

    fn place(&self, i: usize) -> Range<usize> {
        i.checked_sub(1).map_or(0, |previous| self.ends[previous] as usize)..self.ends[i] as usize
    }

    fn row(&self, i: usize) -> io::Result<Cow<'_, [u8]>> {
        self.part(self.place(i))
    }

    fn part(&self, place: Range<usize>) -> io::Result<Cow<'_, [u8]>> {
        match &self.rows {
            RunRows::Here(rows) => Ok(Cow::Borrowed(&rows[place])),
            RunRows::File(file, at) => {
                let mut out = vec![0; place.len()];
                file.read(&mut out, at + place.start as u64)?;
                Ok(Cow::Owned(out))
            }
        }
    }

    fn is_full(&self, len: usize) -> bool {
        self.keys.len() >= Self::MAX_VERSIONS || self.row_bytes() + len > Self::MAX_BYTES
    }

    fn takes(&self, key: &[u8; 8], len: usize) -> bool {
        matches!(self.rows, RunRows::Here(_))
            && !self.is_full(len)
            && self.keys.last().is_none_or(|last| u64::from_be_bytes(*last) < u64::from_be_bytes(*key))
    }

    fn position(&self, table_id: TableId, key: &[u8; 8]) -> Option<usize> {
        if self.table_id != table_id || self.keys.last()? < key || &self.keys[0] > key {
            return None;
        }
        let i = self.keys.binary_search(key).ok()?;
        (self.xmins[i] != REMOVED).then_some(i)
    }

    fn present(&self) -> impl Iterator<Item = usize> + '_ {
        (0..self.keys.len()).filter(|&i| self.xmins[i] != REMOVED)
    }
}

/// Which versions `VersionStore::for_each_added` has already reported.
pub struct VersionPositions {
    shards: [u64; VERSION_SHARDS],
    /// Number of versions by run.
    runs: HashMap<u64, usize>,
    /// Segments on disk.
    cold: HashSet<u64>,
}

impl Default for VersionPositions {
    fn default() -> Self {
        Self { shards: [0; VERSION_SHARDS], runs: HashMap::new(), cold: HashSet::new() }
    }
}

/// How many shards are moved to disk at once, into a segment of their own.
const SHARDS_AT_ONCE: usize = 4;
/// A new file is begun when one has so many bytes. Its space is free again when all of it is unneeded.
const FILE_BYTES: u64 = 256 << 20;
/// After an attempt that did not free enough memory, the next one waits for so long.
const MOVE_PAUSE: Duration = Duration::from_secs(1);

/// Where the next versions go that are moved to disk.
#[derive(Default)]
struct Mover {
    file: Option<Arc<ColdFile>>,
    end: u64,
    next_shard: usize,
    next_id: u64,
    paused_until: Option<Instant>,
}

impl Mover {
    /// Where to write next.
    fn place(&mut self, dir: &Path) -> io::Result<(Arc<ColdFile>, u64)> {
        // Nobody needs what is in it anymore, or it is large enough.
        self.file.take_if(|file| Arc::strong_count(file) == 1 || self.end >= FILE_BYTES);
        if let Some(file) = &self.file {
            return Ok((file.clone(), self.end));
        }
        self.end = 0;
        Ok((self.file.insert(Arc::new(ColdFile::new(dir)?)).clone(), 0))
    }
}

/// A number that also grows for every row of a large statement, where changing what other threads change
/// too would take more time than the rest.
#[derive(Default)]
struct Count {
    shared: AtomicUsize,
    /// What `runs` have added. Changed only while they are locked for writing.
    in_runs: AtomicUsize,
}

impl Count {
    fn add(&self, n: usize) {
        self.shared.fetch_add(n, Ordering::Release);
    }

    fn sub(&self, n: usize) {
        self.shared.fetch_sub(n, Ordering::Release);
    }

    /// The caller has locked `runs` for writing.
    #[inline]
    fn add_in_run(&self, n: usize) {
        self.in_runs.store(self.in_runs.load(Ordering::Relaxed).wrapping_add(n), Ordering::Release);
    }

    /// What was added must not be missing if it has been subtracted, so that part is read last.
    fn get(&self) -> usize {
        let shared = self.shared.load(Ordering::Acquire);
        (shared.wrapping_add(self.in_runs.load(Ordering::Acquire)) as isize).max(0) as usize
    }
}

/// Sharded MVCC version chain store with watermark-based garbage collection. When the versions take more
/// memory than they may, those of committed transactions are moved to temporary files.
pub struct VersionStore {
    shards: Vec<RwLock<Shard>>,
    /// Next `seq` of each shard. Changed only while the shard is locked for writing.
    next_seqs: [AtomicU64; VERSION_SHARDS],
    /// Versions of large statements. A version is either here or in `shards`.
    runs: RwLock<Vec<Run>>,
    /// Length of `runs`, changed while it is locked.
    run_count: AtomicUsize,
    next_run_id: AtomicU64,
    /// Number of versions in memory.
    total_versions: Count,
    /// About the memory that they take.
    hot_bytes: Count,
    max_bytes: usize,
    /// Versions on disk, oldest first. One that is being moved is first here and then no longer in memory,
    /// so readers look into memory first.
    cold: RwLock<Vec<Arc<Segment>>>,
    cold_versions: AtomicUsize,
    mover: Mutex<Mover>,
    /// Where the temporary files are.
    dir: PathBuf,
    /// Number of versions ever added, incremented after each of them.
    additions: Count,
    last_gc_watermark: AtomicU64,
    /// Number of versions that the last garbage collection left.
    left_by_gc: AtomicUsize,
    gc_in_progress: AtomicBool,
    /// Incremented before a rollback removes a version.
    rollbacks: AtomicU64,
    /// Rows of autocommit writes that are about to change index entries, or have not committed since.
    index_changes: Mutex<HashMap<u64, (TableId, Vec<[u8; 8]>)>>,
    index_change_count: AtomicUsize,
    next_index_change: AtomicU64,
}

/// Announces that the index entries of some rows are changing, until dropped.
pub struct IndexChange<'a> {
    store: &'a VersionStore,
    id: u64,
}

impl Drop for IndexChange<'_> {
    fn drop(&mut self) {
        self.store.index_changes.lock().unwrap().remove(&self.id);
        self.store.index_change_count.fetch_sub(1, Ordering::Release);
    }
}

impl Default for VersionStore {
    fn default() -> Self {
        Self::new()
    }
}

impl VersionStore {
    /// A store that keeps everything in memory.
    pub fn new() -> Self {
        Self::with_limit(usize::MAX, PathBuf::new())
    }

    /// A store that keeps about `max_bytes` in memory and the rest in temporary files in `dir`.
    pub fn with_limit(max_bytes: usize, dir: PathBuf) -> Self {
        let mut shards = Vec::with_capacity(VERSION_SHARDS);
        for _ in 0..VERSION_SHARDS {
            shards.push(RwLock::new(Shard::default()));
        }
        Self {
            shards,
            next_seqs: [const { AtomicU64::new(0) }; VERSION_SHARDS],
            runs: RwLock::new(Vec::new()),
            run_count: AtomicUsize::new(0),
            next_run_id: AtomicU64::new(0),
            total_versions: Count::default(),
            hot_bytes: Count::default(),
            max_bytes,
            cold: RwLock::default(),
            cold_versions: AtomicUsize::new(0),
            mover: Mutex::default(),
            dir,
            additions: Count::default(),
            last_gc_watermark: AtomicU64::new(0),
            left_by_gc: AtomicUsize::new(0),
            gc_in_progress: AtomicBool::new(false),
            rollbacks: AtomicU64::new(0),
            index_changes: Mutex::new(HashMap::new()),
            index_change_count: AtomicUsize::new(0),
            next_index_change: AtomicU64::new(0),
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        // In this order, a version that is being moved is counted at least once.
        let hot = self.total_versions.get();
        hot + self.cold_versions.load(Ordering::Acquire)
    }

    /// Number of versions on disk and the bytes that they take there.
    pub fn on_disk(&self) -> (usize, u64) {
        // Runs of open transactions, of which only the rows are there.
        let in_file = |run: &Run| if let RunRows::File(..) = run.rows { run.row_bytes() as u64 } else { 0 };
        let of_runs = self.runs.read().unwrap().iter().map(in_file).sum();
        let cold = self.cold.read().unwrap();
        cold.iter().fold((0, of_runs), |sum, segment| (sum.0 + segment.count, sum.1 + segment.bytes))
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Approximate heap bytes currently held by historical MVCC versions across all shards.
    pub fn approx_bytes(&self) -> usize {
        if self.is_empty() {
            return 0;
        }
        let mut total: usize = self.cold.read().unwrap().iter().map(|segment| segment.memory()).sum();
        for run in self.runs.read().unwrap().iter() {
            total += if let RunRows::Here(rows) = &run.rows { rows.capacity() } else { 0 }
                + run.keys.capacity() * std::mem::size_of::<[u8; 8]>()
                + run.xmins.capacity() * std::mem::size_of::<TxnId>()
                + run.ends.capacity() * std::mem::size_of::<u32>();
        }
        for shard in &self.shards {
            let shard = shard.read().unwrap();
            total += shard.added.capacity() * std::mem::size_of::<(u64, TableId, [u8; 8])>();
            for (k, chain) in shard.chains.iter() {
                let key_extra = match k {
                    VersionKey::Key8(_, _) => 0,
                    VersionKey::Var(_, v) => v.len(),
                };
                total += std::mem::size_of::<VersionKey>() + key_extra;
                for v in chain.as_slice() {
                    total += std::mem::size_of::<OldVersion>() + v.row_bytes.len();
                }
            }
        }
        total
    }

    /// Adds a superseded row version to the key's version chain.
    pub fn push_old_version(
        &self,
        table_id: TableId,
        key: &[u8],
        xmin: TxnId,
        xmax: TxnId,
        row_bytes: impl Into<Arc<[u8]>>,
    ) {
        let row_bytes = row_bytes.into();
        let shard = version_shard(table_id, key);
        let next_seq = &self.next_seqs[shard];
        let lk = VersionKey::from_slice(table_id, key);
        let mut shard = self.shards[shard].write().unwrap();
        let shard = &mut *shard;
        let seq = next_seq.load(Ordering::Relaxed);
        next_seq.store(seq + 1, Ordering::Release);
        if let VersionKey::Key8(_, key) = lk {
            if shard.added.len() > 2 * shard.versions + 64 {
                shard.forget_removed();
            }
            shard.added.push_back((seq, table_id, key));
        }
        shard.versions += 1;
        let version = OldVersion { xmin, xmax, row_bytes, seq };
        self.hot_bytes.add(version.bytes());
        match shard.chains.entry(lk) {
            Entry::Vacant(chain) => {
                chain.insert(Chain::One(version));
            }
            Entry::Occupied(mut chain) => chain.get_mut().push(version),
        }
        self.total_versions.add(1);
        self.additions.add(1);
    }

    /// `push_old_version` for a transaction that changes many rows in key order. Returns `false` without
    /// adding the version if there are too many runs to search. Undone by `remove_last_from_run`.
    pub fn push_to_run(
        &self,
        table_id: TableId,
        key: [u8; 8],
        xmin: TxnId,
        xmax: TxnId,
        row: &[u8],
    ) -> bool {
        /// Readers look at all of them.
        const MAX_RUNS: usize = 4096;
        /// Those with room left.
        const MAX_SMALL_RUNS: usize = 256;
        let ends = &[row.len()];
        self.push_many_to_run(table_id, xmax, &OldRows { keys: &[key], xmins: &[xmin], ends, rows: row }) == 1
    }

    /// [`Self::push_to_run`] for some versions whose keys ascend. Returns how many of them it has added; the
    /// others are to be added in another way.
    pub fn push_many_to_run(&self, table_id: TableId, xmax: TxnId, old: &OldRows) -> usize {
        let count = old.keys.len();
        if count == 0 {
            return 0;
        }
        let start = |i: usize| i.checked_sub(1).map_or(0, |previous| old.ends[previous]);
        let mut runs = self.runs.write().unwrap();
        let mut done = 0;
        while done < count {
            let Some(i) = self.run_for(&mut runs, table_id, xmax, &old.keys[done], old.ends[done] - start(done)) else { break };
            let run = &mut runs[i];
            let (from, before) = (start(done), run.row_bytes());
            let room = Run::MAX_BYTES - before;
            let most = count.min(done + Run::MAX_VERSIONS - run.keys.len());
            let next = done + old.ends[done..most].partition_point(|end| end - from <= room);
            run.keys.extend_from_slice(&old.keys[done..next]);
            run.xmins.extend_from_slice(&old.xmins[done..next]);
            run.ends.extend(old.ends[done..next].iter().map(|end| (before + end - from) as u32));
            let rows = &old.rows[from..old.ends[next - 1]];
            if let RunRows::Here(all) = &mut run.rows {
                all.extend_from_slice(rows);
            }
            run.left += next - done;
            run.end = run.keys.len();
            self.hot_bytes.add_in_run(20 * (next - done) + rows.len());
            done = next;
        }
        self.total_versions.add_in_run(done);
        self.additions.add_in_run(done);
        done
    }

    /// The run that takes the next version, a new one if necessary. `None` if there are too many.
    fn run_for(&self, runs: &mut Vec<Run>, table_id: TableId, xmax: TxnId, key: &[u8; 8], len: usize) -> Option<usize> {
        /// Readers look at all of them.
        const MAX_RUNS: usize = 4096;
        /// Those with room left.
        const MAX_SMALL_RUNS: usize = 256;
        let last = runs.iter().rposition(|run| run.xmax == xmax && run.table_id == table_id);
        if let Some(i) = last.filter(|&i| runs[i].takes(key, len)) {
            return Some(i);
        }
        let has_too_many = || runs.iter().filter(|run| !run.is_full(len)).count() >= MAX_SMALL_RUNS;
        if runs.len() >= MAX_RUNS || len > Run::MAX_BYTES || runs.len() >= MAX_SMALL_RUNS && has_too_many() {
            return None;
        }
        // If one is full, the next one will probably get as many versions.
        let full = runs.last().filter(|run| run.xmax == xmax && run.table_id == table_id);
        let (count, bytes) = full.map_or((0, 0), |run| (run.keys.len(), run.row_bytes()));
        runs.push(Run {
            id: self.next_run_id.fetch_add(1, Ordering::Relaxed),
            table_id,
            xmax,
            keys: Vec::with_capacity(count),
            xmins: Vec::with_capacity(count),
            ends: Vec::with_capacity(count),
            rows: RunRows::Here(Vec::with_capacity(bytes)),
            left: 0,
            end: 0,
        });
        self.run_count.store(runs.len(), Ordering::Release);
        Some(runs.len() - 1)
    }

    /// Key and row of the last version that `push_to_run` added for `xmax` and that is still there.
    pub fn last_in_run(&self, table_id: TableId, xmax: TxnId) -> io::Result<Option<([u8; 8], Vec<u8>)>> {
        let is_own = |run: &Run| run.xmax == xmax && run.table_id == table_id;
        let give = |run: &Run| {
            let Some(last) = run.end.checked_sub(1) else { return Ok(None) };
            Ok(Some((run.keys[last], run.row(last)?.into_owned())))
        };
        {
            let runs = self.runs.read().unwrap();
            let Some(run) = runs.iter().rfind(|run| is_own(run)) else { return Ok(None) };
            if let RunRows::Here(_) = run.rows {
                return give(run);
            }
        }
        // All of its rows will be wanted.
        let mut runs = self.runs.write().unwrap();
        let Some(run) = runs.iter_mut().rfind(|run| is_own(run)) else { return Ok(None) };
        let rows = run.part(0..run.row_bytes())?.into_owned();
        self.hot_bytes.add(rows.len());
        run.rows = RunRows::Here(rows);
        give(run)
    }

    /// To be called now and then by a transaction that changes many rows, while it has no page locked: moves
    /// rows of its complete runs to disk if the versions take too much memory. The rest of a run stays, so that
    /// nothing changes for others or for a rollback. What the disk does not take stays in memory.
    pub fn limit_runs(&self, xmax: TxnId) {
        if self.hot_bytes.get() <= self.max_bytes || !self.has_runs() {
            return;
        }
        let Ok(mut mover) = self.mover.try_lock() else { return };
        let mut failed = false;
        while !failed && self.hot_bytes.get() > self.max_bytes {
            let written = {
                let runs = self.runs.read().unwrap();
                // The last one of a table still grows.
                let is_complete = |i: usize, run: &Run| runs[i + 1..].iter().any(|r| r.xmax == xmax && r.table_id == run.table_id);
                let found = runs.iter().enumerate().find(|(i, run)| {
                    run.xmax == xmax && matches!(&run.rows, RunRows::Here(rows) if !rows.is_empty()) && is_complete(*i, run)
                });
                let Some((_, run)) = found else { return };
                let RunRows::Here(rows) = &run.rows else { return };
                let place = mover.place(&self.dir).and_then(|(file, at)| file.write(rows, at).map(|_| (file, at)));
                place.map(|(file, at)| (run.id, file, at, rows.len()))
            };
            match written {
                Ok((id, file, at, len)) => {
                    mover.end = at + len as u64;
                    if let Some(run) = self.runs.write().unwrap().iter_mut().find(|run| run.id == id) {
                        run.rows = RunRows::File(file, at);
                        self.hot_bytes.sub(len);
                    }
                }
                Err(_) => {
                    mover.file = None;
                    failed = true;
                }
            }
        }
    }

    /// Removes the version that `last_in_run` gives, for `ROLLBACK`.
    pub fn remove_last_from_run(&self, table_id: TableId, xmax: TxnId) {
        let mut runs = self.runs.write().unwrap();
        self.rollbacks.fetch_add(1, Ordering::Release);
        let Some(r) = runs.iter().rposition(|run| run.xmax == xmax && run.table_id == table_id) else { return };
        let run = &mut runs[r];
        // The entry stays, because readers remember how many they have seen.
        run.xmins[run.end - 1] = REMOVED;
        run.left -= 1;
        while run.end > 0 && run.xmins[run.end - 1] == REMOVED {
            run.end -= 1;
        }
        if run.left == 0 {
            self.hot_bytes.sub(runs.remove(r).bytes());
            self.run_count.store(runs.len(), Ordering::Release);
        }
        self.total_versions.sub(1);
    }

    /// Counts the memory of a version that is not kept.
    fn keep_or_free(&self, version: &OldVersion, keep: bool) -> bool {
        if !keep {
            self.hot_bytes.sub(version.bytes());
        }
        keep
    }

    fn has_runs(&self) -> bool {
        self.run_count.load(Ordering::Acquire) != 0
    }

    /// Drops the version that `xmax` superseded, if no snapshot needs it. Not for `push_to_run`.
    pub fn drop_version(&self, table_id: TableId, key: &[u8], xmax: TxnId) {
        let lk = VersionKey::from_slice(table_id, key);
        let mut shard = self.shards[version_shard(table_id, key)].write().unwrap();
        let Shard { chains, versions, .. } = &mut *shard;
        let Some(chain) = chains.get_mut(&lk) else {
            return;
        };
        let dropped = chain.retain(|v| self.keep_or_free(v, v.xmax != xmax));
        if chain.is_empty() {
            chains.remove(&lk);
        }
        *versions -= dropped;
        self.total_versions.sub(dropped);
    }

    /// Removes the most recent version pushed by `aborted_txn_id` (used during `ROLLBACK`).
    pub fn pop_version_by_xmax(
        &self,
        table_id: TableId,
        key: &[u8],
        aborted_txn_id: TxnId,
    ) -> Option<OldVersion> {
        let shard = version_shard(table_id, key);
        let lk = VersionKey::from_slice(table_id, key);
        let mut shard = self.shards[shard].write().unwrap();
        let Shard { chains: map, versions, .. } = &mut *shard;
        self.rollbacks.fetch_add(1, Ordering::Release);
        let popped = if let Some(chain) = map.get_mut(&lk) {
            let newest = chain.as_slice().iter().rfind(|v| v.xmax == aborted_txn_id).cloned();
            if let Some(newest) = &newest {
                chain.retain(|v| self.keep_or_free(v, v.seq != newest.seq));
            }
            newest
        } else {
            None
        };
        if let Some(chain) = map.get(&lk) {
            if chain.is_empty() {
                map.remove(&lk);
            }
        }
        if popped.is_some() {
            *versions -= 1;
            self.total_versions.sub(1);
        }
        popped
    }

    /// Walks the version chain for `(table_id, key)` to find the exact historical version visible to `snapshot`.
    pub fn find_visible(
        &self,
        table_id: TableId,
        key: &[u8],
        snapshot: &Snapshot,
        txn_mgr: &TxnManager,
    ) -> io::Result<Option<Vec<u8>>> {
        if self.is_empty() {
            return Ok(None);
        }
        let vis = txn_mgr.visibility_guard();
        let lk = VersionKey::from_slice(table_id, key);
        {
            let shard = self.shards[version_shard(table_id, key)].read().unwrap();
            let chain = shard.chains.get(&lk).map_or(&[][..], Chain::as_slice);
            for v in chain.iter().rev() {
                if vis.is_visible(v.xmin, v.xmax, snapshot) {
                    return Ok(Some(v.row_bytes.to_vec()));
                }
            }
        }
        // A snapshot sees at most one version of a row, so it does not matter which are newer.
        if let (VersionKey::Key8(_, key), true) = (&lk, self.has_runs()) {
            for run in self.runs.read().unwrap().iter() {
                if let Some(i) = run.position(table_id, key) {
                    if vis.is_visible(run.xmins[i], run.xmax, snapshot) {
                        return Ok(Some(run.row(i)?.into_owned()));
                    }
                }
            }
        }
        drop(vis);
        if self.cold_versions.load(Ordering::Acquire) == 0 {
            return Ok(None);
        }
        let mut found = None;
        for segment in self.cold_with(table_id, key, snapshot.read_ts) {
            segment.find(table_id, key, |v| {
                if txn_mgr.visibility_guard().is_visible(v.xmin, v.xmax, snapshot) {
                    found = Some(v.row.to_vec());
                }
                found.is_some()
            })?;
            if found.is_some() {
                break;
            }
        }
        Ok(found)
    }

    /// The segments that may have a version of the row for a snapshot, the newest first.
    fn cold_with(&self, table_id: TableId, key: &[u8], read_ts: Timestamp) -> Vec<Arc<Segment>> {
        let (shard, hash) = (version_shard(table_id, key), hash_of(table_id, key));
        let may_have = |segment: &&Arc<Segment>| {
            let has_shard = match &segment.source {
                Source::Shards(first, ends) => (*first..first + ends.len()).contains(&shard),
                Source::Run(..) => true,
            };
            // Those superseded up to `read_ts` are not seen.
            has_shard && segment.superseded > read_ts && segment.may_have(hash)
        };
        self.cold.read().unwrap().iter().rev().filter(may_have).cloned().collect()
    }

    /// Moves versions of committed transactions to disk if all of them take more memory than they may. If
    /// the disk does not take them, they stay in memory.
    pub fn move_to_disk(&self, txn_mgr: &TxnManager) {
        if self.hot_bytes.get() <= self.max_bytes {
            return;
        }
        let Ok(mut mover) = self.mover.try_lock() else { return };
        if mover.paused_until.is_some_and(|until| Instant::now() < until) {
            return;
        }
        mover.paused_until = None;
        // Not what nobody needs.
        self.left_by_gc.store(0, Ordering::Relaxed);
        self.gc(txn_mgr.oldest_needed_ts(), txn_mgr);
        let target = self.max_bytes - self.max_bytes / 16;
        let is_enough = || self.hot_bytes.get() <= target;
        while !is_enough() && matches!(self.move_run(&mut mover, txn_mgr), Ok(true)) {}
        for _ in 0..VERSION_SHARDS / SHARDS_AT_ONCE {
            if is_enough() {
                return;
            }
            if self.move_shards(&mut mover, txn_mgr).is_err() {
                break;
            }
        }
        // With a limit of 0, what is open always takes too much.
        if !is_enough() && self.max_bytes > 0 {
            mover.paused_until = Some(Instant::now() + MOVE_PAUSE);
        }
    }

    /// Writes a segment behind the others.
    fn write_segment<'a>(
        &self,
        mover: &mut Mover,
        source: Source,
        versions: impl Iterator<Item = Version<'a>>,
        committed: impl Fn(TxnId) -> Timestamp,
    ) -> io::Result<Segment> {
        let (file, at) = mover.place(&self.dir)?;
        mover.next_id += 1;
        let segment = Segment::write(mover.next_id, source, &file, at, versions, committed);
        match &segment {
            Ok(segment) => mover.end += segment.bytes,
            Err(_) => mover.file = None,
        }
        segment
    }

    fn publish(&self, segment: Segment) {
        self.cold_versions.fetch_add(segment.count, Ordering::Release);
        self.cold.write().unwrap().push(Arc::new(segment));
    }

    /// Moves the oldest run of a committed transaction. Returns `false` if there is none.
    fn move_run(&self, mover: &mut Mover, txn_mgr: &TxnManager) -> io::Result<bool> {
        if !self.has_runs() {
            return Ok(false);
        }
        let committed = |txn: TxnId| txn_mgr.commit_ts_of(txn).unwrap_or(0);
        let segment = {
            let runs = self.runs.read().unwrap();
            let Some(run) = runs.iter().find(|run| txn_mgr.commit_ts_of(run.xmax).is_some()) else { return Ok(false) };
            let rows = run.part(0..run.row_bytes())?;
            let version = |i: usize| Version {
                table_id: run.table_id,
                key: &run.keys[i],
                xmin: run.xmins[i],
                xmax: run.xmax,
                seq: 0,
                row: &rows[run.place(i)],
            };
            self.write_segment(mover, Source::Run(run.id, run.keys.len()), run.present().map(version), committed)?
        };
        let Source::Run(id, _) = segment.source else { return Ok(false) };
        self.publish(segment);
        let mut runs = self.runs.write().unwrap();
        if let Some(at) = runs.iter().position(|run| run.id == id) {
            let run = runs.remove(at);
            self.run_count.store(runs.len(), Ordering::Release);
            self.hot_bytes.sub(run.bytes());
            self.total_versions.sub(run.left);
        }
        Ok(true)
    }

    /// Moves the versions of committed transactions in the next few shards.
    fn move_shards(&self, mover: &mut Mover, txn_mgr: &TxnManager) -> io::Result<()> {
        let first = mover.next_shard;
        mover.next_shard = (first + SHARDS_AT_ONCE) % VERSION_SHARDS;
        let committed = |txn: TxnId| txn_mgr.commit_ts_of(txn).unwrap_or(0);
        let mut found: Vec<(VersionKey, OldVersion)> = vec![];
        let mut ends = vec![];
        for (shard, next_seq) in self.shards[first..].iter().zip(&self.next_seqs[first..]).take(SHARDS_AT_ONCE) {
            let shard = shard.read().unwrap();
            ends.push(next_seq.load(Ordering::Relaxed));
            for (key, chain) in &shard.chains {
                let done = chain.as_slice().iter().filter(|v| txn_mgr.commit_ts_of(v.xmax).is_some());
                found.extend(done.map(|v| (key.clone(), v.clone())));
            }
        }
        if found.is_empty() {
            return Ok(());
        }
        found.sort_unstable_by(|(a, v), (b, w)| (a.parts(), v.seq).cmp(&(b.parts(), w.seq)));
        let versions = found.iter().map(|(key, v)| {
            let (table_id, key) = key.parts();
            Version { table_id, key, xmin: v.xmin, xmax: v.xmax, seq: v.seq, row: &v.row_bytes }
        });
        let segment = self.write_segment(mover, Source::Shards(first, ends), versions, committed)?;
        self.publish(segment);
        let mut moved: [HashMap<VersionKey, Vec<u64>, BuildHasherDefault<FxHasher>>; SHARDS_AT_ONCE] = Default::default();
        for (key, version) in found {
            let (table_id, bytes) = key.parts();
            let shard = version_shard(table_id, bytes) - first;
            moved[shard].entry(key).or_default().push(version.seq);
        }
        for (shard, moved) in self.shards[first..].iter().zip(moved) {
            let mut shard = shard.write().unwrap();
            let shard = &mut *shard;
            for (key, seqs) in moved {
                let Entry::Occupied(mut chain) = shard.chains.entry(key) else { continue };
                let count = chain.get_mut().retain(|v| self.keep_or_free(v, !seqs.contains(&v.seq)));
                if chain.get().is_empty() {
                    chain.remove();
                }
                shard.versions -= count;
                self.total_versions.sub(count);
            }
            shard.forget_removed();
            shard.release_unused();
        }
        Ok(())
    }

    /// Number of versions removed by rollbacks so far. If it is the same before and after a reader has
    /// looked at an index and at this store, no version moved back into the index unnoticed.
    pub fn rollbacks(&self) -> u64 {
        self.rollbacks.load(Ordering::Acquire)
    }

    /// Number of versions ever added. If it is unchanged, `for_each_added` has nothing new.
    pub fn additions(&self) -> u64 {
        self.additions.get() as u64
    }

    /// Calls `f` with the versions of `table_id` (8-byte keys) added since the last call with the same
    /// `positions`, except those removed again. No locks are held during the calls. After an error the
    /// next call may repeat some versions, and so may this one if they are being moved to disk.
    pub fn for_each_added<E: From<io::Error>>(
        &self,
        table_id: TableId,
        positions: &mut VersionPositions,
        mut f: impl FnMut(&[u8; 8], &[u8]) -> Result<(), E>,
    ) -> Result<(), E> {
        let (seen_shards, seen_runs) = (positions.shards, positions.runs.clone());
        let mut found: Vec<([u8; 8], Arc<[u8]>)> = Vec::new();
        for ((shard, next_seq), position) in
            self.shards.iter().zip(&self.next_seqs).zip(&mut positions.shards)
        {
            // Usually only a few shards have new versions, so do not lock the others.
            if next_seq.load(Ordering::Acquire) == *position {
                continue;
            }
            let next = {
                let shard = shard.read().unwrap();
                let start = shard.added.partition_point(|&(seq, ..)| seq < *position);
                for &(seq, tid, key) in shard.added.range(start..) {
                    if tid != table_id {
                        continue;
                    }
                    let chain = shard.chains.get(&VersionKey::Key8(tid, key));
                    if let Some(v) = chain.and_then(|chain| chain.as_slice().iter().find(|v| v.seq == seq)) {
                        found.push((key, v.row_bytes.clone()));
                    }
                }
                next_seq.load(Ordering::Relaxed)
            };
            for (key, row) in found.drain(..) {
                f(&key, &row)?;
            }
            *position = next;
        }
        let lens: HashMap<u64, usize> = {
            let runs = self.runs.read().unwrap();
            runs.iter().filter(|run| run.table_id == table_id).map(|run| (run.id, run.keys.len())).collect()
        };
        positions.runs.retain(|id, _| lens.contains_key(id));
        for (id, len) in lens {
            let seen = positions.runs.entry(id).or_default();
            if *seen == len {
                continue;
            }
            let mut added: Vec<([u8; 8], usize)> = Vec::new();
            let mut rows: Vec<u8> = Vec::new();
            if let Some(run) = self.runs.read().unwrap().iter().find(|run| run.id == id) {
                let start = seen.checked_sub(1).map_or(0, |last| run.ends[last] as usize);
                let part = run.part(start..run.ends[len - 1] as usize)?;
                for i in (*seen..len).filter(|&i| run.xmins[i] != REMOVED) {
                    let place = run.place(i);
                    rows.extend_from_slice(&part[place.start - start..place.end - start]);
                    added.push((run.keys[i], rows.len()));
                }
            }
            let mut start = 0;
            for (key, end) in added {
                f(&key, &rows[start..end])?;
                start = end;
            }
            *seen = len;
        }
        // Those that were moved before they were seen. After the others, so that none is missed.
        if self.cold_versions.load(Ordering::Acquire) == 0 {
            positions.cold.clear();
            return Ok(());
        }
        let segments = self.cold.read().unwrap().clone();
        positions.cold.retain(|id| segments.iter().any(|segment| segment.id == *id));
        for segment in segments {
            if positions.cold.contains(&segment.id) {
                continue;
            }
            let is_new = match &segment.source {
                Source::Shards(first, ends) => ends.iter().zip(&seen_shards[*first..]).any(|(end, seen)| end > seen),
                // A run is moved after its last version was added.
                Source::Run(id, len) => seen_runs.get(id).is_none_or(|seen| seen < len),
            };
            if is_new && segment.has_table(table_id) {
                segment.for_each(table_id, |v| {
                    let Ok(key) = <&[u8; 8]>::try_from(v.key) else { return Ok(()) };
                    match segment.source {
                        Source::Shards(..) if v.seq < seen_shards[version_shard(table_id, key)] => Ok(()),
                        _ => f(key, v.row),
                    }
                })?;
            }
            positions.cold.insert(segment.id);
        }
        Ok(())
    }

    /// Calls `f` with those of `keys` that have older versions in `table_id`, and maybe with some others.
    pub fn for_each_with_versions(
        &self,
        table_id: TableId,
        keys: impl ExactSizeIterator<Item = [u8; 8]>,
        mut f: impl FnMut([u8; 8]),
    ) {
        if self.is_empty() || keys.len() == 0 {
            return;
        }
        let in_cold = |key: &[u8; 8]| {
            self.cold_versions.load(Ordering::Acquire) != 0 && !self.cold_with(table_id, key, 0).is_empty()
        };
        if keys.len() <= self.len() {
            for key in keys {
                let in_chains = {
                    let shard = self.shards[version_shard(table_id, &key)].read().unwrap();
                    shard.chains.contains_key(&VersionKey::Key8(table_id, key))
                };
                let in_runs = || {
                    let runs = self.runs.read().unwrap();
                    runs.iter().any(|run| run.position(table_id, &key).is_some())
                };
                if in_chains || (self.has_runs() && in_runs()) || in_cold(&key) {
                    f(key);
                }
            }
            return;
        }
        let mut changed: HashSet<[u8; 8]> = HashSet::new();
        for run in self.runs.read().unwrap().iter().filter(|run| run.table_id == table_id) {
            changed.extend(run.present().map(|i| run.keys[i]));
        }
        for shard in &self.shards {
            changed.extend(shard.read().unwrap().chains.keys().filter_map(|key| match key {
                VersionKey::Key8(tid, key) if *tid == table_id => Some(*key),
                _ => None,
            }));
        }
        keys.filter(|key| changed.contains(key) || in_cold(key)).for_each(f);
    }

    /// Announces index changes for `keys`. Autocommit writes commit first and update the indexes
    /// afterwards, so they must call this before they commit.
    pub fn begin_index_change(&self, table_id: TableId, keys: Vec<[u8; 8]>) -> IndexChange<'_> {
        let id = self.next_index_change.fetch_add(1, Ordering::Relaxed);
        self.index_change_count.fetch_add(1, Ordering::Release);
        self.index_changes.lock().unwrap().insert(id, (table_id, keys));
        IndexChange { store: self, id }
    }

    pub fn has_index_changes(&self) -> bool {
        self.index_change_count.load(Ordering::Acquire) != 0
    }

    /// Calls `f` with the rows of `table_id` whose index entries are changing right now.
    pub fn for_each_index_change(&self, table_id: TableId, mut f: impl FnMut(&[u8; 8])) {
        if !self.has_index_changes() {
            return;
        }
        for (tid, keys) in self.index_changes.lock().unwrap().values() {
            if *tid == table_id {
                keys.iter().for_each(&mut f);
            }
        }
    }

    /// Drops the versions that no running or later snapshot sees, also those between two snapshots: next
    /// to a transaction that stays open, a row keeps one version for it and not one for each change.
    /// Does nothing if there is probably little to drop, which `oldest_needed_ts` helps to tell.
    /// Returns the number of reclaimed versions.
    pub fn gc(&self, oldest_needed_ts: Timestamp, txn_mgr: &TxnManager) -> usize {
        if self.is_empty() {
            return 0;
        }
        let prev_wm = self.last_gc_watermark.load(Ordering::Acquire);
        // While the oldest snapshot stays, only versions between snapshots can be dropped, and those added
        // since then by writes that had committed before. Look for them while that is cheap, and when
        // there are so many new versions that looking at all takes no longer than adding those did.
        const ALWAYS_COLLECT: usize = 64;
        const MIN_GROWTH: usize = 1024;
        let len = self.total_versions.get();
        let grown = len >= MIN_GROWTH.max(2 * self.left_by_gc.load(Ordering::Relaxed));
        if oldest_needed_ts <= prev_wm && len > ALWAYS_COLLECT && !grown {
            return 0;
        }
        // Prevent 32-thread GC thundering herd across all 64 shards under heavy write concurrency.
        if self
            .gc_in_progress
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            return 0;
        }
        struct GcGuard<'a>(&'a AtomicBool);
        impl Drop for GcGuard<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _gc_guard = GcGuard(&self.gc_in_progress);

        let snapshots = txn_mgr.needed_snapshots();
        let vis = txn_mgr.visibility_guard();
        let needed = |xmin: TxnId, xmax: TxnId| match vis.commit_ts_of(xmax) {
            // If it is unknown when the version was created, any snapshot before `xmax` may see it.
            Some(superseded) => snapshots.see(vis.commit_ts_of(xmin).unwrap_or(0), superseded),
            None => true,
        };
        let mut reclaimed = 0usize;
        if self.has_runs() {
            let mut runs = self.runs.write().unwrap();
            runs.retain(|run| {
                // Neighbors usually have the same `xmin`.
                let mut last = REMOVED;
                let keep = run.xmins.iter().any(|&xmin| {
                    let new = xmin != last && xmin != REMOVED;
                    last = xmin;
                    new && needed(xmin, run.xmax)
                });
                if !keep {
                    reclaimed += run.left;
                    self.hot_bytes.sub(run.bytes());
                }
                keep
            });
            self.run_count.store(runs.len(), Ordering::Release);
        }
        for shard in &self.shards {
            let mut shard = shard.write().unwrap();
            let Shard { chains, versions, added, .. } = &mut *shard;
            if chains.is_empty() {
                added.clear();
                shard.release_unused();
                continue;
            }
            chains.retain(|_, chain| {
                let dropped = chain.retain(|v| self.keep_or_free(v, needed(v.xmin, v.xmax)));
                reclaimed += dropped;
                *versions -= dropped;
                !chain.is_empty()
            });
            if chains.is_empty() {
                added.clear();
            }
            shard.release_unused();
        }
        drop(vis);
        if reclaimed > 0 {
            self.total_versions.sub(reclaimed);
        }
        self.left_by_gc.store(self.total_versions.get(), Ordering::Relaxed);
        if self.cold_versions.load(Ordering::Acquire) != 0 {
            let is_unneeded = |segment: &mut Arc<Segment>| !snapshots.see(segment.created, segment.superseded);
            let unneeded: Vec<_> = self.cold.write().unwrap().extract_if(.., is_unneeded).collect();
            let count: usize = unneeded.iter().map(|segment| segment.count).sum();
            self.cold_versions.fetch_sub(count, Ordering::Release);
            reclaimed += count;
            drop(unneeded);
            if let (true, Ok(mut mover)) = (self.cold.read().unwrap().is_empty(), self.mover.try_lock()) {
                mover.file = None;
            }
        }
        self.last_gc_watermark
            .fetch_max(oldest_needed_ts, Ordering::Release);
        reclaimed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_of_a_row_and_memory_of_large_transactions() {
        let store = VersionStore::new();
        let txns = TxnManager::new(1);
        let key = |i: u64| i.to_be_bytes();
        let old = txns.begin();
        let mut previous = 0;
        let mut readers = Vec::new();
        for value in 0..4u8 {
            let writer = txns.begin();
            store.push_old_version(1, &key(5), previous, writer.txn_id, vec![value]);
            readers.push((value, txns.begin()));
            txns.commit(writer.txn_id);
            previous = writer.txn_id;
        }
        for (value, reader) in &readers {
            assert_eq!(store.find_visible(1, &key(5), reader, &txns).unwrap(), Some(vec![*value]));
        }
        let aborted = txns.begin();
        store.push_old_version(1, &key(5), previous, aborted.txn_id, vec![9]);
        let popped = store.pop_version_by_xmax(1, &key(5), aborted.txn_id).unwrap();
        assert_eq!((&popped.row_bytes[..], store.len()), (&[9][..], 4));
        assert!(store.pop_version_by_xmax(1, &key(5), aborted.txn_id).is_none());
        txns.abort(aborted.txn_id);
        for (_, reader) in &readers {
            txns.end_read_only(reader.txn_id);
        }
        txns.end_read_only(old.txn_id);

        let writer = txns.begin();
        for i in 0..50_000 {
            store.push_old_version(1, &key(i), 0, writer.txn_id, vec![0; 40]);
        }
        txns.commit(writer.txn_id);
        store.gc(txns.oldest_needed_ts(), &txns);
        assert!(store.is_empty());
        for shard in &store.shards {
            let shard = shard.read().unwrap();
            assert!(shard.chains.is_empty());
            assert!(shard.chains.capacity() <= KEEP_CAPACITY && shard.added.capacity() <= KEEP_CAPACITY);
        }
    }

    #[test]
    fn collecting_between_snapshots_changes_no_answer() {
        const ROWS: u64 = 40;
        let txns = TxnManager::new(1);
        let (collected, complete) = (VersionStore::new(), VersionStore::new());
        let key = |i: u64| i.to_be_bytes();
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut random = move |n: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % n
        };
        let mut current = [0u64; ROWS as usize];
        let mut open = Vec::new();
        let mut reads = Vec::new();
        let (mut most, mut dropped) = (0, 0);
        for step in 0..6000u64 {
            match random(8) {
                0 if open.len() < 5 => open.push(txns.begin()),
                1 if reads.len() < 5 => reads.push(txns.read_snapshot()),
                2 if !open.is_empty() => {
                    let snapshot = open.swap_remove(random(open.len() as u64) as usize);
                    txns.end_read_only(snapshot.txn_id);
                }
                3 if !reads.is_empty() => drop(reads.swap_remove(random(reads.len() as u64) as usize)),
                _ => {
                    let writer = txns.begin();
                    let in_run = random(2) == 0;
                    for i in (random(4)..ROWS).step_by(1 + random(9) as usize) {
                        let (xmin, row) = (current[i as usize], step.to_be_bytes());
                        if !in_run || !collected.push_to_run(1, key(i), xmin, writer.txn_id, &row) {
                            collected.push_old_version(1, &key(i), xmin, writer.txn_id, &row[..]);
                        }
                        complete.push_old_version(1, &key(i), xmin, writer.txn_id, &row[..]);
                        current[i as usize] = writer.txn_id;
                    }
                    txns.commit(writer.txn_id);
                }
            }
            if step % 3 == 0 {
                // As if there were many new versions.
                collected.left_by_gc.store(0, Ordering::Relaxed);
                dropped += collected.gc(txns.oldest_needed_ts(), &txns);
                most = most.max(collected.len());
            }
            if step % 20 == 0 {
                for snapshot in open.iter().copied().chain(reads.iter().map(|read| **read)) {
                    for i in 0..ROWS {
                        assert_eq!(
                            collected.find_visible(1, &key(i), &snapshot, &txns).unwrap(),
                            complete.find_visible(1, &key(i), &snapshot, &txns).unwrap(),
                            "step {step}, row {i}"
                        );
                    }
                }
            }
        }
        assert!(dropped > 10_000 && most < 2000, "{dropped} dropped, at most {most} kept");
    }

    #[test]
    fn a_long_transaction_keeps_one_version_of_each_row() {
        let txns = TxnManager::new(1);
        let store = VersionStore::new();
        let old = txns.begin();
        let mut previous = 0;
        let mut most = 0;
        for change in 0..50u8 {
            let writer = txns.begin();
            for i in 0..1000u64 {
                store.push_old_version(1, &i.to_be_bytes(), previous, writer.txn_id, vec![change]);
            }
            txns.commit(writer.txn_id);
            previous = writer.txn_id;
            store.gc(txns.oldest_needed_ts(), &txns);
            most = most.max(store.len());
        }
        assert!(most <= 2000, "{most} versions");
        for i in 0..1000u64 {
            assert_eq!(store.find_visible(1, &i.to_be_bytes(), &old, &txns).unwrap(), Some(vec![0]));
        }
        txns.end_read_only(old.txn_id);
        store.gc(txns.oldest_needed_ts(), &txns);
        assert!(store.is_empty());
    }

    #[test]
    fn versions_added_together_are_those_added_one_by_one() {
        let (one, many) = (VersionStore::new(), VersionStore::new());
        // Longer than a run, with empty rows, some that fill a run, and one that no run takes.
        for (table, count, len) in [(1, 350, 9usize), (2, 100, 0), (3, 1, 5), (4, 5, Run::MAX_BYTES / 2), (5, 3, Run::MAX_BYTES + 1), (1, 250, 30)] {
            let row = |i: usize| vec![i as u8; if len > 100 { len } else { i % (len + 1) }];
            let start = if len == 30 { 1000u64 } else { 0 };
            let (mut keys, mut xmins, mut ends, mut rows) = (vec![], vec![], vec![], vec![]);
            let mut taken = 0;
            for i in 0..count {
                keys.push((start + i as u64 * 2).to_be_bytes());
                xmins.push(i as u64 % 7);
                rows.extend(row(i));
                ends.push(rows.len());
                taken += one.push_to_run(table, keys[i], xmins[i], 99, &row(i)) as usize;
            }
            assert_eq!(many.push_many_to_run(table, 99, &OldRows { keys: &keys, xmins: &xmins, ends: &ends, rows: &rows }), taken);
            assert_eq!(taken, if table == 5 { 0 } else { count });
        }
        assert_eq!((one.len(), one.hot_bytes.get()), (many.len(), many.hot_bytes.get()));
        for table in 1..=5 {
            loop {
                let last = one.last_in_run(table, 99).unwrap();
                assert!(last == many.last_in_run(table, 99).unwrap());
                if last.is_none() {
                    break;
                }
                one.remove_last_from_run(table, 99);
                many.remove_last_from_run(table, 99);
            }
        }
        assert!(many.is_empty() && many.hot_bytes.get() == 0);
    }

    #[test]
    fn runs_answer_like_single_versions() {
        let runs = VersionStore::new();
        let single = VersionStore::new();
        let txns = TxnManager::new(1);
        let key = |i: u64| (i * 3).to_be_bytes();
        let row = |i: u64, version: u64| vec![(i + version) as u8; (i % 50) as usize];
        const ROWS: u64 = 40_000;
        let (mut from_runs, mut from_single) = (VersionPositions::default(), VersionPositions::default());
        let added = |store: &VersionStore, positions: &mut VersionPositions| {
            let mut rows = Vec::new();
            store
                .for_each_added(1, positions, |key, row| {
                    rows.push((*key, row.to_vec()));
                    Ok::<_, io::Error>(())
                })
                .unwrap();
            rows.sort();
            rows
        };
        let mut readers = vec![txns.begin()];
        let mut previous = 0;
        // Two statements of each transaction overlap. The last transaction stays open.
        let mut last = readers[0].txn_id;
        for version in 0..3 {
            let writer = txns.begin();
            last = writer.txn_id;
            for i in (version * 100..ROWS / 2).chain(ROWS / 2..ROWS) {
                assert!(runs.push_to_run(1, key(i), previous, last, &row(i, version)));
                single.push_old_version(1, &key(i), previous, last, row(i, version));
                if i == 1000 || i == ROWS - 1 {
                    assert_eq!(added(&runs, &mut from_runs), added(&single, &mut from_single));
                }
            }
            if version < 2 {
                txns.commit(last);
                readers.push(txns.begin());
                previous = last;
            }
        }
        // Another table and another transaction in between.
        let other = txns.begin();
        assert!(runs.push_to_run(2, key(7), 0, other.txn_id, b"other"));
        single.push_old_version(2, &key(7), 0, other.txn_id, b"other".to_vec());

        let same = |what: &str, readers: &[Snapshot]| {
            assert_eq!(runs.len(), single.len(), "{what}");
            for reader in readers {
                for i in (0..ROWS + 5).step_by(37) {
                    for table in [1, 2] {
                        assert_eq!(
                            runs.find_visible(table, &key(i), reader, &txns).unwrap(),
                            single.find_visible(table, &key(i), reader, &txns).unwrap(),
                            "{what}: row {i}"
                        );
                    }
                }
            }
            for count in [50, 3 * ROWS] {
                let found = |store: &VersionStore| {
                    let mut found = Vec::new();
                    let keys: Vec<_> = (0..count).map(|i| (i * 2).to_be_bytes()).collect();
                    store.for_each_with_versions(1, keys.into_iter(), |key| found.push(key));
                    found
                };
                assert_eq!(found(&runs), found(&single), "{what}");
            }
        };
        same("all versions", &readers);
        let undo = |i: u64| {
            let popped = single.pop_version_by_xmax(1, &key(i), last).unwrap();
            assert_eq!(runs.last_in_run(1, last).unwrap(), Some((key(i), popped.row_bytes.to_vec())));
            runs.remove_last_from_run(1, last);
        };
        (ROWS - 1000..ROWS).rev().for_each(undo);
        same("a part of a transaction undone", &readers);
        for i in ROWS - 700..ROWS {
            assert!(runs.push_to_run(1, key(i), previous, last, &row(i, 7)));
            single.push_old_version(1, &key(i), previous, last, row(i, 7));
        }
        assert_eq!(added(&runs, &mut from_runs), added(&single, &mut from_single));
        // Those before the first part, which are behind removed ones, follow.
        (ROWS - 700..ROWS).rev().for_each(undo);
        (ROWS - 1300..ROWS - 1000).rev().for_each(undo);
        same("and a part of the rest", &readers);
        txns.end_read_only(readers.remove(0).txn_id);
        for store in [&runs, &single] {
            store.gc(txns.oldest_needed_ts(), &txns);
        }
        same("after collecting some", &readers);
        // Those of the first transaction are gone as a whole.
        assert_eq!(runs.runs.read().unwrap().iter().filter(|run| run.table_id == 1).map(|run| run.xmax).collect::<HashSet<_>>().len(), 2);
        for id in readers.drain(..).map(|reader| reader.txn_id) {
            txns.end_read_only(id);
        }
        txns.commit(last);
        txns.commit(other.txn_id);
        runs.gc(txns.oldest_needed_ts(), &txns);
        assert!(runs.is_empty() && !runs.has_runs() && runs.approx_bytes() == 0);
        assert!(added(&runs, &mut from_runs).is_empty() && from_runs.runs.is_empty());

        // Too many runs to search: the caller keeps the version the other way.
        let writer = txns.begin();
        let placed = (0..1000u64).rev().filter(|&i| runs.push_to_run(1, key(i), 0, writer.txn_id, b"x")).count();
        assert_eq!((placed, runs.len()), (256, 256));
    }

    #[test]
    fn versions_on_disk_answer_like_those_in_memory() {
        const ROWS: u64 = 3000;
        let txns = TxnManager::new(1);
        // The first one moves everything that is committed as soon as anything is.
        let (small, large) = (VersionStore::with_limit(0, std::env::temp_dir()), VersionStore::new());
        let mut state = 0x2545_F491_4F6C_DD1Du64;
        let mut random = move |n: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % n
        };
        let mut current: HashMap<(TableId, Vec<u8>), (TxnId, Vec<u8>)> = HashMap::new();
        let mut open: Vec<Snapshot> = vec![];
        let (mut seen_small, mut seen_large) = (VersionPositions::default(), VersionPositions::default());
        let (mut added_small, mut added_large) = (HashSet::new(), HashSet::new());
        let (mut moved, mut dropped, mut in_file) = (0, 0, 0);
        for step in 0..400u64 {
            if open.len() < 4 && random(3) == 0 {
                open.push(txns.begin());
            }
            let writer = txns.begin();
            let table = 1 + random(2) as TableId;
            let in_run = random(4) == 0;
            let undone = random(5) == 0;
            let first = random(ROWS);
            let mut changed = vec![];
            for i in 0..random(400) {
                // Text keys too, and long rows.
                let n = if in_run { first + i } else { random(ROWS) };
                let key = if !in_run && n % 7 == 0 { format!("key {n}").into_bytes() } else { n.to_be_bytes().to_vec() };
                let (xmin, row) = current.get(&(table, key.clone())).cloned().unwrap_or_default();
                if xmin == writer.txn_id || changed.contains(&key) {
                    continue;
                }
                for store in [&small, &large] {
                    let is_in_run = in_run && store.push_to_run(table, key[..].try_into().unwrap(), xmin, writer.txn_id, &row);
                    assert_eq!(is_in_run, in_run);
                    if !in_run {
                        store.push_old_version(table, &key, xmin, writer.txn_id, &row[..]);
                    }
                }
                changed.push(key);
            }
            // While the transaction is open, it and others may move theirs.
            small.limit_runs(writer.txn_id);
            in_file = in_file.max(small.runs.read().unwrap().iter().filter(|run| matches!(run.rows, RunRows::File(..))).count());
            small.move_to_disk(&txns);
            if undone {
                for key in changed.iter().rev() {
                    for store in [&small, &large] {
                        if in_run {
                            assert_eq!(store.last_in_run(table, writer.txn_id).unwrap().map(|v| v.0.to_vec()), Some(key.clone()));
                            store.remove_last_from_run(table, writer.txn_id);
                        } else {
                            assert!(store.pop_version_by_xmax(table, key, writer.txn_id).is_some());
                        }
                    }
                }
                txns.abort(writer.txn_id);
            } else {
                for key in changed {
                    let len = if random(50) == 0 { 20_000 } else { random(60) as usize };
                    current.insert((table, key), (writer.txn_id, vec![step as u8; len]));
                }
                txns.commit(writer.txn_id);
            }
            if random(4) != 0 {
                small.move_to_disk(&txns);
                small.mover.lock().unwrap().paused_until = None;
                moved = moved.max(small.on_disk().0);
            }
            if random(3) == 0 {
                for (store, positions, added) in [(&small, &mut seen_small, &mut added_small), (&large, &mut seen_large, &mut added_large)] {
                    store.for_each_added(1, positions, |key, row| {
                        added.insert((*key, row.to_vec()));
                        Ok::<_, io::Error>(())
                    }).unwrap();
                }
            }
            if random(6) == 0 && !open.is_empty() {
                let ended = open.remove(random(open.len() as u64) as usize);
                txns.end_read_only(ended.txn_id);
                dropped += small.gc(txns.oldest_needed_ts(), &txns);
            }
            if step % 10 == 0 {
                for snapshot in &open {
                    for n in (random(5)..ROWS).step_by(5) {
                        for key in [n.to_be_bytes().to_vec(), format!("key {n}").into_bytes()] {
                            for table in [1, 2] {
                                let find = |store: &VersionStore| store.find_visible(table, &key, snapshot, &txns).unwrap();
                                assert_eq!(find(&small), find(&large), "step {step}, row {n}");
                            }
                        }
                    }
                }
                for count in [30, 20 * ROWS] {
                    let with = |store: &VersionStore| {
                        let mut found = HashSet::new();
                        let keys: Vec<_> = (0..count).map(|n| n.to_be_bytes()).collect();
                        store.for_each_with_versions(1, keys.into_iter(), |key| { found.insert(key); });
                        found
                    };
                    let of_small = with(&small);
                    // Those that no snapshot sees may be gone from the first one.
                    let needed = with(&large).into_iter().filter(|key| {
                        open.iter().any(|s| large.find_visible(1, key, s, &txns).unwrap().is_some())
                    });
                    needed.for_each(|key| assert!(of_small.contains(&key)));
                }
            }
        }
        assert!(moved > 2000 && dropped > 2000 && in_file > 0, "{moved} moved, {dropped} dropped, {in_file} runs in the file");
        // A version that was never seen may have been dropped first, but nothing else may be missing.
        assert!(added_small.is_subset(&added_large) && added_small.len() > 2000);
        open.iter().for_each(|snapshot| txns.end_read_only(snapshot.txn_id));
        small.gc(txns.oldest_needed_ts(), &txns);
        assert!(small.is_empty() && small.on_disk() == (0, 0) && small.approx_bytes() == 0);
        assert_eq!(small.hot_bytes.get(), 0);
        assert!(small.mover.lock().unwrap().file.is_none());
    }

    #[test]
    fn versions_stay_in_memory_if_the_disk_does_not_take_them() {
        let store = VersionStore::with_limit(0, "/no/such/directory".into());
        let txns = TxnManager::new(1);
        let reader = txns.begin();
        let writer = txns.begin();
        for i in 0..1000u64 {
            store.push_old_version(1, &i.to_be_bytes(), 0, writer.txn_id, vec![i as u8]);
            assert!(store.push_to_run(2, i.to_be_bytes(), 0, writer.txn_id, &[i as u8]));
        }
        txns.commit(writer.txn_id);
        store.move_to_disk(&txns);
        assert_eq!((store.len(), store.on_disk().0), (2000, 0));
        for i in 0..1000u64 {
            for table in [1, 2] {
                assert_eq!(store.find_visible(table, &i.to_be_bytes(), &reader, &txns).unwrap(), Some(vec![i as u8]));
            }
        }
    }
}
