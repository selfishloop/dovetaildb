use std::collections::{BTreeMap, HashMap};
use std::ops::Deref;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, RwLock};

use dovetail_common::TxnId;

use crate::status_table::{StatusTable, StatusView};

pub type Timestamp = u64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxnStatus {
    Active,
    Committed(Timestamp),
    Aborted,
}

/// Immutable MVCC Snapshot captured at transaction `BEGIN` (or statement start for autocommit).
#[derive(Debug, Clone, Copy)]
pub struct Snapshot {
    pub txn_id: TxnId,
    pub read_ts: Timestamp,
}

/// Coordinates Transaction IDs, monotonic Commit Timestamps, active snapshot watermarks,
/// and MVCC row visibility checks.
pub struct TxnManager {
    next_txn_id: AtomicU64,
    commit_ts: AtomicU64,
    /// Map of active `txn_id -> read_ts` for GC watermark computation.
    active_txns: RwLock<HashMap<TxnId, Timestamp>>,
    /// Held while `statuses` and `commit_ts` change. Locked after `active_txns`.
    commits: Mutex<()>,
    /// Status of recent transactions (Committed(ts) / Aborted / Active).
    /// Historical transactions whose commit_ts <= `pruned_watermark` are treated as committed
    /// at timestamp 0 (visible to every active and future snapshot!).
    statuses: StatusTable,
    /// All transactions with `txn_id <= committed_before_watermark` that were NOT aborted are
    /// guaranteed committed before any currently active snapshot.
    pruned_watermark: AtomicU64,
    /// Snapshots of running reads outside a transaction: each `read_ts`, counted.
    readers: Mutex<BTreeMap<Timestamp, usize>>,
    reader_count: AtomicUsize,
}

/// An autocommit write that is in the log, but not completely in the tables and indexes yet.
#[must_use]
pub struct ApplyingWrite<'a> {
    txn_mgr: &'a TxnManager,
    txn_id: TxnId,
}

impl Drop for ApplyingWrite<'_> {
    fn drop(&mut self) {
        self.txn_mgr.commit_reserved(self.txn_id);
    }
}

/// Snapshot of a read outside a transaction. While it exists, writers keep the row versions it sees.
pub struct ReadSnapshot<'a> {
    txn_mgr: &'a TxnManager,
    snapshot: Snapshot,
}

/// What the running transactions and registered reads, and all later ones, may still see.
pub(crate) struct NeededSnapshots {
    /// Every `read_ts` in use, ascending.
    read_ts: Vec<Timestamp>,
    /// Later snapshots have at least this `read_ts`.
    later: Timestamp,
}

impl NeededSnapshots {
    /// Whether one of them sees a row version that was created and superseded at these commit timestamps.
    pub(crate) fn see(&self, created: Timestamp, superseded: Timestamp) -> bool {
        let first = self.read_ts.partition_point(|&ts| ts < created);
        superseded > self.later || self.read_ts.get(first).is_some_and(|&ts| ts < superseded)
    }
}

impl Deref for ReadSnapshot<'_> {
    type Target = Snapshot;

    fn deref(&self) -> &Snapshot {
        &self.snapshot
    }
}

impl Drop for ReadSnapshot<'_> {
    fn drop(&mut self) {
        let mut readers = self.txn_mgr.readers.lock().unwrap();
        if let Some(count) = readers.get_mut(&self.snapshot.read_ts) {
            *count -= 1;
            if *count == 0 {
                readers.remove(&self.snapshot.read_ts);
            }
        }
        self.txn_mgr.reader_count.fetch_sub(1, Ordering::Release);
    }
}

impl TxnManager {
    pub fn new(initial_next_txn_id: TxnId) -> Self {
        let start = initial_next_txn_id.max(1);
        Self {
            next_txn_id: AtomicU64::new(start),
            commit_ts: AtomicU64::new(1),
            active_txns: RwLock::new(HashMap::new()),
            commits: Mutex::new(()),
            statuses: StatusTable::default(),
            pruned_watermark: AtomicU64::new(start.saturating_sub(1)),
            readers: Mutex::new(BTreeMap::new()),
            reader_count: AtomicUsize::new(0),
        }
    }

    #[inline]
    pub fn current_commit_ts(&self) -> Timestamp {
        self.commit_ts.load(Ordering::Acquire)
    }

    #[inline]
    pub fn next_txn_id_hint(&self) -> TxnId {
        self.next_txn_id.load(Ordering::Acquire)
    }

    /// Starts a new transaction and atomically captures its Snapshot Isolation `read_ts`
    /// while registering both `active_txns` and `statuses` so GC can never reclaim versions
    /// needed by this snapshot and `read_ts` never observes a half-committed transaction.
    pub fn begin(&self) -> Snapshot {
        let mut active = self.active_txns.write().unwrap();
        let _commits = self.commits.lock().unwrap();
        let txn_id = self.next_txn_id.fetch_add(1, Ordering::AcqRel);
        let read_ts = self.commit_ts.load(Ordering::Acquire);
        self.statuses.set(txn_id, TxnStatus::Active);
        active.insert(txn_id, read_ts);
        Snapshot { txn_id, read_ts }
    }

    /// Lets a running transaction see everything that was committed until now. Older versions of rows are
    /// not kept for it anymore.
    pub fn renew(&self, txn_id: TxnId) -> Snapshot {
        let mut active = self.active_txns.write().unwrap();
        let _commits = self.commits.lock().unwrap();
        let read_ts = self.commit_ts.load(Ordering::Acquire);
        active.insert(txn_id, read_ts);
        Snapshot { txn_id, read_ts }
    }

    /// Snapshot for a read outside a transaction that looks at more than one row.
    pub fn read_snapshot(&self) -> ReadSnapshot<'_> {
        let read_ts = {
            let mut readers = self.readers.lock().unwrap();
            // Counted before `read_ts` is taken: a writer that commits after that sees the reader.
            // `SeqCst` here, in `publish_commit` and in `has_snapshots`: one of the two sees the other.
            self.reader_count.fetch_add(1, Ordering::SeqCst);
            let ts = self.commit_ts.load(Ordering::SeqCst);
            *readers.entry(ts).or_insert(0) += 1;
            ts
        };
        ReadSnapshot {
            txn_mgr: self,
            // Exactly what is registered: garbage collection keeps only what registered snapshots see.
            snapshot: Snapshot { txn_id: 0, read_ts },
        }
    }

    /// Lightweight read-only snapshot that is not registered: writers do not keep the row versions it
    /// sees. Use it only for single rows, and see `read_snapshot` for everything else.
    #[inline]
    pub fn read_only_snapshot(&self) -> Snapshot {
        Snapshot {
            txn_id: 0,
            read_ts: self.commit_ts.load(Ordering::Acquire),
        }
    }

    /// Gives a transaction the next commit timestamp.
    fn publish_commit(&self, txn_id: impl FnOnce() -> TxnId) -> (TxnId, Timestamp) {
        let _commits = self.commits.lock().unwrap();
        let txn_id = txn_id();
        let ts = self.commit_ts.load(Ordering::Relaxed) + 1;
        // Readers take no lock. The status comes first, so that whoever sees the new `commit_ts` also
        // sees that the transaction has committed; until then its timestamp is newer than any snapshot.
        self.statuses.set(txn_id, TxnStatus::Committed(ts));
        self.commit_ts.fetch_add(1, Ordering::SeqCst);
        (txn_id, ts)
    }

    /// Atomically assigns a fresh monotonic CommitTS, publishes `Committed(ts)`, and removes
    /// `txn_id` from `active_txns` under consistent lock order (`active_txns` -> `commits`).
    pub fn commit(&self, txn_id: TxnId) -> Timestamp {
        let ts = {
            let mut active = self.active_txns.write().unwrap();
            let ts = self.publish_commit(|| txn_id).1;
            active.remove(&txn_id);
            ts
        };
        if (ts & 0x7FFF) == 0 {
            let _ = self.prune_committed();
        }
        ts
    }

    /// Marks `txn_id` aborted and removes it from the active set atomically.
    pub fn abort(&self, txn_id: TxnId) {
        let mut active = self.active_txns.write().unwrap();
        let _commits = self.commits.lock().unwrap();
        self.statuses.set(txn_id, TxnStatus::Aborted);
        active.remove(&txn_id);
    }

    /// Ends a read-only (or zero-write) snapshot transaction without leaving a tombstone in `statuses`.
    /// Safe iff no B+Tree row or VersionStore entry ever received `xmin == txn_id` or `xmax == txn_id`.
    pub fn end_read_only(&self, txn_id: TxnId) {
        let mut active = self.active_txns.write().unwrap();
        let _commits = self.commits.lock().unwrap();
        active.remove(&txn_id);
        self.statuses.remove(txn_id);
    }

    /// Marks an autocommit transaction committed (used by single-op fast paths like `put_row_i64`).
    pub fn commit_autocommit(&self) -> (TxnId, Timestamp) {
        let (txn_id, ts) = self.publish_commit(|| self.reserve_txn_id());
        if (ts & 0x7FFF) == 0 {
            let _ = self.prune_committed();
        }
        (txn_id, ts)
    }

    /// Reserves a fresh `TxnId` without publishing it as committed yet (used by strict autocommit
    /// inserts to acquire row locks before PK checks and WAL commit).
    #[inline]
    pub fn reserve_txn_id(&self) -> TxnId {
        self.next_txn_id.fetch_add(1, Ordering::AcqRel)
    }

    /// To be called when the log has the commit of a reserved `TxnId`, and before its changes are applied.
    /// Nobody sees them until the result is dropped, which commits the transaction for all others.
    pub fn apply_reserved(&self, txn_id: TxnId) -> ApplyingWrite<'_> {
        let _commits = self.commits.lock().unwrap();
        self.statuses.set(txn_id, TxnStatus::Active);
        ApplyingWrite { txn_mgr: self, txn_id }
    }

    /// Publishes a previously reserved autocommit `TxnId` as committed.
    #[inline]
    pub fn commit_reserved(&self, txn_id: TxnId) -> Timestamp {
        let ts = self.publish_commit(|| txn_id).1;
        if (ts & 0x7FFF) == 0 {
            let _ = self.prune_committed();
        }
        ts
    }

    /// Reclaims old `Committed(ts)` entries strictly older than every active snapshot AND
    /// outside a 16,384-commit safety window for short-lived autocommit reads.
    /// Never removes `Active` or `Aborted` entries, preserving 100% MVCC visibility & PK semantics.
    /// Acquires locks in global order (`active_txns` -> `commits`) to prevent deadlocks.
    pub fn prune_committed(&self) -> usize {
        const SAFETY_WINDOW: u64 = 16_384;
        let active = self.active_txns.read().unwrap();
        let cur_ts = self.commit_ts.load(Ordering::Acquire);
        let safe_ts = active
            .values()
            .copied()
            .chain(self.readers.lock().unwrap().keys().next().copied())
            .min()
            .unwrap_or(cur_ts)
            .min(cur_ts.saturating_sub(SAFETY_WINDOW));
        let _commits = self.commits.lock().unwrap();
        self.statuses.prune(safe_ts)
    }

    /// Current number of entries retained in the transaction status table.
    #[inline]
    pub fn status_table_len(&self) -> usize {
        self.statuses.len()
    }

    /// Returns true if any explicit `BEGIN` transaction is currently in flight.
    #[inline]
    pub fn has_active_txns(&self) -> bool {
        !self.active_txns.read().unwrap().is_empty()
    }

    /// True if a transaction or a registered read may still need old row versions. Writers must ask
    /// after they have committed: snapshots taken later see the new version.
    #[inline]
    pub fn has_snapshots(&self) -> bool {
        self.reader_count.load(Ordering::SeqCst) != 0 || self.has_active_txns()
    }

    /// Returns the number of currently active explicit/snapshot transactions.
    #[inline]
    pub fn active_txn_count(&self) -> usize {
        self.active_txns.read().unwrap().len()
    }

    /// If every explicit transaction with an id below `txn_id` has ended, a timestamp that none of them
    /// committed after. `None` also if that is not known without waiting.
    pub fn all_ended_before(&self, txn_id: TxnId) -> Option<Timestamp> {
        let active = self.active_txns.try_read().ok()?;
        active
            .keys()
            .all(|&id| id >= txn_id)
            .then(|| self.commit_ts.load(Ordering::Acquire))
    }

    /// Row versions superseded before this commit timestamp are not needed by any running or future
    /// transaction or registered read.
    pub fn oldest_needed_ts(&self) -> Timestamp {
        let active = self.active_txns.read().unwrap();
        let readers = self.readers.lock().unwrap();
        let oldest_reader = readers.keys().next().copied();
        let oldest = active.values().copied().chain(oldest_reader).min();
        // A snapshot sees everything that was committed up to and including its `read_ts`.
        oldest.unwrap_or_else(|| self.commit_ts.load(Ordering::Acquire)) + 1
    }

    pub(crate) fn needed_snapshots(&self) -> NeededSnapshots {
        let active = self.active_txns.read().unwrap();
        let readers = self.readers.lock().unwrap();
        let mut read_ts: Vec<Timestamp> = active.values().chain(readers.keys()).copied().collect();
        read_ts.sort_unstable();
        read_ts.dedup();
        // Snapshots are taken under the same locks.
        NeededSnapshots { read_ts, later: self.commit_ts.load(Ordering::SeqCst) }
    }

    /// Resolves commit timestamp of `txn_id` if committed.
    /// Transactions created before recovery/watermark (`txn_id <= pruned_watermark`) are known committed.
    #[inline]
    pub fn commit_ts_of(&self, txn_id: TxnId) -> Option<Timestamp> {
        if txn_id == 0 {
            return Some(0);
        }
        if txn_id <= self.pruned_watermark.load(Ordering::Acquire) {
            return Some(0);
        }
        match self.statuses.get(txn_id) {
            Some(TxnStatus::Committed(ts)) => Some(ts),
            Some(TxnStatus::Active) | Some(TxnStatus::Aborted) => None,
            // Loaded from disk after reopen -> already durably committed before this session!
            None => Some(0),
        }
    }

    #[inline]
    pub fn status_of(&self, txn_id: TxnId) -> TxnStatus {
        if txn_id == 0 || txn_id <= self.pruned_watermark.load(Ordering::Acquire) {
            return TxnStatus::Committed(0);
        }
        self.statuses.get(txn_id).unwrap_or(TxnStatus::Committed(0))
    }

    /// Core Snapshot Isolation visibility check for a tuple `(xmin, xmax)` under `snapshot`.
    ///
    /// A version is visible iff:
    /// 1. Its creator `xmin` is either `snapshot.txn_id` itself OR committed with `commit_ts <= snapshot.read_ts`.
    /// 2. Its deleter/updater `xmax` is either `0` (not deleted) OR NOT `snapshot.txn_id` AND
    ///    (not committed OR `commit_ts > snapshot.read_ts`).
    #[inline]
    pub fn is_visible(&self, xmin: TxnId, xmax: TxnId, snapshot: &Snapshot) -> bool {
        // Step 1: Check creation visibility (xmin)
        let created_visible = if snapshot.txn_id != 0 && xmin == snapshot.txn_id {
            true
        } else {
            match self.commit_ts_of(xmin) {
                Some(cts) => cts <= snapshot.read_ts,
                None => false,
            }
        };
        if !created_visible {
            return false;
        }

        // Step 2: Check deletion/replacement visibility (xmax)
        if xmax == 0 {
            return true;
        }
        if snapshot.txn_id != 0 && xmax == snapshot.txn_id {
            // Deleted or replaced by our own transaction -> invisible to us!
            return false;
        }
        match self.commit_ts_of(xmax) {
            // Committed at or before our snapshot -> deleted before we started!
            Some(cts) => cts > snapshot.read_ts,
            // Deleting txn is still active or aborted -> still visible to us!
            None => true,
        }
    }

    /// Lets bulk scans check the visibility of many rows without a lock per row. Transactions can end
    /// meanwhile, which does not change what a snapshot sees.
    #[inline]
    pub fn visibility_guard(&self) -> VisibilityGuard<'_> {
        VisibilityGuard {
            statuses: self.statuses.view(),
            pruned_watermark: self.pruned_watermark.load(Ordering::Acquire),
        }
    }

    /// Checks whether a row written by `row_xmin` causes a First-Committer-Wins write-write conflict
    /// for a writer operating under `snapshot`.
    #[inline]
    pub fn has_write_conflict(&self, row_xmin: TxnId, snapshot: &Snapshot) -> bool {
        if row_xmin == 0 || row_xmin == snapshot.txn_id {
            return false;
        }
        match self.status_of(row_xmin) {
            TxnStatus::Active => true,
            TxnStatus::Committed(cts) => cts > snapshot.read_ts,
            TxnStatus::Aborted => false,
        }
    }
}

/// Lock-amortized MVCC visibility evaluator for high-speed table scans and vectorized batches.
pub struct VisibilityGuard<'a> {
    statuses: StatusView<'a>,
    pruned_watermark: u64,
}

impl<'a> VisibilityGuard<'a> {
    #[inline]
    pub fn commit_ts_of(&self, txn_id: TxnId) -> Option<Timestamp> {
        if txn_id == 0 || txn_id <= self.pruned_watermark {
            return Some(0);
        }
        match self.statuses.get(txn_id) {
            Some(TxnStatus::Committed(ts)) => Some(ts),
            Some(TxnStatus::Active) | Some(TxnStatus::Aborted) => None,
            None => Some(0),
        }
    }

    #[inline]
    pub fn has_write_conflict(&self, row_xmin: TxnId, snapshot: &Snapshot) -> bool {
        if row_xmin == 0 || row_xmin == snapshot.txn_id {
            return false;
        }
        if row_xmin <= self.pruned_watermark {
            return false;
        }
        match self.statuses.get(row_xmin).unwrap_or(TxnStatus::Committed(0)) {
            TxnStatus::Active => true,
            TxnStatus::Committed(cts) => cts > snapshot.read_ts,
            TxnStatus::Aborted => false,
        }
    }

    #[inline]
    pub fn status_of(&self, txn_id: TxnId) -> TxnStatus {
        if txn_id == 0 || txn_id <= self.pruned_watermark {
            return TxnStatus::Committed(0);
        }
        self.statuses
            .get(txn_id)
            .unwrap_or(TxnStatus::Committed(0))
    }

    /// Returns `true` if a physical B+Tree row `(xmin, xmax)` represents a LIVE row that blocks
    /// a strict `INSERT` of the same primary key (returning `DuplicateKey` / SQLSTATE `23505`).
    ///
    /// A row is live iff its creator `xmin` is NOT aborted AND it has not been deleted by a
    /// committed transaction or by `my_txn_id` itself.
    #[inline]
    pub fn is_live_for_insert(&self, xmin: TxnId, xmax: TxnId, my_txn_id: TxnId) -> bool {
        let creator_live = if my_txn_id != 0 && xmin == my_txn_id {
            true
        } else {
            !matches!(self.status_of(xmin), TxnStatus::Aborted)
        };
        if !creator_live {
            return false;
        }
        if xmax == 0 {
            return true;
        }
        if my_txn_id != 0 && xmax == my_txn_id {
            // Deleted earlier in our own transaction -> re-insert of this PK is allowed!
            return false;
        }
        // Only live if the deleting transaction aborted; committed/active delete means dead/conflicting.
        matches!(self.status_of(xmax), TxnStatus::Aborted)
    }

    /// For a row version that is not visible: true if `snapshot` may see an older one. It cannot if
    /// this version was created before the snapshot, because then the row has been deleted.
    #[inline]
    pub fn may_have_older_version(&self, xmin: TxnId, snapshot: &Snapshot) -> bool {
        !self.is_visible(xmin, 0, snapshot)
    }

    #[inline]
    pub fn is_visible(&self, xmin: TxnId, xmax: TxnId, snapshot: &Snapshot) -> bool {
        let created_visible = if snapshot.txn_id != 0 && xmin == snapshot.txn_id {
            true
        } else {
            match self.commit_ts_of(xmin) {
                Some(cts) => cts <= snapshot.read_ts,
                None => false,
            }
        };
        if !created_visible {
            return false;
        }
        if xmax == 0 {
            return true;
        }
        if snapshot.txn_id != 0 && xmax == snapshot.txn_id {
            return false;
        }
        match self.commit_ts_of(xmax) {
            Some(cts) => cts > snapshot.read_ts,
            None => true,
        }
    }
}
